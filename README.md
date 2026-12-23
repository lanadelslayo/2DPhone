# Phone2D

GTA V-style 2D third-person smartphone HUD and native third-person camera keeper for **GTA VI (1.0.2.1)** on VODKA via **VISE v0.9.0+** (backward-compatible down to **VISE v0.6.2+**).

Stops the game from forcing you into first person (with a fade-to-black) whenever you open your phone in third person, while mirroring the live phone screen directly on the GPU inside VISE's DX12 overlay in the bottom-right corner.

## Features

- **Native VISE Plugin (ABI 1.2–1.10)** — exports `vise_plugin_init` / `vise_plugin_shutdown`, runs directly on VISE's `game_tick = frame` loop with zero `ViceHook.dll` overhead, supports `.vise-hot` shadow copies, joins all worker threads cleanly on reload/shutdown, and keeps disk I/O off real-time game/render threads.
- **Public ABI 1.10 DX12 GPU Canvas** — on VISE v0.9.0+ (ABI 1.10), streams the live 512×1024 phone render target directly through `vise_draw_api_v1` (`create_canvas` / `update_canvas` / `draw_canvas`) with hardware bilinear scaling and anti-aliased rounded corners (automatically falling back to `ViseUiDrawBridge` on VISE v0.6.2–v0.8.x). Works in exclusive fullscreen, HDR, and DLSS/FSR Frame Generation, and never floats over other windows on Alt+Tab.
- **Deferred Boot & Safe Fallback** — waits for VISE's deferred DX12 overlay (`overlay_defer_until_ready`) before touching D3D12 (avoiding NVIDIA boot shader-compile deadlocks) and keeps vanilla 1st-person phone active whenever the overlay or capture is unavailable.
- **In-Game Settings UI** — open VISE's overlay (`Insert` / `F2`) -> **Registered UI Tabs -> Phone2D** to adjust scale, margins, capture FPS, and toggles live and save directly to `Phone2D.ini`.
- **Native VISE GameUI Integration** — syncs `vise.gameui.phone.screen_rect` to the 2D phone while open (so VISE Luau phone apps align onto the 2D phone screen) and displays native GTA VI HUD toast notifications on toggle.
- **Native 3rd-person camera & controls** — keeps GTA VI's own 3rd-person camera and movement while the phone is out (no scripted-camera hacks, no fade-to-black).
- **Camera app & 1st-person aware** — still lets the Camera app (CellCam) use 1st person, stays out of the way when you open the phone while already in 1st person (including Kerosene First Person), and hands back to 1st person if you switch views with the phone out.
- **Story-phone safe** — waits for a real (non-black) phone frame before sliding up, so scripted character phone moments never pop up a blank screen.
- **Live config hot-reload & toggle** — edit `Phone2D.ini` (polled off the script thread) or use the `Insert` overlay UI for instant updates; press `F6` (configurable) to enable/disable and immediately restore original game bytes.

## Requirements

- **GTA VI** version `1.0.2.1` running on **VODKA** (Windows x64)
- **VISE** `0.9.0+` recommended (compatible with `0.6.2+`, requires `enable_overlay = true` in `vise.ini`)

## Install

1. Download or build `Phone2D.asi` (`cargo build --release`, then rename `target/release/phone2d.dll` to `Phone2D.asi`).
2. Copy `Phone2D.asi` into your VODKA `plugins/` folder (next to other VISE `.asi` plugins).
3. Launch the game. `plugins/Phone2D.ini` is created automatically on first run.

### Uninstall

Delete `plugins/Phone2D.asi` (and optionally `plugins/Phone2D.ini` and `plugins/Phone2D.log`).

## Configuration (`plugins/Phone2D.ini`)

Changes hot-reload live in-game — no restart needed.

```ini
[Phone2D]
enabled = true
keep_third_person = true
allow_camera_app_first_person = true
always_show_in_first_person = false
phone_scale = 0.44          ; 0.20 .. 0.85 (fraction of game window height)
margin_right = 44           ; pixels from right edge (0 .. 1000)
margin_bottom = 36          ; pixels from bottom edge (0 .. 1000)
toggle_key = 0x75           ; virtual-key code (0x75 = F6, 0 = disabled)
debug_log = false
capture_fps = 30            ; 5 .. 60 (phone screen refresh rate while open)
perf_log = false            ; periodic performance counters in Phone2D.log
```

## Compatibility & Troubleshooting

- **Offline / story mode only.** Do not use with online clients.
- **PandaMart (`phonemod-v3.1+` / `v5.2+` / `v7+`) & VISE Phone Folder:** Compatible — Phone2D captures after the original D3D12 `Barrier` call with self-wrap guards for copied command-list vtables, so PandaMart's icon and shop pages appear on the 2D phone regardless of hook order.
- **Kerosene (`Kerosene.asi`):** Compatible — Phone2D's UI lives inside VISE's `Insert`/`F2` overlay (no conflict with Kerosene's `F4` menu) and respects Kerosene's 1st-person toggle.
- **ViceGarage app:** Compatible — the app draws its own 690×1206 screen instead of using the phone's texture; Phone2D shows that screen while the app is open.
- **Pause menu:** The 2D phone hides while the game is paused and comes back afterwards.
- **Logs:** Check `plugins/Phone2D.log` if the overlay or patches fail to initialize. Signature verification runs before any bytes are patched; if a different game build is detected, Phone2D refuses to patch and logs the mismatch.

## Building from Source

Requires the Rust toolchain (`msvc` target on Windows):

```powershell
cargo build --release
Copy-Item target\release\phone2d.dll "<vodka-win64>\plugins\Phone2D.asi"
```

## Credits

- **VISE / ViceHook** for the GTA VI script & native hook runtime.
- Rust `windows` and `windows-sys` crates.
- Built with AI assistance using Google Antigravity.

## License

[MIT](LICENSE)
