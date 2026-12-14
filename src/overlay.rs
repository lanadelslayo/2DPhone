//! GTA V-style 2D smartphone overlay window (bottom-right of the game window).
//!
//! Uses a click-through, topmost, non-activating `UpdateLayeredWindow` owned by
//! the game's main `HWND`, so it never conflicts with Streamline/DLSS Frame
//! Generation or VISE's own D3D12 Present hook.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, ClientToScreen,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, HBITMAP, HDC,
    HGDIOBJ, SelectObject,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, EnumWindows, GWLP_HWNDPARENT, GetClientRect,
    GetForegroundWindow, GetWindowThreadProcessId, IsWindow, IsWindowVisible, MSG, PM_REMOVE,
    PeekMessageW, PostMessageW, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SetWindowLongPtrW,
    ShowWindow, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::capture::{self, PHONE_H, PHONE_W};
use crate::config;
use crate::{SHOW_2D_PHONE, USER_ENABLED, log, perf, vicehook};

static GAME_HWND: AtomicUsize = AtomicUsize::new(0);
static HAS_GAME: AtomicBool = AtomicBool::new(false);

pub fn has_game_window() -> bool {
    HAS_GAME.load(Ordering::Relaxed)
}

pub fn start() {
    let _ = std::thread::Builder::new()
        .name("phone2d-overlay".into())
        .spawn(window_thread);
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    const WM_CLOSE: u32 = 0x0010;
    const WM_SYSCOMMAND: u32 = 0x0112;
    const SC_CLOSE: usize = 0xF060;
    if msg == WM_CLOSE || (msg == WM_SYSCOMMAND && (w & 0xfff0) == SC_CLOSE) {
        let game = GAME_HWND.load(Ordering::Relaxed);
        if game != 0 {
            unsafe { PostMessageW(game as HWND, WM_SYSCOMMAND, SC_CLOSE, 0) };
        }
        return 0;
    }
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

fn enum_game_window(ours: HWND) -> Option<HWND> {
    struct Find {
        ours: HWND,
        best: Option<(i64, HWND)>,
    }
    unsafe extern "system" fn each(hwnd: HWND, data: LPARAM) -> i32 {
        let f = unsafe { &mut *(data as *mut Find) };
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == GetCurrentProcessId() && hwnd != f.ours && IsWindowVisible(hwnd) != 0 {
                let mut r: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut r);
                let area = i64::from(r.right - r.left) * i64::from(r.bottom - r.top);
                if area >= 640 * 360 && f.best.is_none_or(|(a, _)| area > a) {
                    f.best = Some((area, hwnd));
                }
            }
        }
        1
    }
    let mut f = Find { ours, best: None };
    unsafe { EnumWindows(Some(each), &mut f as *mut Find as LPARAM) };
    f.best.map(|(_, h)| h)
}

/// Caches the game's main window so `EnumWindows` only runs when the cached
/// handle goes stale (at most every 500 ms) or every 5 s as a re-check.
struct GameCache {
    hwnd: usize,
    last_enum: Option<Instant>,
}

fn find_game_rect(ours: HWND, cache: &mut GameCache) -> Option<RECT> {
    let valid = cache.hwnd != 0
        && unsafe { IsWindow(cache.hwnd as HWND) } != 0
        && unsafe { IsWindowVisible(cache.hwnd as HWND) } != 0;
    let since = cache.last_enum.map(|t| t.elapsed());
    let due = match since {
        None => true,
        Some(d) if !valid => d >= Duration::from_millis(500),
        Some(d) => d >= Duration::from_secs(5),
    };
    if due {
        cache.last_enum = Some(Instant::now());
        if let Some(h) = enum_game_window(ours) {
            cache.hwnd = h as usize;
        } else if !valid {
            cache.hwnd = 0;
        }
    } else if !valid {
        return None;
    }
    if cache.hwnd == 0 {
        return None;
    }
    let hwnd = cache.hwnd as HWND;
    HAS_GAME.store(true, Ordering::Relaxed);
    if GAME_HWND.swap(hwnd as usize, Ordering::Relaxed) != hwnd as usize {
        unsafe { SetWindowLongPtrW(ours, GWLP_HWNDPARENT, hwnd as isize) };
    }
    let mut r: RECT = unsafe { std::mem::zeroed() };
    let mut p = POINT { x: 0, y: 0 };
    unsafe {
        GetClientRect(hwnd, &mut r);
        ClientToScreen(hwnd, &mut p);
    }
    Some(RECT {
        left: p.x,
        top: p.y,
        right: p.x + r.right,
        bottom: p.y + r.bottom,
    })
}

/// Precomputed smartphone chassis/bezel geometry, base BGRA pixels, and
/// fixed-point bilinear sample tables for fast integer compositing.
struct PhoneFrame {
    win_w: i32,
    win_h: i32,
    scr_x: i32,
    scr_y: i32,
    scr_w: i32,
    scr_h: i32,
    /// Premultiplied BGRA bezel + shadow (transparent outside phone).
    base: Vec<u32>,
    /// Per-pixel screen mask alpha (0..255) inside the screen rectangle.
    screen_alpha: Vec<u8>,
    /// Precomputed X sample offsets `(x0*4, x1*4, wx_256)` for each screen column.
    x_lut: Vec<(usize, usize, u32)>,
    /// Precomputed Y row byte offsets `(y0*src_w*4, y1*src_w*4, wy_256)` for each screen row.
    y_lut: Vec<(usize, usize, u32)>,
}

fn sdf_round_rect(px: f32, py: f32, cx: f32, cy: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let dx = (px - cx).abs() - (hw - r);
    let dy = (py - cy).abs() - (hh - r);
    let out = (dx.max(0.0).hypot(dy.max(0.0))) - r;
    let ins = dx.max(dy).min(0.0);
    out + ins
}

fn premul_bgra(r: u8, g: u8, b: u8, a: u8) -> u32 {
    let af = u32::from(a);
    let pr = (u32::from(r) * af + 127) / 255;
    let pg = (u32::from(g) * af + 127) / 255;
    let pb = (u32::from(b) * af + 127) / 255;
    (af << 24) | (pr << 16) | (pg << 8) | pb
}

fn build_frame(phone_h: i32) -> PhoneFrame {
    let phone_h = phone_h.clamp(240, 1200);
    let bezel = (phone_h as f32 * 0.024).round().max(6.0) as i32;
    let top_chin = (phone_h as f32 * 0.036).round().max(10.0) as i32;
    let bot_chin = (phone_h as f32 * 0.032).round().max(8.0) as i32;
    let scr_h = (phone_h - top_chin - bot_chin).max(128);
    let scr_w = (scr_h / 2).max(64);
    let body_w = scr_w + bezel * 2;
    let body_h = scr_h + top_chin + bot_chin;
    let shadow_pad = 16;
    let win_w = body_w + shadow_pad * 2;
    let win_h = body_h + shadow_pad * 2;

    let body_x = shadow_pad as f32;
    let body_y = shadow_pad as f32;
    let cx = body_x + body_w as f32 * 0.5;
    let cy = body_y + body_h as f32 * 0.5;
    let hw = body_w as f32 * 0.5;
    let hh = body_h as f32 * 0.5;
    let outer_r = (body_w as f32 * 0.12).clamp(16.0, 42.0);

    let scr_x = shadow_pad + bezel;
    let scr_y = shadow_pad + top_chin;
    let scx = scr_x as f32 + scr_w as f32 * 0.5;
    let scy = scr_y as f32 + scr_h as f32 * 0.5;
    let shw = scr_w as f32 * 0.5;
    let shh = scr_h as f32 * 0.5;
    let inner_r = (outer_r - bezel as f32 * 0.7).max(8.0);

    let mut base = vec![0u32; (win_w * win_h) as usize];
    let mut screen_alpha = vec![0u8; (scr_w * scr_h) as usize];

    for y in 0..win_h {
        let py = y as f32 + 0.5;
        for x in 0..win_w {
            let px = x as f32 + 0.5;
            let d_body = sdf_round_rect(px, py, cx, cy, hw, hh, outer_r);
            let d_shadow = sdf_round_rect(px, py - 4.0, cx, cy, hw, hh, outer_r);

            let mut px_val = 0u32;
            if d_body <= 1.0 {
                let cov = (0.5 - d_body).clamp(0.0, 1.0);
                // Subtle titanium rim highlight near outer edge
                let rim = (-d_body).clamp(0.0, 2.5) / 2.5;
                let base_r = (58.0 * (1.0 - rim) + 18.0 * rim) as u8;
                let base_g = (62.0 * (1.0 - rim) + 20.0 * rim) as u8;
                let base_b = (68.0 * (1.0 - rim) + 24.0 * rim) as u8;
                let a = (cov * 250.0).round() as u8;
                px_val = premul_bgra(base_r, base_g, base_b, a);
            } else if d_shadow < shadow_pad as f32 {
                let t = (1.0 - (d_shadow / shadow_pad as f32).clamp(0.0, 1.0)).powi(2);
                let a = (t * 115.0).round() as u8;
                px_val = premul_bgra(0, 0, 0, a);
            }

            // Speaker pill at top bezel
            let sp_cx = cx;
            let sp_cy = body_y + top_chin as f32 * 0.5;
            let sp_hw = (body_w as f32 * 0.14).max(16.0);
            let sp_hh = 2.5f32;
            let d_sp = sdf_round_rect(px, py, sp_cx, sp_cy, sp_hw, sp_hh, sp_hh);
            if d_sp <= 0.5 {
                px_val = premul_bgra(42, 46, 52, 255);
            }

            // Subtle home bar indicator at bottom chin
            let hb_cy = body_y + body_h as f32 - bot_chin as f32 * 0.5;
            let hb_hw = (body_w as f32 * 0.18).max(20.0);
            let d_hb = sdf_round_rect(px, py, cx, hb_cy, hb_hw, 2.0, 2.0);
            if d_hb <= 0.5 {
                px_val = premul_bgra(60, 64, 72, 240);
            }

            base[(y * win_w + x) as usize] = px_val;
        }
    }

    for y in 0..scr_h {
        let py = (scr_y + y) as f32 + 0.5;
        for x in 0..scr_w {
            let px = (scr_x + x) as f32 + 0.5;
            let d = sdf_round_rect(px, py, scx, scy, shw, shh, inner_r);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            screen_alpha[(y * scr_w + x) as usize] = (cov * 255.0).round() as u8;
        }
    }

    let (src_w, src_h) = (PHONE_W as usize, PHONE_H as usize);
    let x_lut: Vec<(usize, usize, u32)> = (0..scr_w as usize)
        .map(|x| {
            let fx = (x as f32 + 0.5) * (src_w as f32 / scr_w as f32) - 0.5;
            let x0 = (fx.floor().max(0.0) as usize).min(src_w - 1);
            let x1 = (x0 + 1).min(src_w - 1);
            let wx = ((fx - x0 as f32).clamp(0.0, 1.0) * 256.0).round() as u32;
            (x0 * 4, x1 * 4, wx.min(256))
        })
        .collect();
    let y_lut: Vec<(usize, usize, u32)> = (0..scr_h as usize)
        .map(|y| {
            let fy = (y as f32 + 0.5) * (src_h as f32 / scr_h as f32) - 0.5;
            let y0 = (fy.floor().max(0.0) as usize).min(src_h - 1);
            let y1 = (y0 + 1).min(src_h - 1);
            let wy = ((fy - y0 as f32).clamp(0.0, 1.0) * 256.0).round() as u32;
            (y0 * src_w * 4, y1 * src_w * 4, wy.min(256))
        })
        .collect();

    PhoneFrame {
        win_w,
        win_h,
        scr_x,
        scr_y,
        scr_w,
        scr_h,
        base,
        screen_alpha,
        x_lut,
        y_lut,
    }
}

fn composite(frame: &PhoneFrame, rgba: Option<&[u8]>, out: &mut Vec<u32>) {
    if out.len() != frame.base.len() {
        out.clear();
        out.extend_from_slice(&frame.base);
    }

    let (sw, sh) = (frame.scr_w as usize, frame.scr_h as usize);
    let win_w = frame.win_w as usize;
    let scr_x = frame.scr_x as usize;
    let scr_y = frame.scr_y as usize;

    for y in 0..sh {
        let (row0, row1, wy) = frame.y_lut[y];
        let wy0 = 256 - wy;
        let dst_row = (scr_y + y) * win_w + scr_x;
        let mask_row = &frame.screen_alpha[y * sw..(y + 1) * sw];
        let out_row = &mut out[dst_row..dst_row + sw];
        let base_row = &frame.base[dst_row..dst_row + sw];

        if let Some(buf) = rgba {
            for x in 0..sw {
                let mask = mask_row[x];
                if mask == 0 {
                    continue;
                }
                let (x0, x1, wx) = frame.x_lut[x];
                let wx0 = 256 - wx;
                let w00 = wx0 * wy0;
                let w10 = wx * wy0;
                let w01 = wx0 * wy;
                let w11 = wx * wy;

                let o00 = row0 + x0;
                let o10 = row0 + x1;
                let o01 = row1 + x0;
                let o11 = row1 + x1;

                let r = (u32::from(buf[o00]) * w00
                    + u32::from(buf[o10]) * w10
                    + u32::from(buf[o01]) * w01
                    + u32::from(buf[o11]) * w11
                    + 32768)
                    >> 16;
                let g = (u32::from(buf[o00 + 1]) * w00
                    + u32::from(buf[o10 + 1]) * w10
                    + u32::from(buf[o01 + 1]) * w01
                    + u32::from(buf[o11 + 1]) * w11
                    + 32768)
                    >> 16;
                let b = (u32::from(buf[o00 + 2]) * w00
                    + u32::from(buf[o10 + 2]) * w10
                    + u32::from(buf[o01 + 2]) * w01
                    + u32::from(buf[o11 + 2]) * w11
                    + 32768)
                    >> 16;

                if mask == 255 {
                    out_row[x] = (0xffu32 << 24) | (r << 16) | (g << 8) | b;
                } else {
                    let bg = base_row[x];
                    let a = u32::from(mask);
                    let ia = 255 - a;
                    let br = (bg >> 16) & 0xff;
                    let bgc = (bg >> 8) & 0xff;
                    let bb = bg & 0xff;
                    let ba = (bg >> 24) & 0xff;
                    let nr = (r * a + br * ia) / 255;
                    let ng = (g * a + bgc * ia) / 255;
                    let nb = (b * a + bb * ia) / 255;
                    let na = a + (ba * ia) / 255;
                    out_row[x] = (na << 24) | (nr << 16) | (ng << 8) | nb;
                }
            }
        } else {
            for x in 0..sw {
                let mask = mask_row[x];
                if mask == 0 {
                    continue;
                }
                let (r, g, b) = (16u32, 20u32, 26u32);
                if mask == 255 {
                    out_row[x] = (0xffu32 << 24) | (r << 16) | (g << 8) | b;
                } else {
                    let bg = base_row[x];
                    let a = u32::from(mask);
                    let ia = 255 - a;
                    let br = (bg >> 16) & 0xff;
                    let bgc = (bg >> 8) & 0xff;
                    let bb = bg & 0xff;
                    let ba = (bg >> 24) & 0xff;
                    let nr = (r * a + br * ia) / 255;
                    let ng = (g * a + bgc * ia) / 255;
                    let nb = (b * a + bb * ia) / 255;
                    let na = a + (ba * ia) / 255;
                    out_row[x] = (na << 24) | (nr << 16) | (ng << 8) | nb;
                }
            }
        }
    }
}

/// Persistent 32-bit DIB + memory DC reused by every `UpdateLayeredWindow` call.
struct Surface {
    dc: HDC,
    dib: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
    w: i32,
    h: i32,
}

impl Surface {
    fn new(w: i32, h: i32) -> Option<Self> {
        unsafe {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            if dc.is_null() {
                return None;
            }
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let dib =
                CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            if dib.is_null() || bits.is_null() {
                DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, dib);
            Some(Self { dc, dib, old, bits: bits.cast(), w, h })
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.dib);
            DeleteDC(self.dc);
        }
    }
}

fn present_layered(
    hwnd: HWND,
    surface: &mut Option<Surface>,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    px: Option<&[u32]>,
) {
    if surface.as_ref().is_none_or(|s| s.w != w || s.h != h) {
        *surface = Surface::new(w, h);
    }
    let Some(s) = surface.as_ref() else { return };
    unsafe {
        // Only copy pixels when they changed; a pure move reuses the DIB as is.
        if let Some(px) = px {
            let n = px.len().min((w * h) as usize);
            std::ptr::copy_nonoverlapping(px.as_ptr(), s.bits, n);
        }
        let at = POINT { x, y };
        let size = SIZE { cx: w, cy: h };
        let from = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        UpdateLayeredWindow(
            hwnd,
            std::ptr::null_mut(),
            &at,
            &size,
            s.dc,
            &from,
            0,
            &blend,
            ULW_ALPHA,
        );
    }
    perf::PRESENTS.fetch_add(1, Ordering::Relaxed);
}

fn window_thread() {
    let class = wide("Phone2D-Overlay");
    let hwnd = unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: module,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            module,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        log::warn("overlay: failed to create layered window");
        return;
    }

    let mut frame: Option<PhoneFrame> = None;
    let mut pixels: Vec<u32> = Vec::new();
    let mut capture_buf: Vec<u8> = Vec::new();
    let mut surface: Option<Surface> = None;
    let mut cache = GameCache { hwnd: 0, last_enum: None };
    let mut reporter = perf::Reporter::new();
    let mut visible = false;
    let mut anim: f32 = 0.0; // 0.0 hidden, 1.0 fully shown
    let mut last_tick = Instant::now();
    let mut cur_gen: u64 = 0;
    let mut last_gen: u64 = 0;
    let mut last_poll = Instant::now();
    let mut last_pos: Option<(i32, i32)> = None;
    let mut was_eligible = false;
    let mut key_was_down = false;

    loop {
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let work_start = Instant::now();

        // Hot-reload Phone2D.ini if modified on disk (e.g. phone_scale / margins)
        let cfg = config::poll_reload();
        reporter.tick(cfg.perf_log);

        // Toggle hotkey edge detection (default F6)
        if cfg.toggle_key > 0 {
            let down = (unsafe { GetAsyncKeyState(cfg.toggle_key) } as u16 & 0x8000) != 0;
            if down && !key_was_down {
                let now_on = !USER_ENABLED.fetch_xor(true, Ordering::AcqRel);
                log::info(&format!("hotkey toggled Phone2D -> enabled={now_on}"));
                vicehook::vise_log(&format!("Phone2D: enabled={now_on}"));
            }
            key_was_down = down;
        }

        let dt = last_tick.elapsed().as_secs_f32().min(0.05);
        last_tick = Instant::now();

        let game_focused = {
            let g = GAME_HWND.load(Ordering::Relaxed);
            g != 0 && unsafe { GetForegroundWindow() } as usize == g
        };
        // Poll the GPU readback while the phone is out (even while hidden) and only
        // show the 2D phone once the real phone screen has content. Scripted story
        // phone use that never yields a frame keeps the 2D phone hidden instead of black.
        let eligible = SHOW_2D_PHONE.load(Ordering::Acquire);
        if eligible && !was_eligible {
            cur_gen = 0;
            last_gen = 0;
        }
        was_eligible = eligible;
        // Read back at most once per capture interval (capture_fps), and skip when alt-tabbed.
        if eligible
            && game_focused
            && last_poll.elapsed() >= Duration::from_millis(capture::capture_interval_ms())
        {
            last_poll = Instant::now();
            if let Some(g) = capture::poll_into(&mut capture_buf) {
                cur_gen = g;
            }
        }
        let has_content = !capture::installed() || capture::has_content();
        let want = eligible && game_focused && has_content;
        let speed = 5.0; // ~200 ms slide animation
        let prev_anim = anim;
        if want {
            anim = (anim + dt * speed).min(1.0);
        } else if !game_focused {
            anim = 0.0;
        } else {
            anim = (anim - dt * speed).max(0.0);
        }

        if anim <= 0.001 {
            if visible {
                unsafe { ShowWindow(hwnd, SW_HIDE) };
                visible = false;
                last_pos = None;
            }
            if !eligible {
                cur_gen = 0;
                last_gen = 0;
                surface = None;
            }
            // Still discover game window while hidden so D3D12 hook can install.
            let _ = find_game_rect(hwnd, &mut cache);
            perf::OVERLAY_NS.fetch_add(perf::ns_since(work_start), Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(if eligible { 16 } else { 33 }));
            continue;
        }

        if let Some(game) = find_game_rect(hwnd, &mut cache) {
            let game_h = (game.bottom - game.top).max(360);
            let target_phone_h = ((game_h as f32) * cfg.phone_scale).round() as i32;
            let rebuild = frame
                .as_ref()
                .is_none_or(|f| (f.win_h - 32 - target_phone_h).abs() > 2);
            if rebuild {
                frame = Some(build_frame(target_phone_h));
                pixels.clear();
                last_gen = 0;
            }

            if let Some(f) = frame.as_ref() {
                let mut dirty = false;
                if cur_gen != 0 && !capture_buf.is_empty() {
                    if cur_gen != last_gen || pixels.is_empty() {
                        composite(f, Some(&capture_buf), &mut pixels);
                        last_gen = cur_gen;
                        dirty = true;
                    }
                } else if pixels.is_empty() {
                    composite(f, None, &mut pixels);
                    dirty = true;
                }
                // Ease-out cubic slide up from below the bottom-right corner
                let eased = 1.0 - (1.0 - anim).powi(3);
                let slide_offset = ((1.0 - eased) * (f.win_h as f32 + cfg.margin_bottom as f32)).round() as i32;
                let x = game.right - f.win_w - cfg.margin_right + 16;
                let y = game.bottom - f.win_h - cfg.margin_bottom + 16 + slide_offset;
                let moved = last_pos != Some((x, y));
                let resized = surface.as_ref().is_none_or(|s| s.w != f.win_w || s.h != f.win_h);
                if !visible || dirty || moved || resized {
                    let px = if dirty || resized || !visible { Some(pixels.as_slice()) } else { None };
                    present_layered(hwnd, &mut surface, x, y, f.win_w, f.win_h, px);
                    last_pos = Some((x, y));
                    if !visible {
                        unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
                        visible = true;
                    }
                }
            }
        }

        perf::OVERLAY_NS.fetch_add(perf::ns_since(work_start), Ordering::Relaxed);
        let animating = (anim - prev_anim).abs() > 0.0001 || (anim > 0.0 && anim < 1.0);
        std::thread::sleep(Duration::from_millis(if animating { 16 } else { 20 }));
    }
}
