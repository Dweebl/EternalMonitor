# Fork Invariants & Contract (`Dweebl/EternalMonitor`)

This document is the authoritative contract for every fork-owned feature in `Dweebl/EternalMonitor` (branch `feat/native-windows-touch`). Whenever `upstream/main` (`sidebandstudio/EternalMonitor`) is merged into this fork—manually or via AI conflict resolution—every invariant below MUST be preserved and verified.

## 1. Native Windows Multi-Touch (`PT_TOUCH`) & Reserved Wire Protocol IDs
- **Files:**
  - `proto/src/v2/control.rs`
  - `proto/src/v2/mod.rs`
  - `host/src/input/touch_device.rs`
  - `host/src/input/injector.rs`
  - `host/src/input/mod.rs`
  - `host/src/transport/mod.rs`
  - `host/src/transport/session.rs`
  - `ios/EternalMonitor/Input/TouchRelay.swift`
  - `ios/EternalMonitor/Input/TouchRelayView.swift`
  - `ios/EternalMonitor/Network/ControlChannel.swift`
  - `ios/EternalMonitor/Network/WireProtocol.swift`
  - `ios/EternalMonitor/App/ConnectionManager.swift`
  - `ios/EternalMonitor/App/SettingsView.swift`
- **Invariants:**
  - Keep reserved fork protocol IDs and `TouchFrame` encoding/decoding byte-identical between `proto/` and `ios/`.
  - Keep `NativeTouchInjector` and the `PT_TOUCH` state machine wired through `host/src/transport/{mod,session}.rs`.
  - Keep upstream `v0.3.9+` session features (e.g., `leave_tablet`, `no_tablet`, `restore_tablet_mode`) intact alongside fork touch routing.

## 2. Isolated Floating Pill Gesture & `EternalTouch` Identity
- **Files:**
  - `ios/EternalMonitor/App/DisplayView.swift`
  - `.github/workflows/fork-build.yml`
- **Invariants:**
  - Keep the floating pill drag gesture isolated from the underlying canvas touch relay.
  - Package the unsigned IPA as `EternalTouch` (`com.eternal.monitor.touch`).

## 3. Portable-Only Windows Packaging & `.\data\` Isolation
- **Files:**
  - `host/src/settings.rs`
  - `host/src/gui/mod.rs`
  - `host/src/gui/page_settings.rs`
  - `host/src/gui/setup.rs`
  - `scripts/package.ps1`
  - `scripts/uninstall-nonportable.ps1`
- **Invariants:**
  - Single-folder portable mode activates when `portable.txt` or `data/` exists next to `EternalMonitor-host.exe`.
  - In portable mode, all settings, logs, crash dumps, renderer cache, diagnostics, and updates stay inside `.\data\`.
  - Portable mode never writes the Windows `HKCU\...\Run` autostart key.
  - Non-portable `EternalMonitor-Setup.exe` (Inno Setup) is **deprecated** in fork releases; `fork-build.yml` publishes `EternalMonitor-Windows-Portable.zip` and `EternalMonitor-Unsigned.ipa`.
  - `scripts/package.ps1` includes `scripts/vdd-toggle.ps1`, `scripts/vdd-tasks-setup.ps1`, `scripts/vdd-tasks-remove.ps1`, and `scripts/uninstall-nonportable.ps1` in the portable zip.

## 4. Fork-Retargeted Portable Self-Updater
- **Files:**
  - `host/src/updates.rs`
  - `host/src/updates/tests.rs`
  - `host/src/gui/update_banner.rs`
  - `updater/Cargo.toml`
  - `updater/src/lib.rs`
  - `updater/src/portable.rs`
  - `updater/tests/imports.rs`
  - `ios/EternalMonitor/Core/UpdateChecker.swift`
  - `ios/EternalMonitor/App/UpdateBanner.swift`
  - `ios/EternalMonitorTests/UpdateCheckerTests.swift`
- **Invariants:**
  - `Endpoints::production()` in `host/src/updates.rs` MUST point ONLY to:
    - Manifest: `https://raw.githubusercontent.com/Dweebl/EternalMonitor/fork-manifest/latest.json`
    - Release API: `https://api.github.com/repos/Dweebl/EternalMonitor/releases/tags/`
    - Installer prefix: `https://github.com/Dweebl/EternalMonitor/releases/download/`
    - Asset name: `EternalMonitor-Windows-Portable.zip`
  - `WEBSITE_DOWNLOAD` MUST point to `https://github.com/Dweebl/EternalMonitor/releases` (never `eternalmonitor.dev` or `sidebandstudio/EternalMonitor`).
  - `UpdateChecker.manifestURL` on iOS MUST point to `https://raw.githubusercontent.com/Dweebl/EternalMonitor/fork-manifest/latest.json`.
  - `eternal-updater` MUST pass `updater/tests/imports.rs` (System32-only DLL imports, static CRT, no C dependencies).
  - Portable zip self-update MUST verify SHA-256 before extraction, reject zip-slip paths, preserve `.\data\` and `portable.txt`, and roll back on failure.
  - Keep `host/Cargo.toml`, `proto/Cargo.toml`, and `ios/project.yml` at upstream's exact `X.Y.Z` version; fork builds are distinguished monotonically by `ETERNAL_FORK_BUILD` / `CURRENT_PROJECT_VERSION` and tags `v{version}-fork.{fork_build}`.

## 5. Verification Gates
- Windows: `cargo clippy -p eternal-wire -p eternal-updater -p eternal-host --all-targets --locked -- -D warnings`, `cargo test` on all three crates, and release-mode `updater/tests/imports`.
- iOS: `ContentRectMapperTests`, `TouchRelayMachineTests`, `PencilRelayTests`, `WireProtocolGoldenTests`, and `UpdateCheckerTests`.
- Release publish: `fork-manifest/latest.json` is updated ONLY after the GitHub release `v{version}-fork.{fork_build}` is published and verified.
