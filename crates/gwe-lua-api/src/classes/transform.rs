//! Source transform: X-Ray class declaration syntax -> Lua call (wave 17C).
//!
//! GlobalWar scripts declare classes as
//!
//! ```lua
//! class "se_actor"(cse_alife_creature_actor)
//! class "se_zone_anom"(cse_anomalous_zone)
//! class "plain_root"
//! ```
//!
//! Standard LuaJIT has no `class "name"(parent)` grammar, so module source is
//! rewritten before it reaches the VM:
//!
//! ```lua
//! class("se_actor", cse_alife_creature_actor)
//! class("se_zone_anom", cse_anomalous_zone)
//! class("plain_root")
//! ```
//!
//! # Scanner rules (and limits)
//!
//! The rewrite is a small byte scanner, not a full Lua parser:
//!
//! * line comments (`-- ...`), long comments (`--[[ ... ]]`, `--[==[ ... ]==]`)
//!   and short/long string literals are skipped verbatim, so a `class "x"(y)`
//!   inside a comment or a string is never rewritten;
//! * an identifier token `class` is rewritten only when it is not preceded by
//!   `.` or `:` (so `foo.class "x"()` is left alone) and is followed by
//!   whitespace, a quoted name `"..."`, optional whitespace and optionally
//!   `( <parent expression in [A-Za-z0-9_.:]> )`;
//! * the parent expression is copied verbatim; anything the scanner does not
//!   recognise as this exact shape is emitted unchanged (Lua then reports the
//!   usual syntax error);
//! * arguments with embedded parentheses or expressions (`class "x"(a or b)`)
//!   are not supported — the X-Ray scripts only use a single class name.
//!
//! The rewritten text has the same line count, so runtime error positions and
//! tracebacks still line up with the original file.

/// Rewrites X-Ray `class "name"(parent)` declarations in `source` into
/// `class("name", parent)` calls. Returns the source unchanged (a copy) when
/// no declaration is found.
pub fn transform_class_syntax(source: &str) -> String {
    if !source.contains("class") {
        return source.to_owned();
    }
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len() + 32);
    let mut i = 0usize;
    // Long bracket level we are inside (string or comment), if any.
    let mut long_level: Option<usize> = None;
    loop {
        if i >= bytes.len() {
            break;
        }
        // Inside a long bracket: copy until the matching `]==]`.
        if let Some(level) = long_level {
            if bytes[i] == b']' {
                let mut k = i + 1;
                let mut eq = 0;
                while k < bytes.len() && bytes[k] == b'=' && eq < level {
                    eq += 1;
                    k += 1;
                }
                if eq == level && k < bytes.len() && bytes[k] == b']' {
                    out.push_str(&source[i..=k]);
                    i = k + 1;
                    long_level = None;
                    continue;
                }
            }
            // Copy one UTF-8 character (or ASCII byte) verbatim.
            let ch_len = utf8_len(bytes[i]);
            let end = (i + ch_len).min(bytes.len());
            out.push_str(&source[i..end]);
            i = end;
            continue;
        }
        let b = bytes[i];
        // Line comment.
        if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            if let Some((level, after)) = long_bracket_open(bytes, i + 2) {
                out.push_str(&source[i..after]);
                i = after;
                long_level = Some(level);
                continue;
            }
            // Copy through the end of the line.
            let mut end = i + 2;
            while end < bytes.len() && bytes[end] != b'\n' {
                end += 1;
            }
            out.push_str(&source[i..end]);
            i = end;
            continue;
        }
        // Short string.
        if b == b'"' || b == b'\'' {
            let quote = b;
            let mut end = i + 1;
            while end < bytes.len() {
                if bytes[end] == b'\\' {
                    end = (end + 2).min(bytes.len());
                    continue;
                }
                if bytes[end] == quote {
                    end += 1;
                    break;
                }
                if bytes[end] == b'\n' {
                    break;
                }
                end += 1;
            }
            out.push_str(&source[i..end]);
            i = end;
            continue;
        }
        // Long string (not a comment).
        if b == b'[' {
            if let Some((level, after)) = long_bracket_open(bytes, i) {
                out.push_str(&source[i..after]);
                i = after;
                long_level = Some(level);
                continue;
            }
        }
        // Identifier: possible `class` keyword.
        if is_ident_start(b) {
            let start = i;
            let mut end = i + 1;
            while end < bytes.len() && is_ident_continue(bytes[end]) {
                end += 1;
            }
            let token = &source[start..end];
            if token == "class" && !preceded_by_dot(bytes, start) {
                if let Some((replacement, consumed)) = rewrite_class_decl(source, end) {
                    out.push_str(&replacement);
                    i = consumed;
                    continue;
                }
            }
            out.push_str(token);
            i = end;
            continue;
        }
        let ch_len = utf8_len(b);
        let end = (i + ch_len).min(bytes.len());
        out.push_str(&source[i..end]);
        i = end;
    }
    out
}

/// Length in bytes of the UTF-8 character starting with `b`.
fn utf8_len(b: u8) -> usize {
    if b < 0x80 {
        1
    } else if b & 0xE0 == 0xC0 {
        2
    } else if b & 0xF0 == 0xE0 {
        3
    } else if b & 0xF8 == 0xF0 {
        4
    } else {
        1
    }
}

fn is_ident_start(b: u8) -> bool {
    b == b'_' || b.is_ascii_alphabetic() || b >= 0x80
}

fn is_ident_continue(b: u8) -> bool {
    b == b'_' || b.is_ascii_alphanumeric() || b >= 0x80
}

/// Whether the identifier at `start` is directly preceded by `.` or `:`
/// (i.e. it is a field/method name, not the `class` keyword).
fn preceded_by_dot(bytes: &[u8], start: usize) -> bool {
    let mut k = start;
    while k > 0 {
        let prev = bytes[k - 1];
        if prev == b' ' || prev == b'\t' {
            k -= 1;
            continue;
        }
        return prev == b'.' || prev == b':';
    }
    false
}

/// Matches `[` `=`* `[` at `at`; returns `(level, index after)`.
fn long_bracket_open(bytes: &[u8], at: usize) -> Option<(usize, usize)> {
    if at >= bytes.len() || bytes[at] != b'[' {
        return None;
    }
    let mut k = at + 1;
    let mut level = 0usize;
    while k < bytes.len() && bytes[k] == b'=' {
        level += 1;
        k += 1;
    }
    if k < bytes.len() && bytes[k] == b'[' {
        Some((level, k + 1))
    } else {
        None
    }
}

/// After the `class` token ending at `after`: tries to match
/// `<ws> "<name>" <ws> ( <ws> <parent> <ws> )` or `<ws> "<name>"`.
/// Returns the replacement text and the index after the consumed syntax.
fn rewrite_class_decl(source: &str, after: usize) -> Option<(String, usize)> {
    let bytes = source.as_bytes();
    let k = skip_ws(bytes, after);
    if k == after {
        // `class` must be followed by whitespace (otherwise it is another token).
        return None;
    }
    if k >= bytes.len() || bytes[k] != b'"' {
        return None;
    }
    let name_start = k + 1;
    let mut name_end = name_start;
    while name_end < bytes.len() && bytes[name_end] != b'"' && bytes[name_end] != b'\n' {
        if bytes[name_end] == b'\\' {
            return None;
        }
        name_end += 1;
    }
    if name_end >= bytes.len() || bytes[name_end] != b'"' {
        return None;
    }
    let name = &source[name_start..name_end];
    if name.is_empty() {
        return None;
    }
    let after_name = name_end + 1;
    // Optional `( parent )`.
    let open = skip_ws(bytes, after_name);
    if open < bytes.len() && bytes[open] == b'(' {
        let parent_start = skip_ws(bytes, open + 1);
        let mut parent_end = parent_start;
        while parent_end < bytes.len() && is_parent_char(bytes[parent_end]) {
            parent_end += 1;
        }
        if parent_end == parent_start {
            return None;
        }
        let parent = &source[parent_start..parent_end];
        let close = skip_ws(bytes, parent_end);
        if close >= bytes.len() || bytes[close] != b')' {
            return None;
        }
        Some((
            format!("class({}, {})", lua_string(name), parent),
            close + 1,
        ))
    } else {
        Some((format!("class({})", lua_string(name)), after_name))
    }
}

fn is_parent_char(b: u8) -> bool {
    b == b'_' || b == b'.' || b == b':' || b.is_ascii_alphanumeric()
}

fn skip_ws(bytes: &[u8], mut k: usize) -> usize {
    while k < bytes.len() && (bytes[k] == b' ' || bytes[k] == b'\t' || bytes[k] == b'\r') {
        k += 1;
    }
    k
}

/// Escapes `text` as a Lua double-quoted string literal.
fn lua_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::transform_class_syntax;

    #[test]
    fn rewrites_xray_class_declarations() {
        let source = "class \"se_actor\"(cse_alife_creature_actor)\nfunction se_actor:__init(section)\n  super(section)\nend\n";
        assert_eq!(
            transform_class_syntax(source),
            "class(\"se_actor\", cse_alife_creature_actor)\nfunction se_actor:__init(section)\n  super(section)\nend\n"
        );
        assert_eq!(
            transform_class_syntax("class \"root\"\n"),
            "class(\"root\")\n"
        );
    }

    #[test]
    fn keeps_comments_and_strings_verbatim() {
        let source = "-- class \"in_comment\"(x)\n--[[\nclass \"in_long\"(y)\n]]\nlocal s = \"class \\\"in_string\\\"(z)\"\nlocal t = [==[\nclass \"in_long_string\"(w)\n]==]\nclass \"real\"(parent)\n";
        let out = transform_class_syntax(source);
        assert!(out.contains("-- class \"in_comment\"(x)\n"));
        assert!(out.contains("class \"in_long\"(y)"));
        assert!(out.contains("local s = \"class \\\"in_string\\\"(z)\"\n"));
        assert!(out.contains("class \"in_long_string\"(w)"));
        assert!(out.contains("class(\"real\", parent)\n"));
        // Line count is preserved.
        assert_eq!(out.lines().count(), source.lines().count());
    }

    #[test]
    fn leaves_field_access_and_other_shapes_alone() {
        assert_eq!(
            transform_class_syntax("local x = foo.class \"a\"(b)\n"),
            "local x = foo.class \"a\"(b)\n"
        );
        assert_eq!(
            transform_class_syntax("class \"a\"(b or c)\n"),
            "class \"a\"(b or c)\n"
        );
        assert_eq!(
            transform_class_syntax("local class = 1\n"),
            "local class = 1\n"
        );
        assert_eq!(transform_class_syntax("classic = 1\n"), "classic = 1\n");
    }
}
