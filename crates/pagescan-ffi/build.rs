//! Generates `include/pagescan.h` from the exported functions with cbindgen.
//! The header is committed; CI fails if regenerating it changes anything.
use std::{env, fs, path::PathBuf};

fn main() {
    let dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    // For tests/c_smoke.rs, which must build the library for the same target
    // as the test itself (macOS x86_64 tests run under Rosetta).
    println!(
        "cargo:rustc-env=PAGESCAN_TARGET={}",
        env::var("TARGET").expect("TARGET")
    );
    // So a bundled copy of the dylib loads from the app's own folders.
    if env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "macos") {
        println!("cargo:rustc-link-arg-cdylib=-Wl,-install_name,@rpath/libpagescan.dylib");
    }
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=cbindgen.toml");
    let config = cbindgen::Config::from_file(dir.join("cbindgen.toml")).expect("cbindgen.toml");
    let bindings = cbindgen::Builder::new()
        .with_crate(&dir)
        .with_config(config)
        .generate()
        .expect("cbindgen failed");
    let mut text = Vec::new();
    bindings.write(&mut text);
    let target = dir.join("include").join("pagescan.h");
    // Rewrite only on a change, so builds do not touch the file needlessly.
    if fs::read(&target).ok().as_deref() != Some(&text) {
        fs::create_dir_all(target.parent().expect("parent")).expect("create include/");
        fs::write(&target, &text).expect("write include/pagescan.h");
    }
}
