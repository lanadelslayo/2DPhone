# Phone2D MODLOG

GTA VI 1.0.2.1 on VODKA. A VISE plugin (`plugins\Phone2D.asi`) that keeps the game in 3rd person while the phone is open and shows a GTA V-style 2D phone. Runs alongside PandaMart (`mods\phonemod-v3.1.dll`).

## History
- v0.1–v0.6: tried scripted cameras and phone-mode natives. The controls felt robotic, so this approach was dropped.
- v0.7–v0.9: tried several camera patch sets. Each one either still forced 1st person or blocked the phone.
- v0.10 (VISE .asi): patched `IsFirstPersonPhoneState` (0x551FA0) and `ShouldForceFP_Phone`. This works. Backup: `backup\Phone2D.asi`, `plugins\.disabled\Phone2D.asi`.
- v0.2.0: rewrote it as a standalone native VODKA mod (Toolhelp game-base find, VirtualQuery-guarded reads, 60 Hz poll). Added the patches `PhoneCamOrbit_Skip` (0x307A4BB+7) and `PhoneBlackboard_52B7` (0x3066828+10) to fix the camera blip when the phone opens.
- v0.2.0-b: delaying the Barrier hook caused mutual recursion with PandaMart's Barrier wrapper and a crash. Rule: always hook early.
- v0.2.0-c: went back to the early hook. Capture now runs after the original Barrier, so PandaMart's page shows on the 2D phone.
- v0.2.1:
  - Switching to 1st person with the phone out hands the phone back to the game's 1P mode once per session, after a 250 ms view debounce and only if the patch has been on for at least 1 s. This mimics the manual F6 fix for PandaMart glitching after a view switch.
  - The 2D phone only appears once the session has read back a frame that isn't black, so story or scripted phone use stays hidden instead of showing a black screen.
  - Logs the first 10 phone-shaped texture transitions of each phone session.
  - Logs view changes.
- v0.3.0:
  - Ported back to VISE `.asi` (`plugins\Phone2D.asi`) using `ViceHook.dll`, keeping all v0.2.1 fixes (4 camera patches, 1P hand-back with 250 ms debounce, non-blank story-phone gate, early D3D12 Barrier capture).
  - Added live `Phone2D.ini` hot-reload (polls mtime every 500 ms so editing `phone_scale`, margins, or toggles updates live in-game without restarting).
  - Added `README.md`, `LICENSE` (MIT), and `.gitignore` for GitHub release.
- v0.3.1 (performance; user saw single-digit fps with v0.3.0 vs 25 fps without):
  - D3D12 `Barrier` hook fast-paths when the 2D phone is hidden or inside the capture interval (single `LAST_CAPTURE_MS` timestamp), checks texture groups and layout transitions before calling `GetType()`/`GetDesc()`, eliminating ~20k/s barrier scans.
  - `ExecuteCommandLists` caches inspected command-list vtables (32-entry table) so `QueryInterface` runs once per list type instead of every frame.
  - Probe D3D12 device and queue are released immediately after hooking.
  - Script fiber caches `Config` via an atomic generation counter and only runs `VirtualQuery`-guarded camera diagnostics on state changes (or when `debug_log = true`).
  - Lock-free `clear_latest()` / `begin_session()` via atomic `SESSION_ID`, removing the 19–35 ms phone open/close fiber hitch.
  - Overlay optimizations: cached game `HWND` (re-enumerates at most every 5 s or when stale), persistent DIB/DC, `UpdateLayeredWindow` only on new frame/move, reused 2 MB readback buffer (single memcpy when `pitch == width*4`), precomputed fixed-point integer bilinear composite, paused readback when alt-tabbed, removed dead `RIDEV_INPUTSINK` raw-mouse listener.
  - Added `capture_fps` (default 30, range 5–60) and `perf_log` (default `false`) in `Phone2D.ini` with live hot-reload.
  - Verified in-game telemetry before final polish: phone-closed recovered from single digits to 23.3–26.1 fps (0.000 ms/s barrier, 0.0/s QI); phone-open 20.8–22.8 fps before the second round of barrier/overlay optimizations.
- v0.4.0 (native VISE v0.6.2+ rewrite):
  - Rewrote as a first-class native VISE plugin (`vise_plugin_init` / `vise_plugin_shutdown`, ABI 1.2–1.7) with `.vise-hot` shadow-copy path resolution, direct `register_tick` (`game_tick = frame`), `invoke_native`, `target_image`, `register_key`, `register_hud`, and `register_ui` (zero `ViceHook.dll` dependency).
  - Replaced the Win32 `UpdateLayeredWindow` + GDI DIB + CPU bilinear scaler + polling thread (`overlay.rs`) with pure GPU rendering inside VISE's DX12 ImGui overlay (`hud.rs` + `ViseUiDrawBridge` 512×1024 live streaming RGBA8 canvas, hardware bilinear filtering, precomputed corner alpha mask). Works in exclusive fullscreen, HDR, DLSS/FSR Frame Gen, and never floats over other windows on Alt+Tab.
  - Added an inline **Phone2D** settings tab inside VISE's `Insert`/`F2` overlay (live toggles, scale/margin/capture_fps sliders, Save to `Phone2D.ini`, Reset Defaults).
  - Integrated `vise_core_get_gameui_api` (`vise_gameui_api_v1`): syncs `phone_set_screen_rect` while the 2D phone is open so VISE Luau phone apps align onto the 2D phone, and shows native GTA VI HUD toasts on toggle.
  - Hardened `capture::uninstall()` with `IN_HOOK_COUNT` drain, CAS vtable restoration, and `GET_MODULE_HANDLE_EX_FLAG_PIN` fallback when another mod (`phonemod-v5.2.1.dll`) chains on top of our `Barrier` vtable slot.
  - Dropped GDI / USER32 / RawInput dependencies from `Cargo.toml`.
- v0.5.0 (VISE v0.9.0 / ABI 1.10 update + reliability & hitch audit fixes):
  - Updated native ABI bindings to VISE v0.9.0 (ABI 1.2–1.10): `hud.rs` now prefers ABI 1.10's public `vise_draw_api_v1` canvas/rect APIs with size-checked raw reads (`DrawApiPtr` / `HostPtr`) and automatic fallback to `ViseUiDrawBridge` on ABI 1.4–1.9 hosts.
  - Eliminated 44–56 ms script-thread hitches observed in `vise.log` on phone open/close: moved `Phone2D.log` writes to an async `phone2d-log` background writer thread, moved `Phone2D.ini` mtime hot-reload polling onto `phone2d-bg`, and gated `debug_camera_summary()` (15× `VirtualQuery`) behind `debug_log = true`.
  - Fixed D3D12 boot deadlock race & hot-reload pinning: removed the 8-second boot fallback so `capture::install()` waits until VISE's deferred DX12 overlay (`overlay_defer_until_ready`) is active, sitting cleanly on top of VISE's `ExecuteCommandLists` hook.
  - Fixed critical D3D12 vtable hook races in `capture.rs`: serialized `wrap_table` + `install`/`uninstall`, published `ECL_ORIGINAL` / `ORIGINALS[free]` *before* CAS-swapping live vtable slots (eliminating null-call CTD race), and added a self-wrap guard for heap-copied vtables (e.g. Streamline/D3D12) that could otherwise cause infinite recursion.
  - Hardened readback ring (`SLOTS = 6`, `try_lock` in `poll_into`, D3D12 device-change reallocation, explicit empty `D3D12_RANGE` on `Unmap`).
  - Fixed unload UAF crash: `vise_plugin_shutdown` now wakes and joins `phone2d-bg` before `capture::uninstall()` and joins `phone2d-log` last.
  - Hardened runtime & HUD edge cases: gated 3P camera bypass on `overlay_ready() && capture::installed()` (never blinds player if overlay is disabled), guarded against lingering `IS_PED_MOBILE_PHONE_ACTIVE` after close, fixed `patch::init` pre-patched reload sync + partial-failure rollback, tracked `capture::session_id()` in `hud.rs` (fixes `F6` toggle blank-screen flash), added canvas self-heal, viewport clamping, `##Phone2D` ImGui ID scoping, and synced `F6` toggle state into `config`.

## Open questions
- Story phone states seen so far: 15 and 4 (the player's own phone is state 9). If the story phone draws to a texture that isn't 512x1024, `capture: session barrier` lines will show it. Then the capture could mirror it.
