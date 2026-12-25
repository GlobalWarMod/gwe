//! Weapon section parsing of the legacy GW LTX parser: root sockets,
//! whitelists, required slots, defaults, addon adjustments, conflict
//! overrides and old-scheme sockets (plan 47 §2B).

use std::collections::{HashMap, HashSet};

use super::legacy::*;
use super::legacy_util::*;
use crate::attachment::defs::*;
use crate::attachment::types::*;

struct SlotLine {
    code: u16,
    truncated: bool,
    hud: Transform,
    bones: Vec<String>,
}

fn parse_slot_line(raw: &str) -> Option<SlotLine> {
    let value = raw.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("none") {
        return None;
    }
    let parts: Vec<&str> = value.split(',').collect();
    if parts.len() < 7 {
        return None;
    }
    let (code, truncated) = parse_code(parts[0])?;
    let mut nums = [0.0f32; 6];
    for (i, num) in nums.iter_mut().enumerate() {
        let v = parts[i + 1].trim().parse::<f32>().ok()?;
        if !v.is_finite() {
            return None;
        }
        *num = v;
    }
    let mut bones: Vec<String> = Vec::new();
    for part in parts.iter().skip(7).take(2) {
        let token = part.trim().split_whitespace().next().unwrap_or("");
        if !token.is_empty() {
            bones.push(token.to_ascii_lowercase());
        }
    }
    Some(SlotLine {
        code,
        truncated,
        hud: Transform::new([nums[0], nums[1], nums[2]], [nums[3], nums[4], nums[5]]),
        bones,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn parse_weapon(
    sec: &Section,
    sections: &[Section],
    index: &HashMap<String, usize>,
    addon_names: &HashSet<String>,
    codes: &mut Vec<u16>,
    warnings: &mut Vec<String>,
    max: usize,
) -> WeaponSockets {
    let mut ws = WeaponSockets::new(&sec.name);
    ws.use_attachment_system = truthy(sec.get("use_attachment_system"));
    ws.parent_section = sec
        .get("parent_section")
        .map(|v| strip(v).to_ascii_lowercase())
        .filter(|v| !v.is_empty() && v != "none");
    // Slot lines: own section, or `parent_section` when it owns `slot_1`.
    let slot_src: &Section = if sec.has("addon_slot_1_offset") {
        sec
    } else {
        ws.parent_section
            .as_ref()
            .and_then(|p| index.get(p))
            .map(|i| &sections[*i])
            .filter(|s| s.has("addon_slot_1_offset"))
            .unwrap_or(sec)
    };
    let mut slot_names: Vec<String> = Vec::new();
    for n in 1..=64u32 {
        let key = format!("addon_slot_{n}_offset");
        let Some(raw) = slot_src.get(&key) else {
            break;
        };
        if parse_slot_line(raw).is_some() {
            slot_names.push(n.to_string());
        } else if !raw.trim().is_empty() && !raw.trim().eq_ignore_ascii_case("none") {
            warn(warnings, format!("[{}]: invalid `{key}` line `{raw}`", sec.name), max);
        }
    }
    for name in LEGACY_NAMED_SOCKETS {
        let key = format!("addon_slot_{name}_offset");
        let Some(raw) = slot_src.get(&key) else {
            continue;
        };
        if parse_slot_line(raw).is_some() {
            slot_names.push((*name).to_owned());
        } else if !raw.trim().is_empty() && !raw.trim().eq_ignore_ascii_case("none") {
            warn(warnings, format!("[{}]: invalid `{key}` line `{raw}`", sec.name), max);
        }
    }
    for name in &slot_names {
        let key = format!("addon_slot_{name}_offset");
        let Some(line) = slot_src.get(&key).and_then(parse_slot_line) else {
            continue;
        };
        let socket_id = format!("slot_{name}");
        let mut socket = SocketDef::new(&socket_id, &legacy_mount_id(line.code));
        socket.hud = line.hud;
        socket.bone = line.bones.first().cloned();
        codes.push(line.code);
        if line.truncated {
            warn(
                warnings,
                format!("[{}]: `{key}` slot_type truncated to u16", sec.name),
                max,
            );
        }
        if let Some(raw) = slot_src.get(&format!("{key}_world")) {
            match parse_floats(raw, 6) {
                Some(v) => {
                    socket.world = Some(Transform::new([v[0], v[1], v[2]], [v[3], v[4], v[5]]))
                }
                None => warn(
                    warnings,
                    format!("[{}]: invalid `{key}_world` line `{raw}`", sec.name),
                    max,
                ),
            }
        }
        if let Some(raw) = slot_src.get(&format!("{key}_2")) {
            match parse_floats(raw, 6) {
                Some(v) => {
                    let offset = Transform::new([v[0], v[1], v[2]], [v[3], v[4], v[5]]);
                    if let Some(second) = line.bones.get(1) {
                        socket.second_bone = Some(SecondBone {
                            bone: second.clone(),
                            offset,
                        });
                    } else {
                        warn(
                            warnings,
                            format!("[{}]: `{key}_2` without a second bone", sec.name),
                            max,
                        );
                    }
                }
                None => warn(
                    warnings,
                    format!("[{}]: invalid `{key}_2` line `{raw}`", sec.name),
                    max,
                ),
            }
        }
        ws.sockets.push(socket);
    }
    // Whitelists `<slot>_addons` (own section, then the slot-line source).
    for position in 0..ws.sockets.len() {
        let socket_id = ws.sockets[position].id.clone();
        let key = format!("{socket_id}_addons");
        let raw = sec.get(&key).or_else(|| slot_src.get(&key));
        if let Some(raw) = raw {
            let list = parse_section_list(raw);
            if !list.is_empty() {
                ws.sockets[position].whitelist = Some(list);
            }
        }
    }
    // `dont_detachable_slots`.
    if let Some(raw) = sec.get("dont_detachable_slots") {
        for name in parse_section_list(raw) {
            match ws.socket_mut(&name) {
                Some(socket) => socket.required = true,
                None => warn(
                    warnings,
                    format!("[{}]: dont_detachable_slots names unknown slot `{name}`", sec.name),
                    max,
                ),
            }
        }
    }
    // Defaults (`slot_X = section`, `slot_X.addon.slot_Y = section[|ort]`).
    for (key, value) in &sec.items {
        let lower = key.to_ascii_lowercase();
        if lower.contains('.') {
            match DefaultAddon::parse_key(&lower, value) {
                Ok(default) => {
                    if addon_names.contains(&default.section) {
                        ws.defaults.push(default);
                    } else {
                        warn(
                            warnings,
                            format!(
                                "[{}]: default `{lower}` names unknown addon `{}`",
                                sec.name, default.section
                            ),
                            max,
                        );
                    }
                }
                Err(e) => warn(warnings, format!("[{}]: {e}", sec.name), max),
            }
            continue;
        }
        if ws.socket(&lower).is_none() {
            continue;
        }
        let section = strip(value).to_ascii_lowercase();
        if section.is_empty() || section == "none" {
            continue;
        }
        if section.contains('|') || !addon_names.contains(&section) {
            warn(
                warnings,
                format!("[{}]: default `{lower}` names unknown addon `{section}`", sec.name),
                max,
            );
            continue;
        }
        ws.defaults.push(DefaultAddon::root(&lower, &section));
    }
    // `<addon>_scale` / `<addon>_offset`.
    for (key, value) in &sec.items {
        let lower = key.to_ascii_lowercase();
        let (base, scale) = if let Some(base) = lower.strip_suffix("_scale") {
            (base.to_owned(), true)
        } else if let Some(base) = lower.strip_suffix("_offset") {
            (base.to_owned(), false)
        } else {
            continue;
        };
        if !addon_names.contains(&base) {
            continue;
        }
        let position = match ws.addon_adjust.iter().position(|a| a.section == base) {
            Some(pos) => pos,
            None => {
                ws.addon_adjust.push(AddonAdjust {
                    section: base.clone(),
                    scale: None,
                    offset: None,
                    offset_allowed: false,
                });
                ws.addon_adjust.len() - 1
            }
        };
        if scale {
            ws.addon_adjust[position].scale = f32_of(sec, &lower);
        } else {
            match parse_floats(value, 3) {
                Some(v) => {
                    ws.addon_adjust[position].offset = Some([v[0], v[1], v[2]]);
                    ws.addon_adjust[position].offset_allowed = ws.whitelisted(&base);
                }
                None => warn(
                    warnings,
                    format!("[{}]: invalid `{lower}` offset `{value}`", sec.name),
                    max,
                ),
            }
        }
    }
    // Conflict overrides of the weapon section.
    for (key, value) in &sec.items {
        let lower = key.to_ascii_lowercase();
        let Some((base, field)) = split_conflict_key(&lower) else {
            continue;
        };
        if base == "attachment" {
            continue;
        }
        let is_slot = ws.socket(base).is_some() || base.starts_with("slot_");
        if is_slot {
            let position = match ws.slot_overrides.iter().position(|e| e.socket == base) {
                Some(pos) => pos,
                None => {
                    ws.slot_overrides.push(SlotConflictEntry {
                        socket: base.to_owned(),
                        conflict: SlotConflict::default(),
                    });
                    ws.slot_overrides.len() - 1
                }
            };
            set_slot_conflict(&mut ws.slot_overrides[position].conflict, field, value);
            if let Some(socket) = ws.socket_mut(base) {
                set_slot_conflict(&mut socket.conflict, field, value);
            }
        } else if addon_names.contains(base) {
            set_addon_override(&mut ws.addon_overrides, base, field, value);
        } else {
            warn(
                warnings,
                format!("[{}]: conflict override `{lower}` has unknown target `{base}`", sec.name),
                max,
            );
        }
    }
    if let Some(raw) = sec.get("attachment_system_offset_on_world_model") {
        match parse_floats(raw, 4) {
            Some(v) => ws.world_offset = Some([v[0], v[1], v[2], v[3]]),
            None => warn(
                warnings,
                format!("[{}]: invalid attachment_system_offset_on_world_model `{raw}`", sec.name),
                max,
            ),
        }
    }
    // Old-scheme keys and legacy sockets.
    let legacy = &mut ws.legacy_weapon;
    legacy.scopes = opt_path(sec.get("scopes")).map(|v| v.to_ascii_lowercase());
    legacy.scope_status = i64_of(sec, "scope_status").map(|v| v as i32);
    legacy.silencer_name = opt_path(sec.get("silencer_name")).map(|v| v.to_ascii_lowercase());
    legacy.silencer_status = i64_of(sec, "silencer_status").map(|v| v as i32);
    legacy.grenade_launcher_name =
        opt_path(sec.get("grenade_launcher_name")).map(|v| v.to_ascii_lowercase());
    legacy.grenade_launcher_status = i64_of(sec, "grenade_launcher_status").map(|v| v as i32);
    legacy.addon_flags = sec
        .get("addon_flags")
        .map(|v| parse_section_list(v))
        .unwrap_or_default();
    legacy.scope_icon = icon_offset(sec, "scope_x", "scope_y");
    legacy.silencer_icon = icon_offset(sec, "silencer_x", "silencer_y");
    legacy.launcher_icon = icon_offset(sec, "grenade_launcher_x", "grenade_launcher_y");
    legacy.laser_status = truthy(sec.get("laser_status"));
    let has_scope = ws.legacy_weapon.scopes.is_some()
        || ws.legacy_weapon.scope_status.unwrap_or(0) > 0
        || ws.legacy_weapon.addon_flags.iter().any(|f| f == "scope");
    if has_scope && !ws.use_attachment_system {
        ws.sockets.push(SocketDef::new("scope", MOUNT_LEGACY_SCOPE));
    }
    let has_silencer = ws.legacy_weapon.silencer_name.is_some()
        || ws.legacy_weapon.silencer_status.unwrap_or(0) > 0
        || ws.legacy_weapon.addon_flags.iter().any(|f| f == "silencer");
    if has_silencer {
        ws.sockets.push(SocketDef::new("silencer", MOUNT_LEGACY_SILENCER));
    }
    let has_launcher = ws.legacy_weapon.grenade_launcher_name.is_some()
        || ws.legacy_weapon.grenade_launcher_status.unwrap_or(0) > 0
        || ws
            .legacy_weapon
            .addon_flags
            .iter()
            .any(|f| f == "grenade_launcher");
    if has_launcher {
        ws.sockets.push(SocketDef::new("launcher", MOUNT_LEGACY_LAUNCHER));
    }
    ws
}

fn icon_offset(sec: &Section, key_x: &str, key_y: &str) -> Option<[i32; 2]> {
    let x = i64_of(sec, key_x)?;
    let y = i64_of(sec, key_y).unwrap_or(0);
    Some([x as i32, y as i32])
}

