//! Tests for the external shader file loader/preprocessor.

use gwe_render::shader_files::*;
use std::path::{Path, PathBuf};


fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "gwe-shader-files-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(dir: &Path, name: &str, text: &str) {
    let dest = dir.join(name);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(dest, text).unwrap();
}

fn resolver_with(dir: &Path) -> ShaderResolver {
    let opts = ShaderFileOptions {
        dir: Some(dir.to_path_buf()),
        cache: false,
        pipeline_cache: None,
        cache_clear: false,
        sync: false,
        force_sync: false,
    };
    ShaderResolver::new(None, &opts).unwrap()
}

#[test]
fn include_and_hdr_branches_expand() {
    let dir = temp_dir("include");
    write(&dir, "common.wgsl", "fn common() -> f32 {\n    return 1.0;\n}\n");
    write(
        &dir,
        "main.wgsl",
        "#include \"common.wgsl\"\n#if hdr\nfn finish_color() -> f32 { return 1.0; }\n#else\nfn finish_color() -> f32 { return 0.0; }\n#endif\n",
    );
    let r = resolver_with(&dir);
    let hdr = r.load("main.wgsl", true, &[]).unwrap();
    assert!(hdr.contains("fn common() -> f32"));
    assert!(hdr.contains("fn finish_color() -> f32 { return 1.0; }"));
    assert!(!hdr.contains("return 0.0;"));
    let legacy = r.load("main.wgsl", false, &[]).unwrap();
    assert!(legacy.contains("fn finish_color() -> f32 { return 0.0; }"));
    assert!(!legacy.contains("return 1.0; }"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nested_conditionals_and_not_hdr() {
    let dir = temp_dir("nested");
    write(
        &dir,
        "main.wgsl",
        "#if hdr\n#if !hdr\nA\n#else\nB\n#endif\n#else\nC\n#endif\n",
    );
    let r = resolver_with(&dir);
    let hdr = r.load("main.wgsl", true, &[]).unwrap();
    assert!(hdr.contains('B') && !hdr.contains('A') && !hdr.contains('C'));
    let legacy = r.load("main.wgsl", false, &[]).unwrap();
    assert!(legacy.contains('C') && !legacy.contains('B'));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn include_errors_report_file_and_line() {
    let dir = temp_dir("errors");
    write(&dir, "a.wgsl", "#include \"b.wgsl\"\n");
    write(&dir, "b.wgsl", "line1\n#include \"a.wgsl\"\n");
    let r = resolver_with(&dir);
    let err = r.load("a.wgsl", false, &[]).unwrap_err();
    assert!(err.contains("include cycle"), "err: {err}");

    write(&dir, "missing.wgsl", "ok\n#include \"nope.wgsl\"\n");
    let err = r.load("missing.wgsl", false, &[]).unwrap_err();
    assert!(err.contains("missing.wgsl:2"), "err: {err}");
    assert!(err.contains("nope.wgsl"), "err: {err}");

    write(&dir, "bad_else.wgsl", "x\n#else\n");
    let err = r.load("bad_else.wgsl", false, &[]).unwrap_err();
    assert!(err.contains("bad_else.wgsl:2"), "err: {err}");
    assert!(err.contains("#else"), "err: {err}");

    write(&dir, "bad_endif.wgsl", "#endif\n");
    let err = r.load("bad_endif.wgsl", false, &[]).unwrap_err();
    assert!(err.contains("bad_endif.wgsl:1"), "err: {err}");

    write(&dir, "unterminated.wgsl", "a\n#if hdr\nb\n");
    let err = r.load("unterminated.wgsl", true, &[]).unwrap_err();
    assert!(err.contains("unterminated.wgsl"), "err: {err}");
    assert!(err.contains("unterminated"), "err: {err}");

    write(&dir, "bad_directive.wgsl", "\n#define X 1\n");
    let err = r.load("bad_directive.wgsl", false, &[]).unwrap_err();
    assert!(err.contains("bad_directive.wgsl:2"), "err: {err}");
    assert!(err.contains("#define"), "err: {err}");

    write(&dir, "bad_if.wgsl", "#if rain\n#endif\n");
    let err = r.load("bad_if.wgsl", false, &[]).unwrap_err();
    assert!(err.contains("bad_if.wgsl:1"), "err: {err}");
    assert!(err.contains("#if rain"), "err: {err}");

    write(&dir, "unknown_var.wgsl", "a\n@group({{group}})\n");
    let err = r.load("unknown_var.wgsl", false, &[]).unwrap_err();
    assert!(err.contains("unknown_var.wgsl:2"), "err: {err}");
    assert!(err.contains("{{group}}"), "err: {err}");
    // With the variable passed the placeholder is substituted.
    let out = r.load("unknown_var.wgsl", false, &[("group", "2")]).unwrap();
    assert!(out.contains("@group(2)"));

    let err = r.load("absent.wgsl", false, &[]).unwrap_err();
    assert!(err.contains("absent.wgsl"), "err: {err}");

    // Include depth limit.
    for i in 0..(MAX_INCLUDE_DEPTH + 2) {
        write(
            &dir,
            &format!("chain{i}.wgsl"),
            &format!("#include \"chain{}.wgsl\"\n", i + 1),
        );
    }
    write(
        &dir,
        &format!("chain{}.wgsl", MAX_INCLUDE_DEPTH + 2),
        "end\n",
    );
    let err = r.load("chain0.wgsl", false, &[]).unwrap_err();
    assert!(err.contains("limit"), "err: {err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn default_options_keep_sync_off_and_switches_parse() {
    let defaults = ShaderFileOptions::default();
    assert!(defaults.cache && !defaults.sync && defaults.dir.is_none());
    assert!(!defaults.cache_clear && !defaults.force_sync);
    assert_eq!(defaults.pipeline_cache, None);
    assert!(defaults.pipeline_cache_enabled());
    assert!(parse_on_off("--shader-cache", "on").unwrap());
    assert!(!parse_on_off("--shader-cache", "off").unwrap());
    assert!(!parse_on_off("--pipeline-cache", "0").unwrap());
    let err = parse_on_off("--shader-cache", "maybe").unwrap_err();
    assert!(err.contains("--shader-cache"), "{err}");
}

#[test]
fn search_order_prefers_explicit_then_root_then_repo() {
    let explicit = temp_dir("explicit");
    let root = temp_dir("root");
    let game_dir = root.join(SHADER_SUBDIR);
    write(&explicit, "probe.wgsl", "explicit\n");
    write(&game_dir, "probe.wgsl", "game\n");
    write(&game_dir, "only_game.wgsl", "only_game\n");
    let opts = ShaderFileOptions {
        dir: Some(explicit.clone()),
        cache: false,
        pipeline_cache: None,
        cache_clear: false,
        sync: false,
        force_sync: false,
    };
    let r = ShaderResolver::new(Some(&root), &opts).unwrap();
    assert_eq!(r.load("probe.wgsl", false, &[]).unwrap().trim(), "explicit");
    // File only in the game root resolves there.
    assert_eq!(
        r.load("only_game.wgsl", false, &[]).unwrap().trim(),
        "only_game"
    );
    // Without --shader-dir the game root wins over the repository copy.
    let opts2 = ShaderFileOptions {
        dir: None,
        ..opts.clone()
    };
    let r2 = ShaderResolver::new(Some(&root), &opts2).unwrap();
    assert_eq!(r2.load("probe.wgsl", false, &[]).unwrap().trim(), "game");
    // A canonical repository file (not present in the game root) resolves.
    let r3 = ShaderResolver::new(None, &opts2).unwrap();
    assert!(r3.load("world.wgsl", true, &VARS_SHADOW_2).unwrap().contains("struct WorldUniform"));
    let _ = std::fs::remove_dir_all(&explicit);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn sync_copies_only_missing_files() {
    let root = temp_dir("sync");
    let game_dir = root.join(SHADER_SUBDIR);
    write(&game_dir, "world.wgsl", "// edited in game root\n");
    let opts = ShaderFileOptions {
        dir: None,
        cache: false,
        pipeline_cache: None,
        cache_clear: false,
        sync: true,
        force_sync: false,
    };
    let r = ShaderResolver::new(Some(&root), &opts).unwrap();
    // The existing file is never overwritten.
    assert_eq!(
        r.load("world.wgsl", true, &VARS_SHADOW_2).unwrap().trim(),
        "// edited in game root"
    );
    // Missing canonical files were copied into the game root.
    let canonical = canonical_shader_dir();
    let mut expected = 0;
    for entry in std::fs::read_dir(&canonical).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("wgsl") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let dest = game_dir.join(&name);
        assert!(dest.is_file(), "{name} was not synced");
        if name != "world.wgsl" {
            expected += 1;
            assert_eq!(
                std::fs::read_to_string(&dest).unwrap(),
                std::fs::read_to_string(&path).unwrap(),
                "{name} differs from the canonical copy"
            );
        }
    }
    assert!(expected > 10);
    // Existing file content stays untouched.
    assert_eq!(
        std::fs::read_to_string(game_dir.join("world.wgsl")).unwrap(),
        "// edited in game root\n"
    );
    // A second sync copies nothing.
    assert_eq!(
        sync_shader_files(&canonical, &game_dir, false).unwrap(),
        0
    );
    // Forced sync replaces the edited game-root copy; identical files are not
    // counted again on the next forced pass.
    assert_eq!(sync_shader_files(&canonical, &game_dir, true).unwrap(), 1);
    assert_ne!(
        std::fs::read_to_string(game_dir.join("world.wgsl")).unwrap(),
        "// edited in game root\n"
    );
    assert_eq!(sync_shader_files(&canonical, &game_dir, true).unwrap(), 0);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn default_options_never_write_into_the_game_data_tree() {
    // Install-root layout: `gamedata/` already exists with a level file.
    let root = temp_dir("no-write-install");
    let level_dir = root.join("gamedata/levels/labx8");
    std::fs::create_dir_all(&level_dir).unwrap();
    std::fs::write(level_dir.join("level"), b"level").unwrap();
    let opts = ShaderFileOptions {
        cache: false,
        ..Default::default()
    };
    assert!(!opts.sync, "sync is opt-in");
    let _r = ShaderResolver::new(Some(&root), &opts).unwrap();
    assert!(
        !root.join("gamedata/shaders").exists(),
        "default options must not create shader files in the game data tree"
    );
    assert_eq!(std::fs::read(level_dir.join("level")).unwrap(), b"level");
    // Direct `gamedata` root (the directory itself is the data root): no
    // nested `gamedata/gamedata` and no writes either.
    let base = temp_dir("no-write-direct");
    let data = base.join("gamedata");
    std::fs::create_dir_all(data.join("levels/labx8")).unwrap();
    std::fs::write(data.join("levels/labx8/level"), b"level").unwrap();
    let _r = ShaderResolver::new(Some(&data), &opts).unwrap();
    assert!(!data.join("shaders").exists());
    assert!(!data.join("gamedata").exists(), "no nested gamedata dir");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&base);
}

// Explicit `--sync-shaders` writes into the same directory tree the VFS
// reads: `<install>/gamedata/shaders/gwe` for an install root and
// `<gamedata>/shaders/gwe` for a root that is the `gamedata` directory.
#[test]
fn explicit_sync_writes_into_the_vfs_data_root() {
    let canonical = canonical_shader_dir();
    let canonical_count = std::fs::read_dir(&canonical)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .path()
                .extension()
                .and_then(|x| x.to_str())
                == Some("wgsl")
        })
        .count();
    assert!(canonical_count > 10, "{canonical_count}");
    let opts = ShaderFileOptions {
        cache: false,
        sync: true,
        ..Default::default()
    };
    // Install root: `<root>/gamedata` exists, shaders go under it.
    let root = temp_dir("sync-install");
    std::fs::create_dir_all(root.join("gamedata/levels/labx8")).unwrap();
    let _r = ShaderResolver::new(Some(&root), &opts).unwrap();
    let game_dir = root.join("gamedata/shaders/gwe");
    assert!(game_dir.join("world.wgsl").is_file());
    assert!(!root.join("gamedata/gamedata").exists());
    assert_eq!(
        std::fs::read_dir(&game_dir).unwrap().count(),
        canonical_count
    );
    let _ = std::fs::remove_dir_all(&root);
    // Direct `gamedata` root: `<data>/shaders/gwe`, never `<data>/gamedata`.
    let base = temp_dir("sync-direct");
    let data = base.join("gamedata");
    std::fs::create_dir_all(data.join("levels/labx8")).unwrap();
    let _r = ShaderResolver::new(Some(&data), &opts).unwrap();
    let direct = data.join("shaders/gwe");
    assert!(direct.join("world.wgsl").is_file());
    assert!(
        !data.join("gamedata").exists(),
        "a direct gamedata root must not gain a nested gamedata directory"
    );
    assert_eq!(std::fs::read_dir(&direct).unwrap().count(), canonical_count);
    let _ = std::fs::remove_dir_all(&base);
}
#[test]
fn canonical_shaders_load_without_a_game_root() {
    let r = ShaderResolver::new(None, &ShaderFileOptions::default()).unwrap();
    for file in [
        "scene.wgsl", "world.wgsl", "skinned.wgsl", "skinned_batch.wgsl",
        "world_gbuffer.wgsl", "scene_gbuffer.wgsl", "skinned_gbuffer.wgsl",
        "skinned_batch_gbuffer.wgsl", "lighting.wgsl", "sky.wgsl", "water_xray.wgsl",
        "water_high.wgsl", "rain.wgsl", "lightning.wgsl", "bullet_fx.wgsl", "quad.wgsl", "tonemap_quad.wgsl", "ui.wgsl",
        "shadow.wgsl", "shadow_alpha.wgsl", "shadow_skinned.wgsl", "shadow_skinned_batch.wgsl",
        "shadow_alpha_skinned.wgsl", "shadow_alpha_skinned_batch.wgsl",
        "water_depth_copy.wgsl",
    ] {
        for hdr in [true, false] {
            let vars = match file {
                "sky.wgsl" => VARS_SKY,
                "scene.wgsl" | "lighting.wgsl" => VARS_SHADOW_1,
                "world.wgsl" | "skinned.wgsl" | "skinned_batch.wgsl" => VARS_SHADOW_2,
                _ => VARS_NONE,
            };
            let src = r.load(file, hdr, vars).unwrap_or_else(|e| panic!("{file}: {e}"));
            assert!(!src.contains("{{"), "{file} has unresolved template vars");
            assert!(!src.contains("#include"), "{file} has unresolved include");
            assert!(!src.contains("#if"), "{file} has unresolved #if");
        }
    }
}

#[test]
fn cache_clear_wipes_the_cache_directory_and_sync_respects_options() {
    let root = temp_dir("clear");
    let cache_dir = root.join(CACHE_SUBDIR);
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::write(cache_dir.join("stale.spv"), b"old").unwrap();
    std::fs::write(cache_dir.join("pipeline_cache.bin"), b"old").unwrap();
    let opts = ShaderFileOptions {
        dir: None,
        cache: true,
        pipeline_cache: None,
        cache_clear: true,
        sync: false,
        force_sync: false,
    };
    let r = ShaderResolver::new(Some(&root), &opts).unwrap();
    assert!(r.cache_enabled());
    assert_eq!(r.cache_dir(), Some(cache_dir.as_path()));
    assert!(!cache_dir.exists(), "--shader-cache-clear must wipe the cache dir");
    // sync: false keeps the game directory untouched.
    assert!(!root.join(SHADER_SUBDIR).exists(), "--no-sync-shaders must not copy files");
    // cache: false disables the cache path but keeps the resolver usable.
    let off = ShaderResolver::new(
        Some(&root),
        &ShaderFileOptions {
            dir: None,
            cache: false,
        pipeline_cache: None,
            cache_clear: false,
            sync: false,
            force_sync: false,
        },
    )
    .unwrap();
    assert!(!off.cache_enabled());
    assert!(!off.pipeline_cache_enabled());
    assert_eq!(off.pipeline_cache_path(), None);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn entry_points_and_workgroup_size_come_from_the_parsed_module() {
    use gwe_rhi::ShaderStage;
    let src = r#"
@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    var p = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
    );
    return vec4<f32>(p[i], 0.0, 1.0);
}

@fragment
fn fs_main() -> @location(0) vec4<f32> {
    return vec4<f32>(1.0, 0.0, 0.0, 1.0);
}

@compute @workgroup_size(8, 4, 2)
fn cs_main(@builtin(global_invocation_id) id: vec3<u32>) {}
"#;
    let eps = parse_entry_points("probe.wgsl", src).unwrap();
    assert_eq!(eps.len(), 3, "{eps:?}");
    assert_eq!(eps[0].name, "vs_main");
    assert_eq!(eps[0].stage, ShaderStage::Vertex);
    assert_eq!(eps[0].workgroup_size, [1, 1, 1]);
    assert_eq!(eps[1].name, "fs_main");
    assert_eq!(eps[1].stage, ShaderStage::Fragment);
    assert_eq!(eps[1].workgroup_size, [1, 1, 1]);
    assert_eq!(eps[2].name, "cs_main");
    assert_eq!(eps[2].stage, ShaderStage::Compute);
    assert_eq!(eps[2].workgroup_size, [8, 4, 2]);

    // A plain function without a stage attribute is not an entry point; a
    // module without entry points is refused with the file name.
    let err = parse_entry_points("helper_only.wgsl", "fn helper() -> f32 { return 1.0; }\n")
        .unwrap_err();
    assert!(err.contains("helper_only.wgsl"), "err: {err}");
    assert!(err.contains("no entry points"), "err: {err}");

    // Parse errors carry the file name and the parse stage.
    let err = parse_entry_points("broken.wgsl", "@vertex fn vs_main( ->").unwrap_err();
    assert!(err.contains("broken.wgsl"), "err: {err}");
    assert!(err.contains("parse"), "err: {err}");
}

#[test]
fn canonical_shaders_expose_parsed_entry_points() {
    use gwe_rhi::ShaderStage;
    let r = ShaderResolver::new(None, &ShaderFileOptions::default()).unwrap();
    let files = [
        ("scene.wgsl", true, VARS_SHADOW_1),
        ("scene.wgsl", false, VARS_SHADOW_1),
        ("world.wgsl", true, VARS_SHADOW_2),
        ("skinned_batch.wgsl", true, VARS_SHADOW_2),
        ("shadow_alpha_skinned_batch.wgsl", false, VARS_NONE),
        ("sky.wgsl", true, VARS_SKY),
        ("quad.wgsl", false, VARS_NONE),
        ("ui.wgsl", false, VARS_NONE),
        ("water_high.wgsl", true, VARS_NONE),
        ("water_depth_copy.wgsl", false, VARS_NONE),
        ("lighting.wgsl", true, VARS_SHADOW_1),
    ];
    for (file, hdr, vars) in files {
        let src = r.load(file, hdr, vars).unwrap_or_else(|e| panic!("{file}: {e}"));
        let eps = parse_entry_points(file, &src).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert!(!eps.is_empty(), "{file}: no entry points");
        assert!(
            eps.iter().any(|ep| ep.stage == ShaderStage::Vertex)
                && eps.iter().any(|ep| ep.stage == ShaderStage::Fragment),
            "{file}: expected vertex and fragment entry points, got {eps:?}"
        );
        assert!(
            eps.iter().all(|ep| ep.workgroup_size == [1, 1, 1]),
            "{file}: graphics entry points must keep [1, 1, 1], got {eps:?}"
        );
    }
    // The renderer refers to these entry point names; they must exist in the
    // parsed module (not guessed by string search).
    let src = r.load("scene.wgsl", true, VARS_SHADOW_1).unwrap();
    let names: Vec<String> = parse_entry_points("scene.wgsl", &src)
        .unwrap()
        .into_iter()
        .map(|ep| ep.name)
        .collect();
    assert!(names.contains(&"vs_main".to_string()), "{names:?}");
    assert!(names.contains(&"fs_main".to_string()), "{names:?}");
}

/// S2: an include is resolved next to the including file first; only when no
/// sibling exists does the resolver fall back to its search directories (the
/// `--shader-dir` / game shader directory / repository order).
#[test]
fn include_next_to_parent_wins_over_search_directories() {
    let dir = temp_dir("parent-priority");
    write(&dir, "main.wgsl", "#include \"sub/mid.wgsl\"\n#include \"root_only.wgsl\"\n");
    write(&dir, "sub/mid.wgsl", "#include \"leaf.wgsl\"\n");
    write(&dir, "sub/leaf.wgsl", "// near-parent leaf\n");
    write(&dir, "leaf.wgsl", "// search-dir leaf\n");
    write(&dir, "root_only.wgsl", "// root-only include\n");
    let r = resolver_with(&dir);
    let out = r.load("main.wgsl", false, &[]).unwrap();
    assert!(out.contains("near-parent leaf"), "{out}");
    assert!(!out.contains("search-dir leaf"), "{out}");
    assert!(out.contains("root-only include"), "{out}");
    // A root-level file includes `leaf.wgsl` from its own directory (the
    // parent and the first search directory are the same here).
    write(&dir, "top.wgsl", "#include \"leaf.wgsl\"\n");
    let out = r.load("top.wgsl", false, &[]).unwrap();
    assert!(out.contains("search-dir leaf"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// S2: cycles are detected on the canonical path, so a loop through a
/// subdirectory and `..` is reported with the include chain.
#[test]
fn include_cycle_across_directories_reports_chain() {
    let dir = temp_dir("cycle-dirs");
    write(&dir, "a.wgsl", "#include \"sub/b.wgsl\"\n");
    write(&dir, "sub/b.wgsl", "#include \"../a.wgsl\"\n");
    let r = resolver_with(&dir);
    let err = r.load("a.wgsl", false, &[]).unwrap_err();
    assert!(err.contains("include cycle"), "err: {err}");
    assert!(err.contains("a.wgsl"), "err: {err}");
    assert!(err.contains("b.wgsl"), "err: {err}");
    assert!(err.contains("->"), "err: {err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// S2: a diamond include tree (every level includes the next one twice)
/// stops at [`MAX_INCLUDE_VISITS`] instead of expanding 131 071 visits.
#[test]
fn repeated_include_tree_hits_the_visit_limit() {
    let dir = temp_dir("visit-limit");
    for i in 0..MAX_INCLUDE_DEPTH {
        write(
            &dir,
            &format!("d{i}.wgsl"),
            &format!(
                "#include \"d{}.wgsl\"\n#include \"d{}.wgsl\"\n",
                i + 1,
                i + 1
            ),
        );
    }
    write(&dir, &format!("d{MAX_INCLUDE_DEPTH}.wgsl"), "leaf\n");
    let r = resolver_with(&dir);
    let err = r.load("d0.wgsl", false, &[]).unwrap_err();
    assert!(
        err.contains(&format!("limit of {MAX_INCLUDE_VISITS}")),
        "err: {err}"
    );
    assert!(err.contains("file reads"), "err: {err}");
    assert!(err.contains("chain:"), "err: {err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// S2: repeated includes of a large file stop at [`MAX_SOURCE_BYTES`] before
/// reading more than the budget.
#[test]
fn include_tree_hits_the_source_byte_limit() {
    let dir = temp_dir("byte-limit");
    // 31 visits (well below the visit limit) of a 512 KiB leaf = 8 MiB read.
    for i in 0..4 {
        write(
            &dir,
            &format!("b{i}.wgsl"),
            &format!("#include \"b{}.wgsl\"\n#include \"b{}.wgsl\"\n", i + 1, i + 1),
        );
    }
    let leaf = "// x".repeat(128 * 1024) + "\n";
    assert!(leaf.len() as u64 <= MAX_SOURCE_BYTES);
    write(&dir, "b4.wgsl", &leaf);
    let r = resolver_with(&dir);
    let err = r.load("b0.wgsl", false, &[]).unwrap_err();
    assert!(
        err.contains(&format!("limit of {MAX_SOURCE_BYTES} source bytes")),
        "err: {err}"
    );
    assert!(err.contains("chain:"), "err: {err}");
    let _ = std::fs::remove_dir_all(&dir);
}
