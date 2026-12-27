//! Command registry, `ConsoleHost` trait and command-line tokenizer of the
//! in-game console (split out of `console_app.rs`; re-exported there).

use std::rc::Rc;

use gwe_ui::ConsoleLineKind;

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

    /// Typed mandatory failure of the last command, if any (plan 85 C1):
    /// the loader data — not the printed output text — says the command must
    /// stop a batch sequence, e.g. `load <slot>` restored the slot but its
    /// Lua `on_load` hooks failed. The dispatcher takes (clears) it after
    /// every command: a strict/batch sequence stops with it, the interactive
    /// console only clears it. `None` = no mandatory failure.
    fn take_mandatory_failure(&mut self) -> Option<String> {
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

/// Commands implemented inside [`ConsoleApp`]: `(name, usage, one-line help)`.
const BUILTIN_COMMANDS: &[(&str, &str, &str)] = &[
    ("help", "help [command|cvar]", "list commands or describe one"),
    ("cvars", "cvars [filter]", "list cvars"),
    ("get", "get <cvar>", "print a cvar value"),
    ("set", "set <cvar> <value...>", "set a cvar value"),
    ("toggle", "toggle <cvar>", "flip a bool cvar"),
    ("reset", "reset <cvar|all>", "restore defaults"),
    ("save", "save [slot]", "write archive cvars (no slot) or the world save to <slot>"),
    ("echo", "echo <text...>", "print text"),
    ("clear", "clear", "clear the console log"),
    ("quit", "quit", "exit the game"),
    ("exit", "exit", "alias of quit"),
    ("lua", "lua <lua code>", "run a Lua snippet in the loaded VM"),
    ("exec", "exec <file>", "run console commands from a file (one per line)"),
];

/// Argument domains printed by `help <command>` for built-ins with cvar
/// arguments (`(command, text)`).
pub(crate) const BUILTIN_ARG_DOMAINS: &[(&str, &str)] = &[
    (
        "set",
        "<cvar> any cvar name (TAB lists), <value> the cvar's value domain: bool 0|1 (true|false), enum names, int/float within the range, string",
    ),
    ("get", "<cvar> any cvar name (TAB lists)"),
    ("toggle", "<cvar> a bool cvar (TAB lists bool cvars only)"),
    ("reset", "<cvar> any cvar name, or `all`"),
    ("exec", "<file> path relative to the game root (or absolute), TAB lists *.cfg / *.txt / *.ltx"),
    ("help", "[command|cvar] a command name or cvar name"),
    ("lua", "<lua code> everything after `lua ` is evaluated in the Lua VM"),
    ("echo", "<text...> printed back verbatim"),
];

/// Recognised subsystem commands: listed by `help` and completed by Tab; the
/// action itself comes from [`ConsoleHost::execute_external`].
pub const EXTERNAL_COMMANDS: &[(&str, &str)] = &[
    ("stats", "stats â€” frame / pass timing report"),
    ("profile", "profile on|off|metrics â€” profiler control"),
    ("cam", "cam x y z yaw pitch â€” camera override"),
    ("weather", "weather <name> â€” load a weather preset (`dynamic ...` / `visual ...` tune the integration)"),
    ("time", "time <hour> â€” set the time of day"),
    ("clouds", "clouds ... â€” cloud layer settings"),
    ("water", "water ... â€” water settings"),
    ("net", "net status - network session (role, peers, RTT, packets/s, drops)"),
    ("load", "load <slot> - load a world save from appdata/saves/<slot>.gwesave"),
    ("saves", "saves [delete <slot>] - list world save slots (metadata/preview) or delete one"),
    ("savemenu", "savemenu [on|off|toggle] - open / close the save / load menu panel"),
    ("cutaway", "cutaway ... â€” cutaway / occlusion settings"),
    ("registry_list", "registry_list [prefix] â€” list the domain registries of the registry hub (set/name, records, owners)"),
    ("registry_owner", "registry_owner <registry> [key] â€” owner of a registry record (or the owners of the whole registry)"),
];

/// One command of the console.
pub struct CommandEntry {
    /// Lowercase command name.
    pub name: String,
    /// Argument usage (`set <cvar> <value...>`); empty when the help line
    /// already carries it.
    pub usage: String,
    /// One-line help.
    pub help: String,
    /// Application handler (`None` for built-ins / recognition-only commands).
    pub handler: Option<CommandHandler>,
}

/// Splits an `EXTERNAL_COMMANDS` entry (`"usage â€” help"`) into its usage and
/// help parts.
fn split_external_help(help: &str) -> (String, String) {
    match help.split_once(" â€” ") {
        Some((usage, rest)) => (usage.trim().to_owned(), rest.trim().to_owned()),
        None => (String::new(), help.to_owned()),
    }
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
        for (name, usage, help) in BUILTIN_COMMANDS {
            registry.entries.push(CommandEntry {
                name: (*name).to_owned(),
                usage: (*usage).to_owned(),
                help: (*help).to_owned(),
                handler: None,
            });
        }
        for (name, help) in EXTERNAL_COMMANDS {
            let (usage, help) = split_external_help(help);
            registry.entries.push(CommandEntry {
                name: (*name).to_owned(),
                usage,
                help,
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
            usage: String::new(),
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
        BUILTIN_COMMANDS.iter().any(|(n, _, _)| *n == key)
    }
}

