# GEMINI.md — Fork Context for Automated Sync & Conflict Resolution

This repository (`Dweebl/EternalMonitor`, branch `feat/native-windows-touch`) is a fork of `sidebandstudio/EternalMonitor`.

When resolving merge conflicts from `upstream/main`:

1. **Read `docs/FORK_INVARIANTS.md` first.** Every invariant listed there is mandatory.
2. **Never revert fork updater endpoints** (`host/src/updates.rs`, `host/src/updates/tests.rs`, `ios/EternalMonitor/Core/UpdateChecker.swift`, `ios/EternalMonitor/App/UpdateBanner.swift`) back to `sidebandstudio/EternalMonitor` or `eternalmonitor.dev`.
3. **Keep `host/Cargo.toml`, `proto/Cargo.toml`, and `ios/project.yml` at upstream's exact `X.Y.Z` version.** Fork builds are tracked via `ETERNAL_FORK_BUILD` / `CURRENT_PROJECT_VERSION` and `v{version}-fork.{fork_build}` tags.
4. **Preserve portable-only Windows mode** (`host/src/settings.rs`, `host/src/gui/{mod,page_settings,setup}.rs`, `updater/src/portable.rs`, `scripts/package.ps1`).
5. **Preserve native Windows multi-touch (`PT_TOUCH`) and reserved fork protocol IDs** while cleanly integrating upstream session/GUI changes (e.g., `leave_tablet`, `no_tablet`, `restore_tablet_mode`).
6. **Verify before committing:** run `cargo test -p eternal-wire --locked` and `cargo test -p eternal-updater --locked` (and keep `.github/workflows/fork-build.yml` + `sync-upstream.yml` intact).
