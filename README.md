# Phone2D

GTA V-style 2D third-person smartphone HUD and native third-person camera keeper for **GTA VI (1.0.2.1)** on VODKA via **VISE**.

Stops the game from forcing you into first person (with a fade-to-black) whenever you open your phone in third person, while mirroring the live phone screen in a sleek 2D overlay in the bottom-right corner.

## Features

- **Native 3rd-person camera & controls** — keeps GTA VI's own 3rd-person camera and movement while the phone is out (no scripted-camera hacks, no fade-to-black).
- **Live GPU phone capture** — captures the game's 512×1024 phone render target via D3D12 `Barrier` hooks and renders it in a slide-up/slide-down 2D smartphone bezel.
- **Camera app & 1st-person aware** — still lets the Camera app (CellCam) use 1st person, stays out of the way when you open the phone while already in 1st person, and hands back to 1st person if you switch views with the phone out.
- **Story-phone safe** — waits for a real (non-black) phone frame before sliding up, so scripted character phone moments never pop up a blank screen.
- **Live config hot-reload** — edit `Phone2D.ini` (scale, margins, toggles) and changes apply in-game within 0.5 s without restarting.
- **Live toggle** — press `F6` (configurable) to enable/disable and immediately restore original game bytes.

## Requirements

- **GTA VI** version `1.0.2.1` running on **VODKA** (Windows x64)
- **VISE** `0.5.0+` (`ViceHook.dll` loaded)

## Install

1. Download or build `Phone2D.asi` (`cargo build --release`, then rename `target/release/phone2d.dll` to `Phone2D.asi`).
2. Copy `Phone2D.asi` into your VODKA `plugins/` folder (next to `ViceHook.dll` / other `.asi` plugins).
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
margin_right = 44           ; pixels from right edge
margin_bottom = 36          ; pixels from bottom edge
toggle_key = 0x75           ; virtual-key code (0x75 = F6, 0 = disabled)
debug_log = false
capture_fps = 30            ; 5 .. 60 (phone screen refresh rate while open)
perf_log = false            ; periodic performance counters in Phone2D.log
```

## Compatibility & Troubleshooting

- **Offline / story mode only.** Do not use with online clients.
- **PandaMart (`phonemod-v3.1+`):** Compatible — Phone2D hooks D3D12 `Barrier` early and captures after the original barrier call so PandaMart's icon and shop pages appear on the 2D phone.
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
