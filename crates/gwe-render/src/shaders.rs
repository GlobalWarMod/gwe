//! WGSL sources: scene / world / skinned pipelines with shared environment
//! lighting (Lambert sun + ambient + exponential depth fog + CSM shadows +
//! exposure/tonemap), the depth-only shadow pass shaders, the UI pass and the
//! textured quads used for multi-view compositing / swapchain blit.
//!
//! WGSL files live in the game data tree (gamedata/shaders/gwe),
//! loaded and preprocessed by [`crate::shader_files`]. The builders below keep
//! their historical signatures and are thin wrappers over the loader:
//! shared blocks are pulled in with `#include "..."`, the HDR / legacy variant
//! is selected with `#if hdr` / `#else` and `{{group}}` / `{{cloud_binding}}`
//! placeholders carry the bind group indices.

use std::sync::LazyLock;

use crate::shader_files::{
    load_shader, VARS_NONE, VARS_SHADOW_1, VARS_SHADOW_2, VARS_SKY,
};

/// Textured quad shader (multi-view inset / swapchain blit): group 0 holds
/// the clip-space `rect` uniform, the source texture and its sampler.
pub static QUAD_WGSL: LazyLock<String> =
    LazyLock::new(|| load_shader("quad.wgsl", false, VARS_NONE));

/// Textured scene test object shader: group 0 holds the per-object uniform
/// (view_proj + model), the albedo texture, its sampler and the environment;
/// group 1 holds the per-view shadow sampling resources.
pub fn scene_wgsl() -> String {
    scene_wgsl_for(false)
}

/// `hdr == true` builds the HDR variant (linear output, tone mapped in the
/// renderer Composite pass).
pub fn scene_wgsl_for(hdr: bool) -> String {
    load_shader("scene.wgsl", hdr, VARS_SHADOW_1)
}

/// World geometry shader: per-view transform in group 0 (binding 0 uniform,
/// binding 1 environment) and the per-material textures in group 1, so one
/// shared vertex/index buffer is drawn as many material batches (one bind
/// group per material, no per-batch uniform copy). Group 2 = shadows.
///
/// Material bindings (group 1): 0 base texture, 1 repeat sampler, 2 static
/// lightmap (`lmap#<sector>_1`), 3 detail texture (THM `detail_name`),
/// 4 `MaterialUniform` (`params = { lmap_mode, detail_scale, blend_code,
/// specular }`: `lmap_mode` 0 = none / 1 = vertex `lm_uv` / 2 = base uv;
/// `blend_code` matches [`crate::WorldBlendMode::code`]; `params2 = {
/// bump_strength, bump_encoding, gloss, 0 }` with encoding `1` = x/y in
/// R/B (DXT1), `2` = A/B (DXT3/DXT5), `3` = R/G (BC5)), 5 clamp sampler for
/// the lightmap, 6 hemi / static-sun-mask page (`lmap#<sector>_2`) and
/// 7 the bump / normal map (THM `bump_name` / `ext_normal_map_name`).
///
/// PBR-lite: when `bump_strength > 0` the tangent-space normal is decoded
/// (X-Ray channel order `(x, y)`, z reconstructed) and rotated into world
/// space through a TBN frame built from screen-space derivatives of the
/// world position and the base UV (levels carry no vertex tangent); when
/// `specular > 0` a Blinn-Phong highlight from the sun is added on top of
/// the Lambert / lightmap term (shadowed and modulated by the static sun
/// mask of the lightmap page 2). Both are off by default (no THM / no bump
/// DDS / `material_weight == 0`), so scenes without them keep the exact
/// pre-PBR output.
///
/// Vertex attributes: 0 position, 1 base uv, 2 normal, 3 lightmap uv
/// (`TEXCOORD1`, unpacked from the X-Ray `SHORT2`/32768).
///
/// Lighting: without a lightmap the existing Lambert sun + ambient term is
/// used; with a lightmap the baked light replaces it (`2 * lmap.rgb`, as in
/// X-Ray `lmape.ps`) plus a reduced dynamic sun term. Detail textures
/// modulate the base color as `base * 2 * detail` and fade to neutral
/// (`detail * 0.5`) with distance (`dt_params` range 50 m, `calc_detail`).
/// `AlphaTest` discards base alpha below 0.5; `AlphaBlend` outputs base alpha;
/// `Additive` (glow / light planes) is emitted unlit.
/// PBR-lite (see the material bindings above): THM bump maps perturb the
/// shading normal and THM `material_weight` adds a sun specular highlight.
pub fn world_wgsl() -> String {
    world_wgsl_for(false)
}

/// `hdr == true` builds the HDR variant (linear output, tone mapped in the
/// renderer Composite pass).
pub fn world_wgsl_for(hdr: bool) -> String {
    load_shader("world.wgsl", hdr, VARS_SHADOW_2)
}

/// Instanced detail objects shader (X-Ray `level.details`: grass / clutter,
/// `gwe/shaders/gwe/details.wgsl`). One draw call per detail model with a
/// static local vertex buffer (20 B/vertex: `pos(3f) uv(2f)`) and a per-view
/// instance buffer (40 B/instance: `pos(3f) scale yaw hemi sun wave bend(2f)`). Group
/// 0 = per-view `WorldUniform` (`cam_pos.w` = animation time, seconds) +
/// environment, group 1 = the `build_details` atlas (texture + repeat
/// sampler), group 2 = the shared shadow sampling block. The vertex normal is
/// synthesised from the instance centre, wind sway ports the X-Ray
/// `calc_cyclic` wave (amplitude 0.1 / 0.05 m), the albedo is alpha-tested at
/// `def_aref` = 96/255 and lit by `hemi_color * hemi + sun_color * sun * N·L`
/// scaled by 2 (`lmape.ps`).
pub fn details_wgsl() -> String {
    details_wgsl_for(false)
}

/// `hdr == true` builds the HDR variant (linear output, tone mapped in the
/// renderer Composite pass).
pub fn details_wgsl_for(hdr: bool) -> String {
    load_shader("details.wgsl", hdr, VARS_SHADOW_2)
}

/// Legacy per-instance skinned pipeline (one bind group per instance):
/// Legacy per-instance skinned pipeline (one bind group per instance):
/// group 0 is the shared per-view scene binding (view_proj + albedo texture +
/// sampler + environment); group 1 holds the per-instance transform/tint and
/// the skinning palette (`var<storage, read>` array of `global *
/// inverse(bind)` matrices). Group 2 = shadows.
pub fn skinned_wgsl() -> String {
    skinned_wgsl_for(false)
}

/// `hdr == true` builds the HDR variant (linear output, tone mapped in the
/// renderer Composite pass).
pub fn skinned_wgsl_for(hdr: bool) -> String {
    load_shader("skinned.wgsl", hdr, VARS_SHADOW_2)
}

/// Batched skinned pipeline: one draw call per populated mesh and
/// detail level. Group 0 is the per-view scene binding (`view_proj` + palette
/// stride in `bones.x`, albedo texture, sampler, environment); group 1 holds
/// three read-only storage buffers: `instances` (per-instance `model` + `tint`,
/// addressed through `visible_instances`) and `skin` (all palettes laid out
/// contiguously, `bones` matrices per instance). Group 2 = shadows.
pub fn skinned_batch_wgsl() -> String {
    skinned_batch_wgsl_for(false)
}

/// `hdr == true` builds the HDR variant (linear output, tone mapped in the
/// renderer Composite pass).
pub fn skinned_batch_wgsl_for(hdr: bool) -> String {
    load_shader("skinned_batch.wgsl", hdr, VARS_SHADOW_2)
}

/// Depth-only shadow pass shader for static geometry (world mesh batches and
/// scene test objects): group 0 binding 0 = `{ view_proj: light matrix,
/// model: object matrix }`. No fragment stage.
pub static SHADOW_WGSL: LazyLock<String> =
    LazyLock::new(|| load_shader("shadow.wgsl", false, VARS_NONE));

/// Alpha-tested shadow caster for world alpha-test batches
/// (`flora\leaf_wave`, `def_aref[_v]`): same vertex transform as
/// [`SHADOW_WGSL`], fragment samples the material base texture (group 1 =
/// `world_texture_layout`) and discards below the alpha-test cutoff (`0.5`,
/// matching `world.wgsl`'s `AlphaTest` branch) so cut-out foliage casts the
/// leaf silhouette instead of solid cross-card blobs.
pub fn shadow_alpha_wgsl() -> String {
    load_shader("shadow_alpha.wgsl", false, VARS_NONE)
}


/// Depth-only shadow pass shader for the per-instance skinned pipeline:
/// group 0 = `{ light view_proj, identity model }`, group 1 = the existing
/// per-instance skinning bind group (instance uniform + palette storage).
pub fn shadow_skinned_wgsl() -> String {
    load_shader("shadow_skinned.wgsl", false, VARS_NONE)
}

/// Depth-only shadow pass shader for the batched skinned pipeline:
/// group 0 = `{ light view_proj, bones vec4<u32> }` (80 bytes), group 1 = the
/// existing batch storage bind group (instances + palettes).
pub fn shadow_skinned_batch_wgsl() -> String {
    load_shader("shadow_skinned_batch.wgsl", false, VARS_NONE)
}

/// Alpha-tested shadow caster for per-instance skinned meshes: same light
/// transform and GPU vertex skinning as [`shadow_skinned_wgsl`] (group 1 =
/// the existing per-instance skin bind group), plus a fragment stage that
/// samples the skinned mesh's material base texture (group 2: binding 0 =
/// texture, binding 1 = repeat sampler) and discards below the alpha-test
/// cutoff (`0.5`, matching `world.wgsl` / [`shadow_alpha_wgsl`]).
pub fn shadow_alpha_skinned_wgsl() -> String {
    load_shader("shadow_alpha_skinned.wgsl", false, VARS_NONE)
}

/// Alpha-tested shadow caster for the batched skinned path: same batch
/// uniform and storage buffers as [`shadow_skinned_batch_wgsl`], with the
/// same base-texture alpha-test fragment stage as
/// [`shadow_alpha_skinned_wgsl`] (group 2 = texture + sampler).
pub fn shadow_alpha_skinned_batch_wgsl() -> String {
    load_shader("shadow_alpha_skinned_batch.wgsl", false, VARS_NONE)
}

/// UI pass: pixel-space vertices (origin top-left, +Y down) mapped through
/// the target size uniform; straight-alpha color multiplied with the texture
/// and blended source-over by the pipeline (no depth test).
///
/// Vertex layout (`UI_VERTEX_STRIDE` = 40 bytes): `pos(2f) uv(2f) color(4f)
/// radius(1f) mode(u32)`. `mode == 3` (`MODE_SDF` in `gwe-ui`) draws an
/// analytic signed-distance rounded box instead of the plain textured quad:
/// the quad's `uv` spans `0..1`, the pixel size is recovered from the screen
/// derivatives of `uv`, `radius` is the corner radius in pixels and the box
/// coverage is antialiased over one pixel (`clamp(0.5 - d, 0, 1)`). All other
/// modes keep the plain `texture * color` path.
pub static UI_WGSL: LazyLock<String> =
    LazyLock::new(|| load_shader("ui.wgsl", false, VARS_NONE));

/// Tone mapping quad: one textured quad (`rect` in clip space) whose sampled
/// colour is exposure-scaled and tone mapped before being written to the LDR
/// target. Used by the HDR Composite pass: once for the full-screen Primary
/// scene target and once per secondary view inset, so every view goes through
/// the same curve (and the UI pass stays untouched LDR on top).
pub static TONEMAP_QUAD_WGSL: LazyLock<String> =
    LazyLock::new(|| load_shader("tonemap_quad.wgsl", false, VARS_NONE));

/// Sky shader: `hdr == true` outputs linear HDR colour for the renderer tone
/// mapping pass, `false` tone maps inside the shader (legacy LDR path).
pub fn sky_wgsl(hdr: bool) -> String {
    load_shader("sky.wgsl", hdr, VARS_SKY)
}

// ---------------------------------------------------------------------------
// Water (wave 20B): X-Ray `water_soft` surface (`effects\water` materials)
// ---------------------------------------------------------------------------

/// Size of the per-frame `WaterUniform` shared by both water modes
/// (10 `vec4`, 160 bytes ≤ 256 budget, defined in `crate::water`).
pub use crate::water::WATER_UNIFORM_BYTES;

/// Water shader (X-Ray `water_soft` port, see [`crate::water`]): base texture
/// (alpha = body opacity), two scrolling taps of the `water_normal` normal
/// map, sky reflection out of the cube map atlas (or the analytic gradient
/// when no sky texture is bound) with the X-Ray reflection remap, fresnel,
/// rain ripples and fog.
///
/// Bind groups: 0 = view (`view_proj`/`model`/`cam_pos` + environment),
/// 1 = material (base texture + sampler), 2 = per-view shadow group (cloud
/// uniform, noise and sampler), 3 = water group (`WaterUniform`, sky
/// atlas + sampler, normal map + sampler).
pub fn water_wgsl(hdr: bool) -> String {
    load_shader("water_xray.wgsl", hdr, VARS_NONE)
}

// ---------------------------------------------------------------------------
// Rain (wave 20B): CPU-built city-space streak quads (`effects\rain`)
// ---------------------------------------------------------------------------

/// Rain streak shader: world-space quads built on the CPU every frame
/// (`dxRainRender.cpp`), textured with `fx\fx_rain` and tinted by the weather
/// `rain_color`. Group 0: `RainUniform` (view_proj), streak texture + sampler,
/// environment.
pub fn rain_wgsl() -> String {
    load_shader("rain.wgsl", false, VARS_NONE)
}

// ---------------------------------------------------------------------------
// Weather effects v2 (plan 38 §2): additive bolt ribbons + flare glows
// ---------------------------------------------------------------------------

/// Weather-effects shader (`lightning.wgsl`): CPU-built additive quads, both
/// the procedural lightning bolt ribbons (`misc.x < 0.5`: bright core + soft
/// glow across `uv.x`) and the radial lens-flare glows (`misc.x >= 0.5`:
/// `pow(1 - length(uv), misc.y)`). Group 0: `FxUniform` (`view_proj` +
/// reserved params, 80 bytes).
pub fn lightning_wgsl() -> String {
    load_shader("lightning.wgsl", false, VARS_NONE)
}

/// Bullet visual FX shader (`bullet_fx.wgsl`): CPU-built camera-facing
/// tracer ribbons (`misc.x < 0.5`: hot core across the width, brighter head),
/// muzzle flash billboards (`misc.x < 1.5`: hot core and warm afterglow)
/// and impact billboards (`misc.x >= 1.5`: `misc.y < 0.5` alpha dust, else
/// radial sparks). Group 0: `BulletFxUniform` (`view_proj` + reserved params,
/// 80 bytes).
pub fn bullet_fx_wgsl() -> String {
    load_shader("bullet_fx.wgsl", false, VARS_NONE)
}

// ---------------------------------------------------------------------------
// Deferred-lite (wave 20A2): GBuffer write shaders + full-screen lighting
// ---------------------------------------------------------------------------

/// Size in bytes of the per-view lighting uniform (`LightUniform`: two
/// matrices, three vectors and eight opaque triangles per indoor lamp).
pub const LIGHT_UNIFORM_BYTES: u64 = 176 + 32 * 8 * 48;

/// World geometry GBuffer shader (`deffer`): evaluates base texture, alpha
/// test, detail and bump / normal map exactly like [`world_wgsl_for`] and
/// writes the G-buffer instead of a lit colour:
///
/// * `G0` (`@location(0)`, `Rgba8UnormSrgb`): `albedo.rgb` + alpha = gloss /
///   256 (linear 8-bit alpha, gloss in 1..=256);
/// * `G1` (`@location(1)`, `Rgba16Float`): world-space shading normal
///   (after bump) + `.w` = sun factor (`1` without a lightmap, `2*hm.g` with
///   the static lightmap page 2);
/// * `G2` (`@location(2)`, `Rgba16Float`): static light term
///   (`env.ambient` without a lightmap, `2*(lm.rgb + amb*(0.6+0.4*hm.a))`
///   with one) + `.a` = specular factor (`spec_weight*sun_mask`, `0` = no
///   highlight).
///
/// No shadow PCF, no specular, no fog: those run once per pixel in the
/// full-screen lighting pass.
pub fn world_gbuffer_wgsl() -> String {
    load_shader("world_gbuffer.wgsl", false, VARS_NONE)
}

/// Test-scene object GBuffer shader: plain textured Lambert geometry, writes
/// `albedo` (no gloss), the vertex normal, `env.ambient` as the static light
/// term and no specular (`spec factor = 0`).
pub fn scene_gbuffer_wgsl() -> String {
    load_shader("scene_gbuffer.wgsl", false, VARS_NONE)
}

/// Per-instance skinned GBuffer shader: `albedo * tint` (as
/// [`skinned_wgsl_for`]), vertex normal, `env.ambient`, no specular.
pub fn skinned_gbuffer_wgsl() -> String {
    load_shader("skinned_gbuffer.wgsl", false, VARS_NONE)
}

/// Batched skinned GBuffer shader (one draw call for all instances of the
/// mesh): same G-buffer layout as [`skinned_gbuffer_wgsl`].
pub fn skinned_batch_gbuffer_wgsl() -> String {
    load_shader("skinned_batch_gbuffer.wgsl", false, VARS_NONE)
}

/// Deferred lighting pass (`accum`): one full-screen triangle that reads the
/// G-buffer + depth, reconstructs the world position from the inverse
/// view-projection, applies CSM sun + PCF, the static lightmap/ambient term,
/// the PBR-lite Blinn-Phong highlight and the exponential depth fog, and
/// writes the HDR colour (or the tone mapped legacy colour when
/// `hdr == false`). Pixels without geometry (`depth >= 1`) receive the clear
/// colour so a disabled sky leaves the background identical to the forward
/// renderer.
///
/// Group 0: `LightUniform` (binding 0), environment (1), G0 (2), G1 (3),
/// G2 (4), depth (5). Group 1: the shared shadow sampling block (CSM
/// matrices + 4 cascade depth maps).
///
/// `hdr == true` outputs linear colour (tone mapped in the Composite pass);
/// `false` applies exposure + the tone map curve like the legacy forward
/// shaders.
pub fn lighting_wgsl(hdr: bool) -> String {
    load_shader("lighting.wgsl", hdr, VARS_SHADOW_1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shader_files::try_load_shader;

    #[test]
    fn shadow_block_group_substitution() {
        let b1 = try_load_shader("shadow_block.wgsl", false, VARS_SHADOW_1).unwrap();
        assert!(b1.contains("@group(1) @binding(0) var<uniform> shadow: ShadowUniform;"));
        assert!(b1.contains("@group(1) @binding(4) var shadow_map3: texture_depth_2d;"));
        assert!(b1.contains("@group(1) @binding(5) var<uniform> clouds: CloudUniform;"));
        assert!(b1.contains("@group(1) @binding(6) var cloud_noise_tex: texture_2d<f32>;"));
        let b2 = try_load_shader("shadow_block.wgsl", false, VARS_SHADOW_2).unwrap();
        assert!(b2.contains("@group(2) @binding(1) var shadow_map0: texture_depth_2d;"));
        assert!(!b2.contains("{{"));
    }

    #[test]
    fn shaders_contain_shadow_and_tonemap_chunks() {
        for (name, src, group) in [
            ("scene", scene_wgsl(), "@group(1) @binding(0) var<uniform> shadow"),
            ("world", world_wgsl(), "@group(2) @binding(0) var<uniform> shadow"),
            ("skinned", skinned_wgsl(), "@group(2) @binding(0) var<uniform> shadow"),
            ("skinned_batch", skinned_batch_wgsl(), "@group(2) @binding(0) var<uniform> shadow"),
        ] {
            assert!(src.contains(group), "{name} shader missing shadow group binding");
            assert!(src.contains("shadow_visibility("), "{name} does not sample shadows");
            // Legacy (LDR) variant tone maps inside the shader.
            assert!(src.contains("return tonemap_color(c, env);"), "{name} missing tonemap");
            assert!(
                !src.contains("__SHADOW__") && !src.contains("__ENV__") && !src.contains("__FINISH__"),
                "{name} placeholder left"
            );
        }
        assert!(scene_wgsl().contains("@location(3) world_pos"));
        assert!(skinned_batch_wgsl().contains("@location(4) world_pos"));
        assert!(SHADOW_WGSL.contains("light_pass.view_proj * light_pass.model"));
        // Alpha-tested shadow caster: shared pass uniform, base UV in, base
        // texture in group 1, discard below the forward world alpha cutoff.
        let alpha = shadow_alpha_wgsl();
        for needle in [
            "@group(0) @binding(0) var<uniform> light_pass: ShadowPassUniform;",
            "@group(1) @binding(0) var tex: texture_2d<f32>;",
            "@group(1) @binding(1) var tex_sampler: sampler;",
            "@location(1) uv: vec2<f32>,",
            "const SHADOW_ALPHA_CUTOFF: f32 = 0.5;",
            "let base = textureSample(tex, tex_sampler, in.uv);",
            "base.a < SHADOW_ALPHA_CUTOFF",
            "seasonal_leaf_missing(in.world_pos, living_leaf_mask(base.rgb))",
            "discard;",
        ] {
            assert!(alpha.contains(needle), "shadow_alpha shader missing {needle}");
        }
        naga_validate("shadow_alpha", &alpha);
        assert!(shadow_skinned_wgsl().contains("@location(3) bones"));
        assert!(shadow_skinned_batch_wgsl().contains("@builtin(instance_index)"));
        // Alpha-tested skinned shadow casters: same skinning inputs, base UV
        // and material texture in group 2 (dedicated `skin_alpha_layout`),
        // discard below the world alpha-test cutoff.
        let alpha_skin = shadow_alpha_skinned_wgsl();
        for needle in [
            "@group(0) @binding(0) var<uniform> light_pass: ShadowPassUniform;",
            "@group(1) @binding(0) var<uniform> inst: InstanceUniform;",
            "@group(1) @binding(1) var<storage, read> skin: array<mat4x4<f32>>;",
            "@group(2) @binding(0) var tex: texture_2d<f32>;",
            "@group(2) @binding(1) var tex_sampler: sampler;",
            "@location(1) uv: vec2<f32>,",
            "@location(3) bones: vec4<u32>,",
            "@location(4) weights: vec4<f32>,",
            "const SHADOW_ALPHA_CUTOFF: f32 = 0.5;",
            "textureSample(tex, tex_sampler, in.uv).a < SHADOW_ALPHA_CUTOFF",
            "discard;",
        ] {
            assert!(
                alpha_skin.contains(needle),
                "shadow_alpha_skinned shader missing {needle}"
            );
        }
        naga_validate("shadow_alpha_skinned", &alpha_skin);
        let alpha_skin_batch = shadow_alpha_skinned_batch_wgsl();
        for needle in [
            "@group(0) @binding(0) var<uniform> light_pass: ShadowBatchUniform;",
            "@group(1) @binding(0) var<storage, read> instances: array<BatchInstance>;",
            "@group(1) @binding(1) var<storage, read> skin: array<mat4x4<f32>>;",
            "@group(2) @binding(0) var tex: texture_2d<f32>;",
            "@group(2) @binding(1) var tex_sampler: sampler;",
            "@builtin(instance_index) instance_index: u32",
            "@location(1) uv: vec2<f32>,",
            "const SHADOW_ALPHA_CUTOFF: f32 = 0.5;",
            "textureSample(tex, tex_sampler, in.uv).a < SHADOW_ALPHA_CUTOFF",
            "discard;",
        ] {
            assert!(
                alpha_skin_batch.contains(needle),
                "shadow_alpha_skinned_batch shader missing {needle}"
            );
        }
        naga_validate("shadow_alpha_skinned_batch", &alpha_skin_batch);
        // Depth-only skinned shaders stay fragment-free (opaque casters keep
        // zero extra texture fetches).
        assert!(!shadow_skinned_wgsl().contains("@fragment"));
        assert!(!shadow_skinned_batch_wgsl().contains("@fragment"));
    }

    #[test]
    fn hdr_scene_variants_output_linear_color_and_tone_map_lives_in_composite() {
        for (name, src, group) in [
            ("scene", scene_wgsl_for(true), "@group(1) @binding(0) var<uniform> shadow"),
            ("world", world_wgsl_for(true), "@group(2) @binding(0) var<uniform> shadow"),
            ("skinned", skinned_wgsl_for(true), "@group(2) @binding(0) var<uniform> shadow"),
            ("skinned_batch", skinned_batch_wgsl_for(true), "@group(2) @binding(0) var<uniform> shadow"),
        ] {
            assert!(src.contains(group), "{name} HDR shader missing shadow group binding");
            assert!(src.contains("finish_color("), "{name} HDR shader must route through finish_color");
            assert!(
                src.contains("fn finish_color(c: vec3<f32>, env: EnvironmentUniform) -> vec3<f32> {\n    return c;\n}"),
                "{name} HDR variant must output linear colour (no tonemap in shader)"
            );
            assert!(
                !src.contains("__SHADOW__") && !src.contains("__ENV__") && !src.contains("__FINISH__"),
                "{name} HDR placeholder left"
            );
            // The tone map helper itself stays defined (finish_color is a no-op).
            assert!(src.contains("fn finish_color("));
        }
        // Composite (tone mapping) quad shader carries all three curves.
        for needle in [
            "TonemapQuadUniform",
            "tonemap_hdr",
            "mode < 0.5",
            "mode < 1.5",
            "2.51",
            "textureSample(tex, tex_sampler, in.uv)",
            "quad.tonemap.x",
            "quad.tonemap.y",
        ] {
            assert!(TONEMAP_QUAD_WGSL.contains(needle), "tonemap quad shader missing {needle}");
        }
        assert!(!TONEMAP_QUAD_WGSL.contains("needs_tonemap"));
    }

    #[test]
    fn sky_shader_has_gradient_sun_and_far_plane_depth() {
        let hdr = sky_wgsl(true);
        let ldr = sky_wgsl(false);
        for (name, src) in [("hdr", &hdr), ("ldr", &ldr)] {
            for needle in [
                "struct SkyUniform",
                "@group(0) @binding(0) var<uniform> sky: SkyUniform;",
                "@group(0) @binding(1) var<uniform> env: EnvironmentUniform;",
                "inv_view_proj",
                "sky.sun_dir",
                "sky.zenith_color",
                "sky.horizon_color",
                "sky.ground_color",
                "smoothstep(0.99953, 0.99983, s)",
                "out.clip = vec4<f32>(p, 1.0, 1.0)",
                "finish_color(",
            ] {
                assert!(src.contains(needle), "{name} sky shader missing {needle}");
            }
            assert!(
                !src.contains("__ENV__") && !src.contains("__FINISH__"),
                "{name} sky placeholder left"
            );
        }
        assert!(hdr.contains("return c;"), "HDR sky outputs linear colour");
        assert!(
            ldr.contains("return tonemap_color(c, env);"),
            "LDR sky tone maps in the shader"
        );
        // 3-vertex full-screen triangle (no vertex buffer).
        assert!(hdr.matches("vec2<f32>(-1.0, -1.0)").count() == 1);
    }

    #[test]
    fn ui_shader_supports_plain_and_sdf_rounded_modes() {
        for needle in [
            "@location(3) radius: f32",
            "@location(4) mode: u32",
            "@interpolate(flat) mode: u32",
            "rounded_box_sdf",
            "in.mode >= 3u",
            "dpdx(in.uv.x)",
            "dpdy(in.uv.y)",
            "clamp(0.5 - d, 0.0, 1.0)",
            "texel * in.color",
        ] {
            assert!(UI_WGSL.contains(needle), "UI shader missing {needle}");
        }
        assert!(UI_WGSL.contains("abs(p) - (half - vec2<f32>(r, r))"));
    }

    #[test]
    fn world_shader_has_pbr_lite_bump_specular_and_slope_bias() {
        for src in [world_wgsl(), world_wgsl_for(true)] {
            for needle in [
                "@group(1) @binding(7) var bump_tex: texture_2d<f32>;",
                "cam_pos: vec4<f32>",
                "params2: vec4<f32>",
                "var spec_weight = material.params.w;",
                "let bump_strength = material.params2.x;",
                "let bump_encoding = material.params2.y;",
                "var gloss = material.params2.z;",
                "vec2<f32>(bt.r, bt.b) * 2.0",
                "vec2<f32>(bt.a, bt.b) * 2.0",
                "vec2<f32>(bt.r, bt.g) * 2.0",
                "dpdx(in.world_pos)",
                "dpdy(in.uv)",
                "obj.cam_pos.xyz - in.world_pos",
                "pow(ndh, max(gloss, 1.0))",
                "sun_mask = hm.g;",
            ] {
                assert!(src.contains(needle), "world shader missing {needle}");
            }
        }
        // Slope-scaled shadow bias present in the shared block.
        let shadow = try_load_shader("shadow_block.wgsl", false, VARS_SHADOW_2).unwrap();
        assert!(shadow.contains("depth_bias * (1.0 + 1.5 * slope)"));
        assert!(shadow.contains("let slope = min("));
        assert!(!shadow.contains("let cmp_depth = ndc.z - depth_bias;"));
    }

    #[test]
    fn leaf_litter_shaders_validate_in_both_world_passes() {
        let root = crate::shader_files::canonical_shader_dir();
        if !root.join("leaf_litter.wgsl").is_file() {
            return;
        }
        for (name, source) in [
            ("world_ldr", world_wgsl()),
            ("world_hdr", world_wgsl_for(true)),
            ("world_gbuffer", world_gbuffer_wgsl()),
        ] {
            assert!(source.contains("fn ground_leaf_litter("), "{name}");
            assert!(source.contains("let litter = ground_leaf_litter("), "{name}");
            assert!(source.contains("fn litter_windward_trap("), "{name}");
            assert!(source.contains("let trapped = strength * litter_windward_trap("), "{name}");
            naga_validate(name, &source);
        }
    }

    /// Parses + validates one WGSL source with naga (the same front-end the
    /// wgpu backend uses), panicking with the annotated source on error.
    fn naga_validate(name: &str, src: &str) {
        validate_with(name, src, naga::valid::Capabilities::empty());
    }

    fn validate_with(name: &str, src: &str, caps: naga::valid::Capabilities) {
        let module = naga::front::wgsl::parse_str(src)
            .unwrap_or_else(|e| panic!("{name}: WGSL parse error:\n{}", e.emit_to_string(src)));
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            caps,
        );
        validator.validate(&module).unwrap_or_else(|e| {
            panic!("{name}: WGSL validation error:\n{}", e.emit_to_string(src))
        });
    }

    #[test]
    fn local_shadow_controls_cover_raster_and_ray_paths() {
        for ray in [false, true] {
            let mut vars = VARS_SHADOW_1.to_vec();
            if ray {
                vars.push(("ray_query", "1"));
                vars.push(("rt_disk", "1"));
            }
            let src = load_shader("lighting.wgsl", false, &vars).replace("RT_RADIUS_METRES", "9.0");
            assert!(src.contains("source * scale * (1.0 / blocker - 1.0 / c.w)"));
            assert!(src.contains("!visual(1u) || scale == 0.0"));
            for source in ["lamp_source", "source.xyz"] {
                assert!(src.contains(&format!(
                    "color -= g0.rgb * baked_lamp_share(world_pos, n, g2.rgb, {source})"
                )));
            }
            assert!(src.contains("baked - env.ambient.rgb"));
            assert!(src.contains("color *= 1.0 - shade;"));
            assert_eq!(src.contains("scale != 1.0 || maps.controls.y > 0.5"), ray);
            let caps = if ray {
                naga::valid::Capabilities::RAY_QUERY
            } else {
                naga::valid::Capabilities::empty()
            };
            validate_with("local_shadow_controls", &src, caps);
        }
    }

    #[test]
    fn flashlight_penumbra_respects_the_ray_budget() {
        for (disk, filter, taps) in [
            (false, false, 3),
            (true, false, 4),
            (false, true, 4),
            (true, true, 4),
        ] {
            let mut vars = VARS_SHADOW_1.to_vec();
            vars.push(("ray_query", "1"));
            if disk {
                vars.push(("rt_disk", "1"));
            }
            if filter {
                vars.push(("rt_shadow_filter", "1"));
            }
            let src = load_shader("lighting.wgsl", false, &vars).replace("RT_RADIUS_METRES", "16.0");
            let beam = src.split_once("fn beam_occlusion(").unwrap().1;
            let body = beam.split_once("\n}").unwrap().0;
            let (fallback, disk) = body.split_once("let phase =").unwrap();
            assert!(fallback.contains("!refine || !visual(2u) || scale == 0.0"));
            assert_eq!(fallback.matches("rt_hit(").count(), 1);
            assert_eq!(disk.matches("rt_hit(").count(), taps);
            assert_eq!(disk.contains("ring < 3u"), filter);
            if filter {
                assert!(disk.contains("ring == 0u && (hits == 0.0 || hits == 4.0)"));
            }
            let call = src.split_once("let occ = beam_occlusion(").unwrap().1;
            let args = call.split_once(");").unwrap().0;
            assert!(args.contains("beam_mask"));
            assert!(args.contains("rt_range > 12.0 && dist < 5.0"));
            validate_with("beam_occlusion", &src, naga::valid::Capabilities::RAY_QUERY);
        }
    }

    #[test]
    fn local_volume_resolves_both_shadow_maps_without_ray_queries() {
        for hdr in [false, true] {
            let src = lighting_wgsl(hdr);
            assert_eq!(src.matches("fn local_volume(").count(), 1);
            assert!(src.contains("local_volume(world_pos, depth, n.y)"));
            assert!(src.contains("contact_bias(0.014, pixel)"));
            assert!(src.contains("mix(fallback_y, world_pos.y, support)"));
            assert!(src.contains("volume_visibility(beam_depth,"));
            assert!(src.contains("volume_visibility(lamp_depth,"));
            assert!(src.contains("fn volume_sun_visible("));
            assert!(src.contains("fogged += sun_volume("));
            assert!(!src.contains("rayQueryInitialize("));
            assert!(!src.contains("#include"));
            let fog = src.rfind("fogged = height_fog_mix(").unwrap();
            let volume = src.rfind("local_volume(world_pos,").unwrap();
            let finish = src.rfind("finish_color(fogged,").unwrap();
            assert!(fog < volume && volume < finish);
            naga_validate("local_volume", &src);
        }
    }

    #[test]
    fn ray_queries_are_isolated_to_opt_in_lighting() {
        for hdr in [false, true] {
            assert!(!lighting_wgsl(hdr).contains("rayQueryInitialize"));
            let mut vars = VARS_SHADOW_1.to_vec();
            vars.push(("ray_query", "1"));
            for extra in [None, Some(("gtao", "1")), Some(("local_bounce", "1"))] {
                vars.extend(extra);
                let src = load_shader("lighting.wgsl", hdr, &vars).replace("RT_RADIUS_METRES", "9.0");
                assert!(src.contains("rayQueryInitialize"));
                assert!(src.contains("fn area_shadow("));
                assert!(src.contains("let blocker = total / count;"));
                validate_with("ray_query", &src, naga::valid::Capabilities::RAY_QUERY);
                let mut temporal = vars.clone();
                temporal.push(("ray_temporal", "1"));
                let history = load_shader("lighting.wgsl", hdr, &temporal)
                    .replace("RT_RADIUS_METRES", "16.0");
                let mut reduced = temporal.clone();
                reduced.push(("reduced_gi", "1"));
                let gather = load_shader("lighting.wgsl", hdr, &reduced)
                    .replace("RT_RADIUS_METRES", "16.0");
                assert!(gather.contains("fn fs_gather("));
                assert!(!history.contains("fn fs_gather("));
                assert!(!history.contains("fn rt_layer_overlay("));
                reduced.push(("rt_geometry_debug", "1"));
                let debug = load_shader("lighting.wgsl", hdr, &reduced)
                    .replace("RT_RADIUS_METRES", "16.0");
                assert!(debug.contains("fn rt_layer_overlay("));
                validate_with("rt_geometry_debug", &debug, naga::valid::Capabilities::RAY_QUERY);
                validate_with("reduced_gi", &gather, naga::valid::Capabilities::RAY_QUERY);
                assert!(history.contains("fn rt_temporal("));
                assert!(history.contains("fn rt_reflection("));
                assert!(history.contains("fn extra_lamp_shadow("));
                validate_with("temporal", &history, naga::valid::Capabilities::RAY_QUERY);
            }
        }
    }

    #[test]
    fn specialize_ray_queries_without_breaking_mixed_modes() {
        let options = [
            ("rt_gi_extra", "fn gi_second("),
            ("rt_rough", "let spread = roughness"),
            ("rt_disk", "let east = rt_hit("),
            ("rt_motion_vectors", "fn rt_previous_joint("),
            ("rt_skip_volume", "fn local_volume("),
        ];
        for bits in 0..(1 << options.len()) {
            let mut vars = VARS_SHADOW_1.to_vec();
            vars.extend([("ray_query", "1"), ("ray_temporal", "1"), ("local_bounce", "1")]);
            for (i, &(key, _)) in options.iter().enumerate() {
                if bits & (1 << i) != 0 { vars.push((key, "1")); }
            }
            if bits % 2 == 1 { vars.push(("reduced_gi", "1")); }
            let src = load_shader("lighting.wgsl", bits % 3 == 0, &vars)
                .replace("RT_RADIUS_METRES", "16.0");
            for (i, &(key, marker)) in options.iter().enumerate() {
                let enabled = bits & (1 << i) != 0;
                assert_eq!(src.contains(marker), enabled != (key == "rt_skip_volume"), "{key} in {bits}");
            }
            assert_eq!(src.contains("fn sun_volume("), src.contains("fn local_volume("));
            validate_with("specialized_ray_query", &src, naga::valid::Capabilities::RAY_QUERY);
        }
    }

    #[test]
    fn reactive_history_preserves_the_single_tap_variant() {
        for motion in [false, true] {
            let mut vars = VARS_SHADOW_1.to_vec();
            vars.extend([("ray_query", "1"), ("ray_temporal", "1")]);
            if motion {
                vars.push(("rt_motion_vectors", "1"));
            }
            let plain = load_shader("lighting.wgsl", motion, &vars);
            assert!(!plain.contains("rt_reactive_tap("));
            assert_eq!(plain.matches("rt_prior[").count(), 1);
            vars.push(("rt_temporal_reactive", "1"));
            let src = load_shader("lighting.wgsl", motion, &vars)
                .replace("RT_RADIUS_METRES", "16.0");
            assert!(src.contains("fn rt_reactive_tap("));
            assert!(src.contains("speed < 24.0"));
            assert!(src.contains("mix(0.55, 1.0, turn_guard)"));
            assert_eq!(
                src.matches("rayQueryInitialize(").count(),
                plain.matches("rayQueryInitialize(").count()
            );
            validate_with("reactive_history", &src, naga::valid::Capabilities::RAY_QUERY);
        }
    }

    #[test]
    fn reflection_temporal_validates_with_hybrid_and_reactive_history() {
        let mut vars = VARS_SHADOW_1.to_vec();
        vars.extend([
            ("ray_query", "1"), ("ray_temporal", "1"), ("rt_hybrid", "1"),
            ("rt_rough", "1"), ("rt_temporal_reactive", "1"),
        ]);
        let ordinary = load_shader("lighting.wgsl", false, &vars);
        assert!(!ordinary.contains("rt_reflection_record"));
        vars.push(("rt_reflection_temporal", "1"));
        for motion in [false, true] {
            if motion {
                vars.push(("rt_motion_vectors", "1"));
            }
            let src = load_shader("lighting.wgsl", true, &vars)
                .replace("RT_RADIUS_METRES", "16.0");
            assert!(src.contains("hit_gap < hit_limit"));
            assert!(src.contains("rt_current[rt_index(pixel) + 1u] = rt_reflection_record"));
            validate_with("reflection_temporal", &src, naga::valid::Capabilities::RAY_QUERY);
        }
    }

    #[test]
    fn reflection_uses_one_primary_ray_and_only_static_primitive_radiance() {
        let mut vars = VARS_SHADOW_1.to_vec();
        vars.push(("ray_query", "1"));
        let src = load_shader("ray_reflections.wgsl", false, &vars);
        // Keep all three budgets on the same pipeline and avoid tracing
        // secondary rays from reflected surfaces.
        assert!(src.contains("maps.options.w"));
        assert_eq!(src.matches("rayQueryInitialize(").count(), 1);
        assert!(!src.contains("rt_hit("));
        assert!(!src.contains("area_shadow("));
        let guard = src.find("if (hit.instance_index == 0u)").unwrap();
        let fallback = src.find("rt_radiance(hit.primitive_index)").unwrap();
        let projection = src.find("let q = (light.view").unwrap();
        assert!(guard < fallback && fallback < projection);
        assert!(src.contains("shadow_visibility("));
        assert!(src.contains("local_lamp_light("));
        assert!(!lighting_wgsl(false).contains("fn rt_reflection("));
    }

    #[test]
    fn hybrid_reflections_validate_screen_crossings_before_the_only_ray() {
        let mut vars = VARS_SHADOW_1.to_vec();
        vars.extend([("ray_query", "1"), ("rt_rough", "1")]);
        let ordinary = load_shader("lighting.wgsl", false, &vars);
        assert!(!ordinary.contains("reflection_screen_t("));
        assert!(!ordinary.contains("reflection_outdoor("));
        assert!(!ordinary.contains("floor_lobe"));

        vars.push(("rt_hybrid", "1"));
        let src = load_shader("ray_reflections.wgsl", false, &vars);
        assert_eq!(src.matches("rayQueryInitialize(").count(), 1);
        let mut tail = src.as_str();
        for marker in [
            "select(6u, 8u, detailed)",
            "reflection_depth_confidence(pixel, -hit.z",
            "dot(surface, dir)",
            "return candidate",
            "env.torch_dir.w > 0.0 || primitive >= plane",
            "rt_energy[plane + primitive]",
            "if (quality > 0u)",
            "let t = reflection_screen_t(",
            "if (t > 0.0) { return ReflectionHit(",
            "rayQueryInitialize(",
            "if (hit.instance_index == 0u)",
            "reflection_outdoor(hit.primitive_index, baked)",
        ] {
            tail = tail
                .split_once(marker)
                .unwrap_or_else(|| panic!("missing or misplaced hybrid reflection step: {marker}"))
                .1;
        }
        for hdr in [false, true] {
            if hdr {
                vars.extend([("ray_temporal", "1"), ("rt_gi_extra", "1"), ("reduced_gi", "1")]);
            }
            let src = load_shader("lighting.wgsl", hdr, &vars).replace("RT_RADIUS_METRES", "16.0");
            assert!(src.contains("floor_lobe"));
            assert!(src.contains("smoothstep(8.0, 64.0, gloss)"));
            validate_with("hybrid_reflections", &src, naga::valid::Capabilities::RAY_QUERY);
        }
    }

    #[test]
    fn hybrid_direct_lighting_skips_shadow_and_material_filters() {
        let mut vars = VARS_SHADOW_1.to_vec();
        vars.extend([("ray_query", "1"), ("rt_rough", "1")]);
        let ordinary = load_shader("ray_reflections.wgsl", false, &vars);
        assert!(ordinary.contains("if (quality > 0u) { vis = shadow_visibility("));
        assert!(ordinary.contains("if (quality > 0u && roughness > 0.0)"));

        vars.push(("rt_hybrid", "1"));
        let hybrid = load_shader("ray_reflections.wgsl", false, &vars);
        // Keep gloss attenuation and direct lighting at both budgets. The
        // expensive filters depend on quality, even at a short ray radius.
        assert!(hybrid.contains("strength * (1.0 - 0.65 * roughness)"));
        assert!(hybrid.contains("env.sun_color.rgb * (direct * vis)"));
        assert!(hybrid.contains("if (quality >= 2u) { vis = shadow_visibility("));
        assert!(hybrid.contains("if (quality >= 2u && roughness > 0.0)"));
        assert_eq!(hybrid.matches("shadow_visibility(").count(), 1);
    }

    #[test]
    fn reflection_strength_and_silhouette_recovery_respect_the_ray_budget() {
        let mut vars = VARS_SHADOW_1.to_vec();
        vars.push(("ray_query", "1"));
        let src = load_shader("ray_reflections.wgsl", false, &vars);
        let disabled = src.find("if (strength <= 0.0)").unwrap();
        // The trace helper is declared first. The call site must remain
        // behind the strength guard for both screen and hardware queries.
        let trace = src.find("let hit = reflection_trace(").unwrap();
        assert!(disabled < trace);
        assert_eq!(src.matches("reflection_trace(").count(), 2);
        let helper = src.split_once("fn reflection_trace(").unwrap().1;
        assert!(helper.split_once("fn rt_reflection(").unwrap().0.contains("rayQueryInitialize("));
        assert!(src.contains("let weight = strength *"));
        assert!(src.contains("if (detailed && match_weight < 1.0)"));
        assert!(src.contains("proximity * reflection_depth_confidence(tap"));
        let reject = src.find("if (match_weight <= 0.0)").unwrap();
        assert!(reject < src.find("textureLoad(g0_tex").unwrap());
    }

    #[test]
    fn rough_reflections_filter_visible_materials_without_extra_rays() {
        let mut vars = VARS_SHADOW_1.to_vec();
        vars.push(("ray_query", "1"));
        vars.push(("rt_rough", "1"));
        let src = load_shader("ray_reflections.wgsl", false, &vars);
        assert!(src.contains("gloss * 256.0"));
        assert!(src.contains("rt_roughness() * sqrt("));
        assert!(src.contains("quality > 0u && roughness > 0.0"));
        // The recovered texel supplies lighting, never the filter origin.
        // The regular budget permits four samples including the centre.
        assert!(src.contains("let center = pixel - vec2<f32>(0.5)"));
        assert!(src.contains("select(0.5, 1.0, detailed)"));
        assert!(src.contains("area * reflection_depth_confidence(tap"));
        assert!(src.contains("(neighbor.a == 0.0) != (base.a == 0.0)"));
        assert!(src.contains("(dot(adjacent, adjacent) >= 2.0) != cutout"));
        assert!(src.contains("dot(normal, safe_normalize(adjacent))"));
        assert!(src.contains("rgb = sum / total"));
        assert!(src.contains("min(match_weight, total / max(coverage,"));
        assert_eq!(src.matches("rayQueryInitialize(").count(), 1);
        assert!(!src.contains("rt_hit("));
    }

    #[test]
    fn reflection_ambient_fallback_requires_a_static_outdoor_material() {
        let mut vars = VARS_SHADOW_1.to_vec();
        vars.push(("ray_query", "1"));
        let mirror = load_shader("ray_reflections.wgsl", false, &vars);
        assert!(!mirror.contains("rt_energy["));
        assert!(!mirror.contains("textureLoad(g1_tex, tap"));

        vars.push(("rt_rough", "1"));
        let src = load_shader("ray_reflections.wgsl", false, &vars);
        let mut tail = src.as_str();
        for marker in [
            "if (hit.instance_index == 0u)",
            "if (any(baked >",
            "else if (detailed && env.torch_dir.w <= 0.0)",
            "if (hit.primitive_index < plane)",
            "rt_energy[plane + hit.primitive_index]",
            "(material & 0x80000000u) != 0u",
            "env.ambient.rgb",
            "fallback = vec4<f32>(ambient, weight)",
            "let q = (light.view",
        ] {
            tail = tail
                .split_once(marker)
                .unwrap_or_else(|| panic!("missing or misplaced reflection step: {marker}"))
                .1;
        }
    }

    #[test]
    fn indirect_surface_reuses_one_projection_and_bounds_ray_cost() {
        let mut vars = VARS_SHADOW_1.to_vec();
        vars.extend([("ray_query", "1"), ("rt_gi_extra", "1")]);
        let base = load_shader("ray_indirect.wgsl", false, &vars);
        assert!(!base.contains("textureLoad(g2_tex"));
        vars.push(("rt_gi_surface", "1"));
        let src = load_shader("ray_indirect.wgsl", false, &vars);
        assert_eq!(src.matches("gi_visible_surface(").count(), 2);
        assert!(src.contains("mix(surface.rgb, visible.rgb"));
        assert!(src.contains("mix(baked, visible.radiance"));
        assert_eq!(src.matches("rayQueryInitialize(").count(), base.matches("rayQueryInitialize(").count());
        for reduced in [false, true] {
            if reduced { vars.push(("reduced_gi", "1")); }
            let shader = load_shader("lighting.wgsl", true, &vars)
                .replace("RT_RADIUS_METRES", "16.0");
            validate_with("gi_surface", &shader, naga::valid::Capabilities::RAY_QUERY);
        }
    }

    #[test]
    fn indirect_lighting_bounds_extra_rays_and_checks_visible_hit_material() {
        let mut vars = VARS_SHADOW_1.to_vec();
        vars.push(("ray_query", "1"));
        vars.push(("rt_gi_extra", "1"));
        let src = load_shader("ray_indirect.wgsl", false, &vars);
        assert_eq!(src.matches("RayDesc(1u, 5u,").count(), 2);
        assert_eq!(src.matches("rt_hit(").count(), 1);
        assert!(src.contains("!sampled && remaining > 0.15"));
        assert!(src.contains("maps.effects.x > 0.5 || maps.effects.y > 1.5"));
        assert!(src.contains("maps.flash.xyz - at"));
        assert_eq!(src.matches("gi_second(").count(), 2);
        assert!(src.contains("gi_static_surface(material, incoming)"));
        assert!(src.contains("gi_static_surface(material, dir)"));
        let indoor = src.find("env.torch_dir.w > 0.0 || index >= offset").unwrap();
        let sun = src.find("env.sun_dir.w").unwrap();
        assert!(indoor < sun);
        assert!(src.contains("cloud_shadow_factor(q, sun)"));
        assert!(src.contains("shadow_visibility(q, source.normal"));
        assert!(src.contains("bounce * maps.effects.z"));
        assert!(src.contains("hit.instance_index != 0u"));
        let depth = src.find("reflection_depth_confidence(").unwrap();
        assert!(depth < src.find("textureLoad(g0_tex").unwrap());
        assert!(src.contains("min(surface.rgb * energy, vec3<f32>(1.0))"));
    }

    #[test]
    fn ordinary_lighting_excludes_the_local_gather() {
        let mut vars = VARS_SHADOW_1.to_vec();
        vars.push(("local_bounce", "1"));
        for hdr in [false, true] {
            let normal = lighting_wgsl(hdr);
            assert!(normal.contains("fn fs_main("));
            assert!(!normal.contains("bounce"));
            let bounce = load_shader("lighting.wgsl", hdr, &vars);
            assert!(bounce.contains("fn fs_bounce("));
            assert!(bounce.contains("fn local_bounce("));
            naga_validate("lighting_bounce", &bounce);
        }
    }

    #[test]
    fn material_pbr_specializes_both_world_and_deferred_lighting() {
        let pbr = ("material_pbr", "1");
        assert!(!load_shader("world_gbuffer.wgsl", false, VARS_NONE).contains("metal_class"));
        let world = load_shader("world_gbuffer.wgsl", false, &[pbr]);
        assert!(world.contains("material.params2.z == 32.0"));
        assert!(world.contains("-1.0 - spec_factor"));
        naga_validate("world_material_pbr", &world);

        for hdr in [false, true] {
            assert!(!lighting_wgsl(hdr).contains("fn material_brdf("));
            let mut vars = VARS_SHADOW_1.to_vec();
            vars.push(pbr);
            let src = load_shader("lighting.wgsl", hdr, &vars);
            assert!(src.contains("g2.a = -1.0 - g2.a"));
            assert!(src.contains("sun_response = material_brdf("));
            assert!(src.contains("torch_response = material_brdf("));
            assert!(!src.contains("pow(ndh, gloss)"));
            naga_validate("lighting_material_pbr", &src);
            vars.extend([("gtao", "1"), ("local_bounce", "1"), ("ray_query", "1")]);
            let rt = load_shader("lighting.wgsl", hdr, &vars).replace("RT_RADIUS_METRES", "16.0");
            validate_with("ray_material_pbr", &rt, naga::valid::Capabilities::RAY_QUERY);
        }
    }

    #[test]
    fn gtao_replaces_the_spiral_only_in_opt_in_variants() {
        for hdr in [false, true] {
            for bounce in [false, true] {
                let mut vars = VARS_SHADOW_1.to_vec();
                if bounce {
                    vars.push(("local_bounce", "1"));
                }
                let normal = load_shader("lighting.wgsl", hdr, &vars);
                assert!(normal.contains("fn contact_ao("));
                assert!(!normal.contains("fn gtao("));
                vars.push(("gtao", "1"));
                let horizon = load_shader("lighting.wgsl", hdr, &vars);
                assert!(horizon.contains("fn gtao("));
                assert!(!horizon.contains("fn contact_ao("));
                assert_eq!(horizon.contains("fn local_bounce("), bounce);
                naga_validate("lighting_gtao", &horizon);
            }
        }
    }

    #[test]
    fn deferred_shaders_are_valid_wgsl() {
        let cases: [(&str, String); 8] = [
            ("world_gbuffer", world_gbuffer_wgsl()),
            ("scene_gbuffer", scene_gbuffer_wgsl()),
            ("skinned_gbuffer", skinned_gbuffer_wgsl()),
            ("skinned_batch_gbuffer", skinned_batch_gbuffer_wgsl()),
            ("lighting_hdr", lighting_wgsl(true)),
            ("lighting_legacy", lighting_wgsl(false)),
            ("world_forward_hdr", world_wgsl_for(true)),
            ("sky_forward_hdr", sky_wgsl(true)),
        ];
        for (name, src) in &cases {
            assert!(
                !src.contains("__ENV__") && !src.contains("__FINISH__") && !src.contains("__SHADOW__"),
                "{name}: placeholder left in shader source"
            );
            naga_validate(name, src);
        }
    }

    #[test]
    fn optic_materials_compile_for_hdr_and_ldr() {
        for file in ["models_scope_glass.wgsl", "models_lense_scope.wgsl"] {
            for hdr in [false, true] {
                let src = load_shader(file, hdr, VARS_NONE);
                assert!(src.contains("textureSample(camera_color,"));
                assert!(src.contains("textureSample(surface_map,"));
                naga_validate(file, &src);
            }
        }
    }

    #[test]
    fn gbuffer_shaders_write_the_documented_channels() {
        let world = world_gbuffer_wgsl();
        for needle in [
            "@group(0) @binding(1) var<uniform> env: EnvironmentUniform;",
            "@group(1) @binding(7) var bump_tex: texture_2d<f32>;",
            "struct GbOut {",
            "@location(0) g0: vec4<f32>,",
            "@location(1) g1: vec4<f32>,",
            "@location(2) g2: vec4<f32>,",
            "if (blend_code > 0.5 && blend_code < 1.5) {",
            "discard;",
            "o.g0 = vec4<f32>(albedo, gloss / 256.0);",
            "o.g1 = vec4<f32>(safe_normalize(n), sun_factor);",
            "o.g2 = vec4<f32>(static_light, spec_factor);",
            "static_light = 2.0 * (lm.rgb * (1.0 - env.lamp_count.y * hm.a) + env.ambient.rgb * (0.6 + 0.4 * hm.a));",
            "sun_factor = 2.0 * hm.g;",
            "spec_factor = spec_weight * hm.g;",
            "dpdx(in.world_pos)",
            "dpdy(in.uv)",
        ] {
            assert!(world.contains(needle), "world GBuffer shader missing {needle}");
        }
        // The G-buffer pass never samples shadow maps (PCF moved to lighting).
        assert!(!world.contains("shadow_visibility"));
        assert!(!world.contains("ShadowUniform"));

        for (name, src) in [
            ("scene", scene_gbuffer_wgsl()),
            ("skinned", skinned_gbuffer_wgsl()),
            ("skinned_batch", skinned_batch_gbuffer_wgsl()),
        ] {
            assert!(src.contains("struct GbOut"), "{name} GBuffer missing GbOut");
            if name == "scene" {
                assert!(src.contains("o.g2 = vec4<f32>(env.ambient.rgb, 0.0);"));
            } else {
                let tint = if name == "skinned" { "inst.tint" } else { "in.tint" };
                assert!(src.contains("var indirect = env.ambient.rgb;"));
                assert!(src.contains(&format!("if ({tint}.a < 0.0)")));
                assert!(src.contains(&format!("unpack4x8unorm(u32(-{tint}.a)).rgb")));
                assert!(src.contains("indirect += floor_light * facing * 0.25;"));
                assert!(src.contains("o.g2 = vec4<f32>(indirect, 0.0);"));
            }
            assert!(src.contains("o.g1 = vec4<f32>(safe_normalize(in.normal), 1.0);"), "{name} must write the normal + sun factor 1");
            assert!(!src.contains("shadow_visibility"), "{name} GBuffer must not sample shadows");
        }
        assert!(skinned_gbuffer_wgsl().contains("o.g0 = vec4<f32>(albedo.rgb * inst.tint.rgb, 0.0);"));
        assert!(skinned_batch_gbuffer_wgsl().contains("o.g0 = vec4<f32>(albedo.rgb * in.tint.rgb, 0.0);"));
    }

    #[test]
    fn lighting_shader_reconstructs_and_accumulates_all_terms() {
        let hdr = lighting_wgsl(true);
        let ldr = lighting_wgsl(false);
        for src in [&hdr, &ldr] {
            for needle in [
                "struct LightUniform {",
                "inv_view_proj: mat4x4<f32>,",
                "view: mat4x4<f32>,",
                "@group(0) @binding(2) var g0_tex: texture_2d<f32>;",
                "@group(0) @binding(3) var g1_tex: texture_2d<f32>;",
                "@group(0) @binding(4) var g2_tex: texture_2d<f32>;",
                "@group(0) @binding(5) var depth_tex: texture_depth_2d;",
                "@group(1) @binding(0) var<uniform> shadow: ShadowUniform;",
                "let d = textureLoad(depth_tex, coord, 0);",
                "if (d >= 1.0) {",
                "return vec4<f32>(light.clear.rgb, 1.0);",
                "let wp = light.inv_view_proj * vec4<f32>(ndc, d, 1.0);",
                "let depth = max(-(light.view * vec4<f32>(world_pos, 1.0)).z, 0.0);",
                "let vis = shadow_visibility(world_pos, n, depth);",
                "let sun = env.sun_color.rgb * (env.sun_dir.w * ndl * vis);",
                "var color = g0.rgb * (g2.rgb + sun * g1.w);",
                "let spec = pow(ndh, gloss) * g2.a * vis;",
                "color = color + env.sun_color.rgb * (env.sun_dir.w * spec * 0.85);",
                "let fog = clamp(1.0 - exp(-density * depth), 0.0, 1.0);",
                "var fogged = mix(color, env.fog_color.rgb, fog);",
                "return vec4<f32>(finish_color(fogged, env), 1.0);",
            ] {
                assert!(src.contains(needle), "lighting shader missing {needle}");
            }
        }
        // HDR: linear output (tone map in Composite); legacy: in-shader curve.
        assert!(hdr.contains("fn finish_color(c: vec3<f32>, env: EnvironmentUniform) -> vec3<f32> {\n    return c;\n}"));
        assert!(ldr.contains("return tonemap_color(c, env);"));
        // LightUniform layout: 2 mat4x4 + 3 vec4 plus the static blocker table.
        assert_eq!(LIGHT_UNIFORM_BYTES, 2 * 64 + 3 * 16 + 32 * 8 * 3 * 16);
    }

    #[test]
    fn wave20b_sky_water_rain_shaders_are_valid_wgsl() {
        let cases: [(&str, String); 6] = [
            ("sky_hdr", sky_wgsl(true)),
            ("sky_legacy", sky_wgsl(false)),
            ("water_hdr", water_wgsl(true)),
            ("water_legacy", water_wgsl(false)),
            ("rain", rain_wgsl()),
            ("lightning", lightning_wgsl()),
        ];
        for (name, src) in &cases {
            assert!(
                !src.contains("__ENV__") && !src.contains("__FINISH__") && !src.contains("__SKY_SAMPLING__"),
                "{name}: placeholder left in shader source"
            );
            naga_validate(name, src);
        }
    }

    #[test]
    fn wave20b_sky_shader_samples_cube_atlas_and_clouds() {
        for src in [sky_wgsl(true), sky_wgsl(false)] {
            for needle in [
                "@group(0) @binding(2) var sky_tex: texture_2d<f32>;",
                "@group(0) @binding(4) var clouds_tex: texture_2d<f32>;",
                "sky_params: vec4<f32>",
                "clouds_color: vec4<f32>",
                "sky_color: vec4<f32>",
                "fn sky_cube_uv(",
                "fn cloud_uv(",
                "fn cloud_height(",
                "if (sky.sky_params.y > 0.5) {",
                "if (sky.sky_params.z > 0.0 && y > 0.0) {",
                "textureSample(sky_tex, sky_sampler, sky_cube_uv(d))",
                "color = sky_event_glow(cube * sky.sky_color.rgb, y, sky.ground_color.w);",
                "if (mode >= 0.0) { return cube; }",
                "pow(cloud_height(dir, rot), 25.0)",
                "out[0] = p * 0.7 + d0 * time * 0.1;",
                "out[1] = p * 2.8 + d1 * time * 0.05;",
                // The procedural gradient stays as the fallback branch.
                "color = mix(horizon, zenith, t);",
                "let exponent = max(sky.zenith_color.w, 0.05);",
            ] {
                assert!(src.contains(needle), "sky shader missing {needle}");
            }
        }
    }

    #[test]
    fn wave20b_water_shader_follows_xray_water_ps() {
        for src in [water_wgsl(true), water_wgsl(false)] {
            for needle in [
                "@group(1) @binding(0) var tex: texture_2d<f32>;",
                "@group(3) @binding(0) var<uniform> water: WaterUniform;",
                "@group(3) @binding(3) var nmap_tex: texture_2d<f32>;",
                "let tn0 = water_uv(in.uv * 1.0, p, 0.15, time);",
                "let tn1 = water_uv(in.uv * 1.1, p, 0.55, time);",
                "let navg = n0 + n1 - vec3<f32>(1.0, 1.0, 1.0);",
                "let power = pow(fresnel, 9.0);",
                "let amount = 0.15 + 0.25 * power;",
                "var color = mix(c_reflection, body, base.a);",
                "let clear = clamp(1.0 - fog, 0.0, 1.0);",
                "return vec4<f32>(finish_color(color, env), clear * clear);",
                "vreflect.y = vreflect.y * 2.0 - 1.0;",
                "sin(p.x * 3.1 + time * 9.0 + p.y * 1.7)",
            ] {
                assert!(src.contains(needle), "water shader missing {needle}");
            }
        }
    }

    #[test]
    fn wave20b_rain_shader_is_alpha_blended_streaks() {
        let src = rain_wgsl();
        for needle in [
            "struct RainUniform {",
            "@group(0) @binding(0) var<uniform> rain: RainUniform;",
            "@group(0) @binding(1) var rain_tex: texture_2d<f32>;",
            "out.clip = rain.view_proj * vec4<f32>(in.pos, 1.0);",
            "let t = textureSample(rain_tex, rain_sampler, in.uv);",
            "let rgb = mix(t.rgb * in.color.rgb, env.fog_color.rgb, fog);",
            "let exposure = moving_rain_exposure(in.world_pos, false);",
            "return vec4<f32>(rgb, clamp(t.a * in.color.a, 0.0, 1.0) * exposure);",
        ] {
            assert!(src.contains(needle), "rain shader missing {needle}");
        }
        assert!(!src.contains("fog_color_rgb"));
    }

    #[test]
    fn wave20b_sky_cube_uv_insets_face_borders() {
        // The 3x2 face atlas is packed without a gutter: the face-local UV
        // must be inset by half a texel, otherwise the bilinear taps at the
        // face border blend the neighbouring face (visible seams).
        for src in [sky_wgsl(true), sky_wgsl(false), water_wgsl(true), water_wgsl(false)] {
            assert!(
                !src.contains("let fuv = uv * 0.5 + vec2<f32>(0.5, 0.5);"),
                "un-inset face UV left in the shader"
            );
            assert!(src.contains("let fuv_raw = uv * 0.5 + vec2<f32>(0.5, 0.5);"));
            assert!(src.contains("let face_px = max(f32(textureDimensions(sky_tex).x) / 3.0, 1.0);"));
            assert!(src.contains("let half_texel = 0.5 / face_px;"));
            assert!(src.contains("vec2<f32>(half_texel, half_texel),"));
            assert!(src.contains("vec2<f32>(1.0 - half_texel, 1.0 - half_texel),"));
        }
        // Boundary check of the formula for every face: face-local UV 0 and 1
        // still map inside the face texel range (`0.5 .. face_px - 0.5`).
        let face_px = 512.0f32;
        let half_texel = 0.5 / face_px;
        for face in 0..6u32 {
            let (col, row) = ((face % 3) as f32, (face / 3) as f32);
            for fuv in [0.0f32, 0.5, 1.0] {
                let inset = fuv.clamp(half_texel, 1.0 - half_texel);
                // Clamped border UVs stay at least half a texel inside the cell.
                assert!(inset >= half_texel - 1e-6 && inset <= 1.0 - half_texel + 1e-6);
                let atlas_u = (col + inset) / 3.0;
                let atlas_v = (row + inset) / 2.0;
                let px = atlas_u * face_px * 3.0;
                let py = atlas_v * face_px * 2.0;
                assert!(
                    px >= col * face_px + 0.5 - 1e-3 && px <= (col + 1.0) * face_px - 0.5 + 1e-3,
                    "face {face} fuv {fuv}: u {px} outside the cell"
                );
                assert!(
                    py >= row * face_px + 0.5 - 1e-3 && py <= (row + 1.0) * face_px - 0.5 + 1e-3,
                    "face {face} fuv {fuv}: v {py} outside the cell"
                );
            }
        }
    }

    #[test]
    fn details_shader_is_valid_wgsl_with_wind_and_alpha_test() {
        for (name, src) in [
            ("details_hdr", details_wgsl_for(true)),
            ("details_legacy", details_wgsl()),
        ] {
            for needle in [
                "@group(0) @binding(0) var<uniform> obj: WorldUniform;",
                "@group(0) @binding(1) var<uniform> env: EnvironmentUniform;",
                "@group(1) @binding(0) var atlas_tex: texture_2d<f32>;",
                "@group(1) @binding(1) var atlas_sampler: sampler;",
                "@group(2) @binding(0) var<uniform> shadow: ShadowUniform;",
                "@location(0) pos: vec3<f32>,",
                "@location(1) uv: vec2<f32>,",
                "@location(7) wave: f32,",
                "const DETAIL_ALPHA_CUTOFF: f32 = 0.3764706;",
                "const DETAIL_LIGHT_FACTOR: f32 = 2.0;",
                "fn calc_cyclic(x: f32) -> f32 {",
                "2.8284271 * fract(x) - 1.4142136",
                "let t = obj.cam_pos.w;",
                "1.0 / 5.0, 1.0 / 7.0, 1.0 / 3.0, t * 2.0",
                "1.0 / 3.0, 1.0 / 7.0, 1.0 / 5.0, t * 2.0",
                "let dp = calc_cyclic(dot(vec4<f32>(wp, 1.0), wave));",
                "safe_normalize(local + vec3<f32>(0.0, 0.75, 0.0))",
                "if (base.a < DETAIL_ALPHA_CUTOFF) {",
                "discard;",
                "shadow_visibility(in.world_pos, in.normal, in.depth)",
                "cloud_shadow_factor(in.world_pos, l)",
                "base.rgb * light * DETAIL_LIGHT_FACTOR",
                "finish_color(fogged, env)",
            ] {
                assert!(src.contains(needle), "{name}: details shader missing {needle}");
            }
            assert!(
                !src.contains("__SHADOW__") && !src.contains("__ENV__") && !src.contains("__FINISH__"),
                "{name}: placeholder left in details shader"
            );
            naga_validate(name, &src);
        }
        // Legacy variant tone maps inside the shader, HDR outputs linear colour.
        assert!(details_wgsl_for(true)
            .contains("fn finish_color(c: vec3<f32>, env: EnvironmentUniform) -> vec3<f32> {\n    return c;\n}"));
        assert!(details_wgsl().contains("return tonemap_color(c, env);"));
    }

    #[test]
    fn wave23_lightning_shader_draws_bolt_ribbons_and_radial_flares() {
        let src = lightning_wgsl();
        for needle in [
            "struct FxUniform {",
            "@group(0) @binding(0) var<uniform> fx: FxUniform;",
            "@location(0) pos: vec3<f32>,",
            "@location(1) uv: vec2<f32>,",
            "@location(2) color: vec4<f32>,",
            "@location(3) misc: vec2<f32>,",
            "out.clip = fx.view_proj * vec4<f32>(in.pos, 1.0);",
            "if (in.misc.x < 0.5) {",
            "let across = clamp(1.0 - abs(in.uv.x), 0.0, 1.0);",
            "let r = clamp(1.0 - length(in.uv), 0.0, 1.0);",
            "return vec4<f32>(in.color.rgb * a, a);",
        ] {
            assert!(src.contains(needle), "lightning shader missing {needle}");
        }
        assert!(!src.contains("{{"), "lightning shader has unresolved template vars");
        naga_validate("lightning", &src);
    }

    #[test]
    fn bullet_fx_shader_draws_tracers_flashes_and_impacts() {
        let src = bullet_fx_wgsl();
        for needle in [
            "struct BulletFxUniform {",
            "@group(0) @binding(0) var<uniform> fx: BulletFxUniform;",
            "@location(0) pos: vec3<f32>,",
            "@location(1) uv: vec2<f32>,",
            "@location(2) color: vec4<f32>,",
            "@location(3) misc: vec2<f32>,",
            "out.clip = fx.view_proj * vec4<f32>(in.pos, 1.0);",
            "if (in.misc.x < 0.5) {",
            "let across = clamp(1.0 - abs(in.uv.x), 0.0, 1.0);",
            "} else if (in.misc.x < 1.5) {",
            "return muzzle_flash(in.uv, rgb, in.color.a, in.misc.y);",
            "fn fs_dust(",
            "textureLoad(scene_depth,",
            "cloud.a * fade",
            "let streaks = ember(in.uv,",
            "} else if (in.misc.x < 2.5) {",
            "let core = pow(clamp(1.0 - r * 2.6, 0.0, 1.0), 3.0);",
            "let halo = pow(clamp(1.0 - r, 0.0, 1.0), 2.4) * 0.35;",
            "a = clamp(core + halo, 0.0, 1.0) * in.color.a;",
            "rgb = mix(in.color.rgb, vec3<f32>(1.0, 1.0, 1.0), core * 0.65);",
            "return vec4<f32>(rgb * a, a);",
        ] {
            assert!(src.contains(needle), "bullet fx shader missing {needle}");
        }
        assert!(!src.contains("{{"), "bullet fx shader has unresolved template vars");
        assert!(!src.contains("#include"), "bullet fx shader has unresolved includes");
        naga_validate("bullet_fx", &src);
    }

    /// Weather visual v2 (plan 38 §2): height fog (analytic integral + HG
    /// phase), wet surfaces and the shared env uniform tail.
    #[test]
    fn wave24_weather_visual_shaders_contract() {
        let env_src = try_load_shader("env.wgsl", false, VARS_NONE).unwrap();
        for needle in [
            "visual: vec4<f32>,",
            "fog_height: vec4<f32>,",
            "fog_color_h: vec4<f32>,",
            "fog_sun: vec4<f32>,",
            "fog_phase: vec4<f32>,",
            "atmosphere: array<vec4<f32>, 72>,",
            "fn aerial_fog(",
            "fn mist_pocket(",
            "fn low_mist_column(",
            "let tau = density * low_mist_column(eye, dir, dist, base);",
            "let gain = e.fog_phase.zw;",
            "const HEIGHT_FOG_EPS: f32 = 1e-3;",
            "const HEIGHT_FOG_MAX_TAU: f32 = 80.0;",
            "const WET_ALBEDO_DARKEN: f32 = 0.15;",
            "const WET_GLOSS_GAIN: f32 = 1.5;",
            "const WET_SPEC_ADD: f32 = 0.55;",
            "const WET_RIPPLE: f32 = 0.06;",
            "fn height_fog_antiderivative(fh: vec4<f32>, y: f32) -> f32 {",
            "fn height_fog_optical_depth(fh: vec4<f32>, cam_y: f32, dir_y: f32, distance: f32) -> f32 {",
            "fn height_fog_phase(cos_theta: f32, anisotropy: f32) -> f32 {",
            "fn height_fog_mix(",
            "fn wet_albedo(albedo: vec3<f32>, wetness: f32) -> vec3<f32> {",
            "fn wet_gloss(gloss: f32, wetness: f32) -> f32 {",
            "fn wet_spec_weight(spec: f32, wetness: f32) -> f32 {",
            "fn wet_ripple(world_pos: vec3<f32>, time: f32) -> vec2<f32> {",
            "fn wet_normal(n: vec3<f32>, surface_up: f32, world_pos: vec3<f32>, time: f32, wetness: f32) -> vec3<f32> {",
            "let g = clamp(anisotropy, -0.95, 0.95);",
            "return color * trans + fog_col * amount;",
        ] {
            assert!(env_src.contains(needle), "env.wgsl missing {needle}");
        }
        // Forward world and G-buffer carry the identical wet block.
        for (name, src) in [
            ("world", world_wgsl()),
            ("world_gbuffer", world_gbuffer_wgsl()),
        ] {
            for needle in [
                "var wetness = clamp(env.visual.x, 0.0, 1.0);",
                "let exposure = rain_exposure(in.world_pos, surface_normal.y);",
                "return exposure * moving_rain_exposure(world_pos, true);",
                "let pool = rain_pool(in.world_pos, surface_normal, grain, wetness, env.surface.z, metres, shelter);",
                "wetness = pool.x;",
                "let direct_rain = exposure * slanted_rain(in.world_pos, surface_normal, wind);",
                "wetness *= direct_rain;",
                "wetness = max(wetness, retained * (1.0 - exposure));",
                "albedo = wet_albedo(albedo, wetness);",
                "gloss = wet_gloss(gloss, wetness);",
                "spec_weight = wet_spec_weight(spec_weight, wetness);",
                "n = wet_normal(n, surface_normal.y, in.world_pos, env.visual.y, wetness);",
            ] {
                assert!(src.contains(needle), "{name}: missing wet branch {needle}");
            }
        }
        // Forward world + deferred lighting apply height fog on top of the
        // legacy exponential fog branch.
        for (name, src) in [
            ("world", world_wgsl_for(true)),
            ("lighting", lighting_wgsl(true)),
            ("lighting_ldr", lighting_wgsl(false)),
        ] {
            for needle in [
                "if (env.visual.z > 0.5) {",
                "fogged = height_fog_mix(color, env,",
                "fogged = aerial_fog(fogged, env,",
                "var fogged = mix(color, env.fog_color.rgb, fog);",
            ] {
                assert!(src.contains(needle), "{name}: missing height fog branch {needle}");
            }
            naga_validate(name, &src);
        }
        // Sky background integrates height fog up to the far plane / default.
        let sky = sky_wgsl(true);
        for needle in [
            "if (env.visual.z > 0.5) {",
            "let far = select(1000.0, env.fog_phase.y, env.fog_phase.y > 0.0);",
            "color = height_fog_mix(color, env, sky.cam_pos.xyz, dir, far);",
            "let mist = aerial_fog(color, env, sky.cam_pos.xyz, dir * reach);",
        ] {
            assert!(sky.contains(needle), "sky shader missing {needle}");
        }
        // The G-buffer pass never applies height fog itself (lighting does).
        // Only the shared `env.wgsl` helper body (1 call) — the G-buffer
        // fragment itself never applies height fog; deferred lighting does.
        assert_eq!(world_gbuffer_wgsl().matches("= height_fog_mix(").count(), 1);
        assert_eq!(world_wgsl().matches("= height_fog_mix(").count(), 2);
        assert_eq!(lighting_wgsl(true).matches("= height_fog_mix(").count(), 2);
        assert_eq!(sky_wgsl(true).matches("= height_fog_mix(").count(), 2);
    }
}
