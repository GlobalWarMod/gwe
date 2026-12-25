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


use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::MutexGuard;

use gwe_core::{CVars, SharedCVars};
use gwe_platform::{InputEvent, Key};
use gwe_ui::{
    build_console, ConsoleInput, ConsoleLine, ConsoleLineKind, ConsoleModel, ConsoleNodes,
    ConsoleOutcome, ConsoleUiState, NodeId, UiTree, UiScale,
};

/// Default number of log lines kept in memory.
pub const DEFAULT_LOG_LINES: usize = 512;
/// History lines persisted to `appdata/gwe_console_history.txt`.
pub const HISTORY_FILE_LINES: usize = 100;
/// Maximum `exec` nesting depth.
pub const MAX_EXEC_DEPTH: usize = 4;
/// Console panel target height as a fraction of the viewport height.
pub const CONSOLE_HEIGHT_FRACTION: f32 = 0.4;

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

/// Splits one console line into commands (`;` separated), each a list of
/// tokens: whitespace separates tokens, `"..."` keeps whitespace / `;` / `//`
/// literal (`\"` and `\\` escape inside quotes), `//` starts a comment to the
/// end of the line. Empty commands are dropped.
pub fn tokenize_line(line: &str) -> Vec<Vec<String>> {
    let chars: Vec<char> = line.chars().collect();
    let mut commands: Vec<Vec<String>> = Vec::new();
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quoted = false;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        i += 1;
        if quoted {
            match ch {
                '"' => quoted = false,
                '\\' if i < chars.len() && matches!(chars[i], '"' | '\\') => {
                    current.push(chars[i]);
                    i += 1;
                }
                other => current.push(other),
            }
            continue;
        }
        match ch {
            '"' => {
                quoted = true;
                in_token = true;
            }
            ';' => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
                if !tokens.is_empty() {
                    commands.push(std::mem::take(&mut tokens));
                }
            }
            '/' if chars.get(i) == Some(&'/') => break,
            c if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            other => {
                current.push(other);
                in_token = true;
            }
        }
    }
    if in_token {
        tokens.push(current);
    }
    if !tokens.is_empty() {
        commands.push(tokens);
    }
    commands
}

/// Application callbacks the console cannot implement itself.
///
/// Every method has a safe default: `lua` reports "not available yet",
/// `execute_external` returns `None` (also reported as "not available yet"),
/// `log` is a no-op and the clipboard falls back to the console's internal
/// buffer.
pub trait ConsoleHost {
    /// Runs `lua <code>` in the loaded Lua VM; returns the captured output
    /// (printed in the console, may be multi-line) or an error message.
    fn lua(&mut self, code: &str) -> Result<String, String> {
        let _ = code;
        Err("lua: not available yet".to_owned())
    }

    /// Runs a recognition-only subsystem command (`stats`, `profile`, `cam`,
    /// `weather`, `time`, `clouds`, `water`, `cutaway`). `None` = not wired
    /// yet (the console prints "`<name>` is not available yet").
    fn execute_external(&mut self, name: &str, args: &[String]) -> Option<Result<String, String>> {
        let _ = (name, args);
        None
    }

    /// Receives every console output line (host `log::info!` / stdout).
    fn log(&mut self, line: &str, kind: ConsoleLineKind) {
        let _ = (line, kind);
    }

    /// OS clipboard text for Ctrl+V (`None` = no OS clipboard; the console
    /// pastes its internal buffer instead).
    fn clipboard(&mut self) -> Option<String> {
        None
    }

    /// Receives Ctrl+C copies (OS clipboard write when available).
    fn set_clipboard(&mut self, text: &str) {
        let _ = text;
    }
}

/// Handler of an application-registered console command.
pub type CommandHandler = Rc<dyn Fn(&mut dyn ConsoleHost, &[String]) -> Result<String, String>>;

/// Commands implemented inside [`ConsoleApp`].
const BUILTIN_COMMANDS: &[(&str, &str)] = &[
    ("help", "help [command] — list commands or describe one"),
    ("cvars", "cvars [filter] — list cvars"),
    ("get", "get <cvar> — print a cvar value"),
    ("set", "set <cvar> <value...> — set a cvar value"),
    ("toggle", "toggle <cvar> — flip a bool cvar"),
    ("reset", "reset <cvar|all> — restore defaults"),
    ("save", "save — write archive cvars to appdata/gwe_settings.ltx"),
    ("echo", "echo <text...> — print text"),
    ("clear", "clear — clear the console log"),
    ("quit", "quit — exit the game"),
    ("exit", "exit — alias of quit"),
    ("lua", "lua <code> — run a Lua snippet in the loaded VM"),
    ("exec", "exec <file> — run console commands from a file (one per line)"),
];

/// Recognised subsystem commands: listed by `help` and completed by Tab; the
/// action itself comes from [`ConsoleHost::execute_external`].
pub const EXTERNAL_COMMANDS: &[(&str, &str)] = &[
    ("stats", "stats — frame / pass timing report"),
    ("profile", "profile on|off|metrics — profiler control"),
    ("cam", "cam x y z yaw pitch — camera override"),
    ("weather", "weather <name> — load a weather preset"),
    ("time", "time <hour> — set the time of day"),
    ("clouds", "clouds ... — cloud layer settings"),
    ("water", "water ... — water settings"),
    ("cutaway", "cutaway ... — cutaway / occlusion settings"),
];

/// One command of the console.
pub struct CommandEntry {
    /// Lowercase command name.
    pub name: String,
    /// One-line help.
    pub help: String,
    /// Application handler (`None` for built-ins / recognition-only commands).
    pub handler: Option<CommandHandler>,
}

/// Registry of console commands (names are case-insensitive, stored lowercase).
#[derive(Default)]
pub struct CommandRegistry {
    entries: Vec<CommandEntry>,
}

impl CommandRegistry {
    /// Registry with every built-in command and every recognised subsystem
    /// command (`stats`, `profile`, `cam`, `weather`, `time`, `clouds`,
    /// `water`, `cutaway`).
    pub fn with_builtins() -> Self {
        let mut registry = Self::default();
        for (name, help) in BUILTIN_COMMANDS.iter().chain(EXTERNAL_COMMANDS.iter()) {
            registry.entries.push(CommandEntry {
                name: (*name).to_owned(),
                help: (*help).to_owned(),
                handler: None,
            });
        }
        registry
    }

    /// Registers (or replaces) an application command.
    pub fn register<F>(&mut self, name: &str, help: &str, handler: F)
    where
        F: Fn(&mut dyn ConsoleHost, &[String]) -> Result<String, String> + 'static,
    {
        let key = name.trim().to_ascii_lowercase();
        let entry = CommandEntry {
            name: key.clone(),
            help: help.to_owned(),
            handler: Some(Rc::new(handler)),
        };
        match self.entries.iter_mut().find(|e| e.name == key) {
            Some(existing) => *existing = entry,
            None => self.entries.push(entry),
        }
    }

    /// Entry of `name` (case-insensitive).
    pub fn entry(&self, name: &str) -> Option<&CommandEntry> {
        let key = name.trim().to_ascii_lowercase();
        self.entries.iter().find(|e| e.name == key)
    }

    /// Whether `name` is a command (built-in, external or registered).
    pub fn contains(&self, name: &str) -> bool {
        self.entry(name).is_some()
    }

    /// Application handler of `name`, if any.
    pub fn handler(&self, name: &str) -> Option<CommandHandler> {
        self.entry(name).and_then(|e| e.handler.clone())
    }

    /// Every entry in registration order (built-ins, externals, then
    /// application commands).
    pub fn entries(&self) -> &[CommandEntry] {
        &self.entries
    }

    /// Whether `name` is implemented inside [`ConsoleApp`].
    pub fn is_builtin(name: &str) -> bool {
        let key = name.trim().to_ascii_lowercase();
        BUILTIN_COMMANDS.iter().any(|(n, _)| *n == key)
    }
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
    ctrl_down: bool,
    swallow_text: bool,
    /// Increments on every visible change of the console (log line, open /
    /// close, input edit): the UI panel rebuilds only when it changed.
    revision: u64,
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
            swallow_text: false,
            revision: 0,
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

    /// Log lines (oldest first).
    pub fn log(&self) -> &[ConsoleLine] {
        &self.log
    }

    /// Console is open.
    pub fn visible(&self) -> bool {
        self.ui.is_visible()
    }

    /// Opens the console panel.
    pub fn open(&mut self) {
        if !self.ui.is_visible() {
            self.ui.open();
            self.revision += 1;
        }
    }

    /// Closes the console panel.
    pub fn close(&mut self) {
        if self.ui.is_visible() {
            self.ui.close();
            self.revision += 1;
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
        self.revision += 1;
    }

    /// Revision of the visible console state: bumps on every log line, open /
    /// close and input edit (the UI panel rebuilds only when it changed).
    pub fn revision(&self) -> u64 {
        self.revision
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
    pub fn execute_line(&mut self, line: &str, host: &mut dyn ConsoleHost) -> bool {
        self.execute_line_depth(line, host, 0)
    }

    fn execute_line_depth(&mut self, line: &str, host: &mut dyn ConsoleHost, depth: usize) -> bool {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return false;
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
                "quit" | "exit" => return true,
                _ => {}
            }
            match self.dispatch(&lower, name, &args, host, depth) {
                Ok(text) => self.push_output(&text, ConsoleLineKind::Ok, host),
                Err(text) => self.push_output(&text, ConsoleLineKind::Error, host),
            }
        }
        false
    }

    fn dispatch(
        &mut self,
        lower: &str,
        raw_name: &str,
        args: &[String],
        host: &mut dyn ConsoleHost,
        depth: usize,
    ) -> Result<String, String> {
        if let Some(handler) = self.commands.handler(lower) {
            return handler(host, args);
        }
        if CommandRegistry::is_builtin(lower) {
            return self.run_builtin(lower, args, host, depth);
        }
        if self.commands.contains(lower) {
            return match host.execute_external(lower, args) {
                Some(result) => result,
                None => Err(format!("`{lower}` is not available yet")),
            };
        }
        if self.lock_cvars().contains(raw_name) {
            return if args.is_empty() {
                self.builtin_get(raw_name)
            } else {
                self.cvar_set(raw_name, &args.join(" "))
            };
        }
        let _ = raw_name;
        Err(format!(
            "unknown command `{lower}`. Type `help` for a list of commands."
        ))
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
            "exec" => {
                let file = args.first().ok_or("usage: exec <file>")?;
                self.exec_file(file, host, depth)
            }
            other => Err(format!("unknown command `{other}`")),
        }
    }

    fn builtin_help(&self, args: &[String]) -> Result<String, String> {
        let Some(target) = args.first() else {
            let mut out = String::from("commands:\n");
            for entry in self.commands.entries() {
                out.push_str(&format!("  {:<10} {}\n", entry.name, entry.help));
            }
            out.push_str("  <cvar>     print a cvar value (<cvar> <value> sets it)\n");
            out.push_str("cvars: type `cvars [filter]` to list them");
            return Ok(out);
        };
        let key = target.to_ascii_lowercase();
        if let Some(entry) = self.commands.entry(&key) {
            return Ok(format!("{} — {}", entry.name, entry.help));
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
    ) -> Result<String, String> {
        if depth >= MAX_EXEC_DEPTH {
            return Err("exec: recursion limit reached".to_owned());
        }
        let raw = PathBuf::from(file);
        let path = if raw.is_absolute() {
            raw
        } else {
            match &self.exec_root {
                Some(root) => root.join(raw),
                None => return Err(format!("exec: relative path '{file}' needs a configured root")),
            }
        };
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("exec {}: {error}", path.display()))?;
        let mut lines = 0usize;
        for line in text.lines() {
            lines += 1;
            if self.execute_line_depth(line, host, depth + 1) {
                return Ok(format!("exec {}: {lines} line(s), quit requested", path.display()));
            }
        }
        Ok(format!("exec {}: {lines} line(s)", path.display()))
    }

    // ---- input ---------------------------------------------------------------

    /// Maps a platform input event onto the console.
    ///
    /// While the console is visible every event is consumed (`Redraw` /
    /// `CloseRequested` / `QuitRequested`); while it is closed only the
    /// toggle keys (`` ` `` / `~` = `Backquote`, F10) and typing text open it,
    /// everything else returns [`ConsoleAction::None`] so the game keeps the
    /// event.
    pub fn handle_input(&mut self, event: &InputEvent, host: &mut dyn ConsoleHost) -> ConsoleAction {
        let action = self.handle_input_inner(event, host);
        if action != ConsoleAction::None {
            self.revision += 1;
        }
        action
    }

    fn handle_input_inner(
        &mut self,
        event: &InputEvent,
        host: &mut dyn ConsoleHost,
    ) -> ConsoleAction {
        match event {
            InputEvent::Text(text) => {
                // Swallow only the toggle key's own character (` or ~) — never
                // the first character the user actually types.
                if self.swallow_text {
                    self.swallow_text = false;
                    if text == "`" || text == "~" {
                        return ConsoleAction::Redraw;
                    }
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
                if !self.ui.is_visible() {
                    return ConsoleAction::None;
                }
                let lines = (*delta_y).abs().ceil().max(1.0) as usize;
                if *delta_y < 0.0 {
                    self.ui.scroll_up(lines);
                } else if *delta_y > 0.0 {
                    self.ui.scroll_down(lines);
                }
                ConsoleAction::Redraw
            }
            InputEvent::MouseButton { .. }
            | InputEvent::MouseMoved { .. }
            | InputEvent::MouseDelta { .. } => {
                if self.ui.is_visible() {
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
        if matches!(key, Key::ControlLeft | Key::ControlRight) {
            self.ctrl_down = pressed;
        }
        let visible = self.ui.is_visible();
        if matches!(key, Key::Backquote | Key::F10) {
            if !pressed || repeat {
                return if visible {
                    ConsoleAction::Redraw
                } else {
                    ConsoleAction::None
                };
            }
            // The key press that opens/closes the console must not also type
            // its character (`\`` / `~`) into the input line.
            self.swallow_text = matches!(key, Key::Backquote);
            let outcome = self.ui.handle_input(ConsoleInput::Toggle);
            return match outcome {
                ConsoleOutcome::Close => ConsoleAction::CloseRequested,
                _ => ConsoleAction::Redraw,
            };
        }
        if !visible {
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
            Key::ArrowUp => self.map_edit(ConsoleInput::Up),
            Key::ArrowDown => self.map_edit(ConsoleInput::Down),
            Key::PageUp => self.map_edit(ConsoleInput::PageUp),
            Key::PageDown => self.map_edit(ConsoleInput::PageDown),
            // Any other key is swallowed while the console is open.
            _ => ConsoleAction::Redraw,
        }
    }

    fn map_edit(&mut self, input: ConsoleInput) -> ConsoleAction {
        let _ = self.ui.handle_input(input);
        self.refresh_completions();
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

    // ---- completion ----------------------------------------------------------

    fn refresh_completions(&mut self) {
        let candidates = self.completion_candidates();
        if candidates.is_empty() {
            self.ui.clear_completions();
        } else {
            self.ui.set_completions(candidates);
        }
    }

    /// Completion candidates for the word under the cursor: command names +
    /// cvar names in the first position, cvar names after `get`/`set`/
    /// `toggle`/`reset`; capped at 32 names, sorted.
    pub fn completion_candidates(&self) -> Vec<String> {
        let buffer = self.ui.buffer();
        let cursor = self.ui.cursor().min(buffer.len());
        if !buffer.is_char_boundary(cursor) {
            return Vec::new();
        }
        let before = &buffer[..cursor];
        let token_start = before
            .rfind(char::is_whitespace)
            .map(|i| i + 1)
            .unwrap_or(0);
        let token = before[token_start..].to_ascii_lowercase();
        let words: Vec<&str> = before[..token_start].split_whitespace().collect();
        let mut out: Vec<String> = Vec::new();
        let mut push = |name: &str, out: &mut Vec<String>| {
            if name.to_ascii_lowercase().starts_with(&token) && !out.iter().any(|n| n == name) {
                out.push(name.to_owned());
            }
        };
        let list_cvars = |out: &mut Vec<String>, push: &mut dyn FnMut(&str, &mut Vec<String>)| {
            for row in self.lock_cvars().list(None) {
                push(&row.name, out);
            }
        };
        match words.len() {
            0 => {
                for entry in self.commands.entries() {
                    push(&entry.name, &mut out);
                }
                list_cvars(&mut out, &mut push);
            }
            1 if matches!(
                words[0].to_ascii_lowercase().as_str(),
                "get" | "set" | "toggle" | "reset"
            ) =>
            {
                list_cvars(&mut out, &mut push);
            }
            _ => {}
        }
        out.sort();
        out.truncate(32);
        out
    }

    // ---- UI ------------------------------------------------------------------

    fn visible_rows(&self, viewport: [f32; 2]) -> usize {
        let scale = UiScale::from_viewport(viewport, 1.0).scale;
        let chrome = 2.0 * gwe_ui::console::CONSOLE_PADDING
            + gwe_ui::console::CONSOLE_HEADER_HEIGHT
            + gwe_ui::console::CONSOLE_INPUT_HEIGHT
            + gwe_ui::console::CONSOLE_HINT_HEIGHT
            + 3.0 * gwe_ui::console::CONSOLE_GAP;
        // Panel height: the `con_height` cvar (fraction of the viewport
        // height, default 0.4); read on every call so `set con_height 0.6`
        // applies live.
        let height = self
            .lock_cvars()
            .get_f32("con_height")
            .unwrap_or(CONSOLE_HEIGHT_FRACTION);
        let avail = viewport[1].max(1.0) * height / scale;
        let rows = ((avail - chrome) / gwe_ui::console::CONSOLE_ROW_HEIGHT).floor();
        if rows.is_finite() {
            (rows as i64).clamp(3, 40) as usize
        } else {
            12
        }
    }

    /// Console panel model for `viewport` (physical pixels): the visible log
    /// window, input line, caret and completion popup.
    pub fn console_model(&self, viewport: [f32; 2]) -> ConsoleModel {
        let rows = self.visible_rows(viewport);
        let (start, end) = ConsoleUiState::window(self.log.len(), rows, self.ui.scroll());
        ConsoleModel {
            title: "GWE console".to_owned(),
            lines: self.log[start..end.min(self.log.len())].to_vec(),
            rows,
            input: self.ui.buffer().to_owned(),
            cursor: self.ui.cursor(),
            completions: self.ui.completions().to_vec(),
            completion_index: self.ui.completion_index(),
            hints: "TAB complete  UP/DOWN history  PGUP/PGDN scroll  ENTER run  ESC close"
                .to_owned(),
        }
    }

    /// Builds the console panel into `tree`; `None` when the console is
    /// closed (nothing built, zero pages uploaded).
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
}

