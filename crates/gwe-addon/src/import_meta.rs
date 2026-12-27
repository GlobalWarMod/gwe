//! Legacy `addon.ltx` ? package metadata and deterministic `addon.toml`
//! generation for `import-xray`.

use std::path::Path;

use gwe_assets::LtxDocument;
use gwe_registry::AddonId;

use crate::diagnostic::{codes, Diagnostic};
use crate::import::{ImportFileKind, LegacyMeta, Planned, LEGACY_MANIFEST};
use crate::profile::quote;
use crate::version::{Version, VersionRange};
pub(crate) fn legacy_get(doc: &LtxDocument, section: &str, key: &str) -> Option<String> {
    let raw = doc.get(section, key)?;
    let value = raw.trim().trim_matches('"').trim_matches('\'').trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

pub(crate) fn parse_legacy_meta(
    src_dir: &Path,
    doc: Option<&LtxDocument>,
    warnings: &mut Vec<Diagnostic>,
) -> LegacyMeta {
    if doc.is_none() {
        warnings.push(Diagnostic::warning(
            codes::IMPORT_MANIFEST,
            LEGACY_MANIFEST,
            "addon.ltx not found: manifest generated from the folder name and defaults",
        ));
    }
    let raw_id = doc
        .and_then(|d| legacy_get(d, "addon", "id"))
        .or_else(|| {
            src_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "imported_addon".to_string());
    let id = sanitize_id(&raw_id);
    if id.as_str() != raw_id.to_ascii_lowercase() {
        warnings.push(Diagnostic::warning(
            codes::IMPORT_MANIFEST,
            "addon.id",
            format!(
                "legacy id '{}' normalized to '{}' ([a-z0-9_]{{1,64}})",
                raw_id,
                id.as_str()
            ),
        ));
    }
    let name = match doc.and_then(|d| legacy_get(d, "addon", "name")) {
        Some(name) => name,
        None => {
            warnings.push(Diagnostic::warning(
                codes::IMPORT_MANIFEST,
                "addon.name",
                "legacy addon.ltx has no [addon] name: using the addon id",
            ));
            id.as_str().to_string()
        }
    };
    let version = match doc
        .and_then(|d| legacy_get(d, "addon", "version"))
        .map(|raw| (raw.clone(), Version::parse(&raw)))
    {
        Some((_raw, Ok(version))) => version,
        Some((raw, Err(_))) => {
            warnings.push(Diagnostic::warning(
                codes::IMPORT_MANIFEST,
                "addon.version",
                format!("legacy version '{raw}' is not MAJOR.MINOR.PATCH: using 0.1.0"),
            ));
            Version::new(0, 1, 0)
        }
        None => {
            warnings.push(Diagnostic::warning(
                codes::IMPORT_MANIFEST,
                "addon.version",
                "legacy addon.ltx has no [addon] version: using 0.1.0",
            ));
            Version::new(0, 1, 0)
        }
    };
    let raw_kind = doc
        .and_then(|d| legacy_get(d, "addon", "type"))
        .unwrap_or_default();
    let kind = match raw_kind.as_str() {
        "" => {
            warnings.push(Diagnostic::warning(
                codes::IMPORT_MANIFEST,
                "addon.kind",
                "legacy [addon] type is missing: treated as `content`",
            ));
            "content".to_string()
        }
        "content" | "graphics" | "audio" | "script" | "ui" | "localization" | "library"
        | "location" | "total_conversion" => raw_kind.clone(),
        other => {
            warnings.push(Diagnostic::warning(
                codes::IMPORT_MANIFEST,
                "addon.kind",
                format!("legacy type '{other}' has no package kind equivalent: treated as `content`"),
            ));
            "content".to_string()
        }
    };
    let description = doc.and_then(|d| legacy_get(d, "addon", "description"));
    let mut authors = Vec::new();
    if let Some(d) = doc {
        for key in ["authors", "author"] {
            if let Some(raw) = legacy_get(d, "addon", key) {
                for part in raw.split(',') {
                    let part = part.trim();
                    if !part.is_empty() {
                        authors.push(part.to_string());
                    }
                }
            }
        }
    }
    let license = doc.and_then(|d| legacy_get(d, "addon", "license"));
    let required = parse_dep_list(
        doc.and_then(|d| legacy_get(d, "addon", "depends")),
        "dependencies.required",
        warnings,
    );
    let conflicts = parse_dep_list(
        doc.and_then(|d| legacy_get(d, "addon", "conflicts")),
        "dependencies.conflicts",
        warnings,
    );
    let load_after = parse_id_list(
        doc.and_then(|d| legacy_get(d, "addon", "load_after")),
        "dependencies.load_after",
        warnings,
    );
    let lua_entry = doc
        .and_then(|d| legacy_get(d, "lua", "entry"))
        .filter(|entry| {
            let valid = !entry.is_empty()
                && entry.len() <= 64
                && entry
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
            valid && (entry == id.as_str() || entry.starts_with(&format!("{}_", id.as_str())))
        });
    if let Some(raw) = doc.and_then(|d| legacy_get(d, "lua", "entry")) {
        if lua_entry.is_none() {
            warnings.push(Diagnostic::warning(
                codes::IMPORT_UNSUPPORTED,
                "lua.entry",
                format!(
                    "legacy [lua] entry '{raw}' does not follow the `<id>_*` rule; [lua] section omitted"
                ),
            ));
        }
    }
    let plugin_name = doc
        .and_then(|d| legacy_get(d, "plugin", "name"))
        .and_then(|name| {
            let valid = !name.is_empty()
                && name.len() <= 64
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
            valid.then_some(name)
        });
    let plugin_required = doc
        .and_then(|d| legacy_get(d, "plugin", "required"))
        .is_some_and(|value| matches!(value.to_ascii_lowercase().as_str(), "true" | "1" | "yes"));
    let pack = kind == "location";
    LegacyMeta {
        id,
        name,
        version,
        kind,
        description,
        authors,
        license,
        required,
        conflicts,
        load_after,
        lua_entry,
        plugin_name,
        pack,
        plugin_required,
    }
}

fn parse_dep_list(
    raw: Option<String>,
    path: &str,
    warnings: &mut Vec<Diagnostic>,
) -> Vec<String> {
    let mut out = Vec::new();
    let Some(raw) = raw else {
        return out;
    };
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match normalize_dep(part) {
            Some(dep) => out.push(dep),
            None => warnings.push(Diagnostic::warning(
                codes::IMPORT_MANIFEST,
                path,
                format!("legacy dependency '{part}' is invalid and was skipped"),
            )),
        }
    }
    out
}

fn parse_id_list(raw: Option<String>, path: &str, warnings: &mut Vec<Diagnostic>) -> Vec<String> {
    let mut out = Vec::new();
    let Some(raw) = raw else {
        return out;
    };
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if AddonId::parse(part).is_ok() {
            out.push(part.to_string());
        } else {
            warnings.push(Diagnostic::warning(
                codes::IMPORT_MANIFEST,
                path,
                format!("legacy addon id '{part}' is invalid and was skipped"),
            ));
        }
    }
    out
}

fn normalize_dep(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    // Legacy LTX values may lose the space between the id and the range
    // (`content_a>=1.0.0`), so split on whitespace or a comparator operator.
    let split = raw
        .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '=' | '^' | '~'))
        .unwrap_or(raw.len());
    let id = raw[..split].trim();
    let rest = raw[split..].trim();
    let id_ok = !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        });
    if !id_ok {
        return None;
    }
    if rest.is_empty() {
        return Some(id.to_string());
    }
    if VersionRange::parse(rest).is_err() {
        return None;
    }
    Some(format!("{id} {rest}"))
}

fn sanitize_id(raw: &str) -> AddonId {
    let lower = raw.trim().to_ascii_lowercase();
    let mut cleaned: String = lower
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    while cleaned.starts_with('_') && cleaned.len() > 1 {
        cleaned.remove(0);
    }
    if cleaned.is_empty() {
        cleaned = "imported_addon".to_string();
    }
    if cleaned.len() > 64 {
        cleaned.truncate(64);
    }
    AddonId::parse(&cleaned).unwrap_or_else(|_| AddonId::parse("imported_addon").expect("valid id"))
}

pub(crate) fn build_manifest_toml(
    meta: &LegacyMeta,
    planned: &[Planned],
    plugin_name: Option<&str>,
) -> String {
    let mut out = String::new();
    out.push_str("schema = 1\n");
    out.push_str("\n[addon]\n");
    out.push_str(&format!("id = {}\n", quote(meta.id.as_str())));
    out.push_str(&format!("name = {}\n", quote(&meta.name)));
    out.push_str(&format!("version = {}\n", quote(&meta.version.to_string())));
    out.push_str(&format!("kind = {}\n", quote(&meta.kind)));
    out.push_str("engine = \">=0.1\"\n");
    out.push_str("api_min = \"1.0.0\"\n");
    if meta.pack {
        out.push_str("pack = true\n");
    }
    if let Some(description) = &meta.description {
        out.push_str(&format!("description = {}\n", quote(description)));
    }
    if !meta.authors.is_empty() {
        let list: Vec<String> = meta.authors.iter().map(|a| quote(a)).collect();
        out.push_str(&format!("authors = [{}]\n", list.join(", ")));
    }
    if let Some(license) = &meta.license {
        out.push_str(&format!("license = {}\n", quote(license)));
    }
    if !meta.required.is_empty() || !meta.conflicts.is_empty() || !meta.load_after.is_empty() {
        out.push_str("\n[dependencies]\n");
        if !meta.required.is_empty() {
            out.push_str(&format!("required = {}\n", string_array(&meta.required)));
        }
        if !meta.conflicts.is_empty() {
            out.push_str(&format!("conflicts = {}\n", string_array(&meta.conflicts)));
        }
        if !meta.load_after.is_empty() {
            out.push_str(&format!(
                "load_after = {}\n",
                string_array(&meta.load_after)
            ));
        }
    }
    let has_content = planned
        .iter()
        .any(|p| p.dest_rel.starts_with("content/"));
    if has_content {
        out.push_str("\n[[content]]\npath = \"content\"\n");
    }
    if let Some(entry) = &meta.lua_entry {
        if planned
            .iter()
            .any(|p| p.kind == ImportFileKind::Script)
        {
            out.push_str("\n[lua]\n");
            out.push_str(&format!("entry = {}\n", quote(entry)));
        }
    }
    if let Some(name) = plugin_name {
        if planned.iter().any(|p| p.kind == ImportFileKind::Native) {
            out.push_str("\n[plugin]\n");
            out.push_str(&format!("name = {}\n", quote(name)));
            out.push_str("abi = 1\n");
            out.push_str("api_min = \"1.0.0\"\n");
            out.push_str(&format!("required = {}\n", meta.plugin_required));
        }
    }
    out
}

fn string_array(items: &[String]) -> String {
    let quoted: Vec<String> = items.iter().map(|s| quote(s)).collect();
    format!("[{}]", quoted.join(", "))
}