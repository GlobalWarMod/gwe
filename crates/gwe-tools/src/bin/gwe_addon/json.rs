//! Deterministic JSON serialization helpers for the `gwe-addon` CLI.

use gwe_addon::{Admission, Diagnostic, ImportReport, LockDiff, LockVerification, Resolution};

pub fn b(value: bool) -> &'static str {
    if value {
        "true"
    } else {
        "false"
    }
}

pub fn jstr(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn opt_jstr(value: Option<&str>) -> String {
    match value {
        Some(v) => jstr(v),
        None => "null".to_string(),
    }
}

pub fn diagnostics_json(diags: &[Diagnostic]) -> String {
    let mut json = String::from("[");
    for (i, diag) in diags.iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        json.push_str(&format!(
            "{{\"severity\":{},\"code\":{},\"path\":{},\"message\":{}}}",
            jstr(if diag.is_error() { "error" } else { "warning" }),
            jstr(diag.code),
            jstr(&diag.path),
            jstr(&diag.message)
        ));
    }
    json.push(']');
    json
}

pub fn resolve_json(
    profile_path: &std::path::Path,
    resolution: &Resolution,
    admission: &Admission,
    lock_written: Option<&std::path::Path>,
) -> String {
    let ok = admission.is_ok();
    let mut json = String::from("{");
    json.push_str(&format!("\"ok\":{}", b(ok)));
    json.push_str(&format!(
        ",\"profile\":{}",
        jstr(&profile_path.display().to_string())
    ));
    json.push_str(",\"order\":[");
    for (i, addon) in resolution.active().enumerate() {
        if i > 0 {
            json.push(',');
        }
        json.push_str(&format!(
            "{{\"id\":{},\"version\":{},\"rank\":{}}}",
            jstr(addon.id.as_ref().map(|id| id.as_str()).unwrap_or("")),
            jstr(&addon
                .version
                .as_ref()
                .map(|v| v.to_string())
                .unwrap_or_default()),
            addon.rank.unwrap_or(0)
        ));
    }
    json.push(']');
    json.push_str(",\"addons\":[");
    for (i, addon) in resolution.addons.iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        json.push_str(&format!(
            "{{\"id\":{},\"label\":{},\"version\":{},\"state\":{},\"rank\":{},\"priority\":{},\"kind\":{},\"dir\":{},\"reason\":{}}}",
            opt_jstr(addon.id.as_ref().map(|id| id.as_str())),
            jstr(&addon.label),
            opt_jstr(addon.version.as_ref().map(|v| v.to_string()).as_deref()),
            jstr(addon.state.name()),
            addon.rank.map(|r| r.to_string()).unwrap_or_else(|| "null".to_string()),
            addon.priority,
            opt_jstr(addon.kind.as_deref()),
            jstr(&addon.dir.display().to_string()),
            opt_jstr(addon.reason.as_deref())
        ));
    }
    json.push(']');
    json.push_str(",\"edges\":[");
    for (i, edge) in resolution.edges.iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        json.push_str(&format!(
            "{{\"from\":{},\"to\":{},\"kind\":{}}}",
            jstr(edge.from.as_str()),
            jstr(edge.to.as_str()),
            jstr(edge.kind.name())
        ));
    }
    json.push(']');
    json.push_str(",\"conflicts\":[");
    for (i, conflict) in resolution.conflicts.iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        json.push_str(&format!(
            "{{\"a\":{},\"b\":{},\"declared_by\":{},\"message\":{}}}",
            jstr(conflict.a.as_str()),
            jstr(conflict.b.as_str()),
            jstr(conflict.declared_by.as_str()),
            jstr(&conflict.message)
        ));
    }
    json.push(']');
    json.push_str(&format!(
        ",\"lock\":{}",
        opt_jstr(lock_written.map(|p| p.display().to_string()).as_deref())
    ));
    json.push_str(&format!(",\"target_checked\":{}", b(resolution.target.is_some())));
    match &resolution.target {
        Some(t) => json.push_str(&format!(
            ",\"target\":{{\"engine\":{},\"api\":{},\"side\":{},\"os\":{},\"arch\":{},\"trust\":{}}}",
            jstr(&t.engine.to_string()),
            jstr(&t.api.to_string()),
            jstr(t.side.name()),
            jstr(t.os.name()),
            jstr(t.arch.name()),
            jstr(t.trust.name())
        )),
        None => json.push_str(",\"target\":null"),
    }
    json.push_str(&format!(
        ",\"diagnostics\":{}}}",
        diagnostics_json(&admission.diagnostics)
    ));
    json
}

pub fn verification_json(
    v: &LockVerification,
    ok: bool,
    diagnostics: &[Diagnostic],
) -> String {
    let mut json = String::from("{");
    json.push_str(&format!("\"ok\":{}", b(ok)));
    json.push_str(",\"diffs\":[");
    for (i, diff) in v.diffs.iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        json.push_str(&lock_diff_json(diff));
    }
    json.push_str(&format!(
        "],\"diagnostics\":{}}}",
        diagnostics_json(diagnostics)
    ));
    json
}

fn lock_diff_json(diff: &LockDiff) -> String {
    match diff {
        LockDiff::LegacySchema { found, expected } => format!(
            "{{\"kind\":\"legacy_schema\",\"id\":null,\"expected\":{},\"actual\":{}}}",
            jstr(&expected.to_string()),
            jstr(&found.to_string())
        ),
        LockDiff::Target { expected, actual } => format!(
            "{{\"kind\":\"target\",\"id\":null,\"expected\":{},\"actual\":{}}}",
            jstr(expected),
            jstr(actual)
        ),
        LockDiff::Pack { expected, actual } => format!(
            "{{\"kind\":\"pack\",\"id\":null,\"expected\":{},\"actual\":{}}}",
            jstr(expected),
            jstr(actual)
        ),
        LockDiff::Slot {
            name,
            expected,
            actual,
        } => format!(
            "{{\"kind\":\"slot\",\"id\":{},\"expected\":{},\"actual\":{}}}",
            jstr(name),
            jstr(expected),
            jstr(actual)
        ),
        LockDiff::Missing { id } => format!(
            "{{\"kind\":\"missing\",\"id\":{},\"expected\":null,\"actual\":null}}",
            jstr(id)
        ),
        LockDiff::Extra { id } => format!(
            "{{\"kind\":\"extra\",\"id\":{},\"expected\":null,\"actual\":null}}",
            jstr(id)
        ),
        LockDiff::Version {
            id,
            expected,
            actual,
        } => format!(
            "{{\"kind\":\"version\",\"id\":{},\"expected\":{},\"actual\":{}}}",
            jstr(id),
            jstr(expected),
            jstr(actual)
        ),
        LockDiff::Rank {
            id,
            expected,
            actual,
        } => format!(
            "{{\"kind\":\"rank\",\"id\":{},\"expected\":{},\"actual\":{}}}",
            jstr(id),
            jstr(&expected.to_string()),
            jstr(&actual.to_string())
        ),
        LockDiff::ContentHash {
            id,
            expected,
            actual,
        } => format!(
            "{{\"kind\":\"content_hash\",\"id\":{},\"expected\":{},\"actual\":{}}}",
            jstr(id),
            jstr(expected),
            jstr(actual)
        ),
        LockDiff::ManifestHash {
            id,
            expected,
            actual,
        } => format!(
            "{{\"kind\":\"manifest_hash\",\"id\":{},\"expected\":{},\"actual\":{}}}",
            jstr(id),
            jstr(expected),
            jstr(actual)
        ),
        LockDiff::Side {
            id,
            expected,
            actual,
        } => format!(
            "{{\"kind\":\"side\",\"id\":{},\"expected\":{},\"actual\":{}}}",
            jstr(id),
            jstr(expected),
            jstr(actual)
        ),
        LockDiff::LuaEntry {
            id,
            expected,
            actual,
        } => format!(
            "{{\"kind\":\"lua_entry\",\"id\":{},\"expected\":{},\"actual\":{}}}",
            jstr(id),
            jstr(expected),
            jstr(actual)
        ),
        LockDiff::NativeHash {
            id,
            expected,
            actual,
        } => format!(
            "{{\"kind\":\"native_hash\",\"id\":{},\"expected\":{},\"actual\":{}}}",
            jstr(id),
            jstr(expected),
            jstr(actual)
        ),
    }
}

pub fn import_json(report: &ImportReport) -> String {
    let mut json = String::from("{");
    json.push_str(&format!("\"ok\":{}", b(report.is_valid())));
    json.push_str(&format!(",\"dry_run\":{}", b(report.dry_run)));
    json.push_str(&format!(",\"written\":{}", b(report.written)));
    json.push_str(&format!(
        ",\"source\":{}",
        jstr(&report.source_dir.display().to_string())
    ));
    json.push_str(&format!(
        ",\"out\":{}",
        jstr(&report.out_dir.display().to_string())
    ));
    json.push_str(&format!(",\"id\":{}", jstr(report.id.as_str())));
    json.push_str(&format!(",\"content_hash\":{}", jstr(&report.content_hash)));
    json.push_str(&format!(",\"manifest\":{}", jstr(&report.manifest_toml)));
    json.push_str(",\"files\":[");
    for (i, file) in report.files.iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        json.push_str(&format!(
            "{{\"source\":{},\"dest\":{},\"kind\":{}}}",
            jstr(&file.source),
            jstr(&file.dest),
            jstr(file.kind.name())
        ));
    }
    json.push(']');
    json.push_str(&format!(
        ",\"warnings\":{}",
        diagnostics_json(&report.warnings)
    ));
    json.push_str(",\"limitations\":[");
    for (i, item) in report.limitations.iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        json.push_str(&jstr(item));
    }
    json.push(']');
    match &report.validation {
        Some(validation) => {
            json.push_str(&format!(
                ",\"validation\":{{\"ok\":{},\"errors\":{},\"warnings\":{},\"diagnostics\":{}}}",
                b(validation.is_valid()),
                validation.error_count(),
                validation.warning_count(),
                diagnostics_json(&validation.diagnostics)
            ));
        }
        None => json.push_str(",\"validation\":null"),
    }
    json.push('}');
    json
}
