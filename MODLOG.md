# Phone2D MODLOG

GTA VI 1.0.2.1 on VODKA. A native mod (`mods\Phone2D.dll`) that keeps the game in 3rd person while the phone is open and shows a GTA V-style 2D phone. VISE stays active. Runs alongside PandaMart (`mods\phonemod-v3.1.dll`).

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

## Open questions
- Story phone states seen so far: 15 and 4 (the player's own phone is state 9). If the story phone draws to a texture that isn't 512x1024, the next run's `capture: session barrier` lines will show it. Then the capture could mirror it.
