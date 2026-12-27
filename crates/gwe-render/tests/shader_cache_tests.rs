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

/// Splits a cache container into `(schema version, metadata json, spv bytes)`
/// using the published container layout.
fn split_container(data: &[u8]) -> (u32, String, Vec<u8>) {
    assert!(data.len() >= CONTAINER_HEADER_LEN, "container too short");
    assert_eq!(&data[..8], &CONTAINER_MAGIC, "container magic");
    let version = u32::from_le_bytes(data[8..12].try_into().unwrap());
    let meta_len = u32::from_le_bytes(data[12..16].try_into().unwrap()) as usize;
    let spv_len = u64::from_le_bytes(data[16..24].try_into().unwrap()) as usize;
    assert_eq!(data.len(), CONTAINER_HEADER_LEN + meta_len + spv_len);
    let meta = String::from_utf8(
        data[CONTAINER_HEADER_LEN..CONTAINER_HEADER_LEN + meta_len].to_vec(),
    )
    .unwrap();
    let spv = data[CONTAINER_HEADER_LEN + meta_len..].to_vec();
    (version, meta, spv)
}

/// Rebuilds a container from parts (used to corrupt one block in isolation).
fn build_container(version: u32, meta: &str, spv: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&CONTAINER_MAGIC);
    out.extend_from_slice(&version.to_le_bytes());
    out.extend_from_slice(&(meta.len() as u32).to_le_bytes());
    out.extend_from_slice(&(spv.len() as u64).to_le_bytes());
    out.extend_from_slice(meta.as_bytes());
    out.extend_from_slice(spv);
    out
}

fn temp_files_in(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect()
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
    assert_eq!(entries.len(), 1, "expected one container file: {entries:?}");
    assert_eq!(
        entries[0].extension().and_then(|e| e.to_str()),
        Some("cache"),
        "one versioned container per entry"
    );
    let key = cache_key("probe.wgsl", false, &[], SAMPLE, adapter);
    assert_eq!(entries[0], entry_path(&dir, "probe.wgsl", &key));
    let raw = std::fs::read(&entries[0]).unwrap();
    let (version, meta, spv) = split_container(&raw);
    assert_eq!(version, SHADER_CACHE_SCHEMA_VERSION);
    assert!(meta.contains(&key), "{meta}");
    assert!(!spv.is_empty());
    assert!(
        temp_files_in(&dir).is_empty(),
        "temporary files must not survive a publication"
    );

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
    // probe+legacy, probe+hdr, probe+vars, the edited source and the other
    // adapter = 5 entries, one container each.
    let entries = std::fs::read_dir(&dir).unwrap().count();
    assert_eq!(entries, 5, "expected 5 containers");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_or_stale_cache_is_deleted_and_rebuilt() {
    let dir = temp_cache("corrupt");
    let adapter = "test-adapter|Vulkan";
    let (words, hit) = load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(!hit);
    let key = cache_key("probe.wgsl", false, &[], SAMPLE, adapter);
    let path = entry_path(&dir, "probe.wgsl", &key);
    assert!(path.is_file());

    // 1. Garbage payload: the container is unreadable, entry rebuilt.
    std::fs::write(&path, b"not a cache container at all").unwrap();
    let (words2, hit2) = load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(!hit2, "corrupt container must rebuild");
    assert_eq!(words, words2);

    // 2. Truncated container: header promises more than the file holds.
    let (version, meta, spv) = split_container(&std::fs::read(&path).unwrap());
    let mut truncated = build_container(version, &meta, &spv);
    truncated.truncate(truncated.len() - 4);
    std::fs::write(&path, &truncated).unwrap();
    let (words3, hit3) = load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(!hit3, "truncated container must rebuild");
    assert_eq!(words, words3);

    // 3. Metadata of another key (right length, wrong identity): rebuild.
    let other_key = cache_key("probe.wgsl", true, &[], SAMPLE, adapter);
    let mut other_meta = meta.clone();
    other_meta = other_meta.replace(&key, &other_key);
    std::fs::write(&path, build_container(version, &other_meta, &spv)).unwrap();
    let (_, hit4) = load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(!hit4, "mismatched metadata must rebuild");

    // 4. Other schema version: stale, rebuilt with the current version.
    std::fs::write(
        &path,
        build_container(version + 1, &meta, &spv),
    )
    .unwrap();
    let (_, hit5) = load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(!hit5, "container of another schema version must rebuild");
    let (version_now, _, _) = split_container(&std::fs::read(&path).unwrap());
    assert_eq!(version_now, SHADER_CACHE_SCHEMA_VERSION);

    // And after the rebuild the entry hits again.
    let (_, hit6) = load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(hit6);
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

    // Corrupt entry point metadata inside the container: the entry is stale
    // and rebuilt (the payload stays valid, only the metadata block breaks).
    let key = cache_key("probe.wgsl", false, &[], SAMPLE, adapter);
    let path = entry_path(&dir, "probe.wgsl", &key);
    let (version, meta, spv) = split_container(&std::fs::read(&path).unwrap());
    assert!(
        meta.contains("\"entry_points\":\"fs_main:fragment:1,1,1\""),
        "{meta}"
    );
    let broken = meta.replace(
        "\"entry_points\":\"fs_main:fragment:1,1,1\"",
        "\"entry_points\":\"garbage\"",
    );
    std::fs::write(&path, build_container(version, &broken, &spv)).unwrap();
    let (_, eps3, hit3) =
        load_or_compile_spirv_with_entry_points(&dir, "probe.wgsl", false, &[], SAMPLE, adapter)
            .unwrap();
    assert!(!hit3, "corrupt entry point metadata must rebuild");
    assert_eq!(eps3, eps1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// S3: a container whose header declares a block larger than the read limits
/// is a cache miss with a diagnostic counter, not a panic or a huge
/// allocation; it is then rebuilt with valid contents.
#[test]
fn oversized_container_is_a_miss_with_a_counter() {
    let dir = temp_cache("limits");
    let adapter = "test-adapter|Vulkan";
    let (words, hit) = load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(!hit);
    let key = cache_key("probe.wgsl", false, &[], SAMPLE, adapter);
    let path = entry_path(&dir, "probe.wgsl", &key);

    // Metadata length past MAX_META_BYTES: refused from the header alone.
    let mut declared_big_meta = Vec::new();
    declared_big_meta.extend_from_slice(&CONTAINER_MAGIC);
    declared_big_meta.extend_from_slice(&SHADER_CACHE_SCHEMA_VERSION.to_le_bytes());
    declared_big_meta.extend_from_slice(&((MAX_META_BYTES as u32) + 1).to_le_bytes());
    declared_big_meta.extend_from_slice(&0u64.to_le_bytes());
    declared_big_meta.extend_from_slice(b"{}");
    std::fs::write(&path, &declared_big_meta).unwrap();
    let before = limit_rejects();
    let (words2, hit2) = load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(!hit2, "an over-limit header must not be served");
    assert_eq!(words, words2);
    assert_eq!(limit_rejects(), before + 1, "limit rejection is counted");
    // The rebuild produced a valid container again.
    let (_, meta, _) = split_container(&std::fs::read(&path).unwrap());
    assert!(meta.contains(&key));

    // SPIR-V length past MAX_SPV_BYTES: likewise refused and counted.
    let mut declared_big_spv = Vec::new();
    declared_big_spv.extend_from_slice(&CONTAINER_MAGIC);
    declared_big_spv.extend_from_slice(&SHADER_CACHE_SCHEMA_VERSION.to_le_bytes());
    declared_big_spv.extend_from_slice(&2u32.to_le_bytes());
    declared_big_spv.extend_from_slice(&((MAX_SPV_BYTES as u64) + 1).to_le_bytes());
    declared_big_spv.extend_from_slice(b"{}");
    std::fs::write(&path, &declared_big_spv).unwrap();
    let before = limit_rejects();
    let (_, hit3) = load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(!hit3, "an over-limit SPIR-V block must not be served");
    assert_eq!(limit_rejects(), before + 1);
    let (_, hit4) = load_or_compile_spirv(&dir, "probe.wgsl", false, &[], SAMPLE, adapter).unwrap();
    assert!(hit4, "the rebuilt entry hits again");
    let _ = std::fs::remove_dir_all(&dir);
}

/// S3: the shared limited reader refuses files over the limit without reading
/// them and returns everything below it.
#[test]
fn limited_reader_stops_at_the_limit() {
    let dir = temp_cache("reader");
    let path = dir.join("blob.bin");
    std::fs::write(&path, b"0123456789").unwrap();
    assert_eq!(read_file_limited(&path, 16).unwrap(), Some(b"0123456789".to_vec()));
    assert_eq!(read_file_limited(&path, 10).unwrap(), Some(b"0123456789".to_vec()));
    assert_eq!(read_file_limited(&path, 9).unwrap(), None, "over the limit");
    assert_eq!(read_file_limited(&path, 0).unwrap(), None);
    assert!(read_file_limited(&dir.join("absent.bin"), 16).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// S3: `pipeline_cache.bin` is read with the same limit: an oversized blob is
/// ignored (cold start) and counted, the previous file is never loaded.
#[test]
fn oversized_pipeline_cache_blob_is_ignored() {
    let dir = temp_cache("pso-limit");
    let path = dir.join("pipeline_cache.bin");
    assert_eq!(read_pipeline_cache_file(&path), None, "missing file");
    std::fs::write(&path, b"small blob").unwrap();
    assert_eq!(
        read_pipeline_cache_file(&path),
        Some(b"small blob".to_vec())
    );
    std::fs::write(&path, b"").unwrap();
    assert_eq!(read_pipeline_cache_file(&path), None, "empty blob");
    // A real file larger than the limit is refused from its directory entry
    // (never read into memory) and reported through the diagnostic counter.
    let oversized = vec![0u8; MAX_PIPELINE_CACHE_BYTES as usize + 1];
    std::fs::write(&path, &oversized).unwrap();
    drop(oversized);
    let before = limit_rejects();
    assert_eq!(read_pipeline_cache_file(&path), None);
    assert_eq!(limit_rejects(), before + 1, "oversized blob is counted");
    assert_eq!(
        read_file_limited(&path, MAX_PIPELINE_CACHE_BYTES).unwrap(),
        None
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// S3: a cache directory that cannot be created is a write error (counted and
/// logged), never a failed shader load.
#[test]
fn uncreatable_cache_dir_counts_a_write_error_without_failing_the_load() {
    let root = temp_cache("write-error");
    let blocked = root.join("blocked");
    std::fs::write(&blocked, b"a plain file, not a directory").unwrap();
    let before = write_errors();
    let (words, hit) = load_or_compile_spirv(
        &blocked,
        "probe.wgsl",
        false,
        &[],
        SAMPLE,
        "test-adapter|Vulkan",
    )
    .unwrap();
    assert!(!hit);
    assert_eq!(words[0], 0x0723_0203, "the shader still compiled");
    assert_eq!(
        write_errors(),
        before + 1,
        "the failed persist is counted and visible"
    );
    assert!(blocked.is_file(), "the blocker is left untouched");
    let _ = std::fs::remove_dir_all(&root);
}
