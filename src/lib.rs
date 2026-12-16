//! Phone2D — GTA V-style 2D 3rd-person phone HUD for GTA VI (native VISE v0.6.2+ `.asi` plugin).
//!
//! - Native VISE C ABI plugin (`vise_plugin_init` / `vise_plugin_shutdown`, ABI 1.2..1.7):
//!   runs directly on VISE's game-frame script tick (`register_tick`) with zero
//!   `ViceHook.dll` fiber overhead, handles `.vise-hot` shadow copies, and cleans
//!   up cleanly on reload/shutdown.
//! - Renders the 2D smartphone bezel and live 512x1024 phone screen directly on
//!   the GPU inside VISE's DX12 ImGui overlay (`register_hud` + `ViseUiDrawBridge`
//!   live streaming RGBA8 canvas) — works in exclusive fullscreen, HDR, and
//!   DLSS/FSR Frame Generation with zero GDI/layered-window overhead.
//! - Exposes an inline **Phone2D** settings tab inside VISE's `Insert`/`F2` overlay
//!   (`register_ui`), native GTA VI HUD toast notifications (`vise_gameui_api_v1`),
//!   and syncs `vise.gameui.phone.screen_rect` so VISE custom phone apps align to
//!   the 2D phone.
//! - Keeps GTA VI's native 3rd-person camera and movement via 4 signature-verified
//!   atomic code patches and captures the live phone render target early via D3D12
//!   `Barrier` vtable hooks (compatible with PandaMart v5.2+ and Kerosene).

mod capture;
mod config;
mod hud;
mod log;
mod patch;
mod perf;
mod runtime;
mod vise_abi;

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::HINSTANCE;
use windows_sys::Win32::System::LibraryLoader::{DisableThreadLibraryCalls, GetModuleFileNameW};
use windows_sys::Win32::System::SystemServices::DLL_PROCESS_ATTACH;

use crate::vise_abi::{
    HOST_ABI_1_2_SIZE, HostPtr, VISE_ABI_MAJOR, VISE_ABI_MIN_MINOR, VISE_ERR_ABI_MISMATCH,
    VISE_ERR_ALREADY_REGISTERED, VISE_ERR_INVALID_ARG, VISE_OK, ViseHandle, ViseHostApiV1,
    VisePluginInfoV1, ViseStrView,
};

pub static SHOW_2D_PHONE: AtomicBool = AtomicBool::new(false);
pub static USER_ENABLED: AtomicBool = AtomicBool::new(true);
static MODULE_HANDLE: AtomicUsize = AtomicUsize::new(0);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

const PLUGIN_NAME: &[u8] = b"Phone2D";
const PLUGIN_VERSION: &[u8] = env!("CARGO_PKG_VERSION").as_bytes();
const PLUGIN_AUTHOR: &[u8] = b"lanadelslayo";

struct Session {
    host: HostPtr,
    tick: ViseHandle,
    hud: ViseHandle,
    ui: ViseHandle,
    key: ViseHandle,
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

fn spawn_d3d12_hook_thread() {
    let _ = std::thread::Builder::new()
        .name("phone2d-d3d12".into())
        .spawn(|| {
            // Wait for VISE's Dx12ImGuiOverlay to finish hooking ExecuteCommandLists
            // and render its first frame, then install our ExecuteCommandLists +
            // Barrier hooks BEFORE world load (so we always sit underneath
            // PandaMart's post-world-load Barrier wrapper with zero cycles).
            for attempt in 1..=45 {
                std::thread::sleep(Duration::from_secs(1));
                if SHUTTING_DOWN.load(Ordering::Acquire) {
                    return;
                }
                if hud::overlay_ready() || attempt >= 8 {
                    match capture::install() {
                        Ok(()) => {
                            log::info(&format!(
                                "D3D12 phone screen capture installed on attempt {attempt} (overlay_ready={})",
                                hud::overlay_ready()
                            ));
                            return;
                        }
                        Err(e) => {
                            log::warn(&format!("D3D12 capture attempt {attempt} failed: {e}"));
                        }
                    }
                }
            }
        });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn vise_plugin_init(
    host: *const ViseHostApiV1,
    info: *mut VisePluginInfoV1,
) -> i32 {
    if host.is_null() || info.is_null() {
        return VISE_ERR_INVALID_ARG;
    }
    let h = unsafe { &*host };
    if h.abi_major != VISE_ABI_MAJOR || h.abi_minor < VISE_ABI_MIN_MINOR || h.size < HOST_ABI_1_2_SIZE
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
        (*info).abi_minor = h.abi_minor.min(7);
        (*info).name = ViseStrView::from_bytes(PLUGIN_NAME);
        (*info).version = ViseStrView::from_bytes(PLUGIN_VERSION);
        (*info).author = ViseStrView::from_bytes(PLUGIN_AUTHOR);
    }

    SHUTTING_DOWN.store(false, Ordering::Release);
    let dir = resolve_plugin_dir(MODULE_HANDLE.load(Ordering::Acquire));
    log::init(&dir);
    let cfg = config::load_or_create(&dir);
    USER_ENABLED.store(cfg.enabled, Ordering::Relaxed);

    let host_ptr = HostPtr(host);
    log::info(&format!(
        "Phone2D v{} (native VISE ABI {}.{}) loaded from {} (enabled={}, keep_3p={}, scale={:.2}, margin=({},{}), capture_fps={}, toggle_vk={:#x})",
        env!("CARGO_PKG_VERSION"),
        h.abi_major,
        h.abi_minor,
        dir.display(),
        cfg.enabled,
        cfg.keep_third_person,
        cfg.phone_scale,
        cfg.margin_right,
        cfg.margin_bottom,
        cfg.capture_fps,
        cfg.toggle_key,
    ));

    runtime::init(host_ptr);

    let mut tick_handle = ViseHandle::default();
    if let Some(reg_tick) = h.register_tick {
        let rc = unsafe { reg_tick(h.ctx, runtime::on_tick, std::ptr::null_mut(), &mut tick_handle) };
        if rc != VISE_OK {
            log::warn(&format!("VISE register_tick failed (status={rc})"));
            runtime::shutdown();
            return rc;
        }
    }

    let mut hud_handle = ViseHandle::default();
    if host_ptr.supports_abi_1_4() && host_ptr.has_capability("overlay_draw") {
        if let Some(reg_hud) = h.register_hud {
            let rc = unsafe { reg_hud(h.ctx, hud::on_hud, std::ptr::null_mut(), &mut hud_handle) };
            if rc != VISE_OK {
                log::warn(&format!("VISE register_hud failed (status={rc})"));
            }
        }
    } else {
        log::warn("VISE overlay_draw capability unavailable (enable_overlay=true required in vise.ini)");
    }

    let mut ui_handle = ViseHandle::default();
    if let Some(reg_ui) = h.register_ui {
        let rc = unsafe {
            reg_ui(
                h.ctx,
                ViseStrView::from_bytes(PLUGIN_NAME),
                hud::on_ui,
                std::ptr::null_mut(),
                &mut ui_handle,
            )
        };
        if rc != VISE_OK {
            log::warn(&format!("VISE register_ui failed (status={rc})"));
        }
    }

    let mut key_handle = ViseHandle::default();
    if host_ptr.supports_abi_1_4() && host_ptr.has_capability("keyboard") {
        if let Some(reg_key) = h.register_key {
            let rc = unsafe { reg_key(h.ctx, runtime::on_key, std::ptr::null_mut(), &mut key_handle) };
            if rc != VISE_OK {
                log::warn(&format!("VISE register_key failed (status={rc})"));
            }
        }
    }

    *slot = Some(Session {
        host: host_ptr,
        tick: tick_handle,
        hud: hud_handle,
        ui: ui_handle,
        key: key_handle,
    });
    drop(slot);

    host_ptr.log_info(&format!(
        "Phone2D v{} ready (DX12 overlay={}, UI tab={}, hotkey={:#X})",
        env!("CARGO_PKG_VERSION"),
        hud_handle.is_valid(),
        ui_handle.is_valid(),
        cfg.toggle_key,
    ));

    spawn_d3d12_hook_thread();
    VISE_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn vise_plugin_shutdown(host: *const ViseHostApiV1) {
    SHUTTING_DOWN.store(true, Ordering::Release);
    let session = {
        let mut slot = SESSION.lock().unwrap_or_else(|e| e.into_inner());
        let matches = slot.as_ref().is_some_and(|s| s.host.0 == host);
        if matches { slot.take() } else { None }
    };
    let Some(s) = session else { return };

    unsafe {
        let h = &*s.host.0;
        if s.key.is_valid() && s.host.supports_abi_1_4() {
            if let Some(f) = h.unregister_key {
                let _ = f(h.ctx, s.key);
            }
        }
        if s.ui.is_valid() {
            if let Some(f) = h.unregister_ui {
                let _ = f(h.ctx, s.ui);
            }
        }
        if s.hud.is_valid() && s.host.supports_abi_1_4() {
            if let Some(f) = h.unregister_hud {
                let _ = f(h.ctx, s.hud);
            }
        }
        if s.tick.is_valid() {
            if let Some(f) = h.unregister_tick {
                let _ = f(h.ctx, s.tick);
            }
        }
    }

    hud::shutdown();
    runtime::shutdown();
    capture::uninstall();
    log::info("Phone2D shut down cleanly");
}

#[unsafe(no_mangle)]
extern "system" fn DllMain(module: HINSTANCE, reason: u32, _lpv_reserved: *mut c_void) -> i32 {
    if reason == DLL_PROCESS_ATTACH {
        unsafe { DisableThreadLibraryCalls(module) };
        MODULE_HANDLE.store(module as usize, Ordering::Release);
    }
    1
}
