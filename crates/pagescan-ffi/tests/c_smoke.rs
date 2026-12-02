//! Builds `tests/c/smoke.c`, links it against the shared library, and runs
//! it. Unix only (it needs a C compiler named by `$CC`, or `cc`); the
//! Windows DLL is exercised by CI building the same header with MSVC.
#![cfg(unix)]

use std::{path::PathBuf, process::Command};

#[test]
fn c_program_links_the_shared_library_and_passes() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // Cargo does not build a package's cdylib for its integration tests, so
    // build it and ask cargo where it put it.
    let mut build = Command::new(env!("CARGO"));
    build.args([
        "build",
        "--locked",
        "-p",
        "pagescan-ffi",
        "--target",
        env!("PAGESCAN_TARGET"),
        "--message-format=json",
    ]);
    // The test profile is the dev profile unless the run asked for release.
    if cfg!(not(debug_assertions)) {
        build.arg("--release");
    }
    let built = build.output().expect("run cargo");
    assert!(built.status.success(), "cargo build failed");
    let library = String::from_utf8_lossy(&built.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|m| m["reason"] == "compiler-artifact" && m["target"]["name"] == "pagescan")
        .flat_map(|m| m["filenames"].as_array().cloned().unwrap_or_default())
        .filter_map(|f| f.as_str().map(PathBuf::from))
        .find(|f| matches!(f.extension().and_then(|e| e.to_str()), Some("so" | "dylib")))
        .expect("the shared library among cargo's artifacts");
    let profile_dir = library.parent().expect("library folder");

    let out = std::env::temp_dir().join(format!("pagescan-c-smoke-{}", std::process::id()));
    // The Linux library's SONAME is libpagescan.so.0, which is the name the
    // program asks for when it runs, so it needs a file by that name (a
    // release ships one).
    let soname_dir = std::env::temp_dir().join(format!("pagescan-c-soname-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&soname_dir);
    std::fs::create_dir_all(&soname_dir).expect("create the SONAME folder");
    if cfg!(target_os = "linux") {
        std::os::unix::fs::symlink(&library, soname_dir.join("libpagescan.so.0"))
            .expect("link the SONAME");
    }
    let compiler = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    let compiled = Command::new(compiler)
        .args([
            "-std=c99",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-D_POSIX_C_SOURCE=200809L",
        ])
        .arg("-I")
        .arg(manifest.join("include"))
        .arg(manifest.join("tests/c/smoke.c"))
        .arg("-L")
        .arg(profile_dir)
        .arg("-lpagescan")
        .arg(format!("-Wl,-rpath,{}", profile_dir.display()))
        .arg(format!("-Wl,-rpath,{}", soname_dir.display()))
        .arg("-o")
        .arg(&out)
        .status()
        .expect("run the C compiler");
    assert!(compiled.success(), "the C program did not compile");

    let ran = Command::new(&out).status().expect("run the C program");
    let _ = std::fs::remove_file(&out);
    let _ = std::fs::remove_dir_all(&soname_dir);
    assert!(ran.success(), "the C program failed");
}
