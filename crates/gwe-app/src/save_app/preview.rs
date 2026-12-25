//! Slot preview / metadata (plan 44D): an optional, additive `Preview` section
//! of the `GWESAVE\0` v1 container carrying a short human-readable summary of
//! the state at save time (level, tick and game time already live in the
//! container metadata; this section adds the player position / view angle,
//! actor vitals, money, inventory / world item counts, simulation agent count
//! and the active weather file).
//!
//! Compatibility: the section is **optional** (no `SECTION_FLAG_REQUIRED`) and
//! is not in [`super::sections::REQUIRED_SECTIONS`]:
//! * saves written before 44D (44A files without `Preview`) still load — the
//!   preview is simply absent in the slot listing;
//! * older readers treat `Preview` as an unknown optional section and preserve
//!   it through a load/save cycle (see `load_slot` / `build_save_file`).
//!
//! The payload is little-endian like every other section payload: invalid
//! lengths, trailing bytes and non-finite floats are rejected on decode.

use gwe_save::{Reader, Writer};

use super::sections::{read_string, MAX_STRING_BYTES};
use super::{SaveInputs, SECTION_PREVIEW, VERSION_PREVIEW};

/// Maximum length of the stored weather name.
const MAX_WEATHER_NAME: usize = 128;

/// Preview metadata of one save slot (contents of the `Preview` section).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SavePreview {
    /// Actor vitals / wallet snapshot was present at save time.
    pub has_actor: bool,
    /// Current health (`Actor` shared state).
    pub hp: f32,
    /// Maximum health.
    pub max_hp: f32,
    /// Current stamina.
    pub stamina: f32,
    /// Maximum stamina.
    pub max_stamina: f32,
    /// Loaded ammunition.
    pub ammo: u32,
    /// Ammunition capacity of the current weapon.
    pub max_ammo: u32,
    /// Wallet money (`Inventory`).
    pub money: i64,
    /// Number of distinct inventory stacks.
    pub inventory_stacks: u32,
    /// Total item count across the inventory stacks.
    pub inventory_items: u32,
    /// Player controller was present at save time (`--play`).
    pub has_player: bool,
    /// Player feet position in meters.
    pub player_pos: [f32; 3],
    /// Player view yaw in radians.
    pub player_yaw: f32,
    /// Player view pitch in radians.
    pub player_pitch: f32,
    /// World items known to the items app.
    pub world_items: u32,
    /// World items picked up so far.
    pub picked_up: u32,
    /// Simulated agents (`--sim`; `0` without a simulation).
    pub sim_agents: u32,
    /// Active weather file name (`r_weather`), empty = default sky.
    pub weather: String,
}

impl SavePreview {
    /// True when no optional field carries information (an empty preview is
    /// still written so the section is always present on 44D saves).
    pub fn is_empty(&self) -> bool {
        !self.has_actor
            && !self.has_player
            && self.sim_agents == 0
            && self.world_items == 0
            && self.picked_up == 0
            && self.inventory_stacks == 0
            && self.inventory_items == 0
            && self.weather.is_empty()
    }
}

/// Builds the [`SavePreview`] of the current live state.
pub fn collect_preview(inputs: &SaveInputs<'_>) -> SavePreview {
    let mut preview = SavePreview::default();
    let actor = inputs
        .items
        .map(|app| app.actor().snapshot())
        .or_else(|| inputs.ui_lua.map(|ui| ui.actor_snapshot()));
    if let Some(snapshot) = actor {
        preview.has_actor = true;
        preview.hp = snapshot.hp;
        preview.max_hp = snapshot.max_hp;
        preview.stamina = snapshot.stamina;
        preview.max_stamina = snapshot.max_stamina;
        preview.ammo = snapshot.ammo;
        preview.max_ammo = snapshot.max_ammo;
        preview.money = snapshot.money;
    }
    let inventory = inputs
        .items
        .map(|app| app.inventory().list())
        .or_else(|| {
            inputs.ui_lua.map(|ui| {
                let inv = ui.api().inventory();
                inv.list()
            })
        });
    if let Some(stacks) = inventory {
        preview.inventory_stacks = stacks.len().min(u32::MAX as usize) as u32;
        preview.inventory_items = stacks
            .iter()
            .fold(0u32, |acc, (_, count)| acc.saturating_add(*count));
        if !preview.has_actor {
            // Money still lives in the shared inventory when no actor handle
            // exists (e.g. a `--ui-lua` pass without the items app).
            preview.money = inputs
                .items
                .map(|app| app.inventory().money())
                .or_else(|| inputs.ui_lua.map(|ui| ui.api().inventory().money()))
                .unwrap_or(0);
        }
    }
    if let Some(app) = inputs.items {
        preview.world_items = app.total().min(u32::MAX as usize) as u32;
        preview.picked_up = app.taken().min(u32::MAX as usize) as u32;
    }
    if let Some(pl) = inputs.player {
        preview.has_player = true;
        let p = &pl.controller.player;
        preview.player_pos = [p.position.x, p.position.y, p.position.z];
        preview.player_yaw = p.yaw;
        preview.player_pitch = p.pitch;
    }
    if let Some(rt) = inputs.sim {
        preview.sim_agents = rt.sim.agent_count().min(u32::MAX as usize) as u32;
    }
    preview.weather = crate::cvars_app::lock(inputs.cvars)
        .get("r_weather")
        .unwrap_or("")
        .chars()
        .take(MAX_WEATHER_NAME)
        .collect();
    preview
}

/// Encodes the `Preview` section payload.
pub fn encode_preview(preview: &SavePreview) -> Vec<u8> {
    let mut w = Writer::new();
    w.bool(preview.has_actor);
    w.f32(preview.hp);
    w.f32(preview.max_hp);
    w.f32(preview.stamina);
    w.f32(preview.max_stamina);
    w.u32(preview.ammo);
    w.u32(preview.max_ammo);
    w.i64(preview.money);
    w.u32(preview.inventory_stacks);
    w.u32(preview.inventory_items);
    w.bool(preview.has_player);
    for v in preview.player_pos {
        w.f32(v);
    }
    w.f32(preview.player_yaw);
    w.f32(preview.player_pitch);
    w.u32(preview.world_items);
    w.u32(preview.picked_up);
    w.u32(preview.sim_agents);
    w.str(&preview.weather);
    w.into_vec()
}

/// Decodes and validates the `Preview` section payload. Rejects truncation,
/// trailing bytes and non-finite floats with a clear message.
pub fn decode_preview(payload: &[u8]) -> Result<SavePreview, String> {
    let mut r = Reader::new(payload);
    let err = |e: gwe_save::SaveError| format!("Preview: {e}");
    let mut preview = SavePreview {
        has_actor: r.bool().map_err(err)?,
        hp: r.f32().map_err(err)?,
        max_hp: r.f32().map_err(err)?,
        stamina: r.f32().map_err(err)?,
        max_stamina: r.f32().map_err(err)?,
        ammo: r.u32().map_err(err)?,
        max_ammo: r.u32().map_err(err)?,
        money: r.i64().map_err(err)?,
        inventory_stacks: r.u32().map_err(err)?,
        inventory_items: r.u32().map_err(err)?,
        has_player: r.bool().map_err(err)?,
        player_pos: [0.0; 3],
        player_yaw: 0.0,
        player_pitch: 0.0,
        world_items: 0,
        picked_up: 0,
        sim_agents: 0,
        weather: String::new(),
    };
    for (index, value) in preview.player_pos.iter_mut().enumerate() {
        *value = r
            .f32()
            .map_err(|e| format!("Preview: player position[{index}]: {e}"))?;
        if !value.is_finite() {
            return Err(format!(
                "Preview: player position[{index}] is not finite ({value})"
            ));
        }
    }
    preview.player_yaw = r.f32().map_err(|e| format!("Preview: yaw: {e}"))?;
    preview.player_pitch = r.f32().map_err(|e| format!("Preview: pitch: {e}"))?;
    if !(preview.player_yaw.is_finite() && preview.player_pitch.is_finite()) {
        return Err(format!(
            "Preview: yaw/pitch not finite ({}, {})",
            preview.player_yaw, preview.player_pitch
        ));
    }
    preview.world_items = r.u32().map_err(err)?;
    preview.picked_up = r.u32().map_err(err)?;
    preview.sim_agents = r.u32().map_err(err)?;
    preview.weather = read_string(&mut r, "Preview weather", MAX_WEATHER_NAME.min(MAX_STRING_BYTES))?;
    if !r.is_empty() {
        return Err(format!(
            "Preview: {} trailing byte(s) in the section payload",
            r.remaining()
        ));
    }
    if preview.has_actor
        && !(preview.hp.is_finite()
            && preview.max_hp.is_finite()
            && preview.stamina.is_finite()
            && preview.max_stamina.is_finite())
    {
        return Err("Preview: non-finite actor vitals".to_owned());
    }
    if !preview.has_actor {
        for value in [preview.hp, preview.max_hp, preview.stamina, preview.max_stamina] {
            if !value.is_finite() {
                return Err("Preview: non-finite actor vitals".to_owned());
            }
        }
    }
    if preview.picked_up > preview.world_items {
        return Err(format!(
            "Preview: picked-up count {} exceeds the {} world item(s)",
            preview.picked_up, preview.world_items
        ));
    }
    Ok(preview)
}

/// Version of the `Preview` payload written by [`encode_preview`].
pub const PREVIEW_VERSION: u32 = VERSION_PREVIEW;
/// Name of the `Preview` section.
pub const PREVIEW_SECTION: &str = SECTION_PREVIEW;

/// Extracts the preview from a parsed save file (`None` for pre-44D saves).
pub fn preview_from_file(file: &gwe_save::SaveFile) -> Option<SavePreview> {
    let section = file.section(SECTION_PREVIEW)?;
    if section.version != VERSION_PREVIEW {
        return None;
    }
    decode_preview(&section.bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_core::SharedCVars;

    fn sample() -> SavePreview {
        SavePreview {
            has_actor: true,
            hp: 80.0,
            max_hp: 100.0,
            stamina: 55.5,
            max_stamina: 100.0,
            ammo: 8,
            max_ammo: 30,
            money: 1234,
            inventory_stacks: 3,
            inventory_items: 7,
            has_player: true,
            player_pos: [1.5, -2.25, 3.0],
            player_yaw: 0.5,
            player_pitch: -0.1,
            world_items: 12,
            picked_up: 2,
            sim_agents: 4,
            weather: "weather_default_clear".to_owned(),
        }
    }

    #[test]
    fn preview_roundtrips_and_is_stable() {
        let preview = sample();
        let bytes = encode_preview(&preview);
        assert!(!bytes.is_empty());
        let back = decode_preview(&bytes).expect("decode");
        assert_eq!(back, preview);
        assert_eq!(encode_preview(&back), bytes, "deterministic encoding");
        // An empty preview still encodes (the section is always present).
        let empty = SavePreview::default();
        assert!(empty.is_empty());
        assert_eq!(decode_preview(&encode_preview(&empty)).unwrap(), empty);
        assert!(!sample().is_empty());
    }

    #[test]
    fn preview_rejects_truncation_trailing_and_non_finite() {
        let payload = encode_preview(&sample());
        for cut in [0usize, 1, 5, 20, payload.len() - 1] {
            assert!(
                decode_preview(&payload[..cut]).is_err(),
                "truncated at {cut} must fail"
            );
        }
        let mut trailing = payload.clone();
        trailing.push(0);
        let err = decode_preview(&trailing).unwrap_err();
        assert!(err.contains("trailing"), "{err}");
        // First player position float: bool(1)+4*f32(16)+2*u32(8)+i64(8)+2*u32(8)+bool(1)
        // + 3 * f32 (x, y, z): corrupt `y` (offset 1 + 16 + 8 + 8 + 8 + 1 + 4).
        let mut bad = payload.clone();
        let pos = 1 + 16 + 8 + 8 + 8 + 1 + 4;
        bad[pos..pos + 4].copy_from_slice(&f32::NAN.to_bits().to_le_bytes());
        let err = decode_preview(&bad).unwrap_err();
        assert!(err.contains("not finite"), "{err}");
        // Non-finite HP with an actor present.
        let mut bad = payload.clone();
        bad[1..5].copy_from_slice(&f32::INFINITY.to_bits().to_le_bytes());
        assert!(decode_preview(&bad).unwrap_err().contains("non-finite"));
    }

    #[test]
    fn collect_preview_from_bare_inputs_is_empty_and_reads_weather() {
        let cvars: SharedCVars = crate::cvars_app::new_registry();
        crate::cvars_app::lock(&cvars)
            .set("r_weather", "weather_default_clear")
            .unwrap();
        let inputs = SaveInputs {
            sim: None,
            player: None,
            items: None,
            ui_lua: None,
            cvars: &cvars,
        };
        let preview = collect_preview(&inputs);
        assert_eq!(preview.weather, "weather_default_clear");
        assert!(!preview.has_actor && !preview.has_player);
        assert_eq!(preview.sim_agents, 0);
    }
}
