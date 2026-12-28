//! In-game console glue (plan 40 §2): owns the shared [`CVars`] registry
//! handle, the command registry, the log ring buffer, the command history
//! file and the [`ConsoleUiState`]; maps `InputEvent`s to console input and
//! renders the panel through [`gwe_ui::console::build_console`].
//!
//! # Wiring (done by `main.rs`)
//!
//! 1. `mod console_app;`
//! 2. Build one `SharedCVars` (`Arc<Mutex<CVars>>`), call
//!    `gwe_core::register_engine_cvars`, hand it to the renderer / audio and to
//!    `LuaApiConfig::with_cvars(...)`.
//! 3. Implement [`ConsoleHost`] over the app (Lua VM, `stats`/`profile`/`cam`
//!    /`weather`/`time`/`clouds`/`water`/`cutaway`) and create
//!    `ConsoleApp::new(cvars).with_settings_path(root/appdata/gwe_settings.ltx)
//!    .with_history_file(root/appdata/gwe_console_history.txt)`.
//! 4. Forward every `InputEvent` to [`ConsoleApp::handle_input`]: on a non-`None`
//!    [`ConsoleAction`] the event is consumed (the game / Lua screens must not
//!    see it); `CloseRequested` = console just closed (redraw without the
//!    panel), `QuitRequested` = `quit` / `exit` command, `Redraw` = panel
//!    changed. While [`ConsoleApp::visible`] is false a closed console does
//!    zero work (`handle_input` returns `None` for everything except the
//!    toggle keys and text).
//! 5. In the UI pass, after the HUD / dialog, call
//!    [`ConsoleApp::build_ui`]; `None` when closed (nothing built).
//! 6. `--console` → `console.open()`; `--exec "<cmd; cmd>"` →
//!    `console.execute_line(line, &mut host)`.
// The module is shared with `tests/console_app_tests.rs`; part of its API is
#![allow(dead_code)]


use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::MutexGuard;

use console_commands::BUILTIN_ARG_DOMAINS;

use gwe_core::{CVars, SharedCVars};
use gwe_platform::{InputEvent, Key};
use gwe_ui::{
    build_console, build_log_window, ConsoleInput, ConsoleLine, ConsoleLineKind, ConsoleMetrics,
    ConsoleModel, ConsoleNodes, ConsoleOutcome, ConsoleUiState, LogWindowLine,
    LogWindowModel, LogWindowNodes, LogWindowState, NodeId, Suggestion, UiTree, UiScale,
    LOG_WINDOW_TITLE,
};

#[path = "log_capture.rs"]
pub mod log_capture;
#[path = "console_suggest.rs"]
pub mod console_suggest;
#[path = "console_commands.rs"]
mod console_commands;
#[allow(unused_imports)]
pub use console_commands::{
    tokenize_line, CommandEntry, CommandHandler, CommandRegistry, ConsoleHost, EXTERNAL_COMMANDS,
};

/// Default number of log lines kept in memory.
pub const DEFAULT_LOG_LINES: usize = 512;
/// History lines persisted to `appdata/gwe_console_history.txt`.
pub const HISTORY_FILE_LINES: usize = 100;
/// Maximum `exec` nesting depth.
pub const MAX_EXEC_DEPTH: usize = 4;
/// Console panel target height as a fraction of the viewport height
/// (default of the `con_height` cvar; clamped to [`MIN_CONSOLE_HEIGHT`]`..=[`MAX_CONSOLE_HEIGHT`]`).
pub const CONSOLE_HEIGHT_FRACTION: f32 = 0.4;
/// Smallest accepted `con_height` fraction.
pub const MIN_CONSOLE_HEIGHT: f32 = 0.1;
/// Largest accepted `con_height` fraction.
pub const MAX_CONSOLE_HEIGHT: f32 = 0.9;
/// Lines scrolled per mouse wheel notch (both windows).
pub const WHEEL_LINES_PER_NOTCH: f32 = 3.0;
/// Capacity of the log window ring view (lines kept in `ConsoleApp`).
pub const LOG_WINDOW_MAX_LINES: usize = log_capture::LOG_RING_CAPACITY;
/// Footer hint shown while the input line has no context-specific hint.
pub const DEFAULT_CONSOLE_HINTS: &str =
    "TAB complete  UP/DOWN history|suggestions  PGUP/PGDN scroll  ENTER run  ESC close";

/// What the application must do after [`ConsoleApp::handle_input`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleAction {
    /// Event not consumed (console closed and not a toggle key) — pass it on.
    None,
    /// Event consumed; the console panel changed, redraw the UI pass.
    Redraw,
    /// Event consumed; the console was just closed — redraw without it.
    CloseRequested,
    /// Event consumed; a `quit` / `exit` command ran — exit the application.
    QuitRequested,
}

/// Typed outcome of executing one console line / command sequence (plan 85
/// C1). Returned by [`ConsoleApp::execute_line_strict`] and propagated
/// through every nesting level (`;`-separated commands inside a line and
/// nested `exec` files).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LineOutcome {
    /// The line finished successfully; run the next line.
    Continue,
    /// `quit` / `exit` ran (possibly inside a nested `exec` file): stop the
    /// sequence and exit. Nothing after it runs.
    Quit,
    /// A command failed, or a command reported a mandatory failure (typed
    /// loader data, e.g. `load` with failed Lua `on_load` hooks): the batch
    /// sequence stops at once with this reason. The failing command already
    /// printed its error line.
    Failed(String),
}

/// Result of one command of a line before its output is printed.
enum CommandStep {
    /// The command produced output (`Ok` / `Err` text); the caller prints it
    /// and, under the strict policy, stops the sequence on `Err`.
    Output(Result<String, String>),
    /// `quit` / `exit` ran somewhere in the command's nested chain; the text
    /// is the `exec` summary line to print before stopping.
    Quit(String),
    /// A nested `exec` chain already printed the failing command's error
    /// line; the sequence stops with this reason.
    Failed(String),
}

/// Cached copy of the engine log ring for the log window (incremental
/// `since(seq)` updates, bounded to [`LOG_WINDOW_MAX_LINES`]).
#[derive(Default)]
struct LogCache {
    lines: Vec<LogWindowLine>,
    seq: u64,
}

/// In-game console: shared cvar registry, commands, log, history and UI state.
pub struct ConsoleApp {
    cvars: SharedCVars,
    commands: CommandRegistry,
    ui: ConsoleUiState,
    log: Vec<ConsoleLine>,
    max_log: usize,
    settings_path: Option<PathBuf>,
    history_path: Option<PathBuf>,
    exec_root: Option<PathBuf>,
    /// Ctrl held state (`ModifiersChanged` and Ctrl key events).
    ctrl_down: bool,
    /// Shift held state (`ModifiersChanged` and Shift key events).
    shift_down: bool,
    swallow_text: bool,
    /// Read-only log window state (Shift+Backquote).
    log_ui: LogWindowState,
    /// Cached view of the engine log ring (incremental `since(seq)`).
    log_cache: RefCell<LogCache>,
    /// Last log window row count (Home scrolls to the oldest visible page).
    log_view_rows: Cell<usize>,
    /// Increments on every visible change of the console (log line, open /
    /// close, input edit, new engine log line in the log window): the UI
    /// panel rebuilds only when it changed.
    revision: Cell<u64>,
}

impl ConsoleApp {
    /// Console over the shared cvar registry (built-in + external commands
    /// pre-registered, closed by default).
    pub fn new(cvars: SharedCVars) -> Self {
        Self {
            cvars,
            commands: CommandRegistry::with_builtins(),
            ui: ConsoleUiState::new(),
            log: Vec::new(),
            max_log: DEFAULT_LOG_LINES,
            settings_path: None,
            history_path: None,
            exec_root: None,
            ctrl_down: false,
            shift_down: false,
            swallow_text: false,
            log_ui: LogWindowState::new(),
            log_cache: RefCell::new(LogCache::default()),
            log_view_rows: Cell::new(10),
            revision: Cell::new(0),
        }
    }

    /// Archive file written by `save` (`<root>/appdata/gwe_settings.ltx`).
    pub fn with_settings_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.settings_path = Some(path.into());
        self
    }

    /// History file (`<root>/appdata/gwe_console_history.txt`): loaded here,
    /// re-written (last [`HISTORY_FILE_LINES`] lines) after every submitted
    /// command. A missing file is fine.
    pub fn with_history_file(mut self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        if let Ok(text) = std::fs::read_to_string(&path) {
            self.ui.load_history(text.lines());
        }
        self.ui.set_history_limit(HISTORY_FILE_LINES);
        self.history_path = Some(path);
        self
    }

    /// Root directory for relative `exec <file>` paths (the game root).
    pub fn with_exec_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.exec_root = Some(root.into());
        self
    }

    /// Log ring buffer capacity in lines (default [`DEFAULT_LOG_LINES`]).
    pub fn with_max_log(mut self, lines: usize) -> Self {
        self.max_log = lines.max(1);
        self
    }

    /// Shared cvar registry.
    pub fn cvars(&self) -> &SharedCVars {
        &self.cvars
    }

    /// Command registry (register application commands here).
    pub fn commands_mut(&mut self) -> &mut CommandRegistry {
        &mut self.commands
    }

    /// Console editing state.
    pub fn ui(&self) -> &ConsoleUiState {
        &self.ui
    }

    /// Mutable console editing state (scroll the log, prefill the input).
    pub fn ui_mut(&mut self) -> &mut ConsoleUiState {
        &mut self.ui
    }

    /// Log window state (scroll offset, visibility).
    pub fn log_window(&self) -> &LogWindowState {
        &self.log_ui
    }

    /// Log lines (oldest first).
    pub fn log(&self) -> &[ConsoleLine] {
        &self.log
    }

    /// Bumps the visible-state revision.
    fn bump(&self) {
        self.revision.set(self.revision.get().wrapping_add(1));
    }

    /// Any console window is open (command console or log window).
    pub fn visible(&self) -> bool {
        self.ui.is_visible() || self.log_ui.is_visible()
    }

    /// The command console is open.
    pub fn command_visible(&self) -> bool {
        self.ui.is_visible()
    }

    /// The read-only log window is open.
    pub fn log_visible(&self) -> bool {
        self.log_ui.is_visible()
    }

    /// `con_font_scale` (clamped `0.6..=2.5`; `1.0` when unreadable).
    pub fn font_scale(&self) -> f32 {
        let raw = self.lock_cvars().get_f32("con_font_scale").unwrap_or(1.0);
        ConsoleMetrics::sanitize_scale(raw)
    }

    /// `con_height` fraction of the viewport height (clamped `0.1..=0.9`).
    pub fn height_fraction(&self) -> f32 {
        let raw = self
            .lock_cvars()
            .get_f32("con_height")
            .unwrap_or(CONSOLE_HEIGHT_FRACTION);
        if raw.is_finite() {
            raw.clamp(MIN_CONSOLE_HEIGHT, MAX_CONSOLE_HEIGHT)
        } else {
            CONSOLE_HEIGHT_FRACTION
        }
    }

    /// Opens the command console panel (closes the log window).
    pub fn open(&mut self) {
        self.log_ui.close();
        if !self.ui.is_visible() {
            self.ui.open();
            self.bump();
        }
    }

    /// Opens the read-only log window (closes the command console).
    pub fn open_log(&mut self) {
        if self.ui.is_visible() {
            self.ui.close();
        }
        if !self.log_ui.is_visible() {
            self.log_ui.open();
            self.sync_log();
            self.bump();
        }
    }

    /// Closes whichever console window is open.
    pub fn close(&mut self) {
        let mut changed = false;
        if self.ui.is_visible() {
            self.ui.close();
            changed = true;
        }
        if self.log_ui.is_visible() {
            self.log_ui.close();
            changed = true;
        }
        if changed {
            self.bump();
        }
    }

    fn lock_cvars(&self) -> MutexGuard<'_, CVars> {
        self.cvars
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Appends one log line (used by `--exec` / Lua `print` sinks and tests).
    pub fn push_log(&mut self, text: impl AsRef<str>, kind: ConsoleLineKind) {
        let text = text.as_ref().replace(['\r', '\n'], " ");
        self.log.push(ConsoleLine::new(text, kind));
        if self.log.len() > self.max_log {
            let drop = self.log.len() - self.max_log;
            self.log.drain(..drop);
        }
        self.bump();
    }

    /// Revision of the visible console state: bumps on every log line, open /
    /// close, input edit and every new engine log line of the log window (the
    /// UI panel rebuilds only when it changed).
    pub fn revision(&self) -> u64 {
        self.revision.get()
    }

    /// Pulls new records from the global log ring into the log window cache
    /// (`log_capture::since(seq)`); returns `true` when the log window is
    /// open and got new lines (bumps the revision).
    pub fn sync_log(&self) -> bool {
        if !self.log_ui.is_visible() {
            return false;
        }
        let seq = self.log_cache.borrow().seq;
        let (records, last) = log_capture::since(seq);
        if records.is_empty() && last == seq {
            return false;
        }
        let mut cache = self.log_cache.borrow_mut();
        for record in &records {
            cache.lines.push(record.to_window_line());
        }
        if cache.lines.len() > LOG_WINDOW_MAX_LINES {
            let drop = cache.lines.len() - LOG_WINDOW_MAX_LINES;
            cache.lines.drain(..drop);
        }
        cache.seq = last;
        drop(cache);
        self.bump();
        true
    }

    fn push_output(&mut self, text: &str, kind: ConsoleLineKind, host: &mut dyn ConsoleHost) {
        for line in text.lines() {
            let line = line.trim_end();
            if line.is_empty() {
                continue;
            }
            self.push_log(line, kind);
            host.log(line, kind);
        }
    }

    /// Executes a console line (may contain several `;`-separated commands).
    /// Returns `true` when the line ran `quit` / `exit`.
    ///
    /// Interactive policy: a failed command prints its error line and the
    /// remaining commands of the line still run (the user types the next
    /// line as usual). Batch callers that must stop at the first failure use
    /// [`ConsoleApp::execute_line_strict`].
    pub fn execute_line(&mut self, line: &str, host: &mut dyn ConsoleHost) -> bool {
        self.execute_line_depth(line, host, 0, false) == LineOutcome::Quit
    }

    /// Executes a console line under the strict batch policy of plan 85 C1
    /// (start-up `--exec`, `--exec <file>` scripts, nested `exec` files):
    /// the first failed command — or a command that reports a mandatory
    /// failure through [`ConsoleHost::take_mandatory_failure`] (typed loader
    /// data, e.g. `load` with failed Lua `on_load` hooks) — stops the line at
    /// once. No later command of this line, of a nested `exec` file or of the
    /// following script lines runs; the typed [`LineOutcome`] is returned to
    /// every nesting level so the caller stops too.
    pub fn execute_line_strict(&mut self, line: &str, host: &mut dyn ConsoleHost) -> LineOutcome {
        self.execute_line_depth(line, host, 0, true)
    }

    fn execute_line_depth(
        &mut self,
        line: &str,
        host: &mut dyn ConsoleHost,
        depth: usize,
        strict: bool,
    ) -> LineOutcome {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return LineOutcome::Continue;
        }
        if depth == 0 {
            self.push_log(format!("> {trimmed}"), ConsoleLineKind::Echo);
            host.log(&format!("> {trimmed}"), ConsoleLineKind::Echo);
        }
        for tokens in tokenize_line(trimmed) {
            let Some(name) = tokens.first() else { continue };
            let lower = name.to_ascii_lowercase();
            let args: Vec<String> = tokens[1..].to_vec();
            match lower.as_str() {
                "clear" => {
                    self.log.clear();
                    self.ui.scroll_down(usize::MAX);
                    continue;
                }
                "quit" | "exit" => return LineOutcome::Quit,
                _ => {}
            }
            match self.dispatch(&lower, name, &args, host, depth, strict) {
                CommandStep::Output(result) => {
                    // Print the command output; under the strict policy the
                    // first failed command stops the whole sequence after
                    // its error line was printed.
                    let failure = match result {
                        Ok(text) => {
                            self.push_output(&text, ConsoleLineKind::Ok, host);
                            None
                        }
                        Err(text) => {
                            self.push_output(&text, ConsoleLineKind::Error, host);
                            Some(text)
                        }
                    };
                    // Typed mandatory failure reported by the host (loader
                    // data, never the output text): the strict sequence
                    // stops, the interactive console only clears it.
                    let mandatory = host.take_mandatory_failure();
                    if strict {
                        if let Some(reason) = failure.or(mandatory) {
                            return LineOutcome::Failed(reason);
                        }
                    }
                }
                CommandStep::Quit(text) => {
                    self.push_output(&text, ConsoleLineKind::Ok, host);
                    return LineOutcome::Quit;
                }
                CommandStep::Failed(reason) => return LineOutcome::Failed(reason),
            }
        }
        LineOutcome::Continue
    }

    fn dispatch(
        &mut self,
        lower: &str,
        raw_name: &str,
        args: &[String],
        host: &mut dyn ConsoleHost,
        depth: usize,
        strict: bool,
    ) -> CommandStep {
        if let Some(handler) = self.commands.handler(lower) {
            return CommandStep::Output(handler(host, args));
        }
        if CommandRegistry::is_builtin(lower) {
            return self.run_builtin(lower, args, host, depth, strict);
        }
        if self.commands.contains(lower) {
            return CommandStep::Output(match host.execute_external(lower, args) {
                Some(result) => result,
                None => Err(format!("`{lower}` is not available yet")),
            });
        }
        if self.lock_cvars().contains(raw_name) {
            return CommandStep::Output(if args.is_empty() {
                self.builtin_get(raw_name)
            } else {
                self.cvar_set(raw_name, &args.join(" "))
            });
        }
        let _ = raw_name;
        CommandStep::Output(Err(format!(
            "unknown command `{lower}`. Type `help` for a list of commands."
        )))
    }

    fn cvar_set(&self, name: &str, value: &str) -> Result<String, String> {
        let mut cvars = self.lock_cvars();
        match cvars.set(name, value) {
            Ok(outcome) => {
                let current = cvars.get(name).unwrap_or("").to_owned();
                Ok(if outcome.changed {
                    format!("{name} = {current}")
                } else {
                    format!("{name} = {current} (unchanged)")
                })
            }
            Err(error) => Err(error.to_string()),
        }
    }

    fn builtin_get(&self, name: &str) -> Result<String, String> {
        match self.lock_cvars().get(name) {
            Some(value) => Ok(format!("{name} = {value}")),
            None => Err(format!("unknown cvar '{name}'")),
        }
    }

    fn run_builtin(
        &mut self,
        name: &str,
        args: &[String],
        host: &mut dyn ConsoleHost,
        depth: usize,
        strict: bool,
    ) -> CommandStep {
        if name == "exec" {
            // `exec` runs a nested sequence: its `quit` / failure outcome
            // propagates to the caller's line (plan 85 C1).
            let Some(file) = args.first() else {
                return CommandStep::Output(Err("usage: exec <file>".to_owned()));
            };
            return self.exec_file(file, host, depth, strict);
        }
        CommandStep::Output(self.run_simple_builtin(name, args, host))
    }

    fn run_simple_builtin(
        &mut self,
        name: &str,
        args: &[String],
        host: &mut dyn ConsoleHost,
    ) -> Result<String, String> {
        match name {
            "help" => self.builtin_help(args),
            "cvars" => {
                let filter = if args.is_empty() {
                    None
                } else {
                    Some(args.join(" "))
                };
                let rows = self.lock_cvars().list(filter.as_deref());
                if rows.is_empty() {
                    return Ok(match &filter {
                        Some(filter) => format!("no cvars matching '{filter}'"),
                        None => "no cvars registered".to_owned(),
                    });
                }
                Ok(rows
                    .into_iter()
                    .map(|row| {
                        format!(
                            "{} = {}  (default {})  [{}]  {}",
                            row.name, row.value, row.default, row.kind, row.help
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
            "get" => {
                let cvar = args.first().ok_or("usage: get <cvar>")?;
                self.builtin_get(cvar)
            }
            "set" => {
                let cvar = args.first().ok_or("usage: set <cvar> <value>")?;
                if args.len() < 2 {
                    return Err("usage: set <cvar> <value>".to_owned());
                }
                self.cvar_set(cvar, &args[1..].join(" "))
            }
            "toggle" => {
                let cvar = args.first().ok_or("usage: toggle <cvar>")?;
                let mut cvars = self.lock_cvars();
                match cvars.toggle(cvar) {
                    Ok(_) => {
                        let value = cvars.get(cvar).unwrap_or("").to_owned();
                        Ok(format!("{cvar} = {value}"))
                    }
                    Err(error) => Err(error.to_string()),
                }
            }
            "reset" => {
                let target = args.first().ok_or("usage: reset <cvar|all>")?;
                let mut cvars = self.lock_cvars();
                if target.eq_ignore_ascii_case("all") {
                    let changed = cvars.reset_all();
                    Ok(format!("reset {changed} cvar(s) to defaults"))
                } else {
                    match cvars.reset(target) {
                        Ok(_) => {
                            let value = cvars.get(target).unwrap_or("").to_owned();
                            Ok(format!("{target} = {value}"))
                        }
                        Err(error) => Err(error.to_string()),
                    }
                }
            }
            "save" => {
                // With a slot argument: world save (plan 44A, handled by the
                // application host); without arguments: cvar archive.
                if !args.is_empty() {
                    return match host.execute_external("save", args) {
                        Some(result) => result,
                        None => Err(
                            "save: world saves are not available in this session (no host)".to_owned()
                        ),
                    };
                }
                let Some(path) = self.settings_path.clone() else {
                    return Err("save: no settings file configured for this session".to_owned());
                };
                let text = self.lock_cvars().archive_text();
                match Path::new(&path).parent().map(std::fs::create_dir_all) {
                    Some(Err(error)) => {
                        Err(format!("save {}: {error}", path.display()))
                    }
                    _ => match std::fs::write(&path, text) {
                        Ok(()) => Ok(format!("saved cvars to {}", path.display())),
                        Err(error) => Err(format!("save {}: {error}", path.display())),
                    },
                }
            }
            "echo" => Ok(args.join(" ")),
            "lua" => {
                if args.is_empty() {
                    return Err("usage: lua <code>".to_owned());
                }
                let code = args.join(" ");
                host.lua(&code).map(|out| {
                    if out.trim().is_empty() {
                        "ok".to_owned()
                    } else {
                        out
                    }
                })
            }
            other => Err(format!("unknown command `{other}`")),
        }
    }

    fn builtin_help(&self, args: &[String]) -> Result<String, String> {
        let Some(target) = args.first() else {
            let mut out = String::from("commands:\n");
            for entry in self.commands.entries() {
                if entry.usage.is_empty() {
                    out.push_str(&format!("  {:<10} {}\n", entry.name, entry.help));
                } else {
                    out.push_str(&format!("  {:<10} {} — {}\n", entry.name, entry.usage, entry.help));
                }
            }
            out.push_str("  <cvar>     print a cvar value (<cvar> <value> sets it)\n");
            out.push_str("cvars: type `cvars [filter]` to list them");
            return Ok(out);
        };
        let key = target.to_ascii_lowercase();
        if let Some(entry) = self.commands.entry(&key) {
            let mut out = format!("{} — {}", entry.name, entry.help);
            if !entry.usage.is_empty() {
                out.push_str(&format!("\nusage: {}", entry.usage));
            }
            if let Some((_, args)) = BUILTIN_ARG_DOMAINS.iter().find(|(n, _)| *n == entry.name) {
                out.push_str(&format!("\nargs: {args}"));
            }
            return Ok(out);
        }
        let cvars = self.lock_cvars();
        if let Some(def) = cvars.def(target) {
            let value = cvars.get(target).unwrap_or("");
            return Ok(format!(
                "{} = {} (default {}) [{}] [{}] — {}",
                def.name,
                value,
                def.kind.parse(def.default).unwrap_or_default(),
                def.kind.describe(),
                if def.flags.archive {
                    "archived"
                } else {
                    "session"
                },
                def.help
            ));
        }
        Err(format!("unknown command or cvar '{target}'"))
    }

    fn exec_file(
        &mut self,
        file: &str,
        host: &mut dyn ConsoleHost,
        depth: usize,
        strict: bool,
    ) -> CommandStep {
        if depth >= MAX_EXEC_DEPTH {
            return CommandStep::Output(Err("exec: recursion limit reached".to_owned()));
        }
        let raw = PathBuf::from(file);
        let path = if raw.is_absolute() {
            raw
        } else {
            match &self.exec_root {
                Some(root) => root.join(raw),
                None => {
                    return CommandStep::Output(Err(format!(
                        "exec: relative path '{file}' needs a configured root"
                    )))
                }
            }
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => {
                return CommandStep::Output(Err(format!("exec {}: {error}", path.display())))
            }
        };
        let mut lines = 0usize;
        for line in text.lines() {
            lines += 1;
            // The nested line inherits the policy (interactive or strict) and
            // its typed outcome propagates to every outer level at once: a
            // nested `quit` or failure never runs the tail of an outer line
            // or of a parent script (plan 85 C1).
            match self.execute_line_depth(line, host, depth + 1, strict) {
                LineOutcome::Continue => {}
                LineOutcome::Quit => {
                    return CommandStep::Quit(format!(
                        "exec {}: {lines} line(s), quit requested",
                        path.display()
                    ))
                }
                LineOutcome::Failed(reason) => return CommandStep::Failed(reason),
            }
        }
        CommandStep::Output(Ok(format!("exec {}: {lines} line(s)", path.display())))
    }

    // ---- input ---------------------------------------------------------------

    /// Maps a platform input event onto the console.
    ///
    /// While a console window is open (command console or the read-only log
    /// window) every event is consumed (`Redraw` / `CloseRequested` /
    /// `QuitRequested`) so the game / Lua UI never sees it: typing, clicks
    /// and the mouse wheel (3 lines per notch) stay inside the console.
    /// While closed only the toggle keys (`` ` `` / `~` = `Backquote` opens
    /// the command console, **Shift+`~`** opens the log window, F10 toggles
    /// the command console), modifier state changes and typing text return a
    /// non-`None` action; everything else is [`ConsoleAction::None`].
    pub fn handle_input(&mut self, event: &InputEvent, host: &mut dyn ConsoleHost) -> ConsoleAction {
        let action = self.handle_input_inner(event, host);
        if action != ConsoleAction::None && !matches!(event,
            InputEvent::MouseMoved { .. } | InputEvent::MouseDelta { .. } | InputEvent::MouseButton { .. }
        ) {
            self.bump();
        }
        action
    }

    fn handle_input_inner(
        &mut self,
        event: &InputEvent,
        host: &mut dyn ConsoleHost,
    ) -> ConsoleAction {
        match event {
            InputEvent::Focused(false) => {
                self.shift_down = false;
                self.ctrl_down = false;
                self.swallow_text = false;
                ConsoleAction::None
            }
            InputEvent::ModifiersChanged { shift, ctrl, .. } => {
                self.shift_down = *shift;
                self.ctrl_down = *ctrl;
                if self.visible() {
                    ConsoleAction::Redraw
                } else {
                    ConsoleAction::None
                }
            }
            InputEvent::Text(text) => {
                // Swallow only the toggle key's own character (` or ~) — never
                // the first character the user actually types.
                if self.swallow_text {
                    self.swallow_text = false;
                    if matches!(text.as_str(), "`" | "~" | "ё" | "Ё") {
                        return if self.visible() {
                            ConsoleAction::Redraw
                        } else {
                            ConsoleAction::None
                        };
                    }
                }
                if self.log_ui.is_visible() && !self.ui.is_visible() {
                    // The read-only log window swallows typed text.
                    return ConsoleAction::Redraw;
                }
                if !self.ui.is_visible() {
                    return ConsoleAction::None;
                }
                let outcome = self.ui.handle_input(ConsoleInput::Text(text.clone()));
                self.after_ui(outcome, host)
            }
            InputEvent::Key {
                key,
                pressed,
                repeat,
            } => self.handle_key(*key, *pressed, *repeat, host),
            InputEvent::MouseWheel { delta_y } => {
                if !self.visible() {
                    return ConsoleAction::None;
                }
                // 3 lines per wheel notch (`delta_y` is in notches).
                let count = (*delta_y * WHEEL_LINES_PER_NOTCH as f64).abs().round();
                let lines = if count.is_finite() && count >= 1.0 {
                    count as usize
                } else if *delta_y == 0.0 {
                    0
                } else {
                    1
                };
                if lines > 0 {
                    let log_only = self.log_ui.is_visible() && !self.ui.is_visible();
                    if *delta_y < 0.0 {
                        if log_only {
                            self.log_ui.scroll_up(lines);
                        } else {
                            self.ui.scroll_up(lines);
                        }
                    } else {
                        if log_only {
                            self.log_ui.scroll_down(lines);
                        } else {
                            self.ui.scroll_down(lines);
                        }
                    }
                }
                ConsoleAction::Redraw
            }
            InputEvent::MouseButton { .. }
            | InputEvent::MouseMoved { .. }
            | InputEvent::MouseDelta { .. } => {
                if self.visible() {
                    ConsoleAction::Redraw
                } else {
                    ConsoleAction::None
                }
            }
            _ => ConsoleAction::None,
        }
    }

    fn handle_key(
        &mut self,
        key: Key,
        pressed: bool,
        repeat: bool,
        host: &mut dyn ConsoleHost,
    ) -> ConsoleAction {
        match key {
            Key::ControlLeft | Key::ControlRight => self.ctrl_down = pressed,
            Key::ShiftLeft | Key::ShiftRight => self.shift_down = pressed,
            _ => {}
        }
        let command_visible = self.ui.is_visible();
        let log_visible = self.log_ui.is_visible();
        self.swallow_text = false;
        if key == Key::Backquote {
            if !pressed || repeat {
                return if self.visible() {
                    ConsoleAction::Redraw
                } else {
                    ConsoleAction::None
                };
            }
            // The key press that opens/closes a console window must not also
            // type its character (`\`` / `~`) into the input line.
            self.swallow_text = true;
            return if self.shift_down {
                self.toggle_log_window()
            } else {
                self.toggle_command_console()
            };
        }
        if key == Key::F10 {
            if !pressed || repeat {
                return if self.visible() {
                    ConsoleAction::Redraw
                } else {
                    ConsoleAction::None
                };
            }
            self.swallow_text = false;
            return self.toggle_command_console();
        }
        if log_visible && !command_visible {
            if !pressed {
                return ConsoleAction::Redraw;
            }
            return match key {
                Key::Escape if !repeat => {
                    self.log_ui.close();
                    ConsoleAction::CloseRequested
                }
                Key::PageUp => {
                    self.log_ui.scroll_up(self.log_ui.page_lines);
                    ConsoleAction::Redraw
                }
                Key::PageDown => {
                    self.log_ui.scroll_down(self.log_ui.page_lines);
                    ConsoleAction::Redraw
                }
                Key::ArrowUp => {
                    self.log_ui.scroll_up(1);
                    ConsoleAction::Redraw
                }
                Key::ArrowDown => {
                    self.log_ui.scroll_down(1);
                    ConsoleAction::Redraw
                }
                Key::Home => {
                    let total = self.log_line_count();
                    self.log_ui
                        .scroll_to_top(total, self.log_view_rows.get().max(1));
                    ConsoleAction::Redraw
                }
                Key::End => {
                    self.log_ui.scroll_to_bottom();
                    ConsoleAction::Redraw
                }
                // Any other key is swallowed while the log window is open.
                _ => ConsoleAction::Redraw,
            };
        }
        if !command_visible {
            return ConsoleAction::None;
        }
        if !pressed {
            return ConsoleAction::Redraw;
        }
        match key {
            Key::Escape if !repeat => {
                let outcome = self.ui.handle_input(ConsoleInput::Escape);
                self.after_ui(outcome, host)
            }
            Key::Enter | Key::NumpadEnter if !repeat => {
                let outcome = self.ui.handle_input(ConsoleInput::Enter);
                self.after_ui(outcome, host)
            }
            Key::Tab => {
                if self.ui.completions().is_empty() {
                    self.refresh_completions();
                }
                let _ = self.ui.handle_input(ConsoleInput::Tab);
                ConsoleAction::Redraw
            }
            Key::KeyC if self.ctrl_down && !repeat => {
                let _ = self.ui.handle_input(ConsoleInput::Copy);
                let buffer = self.ui.buffer().to_owned();
                host.set_clipboard(&buffer);
                ConsoleAction::Redraw
            }
            Key::KeyV if self.ctrl_down && !repeat => {
                let clip = host.clipboard().unwrap_or_default();
                let outcome = self.ui.handle_input(ConsoleInput::Paste(clip));
                self.after_ui(outcome, host)
            }
            Key::Backspace => self.map_edit(ConsoleInput::Backspace),
            Key::Delete => self.map_edit(ConsoleInput::Delete),
            Key::ArrowLeft => self.map_edit(ConsoleInput::Left),
            Key::ArrowRight => self.map_edit(ConsoleInput::Right),
            Key::Home => self.map_edit(ConsoleInput::Home),
            Key::End => self.map_edit(ConsoleInput::End),
            Key::ArrowUp => self.map_nav(ConsoleInput::Up),
            Key::ArrowDown => self.map_nav(ConsoleInput::Down),
            Key::PageUp => self.map_edit(ConsoleInput::PageUp),
            Key::PageDown => self.map_edit(ConsoleInput::PageDown),
            // Modifier keys and any other key are swallowed while the
            // console is open.
            _ => ConsoleAction::Redraw,
        }
    }

    /// Plain Backquote / F10: toggle the command console (closes the log
    /// window when opening it).
    fn toggle_command_console(&mut self) -> ConsoleAction {
        if self.ui.is_visible() {
            self.ui.close();
            return ConsoleAction::CloseRequested;
        }
        if self.log_ui.is_visible() {
            self.log_ui.close();
        }
        self.ui.open();
        ConsoleAction::Redraw
    }

    /// Shift+Backquote: toggle the read-only log window (closes the command
    /// console when opening it).
    fn toggle_log_window(&mut self) -> ConsoleAction {
        if self.log_ui.is_visible() {
            self.log_ui.close();
            return ConsoleAction::CloseRequested;
        }
        if self.ui.is_visible() {
            self.ui.close();
        }
        self.log_ui.open();
        self.sync_log();
        ConsoleAction::Redraw
    }

    fn log_line_count(&self) -> usize {
        self.log_cache.borrow().lines.len()
    }

    fn map_edit(&mut self, input: ConsoleInput) -> ConsoleAction {
        let _ = self.ui.handle_input(input);
        self.refresh_completions();
        ConsoleAction::Redraw
    }

    /// Up/Down: a history recall refreshes the suggestions for the recalled
    /// line; suggestion navigation keeps the Up/Down-highlighted row.
    fn map_nav(&mut self, input: ConsoleInput) -> ConsoleAction {
        let _ = self.ui.handle_input(input);
        if !self.ui.suggestion_selected() {
            self.refresh_completions();
        }
        ConsoleAction::Redraw
    }

    fn after_ui(&mut self, outcome: ConsoleOutcome, host: &mut dyn ConsoleHost) -> ConsoleAction {
        match outcome {
            ConsoleOutcome::Ignored => ConsoleAction::None,
            ConsoleOutcome::Close => ConsoleAction::CloseRequested,
            ConsoleOutcome::Changed => {
                self.refresh_completions();
                ConsoleAction::Redraw
            }
            ConsoleOutcome::Submit(line) => {
                let quit = self.execute_line(&line, host);
                self.save_history();
                if quit {
                    ConsoleAction::QuitRequested
                } else {
                    ConsoleAction::Redraw
                }
            }
        }
    }

    fn save_history(&self) {
        let Some(path) = &self.history_path else {
            return;
        };
        let mut lines: Vec<&str> = self.ui.history().iter().map(String::as_str).collect();
        if lines.len() > HISTORY_FILE_LINES {
            lines.drain(..lines.len() - HISTORY_FILE_LINES);
        }
        let mut text = lines.join("\n");
        text.push('\n');
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(error) = std::fs::write(path, text) {
            log::debug!(
                target: "gwe_console",
                "history save {}: {error}",
                path.display()
            );
        }
    }

    // ---- suggestions / hints ------------------------------------------------

    fn refresh_completions(&mut self) {
        let items = self.suggestions();
        if items.is_empty() {
            self.ui.clear_completions();
        } else {
            self.ui.set_completions(items);
        }
    }

    /// Suggestion rows (text + detail) for the word under the cursor:
    /// commands / cvars in the first position, cvar names after `set`/`get`/
    /// `toggle`/`reset` (`toggle`: bool cvars only), value domains after
    /// `set <cvar> ` or a direct `<cvar> ` assignment (enums in declaration
    /// order, bool `0`/`1`), `exec` files; capped at 32 rows. See
    /// [`console_suggest::suggestions`].
    ///
    /// Plan 85 C3: only the registry snapshot is taken under the CVars lock;
    /// the whole search (command / cvar matching, the `exec` directory scan,
    /// sorting and the 32-row cap) runs on the copy outside the lock, so no
    /// filesystem access or sorting happens while the shared mutex is held.
    pub fn suggestions(&self) -> Vec<Suggestion> {
        let cvars = self.lock_cvars().clone();
        console_suggest::suggestions(
            &self.commands,
            &cvars,
            self.exec_root.as_deref(),
            self.ui.buffer(),
            self.ui.cursor(),
        )
    }

    /// Candidate texts of [`ConsoleApp::suggestions`].
    pub fn completion_candidates(&self) -> Vec<String> {
        self.suggestions().into_iter().map(|s| s.text).collect()
    }

    /// Context hint line for the current input (expected argument type /
    /// value domain and the cvar's current value); `None` = generic key
    /// hints. See [`console_suggest::hint`]. The registry snapshot is taken
    /// under the CVars lock, the hint itself is built outside it.
    pub fn hint_line(&self) -> Option<String> {
        let cvars = self.lock_cvars().clone();
        console_suggest::hint(&self.commands, &cvars, self.ui.buffer(), self.ui.cursor())
    }

    // ---- UI ------------------------------------------------------------------

    /// Visible log rows for the viewport: panel height is `con_height`
    /// (fraction of the viewport height, clamped `0.1..=0.9`) and the chrome
    /// / row height scale with `con_font_scale`; both read here so cvar
    /// changes apply live (the panel rebuild key in `overlays_ui` includes
    /// them).
    fn visible_rows_for(&self, log_window: bool, viewport: [f32; 2]) -> usize {
        let scale = UiScale::from_viewport(viewport, 1.0).scale;
        let metrics = ConsoleMetrics::from_font_scale(self.font_scale());
        let chrome = if log_window {
            metrics.log_chrome()
        } else {
            metrics.command_chrome()
        };
        let height = self.height_fraction();
        let avail = viewport[1].max(1.0) * height / scale;
        let rows = ((avail - chrome) / metrics.row_height).floor();
        if rows.is_finite() {
            (rows as i64).clamp(3, 64) as usize
        } else {
            12
        }
    }

    /// Console panel model for `viewport` (physical pixels): the visible log
    /// window, input line, caret, suggestion popup and context hint.
    pub fn console_model(&self, viewport: [f32; 2]) -> ConsoleModel {
        let rows = self.visible_rows_for(false, viewport);
        let (start, end) = ConsoleUiState::window(self.log.len(), rows, self.ui.scroll());
        let hints = self
            .hint_line()
            .unwrap_or_else(|| DEFAULT_CONSOLE_HINTS.to_owned());
        ConsoleModel {
            title: "GWE console".to_owned(),
            lines: self.log[start..end.min(self.log.len())].to_vec(),
            rows,
            input: self.ui.buffer().to_owned(),
            cursor: self.ui.cursor(),
            completions: self.ui.completions().to_vec(),
            completion_index: self.ui.completion_index(),
            hints,
            font_scale: self.font_scale(),
        }
    }

    /// Log window model for `viewport`: syncs new engine log lines from the
    /// capture ring first (`since(seq)`), then windows the visible rows.
    pub fn log_window_model(&self, viewport: [f32; 2]) -> LogWindowModel {
        self.sync_log();
        let rows = self.visible_rows_for(true, viewport);
        self.log_view_rows.set(rows);
        let cache = self.log_cache.borrow();
        let total = cache.lines.len();
        let (start, end) = self.log_ui.window(total, rows);
        let hints = format!("{total} line(s)  PGUP/PGDN wheel scroll  ESC close");
        LogWindowModel {
            title: LOG_WINDOW_TITLE.to_owned(),
            lines: cache.lines[start..end.min(total)].to_vec(),
            rows,
            hints,
            font_scale: self.font_scale(),
        }
    }

    /// Builds the command console panel into `tree`; `None` when the command
    /// console is closed (nothing built, zero pages uploaded).
    pub fn build_ui(
        &self,
        tree: &mut UiTree,
        parent: NodeId,
        viewport: [f32; 2],
    ) -> Option<ConsoleNodes> {
        if !self.ui.is_visible() {
            return None;
        }
        Some(build_console(tree, parent, &self.console_model(viewport)))
    }

    /// Builds the read-only log window into `tree`; `None` when it is closed.
    pub fn build_log_ui(
        &self,
        tree: &mut UiTree,
        parent: NodeId,
        viewport: [f32; 2],
    ) -> Option<LogWindowNodes> {
        if !self.log_ui.is_visible() {
            return None;
        }
        Some(build_log_window(
            tree,
            parent,
            &self.log_window_model(viewport),
        ))
    }
}
