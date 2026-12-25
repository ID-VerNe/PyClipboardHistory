# AGENTS.md — `PyClipboardHistory`

Engineering guide for AI coding agents and contributors working in `PyClipboardHistory`.

## Workspace Layout

The active implementation is a pure Rust workspace under `rust/` (edition 2024, `rust-version = "1.85"`; legacy Electron/Python implementations were removed and remain only in git history):

- `rust/Cargo.toml`: workspace manifest (`members = ["core", "app"]`).
- `rust/rustfmt.toml`: Rust formatting configuration (`edition = "2024"`).
- `rust/core/` (`pyclip-core`): GUI-independent core logic (SQLite/FTS5 storage, clipboard monitor, image/thumbnail pipeline, pinyin & fuzzy search).
- `rust/app/` (`pyclip-app`): `eframe`/`egui` desktop GUI, tray icon, global hotkey (`Ctrl+Alt+V`), single-instance lock, and Windows resource embedding (`build.rs`).
- `rust/scripts/package.ps1`: idempotent portable packaging script producing `rust/dist/PyClipboardHistory.exe` with static CRT.

## Toolchain & Platform Requirements

- **OS**: Windows 10/11 (authoritative target; CI runs on `windows-latest`). Non-Windows platforms only have compile stubs (`rust/app/src/system/stub.rs`) and cannot verify Windows-specific `cfg(windows)` dependencies or runtime behavior.
- **Rust**: Stable MSVC toolchain, **Rust 1.85+** (`rust-version = "1.85"`, Rust `edition = "2024"`).
- **Components**: `rustfmt` and `clippy` must be installed (`rustup component add rustfmt clippy`).

## Key Invariants

1. **Database compatibility**: Keep `~/.pyclipboard-history/storage/clipboard.db` schema backward-compatible with additive migrations (`ALTER TABLE ADD COLUMN`) only; never drop existing columns.
2. **Cross-platform compilation**: Target platform is Windows 10/11, while non-Windows builds must continue to compile cleanly via `system/stub.rs`.
3. **Never commit secrets or build artifacts**: Do not commit private keys, `rust/target/`, `rust/dist/`, or local SQLite databases.

## Pre-Commit Hooks

Enable the native `.githooks/pre-commit` hook once per clone (idempotent; skips without overwriting if `core.hooksPath` already points elsewhere):

```powershell
pwsh -File scripts/enable-hooks.ps1
```

Disable hooks and restore Git's default `.git/hooks` directory:

```powershell
pwsh -File scripts/enable-hooks.ps1 -Disable
```

What `.githooks/pre-commit` checks on staged files:
- Exits cleanly on empty commits (no staged files).
- Verifies Rust formatting on staged `.rs` files against `rust/Cargo.toml` and `rust/rustfmt.toml` (`edition = "2024"`).
- Runs `scripts/check-staged.ps1 -Staged` to block PEM private keys, disallowed build outputs (`.exe`, `.dll`, `.pdb`, `.log`, `rust/target/`, `rust/dist/`), and oversized binary assets (`> 512 KiB`, except the tracked `rust/app/assets/icon.png`).

Emergency bypass: `git commit --no-verify` skips only the local hook for that commit and **must not** be used routinely. Fix reported formatting or `POLICY:` violations before committing.

## Required Local Checks (CI Parity)

Before pushing or opening a pull request, run the exact same checks executed by `.github/workflows/ci.yml` (`Rust Check (Windows)`) from inside the `rust/` directory:

```powershell
cd rust
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

All three commands must exit with status `0`:

1. `cargo fmt --all -- --check` — enforces formatting according to `rust/rustfmt.toml` (`edition = "2024"`). Run `cargo fmt --all` to auto-format if needed.
2. `cargo clippy --workspace --all-targets -- -D warnings` — fails on any compiler or clippy warning across all workspace targets (libraries, binaries, and tests).
3. `cargo test --workspace --locked` — verifies `rust/Cargo.lock` stays in sync with workspace `Cargo.toml` manifests and runs the full workspace test suite.

`cargo build --workspace` is also useful for checking build-script and packaging changes locally.

## Guardrails

- Do not weaken or disable clippy lints, formatting rules in `rust/rustfmt.toml`, or existing unit tests.
- Keep `rust/Cargo.lock` updated whenever dependencies change so `--locked` passes in CI.
- Portable release packaging is manual (`pwsh -File rust/scripts/package.ps1` from the repository root) and is not part of CI.