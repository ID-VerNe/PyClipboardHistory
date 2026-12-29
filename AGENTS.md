# AGENTS.md — `PyClipboardHistory`

Engineering guide for AI coding agents and contributors working in `PyClipboardHistory`.

## Workspace Layout

The active implementation is a pure Rust workspace under `rust/` (edition 2024, `rust-version = "1.85"`; legacy Electron/Python implementations were removed and remain only in git history):

- `rust/Cargo.toml`: workspace manifest (`members = ["core", "app"]`).
- `rust/rustfmt.toml`: Rust formatting configuration (`edition = "2024"`).
- `rust/core/` (`pyclip-core`): GUI-independent core logic (SQLite/FTS5 storage with searchable notes, flat custom clip groups `clip_groups`, lightweight `HistoryEntrySummary` projections, on-demand HTML/RTF rich text columns, retention policy & indexed off-lock pruning, tiered bulk clear; clipboard monitor with text + HTML/RTF rich text / image / `CF_HDROP` files and privacy/app-exclusion filters; image/thumbnail pipeline; pinyin & fuzzy search).
- `rust/app/` (`pyclip-app`): `eframe`/`egui` desktop GUI (history list with scrollable custom group bar, hover preview, in-app clip editor with draft protection, unified settings center, keyboard navigation & focus routing with visible focus rings, WCAG 2.2 AA / Windows High Contrast semantic palette in `theme.rs`, async `IMAGE`/`FILES` restore worker in `restore.rs`, native Win32 OLE full-card drag-and-drop in `drag.rs`, Win32 auto-paste, deferred delete with undo), localized Chinese tray icon/menus, customizable global hotkey (default `Ctrl+Alt+V`), single-instance lock, Windows resource embedding (`build.rs`), and in-app auto-updater (`src/updater/`).
- `rust/scripts/package.ps1`: idempotent local portable packaging script producing `rust/dist/PyClipboardHistory.exe` with static CRT and UTC+8 timestamp version (`PYCLIP_RELEASE_VERSION` override).
- `scripts/generate_update_manifest.py` + `scripts/requirements-release.txt` + `installer/PyClipboardHistory.iss` + `installer/autostart.ps1` + `.github/workflows/release.yml`: push to `master` computes a UTC+8 timestamp version (`yyyy.MMdd.HHmmss`, tag `v<version>`), runs fmt/clippy/test, builds static-CRT exe + per-user Inno Setup installer (`*-setup.exe`, `PrivilegesRequired=lowest`, registers default-on `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` autostart) + portable zip, installs hash-pinned Python signing dependencies (`--require-hashes --only-binary=:all:`), signs `SHA256SUMS` / `update.json` with secret `UPDATE_SIGNING_KEY`, attests build provenance, and publishes a GitHub Release.

## Toolchain & Platform Requirements

- **OS**: Windows 10/11 (authoritative target; CI runs on `windows-latest`). Non-Windows platforms only have compile stubs (`rust/app/src/system/stub.rs`, no-op OLE drag in `rust/app/src/drag.rs`, and fallback clipboard reader) and cannot verify Windows-specific `cfg(windows)` dependencies or runtime behavior.
- **Rust**: Stable MSVC toolchain, **Rust 1.85+** (`rust-version = "1.85"`, Rust `edition = "2024"`).
- **Components**: `rustfmt` and `clippy` must be installed (`rustup component add rustfmt clippy`).

## Key Invariants

1. **Database compatibility**: Keep `~/.pyclipboard-history/storage/clipboard.db` schema backward-compatible with additive migrations (`ALTER TABLE ADD COLUMN` for `note`, `line_count`, `char_count`, `html_content`, `rtf_content`, `group_id`; additive tables `clip_groups` and `app_settings`) only; never drop existing columns. Store app configuration in the SQLite `app_settings` table (unified settings center) rather than separate config files.
2. **Cross-platform compilation**: Target platform is Windows 10/11, while non-Windows builds must continue to compile cleanly via `system/stub.rs` and platform guards (non-Windows stubs for unsupported OS operations must return explicit errors rather than silent success).
3. **Click, plain-text, drag, and focus semantics**:
   - Single-clicking a history card (and `Shift+Enter`) must remain **copy-to-clipboard + hide only** (never auto-paste). Win32 auto-paste (`Ctrl+V`) is triggered only by keyboard `Enter`, `Ctrl+1..0`, or `Ctrl+Shift+Enter` (plain-text auto-paste). `Ctrl+Alt+C` (and the card plain-text button) copies plain text only without deleting stored rich text.
   - Full-card Win32 OLE drag-and-drop (`rust/app/src/drag.rs`) uses a 6 px threshold (`CARD_DRAG_THRESHOLD_PX`) so light clicks stay copy-only, suppresses auto-hide during drag, and exports `DROPEFFECT_COPY` only (never `DROPEFFECT_MOVE`).
   - When a non-search button/control is focused, `Enter` must activate that focused control rather than hijacking it for list auto-paste; keep visible focus rings and WCAG 2.2 AA / High Contrast palette tests in `rust/app/src/theme.rs` passing.
4. **Never commit secrets or build artifacts**: Do not commit private keys, `rust/target/`, `rust/dist/`, or local SQLite databases.
5. **Update & URL security**: Never bypass Ed25519 manifest signature verification, SHA-256 verification (both on download and right before launching the staged installer), strict release URL validation (`is_allowed_release_url` in `rust/app/src/updater/feed.rs`), or HTTPS-only `open_url` validation (`validate_open_url` in `rust/app/src/platform.rs`). Signature/checksum failures must abort, never fall back to unsigned downloads. The signing context `PyClipboardHistory release ` must stay identical in `rust/app/src/updater/feed.rs` and `scripts/generate_update_manifest.py`; rotating `UPDATE_SIGNING_KEY` requires updating both the GitHub secret and `EMBEDDED_PUBLIC_KEY_B64`.
6. **Documentation & UI language**: Keep `README.md`, `rust/README.md`, Rust doc comments, and user-facing UI/tray copy in Chinese; keep `AGENTS.md` in English.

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
- Releases are published automatically by `.github/workflows/release.yml` on every push to `master` (requires the `UPDATE_SIGNING_KEY` repository secret). Local portable packaging remains available via `pwsh -File rust/scripts/package.ps1` from the repository root and is not part of CI.
- Release assets are `PyClipboardHistory-<version>-setup.exe`, `PyClipboardHistory-<version>-portable-x64.zip`, `SHA256SUMS`, `SHA256SUMS.sig`, and `update.json`; the Inno Setup installer runs as a standard per-user setup (`PrivilegesRequired=lowest`), defaults to registering `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` autostart (removed on uninstall), and the in-app updater downloads the installer, verifies its SHA-256, re-verifies SHA-256 right before launch, spawns it at standard user integrity without `runas` (`/VERYSILENT /SP- /CLOSEAPPLICATIONS /RESTARTAPPLICATIONS /NORESTART`), and exits so the installer replaces files and restarts the app.