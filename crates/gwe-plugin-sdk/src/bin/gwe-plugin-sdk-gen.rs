//! Generator binary: writes the canonical `include/gwe_plugin_api.h` from the
//! Rust ABI definitions (`crates/gwe-plugin-sdk/src/abi.rs`).
//!
//! Usage: `cargo run -p gwe-plugin-sdk --bin gwe-plugin-sdk-gen`

use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let path = manifest_dir.join("include").join("gwe_plugin_api.h");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create include directory");
    }
    let header = gwe_plugin_sdk::generate_header();
    fs::write(&path, header).expect("write gwe_plugin_api.h");
    println!("wrote {}", path.display());
}
