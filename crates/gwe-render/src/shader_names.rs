//! GlobalWar / X-Ray blender-name classifier and shader-family coverage.
//!
//! X-Ray names its level materials by a *blender name* (`fsL_SHADERS` entries
//! like `default`, `def_shaders\def_vertex`, `effects\water`) and its R3
//! shader sources by family files (`deffer_base_bump.ps`, `accum_sun.ps`,
//! `combine_1.ps`, ...). This module maps a name to a [`GweShaderFamily`]
//! using the real source names of `gamedata/shaders/r3` (plus the legacy level
//! blender names from `xray-16` `xrRender/blenders`), and summarises a whole
//! level material table into a [`ShaderCoverage`].
//!
//! The classifier never panics: unknown or empty names come back as
//! [`GweShaderFamily::Unknown`].

use std::collections::BTreeMap;

/// Pipeline family of a GlobalWar/X-Ray shader or blender name.
///
/// Order is stable (it is the report order); `Unknown` is always last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GweShaderFamily {
    /// Deferred G-buffer / forward-lite base materials (`deffer_*`, legacy
    /// level names `default`, `def_shaders\*`, `flora\*`, `levels\*`).
    Deffer,
    /// Deferred lighting accumulation (`accum_*`: sun, omni, spot, indirect).
    Accum,
    /// Sum / composite / copy passes (`combine_*`, `copy*`, depth helpers).
    Combine,
    /// Water surfaces (`water*`, `waterd*`, `effects\water`).
    Water,
    /// Fluid simulation (`fluid_*`, `fluid3d_*`).
    Flui,
    /// Procedural sky and clouds (`sky2`, `clouds`, `clouds*`).
    Sky,
    /// Screen-space ambient occlusion (`ssao*`).
    Ssao,
    /// Gloss / specular post pass (`gloss*`, `ssfx_gloss*`).
    Gloss,
    /// HUD overlays (`hud*`, `gw_bodycam_*`, `friendly_indicator`).
    Hud,
    /// Effects: glows, wallmarks, flares, model effects (`effects_*`,
    /// `models_*`, `selflight*`, `*glow*`, `*wallmark*`/`*wmark*`).
    Effects,
    /// Particles (`particle*`, `particles_*`).
    Particle,
    /// Rain and wet surfaces (`rain_*`).
    Rain,
    /// Lightmap / light passes (`lmape*`, `shadow_direct_*`, `*lplanes*`,
    /// `light*`).
    Lmap,
    /// Post processing (`postprocess*`, `bloom_*`, `pp_*`, `fxaa*`,
    /// `gasmask*`, `nightvision*`, `gw_*` pause/load overlays).
    PostProcess,
    /// Screen-space stubs and pass-through geometry (`stub_*`, `dumb`,
    /// `vert`, `portal*`, `simple*`, `editor*`).
    Stub,
    /// Unrecognised name (never panics, never drops the name silently).
    Unknown,
}

impl GweShaderFamily {
    /// All families in report order (including `Unknown`).
    pub const ALL: &'static [GweShaderFamily] = &[
        GweShaderFamily::Deffer,
        GweShaderFamily::Accum,
        GweShaderFamily::Combine,
        GweShaderFamily::Water,
        GweShaderFamily::Flui,
        GweShaderFamily::Sky,
        GweShaderFamily::Ssao,
        GweShaderFamily::Gloss,
        GweShaderFamily::Hud,
        GweShaderFamily::Effects,
        GweShaderFamily::Particle,
        GweShaderFamily::Rain,
        GweShaderFamily::Lmap,
        GweShaderFamily::PostProcess,
        GweShaderFamily::Stub,
        GweShaderFamily::Unknown,
    ];

    /// Stable short identifier used in logs and reports.
    pub fn as_str(self) -> &'static str {
        match self {
            GweShaderFamily::Deffer => "deffer",
            GweShaderFamily::Accum => "accum",
            GweShaderFamily::Combine => "combine",
            GweShaderFamily::Water => "water",
            GweShaderFamily::Flui => "flui",
            GweShaderFamily::Sky => "sky",
            GweShaderFamily::Ssao => "ssao",
            GweShaderFamily::Gloss => "gloss",
            GweShaderFamily::Hud => "hud",
            GweShaderFamily::Effects => "effects",
            GweShaderFamily::Particle => "particle",
            GweShaderFamily::Rain => "rain",
            GweShaderFamily::Lmap => "lmap",
            GweShaderFamily::PostProcess => "postprocess",
            GweShaderFamily::Stub => "stub",
            GweShaderFamily::Unknown => "unknown",
        }
    }

    /// Human readable family name (English, used in reports; not UI text).
    pub fn human_name(self) -> &'static str {
        match self {
            GweShaderFamily::Deffer => "Deferred base (deffer)",
            GweShaderFamily::Accum => "Light accumulation (accum)",
            GweShaderFamily::Combine => "Sum / composite (combine)",
            GweShaderFamily::Water => "Water surfaces (water)",
            GweShaderFamily::Flui => "Fluid simulation (fluid)",
            GweShaderFamily::Sky => "Sky and clouds (sky/clouds)",
            GweShaderFamily::Ssao => "Screen-space AO (ssao)",
            GweShaderFamily::Gloss => "Gloss post pass (gloss)",
            GweShaderFamily::Hud => "HUD overlays (hud)",
            GweShaderFamily::Effects => "Effects: glow/wallmark/flare",
            GweShaderFamily::Particle => "Particles (particle)",
            GweShaderFamily::Rain => "Rain / wet surfaces",
            GweShaderFamily::Lmap => "Lightmap / light passes (lmap/light)",
            GweShaderFamily::PostProcess => "Post processing (postprocess/bloom)",
            GweShaderFamily::Stub => "Screen-space stubs",
            GweShaderFamily::Unknown => "Unknown",
        }
    }

    /// Representative source files of the family in `gamedata/shaders/r3`
    /// (`gl/` mirrors the same names). Empty for [`GweShaderFamily::Unknown`].
    pub fn shader_files(self) -> &'static [&'static str] {
        match self {
            GweShaderFamily::Deffer => &[
                "deffer_base_bump.ps",
                "deffer_base_bump.vs",
                "deffer_base_flat.ps",
                "deffer_base_flat.vs",
                "deffer_base_bump_d.ps",
                "deffer_base_lmh_bump.ps",
                "deffer_model_bump.vs",
                "deffer_tree_bump.vs",
                "deffer_particle.ps",
                "deffer_impl_flat.ps",
            ],
            GweShaderFamily::Accum => &[
                "accum_sun.ps",
                "accum_sun_near.ps",
                "accum_sun_far.ps",
                "accum_omni_normal.ps",
                "accum_omni_transluent.ps",
                "accum_spot_normal.ps",
                "accum_spot_fullsize.ps",
                "accum_indirect.ps",
                "accum_volumetric.ps",
                "accum_emissive.ps",
                "accum_base.ps",
            ],
            GweShaderFamily::Combine => &[
                "combine_1.ps",
                "combine_1.vs",
                "combine_2_aa.ps",
                "combine_2_naa.ps",
                "combine_volumetric.ps",
                "copy.ps",
                "copy_p.ps",
                "depth_upscale.ps",
            ],
            GweShaderFamily::Water => &[
                "water.ps",
                "water.vs",
                "water_soft.ps",
                "water_soft.vs",
                "waterd.ps",
                "waterd_soft.ps",
            ],
            GweShaderFamily::Flui => &[
                "fluid_advect.ps",
                "fluid_divergence.ps",
                "fluid_project.ps",
                "fluid_gaussian.ps",
                "fluid_raycast_quad.ps",
                "fluid_common.h",
            ],
            GweShaderFamily::Sky => &["sky2.ps", "sky2.vs", "clouds.ps", "clouds.vs", "clouds.s"],
            GweShaderFamily::Ssao => &[
                "ssao.ps",
                "ssao_blur.ps",
                "ssao_calc.ps",
                "ssao_hbao.ps",
                "ssao_hdao.ps",
                "ssao_hdao.cs",
                "ssao_hdao_new.ps",
            ],
            GweShaderFamily::Hud => &[
                "hud3d.ps",
                "hud3d.vs",
                "hud_font.ps",
                "hud_crosshair.s",
                "hud_overlay_resolve.ps",
                "hud_bodycam_ring.s",
            ],
            GweShaderFamily::Effects => &[
                "effects_gw_glow.s",
                "effects_flare.s",
                "effects_wallmark.s",
                "effects_wallmarkblend.s",
                "effects_lightplanes.s",
                "selflight.s",
                "wmark.vs",
                "models_selflight.s",
                "models_xdistort.s",
            ],
            GweShaderFamily::Particle => &[
                "particle.ps",
                "particle.vs",
                "particle_hard.ps",
                "particle_blend.ps",
                "particle_distort.ps",
                "particle_s-add.ps",
                "particles_xadd.s",
            ],
            GweShaderFamily::Rain => &[
                "rain_layer.ps",
                "rain_patch_normal.ps",
                "rain_apply_normal.ps",
                "rain_apply_gloss.ps",
            ],
            GweShaderFamily::Lmap => &[
                "lmape.ps",
                "lmape.vs",
                "base_lplanes.ps",
                "base_lplanes.vs",
                "shadow_direct_base.ps",
                "shadow_direct_base.vs",
                "shadow_direct_model.vs",
                "shadow_direct_tree.vs",
            ],
            // No standalone `gloss_*` r3 source exists: SSFX gloss is folded
            // into `rain_apply_gloss*` (classified as `Rain`) and configured
            // by `shaders_new_*.ltx` (`ssfx_gloss_*`).
            GweShaderFamily::Gloss => &[],
            GweShaderFamily::PostProcess => &[
                "postprocess.ps",
                "post_processing.ps",
                "postprocess_cm.ps",
                "bloom_build.ps",
                "bloom_filter.ps",
                "pp_blur.ps",
                "depth_of_field.ps",
                "gasmask_drops.ps",
                "nightvision_gen_1.ps",
                "fxaa.ps",
                "yuv2rgb.ps",
            ],
            GweShaderFamily::Stub => &[
                "stub_default.ps",
                "stub_default.vs",
                "stub_notransform.vs",
                "stub_notransform_2uv.vs",
                "stub_screen_space.vs",
                "dumb.ps",
                "vert.ps",
                "vert.vs",
                "portal.ps",
                "portal.vs",
            ],
            GweShaderFamily::Unknown => &[],
        }
    }

    /// Whether the current GWE renderer already has a pipeline that consumes
    /// this family (approximation or exact):
    ///
    /// * `Deffer` — world forward pipeline (opaque / alpha-test / blend /
    ///   additive, lightmaps, detail, PBR-lite bump/specular);
    /// * `Combine` — Primary Composite (HDR sum, tone map, UI overlay);
    /// * `Lmap` — static lightmaps + CSM shadow pass;
    /// * `Sky` — procedural sky pass;
    /// * `Stub` — procedural test-scene stub pipeline.
    ///
    /// Everything else is reserved (deferred-lite `accum`, water/fluid, SSAO,
    /// gloss, HUD shaders, particle/rain effects, post-processing chain).
    pub fn is_supported(self) -> bool {
        matches!(
            self,
            GweShaderFamily::Deffer
                | GweShaderFamily::Combine
                | GweShaderFamily::Lmap
                | GweShaderFamily::Sky
                | GweShaderFamily::Stub
        )
    }
}

impl std::fmt::Display for GweShaderFamily {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Normalises a blender/shader name: lower-case, `\` separators, trimmed,
/// leading separators dropped.
pub fn normalize_shader_name(name: &str) -> String {
    let mut s = name.trim().replace('/', "\\").to_ascii_lowercase();
    while let Some(rest) = s.strip_prefix('\\') {
        s = rest.to_owned();
    }
    s
}

/// Strips pipeline decorations from a stem: `%`-variants, MSAA/LOD/quality
/// suffixes (`_msaa*`, `_nomsaa`, `_lod0`, `_hq`, `-hq`, `_d`, `_v`, ...).
fn strip_decorations(mut s: &str) -> &str {
    if let Some(pos) = s.find('%') {
        s = &s[..pos];
    }
    loop {
        let before = s.len();
        for suf in [
            "_db-hq", "_d-hq", "-hq", "_hq", "_nomsaa", "_nominmax", "_minmax", "_db", "_new",
            "_old", "_d", "_v", "_msaa", "_lod",
        ] {
            if let Some(rest) = s.strip_suffix(suf) {
                if !rest.is_empty() {
                    s = rest;
                }
            }
        }
        // `_msaa0..7`, `_lod0..3` (digits after the tag).
        for tag in ["_msaa", "_lod"] {
            if let Some(pos) = s.rfind(tag) {
                let tail = &s[pos + tag.len()..];
                if pos > 0 && !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
                    s = &s[..pos];
                }
            }
        }
        if s.len() == before {
            break;
        }
    }
    s
}

fn has_token(stem: &str, token: &str) -> bool {
    stem.split(['_', '-']).any(|t| t == token)
}

/// Classifies a level blender name or an R3 shader family name.
///
/// Handles both shapes found in the game data:
/// * level `fsL_SHADERS` blender names (`default`, `def_shaders\def_vertex`,
///   `effects\water`, `flora\leaf_wave`, `levels\<level>_<surface>`,
///   `details\lod`, `effects\wallmarkblend`, `selflight`);
/// * R3/GL shader names (`deffer_base_bump`, `accum_sun_near_nomsaa`,
///   `combine_2_aa`, `ssao_hdao`, `hud_font`, `rain_apply_gloss`, ...).
///
/// Unknown or empty names return [`GweShaderFamily::Unknown`] (no panic).
pub fn classify(name: &str) -> GweShaderFamily {
    let norm = normalize_shader_name(name);
    if norm.is_empty() {
        return GweShaderFamily::Unknown;
    }
    let (folder, last) = match norm.rsplit_once('\\') {
        Some((dir, last)) => (dir.rsplit('\\').next().unwrap_or(dir), last),
        None => ("", norm.as_str()),
    };
    let stem = strip_decorations(last);
    if stem.is_empty() {
        return GweShaderFamily::Unknown;
    }

    // Screen-space stubs / debug geometry.
    if stem.starts_with("stub")
        || stem == "dumb"
        || stem == "vert"
        || stem.starts_with("editor")
        || stem.starts_with("simple")
        || stem.starts_with("portal")
    {
        return GweShaderFamily::Stub;
    }

    // Deferred base: R3 `deffer_*` files and the legacy level blender names
    // (`default`, `def_shaders\*`, `flora\*`, terrain `levels\*`, `details\*`).
    if stem.starts_with("deffer")
        || stem == "default"
        || matches!(folder, "def_shaders" | "flora" | "levels" | "details")
    {
        return GweShaderFamily::Deffer;
    }

    if stem.starts_with("accum") {
        return GweShaderFamily::Accum;
    }

    if stem.starts_with("combine")
        || stem.starts_with("copy")
        || stem.starts_with("mark_msaa")
        || stem.starts_with("create_minmax")
        || stem == "gather"
        || stem == "depth_downs"
        || stem == "depth_upscale"
        || stem.starts_with("distort")
    {
        return GweShaderFamily::Combine;
    }

    if stem.starts_with("water") || has_token(stem, "water") {
        return GweShaderFamily::Water;
    }

    if stem.starts_with("fluid") {
        return GweShaderFamily::Flui;
    }

    if stem.starts_with("sky") || stem.starts_with("clouds") {
        return GweShaderFamily::Sky;
    }

    if stem.starts_with("ssao") {
        return GweShaderFamily::Ssao;
    }

    // `rain_apply_gloss*` is rain, not the gloss post pass.
    if stem.starts_with("rain") {
        return GweShaderFamily::Rain;
    }

    if stem.starts_with("hud")
        || stem.starts_with("gw_bodycam")
        || stem.starts_with("friendly_indicator")
    {
        return GweShaderFamily::Hud;
    }

    if stem.starts_with("particle") {
        return GweShaderFamily::Particle;
    }

    if stem.starts_with("gloss") || stem.starts_with("ssfx_gloss") {
        return GweShaderFamily::Gloss;
    }

    // Legacy `effects\lightplanes` is an additive effects shader, not Lmap.
    if folder != "effects"
        && (stem.starts_with("lmape")
            || stem.starts_with("shadow_direct")
            || stem.starts_with("base_lplanes")
            || stem.starts_with("models_lightplanes")
            || stem.starts_with("light")
            || stem == "lightplanes")
    {
        return GweShaderFamily::Lmap;
    }

    if stem.starts_with("postprocess")
        || stem.starts_with("post_processing")
        || stem.starts_with("pp_")
        || stem.starts_with("bloom_")
        || stem.starts_with("depth_of_field")
        || stem.starts_with("gasmask")
        || stem.starts_with("nightvision")
        || stem.starts_with("yuv2rgb")
        || stem.starts_with("fxaa")
        || stem.starts_with("preview_")
        || stem.starts_with("gw_")
        || stem == "font2"
    {
        return GweShaderFamily::PostProcess;
    }

    // Effects: folder `effects\*` (glow, wallmarks, light planes, water fx
    // already matched above), model effect shaders and glow/wallmark names.
    if folder == "effects"
        || stem.starts_with("effects")
        || stem.starts_with("models_")
        || stem.starts_with("selflight")
        || has_token(stem, "glow")
        || stem.contains("wallmark")
        || stem.contains("wmark")
        || has_token(stem, "add")
        || has_token(stem, "aadd")
    {
        return GweShaderFamily::Effects;
    }

    GweShaderFamily::Unknown
}

/// Per-family totals of a [`ShaderCoverage`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FamilyCoverage {
    /// Sum of occurrences of the family's names in the material table.
    pub uses: u64,
    /// Number of distinct names of the family.
    pub unique: usize,
}

/// Coverage of a level's blender-name histogram through the GWE families.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShaderCoverage {
    /// Total occurrences of all names.
    pub total_uses: u64,
    /// Number of distinct names.
    pub unique_names: usize,
    /// Totals per family (only families that occur).
    pub by_family: BTreeMap<GweShaderFamily, FamilyCoverage>,
    /// Names classified as [`GweShaderFamily::Unknown`] with their counts.
    pub unknown: BTreeMap<String, u32>,
    /// Occurrences of families with an existing GWE pipeline.
    pub supported_uses: u64,
    /// Occurrences of known families without a GWE pipeline yet.
    pub unsupported_uses: u64,
    /// Occurrences of unknown names.
    pub unknown_uses: u64,
}

impl ShaderCoverage {
    /// Builds the coverage report from a name → occurrence histogram
    /// (`BTreeMap` keeps the result deterministic).
    pub fn from_histogram(hist: &BTreeMap<String, u32>) -> Self {
        let mut out = Self::default();
        for (name, count) in hist {
            let uses = *count as u64;
            out.total_uses += uses;
            out.unique_names += 1;
            let fam = classify(name);
            let slot = out.by_family.entry(fam).or_default();
            slot.uses += uses;
            slot.unique += 1;
            if fam == GweShaderFamily::Unknown {
                out.unknown.insert(name.clone(), *count);
                out.unknown_uses += uses;
            } else if fam.is_supported() {
                out.supported_uses += uses;
            } else {
                out.unsupported_uses += uses;
            }
        }
        out
    }

    /// Percentage of material uses covered by an existing GWE pipeline
    /// (`0.0` for an empty histogram).
    pub fn supported_percent(&self) -> f32 {
        if self.total_uses == 0 {
            return 0.0;
        }
        (self.supported_uses as f64 * 100.0 / self.total_uses as f64) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_blender_names_are_classified() {
        // Real names from the `factory` / `labx8` `fsL_SHADERS` tables.
        for (name, fam) in [
            ("default", GweShaderFamily::Deffer),
            ("def_shaders\\def_vertex", GweShaderFamily::Deffer),
            ("def_shaders\\def_objects_lod", GweShaderFamily::Deffer),
            ("def_shaders\\def_trans", GweShaderFamily::Deffer),
            ("def_shaders\\def_trans_v", GweShaderFamily::Deffer),
            ("def_shaders\\def_aref", GweShaderFamily::Deffer),
            ("def_shaders\\def_aref_v", GweShaderFamily::Deffer),
            ("flora\\leaf_wave", GweShaderFamily::Deffer),
            ("flora\\trunk_wave", GweShaderFamily::Deffer),
            ("levels\\la14_rostok_factory_grass", GweShaderFamily::Deffer),
            ("details\\lod", GweShaderFamily::Deffer),
            ("effects\\water", GweShaderFamily::Water),
            ("effects\\glow", GweShaderFamily::Effects),
            ("effects\\lightplanes", GweShaderFamily::Effects),
            ("effects\\wallmarkblend", GweShaderFamily::Effects),
            ("effects\\wallmarkmult", GweShaderFamily::Effects),
            ("effects\\wallmarkmult", GweShaderFamily::Effects),
            ("selflight", GweShaderFamily::Effects),
        ] {
            assert_eq!(classify(name), fam, "{name}");
        }
    }

    #[test]
    fn r3_shader_family_names_are_classified() {
        for (name, fam) in [
            ("deffer_base_bump", GweShaderFamily::Deffer),
            ("deffer_base_bump_d", GweShaderFamily::Deffer),
            ("deffer_base_lmh_bump-hq", GweShaderFamily::Deffer),
            ("deffer_tree_s_bump_d-hq", GweShaderFamily::Deffer),
            ("deffer_particle", GweShaderFamily::Deffer),
            ("accum_sun_near_nomsaa", GweShaderFamily::Accum),
            ("accum_sun_far_msaa", GweShaderFamily::Accum),
            ("accum_volumetric_sun_msaa3", GweShaderFamily::Accum),
            ("accum_omni_transluent", GweShaderFamily::Accum),
            ("combine_1", GweShaderFamily::Combine),
            ("combine_2_aa_d", GweShaderFamily::Combine),
            ("combine_1_nomsaa", GweShaderFamily::Combine),
            ("copy_p", GweShaderFamily::Combine),
            ("water", GweShaderFamily::Water),
            ("water_soft", GweShaderFamily::Water),
            ("waterd_soft", GweShaderFamily::Water),
            ("effects_water", GweShaderFamily::Water),
            ("fluid_advect", GweShaderFamily::Flui),
            ("fluid_raycast_quad", GweShaderFamily::Flui),
            ("sky2", GweShaderFamily::Sky),
            ("clouds", GweShaderFamily::Sky),
            ("ssao", GweShaderFamily::Ssao),
            ("ssao_hdao", GweShaderFamily::Ssao),
            ("ssao_calc_msaa", GweShaderFamily::Ssao),
            ("hud_font", GweShaderFamily::Hud),
            ("hud3d", GweShaderFamily::Hud),
            ("gw_bodycam_ring", GweShaderFamily::Hud),
            ("particle", GweShaderFamily::Particle),
            ("particle_s-add", GweShaderFamily::Particle),
            ("particle_s-aadd", GweShaderFamily::Particle),
            ("particles_xadd", GweShaderFamily::Particle),
            ("rain_layer", GweShaderFamily::Rain),
            ("rain_apply_gloss", GweShaderFamily::Rain),
            ("rain_patch_normal_new_msaa", GweShaderFamily::Rain),
            ("lmape", GweShaderFamily::Lmap),
            ("shadow_direct_model", GweShaderFamily::Lmap),
            ("base_lplanes", GweShaderFamily::Lmap),
            ("postprocess", GweShaderFamily::PostProcess),
            ("post_processing", GweShaderFamily::PostProcess),
            ("bloom_build", GweShaderFamily::PostProcess),
            ("pp_blur", GweShaderFamily::PostProcess),
            ("nightvision_gen_2", GweShaderFamily::PostProcess),
            ("gasmask_drops", GweShaderFamily::PostProcess),
            ("gw_pause_blur", GweShaderFamily::PostProcess),
            ("effects_gw_glow", GweShaderFamily::Effects),
            ("effects_wallmarkblend", GweShaderFamily::Effects),
            ("effects_lightplanes", GweShaderFamily::Effects),
            ("effects_flare", GweShaderFamily::Effects),
            ("wmark", GweShaderFamily::Effects),
            ("models_selflight", GweShaderFamily::Effects),
            ("selflight", GweShaderFamily::Effects),
            ("stub_default", GweShaderFamily::Stub),
            ("stub_notransform_t", GweShaderFamily::Stub),
            ("dumb", GweShaderFamily::Stub),
            ("vert", GweShaderFamily::Stub),
            ("portal", GweShaderFamily::Stub),
        ] {
            assert_eq!(classify(name), fam, "{name}");
        }
    }

    #[test]
    fn normalization_handles_case_slashes_and_decorations() {
        assert_eq!(classify("DEF_SHADERS/DEF_VERTEX"), GweShaderFamily::Deffer);
        assert_eq!(classify("  deffer_base_bump  "), GweShaderFamily::Deffer);
        assert_eq!(classify("deffer_base_bump%"), GweShaderFamily::Deffer);
        assert_eq!(classify("deffer_base_bump_lod0"), GweShaderFamily::Deffer);
        assert_eq!(classify("deffer_base_bump_lod2"), GweShaderFamily::Deffer);
        assert_eq!(classify("accum_sun_msaa5"), GweShaderFamily::Accum);
        assert_eq!(classify("accum_sun_nomsaa"), GweShaderFamily::Accum);
        assert_eq!(classify("ssao_hdao_msaa"), GweShaderFamily::Ssao);
        assert_eq!(classify("ssao_hdao.cs"), GweShaderFamily::Ssao);
        assert_eq!(classify("waterd_soft_msaa"), GweShaderFamily::Water);
        assert_eq!(
            classify("GLOW\\glow_red2"),
            GweShaderFamily::Effects,
            "glow folder/prefix"
        );
        assert_eq!(classify("effect_add_glow"), GweShaderFamily::Effects);
        assert_eq!(classify("wmark_something"), GweShaderFamily::Effects);
    }

    #[test]
    fn unknown_and_empty_names_never_panic() {
        for name in [
            "",
            "   ",
            "\\",
            "///",
            "mystery_shader",
            "foo\\bar",
            "%",
            "\u{1F600}",
        ] {
            let fam = classify(name);
            assert_eq!(fam, GweShaderFamily::Unknown, "{name:?}");
            assert!(fam.shader_files().is_empty());
            assert_eq!(fam.to_string(), "unknown");
            assert!(!fam.human_name().is_empty());
        }
    }

    #[test]
    fn family_names_files_and_support_are_stable() {
        // Enum order + report strings are part of the classifier contract.
        let names: Vec<&str> = GweShaderFamily::ALL.iter().map(|f| f.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "deffer", "accum", "combine", "water", "flui", "sky", "ssao", "gloss", "hud",
                "effects", "particle", "rain", "lmap", "postprocess", "stub", "unknown"
            ]
        );
        // Every family except `Gloss` (no standalone r3 source yet) lists at
        // least one representative file; `Unknown` lists none.
        for fam in GweShaderFamily::ALL {
            if matches!(*fam, GweShaderFamily::Unknown | GweShaderFamily::Gloss) {
                assert!(fam.shader_files().is_empty(), "{fam} must list no files");
            } else {
                assert!(!fam.shader_files().is_empty(), "{fam} has no shader files");
            }
            assert!(!fam.human_name().is_empty());
            assert_eq!(fam.to_string(), fam.as_str());
        }
        // `ALL` contains every variant exactly once.
        let mut sorted = GweShaderFamily::ALL.to_vec();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), GweShaderFamily::ALL.len());
        // Supported families of the current pipeline.
        let supported: Vec<&str> = GweShaderFamily::ALL
            .iter()
            .filter(|f| f.is_supported())
            .map(|f| f.as_str())
            .collect();
        assert_eq!(supported, vec!["deffer", "combine", "sky", "lmap", "stub"]);
        assert!(!GweShaderFamily::Unknown.is_supported());
        // Classification is deterministic and case-insensitive.
        for fam in GweShaderFamily::ALL {
            for file in fam.shader_files() {
                let stem = file.rsplit_once('.').map(|(s, _)| s).unwrap_or(file);
                assert_eq!(classify(stem), *fam, "{file}");
                assert_eq!(classify(&stem.to_ascii_uppercase()), *fam, "{file}");
            }
        }
    }

    #[test]
    fn coverage_of_a_histogram() {
        let mut hist: BTreeMap<String, u32> = BTreeMap::new();
        hist.insert("default".to_string(), 810);
        hist.insert("def_shaders\\def_vertex".to_string(), 111);
        hist.insert("effects\\water".to_string(), 1);
        hist.insert("weird_thing".to_string(), 2);
        let cov = ShaderCoverage::from_histogram(&hist);
        assert_eq!(cov.total_uses, 924);
        assert_eq!(cov.unique_names, 4);
        assert_eq!(cov.supported_uses, 921);
        assert_eq!(cov.unsupported_uses, 1);
        assert_eq!(cov.unknown_uses, 2);
        assert_eq!(cov.unknown.len(), 1);
        assert_eq!(cov.unknown.get("weird_thing"), Some(&2));
        assert_eq!(cov.by_family[&GweShaderFamily::Deffer].uses, 921);
        assert_eq!(cov.by_family[&GweShaderFamily::Deffer].unique, 2);
        assert_eq!(cov.by_family[&GweShaderFamily::Water].uses, 1);
        assert_eq!(cov.by_family[&GweShaderFamily::Unknown].unique, 1);
        assert!((cov.supported_percent() - 99.675_32).abs() < 0.01);
        // Empty histogram: zero coverage, no division by zero.
        let empty = ShaderCoverage::from_histogram(&BTreeMap::new());
        assert_eq!(empty.total_uses, 0);
        assert_eq!(empty.supported_percent(), 0.0);
    }
}
