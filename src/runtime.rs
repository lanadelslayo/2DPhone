//! Native VISE script tick (`host->register_tick`) and keyboard handler
//! (`host->register_key`) for Phone2D.
//!
//! Runs directly on VISE's game-frame script tick (ABI 1.2..1.10, `game_tick = frame`)
//! with zero filesystem I/O and zero blocking locks on the script thread:
//! - Monitors mobile phone, CellCam, and 1st-person camera states via `invoke_native`.
//! - Applies/restores the 4 signature-verified 3rd-person camera patches via `target_image`
//!   only once both VISE's DX12 overlay and D3D12 phone capture are live (never leaves
//!   the player blind in 3P if the overlay is disabled or unavailable).
//! - Syncs VISE's `gameui.phone.screen_rect` to our 2D phone while open so VISE Luau
//!   phone apps align directly onto the 2D phone screen.
//! - Shows native GTA VI HUD toast notifications on toggle (`F6` default).

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::config::{self, Config};
use crate::vise_abi::{
    self, HostPtr, VISE_KEY_MOD_ALT, VISE_KEY_MOD_CTRL, VISE_KEY_MOD_REPEAT, VISE_KEY_MOD_SHIFT,
};
use crate::{SHOW_2D_PHONE, USER_ENABLED, capture, hud, log, patch, perf};

// Verified GTA VI 1.0.2.1 native hashes from VISE's natives.1.0.2.1.json
const PLAYER_PED_ID: u64 = 0x6471_F11F_F69D_8A77;
const IS_PED_MOBILE_PHONE_ACTIVE: u64 = 0x7030_AF24_5D52_AA90;
const IS_CELL_CAM_ACTIVE_FOR_PED: u64 = 0xE2EB_7E2E_B1B8_BA6C;
const GET_MOBILE_PHONE_STATE_FOR_PED: u64 = 0xA056_7FFC_02A3_0D36;
const IS_FIRST_PERSON_CAMERA_ACTIVE: u64 = 0xE391_F2AC_5DB3_E2CB;
const IS_IN_FULL_FIRST_PERSON_MODE: u64 = 0x6BA5_5EF6_A2A1_54F5;

/// A view change must hold this long before Phone2D acts on it (camera blends flicker).
const FP_DEBOUNCE: Duration = Duration::from_millis(250);
/// The 3P patch must have been on this long before a switch to 1P with the phone out
/// hands the phone back to the game (keeps the Camera app's 1P exit from tripping it).
const HANDBACK_MIN_PATCH_AGE: Duration = Duration::from_millis(1000);
/// If `GET_MOBILE_PHONE_STATE_FOR_PED` stays closed (`<= 0`) this long while
/// `IS_PED_MOBILE_PHONE_ACTIVE` still lingers `true`, stop treating the phone as busy
/// so `was_third_person` cannot get stuck.
const CLOSED_LINGER_TIMEOUT: Duration = Duration::from_millis(1000);

static TOGGLE_VK: AtomicI32 = AtomicI32::new(0x75);
static PENDING_TOGGLE_NOTIFY: AtomicBool = AtomicBool::new(false);

/// Milliseconds at the last script tick, 0 before the first one.
static LAST_TICK_MS: AtomicU64 = AtomicU64::new(0);
/// Longer than any normal hitch: the game's scripts are paused (map, settings, Photo Studio).
const TICKS_STOPPED_MS: u64 = 500;

/// No script tick for a while. Backs up `patch::pause_menu_open` for screens it does not cover.
pub fn ticks_stopped() -> bool {
    let last = LAST_TICK_MS.load(Ordering::Acquire);
    last != 0 && capture::now_ms() > last + TICKS_STOPPED_MS
}

#[cfg(test)]
pub fn test_tick() {
    LAST_TICK_MS.store(capture::now_ms(), Ordering::Release);
}

pub fn set_toggle_key(vk: i32) {
    TOGGLE_VK.store(vk, Ordering::Relaxed);
}

struct TickState {
    host: HostPtr,
    started_logged: bool,
    patch_ready: bool,
    patch_failed: bool,
    was_third_person: bool,
    last_phone_open: bool,
    last_state: u64,
    last_cam_info: String,
    fp_stable: Option<bool>,
    fp_raw_last: bool,
    fp_raw_since: Instant,
    closed_since: Option<Instant>,
    session_handed_back: bool,
    patch_on_since: Option<Instant>,
    prev_open: bool,
    cfg: Config,
    cfg_gen: u64,
    reporter: perf::Reporter,
    /// Original VISE `phone_screen_rect` saved before we override it while 2D phone shows.
    saved_phone_rect: Option<[f32; 4]>,
    applied_phone_rect: Option<[f32; 4]>,
}

static STATE: OnceLock<Mutex<Option<TickState>>> = OnceLock::new();

fn state_slot() -> &'static Mutex<Option<TickState>> {
    STATE.get_or_init(|| Mutex::new(None))
}

pub fn init(host: HostPtr) {
    let cfg = config::current();
    set_toggle_key(cfg.toggle_key);
    let now = Instant::now();
    let ts = TickState {
        host,
        started_logged: false,
        patch_ready: false,
        patch_failed: false,
        was_third_person: true,
        last_phone_open: false,
        last_state: u64::MAX,
        last_cam_info: String::new(),
        fp_stable: None,
        fp_raw_last: false,
        fp_raw_since: now,
        closed_since: Some(now),
        session_handed_back: false,
        patch_on_since: None,
        prev_open: false,
        cfg,
        cfg_gen: config::generation(),
        reporter: perf::Reporter::new(),
        saved_phone_rect: None,
        applied_phone_rect: None,
    };
    *state_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(ts);
}

pub fn shutdown() {
    SHOW_2D_PHONE.store(false, Ordering::Release);
    patch::restore();
    if let Ok(mut guard) = state_slot().lock() {
        if let Some(st) = guard.as_mut() {
            if st.applied_phone_rect.is_some() {
                if let Some(orig) = st.saved_phone_rect.take() {
                    let _ = vise_abi::phone_set_screen_rect(orig);
                }
                st.applied_phone_rect = None;
            }
        }
        *guard = None;
    }
    vise_abi::gameui_reset();
}

/// Game-window keyboard callback registered via `host->register_key` (ABI 1.4).
pub unsafe extern "C" fn on_key(
    _user: *mut std::ffi::c_void,
    vk_code: u32,
    down: i32,
    modifiers: u32,
) {
    if down == 0 {
        return;
    }
    let blocked_mods =
        VISE_KEY_MOD_SHIFT | VISE_KEY_MOD_CTRL | VISE_KEY_MOD_ALT | VISE_KEY_MOD_REPEAT;
    if (modifiers & blocked_mods) != 0 {
        return;
    }
    let target = TOGGLE_VK.load(Ordering::Relaxed);
    if target > 0 && vk_code == target as u32 {
        let _ = USER_ENABLED.fetch_xor(true, Ordering::AcqRel);
        PENDING_TOGGLE_NOTIFY.store(true, Ordering::Release);
    }
}

fn rect_close(a: [f32; 4], b: [f32; 4]) -> bool {
    (a[0] - b[0]).abs() < 0.002
        && (a[1] - b[1]).abs() < 0.002
        && (a[2] - b[2]).abs() < 0.002
        && (a[3] - b[3]).abs() < 0.002
}

fn sync_gameui_phone_rect(st: &mut TickState) {
    let want = hud::active_screen_rect();
    match (want, st.applied_phone_rect) {
        (Some(r), Some(cur)) if rect_close(r, cur) => {}
        (Some(r), _) => {
            if st.saved_phone_rect.is_none() {
                st.saved_phone_rect = vise_abi::phone_screen_rect();
            }
            if vise_abi::phone_set_screen_rect(r) {
                st.applied_phone_rect = Some(r);
            }
        }
        (None, Some(_)) => {
            if let Some(orig) = st.saved_phone_rect.take() {
                let _ = vise_abi::phone_set_screen_rect(orig);
            }
            st.applied_phone_rect = None;
        }
        (None, None) => {}
    }
}

/// Per-frame script tick registered via `host->register_tick`.
pub unsafe extern "C" fn on_tick(_user: *mut std::ffi::c_void, _dt_seconds: f64) {
    let tick_start = Instant::now();
    LAST_TICK_MS.store(capture::now_ms(), Ordering::Release);
    let Ok(mut guard) = state_slot().try_lock() else {
        return;
    };
    let Some(st) = guard.as_mut() else {
        return;
    };

    // Sync cached config lock-free via atomic generation (INI mtime polling runs on `phone2d-bg`).
    let gen_now = config::generation();
    if gen_now != st.cfg_gen {
        st.cfg = config::current();
        st.cfg_gen = gen_now;
        set_toggle_key(st.cfg.toggle_key);
    }
    st.reporter.tick(st.cfg.perf_log);

    if PENDING_TOGGLE_NOTIFY.swap(false, Ordering::AcqRel) {
        let now_on = USER_ENABLED.load(Ordering::Relaxed);
        config::set_enabled(now_on);
        let msg = if now_on {
            "Phone2D: Enabled (3rd-person 2D phone)"
        } else {
            "Phone2D: Disabled (vanilla 1st-person phone)"
        };
        log::info(msg);
        st.host.log_info(msg);
        vise_abi::show_toast(
            "Phone2D",
            if now_on {
                "Enabled (3rd-person 2D phone)"
            } else {
                "Disabled (vanilla 1st-person phone)"
            },
        );
    }

    // One-time target-image verification & patch binding.
    if !st.patch_ready && !st.patch_failed {
        if let Some((base, image_size, build)) = st.host.target_image() {
            if !st.started_logged {
                st.started_logged = true;
                log::info(&format!(
                    "tick: active on build='{build}' base={base:#x} size={image_size}"
                ));
            }
            match patch::init(base, image_size) {
                Ok(()) => st.patch_ready = true,
                Err(e) => {
                    log::warn(&format!(
                        "patch init failed (falling back to overlay only): {e}"
                    ));
                    st.patch_failed = true;
                }
            }
        }
    }

    let ped = st.host.invoke_native(PLAYER_PED_ID, &[]).unwrap_or([0, 0]);
    let ped_valid = ped[0] != 0 || ped[1] != 0;

    if ped_valid {
        let phone_active = st
            .host
            .invoke_native(IS_PED_MOBILE_PHONE_ACTIVE, &ped)
            .is_some_and(|r| r[0] != 0);
        let phone_state = st
            .host
            .invoke_native(GET_MOBILE_PHONE_STATE_FOR_PED, &ped)
            .map_or(u64::MAX, |r| r[0]);
        let state_i32 = phone_state as i32;
        let phone_open = state_i32 > 0 && state_i32 != 5;

        // CellCam / Camera app states are {2, 3, 13, 14} in addition to IS_CELL_CAM_ACTIVE_FOR_PED.
        let state_is_cell_cam = matches!(state_i32, 2 | 3 | 13 | 14);
        let cell_cam = state_is_cell_cam
            || st
                .host
                .invoke_native(IS_CELL_CAM_ACTIVE_FOR_PED, &ped)
                .is_some_and(|r| r[0] != 0);

        let fp = st
            .host
            .invoke_native(IS_FIRST_PERSON_CAMERA_ACTIVE, &[])
            .is_some_and(|r| r[0] != 0);
        let full_fp = st
            .host
            .invoke_native(IS_IN_FULL_FIRST_PERSON_MODE, &[])
            .is_some_and(|r| r[0] != 0);
        let raw_fp = fp || full_fp;

        let now = Instant::now();
        if raw_fp != st.fp_raw_last {
            st.fp_raw_last = raw_fp;
            st.fp_raw_since = now;
        }
        if now.duration_since(st.fp_raw_since) >= FP_DEBOUNCE && st.fp_stable != Some(raw_fp) {
            if st.fp_stable.is_some() {
                log::info(&format!(
                    "view: first_person={raw_fp} (phone_open={phone_open}, state={state_i32}, patch_on={})",
                    st.patch_on_since.is_some()
                ));
            }
            st.fp_stable = Some(raw_fp);
        }
        let in_fp = st.fp_stable.unwrap_or(raw_fp);

        // Guard against `IS_PED_MOBILE_PHONE_ACTIVE` lingering `true` after the
        // phone state already dropped to closed (`<= 0`).
        if phone_open || state_i32 == 5 {
            st.closed_since = None;
        } else {
            st.closed_since.get_or_insert(now);
        }
        let active_lingering_closed = st
            .closed_since
            .is_some_and(|t| now.duration_since(t) >= CLOSED_LINGER_TIMEOUT);
        let phone_busy = phone_open || (phone_active && !active_lingering_closed);
        if !phone_busy {
            st.was_third_person = !in_fp;
            st.session_handed_back = false;
        }

        let enabled = USER_ENABLED.load(Ordering::Relaxed);
        let cam_app_fp = st.cfg.allow_camera_app_first_person && cell_cam;

        // Switching to 1st person while the phone is open: hand the phone back
        // to the game's own 1P mode until it is put away.
        if phone_open
            && st.was_third_person
            && in_fp
            && !cell_cam
            && !st.session_handed_back
            && st
                .patch_on_since
                .is_some_and(|t| now.duration_since(t) >= HANDBACK_MIN_PATCH_AGE)
        {
            st.was_third_person = false;
            st.session_handed_back = true;
            log::info(
                "view: 1st person with the phone out; phone handed back to the game's 1P mode until it is put away",
            );
        }

        // Only engage the 3P camera bypass when BOTH VISE's DX12 overlay and
        // D3D12 phone capture are live, so the player is never stuck in 3P
        // without a visible 2D phone if the overlay is disabled or deferred.
        let pipeline_ready = hud::overlay_ready() && capture::installed();
        if st.patch_ready {
            let want_patch = enabled
                && pipeline_ready
                && st.cfg.keep_third_person
                && !cam_app_fp
                && st.was_third_person;
            patch::set_enabled(want_patch);
            if want_patch {
                st.patch_on_since.get_or_insert(now);
            } else {
                st.patch_on_since = None;
            }
        }

        let show = enabled
            && pipeline_ready
            && phone_open
            && !cam_app_fp
            && (st.cfg.always_show_in_first_person || st.was_third_person);

        if phone_open && !st.prev_open {
            capture::begin_session();
        } else if st.prev_open && !phone_open {
            capture::clear_latest();
        }
        st.prev_open = phone_open;
        SHOW_2D_PHONE.store(show, Ordering::Release);

        // Log concise state transitions without kernel VirtualQuery syscalls;
        // full camera pointer dumps run only when `debug_log = true`.
        let state_changed = phone_open != st.last_phone_open || phone_state != st.last_state;
        if st.cfg.debug_log {
            let cam_info = patch::debug_camera_summary();
            if state_changed || cam_info != st.last_cam_info {
                log::info(&format!(
                    "state: phone_open={phone_open} (state={state_i32}, active={phone_active}) show_2d={show} was_3p={} fp={in_fp}/{raw_fp} cell_cam={cell_cam} {cam_info}",
                    st.was_third_person
                ));
                st.last_phone_open = phone_open;
                st.last_state = phone_state;
                st.last_cam_info = cam_info;
            }
        } else if state_changed {
            log::info(&format!(
                "state: phone_open={phone_open} (state={state_i32}, active={phone_active}) show_2d={show} was_3p={} fp={in_fp}/{raw_fp} cell_cam={cell_cam}",
                st.was_third_person
            ));
            st.last_phone_open = phone_open;
            st.last_state = phone_state;
        }
    } else {
        if st.prev_open || st.last_phone_open {
            capture::clear_latest();
            st.prev_open = false;
            st.last_phone_open = false;
            st.last_state = u64::MAX;
        }
        SHOW_2D_PHONE.store(false, Ordering::Release);
    }

    sync_gameui_phone_rect(st);

    perf::FIBER_TICKS.fetch_add(1, Ordering::Relaxed);
    perf::FIBER_NS.fetch_add(perf::ns_since(tick_start), Ordering::Relaxed);
}
