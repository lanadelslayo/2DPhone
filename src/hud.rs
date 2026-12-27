//! GPU-rendered 2D smartphone HUD & live in-game settings panel via VISE's
//! DX12 ImGui overlay.
//!
//! - On VISE v0.9.x (ABI 1.10), renders the smartphone bezel and streams the
//!   phone screen (the game's own, or a VISE phone app's) directly through the public `vise_draw_api_v1` C ABI
//!   (`create_canvas` / `update_canvas` / `draw_canvas` / `destroy_canvas`),
//!   falling back seamlessly to `ViseUiDrawBridge` on VISE v0.6.2..v0.8.x hosts.
//! - Exposes an inline **Phone2D** settings tab inside VISE's `Insert`/`F2`
//!   overlay window (with `##Phone2D`-scoped Dear ImGui IDs) for live tweaking
//!   and saving to `Phone2D.ini`.

use std::ffi::{CString, c_void};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::capture::{self, Screen};
use crate::config::{self, Config};
use crate::vise_abi::{
    self, DrawApiPtr, FnCreateCanvas, FnDestroyCanvas, FnDrawCanvas, FnDrawRect,
    FnDrawRectOutline, FnUpdateCanvas, VISE_TEXT_ALIGN_CENTER, ViseDrawApiV1, ViseStrView,
};
use crate::{SHOW_2D_PHONE, USER_ENABLED, keys, log, patch, pause_page, perf, runtime};

static OVERLAY_READY: AtomicBool = AtomicBool::new(false);
static USING_ABI_1_10: AtomicBool = AtomicBool::new(false);
/// One canvas per `Screen`, as they differ in size.
static CANVAS_IDS: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];
static ACTIVE_SCREEN_RECT: Mutex<Option<[f32; 4]>> = Mutex::new(None);

struct CanvasDestructor {
    ctx: *mut c_void,
    destroy: FnDestroyCanvas,
}
unsafe impl Send for CanvasDestructor {}

static CANVAS_DTOR: Mutex<Option<CanvasDestructor>> = Mutex::new(None);

pub fn overlay_ready() -> bool {
    OVERLAY_READY.load(Ordering::Acquire)
}

/// Normalized `(x, y, w, h)` screen rectangle of our 2D phone while visible,
/// so `runtime.rs` can keep `vise.gameui.phone.screen_rect` synced for VISE
/// custom phone apps (`PhoneApp`).
pub fn active_screen_rect() -> Option<[f32; 4]> {
    *ACTIVE_SCREEN_RECT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Resolved per-frame drawing backend: prefers public ABI 1.10 `vise_draw_api_v1`,
/// falling back to `ViseUiDrawBridge` on ABI 1.4..1.9 hosts.
struct DrawBackend {
    ctx: *mut c_void,
    draw_rect: FnDrawRect,
    draw_rect_outline: FnDrawRectOutline,
    create_canvas: FnCreateCanvas,
    update_canvas: FnUpdateCanvas,
    draw_canvas: FnDrawCanvas,
    destroy_canvas: FnDestroyCanvas,
    is_abi_1_10: bool,
}

fn resolve_backend(draw: DrawApiPtr) -> Option<DrawBackend> {
    if draw.has_canvas_abi_1_10() {
        return Some(DrawBackend {
            ctx: draw.ctx(),
            draw_rect: draw.draw_rect()?,
            draw_rect_outline: draw.draw_rect_outline()?,
            create_canvas: draw.create_canvas()?,
            update_canvas: draw.update_canvas()?,
            draw_canvas: draw.draw_canvas()?,
            destroy_canvas: draw.destroy_canvas()?,
            is_abi_1_10: true,
        });
    }
    let bridge = vise_abi::ui_bridge()?;
    Some(DrawBackend {
        ctx: bridge.ctx,
        draw_rect: bridge.draw_rect?,
        draw_rect_outline: bridge.draw_rect_outline?,
        create_canvas: bridge.create_canvas?,
        update_canvas: bridge.update_canvas?,
        draw_canvas: bridge.draw_canvas?,
        destroy_canvas: bridge.destroy_canvas?,
        is_abi_1_10: false,
    })
}

/// Precomputed corner alpha mask for a phone screen texture:
/// only pixels in the 4 rounded corners need alpha < 255.
struct CornerMask {
    entries: Vec<(usize, u8)>,
}

fn corner_mask(screen: Screen) -> &'static CornerMask {
    static MASKS: [OnceLock<CornerMask>; 2] = [const { OnceLock::new() }; 2];
    MASKS[screen as usize].get_or_init(|| {
        // Both screens fill the same place on the HUD, so the corners are measured in the
        // home screen's pixels.
        let (w, h) = (screen.canvas_size().0 as usize, screen.canvas_size().1 as usize);
        let (home_w, home_h) = Screen::Home.canvas_size();
        let (sx, sy) = (home_w as f32 / w as f32, home_h as f32 / h as f32);
        let r = 46.0f32; // matches phone bezel inner corner radius at 512x1024
        let cx = home_w as f32 * 0.5;
        let cy = home_h as f32 * 0.5;
        let hw = cx;
        let hh = cy;
        let band = ((r / sx.min(sy)).ceil() as usize + 2).min(h / 2);
        let mut entries = Vec::with_capacity(band * band * 4);
        for y in (0..band).chain((h - band)..h) {
            let py = (y as f32 + 0.5) * sy;
            for x in (0..band).chain((w - band)..w) {
                let px = (x as f32 + 0.5) * sx;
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

/// Forces opaque alpha across a phone screen's RGBA8 buffer and punches anti-aliased
/// rounded corners into the 4 corner bands (~0.06 ms total in release).
fn apply_opaque_rounded_alpha(rgba: &mut [u8], screen: Screen) {
    let (w, h) = screen.canvas_size();
    let expected = (w as usize) * (h as usize) * 4;
    if rgba.len() < expected {
        return;
    }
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
    for &(idx, a) in &corner_mask(screen).entries {
        rgba[idx * 4 + 3] = a;
    }
}

struct HudState {
    anim: f32,
    last_frame: Instant,
    last_poll: Instant,
    staging: Vec<u8>,
    has_frame: bool,
    /// Which screen the newest frame shows.
    screen: Screen,
    last_session_id: u64,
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
            screen: Screen::Home,
            last_session_id: 0,
            cfg: config::current(),
            cfg_gen: config::generation(),
        }
    }
}

static HUD: OnceLock<Mutex<HudState>> = OnceLock::new();

fn hud_state() -> &'static Mutex<HudState> {
    HUD.get_or_init(|| Mutex::new(HudState::new()))
}

fn ensure_canvas(backend: &DrawBackend, screen: Screen) -> u32 {
    let slot = &CANVAS_IDS[screen as usize];
    let id = slot.load(Ordering::Acquire);
    if id != 0 {
        return id;
    }
    let (w, h) = screen.canvas_size();
    let created = unsafe { (backend.create_canvas)(backend.ctx, w, h) };
    if created != 0 {
        slot.store(created, Ordering::Release);
        if let Ok(mut dtor) = CANVAS_DTOR.try_lock() {
            *dtor = Some(CanvasDestructor {
                ctx: backend.ctx,
                destroy: backend.destroy_canvas,
            });
        }
        log::info(&format!(
            "hud: created VISE DX12 live canvas #{created} ({w}x{h}, backend={})",
            if backend.is_abi_1_10 { "ABI 1.10" } else { "UI bridge" }
        ));
    }
    created
}

/// Called every rendered frame on VISE's DX12 overlay render thread via `host->register_hud`.
pub unsafe extern "C" fn on_hud(_user: *mut c_void, draw_raw: *const ViseDrawApiV1) {
    let Some(draw) = (unsafe { DrawApiPtr::from_raw(draw_raw) }) else {
        return;
    };
    let (vw, vh) = draw.viewport();
    if vw < 64.0 || vh < 64.0 || !vw.is_finite() || !vh.is_finite() {
        return;
    }
    let Some(backend) = resolve_backend(draw) else {
        return;
    };
    if !OVERLAY_READY.swap(true, Ordering::AcqRel) {
        USING_ABI_1_10.store(backend.is_abi_1_10, Ordering::Release);
        log::info(&format!(
            "hud: VISE DX12 overlay active (viewport {vw:.0}x{vh:.0}, backend={})",
            if backend.is_abi_1_10 { "ABI 1.10" } else { "UI bridge" }
        ));
        crate::notify_bg();
    }

    pause_page::frame(draw);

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

    // Only invalidate the cached screen frame when the phone session actually rolls over
    // (toggling F6 off/on while the phone stays open preserves the live frame).
    let sess = capture::session_id();
    if sess != st.last_session_id {
        st.last_session_id = sess;
        st.has_frame = false;
    }

    let eligible = SHOW_2D_PHONE.load(Ordering::Acquire);
    // Beside our page in the pause menu, so its size and place can be seen while they are set.
    let preview = pause_page::is_up() && USER_ENABLED.load(Ordering::Relaxed);

    // Script ticks stand still while the game is paused, so SHOW_2D_PHONE keeps its last value.
    // The phone goes at once and is back as it was afterwards.
    let ticks_stopped = runtime::ticks_stopped();
    let paused = (eligible || st.anim > 0.0) && (ticks_stopped || patch::pause_menu_open());
    capture::set_paused(paused);
    if paused && !preview {
        perf::OVERLAY_NS.fetch_add(perf::ns_since(t0), Ordering::Relaxed);
        return;
    }

    // Poll settled D3D12 readback at capture_fps and push directly to VISE's GPU canvas.
    if eligible
        && !paused
        && st.last_poll.elapsed() >= Duration::from_millis(capture::capture_interval_ms())
    {
        st.last_poll = Instant::now();
        let showing = st.has_frame.then_some(st.screen);
        if let Some(screen) = capture::poll_into(&mut st.staging, showing) {
            apply_opaque_rounded_alpha(&mut st.staging, screen);
            let stride = screen.canvas_size().0 * 4;
            // Until it is on the canvas nothing counts as shown, so the next copy is not taken
            // for the same picture and left out.
            st.has_frame = false;
            let mut canvas_id = ensure_canvas(&backend, screen);
            if canvas_id != 0 {
                let mut ok = unsafe {
                    (backend.update_canvas)(
                        backend.ctx,
                        canvas_id,
                        st.staging.as_ptr(),
                        st.staging.len(),
                        stride,
                    )
                };
                // Self-heal if VISE's overlay was reset and cleared prior canvas IDs.
                if ok == 0 {
                    CANVAS_IDS[screen as usize].store(0, Ordering::Release);
                    canvas_id = ensure_canvas(&backend, screen);
                    if canvas_id != 0 {
                        ok = unsafe {
                            (backend.update_canvas)(
                                backend.ctx,
                                canvas_id,
                                st.staging.as_ptr(),
                                st.staging.len(),
                                stride,
                            )
                        };
                    }
                }
                if ok != 0 {
                    st.has_frame = true;
                    st.screen = screen;
                }
            }
        }
    }

    let has_content = capture::installed() && capture::has_content();
    let want = eligible && has_content && !paused;
    let speed = 5.5f32; // ~180 ms slide animation
    if want || preview {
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

    // Smartphone geometry in viewport pixels (matches v0.3.x/v0.4.x visual proportions).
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

    // Cubic ease-out slide up from below the bottom-right corner; clamp resting
    // origin inside viewport bounds so large margins never push the phone offscreen.
    let eased = 1.0 - (1.0 - st.anim).powi(3);
    let slide_offset = (1.0 - eased) * (body_h + st.cfg.margin_bottom as f32 + 24.0);
    let rest_x = (vw - body_w - st.cfg.margin_right as f32).clamp(8.0, (vw - body_w).max(8.0));
    let rest_y = (vh - body_h - st.cfg.margin_bottom as f32).clamp(8.0, (vh - body_h).max(8.0));
    let body_x = rest_x;
    let body_y = rest_y + slide_offset;
    let scr_x = body_x + bezel;
    let scr_y = body_y + top_chin;

    // Publish normalized resting screen rect immediately while showing so VISE
    // Luau PhoneApps align onto the 2D phone without waiting for the slide to end.
    if let Ok(mut slot) = ACTIVE_SCREEN_RECT.try_lock() {
        if want {
            let nx = ((rest_x + bezel) / vw).clamp(0.0, 0.99);
            let ny = ((rest_y + top_chin) / vh).clamp(0.0, 0.99);
            let nw = (scr_w / vw).clamp(0.01, 1.0 - nx);
            let nh = (scr_h / vh).clamp(0.01, 1.0 - ny);
            *slot = Some([nx, ny, nw, nh]);
        } else {
            *slot = None;
        }
    }

    let rect = backend.draw_rect;
    let outline = backend.draw_rect_outline;

    unsafe {
        // Layered soft drop shadow behind chassis.
        for (pad, alpha) in [(12.0f32, 0.10f32), (7.0, 0.16), (3.0, 0.24)] {
            rect(
                backend.ctx,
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
            backend.ctx,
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
            backend.ctx,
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
            backend.ctx,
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
            backend.ctx,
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
            backend.ctx,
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

        // Live phone screen texture sampled on the GPU, stretched to the screen as on the phone.
        let canvas = &CANVAS_IDS[st.screen as usize];
        let canvas_id = canvas.load(Ordering::Acquire);
        if st.has_frame && canvas_id != 0 {
            let drew = (backend.draw_canvas)(
                backend.ctx,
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
            if drew == 0 {
                canvas.store(0, Ordering::Release);
                st.has_frame = false;
            }
        }

        if preview && !st.has_frame {
            if let Some(text) = draw.draw_text_px() {
                text(
                    backend.ctx,
                    scr_x + scr_w * 0.5,
                    scr_y + scr_h * 0.47,
                    ViseStrView::from_str("Phone2D"),
                    (scr_w * 0.11).round(),
                    1,
                    0.60,
                    0.64,
                    0.70,
                    1.0,
                    VISE_TEXT_ALIGN_CENTER,
                );
            }
        }

        // Crisp inner glass edge highlight.
        outline(
            backend.ctx,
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
/// "Registered UI Tabs -> Phone2D". All widget IDs are scoped with `##Phone2D`
/// so they never collide with other plugins sharing the same ImGui window.
pub unsafe extern "C" fn on_ui(_user: *mut c_void) {
    let Some(bridge) = vise_abi::ui_bridge() else {
        return;
    };
    let (
        Some(text),
        Some(checkbox),
        Some(slider_f),
        Some(slider_i),
        Some(button),
        Some(same_line),
        Some(sep),
    ) = (
        bridge.text,
        bridge.checkbox,
        bridge.slider_float,
        bridge.slider_int,
        bridge.button,
        bridge.same_line,
        bridge.separator,
    )
    else {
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
        "v{} | HUD: {} | Capture: {} | 3P Patch: {} | Hotkey: {}",
        env!("CARGO_PKG_VERSION"),
        if !overlay_ready() {
            "waiting"
        } else if USING_ABI_1_10.load(Ordering::Relaxed) {
            "ABI 1.10"
        } else {
            "UI bridge"
        },
        if capture::installed() { "D3D12 active" } else { "waiting" },
        if patch::is_active() { "ON" } else { "OFF" },
        keys::name(config::toggle_vk(cfg.toggle_key)),
    );

    unsafe {
        if let Ok(cs) = CString::new(status) {
            text(bridge.ctx, cs.as_ptr());
        }

        if checkbox(bridge.ctx, c"Enabled (toggle hotkey)##Phone2D".as_ptr(), &mut enabled_i) != 0 {
            let on = enabled_i != 0;
            USER_ENABLED.store(on, Ordering::Relaxed);
            cfg.enabled = on;
            changed = true;
        }
        if checkbox(bridge.ctx, c"Keep 3rd-Person Camera##Phone2D".as_ptr(), &mut keep_3p_i) != 0 {
            cfg.keep_third_person = keep_3p_i != 0;
            changed = true;
        }
        if checkbox(
            bridge.ctx,
            c"Allow Camera App in 1st Person##Phone2D".as_ptr(),
            &mut cam_1p_i,
        ) != 0
        {
            cfg.allow_camera_app_first_person = cam_1p_i != 0;
            changed = true;
        }
        if checkbox(
            bridge.ctx,
            c"Always Show in 1st Person##Phone2D".as_ptr(),
            &mut always_1p_i,
        ) != 0
        {
            cfg.always_show_in_first_person = always_1p_i != 0;
            changed = true;
        }
        if slider_f(
            bridge.ctx,
            c"Phone Scale##Phone2D".as_ptr(),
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
            c"Margin Right (px)##Phone2D".as_ptr(),
            &mut cfg.margin_right,
            0,
            1000,
        ) != 0
        {
            changed = true;
        }
        if slider_i(
            bridge.ctx,
            c"Margin Bottom (px)##Phone2D".as_ptr(),
            &mut cfg.margin_bottom,
            0,
            1000,
        ) != 0
        {
            changed = true;
        }
        if slider_i(bridge.ctx, c"Capture FPS##Phone2D".as_ptr(), &mut cap_fps_i, 5, 60) != 0 {
            cfg.capture_fps = cap_fps_i.clamp(5, 60) as u32;
            changed = true;
        }
        if checkbox(bridge.ctx, c"Perf Log##Phone2D".as_ptr(), &mut perf_log_i) != 0 {
            cfg.perf_log = perf_log_i != 0;
            changed = true;
        }
        same_line(bridge.ctx);
        if checkbox(bridge.ctx, c"Debug Log##Phone2D".as_ptr(), &mut debug_log_i) != 0 {
            cfg.debug_log = debug_log_i != 0;
            changed = true;
        }

        if changed {
            config::change(|c| *c = cfg);
        }

        if button(bridge.ctx, c"Save to Phone2D.ini##Phone2D".as_ptr()) != 0 {
            config::save_all();
        }
        same_line(bridge.ctx);
        if button(bridge.ctx, c"Reset Defaults##Phone2D".as_ptr()) != 0 {
            let def = Config::default();
            USER_ENABLED.store(def.enabled, Ordering::Relaxed);
            config::change(|c| *c = def);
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
    let dtor = CANVAS_DTOR.lock().ok().and_then(|mut g| g.take());
    for canvas in &CANVAS_IDS {
        let id = canvas.swap(0, Ordering::AcqRel);
        if id == 0 {
            continue;
        }
        if let Some(d) = &dtor {
            unsafe { (d.destroy)(d.ctx, id) };
        } else if let Some(bridge) = vise_abi::ui_bridge() {
            if let Some(destroy) = bridge.destroy_canvas {
                unsafe { destroy(bridge.ctx, id) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static DRAWS: AtomicU32 = AtomicU32::new(0);

    unsafe extern "C" fn rect(
        _: *mut c_void, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32,
    ) {
        DRAWS.fetch_add(1, Ordering::Relaxed);
    }
    unsafe extern "C" fn outline(
        _: *mut c_void, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32,
    ) {
        DRAWS.fetch_add(1, Ordering::Relaxed);
    }
    unsafe extern "C" fn create(_: *mut c_void, _: u32, _: u32) -> u32 {
        1
    }
    unsafe extern "C" fn update(_: *mut c_void, _: u32, _: *const u8, _: usize, _: u32) -> i32 {
        1
    }
    unsafe extern "C" fn draw(
        _: *mut c_void, _: u32, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32,
    ) -> i32 {
        1
    }
    unsafe extern "C" fn destroy(_: *mut c_void, _: u32) {}

    /// After a test by kunaiss (https://github.com/lanadelslayo/2DPhone/pull/1). The only test
    /// that sets `SHOW_2D_PHONE`.
    #[test]
    fn nothing_is_drawn_while_the_game_is_paused() {
        let mut api: ViseDrawApiV1 = unsafe { std::mem::zeroed() };
        api.size = std::mem::size_of::<ViseDrawApiV1>() as u32;
        api.viewport_width = 2560.0;
        api.viewport_height = 1440.0;
        api.draw_rect = Some(rect);
        api.draw_rect_outline = Some(outline);
        api.create_canvas = Some(create);
        api.update_canvas = Some(update);
        api.draw_canvas = Some(draw);
        api.destroy_canvas = Some(destroy);
        let frame = || {
            hud_state().lock().unwrap().anim = 1.0; // slid in
            DRAWS.store(0, Ordering::Relaxed);
            unsafe { on_hud(std::ptr::null_mut(), &api) };
            DRAWS.load(Ordering::Relaxed)
        };

        SHOW_2D_PHONE.store(true, Ordering::Release);
        runtime::test_tick();
        assert!(frame() > 0, "phone out, game running");
        std::thread::sleep(Duration::from_millis(600));
        assert!(frame() > 0, "the first frame after a stutter");
        for _ in 0..20 {
            frame();
        }
        assert_eq!(frame(), 0, "paused");
        runtime::test_tick();
        assert!(frame() > 0, "running again");
        SHOW_2D_PHONE.store(false, Ordering::Release);
    }
}
