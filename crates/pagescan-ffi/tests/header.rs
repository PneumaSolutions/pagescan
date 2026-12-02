//! The committed C header (`include/pagescan.h`, which is what ships) must be
//! the one build.rs generates. After changing the C API, refresh it with:
//!
//!     PAGESCAN_UPDATE_HEADER=1 cargo test -p pagescan-ffi --test header
use std::{fs, path::PathBuf};

#[test]
fn the_committed_header_is_up_to_date() {
    let generated =
        fs::read_to_string(env!("PAGESCAN_GENERATED_HEADER")).expect("generated header");
    let committed_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("include/pagescan.h");
    if std::env::var_os("PAGESCAN_UPDATE_HEADER").is_some() {
        fs::create_dir_all(committed_path.parent().expect("parent")).expect("create include/");
        fs::write(&committed_path, &generated).expect("write the header");
        return;
    }
    let committed = fs::read_to_string(&committed_path).unwrap_or_default();
    // A Windows checkout may have turned line endings into CRLF.
    let normal = |text: &str| text.replace("\r\n", "\n");
    assert!(
        normal(&committed) == normal(&generated),
        "include/pagescan.h is out of date. Run: PAGESCAN_UPDATE_HEADER=1 cargo test -p pagescan-ffi --test header"
    );
}
