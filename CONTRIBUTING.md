# Contributing to pagescan

Thanks for helping. Bug reports, scanner test results and pull requests are
all welcome.

## Reporting a scanner problem

Open an issue with the "Scanner problem" template and include:

- Your OS and version, and the scanner model and connection (USB or network).
- The exact command you ran and the full JSON output.
- On Windows, the output with `PAGESCAN_DEBUG=1` set (it shows whether
  WIA 2.0 or WIA 1.0 was used).
- Whether the OS's own scanning app (Windows Scan, or Image Capture on
  macOS) can scan from the same scanner.

Reports that a scanner *works* are useful too. They go into the tested
hardware list.

## Development

Requirements: Rust 1.88 or newer (stable).

```
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The platform backends only compile on their own OS. To type-check them from
another machine, install the targets and check:

```
rustup target add x86_64-pc-windows-msvc aarch64-apple-darwin x86_64-apple-darwin
cargo clippy --all-targets --target x86_64-pc-windows-msvc -- -D warnings
cargo clippy --all-targets --target aarch64-apple-darwin -- -D warnings
```

CI runs build, tests, clippy and rustfmt on Windows and macOS for every pull
request.

Layout is described in [docs/architecture.md](docs/architecture.md). In short:
shared code goes in `src/common`, Windows code in `src/windows`, macOS code
in `src/macos`, and the CLI in `src/main.rs`.

## Guidelines

- **The JSON protocol is a contract.** Other programs parse it. Adding a
  field is fine; renaming, removing or retyping one is a breaking change.
  Any change must update [docs/protocol.md](docs/protocol.md) and the
  changelog.
- Error messages are read aloud by screen readers: write short, complete,
  plain sentences that tell the user what to do.
- No silent fallbacks for scan settings. If a scanner cannot do what was
  asked, say so.
- Keep dependencies few. New dependencies need a good reason and a
  permissive license (see `about.toml`).
- Update `CHANGELOG.md` under "Unreleased".
- If you change dependencies, regenerate the license file:
  `cargo install cargo-about --features cli`, then
  `cargo about generate about.hbs -o THIRD-PARTY-LICENSES.html`.

By contributing, you agree that your contributions are licensed under the
MIT License, and you agree to follow the [Code of Conduct](CODE_OF_CONDUCT.md).
