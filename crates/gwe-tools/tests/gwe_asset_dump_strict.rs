//! CLI integration tests for the strict mode of `gwe-asset-dump`
//! (plan 81, V1 + V2 report skeleton): diagnostics are counted per
//! resource/stage/nested id/code, `--samples` is display-only, exit codes are
//! 0 / 1 / 2, baseline exceptions match on profile+stage+code+resource.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_gwe-asset-dump")
}

struct Root {
    dir: PathBuf,
    gamedata: PathBuf,
}

/// Minimal healthy asset root: one LTX config and one empty `levels/factory/level`
/// (an empty chunk stream parses, has no warnings and pulls in no materials).
fn temp_root(tag: &str) -> Root {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gwe_asset_strict_{}_{}_{}",
        tag,
        std::process::id(),
        seq
    ));
    let _ = fs::remove_dir_all(&dir);
    let gamedata = dir.join("gamedata");
    fs::create_dir_all(gamedata.join("configs")).unwrap();
    fs::create_dir_all(gamedata.join("levels/factory")).unwrap();
    fs::write(gamedata.join("configs/game.ltx"), "[test]\nkey = value\n").unwrap();
    fs::write(gamedata.join("levels/factory/level"), b"").unwrap();
    Root { dir, gamedata }
}

fn write_mesh(root: &Root, name: &str, bytes: &[u8]) {
    fs::create_dir_all(root.gamedata.join("meshes")).unwrap();
    fs::write(root.gamedata.join("meshes").join(name), bytes).unwrap();
}

fn run(args: &[&str]) -> Output {
    Command::new(bin())
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(args)
        .output()
        .expect("gwe-asset-dump binary runs")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn count_matches(haystack: &str, needle: &str) -> usize {
    haystack.matches(needle).count()
}

/// Read `"<key>": <number>` from the flat JSON report.
fn json_usize(json: &str, key: &str) -> usize {
    let needle = format!("\"{key}\":");
    let start = json
        .find(&needle)
        .unwrap_or_else(|| panic!("key '{key}' not found in report:\n{json}"))
        + needle.len();
    let digits: String = json[start..]
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits
        .parse()
        .unwrap_or_else(|_| panic!("key '{key}' is not a number in report:\n{json}"))
}

fn json_string(json: &str, key: &str) -> String {
    let needle = format!("\"{key}\":");
    let start = json
        .find(&needle)
        .unwrap_or_else(|| panic!("key '{key}' not found in report:\n{json}"))
        + needle.len();
    let rest = json[start..].trim_start();
    let rest = rest
        .strip_prefix('"')
        .unwrap_or_else(|| panic!("key '{key}' is not a string in report:\n{json}"));
    rest.split('"').next().unwrap_or_default().to_owned()
}

/// The `"diagnostics": [ ... ]` block of the JSON report (unique diagnostics).
fn diagnostics_block(json: &str) -> &str {
    let start = json.find("\"diagnostics\":[").expect("diagnostics array");
    let rest = &json[start..];
    let end = rest.find("\n  ]").expect("end of diagnostics array");
    &rest[..end]
}

fn damaged_bytes() -> [u8; 3] {
    [0xDE, 0xAD, 0xBE]
}

/// Minimal healthy OGF: a single `OGF_HEADER` chunk (44 bytes, format v4) and
/// no geometry chunks, so the strict scan sees a fully parsed model.
fn healthy_ogf() -> Vec<u8> {
    let mut payload = Vec::new();
    payload.push(4u8); // OGF_FORMAT_VERSION
    payload.push(1u8); // vtype
    payload.extend_from_slice(&0u16.to_le_bytes()); // shader_id
    for _ in 0..10 {
        payload.extend_from_slice(&0f32.to_bits().to_le_bytes()); // bbox_min, bbox_max, bsphere
    }
    let mut out = Vec::new();
    out.extend_from_slice(&1u32.to_le_bytes()); // OGF_HEADER
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

/// An OMF with one compressed motion chunk: the file parses (`Ok`) and the
/// motion carries a `walk_error`.
fn omf_with_walk_error() -> Vec<u8> {
    let mut motions = Vec::new();
    // inner chunk 0: motion count = 1
    motions.extend_from_slice(&0u32.to_le_bytes());
    motions.extend_from_slice(&4u32.to_le_bytes());
    motions.extend_from_slice(&1u32.to_le_bytes());
    // inner chunk 1: compressed motion payload (CFS_CompressMark)
    motions.extend_from_slice(&0x8000_0001u32.to_le_bytes());
    motions.extend_from_slice(&0u32.to_le_bytes());
    let mut out = Vec::new();
    out.extend_from_slice(&14u32.to_le_bytes()); // OGF_S_MOTIONS
    out.extend_from_slice(&(motions.len() as u32).to_le_bytes());
    out.extend_from_slice(&motions);
    out
}

#[test]
fn nine_damaged_objects_counted_once_regardless_of_samples() {
    let root = temp_root("nine");
    for i in 0..9 {
        write_mesh(&root, &format!("bad_{i}.ogf"), &damaged_bytes());
    }
    let root_arg = root.dir.to_str().unwrap();
    let mut blocks = Vec::new();
    for (samples, expected_examples) in [("0", 0), ("1", 1), ("5", 5), ("all", 9)] {
        let out = run(&["--strict", "--root", root_arg, "--json", "--samples", samples]);
        assert_eq!(
            out.status.code(),
            Some(1),
            "samples={samples}: {}",
            stderr(&out)
        );
        let json = stdout(&out);
        assert_eq!(json_usize(&json, "diagnostics_unique"), 9, "{json}");
        assert_eq!(json_usize(&json, "errors"), 9, "{json}");
        assert_eq!(json_usize(&json, "warnings"), 0, "{json}");
        assert_eq!(json_usize(&json, "new_errors"), 9, "{json}");
        assert_eq!(json_usize(&json, "occurrences"), 9, "{json}");
        assert_eq!(json_usize(&json, "examples"), expected_examples, "{json}");
        assert_eq!(json_usize(&json, "exit_code"), 1, "{json}");
        assert_eq!(
            count_matches(&json, "\"code\":\"ogf.parse_error\""),
            9,
            "{json}"
        );
        assert_eq!(json_string(&json, "verdict"), "fail");
        blocks.push(diagnostics_block(&json).to_string());
    }
    // --samples only changes the display: the unique diagnostic list is identical.
    assert!(blocks.windows(2).all(|w| w[0] == w[1]));

    // Text mode: `--samples 0` prints no examples but the same counts.
    let none = run(&["--strict", "--root", root_arg, "--samples", "0"]);
    assert_eq!(none.status.code(), Some(1));
    let text = stdout(&none);
    assert!(text.contains("diagnostics: unique=9 errors=9"), "{text}");
    assert!(text.contains("examples: 0 of 9"), "{text}");
    assert!(!text.contains("[error]"), "{text}");
    assert!(text.contains("verdict: FAIL"), "{text}");

    // `--samples all` prints every unique diagnostic.
    let all = run(&["--strict", "--root", root_arg, "--samples", "all"]);
    let text = stdout(&all);
    assert!(text.contains("examples: 9 of 9"), "{text}");
    assert_eq!(count_matches(&text, "[error]"), 9, "{text}");
}

#[test]
fn healthy_root_passes_and_report_has_manifest_and_stage_table() {
    let root = temp_root("ok");
    let root_arg = root.dir.to_str().unwrap();
    let out = run(&["--strict", "--root", root_arg, "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let json = stdout(&out);

    assert!(json.contains("\"schema\":\"gwe-asset-check/1\""), "{json}");
    assert!(json.contains("\"profile\":\"gw-default\""), "{json}");
    assert!(json.contains("\"run_id\":\""), "{json}");
    assert!(
        json.contains("\"required_stages\":[\"level:parsed\",\"ogf:parsed\",\"dds:parsed\"]"),
        "{json}"
    );
    assert!(json.contains("\"stage_table\":["), "{json}");
    for status in [
        "passed",
        "partial",
        "replaced",
        "unsupported",
        "skipped_limit",
        "absent_profile",
        "not_checked",
        "failed",
    ] {
        assert!(
            json.contains(&format!("\"{status}\":")),
            "status '{status}' missing from the stage table:\n{json}"
        );
    }
    assert_eq!(json_usize(&json, "diagnostics_unique"), 0, "{json}");
    assert_eq!(json_usize(&json, "new_errors"), 0, "{json}");
    assert_eq!(json_usize(&json, "exit_code"), 0, "{json}");
    assert_eq!(json_string(&json, "verdict"), "pass");
    // The canonical report carries no local absolute paths.
    assert!(!json.contains(root_arg), "{json}");
    assert!(!json.contains("gwe_asset_strict_"), "{json}");

    // The same content yields the same run id.
    let again = run(&["--strict", "--root", root_arg, "--json"]);
    assert_eq!(json_string(&json, "run_id"), json_string(&stdout(&again), "run_id"));
}

#[test]
fn delivery_tracks_content_and_does_not_overwrite_an_existing_file() {
    let root = temp_root("delivery");
    let path = root.dir.join("gamedata/meshes/sample.ogf");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut bytes = healthy_ogf();
    fs::write(&path, &bytes).unwrap();
    let scan = |name: &str| {
        let file = root.dir.join(name);
        let out = run(&["--strict","--root",root.dir.to_str().unwrap(),"--json","--manifest",file.to_str().unwrap()]);
        let data = fs::read_to_string(file).unwrap();
        assert_eq!(json_string(&stdout(&out),"run_id"), json_string(&data,"run_id"));
        assert!(data.contains("meshes/sample.ogf"));
        assert!(!data.contains(root.dir.to_str().unwrap()));
        data
    };
    let first = scan("first.json");
    assert_eq!(first, scan("second.json"));
    bytes[10] = 2;
    fs::write(&path, &bytes).unwrap();
    assert_ne!(json_string(&first,"run_id"),json_string(&scan("third.json"),"run_id"));
    let out = run(&["--strict","--root",root.dir.to_str().unwrap(),"--manifest",path.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn success_is_not_decided_by_a_five_failure_threshold() {
    let root = temp_root("threshold");
    for i in 0..9 {
        write_mesh(&root, &format!("bad_{i}.ogf"), &damaged_bytes());
    }
    let root_arg = root.dir.to_str().unwrap();

    // The informational dump keeps its old exit code but shows all nine failures.
    let info = run(&["--root", root_arg, "--samples", "0"]);
    assert_eq!(info.status.code(), Some(0), "{}", stderr(&info));
    let text = stdout(&info);
    assert!(text.contains("failed=9"), "{text}");
    // Its error list is a capped sample (only the first five are listed).
    assert!(count_matches(&text, "bad_") < 9, "{text}");

    // The strict mode refuses: `failed <= 5` is no longer a success criterion.
    let strict = run(&["--strict", "--root", root_arg, "--json"]);
    assert_eq!(strict.status.code(), Some(1), "{}", stderr(&strict));
    assert_eq!(json_usize(&stdout(&strict), "new_errors"), 9);
}

#[test]
fn exit_code_2_for_arguments_missing_root_and_missing_level() {
    let root = temp_root("args");
    let root_arg = root.dir.to_str().unwrap();

    // bad arguments
    for args in [
        vec!["--strict"],
        vec!["--strict", "--root"],
        vec!["--strict", "--root", root_arg, "--bogus"],
        vec!["--strict", "--root", root_arg, "--samples", "x"],
        vec!["--strict", "--root", root_arg, "--require", "ogf"],
        vec!["--strict", "--root", root_arg, "--require", "nope:parsed"],
        vec!["--strict", "--root", root_arg, "--require", "ogf:nope"],
    ] {
        let out = run(&args);
        assert_eq!(out.status.code(), Some(2), "args={args:?}: {}", stderr(&out));
        assert!(stderr(&out).starts_with("error:"), "{}", stderr(&out));
    }

    // unavailable root
    let missing = root.dir.join("no_such_root");
    let out = run(&["--strict", "--root", missing.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("cannot open asset root"), "{}", stderr(&out));

    // help is still a success
    let help = run(&["--strict", "--help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(stdout(&help).contains("--strict"));

    // a level that does not exist is a refusal (exit 1), not bad arguments
    let out = run(&["--strict", "--root", root_arg, "--level", "nosuch", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let json = stdout(&out);
    assert!(json.contains("\"code\":\"level.not_found\""), "{json}");
}

#[test]
fn omf_with_walk_error_is_an_error_not_ok() {
    let root = temp_root("omf");
    fs::create_dir_all(root.gamedata.join("meshes")).unwrap();
    fs::write(root.gamedata.join("meshes/anim.omf"), omf_with_walk_error()).unwrap();
    let root_arg = root.dir.to_str().unwrap();

    let out = run(&["--strict", "--root", root_arg, "--json", "--samples", "all"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let json = stdout(&out);
    assert_eq!(json_usize(&json, "diagnostics_unique"), 1, "{json}");
    assert_eq!(json_usize(&json, "new_errors"), 1, "{json}");
    assert!(json.contains("\"code\":\"omf.motion_walk_error\""), "{json}");
    assert!(json.contains("\"resource\":\"meshes/anim.omf\""), "{json}");
    assert!(json.contains("\"nested\":\"motion[0]\""), "{json}");
    assert!(json.contains("\"severity\":\"error\""), "{json}");
    // The stage outcome is `failed`, the resource is not counted as ok.
    assert!(
        json.contains("\"kind\":\"omf\",\"stage\":\"parsed\",\"counts\":{\"passed\":0,\"partial\":0,\"replaced\":0,\"unsupported\":0,\"skipped_limit\":0,\"absent_profile\":0,\"not_checked\":0,\"failed\":1}"),
        "{json}"
    );
}

#[test]
fn baseline_excuses_a_known_refusal_and_detects_a_swapped_file() {
    let root = temp_root("baseline");
    write_mesh(&root, "bad_0.ogf", &damaged_bytes());
    let root_arg = root.dir.to_str().unwrap();
    let baseline = root.dir.join("baseline.tsv");
    fs::write(
        &baseline,
        "# gwe-asset-dump baseline v1\ngw-default\tparsed\togf.parse_error\tmeshes/bad_0.ogf\towner: 81A-2, remove after A1\n",
    )
    .unwrap();
    let baseline_arg = baseline.to_str().unwrap();

    // The known refusal is excused: profile conditions hold.
    let out = run(&[
        "--strict", "--root", root_arg, "--json", "--baseline", baseline_arg,
    ]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let json = stdout(&out);
    assert_eq!(json_usize(&json, "diagnostics_unique"), 1, "{json}");
    assert_eq!(json_usize(&json, "excused"), 1, "{json}");
    assert_eq!(json_usize(&json, "new_errors"), 0, "{json}");
    assert_eq!(json_usize(&json, "matched"), 1, "{json}");
    assert_eq!(json_string(&json, "verdict"), "pass");
    assert!(json.contains("\"excused\":true"), "{json}");
    assert!(!json.contains(baseline_arg), "{json}");

    // Same refusal count, but in another file: the swap is detected.
    // bad_0 stays healthy on disk so the baseline resource still exists.
    write_mesh(&root, "bad_0.ogf", &healthy_ogf());
    write_mesh(&root, "bad_1.ogf", &damaged_bytes());
    let out = run(&[
        "--strict", "--root", root_arg, "--json", "--baseline", baseline_arg,
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let json = stdout(&out);
    assert_eq!(json_usize(&json, "matched"), 0, "{json}");
    assert_eq!(json_usize(&json, "new_errors"), 1, "{json}");
    assert!(json.contains("\"resource\":\"meshes/bad_1.ogf\""), "{json}");
    // The vanished exception is recorded too (as a warning, not an error).
    assert!(json.contains("\"code\":\"baseline.stale_entry\""), "{json}");
    assert_eq!(json_usize(&json, "stale"), 1, "{json}");
    assert!(json.contains("\"severity\":\"warning\""), "{json}");
    assert_eq!(json_string(&json, "verdict"), "fail");
}

#[test]
fn disappeared_baseline_resource_or_bad_baseline_gives_exit_2() {
    let root = temp_root("gone");
    let root_arg = root.dir.to_str().unwrap();
    let baseline = root.dir.join("gone.tsv");
    fs::write(
        &baseline,
        "gw-default\tparsed\togf.parse_error\tmeshes/gone.ogf\n",
    )
    .unwrap();
    let out = run(&[
        "--strict",
        "--root",
        root_arg,
        "--json",
        "--baseline",
        baseline.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    let json = stdout(&out);
    assert_eq!(json_string(&json, "verdict"), "incomplete");
    assert_eq!(json_usize(&json, "exit_code"), 2, "{json}");
    assert!(json.contains("\"code\":\"survey.missing_resource\""), "{json}");
    assert!(json.contains("\"resource\":\"meshes/gone.ogf\""), "{json}");

    // A malformed baseline is bad arguments, not a verdict.
    let bad = root.dir.join("bad.tsv");
    fs::write(&bad, "gw-default\tbogus\tcode\tresource\n").unwrap();
    let out = run(&[
        "--strict",
        "--root",
        root_arg,
        "--baseline",
        bad.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("unknown stage"), "{}", stderr(&out));

    // An unreadable baseline file is exit 2 as well.
    let out = run(&[
        "--strict",
        "--root",
        root_arg,
        "--baseline",
        root.dir.join("nope.tsv").to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
}
