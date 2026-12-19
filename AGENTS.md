# AGENTS.md

Rust (edition 2024) TreeSize-style disk usage analyzer, built on eframe/egui 0.37. Primary platform
is Windows; Linux and macOS build too. One binary, `heftmap` (`src/main.rs`).

## Layout

- `src/main.rs` — entry point: no arguments or a path opens the GUI (`app::run`); `--report` runs
  headless (`report::run`). Release builds on Windows have no console; `attach_console` attaches to
  the calling terminal.
- `src/app.rs` — egui front end: folder tree table, treemap, file types and largest files. A scan
  runs on a worker thread (`ScanJob`); the UI reads `scan::Progress` while it runs.
- `src/report.rs` — headless mode: scan and print a size-sorted tree (`--depth`, `--top`).
- `src/scan.rs` — `scan(root, progress)`: on Windows tries `mft::scan` first and falls back to a
  parallel rayon directory walk on any error. `Ok(None)` means cancelled.
- `src/listing.rs` — one-directory listing per platform; allocated size comes from the listing
  itself (`FILE_FULL_DIR_INFO` on Windows, `st_blocks` on Unix), never an extra call per file.
- `src/mft.rs` — NTFS fast path (Windows, needs administrator): reads the volume's Master File
  Table directly. Any failure returns `Err` so the caller falls back to the walk.
- `src/tree.rs` — flat, index-based `Tree` (56-byte `Node`, shared name buffer, contiguous child
  slices), built through `TreeBuilder`.
- `src/treemap.rs` — squarified treemap layout and painting.
- `src/elevation.rs` — Windows elevation detection, elevated relaunch, backup privilege.
- `src/format.rs` — size, count, date formatting (1 KB = 1024 bytes).
- `assets/icon.png` (window icon), `assets/icon.ico` (embedded in the `.exe` by `build.rs` with
  `winresource`), both generated from `assets/logo.png`.
- Installer: `[package.metadata.packager]` in `Cargo.toml`; `cargo packager --release` writes a
  per-user NSIS setup to `target/installer`.

## Conventions

- Never block the UI thread on scanning or on the file system.
- MFT and on-disk data are untrusted: use checked or saturating arithmetic and return an error
  (triggering the fallback) instead of panicking on malformed input.
- Sizes from an MFT scan must match a directory scan (see the ignored test below).
- `unsafe` Win32 calls use `windows-sys` and carry a `SAFETY:` comment.
- Do not run `cargo fmt`: the code is not formatted with default rustfmt settings. Keep lines at
  most 120 characters and match the surrounding style.

## Checks

```sh
cargo clippy --all-targets -- -D warnings                                  # must be warning-free
cargo clippy --all-targets --target x86_64-unknown-linux-gnu -- -D warnings # non-Windows code paths
cargo test
cargo test -- --ignored   # Windows, elevated terminal: MFT scan matches a directory scan
```

UI changes: run the app and look at the result.

## Git workflow

- Work directly on `master`.
- One commit per fix or feature — never bundle unrelated changes.
- Write clear commit messages describing the fix or feature.
- Run the checks before each commit.

## Documentation

- Update docs with every fix or feature: `README.md` and `CHANGELOG.md` as relevant.
- Docs changes go in the same commit as the code they describe.
