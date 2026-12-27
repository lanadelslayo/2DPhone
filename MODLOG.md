# Phone2D MODLOG

GTA VI 1.0.2.1 on LarpMoreBetter (VODKA until 2026-12-24; any launcher that runs VISE will do). A VISE plugin (`plugins\Phone2D.asi`) that keeps the game in 3rd person while the phone is open and shows a GTA V-style 2D phone. Runs alongside PandaMart (`mods\phonemod-v3.1.dll`).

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

## 2026-12-20 — v0.5.1 audit: fence-tracked readback, safe ring teardown
- **Target:** `plugins\Phone2D.asi` (v0.5.1, 333,824 bytes, SHA-256 `FB65F27F305A76506B2B2F2FE6D50188E81307A60E5526D023C0E0E813992F31`), `src/capture.rs` (`execute`, `record_readback`, `poll_into`, `uninstall`, new `retire_slots`/`slot_ready`).
- **Backup:** `Phone2D\backup\Phone2D-v0.5.0.asi` (331,264 bytes, SHA-256 `DD5D6570811FE5988F8A4C303A7988CEDEF76C718E96A8AB9B6BAE84381E650B`, identical to the v0.5.0 build).
- **Cause 1 (stale/torn phone frames):** `poll_into` treated a readback slot as done `SETTLE_MS = 32` ms after the copy was *recorded* on the CPU. At the game's ~25 fps (40 ms frames) plus queue latency the GPU usually had not run the copy yet, so the HUD could map a slot still holding a frame from 6 captures earlier, or a half-written one.
- **Fix 1:** each readback slot gets its own `ID3D12Fence`. `record_readback` publishes the recording command list in `PENDING_LIST[slot]`; `execute` (ExecuteCommandLists hook), *after* calling the original, matches submitted lists and `Signal`s that slot's fence on the same queue. `poll_into` only reads slots whose fence completed. If a list is never matched, it falls back to a 250 ms wall-clock settle and logs `readback list never matched a submission` once. The first fenced read logs `readback completion tracked by GPU fence`.
- **Cause 2 (device-removed risk on reload/shutdown):** `uninstall()` and the device-change path called `ring.slots.clear()`, releasing readback buffers that queued/executing command lists might still write to.
- **Fix 2:** `retire_slots()` clears pending state and `mem::forget`s the buffers and fences (about 12 MB leaked per plugin reload or device change; nothing on normal play).
- **Fix 3:** the barrier after the copy now restores the game's exact `SyncAfter`/`AccessAfter` (it used `SYNC_ALL`/`NO_ACCESS` when the game's was `SYNC_NONE`).
- **Fix 4:** `poll_into` maps `pitch*(h-1)+row_bytes` bytes, the real buffer length, instead of `pitch*h` (it didn't matter at 512 px wide, where pitch equals row bytes).
- **Audited, no change needed:** the 4 patch sites (jump targets re-checked: `0F 84 67 01 00 00` → `E9 68 01 00 00 90`, both jump from RVA `0x03079440` to `0x030795AD`), patch rollback, ABI layout asserts, the shutdown order, the logger and config hot-reload.
- **Known limitation (not fixed):** if VISE reloads the plugin and our module is pinned (another mod chained on our Barrier hook), `UNLOADING` stays set in the pinned image. Capture then never reinstalls and Phone2D stays on the vanilla 1P phone until the game restarts. It degrades safely; there's no crash.
- **Verification:** `cargo build --release` gives 0 warnings. Deployed with GTA VI closed. **In game: pending.** Launch, open the phone in 3rd person, and check that `Phone2D.log` shows `readback completion tracked by GPU fence` and no `never matched` warning, then take a DevBridge screenshot of the 2D phone.

## 2026-12-20 — v0.5.2: in-vehicle pitch lock investigation, per-site patch masks
- **v0.5.1 verified in game:** `Phone2D.log` 20:22 session shows `capture: readback completion tracked by GPU fence` at 458.977 s and no `never matched` warning over 11 phone sessions.
- **Bug (user report):** open the phone while driving and you can no longer look up/down. It persists after the phone closes until you leave the vehicle and re-enter. **F6 test (Phone2D off, vanilla):** look is fine, and the vanilla in-car phone is 1st person. So one of our 4 sites leaves vehicle-camera state set that the vanilla 1P path would clear (it's rebuilt when the follow-vehicle camera is recreated on re-entry).
- **Live RE (DevBridge `vise.memory.read`, base `0x7ffe89be0000`, capstone):**
  - `PhoneCamOrbit_Skip` ruled out: `0x14307A490` only writes the phone task's own springs at `task+0x70C` (`+0x10/+0x2C/+0x48`, `+8/+0xC`), and the forced tail-call `0x141FF15B0` zeros those same springs. Nothing reaches the vehicle camera.
  - In `0x143066xxx` (phone cam update), `IsFirstPersonPhoneState` at `0x1430669D9` gates `or byte [ped_ext+0xE63], 0x40` (`0x1430669F6`); the else path `0x143066F05` re-tests via `0x1458F1A00`/`0x1409CC8A0`/`0x1409CC8B0`.
  - Other callers checked: `0x141CA3AFB` (sets `[ent+0xAC8] |= 4`, `[task+0x530] |= 1<<50`), `0x1420DA92C` (creates an object with hash `0x43FE0BF9` into `[rsi+0x110]` only in the 1P state), `0x1427FDB2E`, `0x143CA5BEA`, `0x1404F1F55`, `0x14307630D`. None was conclusive statically.
- **Change:** `patch.rs` `set_enabled(bool)` became `set_mask(u8)` (bit i = `SITES[i]`). `init` now restores any pre-patched site to vanilla. `config.rs` gained `patch_mask` and `vehicle_patch_mask` (default `0xF`, hot-reload, saved by the UI). `runtime.rs` reads `IS_PED_IN_ANY_VEHICLE` (`0xE2DA35F466854298`). The mask is latched only while the phone is closed, so sites never change mid-phone. A mask of 0 also hides the 2D phone. State log lines now carry `in_vehicle=… sites=0x…`.
- **Files:** `plugins\Phone2D.asi` v0.5.2, 337,920 bytes, SHA-256 `02BF38DBB8A34F4F044FADF1638E9CF05B39618966863C2418DFC3A119896A95`. Backups: `backup\Phone2D-v0.5.1.asi` (`FB65F27F…2F31`), `backup\Phone2D.ini.2026-12-20.bak` (`f492d5f0…607a`, before appending the two mask keys to the live `Phone2D.ini`).
- **Verification:** 0-warning build, deployed with the game closed. **In-game bisect: pending.**

## 2026-12-20 — v0.5.3: phone stopped working on v0.5.2 (bad IS_PED_IN_ANY_VEHICLE args)
- **Symptom:** on v0.5.2 the user reported "the phone doesn't work at all". The `Phone2D.log` 20:46 session (194 s) has **no** `state:` line, so the game's own natives never reported the phone open, even during stretches with F6 off (all sites restored, mask `0x0`). The camera patches are therefore ruled out.
- **Cause:** v0.5.2 called `PED::IS_PED_IN_ANY_VEHICLE` (`0xE2DA35F466854298`) every tick with `[ped[0], 0]`. In 1.0.2.1 a Ped is a **16-byte handle** (2 arg slots) and the native is `(Ped, bool, bool, bool)` (VISE scripts use `"h,b,b,b->b"`; handler `0x144BF5E90` copies args 0–1 as 16 bytes and reads 3 bools). Zeroing the handle's upper half passed an invalid ped to the game every frame. That is the only per-tick behaviour v0.5.2 added; the exact mechanism by which it blocked the phone was not traced.
- **Fix:** `runtime.rs` passes `[ped[0], ped[1], 0, 0, 0]`, calls it only while the phone is closed (that is the only time the result is used), and logs `view: in_vehicle=…` on changes.
- **Files:** `plugins\Phone2D.asi` v0.5.3, 338,432 bytes, SHA-256 `224351DF1546ACCCF245AF128F6F812EEB3E2CDE3772A99CC7E9DF757A00549F`. Backup: `backup\Phone2D-v0.5.2.asi` (`02BF38DB…6A95`). The live INI still has `vehicle_patch_mask = 0x2` from the bisect.
- **Verification:** 0-warning build, deployed with the game closed. **In game: pending.** The phone must open on foot and in a car, and the log must show `state: phone_open=true` and `view: in_vehicle=true`. If not, roll back to `backup\Phone2D-v0.5.1.asi`.

## 2026-12-20 — v0.5.4: in-vehicle pitch lock fixed (reset gameplay cam pitch on phone close)
- **v0.5.3 verified:** the phone works again (user), and the log shows `state: phone_open=true` and `view: in_vehicle=true`.
- **Bisect result (log 21:0x session):**
  - `vehicle_patch_mask=0x1`: the game goes 1P about 0.3 s after the phone opens and is handed back.
  - `0x2` (`ShouldForceFP_Phone`) and `0x3`: the car stays 3P, but the pitch still locks.
  - So site 2 is what keeps the car in 3P; no mask fixes the lock. The user saw it with the home screen alone as well as with Messages.
- **Site 2 read live (`0x1430793B0`):** the patch only makes `ShouldForceFirstPersonCameraForItem` return false after `0x1452FEC40` passes (`je 0x1430795AD` → `jmp`). The lock is set elsewhere and normally released by the 1P item camera.
- **Snapshot diff (DevBridge; gameplay director `[base+0x99FECE8]`, follow cam `[gp_dir+0x910]`, same object address locked and unlocked):**
  - Locked: `gpcam+0x1454` and `+0x14B4` = 1 (0 when OK); `+0x1438` and `+0x14C8` = -0.384 rad held pitch (0.012 when OK).
  - The camera forward z goes -0.26 → -0.49, pitched down toward the phone.
- **Fix found live:** calling `CAMERA::_RESET_GAMEPLAY_CAM_PITCH` (`0x57A5A5F896D33466`, no args, handler RVA `0x03CD6290` → `0x143CDEFF0` → `0x14422D120(0)`) while locked cleared both flags on the next frame (pitch -0.245 → 0.111). The user confirmed look worked again without leaving the car.
- **Change:** `runtime.rs` tracks whether our patches were active during the phone session (`session_patched`). When such a session closes in a vehicle, it calls `_RESET_GAMEPLAY_CAM_PITCH` at +250 ms and +1000 ms (the second call catches a hold re-applied by the closing animation) and logs `view: phone closed in vehicle; reset gameplay cam pitch` once. Nothing changes on foot or with F6 off. The masks stay as a feature; the live INI has `vehicle_patch_mask` back at `0xF`.
- **Files:** `plugins\Phone2D.asi` v0.5.4, 338,432 bytes, SHA-256 `47F289A82B240504398E90C25DEEB197739B909DAAC9ECCECA0A6A8ACA0A1A79`. Backup: `backup\Phone2D-v0.5.3.asi` (`224351DF…549F`).
- **Verification:** 0-warning build, deployed with the game closed. **In game: pending.** Open and close the phone while driving; look must stay free and the log must show the reset line.

## 2026-12-20 — v0.5.5: watch-and-reset the vehicle pitch hold (v0.5.4 resets were overwritten)
- **v0.5.4 failed in game:** the user saw the lock return. The log shows `reset gameplay cam pitch (ok=true)` 250 ms after close (`207.443 s`), yet live reads after close showed `gpcam+0x1454`/`+0x14B4` = 1, pitch -0.196.
- **Live timing:** a manual `_RESET_GAMEPLAY_CAM_PITCH` long after close cleared the flags and they **stayed** 0 for 8 s+. A 90 s flag watcher (DevBridge poll about 5 Hz) saw a single 0→1 flip during the next phone session and no 1→0 afterwards. So the game keeps re-applying the hold for a while after the phone closes, which overwrote both fixed-delay resets.
- **Change:**
  - `patch.rs`: new `gameplay_cam_pitch_held()`, a VirtualQuery-guarded read of `[[base+0x99FECE8]+0x910]` at `+0x1454` and `+0x14B4`. It returns `None` unless both flags are 0 or 1.
  - `runtime.rs`: after a patched phone session closes in a vehicle, it watches for 10 s (`VEHICLE_PITCH_WATCH`) and calls `_RESET_GAMEPLAY_CAM_PITCH` whenever the hold is set, at most every 200 ms. It logs the first reset and `pitch hold watch ended (N reset(s))`. The window ends early if the phone reopens. No writes to game memory.
- **Files:** `plugins\Phone2D.asi` v0.5.5, 340,480 bytes, SHA-256 `B0316CCAA19E686C21CE07414F36E47481149B6BF40AA3E5A368DBC01FE08A85`. Backup: `backup\Phone2D-v0.5.4.asi` (`47F289A8…1A79`).
- **Verification:** 0-warning build, deployed with the game closed. **In game: pending.** The reset count in `pitch hold watch ended` shows how long the game keeps re-applying the hold. If resets continue right up to 10 s, lengthen the window.

## 2026-12-20 — v0.5.6: release the vehicle pitch hold in place (v0.5.5 reset was jerky)
- **v0.5.5 in game:** look was unlocked, but the user reported a jerk. The log shows one reset per session, about 1.5 s after close (`105.033 → 106.737 s`, `135.132 → 136.666 s`), then `pitch hold watch ended (1 reset(s))`. So the game arms the hold about 1.5 s after the phone closes and does not re-arm it once it is released.
- **Cause of the jerk:**
  - The hold pulls the camera to the phone pitch (about -0.385 rad).
  - `_RESET_GAMEPLAY_CAM_PITCH` then levels it. Its worker `0x14422D120` calls `0x141B43DB0`, which writes the relative-pitch request globals near `0x149A627A4` with pitch 0.
  - The user saw a dip plus a snap to level.
- **Change:**
  - `patch.rs`: `release_gameplay_cam_pitch_hold()` writes 0 to whichever of `gpcam+0x1454`/`+0x14B4` is 1. It runs on the game thread, only after a guarded read of both flags (each must be 0/1) and a VirtualQuery check that the page is committed `PAGE_READWRITE`/`PAGE_EXECUTE_READWRITE`.
  - `runtime.rs`: the 10 s watch now clears in place, up to 8 times. After that it falls back to the v0.5.5 native reset (200 ms gap). The summary is `pitch hold watch ended (N in-place clear(s), M native reset(s))`.
  - This is a data write to a live camera object, not a code patch, so there is nothing to restore on unload.
- **Not testable live first:** VISE Luau has `vise.memory.read` only, no write.
- **Files:** `plugins\Phone2D.asi` v0.5.6, 341,504 bytes, SHA-256 `BBD5E6DEB3D7D554742D0443787EE5909A68C041ABDC2B4E95E6B2B9DF0EB39B`. Backup: `backup\Phone2D-v0.5.5.asi` (`B0316CCA…8A85`).
- **Verification:** 0-warning build, deployed with the game closed. **In game: pending.** Expect `released in place`, then `1 in-place clear(s), 0 native reset(s)`. If `native reset(s)` > 0, the in-place clear does not stick.

## 2026-12-25 — v0.6.0: LarpMoreBetter, pause menu page, no more camera jump in vehicles
- **Target:** `G:\Games\Larp More Better\bin\plugins\Phone2D.asi` v0.6.0, 419,840 bytes, SHA-256 `448D60817FC1F50B01E5DBC48AACF4AF9154ADFC1263750C92C3B3FF33680998`. LarpMoreBetter 0.8.1, VISE v0.9.10. The copy in `vodka-win64\plugins` is still v0.5.6 and was not touched.
- **Backups:** `backup\Phone2D-v0.5.6.asi` (341,504 bytes, `BBD5E6DE…B39B`), `backup\Phone2D.ini.larp.2026-12-25.bak` (`83F55183…3196`), saves in `backup\save-after-test-20261225\` (the 19:27 autosave, put back after the tests) and `backup\save-with-event-20261225\`.
- **v0.5.6 result:** look stays free after closing the phone in a car, but there was a dip and a black fade (below).

### Launcher and VISE
- **Toggle key.** F6 is LarpMoreBetter's own key for letting go of the mouse, so switching Phone2D with it also stopped the camera from following the mouse. New `toggle_key = Auto` (`config.rs` `auto_key`): `End` when the exe is `larp*.exe`, otherwise `F6`. Keys can be written by name (`keys.rs`), codes such as `0x75` still work, and choosing F6 on LarpMoreBetter logs a warning.
- **Pause menu page** (`pause_page.rs`, `pads.rs`): Phone2D is listed under VISE Plugins (VISE v0.9.8+, `register_pause_entry`). It takes keyboard, mouse and pads, shows a 2D phone beside the page, and saves when it closes. Back is `R` (the game's own Back) or `B` on a pad. `Esc` closes the whole pause menu, as it does on the game's own pages.
- **Settings file:** saving writes only the lines that differ and keeps the user's remarks. The write happens on `phone2d-bg`.
- **Bindings** checked against VISE tag `v0.9.10`: what it added is at the ends of the structs, so v0.6.2+ still works.

### Jump, black fade and dip when the phone is used in a vehicle
- **Symptom (user):** opening the phone in a car forced a black fade and threw the camera about for a moment; closing it gave a small dip.
- **Cause:** the vehicle follow camera (vtable `0x1465B60B0`, metadata hash `0xB903A825`) has its own camera sequence for taking out the phone. The four older patches did not cover it.
  - The request object (vtable `0x1465B86B0`; on-byte `+0x50`, condition pointer `+0x38`) is evaluated by `0x1402251E0`. Its condition is AND( OR(phone state is 9, 10 or any), OR(eight vehicle conditions) ).
  - It cut to yaw 2.94, pitch -0.30 about 0.35–0.7 s after opening, for about 0.85 s. Its exit event (`0x1441FF5D0` → `0x140FE7960` → `0x140FE79E0`) arms the pitch hold at camera `+0x1454`/`+0x14B4` about 1.6 s after closing. That is the hold v0.5.4–v0.5.6 worked around, and the dip (-0.122 rad for 1–2 frames).
- **Fix:** fifth patch site `PhoneCarShot` in `patch.rs`. The phone-state check (vtable `0x146619750`, slot 4 = `0x1443F71A0`) has a flag at `+0x1B`, "task 0x14B must be running". Of 143 such checks found in memory, only this sequence's three set it. At RVA `0x043F7264`, `74 9C` (`je`, false) becomes `EB 9C` (`jmp`), so those three are always false. Signature at `0x043F725C`: `E8 DF 77 B4 00 48 85 C0 74 9C 83 7E 14 FF`.
- **Masks:** site bit 4, so "all" is now `0x1F`. An ini still holding the old `0xF` is raised to `0x1F` once, and the new values count from that same start (the first version of this used the old text's values until the next launch).
- The in-place release of the hold stays as a fallback, and now puts back the pitch from before the hold.

### The 2D phone vanished in a vehicle
- **Cause:** in a vehicle `GET_MOBILE_PHONE_STATE_FOR_PED` can drop from 9 to -1 about 30 ms after the phone comes out, and `_IS_PED_MOBILE_PHONE_ACTIVE` ends about 1.2 s after it. Phone2D took that for a close while the phone was still up.
- **Fix:** `runtime.rs` `phone_now` also asks VISE (`vise_gameui_api_v1::phone_is_open`), which is true from just before the phone comes out until it is put away, also inside apps. Where VISE does not tell, `active` stands in as before.

### Verification
- `cargo test`: 21 passed, 1 ignored. Release build: 0 warnings.
- **In game, this exact build** (parked car and on foot, keyboard and mouse):
  - Log: all 5 sites verified, `3P phone camera sites -> 0x1f`; no warnings.
  - Car: yaw and pitch did not change on opening or closing, look worked with the phone open and after closing, and no pitch hold appeared.
  - The state dropped to -1 on one of six openings in a row; the 2D phone stayed up for the 7 s until it was closed.
  - On foot: opens, looks round and closes twice.
  - Pause menu page: opens, `R` goes back to the list.
  - `End` off gives the game's 1st-person phone, `End` on brings the 2D phone back.
- **In game, earlier builds of the day:** `B` on a controller goes back to the list (user); the settings upgrade `0xF` → `0x1F`; the Weather app in the car. With the same byte patched from outside, a video of openings in the car had no dark frame.
- **Not the mod:** the game ignores the phone key for about 1.5 s after the phone was put away. Tried at 0.8, 1.1, 1.4, 1.7 and 2.0 s: the same with Phone2D off and on (the first three are ignored).
- **Not tested:** a moving car, bikes and boats, and v0.6.0 on VODKA or a VISE older than 0.9.10.

### Notes for the next test
- After `larp-launcher.exe --play`, F6 may be needed once before the mouse turns the camera. Backspace opens the "MFG Unlocker". `um win record` takes the focus, so key presses are lost for about 2 s.
- The game autosaves about once a minute, and cars spawned for a test set off random events. Copy `data\<id>\saves` first and put it back afterwards.

## 2026-12-26 — v0.6.1: the 2D phone no longer pops up in bed
- **Target:** `G:\Games\Larp More Better\bin\plugins\Phone2D.asi` v0.6.1, first build 419,840 bytes, SHA-256 `0526C0AB689C8DF7E344ED00124E38EBED8B738AE1F3CCB323C34E49884A9E46`; replaced the same day by the build in the next section. **Backup:** `backup\Phone2D-v0.6.0.asi` (`448D6081…0998`).
- **Symptom (user):** in bed the character holds a phone and the 2D phone came up by itself, before the player opened it.
- **Cause:** v0.6.0's vehicle fix. `phone_now` took VISE's `phone_is_open` (the home screen is loaded) as open whenever the handset state was -1. In bed the game loads the home screen for the phone the character holds.
- **What the log shows (session of 2026-12-25/26):** while the character only holds it, state -1 and `_IS_PED_MOBILE_PHONE_ACTIVE` false throughout (41.5, 13.5, 17.7 s and so on). Opened by the player in bed: state 9, still not active. Closed again in bed: back to -1 with the home screen still loaded (2.8, 118.3 s). In a vehicle or on foot `active` is true as the phone comes out.
- **Fix:** `runtime.rs` `phone_now`: with state 0 or -1, a loaded home screen counts only once the game has called the phone active since it came out (`Phone::Open { active }`). State 9 opens it as before.
- **Verification:** `cargo test`: 23 passed, 1 ignored (new: `in_bed_it_opens_only_when_the_player_opens_it`, `a_call_keeps_it_open`, both from logged readings). 0 warnings. All 161 logged changes of that session replayed through both rules: the only differences are the eight spells of just holding the phone, and the single tick (about 30 ms) **In game:** the user confirmed on 2026-12-26 that the 2D phone stays hidden in bed until it is opened. No log of that session was kept.

## 2026-12-26 — v0.6.1, second build: VISE 1.0.1 loses sight of the open phone
- **Target:** `G:\Games\Larp More Better\bin\plugins\Phone2D.asi` v0.6.1 (not released yet, so the same number), 420,352 bytes, SHA-256 `3E0DA6521F8FE5F596FBAC01A0705EFD407CA64090A37F25991AE60023750E0F`. **Backup:** `backup\Phone2D-v0.6.1-first-build.asi` (`0526C0AB…9E46`).
- **Symptom:** none seen by a player. On VISE 1.0.1 `phone_is_open` went false while the phone was out in 2 of 7 openings in the car, and later in 3 of 6. In a vehicle, when the handset state has dropped to -1, that signal is all that keeps the 2D phone up, so it would have vanished as before v0.6.0.
- **Likely cause:** VISE's unregister hook now accepts any object of the home screen's class (`src/MODLOG.md`, VISE 1.0.1). Read from the source, not traced live.
- **Fix:** `runtime.rs` `home_now`: if the home screen goes while the phone is out, and the game hasn't called the phone active for 500 ms (every close is marked by active or state 5), `PED::IS_PED_RUNNING_MOBILE_PHONE_TASK` (`0x7D0DA88AD501AD08`) decides. Only asked with state 0 or -1. Logged once per opening ("VISE lost sight of its home screen").
- **Verification:** `cargo test`: 26 passed, 1 ignored (new: `in_a_car_it_stays_open_when_vise_loses_sight_of_it`, `a_normal_close_is_not_doubted`, `a_phone_only_held_is_not_doubted_either`). 0 warnings. In game on VISE 1.0.1: about 20 openings in the car and on foot, the 2D phone came and went with each, 0 warnings. **The new path itself didn't run in game:** the state stayed 9 in every one of them, so it rests on the tests. There is no bed session in this build's log; `home_now` can't act there, as it needs a phone the game has called active.
- **Released** as v0.6.1: the installed file itself. A rebuild of the committed source differs from it only in the PE time stamp and the debug ID (24 bytes).
- **Screenshots** for the release page: `screenshots\` (8 JPG, 3839x2159; originals in `screenshots\png\`), taken with this build. Not committed.

## 2026-12-27 — v0.6.2: the 2D phone shows VISE phone apps
- **Target:** `G:\Games\Vodka Continued\plugins\Phone2D.asi` v0.6.2, 422,912 bytes, SHA-256 `E8785818A9799347C53164641329576E93514458F01A29F2A28D42A392BAE39D`. **Backup:** `backup\Phone2D-v0.6.1.asi` (`3E0DA652…0E0F`). Not installed in Larp More Better. Not committed.
- **Symptom (user, video):** choosing the vise-apps folder left the 2D phone on the home screen, as if frozen, until the phone was put away.
- **Cause:** the folder, Shrike and Discord RPC put a render target of their own (690x1206, format 28) on the phone. `capture.rs` copied only the game's 512x1024 screen, which stays as it was underneath.
- **Fix:** `capture.rs` `Screen::{Home, App}`: both sizes are copied, each at `capture_fps`. The game's own is left out while an app's was drawn in the last 200 ms (`copy_now`). The readback buffers hold either (`SLOT_BYTES`), with the layout kept per copy. `hud.rs`: one canvas and one corner mask per screen.
- **VISE's limit:** a canvas is at most 1024 pixels a side (`kMaxLiveCanvasDim`), so an app's picture is squeezed to 690x1024 while it is copied (`squeeze_rows`).
- **Cost:** the Barrier hook no longer stops at the time limit, as an app's target could then be missed every time. While the 2D phone is up it checks each texture barrier that leaves a writable layout. Watch `perf_log` if the frame rate drops with the phone out.
- **Verification:** `cargo test`: 32 passed, 1 ignored (6 new). 0 warnings. **Not yet checked in game**; the log should say `capture: the phone shows App (690x1206)`.

## 2026-12-27 — v0.6.3: the 2D phone flashed between the folder and the home screen
- **Target:** `G:\Games\Vodka Continued\plugins\Phone2D.asi` v0.6.3, 424,448 bytes, SHA-256 `45F841643AE1654706D92FC4FAAB726F3FA8EEE91DC1DCCB26CBA5B94C7F2FC4`. **Backup:** `backup\Phone2D-v0.6.2.asi` (`E8785818…AE39D`). Installed 2026-12-27 18:33 after the game closed; hash checked. Not committed.
- **Symptom (user):** with the Apps folder open the 2D phone flashed between it and the home screen.
- **Cause:** v0.6.2 took an app as gone 200 ms after its last picture. The log of 12:59 to 13:01 has the app's target drawn 70 to 264 ms apart, and home shown for 30 to 282 ms in between, so gaps reached about 0.5 to 0.7 s.
- **Fix:** `capture.rs` `Cover`: an app is gone after 1 s without a picture and 5 of the home screen. The folder says when it leaves: Phone2D listens for `vise-phone-folder:open` (sent by vise-apps) and `vise-phone-folder:closed` (added in `PhoneBridge\vise-apps-fix`), then ignores app pictures for 400 ms. Shrike and Discord RPC say nothing, so after them the home screen can take about a second.
- **Is 1 s enough:** the whole v0.6.2 session (until 18:33) has 52 switches, 22 of them home to app. Home was up 28 to 282 ms in 21 of those, so the gaps between two app pictures were about 230 to 480 ms. The other one (3.9 s) was a real change.
- **For the next look:** the log says `capture: phone apps were drawn at most N ms apart` when the phone is put away.
- **Verification:** `cargo test`: 35 passed, 1 ignored (gaps up to 700 ms, a stalled game, an app that just stops, the folder leaving). 0 warnings.
- **In game (2026-12-27, third person, the user playing):** no more flashing, and PandaMart and Pandakea open. In `Phone2D.log` (880 to 908 s) the phone went from app to home four times, one for each app chosen in the folder (PandaMart, Pandakea, RIP Advisor, Discord RPC), and never otherwise.
- **Thin margin:** the log has `phone apps were drawn at most 1228 ms apart`, more than the 0.5 s estimated above and more than `APP_GONE_MS` (1000). The folder stayed up only because the home screen had not been drawn 5 times in that gap. If the flashing comes back, raise `APP_GONE_MS`; the cost is a later home screen after Shrike and Discord RPC.

## 2026-12-27 — v0.6.4: app colours, hidden while paused, more margin against flashing
- **Target:** `G:\Games\Vodka Continued\plugins\Phone2D.asi` v0.6.4, 433,152 bytes, SHA-256 `8D9C32F731BF3DF46642C9051ABE7FF19CCE8EAE2F1E4ADFAFE31462D1D17D7B`. **Backup:** `backup\Phone2D-v0.6.3.asi` (`45F84164…2FC4`). Installed 2026-12-27 20:11 after the game closed; hash checked. **Released** as v0.6.4 the same day: the installed file itself. v0.6.2 and v0.6.3 were not released.
- **From kunaiss's pull request** (https://github.com/lanadelslayo/2DPhone/pull/1, based on v0.5.0): the ideas, written anew for this code. Credited in the README and as co-author of the commit; the pull request is answered and closed. Its GPU marker is not needed: the fences of v0.6.0 do that.
- **Colours:** an app's render target holds linear light, so its pictures came out far too dark. `capture.rs` `app_picture` turns them into sRGB (`srgb_table`) while it squeezes them. **Checked against the video of 12:48**, which has the home screen on the real phone and on the 2D phone: by that comparison the folder's panel, about (92, 82, 78) on the real phone, belongs at about 112 on the 2D phone. The script asks for about (49, 53, 64); corrected that is (122, 126, 137).
- **Cost, on the overlay's thread:** 0.7 to 1.2 ms for a changed picture that is mostly flat, 2.2 to 3.5 ms for one full of detail (measured with the game running). A picture like the one before is left out (`RingState::last_app`).
- **Paused:** script ticks stop in the pause menu, so `SHOW_2D_PHONE` stayed on. `hud.rs` hides the phone while `patch::pause_menu_open` (VISE's own check: slot `0x0999ABD8`, `PauseMenu` `0x01C46AD2`, state +0x3A) or `runtime::ticks_stopped` (500 ms and 15 overlay frames without a tick, so a stutter does not count). The preview beside our pause menu page stays. Read with `ReadProcessMemory`, not `try_read`: that uses `VirtualQuery`, and this runs every frame.
- **Flashing:** an app is gone after 1500 ms and 8 home screens without a picture (was 1000 and 5). Logged in third person, home is drawn 40 to 908 ms apart and an app went 1228 ms without one. The cost: after Shrike or Discord RPC the home screen takes about 1.5 to 3 s. The log now gives both figures when the phone is put away: `phone apps were drawn at most N ms apart, with at most M home screens in between`.
- **Old frames:** a copy no longer goes into a buffer the GPU may still write to (`oldest_free`); there are 8 instead of 6 (27 MB). With all of them busy the frame is left out.
- **An app that has drawn nothing yet** no longer shows black: the home screen stays until it has.
- **Verification:** `cargo test`: 42 passed, 2 ignored. 0 warnings.
- **In game (2026-12-27, Vodka Continued, VISE 1.1.0 with our two fixes, third person):** the user went through the colours, the pause menu, the preview and the smoothness and says all is good. `Phone2D.log` (104 to 150 s): five phone sessions with apps, no warnings. The phone went from app to home six times: that fits the five apps chosen in the folder (911 twice, PandaMart, RIP Advisor, Discord RPC) and once just before the phone was put away. Apps were drawn at most 243 ms apart, with up to 7 home screens in between, so the count alone (8) would be a thin margin.

## Pending
- ViceGarage with v0.6.4 (kunaiss is asked to say if something is off).
- Not looked at with v0.6.4: other launchers, VISE without our two fixes, bikes and boats.
- Worth a look when it comes up: the phone in a moving car, on a bike and in a boat.

## Open questions
- Story phone states seen so far: 15 and 4 (the player's own phone is state 9). If the story phone draws to a texture that isn't 512x1024, `capture: session barrier` lines will show it. Then the capture could mirror it.
