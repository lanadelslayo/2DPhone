//! Phone2D — GTA V-style 2D 3rd-person phone HUD for GTA VI (native VISE v0.9.10 `.asi` plugin).
//!
//! - Native VISE C ABI plugin (`vise_plugin_init` / `vise_plugin_shutdown`, ABI 1.2..1.10):
//!   runs directly on VISE's game-frame script tick (`register_tick`) with zero
//!   `ViceHook.dll` overhead, handles `.vise-hot` shadow copies, joins all worker
//!   threads cleanly on reload/shutdown, and keeps disk I/O off real-time threads.
//! - Renders the 2D smartphone bezel and live 512x1024 phone screen directly on
//!   the GPU via VISE ABI 1.10's public `vise_draw_api_v1` canvas API (with
//!   seamless fallback to `ViseUiDrawBridge` on VISE v0.6.2..v0.8.x hosts).
//! - Waits for VISE's deferred DX12 overlay (`overlay_defer_until_ready`) before
//!   probing D3D12, avoiding NVIDIA boot shader-compile deadlocks and preserving
//!   clean `ExecuteCommandLists` vtable hook order for hot-reload.
//! - Exposes an inline **Phone2D** settings tab inside VISE's `Insert`/`F2` overlay
//!   (`register_ui`), native GTA VI HUD toast notifications (`vise_gameui_api_v1`),
//!   and syncs `vise.gameui.phone.screen_rect` so VISE custom phone apps align to
//!   the 2D phone.
//! - Adds a **Phone2D** page to the pause menu's VISE Plugins list (`pause_page.rs`, VISE v0.9.8+).

mod capture;
mod config;
mod hud;
mod keys;
mod log;
mod pads;
mod patch;
mod pause_page;
mod perf;
mod runtime;
mod vise_abi;

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::HINSTANCE;
use windows_sys::Win32::System::LibraryLoader::{DisableThreadLibraryCalls, GetModuleFileNameW};
use windows_sys::Win32::System::SystemServices::DLL_PROCESS_ATTACH;

use crate::vise_abi::{
    HOST_ABI_1_2_SIZE, HostPtr, VISE_ABI_MAJOR, VISE_ABI_MAX_MINOR, VISE_ABI_MIN_MINOR,
    VISE_ERR_ABI_MISMATCH, VISE_ERR_ALREADY_REGISTERED, VISE_ERR_INVALID_ARG, VISE_OK, ViseHandle,
    ViseHostApiV1, VisePluginInfoV1, ViseStrView,
};

pub static SHOW_2D_PHONE: AtomicBool = AtomicBool::new(false);
pub static USER_ENABLED: AtomicBool = AtomicBool::new(true);
static MODULE_HANDLE: AtomicUsize = AtomicUsize::new(0);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

const PLUGIN_NAME: &[u8] = b"Phone2D";
const PLUGIN_VERSION: &[u8] = env!("CARGO_PKG_VERSION").as_bytes();
const PLUGIN_AUTHOR: &[u8] = b"lanadelslayo";

struct BgWake {
    lock: Mutex<u64>,
    cv: Condvar,
}

static BG_WAKE: OnceLock<BgWake> = OnceLock::new();

fn bg_wake() -> &'static BgWake {
    BG_WAKE.get_or_init(|| BgWake {
        lock: Mutex::new(0),
        cv: Condvar::new(),
    })
}

/// Wakes the background maintenance worker immediately (e.g. when VISE's DX12
/// overlay becomes active or when shutting down).
pub fn notify_bg() {
    let w = bg_wake();
    if let Ok(mut seq) = w.lock.try_lock() {
        *seq = seq.wrapping_add(1);
    }
    w.cv.notify_all();
}

struct Session {
    host: HostPtr,
    tick: ViseHandle,
    hud: ViseHandle,
    ui: ViseHandle,
    key: ViseHandle,
    folder: [ViseHandle; 2],
    bg_thread: Option<JoinHandle<()>>,
}

/// What the vise-apps folder says when it leaves the phone's screen: an app was chosen in it, or
/// it was closed (the second only from the copy of its script in `PhoneBridge/vise-apps-fix`).
const FOLDER_LEFT: [&[u8]; 2] = [b"vise-phone-folder:open", b"vise-phone-folder:closed"];

unsafe extern "C" fn on_folder_left(_user: *mut c_void, _name: ViseStrView, _payload: ViseStrView) {
    capture::folder_left();
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);

/// Resolves the real `plugins/` directory even when VISE loads a shadow copy
/// from `plugins\.vise-hot\Phone2D.<n>.<pid>.asi` (`enable_plugin_watch = true`).
fn resolve_plugin_dir(module: usize) -> PathBuf {
    let mut buf = [0u16; 520];
    let n = unsafe { GetModuleFileNameW(module as _, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return PathBuf::from(".");
    }
    let path = PathBuf::from(String::from_utf16_lossy(&buf[..n]));
    let dir = path
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    if dir
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case(".vise-hot"))
    {
        if let Some(parent) = dir.parent() {
            return parent.to_path_buf();
        }
    }
    dir
}

/// Spawns a single joinable background worker that:
/// 1. Waits for VISE's DX12 overlay to initialize (`hud::overlay_ready()`) before
///    probing D3D12 (respects VISE v0.9.0's `overlay_defer_until_ready` to avoid
///    NVIDIA boot shader-compile deadlocks and ensures clean `ExecuteCommandLists`
///    hook stacking for hot-reload).
/// 2. Polls `Phone2D.ini` every 500 ms, and writes settings to it, off the game and render threads.
/// 3. Wakes immediately via `Condvar` and exits cleanly on `vise_plugin_shutdown`.
fn spawn_bg_worker(has_hud: bool) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("phone2d-bg".into())
        .spawn(move || {
            const MAX_CAPTURE_ATTEMPTS: u32 = 12;
            const RETRY_INTERVAL: Duration = Duration::from_secs(1);
            const POLL_INTERVAL: Duration = Duration::from_millis(500);

            let mut capture_attempts = 0u32;
            let mut next_capture_try = Instant::now();
            let mut capture_done = !has_hud;

            loop {
                if SHUTTING_DOWN.load(Ordering::Acquire) {
                    return;
                }

                config::write_pending();
                let _ = config::poll_reload();

                if !capture_done && hud::overlay_ready() && Instant::now() >= next_capture_try {
                    capture_attempts += 1;
                    match capture::install() {
                        Ok(()) => {
                            log::info(&format!(
                                "D3D12 phone screen capture installed on attempt {capture_attempts} (after VISE DX12 overlay ready)"
                            ));
                            capture_done = true;
                        }
                        Err(e) => {
                            log::warn(&format!(
                                "D3D12 capture attempt {capture_attempts}/{MAX_CAPTURE_ATTEMPTS} failed: {e}"
                            ));
                            if capture_attempts >= MAX_CAPTURE_ATTEMPTS {
                                log::warn(
                                    "D3D12 capture disabled after repeated failures; staying on vanilla 1P phone",
                                );
                                capture_done = true;
                            } else {
                                next_capture_try = Instant::now() + RETRY_INTERVAL;
                            }
                        }
                    }
                }

                let w = bg_wake();
                let guard = w.lock.lock().unwrap_or_else(|e| e.into_inner());
                if SHUTTING_DOWN.load(Ordering::Acquire) {
                    return;
                }
                let _ = w.cv.wait_timeout(guard, POLL_INTERVAL);
            }
        })
        .ok()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn vise_plugin_init(
    host: *const ViseHostApiV1,
    info: *mut VisePluginInfoV1,
) -> i32 {
    if host.is_null() || info.is_null() {
        return VISE_ERR_INVALID_ARG;
    }
    let host_ptr = HostPtr(host);
    let Some((host_size, abi_major, abi_minor, _)) = host_ptr.header() else {
        return VISE_ERR_INVALID_ARG;
    };
    if abi_major != VISE_ABI_MAJOR || abi_minor < VISE_ABI_MIN_MINOR || host_size < HOST_ABI_1_2_SIZE
    {
        return VISE_ERR_ABI_MISMATCH;
    }

    let mut slot = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_some() {
        return VISE_ERR_ALREADY_REGISTERED;
    }

    unsafe {
        (*info).size = std::mem::size_of::<VisePluginInfoV1>() as u32;
        (*info).abi_major = VISE_ABI_MAJOR;
        (*info).abi_minor = abi_minor.min(VISE_ABI_MAX_MINOR);
        (*info).name = ViseStrView::from_bytes(PLUGIN_NAME);
        (*info).version = ViseStrView::from_bytes(PLUGIN_VERSION);
        (*info).author = ViseStrView::from_bytes(PLUGIN_AUTHOR);
    }

    SHUTTING_DOWN.store(false, Ordering::Release);
    let dir = resolve_plugin_dir(MODULE_HANDLE.load(Ordering::Acquire));
    log::init(&dir);
    let cfg = config::load_or_create(&dir);
    USER_ENABLED.store(cfg.enabled, Ordering::Relaxed);

    log::info(&format!(
        "Phone2D v{} (native VISE ABI {abi_major}.{abi_minor}) loaded from {} (enabled={}, keep_3p={}, scale={:.2}, margin=({},{}), capture_fps={}, toggle_key={})",
        env!("CARGO_PKG_VERSION"),
        dir.display(),
        cfg.enabled,
        cfg.keep_third_person,
        cfg.phone_scale,
        cfg.margin_right,
        cfg.margin_bottom,
        cfg.capture_fps,
        keys::name(config::toggle_vk(cfg.toggle_key)),
    ));

    if config::launcher_uses(cfg.toggle_key) {
        log::warn("toggle_key: this launcher uses F6 to let go of the mouse, so the camera stops following it when F6 turns Phone2D on or off. `toggle_key = Auto` picks a free key.");
    }

    runtime::init(host_ptr);

    let tick_handle = match host_ptr.register_tick(runtime::on_tick) {
        Ok(h) => h,
        Err(rc) => {
            log::warn(&format!("VISE register_tick failed (status={rc})"));
            runtime::shutdown();
            log::shutdown();
            return rc;
        }
    };

    let mut hud_handle = ViseHandle::default();
    if host_ptr.supports_abi_1_4() && host_ptr.has_capability("overlay_draw") {
        match host_ptr.register_hud(hud::on_hud) {
            Ok(h) => hud_handle = h,
            Err(rc) => log::warn(&format!("VISE register_hud failed (status={rc})")),
        }
    } else {
        log::warn(
            "VISE overlay_draw capability unavailable (enable_overlay=true required in vise.ini); 3P bypass will stay off",
        );
    }

    let mut ui_handle = ViseHandle::default();
    match host_ptr.register_ui(PLUGIN_NAME, hud::on_ui) {
        Ok(h) => ui_handle = h,
        Err(rc) => log::warn(&format!("VISE register_ui failed (status={rc})")),
    }

    let mut key_handle = ViseHandle::default();
    if host_ptr.supports_abi_1_4() && host_ptr.has_capability("keyboard") {
        match host_ptr.register_key(runtime::on_key) {
            Ok(h) => key_handle = h,
            Err(rc) => log::warn(&format!("VISE register_key failed (status={rc})")),
        }
    }

    // Drawn by the HUD callback, so there is no page without it.
    if hud_handle.is_valid() {
        pause_page::register(host_ptr);
    }

    let folder = FOLDER_LEFT.map(|name| {
        host_ptr.subscribe_event(name, on_folder_left).unwrap_or_else(|rc| {
            log::warn(&format!("VISE subscribe_event failed (status={rc})"));
            ViseHandle::default()
        })
    });

    let bg_thread = spawn_bg_worker(hud_handle.is_valid());

    *slot = Some(Session {
        host: host_ptr,
        tick: tick_handle,
        hud: hud_handle,
        ui: ui_handle,
        key: key_handle,
        folder,
        bg_thread,
    });
    drop(slot);

    host_ptr.log_info(&format!(
        "Phone2D v{} ready (ABI {abi_major}.{abi_minor}, DX12 overlay={}, UI tab={}, hotkey={})",
        env!("CARGO_PKG_VERSION"),
        hud_handle.is_valid(),
        ui_handle.is_valid(),
        keys::name(config::toggle_vk(cfg.toggle_key)),
    ));

    VISE_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn vise_plugin_shutdown(host: *const ViseHostApiV1) {
    let session = {
        let mut slot = SESSION.lock().unwrap_or_else(|e| e.into_inner());
        let matches = slot.as_ref().is_some_and(|s| {
            host.is_null()
                || s.host.0 == host
                || s.host.ctx() == HostPtr(host).ctx()
        });
        if matches { slot.take() } else { None }
    };
    let Some(mut s) = session else { return };

    // 1. Unregister VISE callbacks first so no callbacks fire while tearing down.
    pause_page::unregister();
    for handle in s.folder {
        s.host.unsubscribe_event(handle);
    }
    s.host.unregister_key(s.key);
    s.host.unregister_ui(s.ui);
    s.host.unregister_hud(s.hud);
    s.host.unregister_tick(s.tick);

    // 2. Wake and join the background worker BEFORE uninstalling D3D12 hooks so
    //    capture::install() can never race shutdown and FreeLibrary never unmaps
    //    code under a sleeping thread.
    SHUTTING_DOWN.store(true, Ordering::Release);
    {
        let w = bg_wake();
        let mut seq = w.lock.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        w.cv.notify_all();
    }
    if let Some(handle) = s.bg_thread.take() {
        let _ = handle.join();
    }
    config::write_pending();

    // 3. Tear down GPU canvas, runtime state/patches, and D3D12 vtable hooks.
    hud::shutdown();
    runtime::shutdown();
    capture::uninstall();

    // 4. Flush all queued log lines and join the async logger thread last.
    log::info("Phone2D shut down cleanly");
    log::shutdown();
}

#[unsafe(no_mangle)]
extern "system" fn DllMain(module: HINSTANCE, reason: u32, _lpv_reserved: *mut c_void) -> i32 {
    if reason == DLL_PROCESS_ATTACH {
        unsafe { DisableThreadLibraryCalls(module) };
        MODULE_HANDLE.store(module as usize, Ordering::Release);
    }
    1
}
