//! Dynamic bridge to VISE's preloaded `ViceHook.dll`.
//!
//! Monitors the player's mobile phone state, CellCam state, and 1st-person camera
//! state, and toggles the surgical native 3rd-person phone camera bypass in
//! `patch.rs` so the game stays in its 100% native 3rd-person camera and controls
//! when opening the phone in 3rd person (with zero fade-to-black and zero robotic
//! scripted-camera hacks).

use std::ffi::{CString, c_char};
use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

use crate::{SHOW_2D_PHONE, USER_ENABLED, capture, config, log, patch, perf};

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

type FnScriptRegister = unsafe extern "C" fn(HMODULE, extern "C" fn());
type FnScriptUnregister = unsafe extern "C" fn(HMODULE);
type FnScriptWait = unsafe extern "C" fn(u32);
type FnNativeInit = unsafe extern "C" fn(u64);
type FnNativePush64 = unsafe extern "C" fn(u64);
type FnNativeCall = unsafe extern "C" fn() -> *mut u64;
type FnNativeExists = unsafe extern "C" fn(u64) -> i32;
type FnGetGameBase = unsafe extern "C" fn() -> u64;
type FnLogLine = unsafe extern "C" fn(*const c_char);

struct Api {
    script_register: FnScriptRegister,
    script_unregister: FnScriptUnregister,
    script_wait: FnScriptWait,
    native_init: FnNativeInit,
    native_push64: FnNativePush64,
    native_call: FnNativeCall,
    native_exists: FnNativeExists,
    get_game_base: Option<FnGetGameBase>,
    log_line: Option<FnLogLine>,
}

static API: OnceLock<Api> = OnceLock::new();

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

unsafe fn proc_addr<T>(module: HMODULE, name: &[u8]) -> Result<T, String> {
    let p = unsafe { GetProcAddress(module, name.as_ptr()) }
        .ok_or_else(|| format!("missing ViceHook export {}", String::from_utf8_lossy(name)))?;
    Ok(unsafe { std::mem::transmute_copy(&p) })
}

fn load_api() -> Result<&'static Api, String> {
    if let Some(api) = API.get() {
        return Ok(api);
    }
    let name = wide("ViceHook.dll");
    let mut module = std::ptr::null_mut();
    for _ in 0..50 {
        module = unsafe { GetModuleHandleW(name.as_ptr()) };
        if !module.is_null() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if module.is_null() {
        return Err("ViceHook.dll is not loaded in this process (is VISE active?)".into());
    }
    let api = unsafe {
        Api {
            script_register: proc_addr(module, b"scriptRegister\0")?,
            script_unregister: proc_addr(module, b"scriptUnregister\0")?,
            script_wait: proc_addr(module, b"scriptWait\0")?,
            native_init: proc_addr(module, b"nativeInit\0")?,
            native_push64: proc_addr(module, b"nativePush64\0")?,
            native_call: proc_addr(module, b"nativeCall\0")?,
            native_exists: proc_addr(module, b"nativeExists\0")?,
            get_game_base: proc_addr(module, b"getGameBase\0").ok(),
            log_line: proc_addr(module, b"logLine\0").ok(),
        }
    };
    let _ = API.set(api);
    API.get().ok_or_else(|| "API init failed".into())
}

pub fn vise_log(msg: &str) {
    if let Some(api) = API.get() {
        if let Some(f) = api.log_line {
            if let Ok(c) = CString::new(msg) {
                unsafe { f(c.as_ptr()) };
            }
        }
    }
}

pub fn install(module: usize) -> Result<(), String> {
    let api = load_api()?;
    unsafe { (api.script_register)(module as HMODULE, script_main) };
    log::info("registered ViceHook script fiber");
    vise_log("Phone2D: script fiber registered");
    Ok(())
}

pub fn uninstall(module: usize) {
    SHOW_2D_PHONE.store(false, Ordering::Release);
    patch::restore();
    if let Some(api) = API.get() {
        unsafe { (api.script_unregister)(module as HMODULE) };
    }
}

unsafe fn call2(api: &Api, hash: u64, args: &[u64]) -> [u64; 2] {
    unsafe {
        (api.native_init)(hash);
        for &a in args {
            (api.native_push64)(a);
        }
        let ret = (api.native_call)();
        if ret.is_null() {
            [0, 0]
        } else {
            [*ret, *ret.add(1)]
        }
    }
}

unsafe fn exists(api: &Api, hash: u64) -> bool {
    unsafe { (api.native_exists)(hash) != 0 }
}

extern "C" fn script_main() {
    let Some(api) = API.get() else { return };

    let has_ped = unsafe { exists(api, PLAYER_PED_ID) };
    let has_phone_active = unsafe { exists(api, IS_PED_MOBILE_PHONE_ACTIVE) };
    let has_cell_cam = unsafe { exists(api, IS_CELL_CAM_ACTIVE_FOR_PED) };
    let has_phone_state = unsafe { exists(api, GET_MOBILE_PHONE_STATE_FOR_PED) };
    let has_fp = unsafe { exists(api, IS_FIRST_PERSON_CAMERA_ACTIVE) };
    let has_full_fp = unsafe { exists(api, IS_IN_FULL_FIRST_PERSON_MODE) };

    let mut patch_ready = false;
    let mut patch_failed = false;

    log::info(&format!(
        "script fiber started; ped={has_ped} state={has_phone_state} cell_cam={has_cell_cam} has_getGameBase={}",
        api.get_game_base.is_some()
    ));

    let mut was_third_person = true;
    let mut last_phone_open = false;
    let mut last_state = u64::MAX;
    let mut last_cam_info = String::new();

    // Debounced first-person view tracking.
    let mut fp_stable: Option<bool> = None;
    let mut fp_raw_last = false;
    let mut fp_raw_since = Instant::now();
    // One hand-back to the game's own 1P phone per phone session.
    let mut session_handed_back = false;
    let mut patch_on_since: Option<Instant> = None;
    let mut prev_open = false;
    let mut cfg = config::current();
    let mut cfg_gen = config::generation();

    loop {
        let tick_start = Instant::now();
        if !patch_ready && !patch_failed {
            if let Some(get_base) = api.get_game_base {
                let base = unsafe { get_base() } as usize;
                if base != 0 {
                    match patch::init(base) {
                        Ok(()) => patch_ready = true,
                        Err(e) => {
                            log::warn(&format!(
                                "patch init failed (falling back to overlay only): {e}"
                            ));
                            patch_failed = true;
                        }
                    }
                }
            } else {
                log::warn("ViceHook::getGameBase export not found; cannot patch 1P phone camera");
                patch_failed = true;
            }
        }

        let gen_now = config::generation();
        if gen_now != cfg_gen {
            cfg = config::current();
            cfg_gen = gen_now;
        }

        if has_ped && (has_phone_state || has_phone_active) {
            let ped = unsafe { call2(api, PLAYER_PED_ID, &[]) };
            let ped_valid = ped[0] != 0 || ped[1] != 0;

            if ped_valid {
                let phone_active = if has_phone_active {
                    unsafe { call2(api, IS_PED_MOBILE_PHONE_ACTIVE, &ped)[0] != 0 }
                } else {
                    false
                };
                let phone_state = if has_phone_state {
                    unsafe { call2(api, GET_MOBILE_PHONE_STATE_FOR_PED, &ped)[0] }
                } else {
                    u64::MAX
                };
                let state_i32 = phone_state as i32;
                let phone_open = state_i32 > 0 && state_i32 != 5;

                // CellCam / Camera app states are {2, 3, 13, 14} in addition to IS_CELL_CAM_ACTIVE_FOR_PED.
                let state_is_cell_cam = matches!(state_i32, 2 | 3 | 13 | 14);
                let cell_cam = state_is_cell_cam
                    || (has_cell_cam
                        && unsafe { call2(api, IS_CELL_CAM_ACTIVE_FOR_PED, &ped)[0] != 0 });

                let fp = if has_fp {
                    unsafe { call2(api, IS_FIRST_PERSON_CAMERA_ACTIVE, &[])[0] != 0 }
                } else {
                    false
                };
                let full_fp = if has_full_fp {
                    unsafe { call2(api, IS_IN_FULL_FIRST_PERSON_MODE, &[])[0] != 0 }
                } else {
                    false
                };
                let raw_fp = fp || full_fp;

                let now = Instant::now();
                if raw_fp != fp_raw_last {
                    fp_raw_last = raw_fp;
                    fp_raw_since = now;
                }
                if now.duration_since(fp_raw_since) >= FP_DEBOUNCE && fp_stable != Some(raw_fp) {
                    if fp_stable.is_some() {
                        log::info(&format!(
                            "view: first_person={raw_fp} (phone_open={phone_open}, state={state_i32}, patch_on={})",
                            patch_on_since.is_some()
                        ));
                    }
                    fp_stable = Some(raw_fp);
                }
                let in_fp = fp_stable.unwrap_or(raw_fp);

                let phone_busy = phone_open || phone_active;
                if !phone_busy {
                    was_third_person = !in_fp;
                    session_handed_back = false;
                }

                let enabled = USER_ENABLED.load(Ordering::Relaxed);
                let cam_app_fp = cfg.allow_camera_app_first_person && cell_cam;

                // Switching to 1st person with the phone out: hand the phone back to the
                // game's own 1P mode until it is put away.
                if phone_busy
                    && was_third_person
                    && in_fp
                    && !cell_cam
                    && !session_handed_back
                    && patch_on_since
                        .is_some_and(|t| now.duration_since(t) >= HANDBACK_MIN_PATCH_AGE)
                {
                    was_third_person = false;
                    session_handed_back = true;
                    log::info(
                        "view: 1st person with the phone out; phone handed back to the game's 1P mode until it is put away",
                    );
                }

                // Keep the native 3rd-person camera active whenever Phone2D is enabled,
                // player is in 3rd person, and Camera app is not active.
                if patch_ready {
                    let want_patch =
                        enabled && cfg.keep_third_person && !cam_app_fp && was_third_person;
                    patch::set_enabled(want_patch);
                    if want_patch {
                        patch_on_since.get_or_insert(now);
                    } else {
                        patch_on_since = None;
                    }
                }

                let show = enabled
                    && phone_open
                    && !cam_app_fp
                    && (cfg.always_show_in_first_person || was_third_person);

                if phone_open && !prev_open {
                    capture::begin_session();
                } else if prev_open && !phone_open {
                    capture::clear_latest();
                }
                prev_open = phone_open;
                SHOW_2D_PHONE.store(show, Ordering::Release);

                // Camera diagnostics (VirtualQuery-guarded reads) only on phone state
                // changes, or every frame when debug_log is on.
                let state_changed = phone_open != last_phone_open || phone_state != last_state;
                if state_changed || cfg.debug_log {
                    let cam_info = patch::debug_camera_summary();
                    if state_changed || cam_info != last_cam_info {
                        log::info(&format!(
                            "state: phone_open={phone_open} (state={state_i32}, active={phone_active}) show_2d={show} was_3p={was_third_person} fp={in_fp}/{raw_fp} cell_cam={cell_cam} {cam_info}"
                        ));
                        last_phone_open = phone_open;
                        last_state = phone_state;
                        last_cam_info = cam_info;
                    }
                }
            } else {
                if prev_open || last_phone_open {
                    capture::clear_latest();
                    prev_open = false;
                    last_phone_open = false;
                    last_state = u64::MAX;
                }
                SHOW_2D_PHONE.store(false, Ordering::Release);
            }
        }

        perf::FIBER_TICKS.fetch_add(1, Ordering::Relaxed);
        perf::FIBER_NS.fetch_add(perf::ns_since(tick_start), Ordering::Relaxed);
        unsafe { (api.script_wait)(0) };
    }
}
