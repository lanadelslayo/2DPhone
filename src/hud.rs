//! GPU-rendered 2D smartphone HUD & live in-game settings panel via VISE's
//! `Dx12ImGuiOverlay` (`ViseUiDrawBridge`).
//!
//! Replaces the legacy Win32 layered window + GDI DIB + CPU bilinear scaler:
//! - Renders directly inside the game's DX12 swapchain (works in exclusive
//!   fullscreen, HDR, DLSS/FSR Frame Generation, and never floats over other
//!   windows on Alt+Tab).
//! - Streams the captured 512x1024 phone texture into a live DX12 GPU canvas
//!   (`create_canvas` / `update_canvas` / `draw_canvas`) with hardware bilinear
//!   filtering and precomputed anti-aliased rounded screen corners.
//! - Exposes an inline **Phone2D** settings tab inside VISE's `Insert`/`F2`
//!   overlay window for live scale/margin/FPS tweaking and saving to `Phone2D.ini`.

use std::ffi::CString;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::capture::{self, PHONE_H, PHONE_W};
use crate::config::{self, Config};
use crate::vise_abi::{self, ViseDrawApiV1, ViseUiDrawBridge};
use crate::{SHOW_2D_PHONE, USER_ENABLED, log, perf};

static OVERLAY_READY: AtomicBool = AtomicBool::new(false);
static CANVAS_ID: AtomicU32 = AtomicU32::new(0);
static ACTIVE_SCREEN_RECT: Mutex<Option<[f32; 4]>> = Mutex::new(None);

pub fn overlay_ready() -> bool {
    OVERLAY_READY.load(Ordering::Acquire)
}

/// Normalized `(x, y, w, h)` screen rectangle of our 2D phone while visible,
/// so `runtime.rs` can keep `vise.gameui.phone.screen_rect` synced for VISE
/// custom phone apps (`PhoneApp`).
pub fn active_screen_rect() -> Option<[f32; 4]> {
    *ACTIVE_SCREEN_RECT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Precomputed corner alpha mask for the 512x1024 phone screen texture:
/// only pixels in the 4 rounded corners need alpha < 255.
struct CornerMask {
    /// `(pixel_index_u32, alpha_u8)` for pixels where `alpha < 255`.
    entries: Vec<(usize, u8)>,
}

fn corner_mask() -> &'static CornerMask {
    static MASK: OnceLock<CornerMask> = OnceLock::new();
    MASK.get_or_init(|| {
        let (w, h) = (PHONE_W as usize, PHONE_H as usize);
        let r = 46.0f32; // matches phone bezel inner corner radius at 512x1024
        let cx = w as f32 * 0.5;
        let cy = h as f32 * 0.5;
        let hw = cx;
        let hh = cy;
        let band = (r.ceil() as usize + 2).min(h / 2);
        let mut entries = Vec::with_capacity(band * band * 4);
        for y in (0..band).chain((h - band)..h) {
            let py = y as f32 + 0.5;
            for x in (0..band).chain((w - band)..w) {
                let px = x as f32 + 0.5;
                let dx = (px - cx).abs() - (hw - r);
                let dy = (py - cy).abs() - (hh - r);
                let d = dx.max(0.0).hypot(dy.max(0.0)) - r + dx.max(dy).min(0.0);
                let cov = (0.5 - d).clamp(0.0, 1.0);
                let a = (cov * 255.0).round() as u8;
                if a < 255 {
                    entries.push((y * w + x, a));
                }
            }
        }
        CornerMask { entries }
    })
}

/// Forces opaque alpha across the 512x1024 RGBA8 buffer and punches anti-aliased
/// rounded corners into the 4 corner bands (~0.06 ms total in release).
fn apply_opaque_rounded_alpha(rgba: &mut [u8]) {
    let expected = (PHONE_W as usize) * (PHONE_H as usize) * 4;
    if rgba.len() < expected {
        return;
    }
    // Fast opaque pass (RGBA8 little-endian: byte 3 is high byte of u32).
    let (prefix, words, suffix) = unsafe { rgba[..expected].align_to_mut::<u32>() };
    if prefix.is_empty() && suffix.is_empty() {
        for px in words.iter_mut() {
            *px |= 0xFF00_0000;
        }
    } else {
        for px in rgba[..expected].chunks_exact_mut(4) {
            px[3] = 255;
        }
    }
    for &(idx, a) in &corner_mask().entries {
        rgba[idx * 4 + 3] = a;
    }
}

struct HudState {
    anim: f32,
    last_frame: Instant,
    last_poll: Instant,
    staging: Vec<u8>,
    has_frame: bool,
    was_eligible: bool,
    cfg: Config,
    cfg_gen: u64,
}

impl HudState {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            anim: 0.0,
            last_frame: now,
            last_poll: now,
            staging: Vec::new(),
            has_frame: false,
            was_eligible: false,
            cfg: config::current(),
            cfg_gen: config::generation(),
        }
    }
}

static HUD: OnceLock<Mutex<HudState>> = OnceLock::new();

fn hud_state() -> &'static Mutex<HudState> {
    HUD.get_or_init(|| Mutex::new(HudState::new()))
}

fn ensure_canvas(bridge: &ViseUiDrawBridge) -> u32 {
    let id = CANVAS_ID.load(Ordering::Acquire);
    if id != 0 {
        return id;
    }
    let Some(create) = bridge.create_canvas else {
        return 0;
    };
    let created = unsafe { create(bridge.ctx, PHONE_W, PHONE_H) };
    if created != 0 {
        CANVAS_ID.store(created, Ordering::Release);
        log::info(&format!(
            "hud: created VISE DX12 live canvas #{created} ({PHONE_W}x{PHONE_H})"
        ));
    }
    created
}

/// Called every rendered frame on VISE's DX12 overlay render thread via `host->register_hud`.
pub unsafe extern "C" fn on_hud(_user: *mut std::ffi::c_void, draw: *const ViseDrawApiV1) {
    if draw.is_null() {
        return;
    }
    let draw = unsafe { &*draw };
    let (vw, vh) = (draw.viewport_width, draw.viewport_height);
    if vw < 64.0 || vh < 64.0 {
        return;
    }
    if !OVERLAY_READY.swap(true, Ordering::AcqRel) {
        log::info(&format!(
            "hud: VISE DX12 overlay active (viewport {vw:.0}x{vh:.0})"
        ));
    }

    let t0 = Instant::now();
    let Ok(mut st) = hud_state().try_lock() else {
        return;
    };

    let gen_now = config::generation();
    if gen_now != st.cfg_gen {
        st.cfg = config::current();
        st.cfg_gen = gen_now;
    }

    let dt = st.last_frame.elapsed().as_secs_f32().clamp(0.0, 0.05);
    st.last_frame = Instant::now();

    let eligible = SHOW_2D_PHONE.load(Ordering::Acquire);
    if eligible && !st.was_eligible {
        st.has_frame = false;
    }
    st.was_eligible = eligible;

    let Some(bridge) = vise_abi::ui_bridge() else {
        return;
    };

    // Poll settled D3D12 readback at capture_fps and push directly to VISE's GPU canvas.
    if eligible
        && st.last_poll.elapsed() >= Duration::from_millis(capture::capture_interval_ms())
    {
        st.last_poll = Instant::now();
        if capture::poll_into(&mut st.staging).is_some() {
            apply_opaque_rounded_alpha(&mut st.staging);
            let canvas_id = ensure_canvas(bridge);
            if canvas_id != 0 {
                if let Some(update) = bridge.update_canvas {
                    let ok = unsafe {
                        update(
                            bridge.ctx,
                            canvas_id,
                            st.staging.as_ptr(),
                            st.staging.len(),
                            PHONE_W * 4,
                        )
                    };
                    if ok != 0 {
                        st.has_frame = true;
                    }
                }
            }
        }
    }

    let has_content = !capture::installed() || capture::has_content();
    let want = eligible && has_content;
    let speed = 5.5f32; // ~180 ms slide animation
    if want {
        st.anim = (st.anim + dt * speed).min(1.0);
    } else {
        st.anim = (st.anim - dt * speed).max(0.0);
    }

    if st.anim <= 0.001 {
        if !eligible {
            st.has_frame = false;
        }
        if let Ok(mut slot) = ACTIVE_SCREEN_RECT.try_lock() {
            *slot = None;
        }
        perf::OVERLAY_NS.fetch_add(perf::ns_since(t0), Ordering::Relaxed);
        return;
    }

    // Smartphone geometry in viewport pixels (matches v0.3.x visual proportions).
    let phone_h = (vh * st.cfg.phone_scale).clamp(240.0, (vh - 32.0).max(240.0));
    let bezel = (phone_h * 0.024).round().max(6.0);
    let top_chin = (phone_h * 0.036).round().max(10.0);
    let bot_chin = (phone_h * 0.032).round().max(8.0);
    let scr_h = (phone_h - top_chin - bot_chin).max(128.0);
    let scr_w = (scr_h * 0.5).max(64.0);
    let body_w = scr_w + bezel * 2.0;
    let body_h = scr_h + top_chin + bot_chin;
    let outer_r = (body_w * 0.12).clamp(16.0, 42.0);
    let inner_r = (outer_r - bezel * 0.7).max(8.0);

    // Cubic ease-out slide up from below the bottom-right corner.
    let eased = 1.0 - (1.0 - st.anim).powi(3);
    let slide_offset = (1.0 - eased) * (body_h + st.cfg.margin_bottom as f32 + 24.0);
    let body_x = vw - body_w - st.cfg.margin_right as f32;
    let body_y = vh - body_h - st.cfg.margin_bottom as f32 + slide_offset;
    let scr_x = body_x + bezel;
    let scr_y = body_y + top_chin;

    // Publish normalized screen rect once mostly slid in so VISE PhoneApps align here.
    if let Ok(mut slot) = ACTIVE_SCREEN_RECT.try_lock() {
        if want && st.anim > 0.9 {
            let nx = (scr_x / vw).clamp(0.0, 0.99);
            let ny = (scr_y / vh).clamp(0.0, 0.99);
            let nw = (scr_w / vw).clamp(0.01, 1.0 - nx);
            let nh = (scr_h / vh).clamp(0.01, 1.0 - ny);
            *slot = Some([nx, ny, nw, nh]);
        } else {
            *slot = None;
        }
    }

    let Some(rect) = bridge.draw_rect else { return };
    let Some(outline) = bridge.draw_rect_outline else {
        return;
    };

    unsafe {
        // Layered soft drop shadow behind chassis.
        for (pad, alpha) in [(12.0f32, 0.10f32), (7.0, 0.16), (3.0, 0.24)] {
            rect(
                bridge.ctx,
                body_x - pad,
                body_y - pad + 4.0,
                body_w + pad * 2.0,
                body_h + pad * 2.0,
                0.0,
                0.0,
                0.0,
                alpha,
                outer_r + pad * 0.5,
            );
        }

        // Matte charcoal smartphone chassis + subtle titanium outer rim.
        rect(
            bridge.ctx,
            body_x,
            body_y,
            body_w,
            body_h,
            0.075,
            0.082,
            0.098,
            0.98,
            outer_r,
        );
        outline(
            bridge.ctx,
            body_x,
            body_y,
            body_w,
            body_h,
            0.28,
            0.30,
            0.34,
            0.92,
            outer_r,
            1.6,
        );

        // Speaker pill at top bezel.
        let sp_w = (body_w * 0.28).max(32.0);
        let sp_h = 4.5f32;
        rect(
            bridge.ctx,
            body_x + (body_w - sp_w) * 0.5,
            body_y + (top_chin - sp_h) * 0.5,
            sp_w,
            sp_h,
            0.18,
            0.20,
            0.23,
            1.0,
            sp_h * 0.5,
        );

        // Subtle home bar indicator at bottom chin.
        let hb_w = (body_w * 0.36).max(40.0);
        let hb_h = 3.5f32;
        rect(
            bridge.ctx,
            body_x + (body_w - hb_w) * 0.5,
            body_y + body_h - (bot_chin + hb_h) * 0.5,
            hb_w,
            hb_h,
            0.24,
            0.26,
            0.30,
            0.94,
            hb_h * 0.5,
        );

        // Dark screen backing (also covers waiting frames before first GPU sample).
        rect(
            bridge.ctx,
            scr_x,
            scr_y,
            scr_w,
            scr_h,
            0.06,
            0.08,
            0.10,
            1.0,
            inner_r,
        );

        // Live 512x1024 phone screen texture sampled on the GPU.
        let canvas_id = CANVAS_ID.load(Ordering::Acquire);
        if st.has_frame && canvas_id != 0 {
            if let Some(draw_canvas) = bridge.draw_canvas {
                let _ = draw_canvas(
                    bridge.ctx,
                    canvas_id,
                    scr_x,
                    scr_y,
                    scr_w,
                    scr_h,
                    1.0,
                    1.0,
                    1.0,
                    1.0,
                );
            }
        }

        // Crisp inner glass edge highlight.
        outline(
            bridge.ctx,
            scr_x,
            scr_y,
            scr_w,
            scr_h,
            0.16,
            0.18,
            0.22,
            0.85,
            inner_r,
            1.0,
        );
    }

    perf::PRESENTS.fetch_add(1, Ordering::Relaxed);
    perf::OVERLAY_NS.fetch_add(perf::ns_since(t0), Ordering::Relaxed);
}

/// Inline settings UI rendered inside VISE's `Insert`/`F2` Overlay window under
/// "Registered UI Tabs -> Phone2D".
pub unsafe extern "C" fn on_ui(_user: *mut std::ffi::c_void) {
    let Some(bridge) = vise_abi::ui_bridge() else {
        return;
    };
    let (Some(text), Some(checkbox), Some(slider_f), Some(slider_i), Some(button), Some(same_line), Some(sep)) = (
        bridge.text,
        bridge.checkbox,
        bridge.slider_float,
        bridge.slider_int,
        bridge.button,
        bridge.same_line,
        bridge.separator,
    ) else {
        return;
    };

    let mut cfg = config::current();
    let mut changed = false;

    let mut enabled_i = i32::from(USER_ENABLED.load(Ordering::Relaxed));
    let mut keep_3p_i = i32::from(cfg.keep_third_person);
    let mut cam_1p_i = i32::from(cfg.allow_camera_app_first_person);
    let mut always_1p_i = i32::from(cfg.always_show_in_first_person);
    let mut perf_log_i = i32::from(cfg.perf_log);
    let mut debug_log_i = i32::from(cfg.debug_log);
    let mut cap_fps_i = cfg.capture_fps as i32;

    let status = format!(
        "v{} | Capture: {} | Hotkey: {:#X}",
        env!("CARGO_PKG_VERSION"),
        if capture::installed() { "D3D12 active" } else { "initializing..." },
        cfg.toggle_key,
    );

    unsafe {
        if let Ok(cs) = CString::new(status) {
            text(bridge.ctx, cs.as_ptr());
        }

        if checkbox(bridge.ctx, c"Enabled (toggle hotkey)".as_ptr(), &mut enabled_i) != 0 {
            let on = enabled_i != 0;
            USER_ENABLED.store(on, Ordering::Relaxed);
            cfg.enabled = on;
            changed = true;
        }
        if checkbox(bridge.ctx, c"Keep 3rd-Person Camera".as_ptr(), &mut keep_3p_i) != 0 {
            cfg.keep_third_person = keep_3p_i != 0;
            changed = true;
        }
        if checkbox(bridge.ctx, c"Allow Camera App in 1st Person".as_ptr(), &mut cam_1p_i) != 0 {
            cfg.allow_camera_app_first_person = cam_1p_i != 0;
            changed = true;
        }
        if checkbox(bridge.ctx, c"Always Show in 1st Person".as_ptr(), &mut always_1p_i) != 0 {
            cfg.always_show_in_first_person = always_1p_i != 0;
            changed = true;
        }
        if slider_f(
            bridge.ctx,
            c"Phone Scale".as_ptr(),
            &mut cfg.phone_scale,
            0.20,
            0.85,
        ) != 0
        {
            cfg.phone_scale = cfg.phone_scale.clamp(0.20, 0.85);
            changed = true;
        }
        if slider_i(
            bridge.ctx,
            c"Margin Right (px)".as_ptr(),
            &mut cfg.margin_right,
            0,
            600,
        ) != 0
        {
            changed = true;
        }
        if slider_i(
            bridge.ctx,
            c"Margin Bottom (px)".as_ptr(),
            &mut cfg.margin_bottom,
            0,
            600,
        ) != 0
        {
            changed = true;
        }
        if slider_i(bridge.ctx, c"Capture FPS".as_ptr(), &mut cap_fps_i, 5, 60) != 0 {
            cfg.capture_fps = cap_fps_i.clamp(5, 60) as u32;
            changed = true;
        }
        if checkbox(bridge.ctx, c"Perf Log".as_ptr(), &mut perf_log_i) != 0 {
            cfg.perf_log = perf_log_i != 0;
            changed = true;
        }
        same_line(bridge.ctx);
        if checkbox(bridge.ctx, c"Debug Log".as_ptr(), &mut debug_log_i) != 0 {
            cfg.debug_log = debug_log_i != 0;
            changed = true;
        }

        if changed {
            config::update(cfg);
        }

        if button(bridge.ctx, c"Save to Phone2D.ini".as_ptr()) != 0 {
            if let Err(e) = config::save() {
                log::warn(&format!("config: save failed: {e}"));
            }
        }
        same_line(bridge.ctx);
        if button(bridge.ctx, c"Reset Defaults".as_ptr()) != 0 {
            let def = Config::default();
            USER_ENABLED.store(def.enabled, Ordering::Relaxed);
            config::update(def);
        }
        sep(bridge.ctx);
    }
}

/// Destroys the VISE GPU canvas on plugin shutdown / reload.
pub fn shutdown() {
    OVERLAY_READY.store(false, Ordering::Release);
    if let Ok(mut slot) = ACTIVE_SCREEN_RECT.lock() {
        *slot = None;
    }
    let id = CANVAS_ID.swap(0, Ordering::AcqRel);
    if id != 0 {
        if let Some(bridge) = vise_abi::ui_bridge() {
            if let Some(destroy) = bridge.destroy_canvas {
                unsafe { destroy(bridge.ctx, id) };
            }
        }
    }
}
