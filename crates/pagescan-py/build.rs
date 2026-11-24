// The `extension-module` feature skips linking libpython, which leaves plain
// `cargo build` and `cargo test` unable to link on macOS. This restores the
// missing linker flag so they work without going through maturin.
fn main() {
    pyo3_build_config::add_extension_module_link_args();
}
