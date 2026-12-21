# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

Arke is a GPU-rendered (GPUI) file explorer for Windows written in Rust, with a Linux port in progress. The toolchain is pinned in `rust-toolchain.toml` (Rust 1.100.0, edition 2024). `CONTRIBUTING.md` and `docs/architecture.md` / `docs/design.md` are the authoritative rules; this file summarizes what needs several files to see.

## Commands

```bash
cargo arke                      # run the app (alias for `run --bin arke`)
cargo lint                      # clippy --workspace --all-targets -- -D warnings
cargo fmt --all
cargo nextest run --workspace   # tests (GPUI UI tests run headless); needs cargo-nextest
cargo nextest run -p arke-core <name_filter>   # one crate / one test
typos                           # spelling (CI); also `cargo shear` for unused deps
cargo xtask <...>               # release tooling (changesets, version, i18n, build, gpui-patches)
```

- CI runs: typos, `cargo fmt --check`, `cargo shear`, clippy (`--locked`), nextest (`--profile ci`), `cargo deny`, and coverage with `--fail-under-lines 68`. The portable crates and the app are also built on Linux.
- Commit messages are Conventional Commits (`fix(dnd): keep selection after drop`, subject < 72 chars); enable the check with `git config core.hooksPath .githooks`.
- User-visible changes get a changeset: `cargo xtask change <patch|minor|major> "text" --zh-TW "..." --zh-CN "..."` (files in `.changeset/`). Pull requests from outside are not accepted (see CONTRIBUTING).
- `.cargo/config.toml` links the CRT statically on MSVC and refuses crate versions published < 7 days ago.

## Architecture

Workspace crates; dependencies only point down this list (Cargo enforces it):

`arke-formats`, `arke-lang`, `arke-notes`, `arke-video` (independent) → `arke-core` (directory model, sorting, filtering, index, archives) → `arke-remote` (SFTP/WebDAV/FTP/phones behind the `Fs` trait) → `arke-ui` (design system, GPUI widgets) → `arke-platform` (OS calls behind neutral types) → `arke-app` (library `arke_app`; `main.rs` just calls `arke_app::run`). `arke-indexd` is the optional search service (NTFS MFT/USN on Windows, fanotify on Linux); `arke-video-host` is a separate Linux process (GStreamer). `tools/xtask` is the release/i18n tooling. `third_party/` holds patched GPUI copies; change them only via patch files (`cargo xtask gpui-patches export`, then `check`).

Key structural points:

- **Only `arke-app` and `arke-ui` may depend on GPUI.** All OS calls live in `arke-platform` (one module per system); it never depends on app or GPUI. The app reaches it through `crates/app/src/platform.rs`: the `Shell` trait (faked in tests, real impl `SystemShell`), `platform::sys` functions, and facades. Non-Windows builds use stand-ins from `platform/unported.rs`. Windows-only code is `#[cfg(windows)]`; shared code must not name the `windows` crate (enforced by `crates/app/src/tests/source_checks.rs`).
- **A `PathBuf` isn't always a disk path**: it can be `sftp://...` or `archive://...!/...`. Ask `arke_core::site` (`off_disk`, `site_of`) before handing a path to the OS, index or another program.
- **UI components** come from `arke_ui::components` (Button, Dialog, Dropdown, ...); add a variant there instead of a local copy. Colors/sizes come from the theme tokens, never opacity for states. Design rules: `docs/design.md`.
- **`render` only draws**: no system calls or file writes, no per-frame state copies; compare revision counters. Nothing slow on the UI thread; use background threads (`arke_platform::spawn_thread`).
- Shared helpers to reuse: `arke_core::wide`, `arke_platform::paths` (the only way to locate `%APPDATA%\Arke` / XDG folders).
- UI text lives in `crates/app/locales/*.yml`, `crates/core/locales/core.yml`, `crates/remote/locales/remote.yml`, with every key in every shipped language. Languages are defined once in `crates/lang/src/lib.rs`; add one with `cargo xtask i18n add`, verify with `cargo xtask i18n check`.
- Registry writes only through `arke_core::folder_handler`, opt-in, under HKCU. Anything left on the system must also be undone by `crates/app/src/uninstall.rs`. Third-party shell extensions run in a separate `--shell-host` process.

## Code rules (enforced by lints/source checks)

- `clippy::pedantic` is on; `todo!`, `dbg!`, `println!`/`eprintln!`, `mod.rs` files, and `#[path]` fail the build. Use `#[expect(..., reason = "...")]`, not `#[allow]`.
- Every `unsafe` block holds one operation and has a `// SAFETY:` comment.
- Use `parking_lot` locks, not `std::sync::{Mutex,RwLock,Condvar}`.
- Tests must not touch real user files or the real registry: use `FakeFs`, the in-memory registry, or `tempfile::tempdir()`.
- Code, comments, logs and tests are in English; comments explain why, not what. Never log passwords or file contents.
