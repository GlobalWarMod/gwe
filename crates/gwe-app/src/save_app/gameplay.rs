//! `Player` and `HUD` payload codecs for the app save/load pipeline.

use gwe_save::{Reader, Writer};

use crate::player::{PlayerConfig, PlayerSystem, ProfileSource};

use super::LuaUiApp;

// ---- Player payload -------------------------------------------------------

/// Profile the `Player` section writes (plan 71 M1): the one shared profile
/// check decides whether the live profile may be written, so a save can
/// never contain a profile the reader rejects. A rejected live profile
/// (a bug: the controller only applies validated profiles) writes the
/// default profile instead and logs the error naming the field.
pub(super) fn save_profile(cfg: &PlayerConfig) -> PlayerConfig {
    match cfg.validated(ProfileSource::Save) {
        Ok(valid) => valid,
        Err(e) => {
            log::error!(
                "save: Player section: {e}; writing the default player profile instead"
            );
            PlayerConfig::default()
        }
    }
}

pub(super) fn encode_player(player: Option<&PlayerSystem>) -> Vec<u8> {
    let mut w = Writer::new();
    let Some(pl) = player else {
        w.bool(false);
        return w.into_vec();
    };
    w.bool(true);
    // Plan 71 M1: validate the profile before writing it (the shared check).
    let cfg = save_profile(&pl.controller.cfg);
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
    // Plan 71 M1: the written pitch must satisfy the clamp of the profile
    // that is actually written (the reader rejects a pitch outside it); a
    // profile replaced by the default on an invalid live config must not
    // leave an unreadable pitch behind.
    let pitch = if p.pitch.is_finite() {
        p.pitch.clamp(-cfg.max_pitch, cfg.max_pitch)
    } else {
        0.0
    };
    w.f32(pitch);
    w.bool(p.grounded);
    w.f32(pl.controller.jump_buffer());
    // Plan 93/S2: the post-edge jump grace (coyote time) decides whether a
    // jump press right after a load is still accepted, so it is part of the
    // section (Player payload version 2).
    w.f32(pl.controller.edge_grace());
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
    pub(super) edge_grace: f32,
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
        // Plan 70 B3: the field name travels with every config rejection, so a
        // non-finite value rejected here names the field like `cfg.validate`.
        let name = gwe_net_session::player::PLAYER_CONFIG_FIELDS[index];
        let value = r
            .f32()
            .map_err(|e| format!("Player: config[{index}] {name}: {e}"))?;
        if !value.is_finite() {
            return Err(format!(
                "Player: config[{index}] {name} is not finite ({value})"
            ));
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
    // Plan 67 T3: the whole controller profile is validated by the one
    // shared check the live controller is defined for (a negative
    // `max_pitch` used to pass here and invert the pitch clamp). Plan 71 M1:
    // the error names the profile source and the violated field.
    cfg.validate_from(ProfileSource::Save)
        .map_err(|e| format!("Player: {e}"))?;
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
    // Plan 67 T3: the restored look angles must already satisfy the clamp of
    // the restored profile (a saved pitch outside `max_pitch` would be frozen
    // outside the limit until the next mouse move).
    if pitch.abs() > cfg.max_pitch {
        return Err(format!(
            "Player: pitch {pitch} is outside the restored max_pitch {}",
            cfg.max_pitch
        ));
    }
    let grounded = r.bool().map_err(|e| format!("Player: grounded: {e}"))?;
    let jump_buffer = r.f32().map_err(|e| format!("Player: jump_buffer: {e}"))?;
    let edge_grace = r.f32().map_err(|e| format!("Player: edge_grace: {e}"))?;
    let pending_jump = r.bool().map_err(|e| format!("Player: pending_jump: {e}"))?;
    let alpha = r.f32().map_err(|e| format!("Player: alpha: {e}"))?;
    let clock_acc = r.f64().map_err(|e| format!("Player: clock acc: {e}"))?;
    let clock_alpha = r.f32().map_err(|e| format!("Player: clock alpha: {e}"))?;
    if !(jump_buffer.is_finite()
        && edge_grace.is_finite()
        && alpha.is_finite()
        && clock_acc.is_finite()
        && clock_alpha.is_finite())
    {
        return Err("Player: non-finite jump/timer/clock state".to_owned());
    }
    // Plan 67 T3: the jump buffer, the interpolation alpha and the fixed
    // clock accumulator live in bounded intervals; a value outside them is a
    // corrupt payload, not something to clamp silently.
    if !(0.0..=gwe_net_session::player::JUMP_BUFFER_SECS).contains(&jump_buffer) {
        return Err(format!(
            "Player: jump_buffer {jump_buffer} is outside 0..={}",
            gwe_net_session::player::JUMP_BUFFER_SECS
        ));
    }
    if !(0.0..=gwe_net_session::player::EDGE_GRACE_SECS).contains(&edge_grace) {
        return Err(format!(
            "Player: edge_grace {edge_grace} is outside 0..={}",
            gwe_net_session::player::EDGE_GRACE_SECS
        ));
    }
    if !(0.0..=1.0).contains(&alpha) {
        return Err(format!("Player: alpha {alpha} is outside 0..=1"));
    }
    let step = f64::from(gwe_net_session::player_clock::FIXED_DT);
    if !(0.0..step).contains(&clock_acc) {
        return Err(format!(
            "Player: clock accumulator {clock_acc} is outside 0..{step}"
        ));
    }
    if !(0.0..1.0).contains(&clock_alpha) {
        return Err(format!("Player: clock alpha {clock_alpha} is outside 0..1"));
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
        edge_grace,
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

#[cfg(test)]
mod t3_player_tests {
    use super::*;
    use gwe_net_session::player::{PlayerController, EDGE_GRACE_SECS, JUMP_BUFFER_SECS};
    use gwe_net_session::player_clock::FIXED_DT;

    /// Mutable copy of a `Player` payload that the tests corrupt one field at
    /// a time (plan 67 T3: boundary, neighbour and NaN/Inf values through the
    /// real codec, not byte fuzzing).
    #[derive(Clone)]
    struct Payload {
        cfg: [f32; 19],
        vecs: [[f32; 3]; 5],
        yaw: f32,
        pitch: f32,
        grounded: bool,
        jump_buffer: f32,
        edge_grace: f32,
        pending_jump: bool,
        alpha: f32,
        clock_acc: f64,
        clock_alpha: f32,
    }

    impl Payload {
        fn valid() -> Self {
            let cfg = PlayerConfig::default();
            Self {
                cfg: [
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
                ],
                vecs: [
                    [0.0, 0.0, 0.0],
                    [0.0, 0.0, 0.0],
                    [0.0, 0.0, 0.0],
                    [0.0, 0.0, 0.0],
                    [0.0, 0.0, 0.0],
                ],
                yaw: 0.0,
                pitch: 0.0,
                grounded: true,
                jump_buffer: 0.05,
                edge_grace: EDGE_GRACE_SECS * 0.5,
                pending_jump: false,
                alpha: 0.5,
                clock_acc: f64::from(FIXED_DT) * 0.5,
                clock_alpha: 0.5,
            }
        }

        fn encode(&self) -> Vec<u8> {
            let mut w = Writer::new();
            w.bool(true);
            for v in self.cfg {
                w.f32(v);
            }
            for v in self.vecs {
                for c in v {
                    w.f32(c);
                }
            }
            w.f32(self.yaw);
            w.f32(self.pitch);
            w.bool(self.grounded);
            w.f32(self.jump_buffer);
            w.f32(self.edge_grace);
            w.bool(self.pending_jump);
            w.f32(self.alpha);
            w.f64(self.clock_acc);
            w.f32(self.clock_alpha);
            w.into_vec()
        }

        fn decode(&self) -> Result<Option<PlayerData>, String> {
            decode_player(&self.encode())
        }

        /// Payload whose 19 config slots come from `cfg` (plan 71 M1 tests:
        /// the same bytes `encode_player` writes go through the reader).
        fn with_cfg(cfg: &PlayerConfig) -> Self {
            let mut p = Self::valid();
            p.cfg = [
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
            ];
            p.pitch = 0.0;
            p
        }
    }

    #[test]
    fn valid_player_payload_roundtrips() {
        let p = Payload::valid();
        let data = p.decode().expect("valid payload").expect("player present");
        assert_eq!(data.jump_buffer.to_bits(), p.jump_buffer.to_bits());
        assert_eq!(data.edge_grace.to_bits(), p.edge_grace.to_bits());
        assert_eq!(data.alpha.to_bits(), p.alpha.to_bits());
        assert_eq!(data.clock_acc.to_bits(), p.clock_acc.to_bits());
        assert_eq!(data.clock_alpha.to_bits(), p.clock_alpha.to_bits());
        assert_eq!(data.cfg.max_pitch.to_bits(), p.cfg[16].to_bits());
        // The next action after a load clamps to the restored positive limit.
        let mut controller = PlayerController::new(glam::Vec3::ZERO, data.cfg);
        controller.player.yaw = data.yaw;
        controller.player.pitch = data.pitch;
        controller.look(0.0, -1_000_000.0);
        assert!(controller.player.pitch > 0.0);
        assert!(controller.player.pitch <= data.cfg.max_pitch);
        controller.look(0.0, 1_000_000.0);
        assert!(controller.player.pitch < 0.0);
        assert!(controller.player.pitch >= -data.cfg.max_pitch);
    }

    #[test]
    fn negative_and_out_of_range_profile_is_rejected() {
        let cases: Vec<(&str, usize, f32)> = vec![
            ("max_pitch", 16, -1.0),
            ("max_pitch", 16, -0.001),
            ("max_pitch", 16, 0.0),
            ("max_pitch", 16, f32::NAN),
            ("max_pitch", 16, f32::INFINITY),
            ("max_pitch", 16, 2.0),
            ("eye_height", 8, 0.0),
            ("eye_height", 8, -1.0),
            ("eye_height", 8, f32::NAN),
            ("capsule_half_height", 9, 0.0),
            ("capsule_half_height", 9, -0.1),
            ("capsule_half_height", 9, f32::INFINITY),
            ("capsule_radius", 10, 0.0),
            ("capsule_radius", 10, -0.1),
            ("capsule_radius", 10, f32::NAN),
            ("walk_speed", 0, -4.0),
            ("ground_accel", 3, 0.0),
            ("air_control", 5, 1.5),
            ("gravity", 6, 19.62),
            ("jump_speed", 7, 0.0),
            ("max_slope_deg", 11, -1.0),
            ("max_slope_deg", 11, 90.5),
            ("max_step_height", 12, -0.01),
            ("snap_to_ground", 14, -0.25),
            ("fov_y_deg", 17, 180.0),
            ("fov_y_deg", 17, f32::NAN),
            // Plan 71 M1 boundaries: step rise near zero, oversized capsule,
            // eye/step height and speed/acceleration consistency.
            ("step_rise_speed", 13, 0.0),
            ("step_rise_speed", 13, -1.0),
            ("step_rise_speed", 13, 0.001),
            ("capsule_radius", 10, 5.0),
            ("capsule_half_height", 9, 5.0),
            ("eye_height", 8, 5.0),
            ("max_step_height", 12, 2.0),
            ("run_speed", 1, 1.0),
            ("sprint_speed", 2, 1.0),
            ("ground_accel", 3, 0.01),
        ];
        for (name, index, value) in cases {
            let mut p = Payload::valid();
            p.cfg[index] = value;
            let err = p.decode().expect_err("corrupt profile must be rejected");
            assert!(err.contains(name), "{name}={value}: unexpected error: {err}");
        }
    }

    #[test]
    fn saved_state_boundaries_and_neighbours_are_enforced() {
        // Boundaries accepted.
        let mut ok = Payload::valid();
        ok.cfg[16] = std::f32::consts::FRAC_PI_2;
        ok.pitch = std::f32::consts::FRAC_PI_2;
        ok.jump_buffer = JUMP_BUFFER_SECS;
        ok.edge_grace = EDGE_GRACE_SECS;
        ok.alpha = 1.0;
        ok.clock_acc = 0.0;
        ok.clock_alpha = 0.0;
        ok.decode().expect("boundary values load");
        let mut ok = Payload::valid();
        ok.pitch = -ok.cfg[16];
        ok.jump_buffer = 0.0;
        ok.edge_grace = 0.0;
        ok.alpha = 0.0;
        ok.clock_acc = f64::from(FIXED_DT) - 1e-9;
        ok.clock_alpha = 0.999_999;
        ok.decode().expect("lower boundary values load");

        // Neighbours and non-finite values rejected, with their field named.
        let mut bad = Payload::valid();
        bad.pitch = bad.cfg[16] + 1e-3;
        assert!(bad.decode().unwrap_err().contains("pitch"));
        let mut bad = Payload::valid();
        bad.pitch = -bad.cfg[16] - 1e-3;
        assert!(bad.decode().unwrap_err().contains("pitch"));
        let mut bad = Payload::valid();
        bad.jump_buffer = JUMP_BUFFER_SECS + 1e-4;
        assert!(bad.decode().unwrap_err().contains("jump_buffer"));
        let mut bad = Payload::valid();
        bad.jump_buffer = -0.001;
        assert!(bad.decode().unwrap_err().contains("jump_buffer"));
        let mut bad = Payload::valid();
        bad.edge_grace = EDGE_GRACE_SECS + 1e-4;
        assert!(bad.decode().unwrap_err().contains("edge_grace"));
        let mut bad = Payload::valid();
        bad.edge_grace = -0.001;
        assert!(bad.decode().unwrap_err().contains("edge_grace"));
        let mut bad = Payload::valid();
        bad.edge_grace = f32::NAN;
        assert!(bad.decode().unwrap_err().contains("non-finite"));
        let mut bad = Payload::valid();
        bad.alpha = 1.000_001;
        assert!(bad.decode().unwrap_err().contains("alpha"));
        let mut bad = Payload::valid();
        bad.alpha = -0.001;
        assert!(bad.decode().unwrap_err().contains("alpha"));
        let mut bad = Payload::valid();
        bad.clock_acc = f64::from(FIXED_DT);
        assert!(bad.decode().unwrap_err().contains("clock accumulator"));
        let mut bad = Payload::valid();
        bad.clock_acc = -1e-9;
        assert!(bad.decode().unwrap_err().contains("clock accumulator"));
        let mut bad = Payload::valid();
        bad.clock_acc = f64::NAN;
        assert!(bad.decode().unwrap_err().contains("non-finite"));
        let mut bad = Payload::valid();
        bad.clock_alpha = 1.0;
        assert!(bad.decode().unwrap_err().contains("clock alpha"));
        let mut bad = Payload::valid();
        bad.clock_alpha = f32::NAN;
        assert!(bad.decode().unwrap_err().contains("non-finite"));
    }

    #[test]
    fn rejected_profile_names_its_source_in_the_save_reader() {
        // Plan 71 M1: the reader validates with the one shared check and
        // names the source (`save`) and the violated field.
        let mut bad = Payload::valid();
        bad.cfg[5] = 1.5; // air_control
        let err = bad.decode().expect_err("air_control 1.5 is rejected");
        assert!(err.contains("air_control"), "{err}");
        assert!(err.contains("save"), "{err}");
    }

    #[test]
    fn ltx_air_control_1_5_roundtrips_through_save_and_load_consistently() {
        // Plan 71 M1: LTX `air_control_param = 1.5` used to be parsed as 1.5
        // and written to a save the reader refuses. With the shared policy
        // the LTX profile is normalised when parsed, accepted at start
        // (`validated(Session)`), written as-is by `save_profile` and read
        // back unchanged: the whole LTX -> start -> save -> load cycle agrees.
        let parsed =
            PlayerConfig::from_actor_ltx("[actor]\nair_control_param = 1.5\njump_speed = 6\n");
        let started = parsed
            .validated(ProfileSource::Session)
            .expect("LTX profile is accepted at session start");
        assert!(
            (0.0..=1.0).contains(&started.air_control),
            "air_control {}",
            started.air_control
        );
        let written = save_profile(&started);
        assert_eq!(written.air_control, started.air_control);
        let loaded = Payload::with_cfg(&written)
            .decode()
            .expect("the written profile loads")
            .expect("player present");
        assert_eq!(loaded.cfg.air_control.to_bits(), written.air_control.to_bits());
        assert_eq!(loaded.cfg.jump_speed.to_bits(), written.jump_speed.to_bits());
    }

    #[test]
    fn invalid_live_profile_is_never_written_unreadable() {
        // Plan 71 M1: `encode_player` validates the profile before writing; a
        // profile the reader would reject is never written to a slot. The
        // default profile replaces it, so the slot stays readable.
        let mut bad = PlayerConfig::default();
        bad.air_control = 1.5;
        let err = bad
            .validated(ProfileSource::Save)
            .expect_err("air_control 1.5 is rejected");
        assert!(err.contains("air_control") && err.contains("save"), "{err}");
        let written = save_profile(&bad);
        assert!(written.validated(ProfileSource::Save).is_ok());
        assert_eq!(written, PlayerConfig::default());
        let loaded = Payload::with_cfg(&written)
            .decode()
            .expect("the written profile is readable")
            .expect("player present");
        assert_eq!(
            loaded.cfg.air_control,
            PlayerConfig::default().air_control
        );
    }
}

// Optional, separately versioned to preserve Player v2 payloads.
use gwe_net_session::player::MotionResume;

pub(super) fn encode_motion(data: MotionResume) -> Result<Vec<u8>, String> {
    if !data.valid() {
        return Err("PlayerMotion: invalid state".into());
    }
    let mut w = Writer::new();
    w.f64(data.gait[0]);
    w.f64(data.gait[1]);
    w.bool(data.charged);
    w.bool(data.in_flight);
    w.u8(data.recovery);
    Ok(w.into_vec())
}

pub(super) fn decode_motion(bytes: &[u8]) -> Result<MotionResume, String> {
    let mut r = Reader::new(bytes);
    let data = MotionResume {
        gait: [r.f64().map_err(|e| e.to_string())?, r.f64().map_err(|e| e.to_string())?],
        charged: r.bool().map_err(|e| e.to_string())?,
        in_flight: r.bool().map_err(|e| e.to_string())?,
        recovery: r.u8().map_err(|e| e.to_string())?,
    };
    if !r.is_empty() || !data.valid() {
        return Err("PlayerMotion: invalid state".into());
    }
    Ok(data)
}

#[test]
fn motion_resume_preserves_recovery_and_gait_without_replaying_input() {
    let data = MotionResume {
        gait: [8.44, 8.52], charged: true, in_flight: false, recovery: 11,
    };
    let mut bytes = encode_motion(data).unwrap();
    let mut ctrl = gwe_net_session::player::PlayerController::new(
        glam::Vec3::ZERO, PlayerConfig::default(),
    );
    ctrl.restore_motion(decode_motion(&bytes).unwrap()).unwrap();
    assert_eq!(ctrl.motion_resume(), data);
    assert_eq!(ctrl.jump_preparation(), 0.);
    assert!(decode_motion(&bytes[..18]).is_err());
    bytes[18] = 19;
    assert!(decode_motion(&bytes).is_err());
    bytes[18] = 0;
    bytes[..8].copy_from_slice(&f64::NAN.to_le_bytes());
    assert!(decode_motion(&bytes).is_err());
}
