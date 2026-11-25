//! Generates the C header from the exported functions with cbindgen, into
//! `OUT_DIR` (the source tree is never written to). The committed copy,
//! `include/pagescan.h`, is what gets shipped; `tests/header.rs` fails when
//! it differs from what this script generates.
use std::{env, fs, path::PathBuf};

fn main() {
    let dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    // For tests/c_smoke.rs, which must build the library for the same target
    // as the test itself (macOS x86_64 tests run under Rosetta).
    println!(
        "cargo:rustc-env=PAGESCAN_TARGET={}",
        env::var("TARGET").expect("TARGET")
    );
    // So a bundled copy of the dylib loads from the app's own folders.
    if target_os == "macos" {
        println!("cargo:rustc-link-arg-cdylib=-Wl,-install_name,@rpath/libpagescan.dylib");
    }
    // Programs linked against the library record this name, so a library
    // with a different ABI (a new major version) is not picked up by mistake.
    // 0.x releases may break the ABI, so the SONAME carries the minor too.
    if target_os == "linux" {
        println!("cargo:rustc-link-arg-cdylib=-Wl,-soname,libpagescan.so.0");
    }
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=cbindgen.toml");
    println!("cargo:rerun-if-changed=build.rs");
    let major = env::var("CARGO_PKG_VERSION_MAJOR").expect("major");
    let minor = env::var("CARGO_PKG_VERSION_MINOR").expect("minor");
    let patch = env::var("CARGO_PKG_VERSION_PATCH").expect("patch");
    let version = env::var("CARGO_PKG_VERSION").expect("version");
    let mut config = cbindgen::Config::from_file(dir.join("cbindgen.toml")).expect("cbindgen.toml");
    config.after_includes = Some(format!(
        "\n/* The version of the header. Compare with pagescan_version_number() at run\n * time to catch a header and a library that do not match. */\n\
#define PAGESCAN_VERSION_MAJOR {major}\n\
#define PAGESCAN_VERSION_MINOR {minor}\n\
#define PAGESCAN_VERSION_PATCH {patch}\n\
#define PAGESCAN_VERSION_STRING \"{version}\"\n\
#define PAGESCAN_VERSION_NUMBER (({major}u << 16) | ({minor}u << 8) | {patch}u)"
    ));
    let bindings = cbindgen::Builder::new()
        .with_crate(&dir)
        .with_config(config)
        .generate()
        .expect("cbindgen failed");
    let mut text = Vec::new();
    bindings.write(&mut text);
    fs::write(out.join("pagescan.h"), &text).expect("write pagescan.h");
    println!(
        "cargo:rustc-env=PAGESCAN_GENERATED_HEADER={}",
        out.join("pagescan.h").display()
    );
}
