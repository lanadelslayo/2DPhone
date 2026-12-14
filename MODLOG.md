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

## Open questions
- Story phone states seen so far: 15 and 4 (the player's own phone is state 9). If the story phone draws to a texture that isn't 512x1024, `capture: session barrier` lines will show it. Then the capture could mirror it.
