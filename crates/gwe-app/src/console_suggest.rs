//! Suggestion rows and the context hint line of the command console
//! (type-aware completion).
//!
//! [`suggestions`] returns the candidates for the word under the cursor:
//!
//! * first word: command names (detail: usage + help) and cvar names
//!   (detail: `[kind] = current  help`), sorted and capped at
//!   [`MAX_SUGGESTIONS`];
//! * `set` / `get` / `reset` first argument: cvar names (`toggle`: bool
//!   cvars only, `reset` also `all`);
//! * `set <cvar> <value>` and the direct `<cvar> <value>` shorthand: value
//!   domain candidates — enum values in declaration order, bool `0` / `1`;
//!   int / float / string have no fixed candidates (the hint line shows the
//!   range);
//! * `exec <file>`: `*.cfg` / `*.txt` / `*.ltx` files of the game root and
//!   its `appdata/` directory.
//!
//! [`hint`] returns the footer hint for the same buffer: the expected
//! argument type / value domain and the current value of the addressed cvar
//! (e.g. `r_exposure: float 0.05..8  current 1 (default 1) — Exposure
//! multiplier`), or the command usage while the command name is still being
//! typed.

use std::path::Path;

use gwe_core::{CVarKind, CVars};
use gwe_ui::Suggestion;

use super::{CommandEntry, CommandRegistry};

/// Maximum number of suggestion rows returned (popup draws the first 8).
pub const MAX_SUGGESTIONS: usize = 32;

/// One-line description of a command for the popup detail column.
pub fn command_detail(entry: &CommandEntry) -> String {
    if entry.usage.is_empty() {
        entry.help.clone()
    } else {
        format!("{} — {}", entry.usage, entry.help)
    }
}

/// Detail tag of a cvar suggestion row.
pub fn cvar_detail(row: &gwe_core::CVarRow) -> String {
    format!("[{}] = {}  {}", row.kind, row.value, row.help)
}

/// Start of the token that ends at `cursor` in `buffer`: the byte index
/// right after the last Unicode whitespace of `buffer[..cursor]`, or `0`
/// when there is none.
///
/// The search walks characters backwards (`char_indices().rev()`) and
/// advances by the whitespace character's own UTF-8 length, so the result
/// is always a valid UTF-8 boundary — including after multi-byte whitespace
/// (U+00A0 no-break space, U+2003 EM SPACE, ...), where a byte `rfind + 1`
/// index would land inside the character and panic on slicing.
///
/// `None` when `cursor` is past the end of `buffer` or not a character
/// boundary; callers refuse such a cursor instead of slicing.
pub fn token_start(buffer: &str, cursor: usize) -> Option<usize> {
    if cursor > buffer.len() || !buffer.is_char_boundary(cursor) {
        return None;
    }
    Some(
        buffer[..cursor]
            .char_indices()
            .rev()
            .find(|(_, ch)| ch.is_whitespace())
            .map(|(i, ch)| i + ch.len_utf8())
            .unwrap_or(0),
    )
}

/// Splits `buffer[..cursor]` into `(head, token)`: the whitespace before the
/// token under the cursor and the token itself (both valid UTF-8 slices).
/// `None` for a cursor that is out of range or inside a character.
fn split_token(buffer: &str, cursor: usize) -> Option<(&str, &str)> {
    let start = token_start(buffer, cursor)?;
    let before = &buffer[..cursor];
    Some((&before[..start], &before[start..]))
}

fn push_unique(out: &mut Vec<Suggestion>, item: Suggestion) {
    if !out.iter().any(|existing| existing.text == item.text) {
        out.push(item);
    }
}

/// Value candidates of `name` for the typed `prefix` (enum values in
/// declaration order, bool `0` / `1`; empty for int/float/string).
pub fn value_suggestions(cvars: &CVars, name: &str, prefix: &str) -> Vec<Suggestion> {
    let Some(def) = cvars.def(name) else {
        return Vec::new();
    };
    let current = cvars.get(name).unwrap_or("");
    let lower = prefix.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut add = |text: &str, detail: &str| {
        if text.to_ascii_lowercase().starts_with(&lower) {
            out.push(Suggestion::new(text, detail));
        }
    };
    match def.kind {
        CVarKind::Bool => {
            let detail = format!(
                "bool 0|1 (true|false)  current {current} (default {})",
                def.default
            );
            add("0", &detail);
            add("1", &detail);
        }
        CVarKind::Enum(values) => {
            let detail = format!(
                "enum {}  current {current} (default {})",
                values.join("|"),
                def.default
            );
            for value in values {
                add(value, &detail);
            }
        }
        CVarKind::Int { .. }
        | CVarKind::Float { .. }
        | CVarKind::Str { .. }
        | CVarKind::StrBytes { .. } => {}
    }
    out
}

fn cvar_name_suggestions(
    cvars: &CVars,
    token: &str,
    bool_only: bool,
    out: &mut Vec<Suggestion>,
) {
    let token = token.to_ascii_lowercase();
    for row in cvars.list(None) {
        if !row.name.starts_with(&token) {
            continue;
        }
        if bool_only && cvars.def(&row.name).map(|d| d.kind) != Some(CVarKind::Bool) {
            continue;
        }
        push_unique(out, Suggestion::new(&row.name, cvar_detail(&row)));
    }
    out.sort_by(|a, b| a.text.cmp(&b.text));
}

fn exec_suggestions(exec_root: Option<&Path>, token: &str) -> Vec<Suggestion> {
    let Some(root) = exec_root else {
        return Vec::new();
    };
    let needle = token.replace('\\', "/").to_ascii_lowercase();
    let mut out = Vec::new();
    let mut scan = |dir: &Path, prefix: &str| {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            if !matches!(ext.as_deref(), Some("cfg" | "txt" | "ltx")) {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let candidate = format!("{prefix}{name}");
            if candidate.to_ascii_lowercase().starts_with(&needle) {
                out.push(Suggestion::new(candidate, "file"));
            }
        }
    };
    scan(root, "");
    scan(&root.join("appdata"), "appdata/");
    out.sort_by(|a, b| a.text.cmp(&b.text));
    out
}

/// Suggestion rows for the word under `cursor` in `buffer`.
pub fn suggestions(
    commands: &CommandRegistry,
    cvars: &CVars,
    exec_root: Option<&Path>,
    buffer: &str,
    cursor: usize,
) -> Vec<Suggestion> {
    let cursor = cursor.min(buffer.len());
    let Some((head, token)) = split_token(buffer, cursor) else {
        return Vec::new();
    };
    let token_lower = token.to_ascii_lowercase();
    let words: Vec<String> = head
        .split_whitespace()
        .map(|w| w.to_ascii_lowercase())
        .collect();
    let mut out = Vec::new();
    match words.len() {
        0 => {
            for entry in commands.entries() {
                if entry.name.starts_with(&token_lower) {
                    push_unique(
                        &mut out,
                        Suggestion::new(&entry.name, command_detail(entry)),
                    );
                }
            }
            for row in cvars.list(None) {
                if row.name.starts_with(&token_lower) {
                    push_unique(&mut out, Suggestion::new(&row.name, cvar_detail(&row)));
                }
            }
            out.sort_by(|a, b| a.text.cmp(&b.text));
        }
        1 => match words[0].as_str() {
            "set" => cvar_name_suggestions(cvars, token, false, &mut out),
            "get" => cvar_name_suggestions(cvars, token, false, &mut out),
            "toggle" => cvar_name_suggestions(cvars, token, true, &mut out),
            "reset" => {
                if "all".starts_with(&token_lower) {
                    push_unique(&mut out, Suggestion::new("all", "reset every cvar to default"));
                }
                cvar_name_suggestions(cvars, token, false, &mut out);
                out.sort_by(|a, b| a.text.cmp(&b.text));
            }
            "exec" => out = exec_suggestions(exec_root, token),
            first => {
                if cvars.def(first).is_some() {
                    out = value_suggestions(cvars, first, token);
                }
            }
        },
        2 => {
            if words[0] == "set" && cvars.def(&words[1]).is_some() {
                out = value_suggestions(cvars, &words[1], token);
            }
        }
        _ => {}
    }
    out.truncate(MAX_SUGGESTIONS);
    out
}

fn value_hint(cvars: &CVars, name: &str) -> Option<String> {
    let def = cvars.def(name)?;
    let current = cvars.get(name).unwrap_or("");
    let default = cvars
        .list(Some(name))
        .into_iter()
        .find(|row| row.name == name)
        .map(|row| row.default)
        .unwrap_or_else(|| def.default.to_owned());
    Some(format!(
        "{name}: {}  current {current} (default {default}) — {}",
        def.kind.describe(),
        def.help
    ))
}

fn command_usage_hint(entry: &CommandEntry) -> String {
    if entry.usage.is_empty() {
        format!("{} — {}", entry.name, entry.help)
    } else {
        format!("{} — {}", entry.usage, entry.help)
    }
}

fn cvar_arg_hint(commands: &CommandRegistry, cvars: &CVars, command: &str, token: &str) -> String {
    let usage = commands
        .entry(command)
        .map(|e| format!("{} — {}", e.usage, e.help))
        .unwrap_or_else(|| command.to_owned());
    let token_lower = token.to_ascii_lowercase();
    if token_lower.is_empty() {
        return usage;
    }
    if cvars.def(&token_lower).is_some() {
        return value_hint(cvars, &token_lower).unwrap_or(usage);
    }
    match cvars
        .list(None)
        .into_iter()
        .find(|row| row.name.starts_with(&token_lower))
    {
        Some(row) => format!("{}: [{}] = {}", row.name, row.kind, row.value),
        None => usage,
    }
}

/// Footer hint for the current buffer: command usage while typing a command
/// name, cvar kind + current value in argument position. `None` when the
/// generic key hints should be shown (empty buffer / nothing to say).
pub fn hint(
    commands: &CommandRegistry,
    cvars: &CVars,
    buffer: &str,
    cursor: usize,
) -> Option<String> {
    let cursor = cursor.min(buffer.len());
    let Some((head, token)) = split_token(buffer, cursor) else {
        return None;
    };
    if head.trim().is_empty() && token.trim().is_empty() {
        return None;
    }
    let token_lower = token.to_ascii_lowercase();
    let words: Vec<String> = head
        .split_whitespace()
        .map(|w| w.to_ascii_lowercase())
        .collect();
    match words.len() {
        0 => {
            if let Some(entry) = commands.entry(&token_lower) {
                return Some(command_usage_hint(entry));
            }
            if let Some(text) = value_hint(cvars, &token_lower) {
                return Some(format!("{text}  (add a space and value to set)"));
            }
            if let Some(entry) = commands
                .entries()
                .iter()
                .find(|e| e.name.starts_with(&token_lower))
            {
                return Some(format!("{} — {}", command_usage_hint(entry), format!("TAB completes")));
            }
            if let Some(row) = cvars
                .list(None)
                .into_iter()
                .find(|row| row.name.starts_with(&token_lower))
            {
                return Some(format!(
                    "{}: [{}] = {} — {}",
                    row.name, row.kind, row.value, row.help
                ));
            }
            None
        }
        1 => {
            let first = words[0].as_str();
            match first {
                "set" => {
                    if cvars.def(token).is_some() {
                        value_hint(cvars, token)
                    } else if token.is_empty() {
                        Some("set <cvar> <value> — TAB lists cvars".to_owned())
                    } else {
                        Some(cvar_arg_hint(commands, cvars, "set", token))
                    }
                }
                "get" | "toggle" | "reset" => Some(cvar_arg_hint(commands, cvars, first, token)),
                "echo" | "lua" | "exec" | "help" => commands
                    .entry(first)
                    .map(command_usage_hint)
                    .or_else(|| Some(first.to_owned())),
                other => {
                    if cvars.def(other).is_some() {
                        value_hint(cvars, other)
                    } else {
                        None
                    }
                }
            }
        }
        2 => {
            let first = words[0].as_str();
            if first == "set" || cvars.def(first).is_some() {
                let cvar = if first == "set" {
                    words[1].as_str()
                } else {
                    first
                };
                value_hint(cvars, cvar)
            } else if first == "exec" {
                commands.entry("exec").map(command_usage_hint)
            } else {
                None
            }
        }
        _ => None,
    }
}
