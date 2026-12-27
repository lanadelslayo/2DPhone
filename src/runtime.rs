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
//! - Shows native GTA VI HUD toast notifications on toggle (`F6` by default, `End` on LarpMoreBetter).

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::config::{self, Config};
use crate::vise_abi::{
    self, HostPtr, VISE_KEY_MOD_ALT, VISE_KEY_MOD_CTRL, VISE_KEY_MOD_REPEAT, VISE_KEY_MOD_SHIFT,
phone_home_open};
use crate::{SHOW_2D_PHONE, USER_ENABLED, capture, hud, log, patch, perf};

// Verified GTA VI 1.0.2.1 native hashes from VISE's natives.1.0.2.1.json
const PLAYER_PED_ID: u64 = 0x6471_F11F_F69D_8A77;
const IS_PED_MOBILE_PHONE_ACTIVE: u64 = 0x7030_AF24_5D52_AA90;
const IS_PED_RUNNING_MOBILE_PHONE_TASK: u64 = 0x7D0D_A88A_D501_AD08;
const IS_CELL_CAM_ACTIVE_FOR_PED: u64 = 0xE2EB_7E2E_B1B8_BA6C;
const GET_MOBILE_PHONE_STATE_FOR_PED: u64 = 0xA056_7FFC_02A3_0D36;
const IS_FIRST_PERSON_CAMERA_ACTIVE: u64 = 0xE391_F2AC_5DB3_E2CB;
const IS_IN_FULL_FIRST_PERSON_MODE: u64 = 0x6BA5_5EF6_A2A1_54F5;
const IS_PED_IN_ANY_VEHICLE: u64 = 0xE2DA_35F4_6685_4298;
/// `CAMERA::_RESET_GAMEPLAY_CAM_PITCH()` (no args). Clears the follow-vehicle camera's
/// held phone pitch (`gpcam+0x1454`/`+0x14B4` flags, `+0x1438`/`+0x14C8` pitch) that the
/// in-vehicle phone leaves set when our patches keep the camera in 3rd person.
const RESET_GAMEPLAY_CAM_PITCH: u64 = 0x57A5_A5F8_96D3_3466;
/// `CAMERA::GET_GAMEPLAY_CAM_RELATIVE_HEADING() -> f32` and `..._PITCH() -> f32`, in radians.
const GET_GAMEPLAY_CAM_RELATIVE_HEADING: u64 = 0xFB76_6755_3B54_0AC9;
const GET_GAMEPLAY_CAM_RELATIVE_PITCH: u64 = 0x57FC_07D8_6655_2144;
/// `CAMERA::_CAM_SET_GAMEPLAY_RELATIVE_HEADING_AND_PITCH(f32 heading, f32 pitch, f32 scale)`, in radians.
/// Scale 0 is there on the next frame; 1 glides for about 0.7 s.
const SET_GAMEPLAY_CAM_RELATIVE_HEADING_AND_PITCH: u64 = 0x9DE5_429C_2D9A_B686;
/// After a 3P phone session in a vehicle closes, watch the camera's pitch-hold flags this
/// long and reset whenever they are set: the game keeps re-applying the hold for a while
/// after the phone closes, so a reset at fixed delays is overwritten.
const VEHICLE_PITCH_WATCH: Duration = Duration::from_secs(10);
/// The watch reads the camera through `VirtualQuery` every frame, so it ends this long after the
/// hold was released and stayed so: the game arms it once, about 1.5 s after the phone closes.
const VEHICLE_PITCH_QUIET: Duration = Duration::from_secs(2);
const VEHICLE_PITCH_RESET_MIN_GAP: Duration = Duration::from_millis(200);
/// In-place flag clears allowed per watch before assuming the game is re-arming the hold
/// every frame and falling back to `_RESET_GAMEPLAY_CAM_PITCH` (which levels the camera).
const VEHICLE_PITCH_MAX_CLEARS: u32 = 8;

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
    /// When the game last called the phone active.
    last_active: Option<Instant>,
    home_doubt_logged: bool,
    session_handed_back: bool,
    patch_on_since: Option<Instant>,
    prev_open: bool,
    phone: Phone,
    /// Patch sites chosen while the phone was last closed (on-foot or vehicle mask),
    /// so the set of patched sites never changes in the middle of a phone session.
    latched_mask: u8,
    latched_in_vehicle: bool,
    /// Our camera patches were active at some point during the current phone session.
    session_patched: bool,
    /// End of the post-close pitch-hold watch window, last reset time and reset count.
    pitch_watch_until: Option<Instant>,
    pitch_last_reset: Option<Instant>,
    /// The camera's relative pitch at the last tick of the watch without the hold.
    pitch_before_hold: Option<f32>,
    /// When the hold was last released, either way.
    pitch_released_at: Option<Instant>,
    pitch_resets_done: u32,
    pitch_clears_done: u32,
    cfg: Config,
    cfg_gen: u64,
    reporter: perf::Reporter,
    /// Original VISE `phone_screen_rect` saved before we override it while 2D phone shows.
    saved_phone_rect: Option<[f32; 4]>,
    applied_phone_rect: Option<[f32; 4]>,
}

/// One of the gameplay camera's relative angles.
fn cam_angle(host: HostPtr, native: u64) -> Option<f32> {
    host.invoke_native(native, &[])
        .map(|r| f32::from_bits(r[0] as u32))
        .filter(|a| a.is_finite())
}

/// Tilts the gameplay camera at once and leaves its heading. The hold tips it by the vehicle camera's own
/// tilt (0.122 rad down) on top of where the player had it, and that stays once the hold is released.
fn set_gameplay_cam_pitch(host: HostPtr, pitch: f32) -> bool {
    let Some(heading) = cam_angle(host, GET_GAMEPLAY_CAM_RELATIVE_HEADING) else {
        return false;
    };
    let args = [heading, pitch, 0.0].map(|a| u64::from(a.to_bits()));
    host.invoke_native(SET_GAMEPLAY_CAM_RELATIVE_HEADING_AND_PITCH, &args).is_some()
}

/// Handset state while the phone is being put away.
const STATE_PUTTING_AWAY: i32 = 5;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Phone {
    Closed,
    Open {
        /// Whether the game has called it active since it came out.
        active: bool,
    },
    /// Going away, though its home screen may still be there for a moment.
    PuttingAway,
}

/// What the phone is doing. In a vehicle the handset state can drop from 9 to -1 a tick after
/// the phone comes out (or be 9 for too short to be seen at all), although the player goes on
/// using it. There the phone's home screen tells (`home`, from VISE), once the game has called
/// the phone active: a character who only holds a phone, as in bed, has a home screen too, but
/// is never active, not even after the player has used it there (state 9) and closed it again.
/// `active` alone is no help: it ends about 1.2 s after the phone came out, and can linger
/// after a close. It stands in where VISE does not tell, and never opens the phone by itself.
fn phone_now(state: i32, active: bool, home: Option<bool>, was: Phone) -> Phone {
    let been_active = active || was == Phone::Open { active: true };
    match (state, home) {
        (STATE_PUTTING_AWAY, _) => Phone::PuttingAway,
        (1.., _) => Phone::Open { active: been_active },
        (_, Some(true)) if was == Phone::PuttingAway => was,
        (_, Some(true)) if been_active => Phone::Open { active: true },
        (_, None) if active && matches!(was, Phone::Open { .. }) => was,
        _ => Phone::Closed,
    }
}

/// How long the game must not have called the phone active before VISE's word that the home
/// screen is gone is doubted. Every close is marked by the game: active again, or state 5.
const HOME_DOUBT_AFTER: Duration = Duration::from_millis(500);

/// Whether the home screen is there. VISE 1.0.0 and 1.0.1 lose sight of it while the phone is
/// out, when the game clears away the screen of an earlier opening (2 of 7 openings on
/// 2026-12-26). So if it goes without the game having marked a close, the character's phone
/// task decides (`on_task`); that ends about 1.5 s after the phone was put away.
fn home_now(
    home: Option<bool>,
    was: Phone,
    since_active: Option<Duration>,
    on_task: impl FnOnce() -> bool,
) -> Option<bool> {
    let doubtful = home == Some(false)
        && was == Phone::Open { active: true }
        && since_active.is_some_and(|t| t >= HOME_DOUBT_AFTER);
    if doubtful && on_task() { Some(true) } else { home }
}

static STATE: OnceLock<Mutex<Option<TickState>>> = OnceLock::new();

fn state_slot() -> &'static Mutex<Option<TickState>> {
    STATE.get_or_init(|| Mutex::new(None))
}

pub fn init(host: HostPtr) {
    let cfg = config::current();
    set_toggle_key(config::toggle_vk(cfg.toggle_key));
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
        last_active: None,
        home_doubt_logged: false,
        session_handed_back: false,
        patch_on_since: None,
        prev_open: false,
        phone: Phone::Closed,
        latched_mask: cfg.patch_mask,
        latched_in_vehicle: false,
        session_patched: false,
        pitch_watch_until: None,
        pitch_last_reset: None,
        pitch_before_hold: None,
        pitch_released_at: None,
        pitch_resets_done: 0,
        pitch_clears_done: 0,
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

/// When the last script tick ran (0 = none yet), and the overlay's frames since.
static LAST_TICK_MS: AtomicU64 = AtomicU64::new(0);
static FRAMES_SINCE_TICK: AtomicU32 = AtomicU32::new(0);

/// No script tick for a while, with the picture still moving: the game's scripts are paused (map,
/// settings, Photo Studio). Backs up `patch::pause_menu_open` for screens it does not cover.
/// Asked once for each of the overlay's frames.
pub fn ticks_stopped() -> bool {
    let frames = FRAMES_SINCE_TICK.fetch_add(1, Ordering::AcqRel).saturating_add(1);
    let last = LAST_TICK_MS.load(Ordering::Acquire);
    last != 0 && stopped(frames, capture::now_ms().saturating_sub(last))
}

/// As a script tick does, for the overlay's test.
#[cfg(test)]
pub fn test_tick() {
    LAST_TICK_MS.store(capture::now_ms(), Ordering::Release);
    FRAMES_SINCE_TICK.store(0, Ordering::Release);
}

/// Counted in frames as well: right after a stutter the last tick is long ago too.
fn stopped(frames: u32, ms: u64) -> bool {
    frames >= 15 && ms >= 500
}

/// Per-frame script tick registered via `host->register_tick`.
pub unsafe extern "C" fn on_tick(_user: *mut std::ffi::c_void, _dt_seconds: f64) {
    let tick_start = Instant::now();
    LAST_TICK_MS.store(capture::now_ms(), Ordering::Release);
    FRAMES_SINCE_TICK.store(0, Ordering::Release);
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
        set_toggle_key(config::toggle_vk(st.cfg.toggle_key));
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
        let tick = Instant::now();
        if phone_active {
            st.last_active = Some(tick);
        }
        let mut phone_home = phone_home_open();
        // Only looked at where `phone_now` goes by the home screen.
        if state_i32 <= 0 {
            let since_active = st.last_active.map(|t| tick.duration_since(t));
            let told = phone_home;
            phone_home = home_now(told, st.phone, since_active, || {
                st.host
                    .invoke_native(IS_PED_RUNNING_MOBILE_PHONE_TASK, &ped)
                    .is_some_and(|r| r[0] & 0xFF != 0)
            });
            if phone_home != told && !st.home_doubt_logged {
                st.home_doubt_logged = true;
                log::info("phone: VISE lost sight of its home screen while it is out; going by the game's phone task");
            }
        }
        st.phone = phone_now(state_i32, phone_active, phone_home, st.phone);
        let phone_open = matches!(st.phone, Phone::Open { .. });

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
        if phone_open || state_i32 == STATE_PUTTING_AWAY {
            st.closed_since = None;
        } else {
            st.closed_since.get_or_insert(now);
        }
        let active_lingering_closed = st
            .closed_since
            .is_some_and(|t| now.duration_since(t) >= CLOSED_LINGER_TIMEOUT);
        let phone_busy = phone_open || (phone_active && !active_lingering_closed);
        if !phone_busy {
            // `IS_PED_IN_ANY_VEHICLE(Ped ped /*16-byte handle*/, bool atGetIn, bool, bool)`:
            // pass both halves of the ped handle, exactly as returned by PLAYER_PED_ID.
            let in_vehicle = st
                .host
                .invoke_native(IS_PED_IN_ANY_VEHICLE, &[ped[0], ped[1], 0, 0, 0])
                .is_some_and(|r| r[0] & 0xFF != 0);
            st.was_third_person = !in_fp;
            st.session_handed_back = false;
            let mask = if in_vehicle {
                st.cfg.vehicle_patch_mask
            } else {
                st.cfg.patch_mask
            };
            if mask != st.latched_mask || in_vehicle != st.latched_in_vehicle {
                if in_vehicle != st.latched_in_vehicle {
                    log::info(&format!("view: in_vehicle={in_vehicle} (patch mask {mask:#x})"));
                }
                st.latched_mask = mask;
                st.latched_in_vehicle = in_vehicle;
            }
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
                && st.was_third_person
                && st.latched_mask != 0;
            patch::set_mask(if want_patch { st.latched_mask } else { 0 });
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
            && (st.cfg.always_show_in_first_person
                || (st.was_third_person && st.cfg.keep_third_person && st.latched_mask != 0));

        if phone_open && !st.prev_open {
            capture::begin_session();
            st.session_patched = false;
            st.pitch_watch_until = None;
        } else if st.prev_open && !phone_open {
            capture::clear_latest();
            if st.session_patched && st.latched_in_vehicle {
                st.pitch_watch_until = Some(now + VEHICLE_PITCH_WATCH);
                st.pitch_last_reset = None;
                st.pitch_before_hold = None;
                st.pitch_released_at = None;
                st.pitch_resets_done = 0;
                st.pitch_clears_done = 0;
            }
        }
        if phone_open && patch::is_active() {
            st.session_patched = true;
        }
        st.prev_open = phone_open;
        st.home_doubt_logged &= phone_open;

        // Release the in-vehicle phone pitch hold once the phone is put away. Clearing the
        // hold flags in place keeps the player's own pitch (no snap); the levelling native
        // reset is only a fallback if the game keeps re-arming the hold.
        if let Some(until) = st.pitch_watch_until {
            let quiet = st
                .pitch_released_at
                .is_some_and(|t| now.duration_since(t) >= VEHICLE_PITCH_QUIET);
            if phone_open || quiet || now >= until {
                if st.pitch_clears_done + st.pitch_resets_done > 0 {
                    log::info(&format!(
                        "view: pitch hold watch ended ({} in-place clear(s), {} native reset(s))",
                        st.pitch_clears_done, st.pitch_resets_done
                    ));
                }
                st.pitch_watch_until = None;
            } else if patch::gameplay_cam_pitch_held() == Some(true) {
                let cleared = if st.pitch_clears_done < VEHICLE_PITCH_MAX_CLEARS {
                    patch::release_gameplay_cam_pitch_hold() == Some(true)
                } else {
                    false
                };
                if cleared {
                    st.pitch_released_at = Some(now);
                    st.pitch_clears_done += 1;
                    let put_back = st
                        .pitch_before_hold
                        .is_some_and(|pitch| set_gameplay_cam_pitch(st.host, pitch));
                    if st.pitch_clears_done == 1 {
                        log::info(&format!(
                            "view: phone pitch hold on vehicle camera; released in place (pitch put back={put_back})"
                        ));
                    }
                } else if st
                    .pitch_last_reset
                    .is_none_or(|t| now.duration_since(t) >= VEHICLE_PITCH_RESET_MIN_GAP)
                {
                    let ok = st.host.invoke_native(RESET_GAMEPLAY_CAM_PITCH, &[]).is_some();
                    st.pitch_last_reset = Some(now);
                    st.pitch_released_at = Some(now);
                    st.pitch_resets_done += 1;
                    if st.pitch_resets_done == 1 {
                        log::info(&format!(
                            "view: pitch hold persisted after {} in-place clear(s); reset gameplay cam pitch (ok={ok})",
                            st.pitch_clears_done
                        ));
                    }
                }
            } else {
                st.pitch_before_hold = cam_angle(st.host, GET_GAMEPLAY_CAM_RELATIVE_PITCH);
            }
        }
        SHOW_2D_PHONE.store(show, Ordering::Release);

        // Log concise state transitions without kernel VirtualQuery syscalls;
        // full camera pointer dumps run only when `debug_log = true`.
        let state_changed = phone_open != st.last_phone_open || phone_state != st.last_state;
        let in_vehicle = st.latched_in_vehicle;
        let veh_info = || format!("in_vehicle={in_vehicle} sites={:#x}", patch::applied_mask());
        if st.cfg.debug_log {
            let cam_info = patch::debug_camera_summary();
            if state_changed || cam_info != st.last_cam_info {
                log::info(&format!(
                    "state: phone_open={phone_open} (state={state_i32}, active={phone_active}) show_2d={show} was_3p={} fp={in_fp}/{raw_fp} cell_cam={cell_cam} {} {cam_info}",
                    st.was_third_person,
                    veh_info()
                ));
                st.last_phone_open = phone_open;
                st.last_state = phone_state;
                st.last_cam_info = cam_info;
            }
        } else if state_changed {
            log::info(&format!(
                "state: phone_open={phone_open} (state={state_i32}, active={phone_active}) show_2d={show} was_3p={} fp={in_fp}/{raw_fp} cell_cam={cell_cam} {}",
                st.was_third_person,
                veh_info()
            ));
            st.last_phone_open = phone_open;
            st.last_state = phone_state;
        }
    } else {
        if st.prev_open || st.last_phone_open {
            capture::clear_latest();
            st.prev_open = false;
            st.phone = Phone::Closed;
            st.last_active = None;
            st.last_phone_open = false;
            st.last_state = u64::MAX;
        }
        SHOW_2D_PHONE.store(false, Ordering::Release);
    }

    sync_gameui_phone_rect(st);

    perf::FIBER_TICKS.fetch_add(1, Ordering::Relaxed);
    perf::FIBER_NS.fetch_add(perf::ns_since(tick_start), Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Phone, home_now, phone_now, stopped};

    #[test]
    fn a_stutter_is_not_a_pause() {
        assert!(!stopped(1, 1228), "the first frame after a long stutter");
        assert!(!stopped(60, 400), "a tick skipped at a high frame rate");
        assert!(stopped(15, 750), "paused at 20 fps");
        assert!(stopped(60, 500), "paused at 120 fps");
    }

    /// Runs a series of (state, active, home) readings through, as the ticks do.
    fn run(readings: &[(i32, bool, Option<bool>)]) -> Vec<bool> {
        let mut phone = Phone::Closed;
        readings
            .iter()
            .map(|&(state, active, home)| {
                phone = phone_now(state, active, home, phone);
                matches!(phone, Phone::Open { .. })
            })
            .collect()
    }
    const HOME: Option<bool> = Some(true);
    const GONE: Option<bool> = Some(false);

    #[test]
    fn on_foot_it_opens_and_closes_with_the_handset_state() {
        assert_eq!(
            run(&[(-1, false, GONE), (9, true, HOME), (9, false, HOME), (5, true, HOME), (-1, false, GONE)]),
            [false, true, true, false, false]
        );
    }

    #[test]
    fn in_a_car_it_stays_open_while_the_state_reads_minus_one() {
        // As logged on 2026-12-25 at 146.742 s: `active` ends long before the player closes it.
        assert_eq!(
            run(&[(-1, false, GONE), (9, true, HOME), (-1, true, HOME), (-1, false, HOME), (-1, false, GONE)]),
            [false, true, true, true, false]
        );
    }

    #[test]
    fn it_opens_although_no_tick_saw_state_nine() {
        assert_eq!(run(&[(-1, false, GONE), (-1, true, HOME), (-1, false, HOME), (-1, false, GONE)]), [false, true, true, false]);
    }

    #[test]
    fn in_bed_it_opens_only_when_the_player_opens_it() {
        // As logged on 2026-12-26 from 43379.049 s: lying down, opened (9), closed, up again.
        assert_eq!(
            run(&[
                (-1, false, GONE), (-1, false, HOME), (-1, false, HOME), (-1, false, GONE),
                (9, false, HOME), (9, false, HOME), (-1, false, HOME), (-1, false, HOME), (-1, false, GONE),
            ]),
            [false, false, false, false, true, true, false, false, false]
        );
    }

    /// As `run`, with what VISE says of the home screen checked first, one tick every 100 ms.
    /// Each reading: state, active, home, and whether the character is on the phone task.
    fn run_checked(readings: &[(i32, bool, bool, bool)]) -> Vec<bool> {
        let (mut phone, mut last_active) = (Phone::Closed, None);
        let mut opens = Vec::new();
        for (i, &(state, active, home, task)) in readings.iter().enumerate() {
            let now = Duration::from_millis(100 * i as u64);
            if active {
                last_active = Some(now);
            }
            let home = home_now(Some(home), phone, last_active.map(|t| now - t), || task);
            phone = phone_now(state, active, home, phone);
            opens.push(matches!(phone, Phone::Open { .. }));
        }
        opens
    }

    #[test]
    fn in_a_car_it_stays_open_when_vise_loses_sight_of_it() {
        // VISE 1.0.1: out, state gone after a tick, no longer active, home screen lost.
        let mut readings = vec![(9, true, true, true), (-1, true, true, true)];
        readings.extend([(-1, false, true, true); 6]);
        readings.extend([(-1, false, false, true); 5]);
        assert!(run_checked(&readings).iter().all(|&open| open));
        // Put away: active for a tick. Gone at once, though the task goes on for a while.
        readings.extend([(-1, true, false, true), (-1, false, false, true), (-1, false, false, true)]);
        assert_eq!(run_checked(&readings)[13..], [false, false, false]);
        // Should no tick see that, it goes with the task.
        readings.truncate(13);
        readings.extend([(-1, false, false, true), (-1, false, false, false), (-1, false, false, false)]);
        assert_eq!(run_checked(&readings)[13..], [true, false, false]);
    }

    #[test]
    fn a_normal_close_is_not_doubted() {
        let mut out = vec![(9, true, true, true)];
        out.extend([(9, false, true, true); 8]);
        // With and without state 5, as logged on 2026-12-26.
        for put_away in [[(5, true, true, true), (-1, false, false, true)], [(-1, true, true, true), (-1, false, false, true)]] {
            let mut readings = out.clone();
            readings.extend(put_away);
            readings.extend([(-1, false, false, true); 12]);
            assert!(run_checked(&readings)[10..].iter().all(|&open| !open), "{put_away:?}");
        }
    }

    #[test]
    fn a_phone_only_held_is_not_doubted_either() {
        let mut readings = vec![(-1, false, true, true); 4];
        readings.extend([(-1, false, false, true); 10]);
        assert!(run_checked(&readings).iter().all(|&open| !open));
    }

    #[test]
    fn a_call_keeps_it_open() {
        // As logged on 2026-12-26 at 7833.048 s: opened, called someone, hung up.
        assert_eq!(
            run(&[
                (-1, false, HOME), (9, true, HOME), (9, false, HOME), (0, false, HOME), (4, true, HOME),
                (4, false, HOME), (-1, true, HOME), (-1, false, GONE),
            ]),
            [false, true, true, true, true, true, true, false]
        );
        // And at 8079.910 s: someone calls.
        assert_eq!(run(&[(0, true, GONE), (0, true, HOME), (4, true, HOME), (5, true, HOME)]), [false, true, true, false]);
    }

    #[test]
    fn its_home_screen_does_not_reopen_it_while_it_goes_away() {
        assert_eq!(
            run(&[(9, true, HOME), (5, true, HOME), (-1, true, HOME), (-1, false, GONE), (-1, true, HOME)]),
            [true, false, false, false, true]
        );
    }

    #[test]
    fn a_lingering_active_flag_does_not_open_it() {
        for home in [None, GONE] {
            assert_eq!(run(&[(-1, true, home), (9, true, home), (5, true, home), (-1, true, home)]), [false, true, false, false]);
        }
    }

    #[test]
    fn without_vises_word_it_goes_by_active() {
        assert_eq!(
            run(&[(9, true, None), (-1, true, None), (-1, false, None), (-1, true, None)]),
            [true, true, false, false]
        );
    }
}
