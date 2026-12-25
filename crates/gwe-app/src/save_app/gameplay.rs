//! `Player` and `HUD` payload codecs for the app save/load pipeline.

use gwe_save::{Reader, Writer};

use crate::player::{PlayerConfig, PlayerSystem};

use super::LuaUiApp;

// ---- Player payload -------------------------------------------------------

pub(super) fn encode_player(player: Option<&PlayerSystem>) -> Vec<u8> {
    let mut w = Writer::new();
    let Some(pl) = player else {
        w.bool(false);
        return w.into_vec();
    };
    w.bool(true);
    let cfg = &pl.controller.cfg;
    for value in [
        cfg.walk_speed,
        cfg.run_speed,
        cfg.sprint_speed,
        cfg.ground_accel,
        cfg.ground_friction,
        cfg.air_control,
        cfg.gravity,
        cfg.jump_speed,
        cfg.eye_height,
        cfg.capsule_half_height,
        cfg.capsule_radius,
        cfg.max_slope_deg,
        cfg.max_step_height,
        cfg.step_rise_speed,
        cfg.snap_to_ground,
        cfg.mouse_sensitivity,
        cfg.max_pitch,
        cfg.fov_y_deg,
        cfg.start_yaw,
    ] {
        w.f32(value);
    }
    let p = &pl.controller.player;
    for v in [p.position, p.velocity, p.horizontal_velocity, p.spawn] {
        w.f32(v.x);
        w.f32(v.y);
        w.f32(v.z);
    }
    let prev = pl.controller.prev_position;
    w.f32(prev.x);
    w.f32(prev.y);
    w.f32(prev.z);
    w.f32(p.yaw);
    w.f32(p.pitch);
    w.bool(p.grounded);
    w.f32(pl.controller.jump_buffer());
    w.bool(pl.pending_jump());
    w.f32(pl.alpha());
    w.f64(pl.player_clock().accumulator());
    w.f32(pl.player_clock().alpha());
    w.into_vec()
}

#[derive(Clone, Debug)]
pub(super) struct PlayerData {
    pub(super) cfg: PlayerConfig,
    pub(super) position: [f32; 3],
    pub(super) velocity: [f32; 3],
    pub(super) horizontal_velocity: [f32; 3],
    pub(super) spawn: [f32; 3],
    pub(super) prev_position: [f32; 3],
    pub(super) yaw: f32,
    pub(super) pitch: f32,
    pub(super) grounded: bool,
    pub(super) jump_buffer: f32,
    pub(super) pending_jump: bool,
    pub(super) alpha: f32,
    pub(super) clock_acc: f64,
    pub(super) clock_alpha: f32,
}

pub(super) fn decode_player(payload: &[u8]) -> Result<Option<PlayerData>, String> {
    let mut r = Reader::new(payload);
    let present = r.bool().map_err(|e| format!("Player: {e}"))?;
    if !present {
        if !r.is_empty() {
            return Err(format!(
                "Player: {} trailing byte(s) after the absent marker",
                r.remaining()
            ));
        }
        return Ok(None);
    }
    let mut cfg = PlayerConfig::default();
    let mut cfg_values = [0.0f32; 19];
    for (index, slot) in cfg_values.iter_mut().enumerate() {
        let value = r.f32().map_err(|e| format!("Player: config[{index}]: {e}"))?;
        if !value.is_finite() {
            return Err(format!("Player: config[{index}] is not finite ({value})"));
        }
        *slot = value;
    }
    cfg.walk_speed = cfg_values[0];
    cfg.run_speed = cfg_values[1];
    cfg.sprint_speed = cfg_values[2];
    cfg.ground_accel = cfg_values[3];
    cfg.ground_friction = cfg_values[4];
    cfg.air_control = cfg_values[5];
    cfg.gravity = cfg_values[6];
    cfg.jump_speed = cfg_values[7];
    cfg.eye_height = cfg_values[8];
    cfg.capsule_half_height = cfg_values[9];
    cfg.capsule_radius = cfg_values[10];
    cfg.max_slope_deg = cfg_values[11];
    cfg.max_step_height = cfg_values[12];
    cfg.step_rise_speed = cfg_values[13];
    cfg.snap_to_ground = cfg_values[14];
    cfg.mouse_sensitivity = cfg_values[15];
    cfg.max_pitch = cfg_values[16];
    cfg.fov_y_deg = cfg_values[17];
    cfg.start_yaw = cfg_values[18];
    if cfg.capsule_half_height <= 0.0 || cfg.capsule_radius <= 0.0 || cfg.eye_height <= 0.0 {
        return Err(format!(
            "Player: invalid capsule/eye config ({}, {}, {})",
            cfg.capsule_half_height, cfg.capsule_radius, cfg.eye_height
        ));
    }
    let mut read_vec3 = |what: &str| -> Result<[f32; 3], String> {
        let x = r.f32().map_err(|e| format!("Player: {what}.x: {e}"))?;
        let y = r.f32().map_err(|e| format!("Player: {what}.y: {e}"))?;
        let z = r.f32().map_err(|e| format!("Player: {what}.z: {e}"))?;
        if !(x.is_finite() && y.is_finite() && z.is_finite()) {
            return Err(format!("Player: {what} is not finite ({x}, {y}, {z})"));
        }
        Ok([x, y, z])
    };
    let position = read_vec3("position")?;
    let velocity = read_vec3("velocity")?;
    let horizontal_velocity = read_vec3("horizontal_velocity")?;
    let spawn = read_vec3("spawn")?;
    let prev_position = read_vec3("prev_position")?;
    let yaw = r.f32().map_err(|e| format!("Player: yaw: {e}"))?;
    let pitch = r.f32().map_err(|e| format!("Player: pitch: {e}"))?;
    if !(yaw.is_finite() && pitch.is_finite()) {
        return Err(format!("Player: yaw/pitch not finite ({yaw}, {pitch})"));
    }
    let grounded = r.bool().map_err(|e| format!("Player: grounded: {e}"))?;
    let jump_buffer = r.f32().map_err(|e| format!("Player: jump_buffer: {e}"))?;
    let pending_jump = r.bool().map_err(|e| format!("Player: pending_jump: {e}"))?;
    let alpha = r.f32().map_err(|e| format!("Player: alpha: {e}"))?;
    let clock_acc = r.f64().map_err(|e| format!("Player: clock acc: {e}"))?;
    let clock_alpha = r.f32().map_err(|e| format!("Player: clock alpha: {e}"))?;
    if !(jump_buffer.is_finite() && alpha.is_finite() && clock_acc.is_finite() && clock_alpha.is_finite())
    {
        return Err("Player: non-finite jump/clock state".to_owned());
    }
    if !r.is_empty() {
        return Err(format!(
            "Player: {} trailing byte(s) in the section payload",
            r.remaining()
        ));
    }
    Ok(Some(PlayerData {
        cfg,
        position,
        velocity,
        horizontal_velocity,
        spawn,
        prev_position,
        yaw,
        pitch,
        grounded,
        jump_buffer,
        pending_jump,
        alpha,
        clock_acc,
        clock_alpha,
    }))
}

// ---- HUD payload ----------------------------------------------------------

pub(super) fn encode_hud(ui_lua: Option<&LuaUiApp>) -> Vec<u8> {
    let mut w = Writer::new();
    match ui_lua.and_then(|ui| ui.hud()) {
        Some(hud) => {
            let (open, selected, scroll) = hud.save_ui_state();
            w.bool(true);
            w.bool(open);
            w.u32(selected.min(u32::MAX as usize) as u32);
            w.f32(scroll);
        }
        None => w.bool(false),
    }
    w.into_vec()
}

#[derive(Clone, Debug)]
pub(super) struct HudData {
    pub(super) open: bool,
    pub(super) selected: usize,
    pub(super) scroll: f32,
}

pub(super) fn decode_hud(payload: &[u8]) -> Result<Option<HudData>, String> {
    let mut r = Reader::new(payload);
    let present = r.bool().map_err(|e| format!("HUD: {e}"))?;
    if !present {
        if !r.is_empty() {
            return Err(format!("HUD: {} trailing byte(s)", r.remaining()));
        }
        return Ok(None);
    }
    let open = r.bool().map_err(|e| format!("HUD open: {e}"))?;
    let selected = r.u32().map_err(|e| format!("HUD selected: {e}"))? as usize;
    let scroll = r.f32().map_err(|e| format!("HUD scroll: {e}"))?;
    if !scroll.is_finite() {
        return Err("HUD: scroll is not finite".to_owned());
    }
    if !r.is_empty() {
        return Err(format!("HUD: {} trailing byte(s)", r.remaining()));
    }
    Ok(Some(HudData {
        open,
        selected,
        scroll,
    }))
}
