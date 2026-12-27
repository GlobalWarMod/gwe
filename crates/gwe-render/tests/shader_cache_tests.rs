//! Tests for the SPIR-V compilation cache (`shader_cache.rs`), no GPU needed.

use gwe_render::shader_cache::*;
use std::path::PathBuf;

fn temp_cache(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "gwe-spv-cache-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const SAMPLE: &str = "@fragment\nfn fs_main() -> @location(0) vec4<f32> {\n    return vec4<f32>(1.0, 0.0, 0.0, 1.0);\n}\n";
const SAMPLE_EDITED: &str = "@fragment\nfn fs_main() -> @location(0) vec4<f32> {\n    return vec4<f32>(0.0, 1.0, 0.0, 1.0);\n}\n";

#[test]
fn first_run_compiles_second_run_reuses_cache() {
    let dir = temp_cache("roundtrip");
    let adapter = "test-adapter|Vulkan";
    let (words1, hit1) =
        load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(!hit1, "cold run must compile");
    assert!(!words1.is_empty());
    assert_eq!(words1[0], 0x0723_0203, "SPIR-V magic");
    let entries: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(entries.len(), 2, "expected .spv + .json: {entries:?}");
    assert!(entries.iter().any(|p| p.extension().unwrap() == "spv"));
    assert!(entries.iter().any(|p| p.extension().unwrap() == "json"));

    let (words2, hit2) =
        load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(hit2, "warm run must hit the cache");
    assert_eq!(words1, words2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn changed_source_or_flags_change_the_hash_and_add_one_entry() {
    let dir = temp_cache("hash");
    let adapter = "test-adapter|Vulkan";
    let (_, hit) = load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(!hit);
    // Editing the shader text changes the key: new entry, no resurrection.
    let (_, hit) =
        load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE_EDITED, adapter).unwrap();
    assert!(!hit, "edited source must rebuild");
    // The hdr flag is part of the key too.
    let (_, hit) = load_or_compile_spirv(&dir, "probe.wgsl", true, &[], SAMPLE, adapter).unwrap();
    assert!(!hit, "different flags must rebuild");
    // Template variables are part of the key.
    let (_, hit) = load_or_compile_spirv(
        &dir,
        "probe.wgsl",
        false,
        &[("group", "1")],
        SAMPLE,
        adapter,
    )
    .unwrap();
    assert!(!hit, "different vars must rebuild");
    // A different adapter/driver identity invalidates the SPIR-V.
    let (_, hit) =
        load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, "other-driver|Vulkan")
            .unwrap();
    assert!(!hit, "different adapter must rebuild");
    // 3 distinct sources/flags for `SAMPLE`: probe+legacy, probe+hdr, probe+vars,
    // plus the edited source and the other adapter = 5 entries, each a pair.
    let entries = std::fs::read_dir(&dir).unwrap().count();
    assert_eq!(entries, 10, "expected 5 spv + 5 json files");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_or_stale_cache_is_deleted_and_rebuilt() {
    let dir = temp_cache("corrupt");
    let adapter = "test-adapter|Vulkan";
    let (words, hit) = load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(!hit);
    let key = cache_key("probe.wgsl", false, &[], SAMPLE, adapter);
    let spv_path = dir.join(format!("probe-{key}.spv"));
    let meta_path = dir.join(format!("probe-{key}.json"));
    assert!(spv_path.is_file() && meta_path.is_file());

    // 1. Truncated / garbage SPIR-V payload: the checksum in the meta no
    //    longer matches, so the entry is dropped and recompiled.
    std::fs::write(&spv_path, b"not spirv at all").unwrap();
    let (words2, hit2) = load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(!hit2, "corrupt payload must rebuild");
    assert_eq!(words, words2);

    // 2. Corrupt metadata: rebuild too.
    std::fs::write(&meta_path, b"{broken").unwrap();
    let (words3, hit3) = load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(!hit3, "corrupt meta must rebuild");
    assert_eq!(words, words3);

    // 3. Valid .spv with metadata of another key: rebuild.
    let other = cache_key("probe.wgsl", true, &[], SAMPLE, adapter);
    std::fs::write(
        &meta_path,
        format!("{{\"key\":\"{other}\",\"spv_hash\":\"0000000000000000\"}}"),
    )
    .unwrap();
    let (_, hit4) = load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(!hit4, "mismatched meta must rebuild");

    // And after the rebuild the entry hits again.
    let (_, hit5) = load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(hit5);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invalid_wgsl_reports_an_error_without_writing_a_cache_entry() {
    let dir = temp_cache("invalid");
    let err = load_or_compile_spirv(
        &dir,
        "broken.wgsl",
        false,
        &[],
        "@fragment fn fs_main( -> ???",
        "test-adapter|Vulkan",
    )
    .unwrap_err();
    assert!(err.contains("broken.wgsl"), "err: {err}");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    assert!(compile_wgsl("ok.wgsl", SAMPLE).is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_canonical_shader_compiles_to_spirv() {
    use gwe_render::shader_files::*;
    let r = ShaderResolver::new(None, &ShaderFileOptions::default()).unwrap();
    let files = [
        ("scene.wgsl", true, VARS_SHADOW_1),
        ("scene.wgsl", false, VARS_SHADOW_1),
        ("world.wgsl", true, VARS_SHADOW_2),
        ("world.wgsl", false, VARS_SHADOW_2),
        ("skinned.wgsl", true, VARS_SHADOW_2),
        ("skinned.wgsl", false, VARS_SHADOW_2),
        ("skinned_batch.wgsl", true, VARS_SHADOW_2),
        ("skinned_batch.wgsl", false, VARS_SHADOW_2),
        ("shadow.wgsl", false, VARS_NONE),
        ("shadow_alpha.wgsl", false, VARS_NONE),
        ("details.wgsl", true, VARS_SHADOW_2),
        ("details.wgsl", false, VARS_SHADOW_2),
        ("shadow_skinned.wgsl", false, VARS_NONE),
        ("shadow_skinned_batch.wgsl", false, VARS_NONE),
        ("shadow_alpha_skinned.wgsl", false, VARS_NONE),
        ("shadow_alpha_skinned_batch.wgsl", false, VARS_NONE),
        ("sky.wgsl", true, VARS_SKY),
        ("sky.wgsl", false, VARS_SKY),
        ("water_xray.wgsl", true, VARS_NONE),
        ("water_xray.wgsl", false, VARS_NONE),
        ("rain.wgsl", false, VARS_NONE),
        ("lightning.wgsl", false, VARS_NONE),
        ("bullet_fx.wgsl", false, VARS_NONE),
        ("quad.wgsl", false, VARS_NONE),
        ("ui.wgsl", false, VARS_NONE),
        ("tonemap_quad.wgsl", false, VARS_NONE),
        ("world_gbuffer.wgsl", false, VARS_NONE),
        ("scene_gbuffer.wgsl", false, VARS_NONE),
        ("skinned_gbuffer.wgsl", false, VARS_NONE),
        ("skinned_batch_gbuffer.wgsl", false, VARS_NONE),
        ("lighting.wgsl", true, VARS_SHADOW_1),
        ("lighting.wgsl", false, VARS_SHADOW_1),
        ("water_high.wgsl", true, VARS_NONE),
        ("water_high.wgsl", false, VARS_NONE),
        ("water_depth_copy.wgsl", false, VARS_NONE),
    ];
    for (file, hdr, vars) in files {
        let src = r.load(file, hdr, vars).unwrap();
        if let Err(e) = compile_wgsl(file, &src) {
            panic!("{file} (hdr={hdr}): {e}");
        }
    }
}

#[test]
fn entry_point_metadata_is_cached_and_repaired() {
    use gwe_rhi::{ShaderEntryPoint, ShaderStage};
    let dir = temp_cache("entrypoints");
    let adapter = "test-adapter|Vulkan";
    let (_, eps1, hit1) =
        load_or_compile_spirv_with_entry_points(&dir, "probe.wgsl", false, &[], SAMPLE, adapter)
            .unwrap();
    assert!(!hit1);
    assert_eq!(
        eps1,
        vec![ShaderEntryPoint {
            name: "fs_main".to_string(),
            stage: ShaderStage::Fragment,
            workgroup_size: [1, 1, 1],
        }]
    );
    // Warm run: metadata is read from the entry, same values.
    let (_, eps2, hit2) =
        load_or_compile_spirv_with_entry_points(&dir, "probe.wgsl", false, &[], SAMPLE, adapter)
            .unwrap();
    assert!(hit2);
    assert_eq!(eps2, eps1);

    const SAMPLE_COMPUTE: &str = "@compute @workgroup_size(8, 4, 2)\n\
fn cs_main(@builtin(global_invocation_id) id: vec3<u32>) {}\n";
    let (_, eps_c, hit_c) = load_or_compile_spirv_with_entry_points(
        &dir,
        "compute.wgsl",
        false,
        &[],
        SAMPLE_COMPUTE,
        adapter,
    )
    .unwrap();
    assert!(!hit_c);
    assert_eq!(
        eps_c,
        vec![ShaderEntryPoint {
            name: "cs_main".to_string(),
            stage: ShaderStage::Compute,
            workgroup_size: [8, 4, 2],
        }]
    );
    let (_, eps_c2, hit_c2) = load_or_compile_spirv_with_entry_points(
        &dir,
        "compute.wgsl",
        false,
        &[],
        SAMPLE_COMPUTE,
        adapter,
    )
    .unwrap();
    assert!(hit_c2);
    assert_eq!(eps_c2, eps_c);

    // Corrupt / missing entry point metadata: the entry is stale and rebuilt.
    let key = cache_key("probe.wgsl", false, &[], SAMPLE, adapter);
    let meta_path = dir.join(format!("probe-{key}.json"));
    let meta = std::fs::read_to_string(&meta_path).unwrap();
    assert!(
        meta.contains("\"entry_points\":\"fs_main:fragment:1,1,1\""),
        "{meta}"
    );
    std::fs::write(
        &meta_path,
        meta.replace(
            "\"entry_points\":\"fs_main:fragment:1,1,1\"",
            "\"entry_points\":\"garbage\"",
        ),
    )
    .unwrap();
    let (_, eps3, hit3) =
        load_or_compile_spirv_with_entry_points(&dir, "probe.wgsl", false, &[], SAMPLE, adapter)
            .unwrap();
    assert!(!hit3, "corrupt entry point metadata must rebuild");
    assert_eq!(eps3, eps1);
    let _ = std::fs::remove_dir_all(&dir);
}
