use std::env;
use std::path::PathBuf;
use std::process::Command;

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Locate a 64-bit C compiler: `GWE_GCC`, then `gcc` in `PATH`, then the
/// known local MinGW installations (Strawberry Perl, MSYS2).
fn find_c_compiler() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("GWE_GCC") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }
    for name in ["gcc", "cc"] {
        if let Ok(output) = Command::new(name).arg("--version").output() {
            if output.status.success() {
                return Some(PathBuf::from(name));
            }
        }
    }
    for candidate in [
        r"C:\Strawberry\c\bin\gcc.exe",
        r"C:\msys64\ucrt64\bin\gcc.exe",
        r"C:\msys64\mingw64\bin\gcc.exe",
        r"C:\mingw64\bin\gcc.exe",
    ] {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

fn smoke_exe_path() -> PathBuf {
    let name = if cfg!(windows) {
        "gwe_plugin_api_smoke.exe"
    } else {
        "gwe_plugin_api_smoke"
    };
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name)
}

#[test]
fn c_header_compiles_and_static_asserts_pass() {
    let Some(compiler) = find_c_compiler() else {
        eprintln!(
            "SKIPPED: c_header_compiles_and_static_asserts_pass — no C compiler found \
             (set GWE_GCC or install gcc); the C ABI layout was not verified by a C compiler"
        );
        return;
    };
    let dir = manifest_dir();
    let header_dir = dir.join("include");
    let fixture = dir.join("tests").join("c").join("gwe_plugin_api_smoke.c");
    assert!(header_dir.join("gwe_plugin_api.h").is_file());
    assert!(fixture.is_file());
    let exe = smoke_exe_path();
    if let Some(parent) = exe.parent() {
        std::fs::create_dir_all(parent).expect("create target tmp dir");
    }
    let output = Command::new(&compiler)
        .arg("-std=c11")
        .arg("-Wall")
        .arg("-Wextra")
        .arg("-Werror")
        .arg("-I")
        .arg(&header_dir)
        .arg(&fixture)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap_or_else(|err| panic!("failed to run C compiler {}: {err}", compiler.display()));
    if !output.status.success() {
        panic!(
            "C fixture failed to compile with {}:\nstdout:\n{}\nstderr:\n{}",
            compiler.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let run = Command::new(&exe)
        .output()
        .unwrap_or_else(|err| panic!("failed to run C fixture {}: {err}", exe.display()));
    assert!(
        run.status.success(),
        "C fixture exited with {:?}\nstdout:\n{}\nstderr:\n{}",
        run.status.code(),
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        stdout.contains("GWE C ABI SMOKE OK"),
        "unexpected C fixture output: {stdout}"
    );
    assert!(stdout.contains("sizeof(GweEngineApi)=232"));
    assert!(stdout.contains("sizeof(GwePluginDesc)=88"));
    assert!(stdout.contains("sizeof(GweValue)=24"));
    eprintln!(
        "C ABI check passed with {}: {}/tests/c/gwe_plugin_api_smoke.c compiled \
         (C11, -Wall -Wextra -Werror, _Static_assert layout checks) and ran: {}",
        compiler.display(),
        dir.display(),
        stdout.trim()
    );
}

#[test]
fn c_header_is_self_contained_and_has_expected_layout_macros() {
    let header = std::fs::read_to_string(manifest_dir().join("include").join("gwe_plugin_api.h")).unwrap();
    assert!(header.contains("GWE_STATIC_ASSERT"));
    assert!(header.contains("_Static_assert"));
    assert!(header.contains("GWE_API_HAS(api, field)"));
    // Nothing platform-specific besides the export/calling-convention macros.
    assert!(header.contains("#if defined(_WIN32)"));
    assert!(header.contains("__declspec(dllexport)"));
}
