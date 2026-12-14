//! Phone2D — GTA V-style 2D 3rd-person phone HUD for GTA VI (VISE `.asi` plugin).
//!
//! - Uses VISE's `ViceHook.dll` script fiber to monitor mobile phone, CellCam,
//!   and 1st-person camera states, toggling surgical native 3rd-person camera
//!   patches so the game stays in 3rd person when opening the phone.
//! - Captures the game's live 512x1024 phone screen texture on the GPU after
//!   the game's (and PandaMart's) barrier transition via D3D12 vtable hooks.
//! - Renders a GTA V-style 2D smartphone in the bottom-right corner with smooth
//!   slide-up/slide-down animation and live `Phone2D.ini` hot-reload (scale,
//!   margins, toggles).

mod capture;
mod config;
mod log;
mod overlay;
mod patch;
mod perf;
mod vicehook;

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HINSTANCE};
use windows_sys::Win32::System::LibraryLoader::{DisableThreadLibraryCalls, GetModuleFileNameW};
use windows_sys::Win32::System::SystemServices::{DLL_PROCESS_ATTACH, DLL_PROCESS_DETACH};
use windows_sys::Win32::System::Threading::CreateMutexW;

pub static SHOW_2D_PHONE: AtomicBool = AtomicBool::new(false);
pub static USER_ENABLED: AtomicBool = AtomicBool::new(true);
static MODULE_HANDLE: AtomicUsize = AtomicUsize::new(0);

fn dll_dir(module: usize) -> PathBuf {
    let mut buf = [0u16; 520];
    let n = unsafe { GetModuleFileNameW(module as _, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return PathBuf::from(".");
    }
    PathBuf::from(String::from_utf16_lossy(&buf[..n]))
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn start(module: usize) {
    let name: Vec<u16> = format!("Local\\Phone2D-{}", std::process::id())
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let first = unsafe {
        let m = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        !m.is_null() && GetLastError() != ERROR_ALREADY_EXISTS
    };
    if !first {
        return;
    }

    MODULE_HANDLE.store(module, Ordering::Release);
    let dir = dll_dir(module);
    let _ = std::thread::Builder::new()
        .name("phone2d-init".into())
        .spawn(move || run(module, dir));
}

fn run(module: usize, dir: PathBuf) {
    log::init(&dir);
    let cfg = config::load_or_create(&dir);
    USER_ENABLED.store(cfg.enabled, Ordering::Relaxed);
    log::info(&format!(
        "Phone2D v{} (VISE plugin) loaded from {} (enabled={}, keep_3p={}, scale={:.2}, margin=({},{}), toggle_vk={:#x})",
        env!("CARGO_PKG_VERSION"),
        dir.display(),
        cfg.enabled,
        cfg.keep_third_person,
        cfg.phone_scale,
        cfg.margin_right,
        cfg.margin_bottom,
        cfg.toggle_key,
    ));

    // Start the 2D phone overlay window thread immediately.
    overlay::start();

    // Register VISE script fiber via ViceHook.dll.
    if let Err(e) = vicehook::install(module) {
        log::warn(&format!("ViceHook install failed: {e}"));
    }

    // Wait briefly for VODKA to initialize its D3D12 device, then hook
    // ExecuteCommandLists + Barrier BEFORE world load so Phone2D always chains
    // directly to D3D12Core.dll (never risking a mutual vtable cycle with
    // PandaMart's post-world-load Barrier wrapper).
    for attempt in 1..=30 {
        std::thread::sleep(Duration::from_secs(2));
        if overlay::has_game_window() {
            match capture::install() {
                Ok(()) => {
                    log::info(&format!(
                        "D3D12 phone screen capture installed on attempt {attempt}"
                    ));
                    break;
                }
                Err(e) => {
                    log::warn(&format!("D3D12 capture attempt {attempt} failed: {e}"));
                }
            }
        }
    }
}

#[unsafe(no_mangle)]
extern "system" fn DllMain(module: HINSTANCE, reason: u32, lpv_reserved: *mut c_void) -> i32 {
    match reason {
        DLL_PROCESS_ATTACH => {
            unsafe { DisableThreadLibraryCalls(module) };
            start(module as usize);
        }
        DLL_PROCESS_DETACH if lpv_reserved.is_null() => {
            let m = MODULE_HANDLE.load(Ordering::Acquire);
            if m != 0 {
                vicehook::uninstall(m);
            }
        }
        _ => {}
    }
    1
}
