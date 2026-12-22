# EternalMonitor — Native Windows Multi-Touch Fork

This fork (`Dweebl/EternalMonitor`, branch `feat/native-windows-touch`) tracks upstream `sidebandstudio/EternalMonitor` and adds:

1. **Native Windows 11 Multi-Touch (`PT_TOUCH`, up to 10 contacts)**
   - Uses Win32 `CreateSyntheticPointerDevice(PT_TOUCH, 10, POINTER_FEEDBACK_DEFAULT)` and `InjectSyntheticPointerInput` (`host/src/input/touch_device.rs`).
   - Sends complete active-contact snapshots with `POINTER_FLAG_CONFIDENCE`, exact `last_px` coordinates on `UP`/`CANCELED`, 50 ms stationary-hold keep-alive, packet-loss recovery, and handle recreation on rejection.
   - Keeps Apple Pencil (`PT_PEN` / Windows Ink) intact with palm rejection.
   - Backward-compatible with unmodified clients and hosts (falls back to legacy mouse mode if `HOSTCAP_TOUCH` is not advertised).

2. **Fork-Reserved Wire Protocol Constants**
   - `PacketType::TouchFrame = 0x61` (high fork-private range `0x60..0x6F`, clear of upstream packet types).
   - `HOSTCAP_TOUCH = 1 << 15` (high bit 15, clear of upstream's `HOSTCAP_TABLET = 1 << 9` and future sequential allocations).

3. **iPad Client (`EternalTouch`, side-by-side)**
   - Packaged by `.github/workflows/fork-build.yml` with `CFBundleIdentifier = com.eternal.monitor.touch` and `CFBundleDisplayName / CFBundleName = EternalTouch` so it installs alongside the App Store `EternalMonitor` app.
   - Persistent, safe-area-clamped, draggable floating menu pill (`FloatingMenuPill`) isolated in its own SwiftUI child view with `@GestureState` and `@AppStorage` persistence for smooth 120 Hz dragging.
   - Settings toggle: **Native Windows touch** (defaults to `true`).

4. **Single-Folder Portable Mode (Windows)**
   - Placing `portable.txt` or a `data/` directory beside `EternalMonitor-host.exe` routes all settings, logs, crash dumps, renderer cache, diagnostics, and updates into `<exe_dir>\data\`.
   - Never reads or writes `%APPDATA%`, `%LOCALAPPDATA%`, or `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` in portable mode — deleting the folder completely uninstalls it.
   - `scripts/package.ps1` produces `build\out\EternalMonitor-v<version>-windows-portable.zip` (also published on GitHub Actions as `EternalMonitor-Windows-Portable.zip`).

5. **Local Build SDK (All Inside Project Folder)**
   - `build/sdk/Local-Build.ps1` (gitignored) drives local `cargo clippy`, `cargo test`, `cargo build --release`, and portable staging into `dist/`.
   - Release downloads are stored inside `build/release/` (gitignored).

6. **Automated Upstream Sync**
   - `.github/workflows/sync-upstream.yml` merges `upstream/main` into `feat/native-windows-touch` daily (no force-push rebase) and triggers `fork-build.yml` when new commits arrive.
   - Optional repository secret `SYNC_PAT` allows syncing upstream changes inside `.github/workflows/`.
