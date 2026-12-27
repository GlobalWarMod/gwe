//! Unit / integration and real-level tests for the app save/load pipeline.

use std::path::PathBuf;

use super::now_ms;

mod container;
mod gameplay;
mod q1;
mod q3;
mod real_level;
mod s1b;
mod s2;
mod t1;

const REAL_ROOT: &str = r"D:\Games\GlobalWarRust";

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "gwe-save-app-{tag}-{}-{}",
        std::process::id(),
        now_ms()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Minimal synthetic level root (the identity only hashes the four files).
fn fake_level_root(tag: &str) -> PathBuf {
    let root = temp_root(tag);
    let level_dir = root.join("gamedata").join("levels").join("testlevel");
    std::fs::create_dir_all(&level_dir).unwrap();
    let configs = root.join("gamedata").join("configs");
    std::fs::create_dir_all(&configs).unwrap();
    std::fs::write(level_dir.join("level.geom"), b"geom-v1").unwrap();
    std::fs::write(level_dir.join("level.cform"), b"cform-v1").unwrap();
    std::fs::write(level_dir.join("level.ltx"), b"[level]\nname = testlevel\n").unwrap();
    std::fs::write(configs.join("system.ltx"), b"[system]\n").unwrap();
    root
}

fn real_level_ready(level: &str) -> bool {
    PathBuf::from(REAL_ROOT)
        .join("gamedata")
        .join("levels")
        .join(level)
        .join("level.cform")
        .is_file()
}
