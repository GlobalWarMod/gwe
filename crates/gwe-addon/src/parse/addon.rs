//! Parsers of the core manifest sections: `[addon]`, `[dependencies]`,
//! `[[content]]`, `[lua]`, `[plugin]` (plan 45 §3.1).

use gwe_registry::AddonId;
use toml::{Table, Value as Toml};

use super::{fallback_range, invalid_addon_id, toml_type_name, Validator};
use crate::diagnostic::codes;
use crate::manifest::*;
use crate::version::{Version, VersionRange};

fn parse_version_field(v: &mut Validator, raw: &str, path: &str) -> Option<Version> {
    match Version::parse(raw) {
        Ok(version) => Some(version),
        Err(err) => {
            v.error(codes::ADDON_VERSION, path, err.to_string());
            None
        }
    }
}

pub(super) fn parse_addon(v: &mut Validator, table: &Table) -> (AddonInfo, Option<PackSection>) {
    let mut pack_meta: Option<PackSection> = None;
    let empty = Table::new();
    let section = match table.get("addon") {
        None => {
            v.error(codes::ADDON_SECTION, "addon", "missing required [addon] table");
            &empty
        }
        Some(Toml::Table(t)) => t,
        Some(other) => {
            v.error(
                codes::ADDON_SECTION,
                "addon",
                format!("[addon] must be a table, got {}", toml_type_name(other)),
            );
            &empty
        }
    };
    v.check_unknown(
        section,
        "addon",
        &[
            "id",
            "name",
            "version",
            "kind",
            "description",
            "authors",
            "license",
            "api_min",
            "engine",
            "sides",
            "priority",
            "save_compat",
            "pack",
        ],
    );

    let id = match section.get("id") {
        None => {
            v.error(codes::ADDON_ID, "addon.id", "missing required field `id`");
            invalid_addon_id()
        }
        Some(Toml::String(s)) => match AddonId::parse(s) {
            Ok(id) => id,
            Err(err) => {
                v.error(
                    codes::ADDON_ID,
                    "addon.id",
                    format!("invalid addon id '{s}': {err}"),
                );
                invalid_addon_id()
            }
        },
        Some(other) => {
            v.error(
                codes::ADDON_ID,
                "addon.id",
                format!("`id` must be a string, got {}", toml_type_name(other)),
            );
            invalid_addon_id()
        }
    };

    let name = match section.get("name") {
        None => {
            v.error(codes::ADDON_NAME, "addon.name", "missing required field `name`");
            String::new()
        }
        Some(Toml::String(s)) if !s.trim().is_empty() => s.clone(),
        Some(Toml::String(_)) => {
            v.error(codes::ADDON_NAME, "addon.name", "`name` must not be empty");
            String::new()
        }
        Some(other) => {
            v.error(
                codes::ADDON_NAME,
                "addon.name",
                format!("`name` must be a string, got {}", toml_type_name(other)),
            );
            String::new()
        }
    };

    let version = match section.get("version") {
        None => {
            v.error(
                codes::ADDON_VERSION,
                "addon.version",
                "missing required field `version`",
            );
            Version::new(0, 0, 0)
        }
        Some(Toml::String(s)) => {
            parse_version_field(v, s, "addon.version").unwrap_or_else(|| Version::new(0, 0, 0))
        }
        Some(other) => {
            v.error(
                codes::ADDON_VERSION,
                "addon.version",
                format!("`version` must be a string, got {}", toml_type_name(other)),
            );
            Version::new(0, 0, 0)
        }
    };

    let kind = match section.get("kind") {
        None => {
            v.error(codes::ADDON_KIND, "addon.kind", "missing required field `kind`");
            String::new()
        }
        Some(Toml::String(s)) if s.trim().is_empty() => {
            v.error(codes::ADDON_KIND, "addon.kind", "`kind` must not be empty");
            String::new()
        }
        Some(Toml::String(s)) => {
            if !KNOWN_KINDS.contains(&s.as_str()) {
                v.warning(
                    codes::KIND_CUSTOM,
                    "addon.kind",
                    format!("custom addon kind `{s}` (not in the known kind list)"),
                );
            }
            s.clone()
        }
        Some(other) => {
            v.error(
                codes::ADDON_KIND,
                "addon.kind",
                format!("`kind` must be a string, got {}", toml_type_name(other)),
            );
            String::new()
        }
    };

    let description = v.opt_string(section, "description", "addon");
    let authors = v.opt_string_array(section, "authors", "addon");
    let license = v.opt_string(section, "license", "addon");

    let api_min = v
        .opt_string(section, "api_min", "addon")
        .and_then(|raw| parse_version_field(v, &raw, "addon.api_min"));

    let engine = match section.get("engine") {
        None => {
            v.error(
                codes::ADDON_ENGINE,
                "addon.engine",
                "missing required field `engine` (semver range, e.g. \">=1.0 <2\")",
            );
            fallback_range()
        }
        Some(Toml::String(s)) => match VersionRange::parse(s) {
            Ok(range) => range,
            Err(err) => {
                v.error(codes::ADDON_ENGINE, "addon.engine", err.to_string());
                fallback_range()
            }
        },
        Some(other) => {
            v.error(
                codes::ADDON_ENGINE,
                "addon.engine",
                format!("`engine` must be a string, got {}", toml_type_name(other)),
            );
            fallback_range()
        }
    };

    let sides = match v.opt_string(section, "sides", "addon") {
        Some(raw) => match Side::parse(&raw) {
            Some(side) => side,
            None => {
                v.error(
                    codes::ADDON_SIDES,
                    "addon.sides",
                    format!("invalid sides '{raw}': expected shared, client or server"),
                );
                Side::Shared
            }
        },
        None => Side::Shared,
    };

    let priority = v.opt_i32(section, "priority", "addon").unwrap_or(0);
    let save_compat = v.opt_u32(section, "save_compat", "addon").unwrap_or(1);

    let mut pack = false;
    if let Some(value) = section.get("pack") {
        match value {
            Toml::Boolean(b) => pack = *b,
            Toml::Table(t) => {
                pack = true;
                pack_meta = Some(parse_pack_table(v, t, "addon.pack"));
            }
            other => v.error(
                codes::FIELD_TYPE,
                "addon.pack",
                format!(
                    "`pack` must be a boolean or a table, got {}",
                    toml_type_name(other)
                ),
            ),
        }
    }

    let info = AddonInfo {
        id,
        name,
        version,
        kind,
        description,
        authors,
        license,
        api_min,
        engine,
        sides,
        priority,
        save_compat,
        pack,
    };
    (info, pack_meta)
}

pub(super) fn parse_pack_table(v: &mut Validator, table: &Table, path: &str) -> PackSection {
    v.check_unknown(table, path, &["name", "description", "preview"]);
    PackSection {
        name: v.opt_string(table, "name", path),
        description: v.opt_string(table, "description", path),
        preview: v.opt_string(table, "preview", path),
    }
}

pub(super) fn parse_dependencies(v: &mut Validator, table: &Table) -> Dependencies {
    let mut deps = Dependencies::default();
    let Some(value) = table.get("dependencies") else {
        return deps;
    };
    let Some(section) = v.expect_table(value, "dependencies") else {
        return deps;
    };
    v.check_unknown(
        section,
        "dependencies",
        &[
            "required",
            "optional",
            "conflicts",
            "load_after",
            "load_before",
            "provides",
        ],
    );
    deps.required = parse_dependency_list(v, section, "required");
    deps.optional = parse_dependency_list(v, section, "optional");
    deps.conflicts = parse_dependency_list(v, section, "conflicts");
    deps.load_after = parse_id_list(v, section, "load_after");
    deps.load_before = parse_id_list(v, section, "load_before");
    deps.provides = parse_provides(v, section, "provides");
    deps
}

fn parse_dependency_list(v: &mut Validator, section: &Table, key: &str) -> Vec<DependencySpec> {
    let path = format!("dependencies.{key}");
    let raw = v.opt_string_array(section, key, "dependencies");
    let mut out = Vec::new();
    for (i, item) in raw.iter().enumerate() {
        match parse_dependency_spec(item) {
            Ok(spec) => out.push(spec),
            Err(message) => v.error(codes::DEPENDENCY, format!("{path}[{i}]"), message),
        }
    }
    out
}

fn parse_id_list(v: &mut Validator, section: &Table, key: &str) -> Vec<AddonId> {
    let path = format!("dependencies.{key}");
    let raw = v.opt_string_array(section, key, "dependencies");
    let mut out = Vec::new();
    for (i, item) in raw.iter().enumerate() {
        match AddonId::parse(item) {
            Ok(id) => out.push(id),
            Err(err) => v.error(
                codes::DEPENDENCY,
                format!("{path}[{i}]"),
                format!("invalid addon id '{item}': {err}"),
            ),
        }
    }
    out
}

fn parse_provides(v: &mut Validator, section: &Table, key: &str) -> Vec<ProvidesSpec> {
    let raw = v.opt_string_array(section, key, "dependencies");
    let mut out = Vec::new();
    for (i, item) in raw.iter().enumerate() {
        match parse_provides_spec(item) {
            Ok(spec) => out.push(spec),
            Err(message) => v.error(codes::PROVIDES, format!("dependencies.{key}[{i}]"), message),
        }
    }
    out
}

fn valid_qualified_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-'))
}

fn parse_dependency_spec(raw: &str) -> Result<DependencySpec, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty dependency specification".to_string());
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let head = parts.next().unwrap_or("").trim();
    let rest = parts.next().map(str::trim).filter(|rest| !rest.is_empty());
    let (id, tag) = match head.split_once('@') {
        Some((name, tag)) => (name, Some(tag)),
        None => (head, None),
    };
    if !valid_qualified_name(id) {
        return Err(format!(
            "invalid dependency id '{id}': expected [a-z0-9_.-]{{1,64}}"
        ));
    }
    if let Some(tag) = tag {
        if !valid_provides_tag(tag) {
            return Err(format!(
                "invalid dependency tag '@{tag}': expected [A-Za-z0-9_.+-]{{1,32}}"
            ));
        }
    }
    let range = match rest {
        Some(rest) => Some(
            VersionRange::parse(rest)
                .map_err(|err| format!("invalid version range in '{raw}': {err}"))?,
        ),
        None => None,
    };
    Ok(DependencySpec {
        id: id.to_string(),
        tag: tag.map(str::to_string),
        range,
        raw: raw.to_string(),
    })
}

fn valid_provides_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 32
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'+'))
}

fn parse_provides_spec(raw: &str) -> Result<ProvidesSpec, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty provides specification".to_string());
    }
    let (name, tag) = match trimmed.split_once('@') {
        Some((name, tag)) => (name, Some(tag)),
        None => (trimmed, None),
    };
    if !valid_qualified_name(name) {
        return Err(format!(
            "invalid provided name '{name}': expected [a-z0-9_.-]{{1,64}}"
        ));
    }
    if let Some(tag) = tag {
        let valid = !tag.is_empty()
            && tag.len() <= 32
            && tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'+'));
        if !valid {
            return Err(format!(
                "invalid provides tag '@{tag}': expected [A-Za-z0-9_.+-]{{1,32}}"
            ));
        }
    }
    Ok(ProvidesSpec {
        name: name.to_string(),
        tag: tag.map(str::to_string),
        raw: raw.to_string(),
    })
}

pub(super) fn parse_content(v: &mut Validator, table: &Table) -> Vec<ContentLayer> {
    let mut layers = Vec::new();
    let Some(value) = table.get("content") else {
        return layers;
    };
    let Some(array) = v.expect_array(value, "content") else {
        return layers;
    };
    for (i, item) in array.iter().enumerate() {
        let path = format!("content[{i}]");
        let Some(section) = v.expect_table(item, &path) else {
            continue;
        };
        v.check_unknown(section, &path, &["path", "priority", "private", "exclude"]);
        let layer_path = v
            .opt_string(section, "path", &path)
            .unwrap_or_else(|| "content".to_string());
        if let Err(reason) = validate_relative_path(&layer_path) {
            v.error(
                codes::CONTENT_PATH,
                format!("{path}.path"),
                format!("invalid content path '{layer_path}': {reason}"),
            );
        }
        let priority = v.opt_i32(section, "priority", &path).unwrap_or(0);
        let private = v.opt_string_array(section, "private", &path);
        let exclude = v.opt_string_array(section, "exclude", &path);
        for (list_name, list) in [("private", &private), ("exclude", &exclude)] {
            for (j, mask) in list.iter().enumerate() {
                if mask.trim().is_empty() {
                    v.error(
                        codes::CONTENT_PATH,
                        format!("{path}.{list_name}[{j}]"),
                        "mask must not be empty",
                    );
                }
            }
        }
        layers.push(ContentLayer {
            path: layer_path,
            priority,
            private,
            exclude,
        });
    }
    layers
}

pub(super) fn validate_relative_path(path: &str) -> Result<(), &'static str> {
    if path.is_empty() {
        return Err("path must not be empty");
    }
    if path.starts_with('/') {
        return Err("path must be relative");
    }
    if path.contains('\\') {
        return Err("use '/' as the path separator");
    }
    if path.contains(':') {
        return Err("':' and drive prefixes are not allowed");
    }
    if path.contains('\0') {
        return Err("NUL is not allowed");
    }
    for part in path.split('/') {
        if part == ".." {
            return Err("`..` is not allowed");
        }
        if part.is_empty() || part == "." {
            return Err("empty or '.' path component");
        }
    }
    Ok(())
}

fn validate_lua_entry(v: &mut Validator, entry: &str, path: &str, addon_id: &AddonId) {
    let valid_chars = !entry.is_empty()
        && entry
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    let id = addon_id.as_str();
    let prefix = format!("{id}_");
    if !valid_chars || !(entry == id || entry.starts_with(&prefix)) {
        v.error(
            codes::LUA_ENTRY,
            path,
            format!("lua entry '{entry}' must be '{id}' or start with '{id}_' and use [a-z0-9_]"),
        );
    }
}

pub(super) fn parse_lua(v: &mut Validator, table: &Table, addon_id: &AddonId) -> Option<LuaSection> {
    let value = table.get("lua")?;
    let section = v.expect_table(value, "lua")?;
    v.check_unknown(section, "lua", &["entry", "modules", "context"]);
    let entry = v.opt_string(section, "entry", "lua");
    if let Some(entry) = &entry {
        validate_lua_entry(v, entry, "lua.entry", addon_id);
    }
    let modules = v.opt_string_array(section, "modules", "lua");
    for (i, module) in modules.iter().enumerate() {
        let valid = !module.is_empty()
            && module.len() <= 64
            && module
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !valid {
            v.error(
                codes::LUA_MODULE,
                format!("lua.modules[{i}]"),
                format!("invalid module name '{module}': expected [a-z0-9_]{{1,64}}"),
            );
        }
    }
    let mut contexts = Vec::new();
    if let Some(context_value) = section.get("context") {
        if let Some(array) = v.expect_array(context_value, "lua.context") {
            for (i, item) in array.iter().enumerate() {
                let path = format!("lua.context[{i}]");
                let Some(ctx_table) = v.expect_table(item, &path) else {
                    continue;
                };
                v.check_unknown(ctx_table, &path, &["side", "entry"]);
                let side_raw = v.req_string(ctx_table, "side", &path, codes::LUA_CONTEXT_SIDE);
                let side = match side_raw.as_deref() {
                    Some("client") => Side::Client,
                    Some("server") => Side::Server,
                    Some(other) => {
                        v.error(
                            codes::LUA_CONTEXT_SIDE,
                            format!("{path}.side"),
                            format!("invalid context side '{other}': expected client or server"),
                        );
                        Side::Client
                    }
                    None => Side::Client,
                };
                let entry = v
                    .req_string(ctx_table, "entry", &path, codes::LUA_ENTRY)
                    .unwrap_or_default();
                if !entry.is_empty() {
                    validate_lua_entry(v, &entry, &format!("{path}.entry"), addon_id);
                }
                contexts.push(LuaContext { side, entry });
            }
        }
    }
    Some(LuaSection {
        entry,
        modules,
        contexts,
    })
}

pub(super) fn parse_plugin(v: &mut Validator, table: &Table) -> Option<PluginSection> {
    let value = table.get("plugin")?;
    let section = v.expect_table(value, "plugin")?;
    v.check_unknown(
        section,
        "plugin",
        &["name", "abi", "api_min", "required", "entry"],
    );
    let name = match v.req_string(section, "name", "plugin", codes::PLUGIN_NAME) {
        Some(name) => {
            let valid = !name.is_empty()
                && name.len() <= 64
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
            if !valid {
                v.error(
                    codes::PLUGIN_NAME,
                    "plugin.name",
                    format!("invalid plugin name '{name}': expected [A-Za-z0-9_.-]{{1,64}}"),
                );
            }
            name
        }
        None => String::new(),
    };
    let abi_raw = v.opt_int(section, "abi", "plugin").unwrap_or(1);
    if abi_raw != i64::from(PluginSection::SUPPORTED_ABI) {
        v.error(
            codes::PLUGIN_ABI,
            "plugin.abi",
            format!(
                "unsupported plugin ABI {abi_raw}; this build supports ABI {}",
                PluginSection::SUPPORTED_ABI
            ),
        );
    }
    let abi = u32::try_from(abi_raw).unwrap_or(0);
    let api_min = v
        .opt_string(section, "api_min", "plugin")
        .and_then(|raw| parse_version_field(v, &raw, "plugin.api_min"));
    let required = v.opt_bool(section, "required", "plugin").unwrap_or(false);
    let entry = v
        .opt_string(section, "entry", "plugin")
        .unwrap_or_else(|| PluginSection::DEFAULT_ENTRY.to_string());
    if !is_c_identifier(&entry) {
        v.error(
            codes::PLUGIN_ENTRY,
            "plugin.entry",
            format!("invalid entry symbol '{entry}': expected a C identifier"),
        );
    }
    Some(PluginSection {
        name,
        abi,
        api_min,
        required,
        entry,
    })
}

fn is_c_identifier(s: &str) -> bool {
    let mut bytes = s.bytes();
    match bytes.next() {
        Some(b) if b.is_ascii_alphabetic() || b == b'_' => {}
        _ => return false,
    }
    s.len() <= 128 && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
