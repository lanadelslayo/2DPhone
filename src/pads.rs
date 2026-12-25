//! The keyboard, the mouse and the pads, for the page in the pause menu (`pause_page.rs`).
//!
//! VISE reads them the same way for its own page there: the keys and XInput from Windows, other pads from the
//! SDL3 that is already loaded, if one is. Only called while the page is up, on the overlay's thread.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows_sys::Win32::UI::Input::XboxController::{XINPUT_STATE, XInputGetState};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId};

pub const UP: u32 = 1;
pub const DOWN: u32 = 2;
pub const LEFT: u32 = 4;
pub const RIGHT: u32 = 8;
pub const ACCEPT: u32 = 16;
pub const BACK: u32 = 32;
pub const CLICK: u32 = 64;

/// Each key and what it is here: arrows, WASD, Enter, Space, R (the game's own Back), Esc, Backspace and the
/// mouse's two buttons. Esc also closes the game's whole pause menu.
const KEYS: [(i32, u32); 15] = [
    (0x26, UP), (0x57, UP), (0x28, DOWN), (0x53, DOWN), (0x25, LEFT), (0x41, LEFT), (0x27, RIGHT), (0x44, RIGHT),
    (0x0D, ACCEPT), (0x20, ACCEPT), (0x52, BACK), (0x1B, BACK), (0x08, BACK), (0x02, BACK), (0x01, CLICK),
];
/// How far a stick has to go.
const STICK: i16 = 14000;

#[derive(Clone, Copy, Default)]
pub struct Input {
    pub held: u32,
    /// In the overlay's pixels.
    pub mouse: [f32; 2],
}

static PAD_LAST: AtomicBool = AtomicBool::new(false);

/// Whether a pad was used last, not the keyboard.
pub fn last_was_a_pad() -> bool {
    PAD_LAST.load(Ordering::Relaxed)
}

/// What is held now. Nothing while another window is in front.
pub fn read(width: f32, height: f32) -> Input {
    let mut mouse = [0.0; 2];
    unsafe {
        let window = GetForegroundWindow();
        let mut pid = 0u32;
        if window.is_null() || GetWindowThreadProcessId(window, &mut pid) == 0 || pid != GetCurrentProcessId() {
            return Input::default();
        }
        let (mut at, mut size): (POINT, RECT) = (std::mem::zeroed(), std::mem::zeroed());
        if GetCursorPos(&mut at) != 0 && ScreenToClient(window, &mut at) != 0 && GetClientRect(window, &mut size) != 0 && size.right > 0 && size.bottom > 0 {
            mouse = [at.x as f32 * width / size.right as f32, at.y as f32 * height / size.bottom as f32];
        }
    }
    let keys = KEYS.iter().filter(|(vk, _)| unsafe { GetAsyncKeyState(*vk) } < 0).fold(0, |all, (_, is)| all | is);
    let pads = xinput() | sdl();
    if keys != 0 || pads != 0 {
        PAD_LAST.store(pads != 0, Ordering::Relaxed);
    }
    Input { held: keys | pads, mouse }
}

/// The ways of a stick, with up positive.
fn stick(x: i16, y: i16) -> u32 {
    let way = |on: bool, is: u32| if on { is } else { 0 };
    way(y > STICK, UP) | way(y < -STICK, DOWN) | way(x < -STICK, LEFT) | way(x > STICK, RIGHT)
}

fn xinput() -> u32 {
    /// Frames until an empty slot is asked again: that can take a while.
    static SKIP: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
    let mut held = 0;
    for (i, skip) in SKIP.iter().enumerate() {
        let left = skip.load(Ordering::Relaxed);
        if left > 0 {
            skip.store(left - 1, Ordering::Relaxed);
            continue;
        }
        let mut s: XINPUT_STATE = unsafe { std::mem::zeroed() };
        if unsafe { XInputGetState(i as u32, &mut s) } != 0 {
            skip.store(240, Ordering::Relaxed);
            continue;
        }
        let g = s.Gamepad;
        held |= stick(g.sThumbLX, g.sThumbLY);
        for (bit, is) in [(0x1, UP), (0x2, DOWN), (0x4, LEFT), (0x8, RIGHT), (0x1000, ACCEPT), (0x2000, BACK)] {
            if g.wButtons & bit != 0 {
                held |= is;
            }
        }
    }
    held
}

/// The few functions of SDL3 that this needs.
struct Sdl {
    list: unsafe extern "C" fn(*mut i32) -> *mut u32,
    lookup: unsafe extern "C" fn(u32) -> *mut c_void,
    open: unsafe extern "C" fn(u32) -> *mut c_void,
    close: unsafe extern "C" fn(*mut c_void),
    button: unsafe extern "C" fn(*mut c_void, i32) -> bool,
    axis: unsafe extern "C" fn(*mut c_void, i32) -> i16,
    free: unsafe extern "C" fn(*mut c_void),
}

fn load_sdl() -> Option<Sdl> {
    let name: Vec<u16> = "SDL3.dll\0".encode_utf16().collect();
    unsafe {
        let module = GetModuleHandleW(name.as_ptr());
        if module.is_null() {
            return None;
        }
        macro_rules! find {
            ($name:literal) => {
                std::mem::transmute(GetProcAddress(module, concat!($name, "\0").as_ptr())?)
            };
        }
        Some(Sdl {
            list: find!("SDL_GetGamepads"),
            lookup: find!("SDL_GetGamepadFromID"),
            open: find!("SDL_OpenGamepad"),
            close: find!("SDL_CloseGamepad"),
            button: find!("SDL_GetGamepadButton"),
            axis: find!("SDL_GetGamepadAxis"),
            free: find!("SDL_free"),
        })
    }
}

fn sdl() -> u32 {
    static SDL: OnceLock<Option<Sdl>> = OnceLock::new();
    let Some(s) = SDL.get_or_init(load_sdl) else { return 0 };
    let mut held = 0;
    unsafe {
        let mut n = 0;
        let ids = (s.list)(&mut n);
        if ids.is_null() {
            return 0;
        }
        for i in 0..n.max(0) as usize {
            let id = *ids.add(i);
            // One that the game or VISE has open stays theirs
            let theirs = (s.lookup)(id);
            let pad = if theirs.is_null() { (s.open)(id) } else { theirs };
            if pad.is_null() {
                continue;
            }
            // (SDL's sticks have down positive)
            held |= stick((s.axis)(pad, 0), (s.axis)(pad, 1).saturating_neg());
            for (b, is) in [(11, UP), (12, DOWN), (13, LEFT), (14, RIGHT), (0, ACCEPT), (1, BACK)] {
                if (s.button)(pad, b) {
                    held |= is;
                }
            }
            if theirs.is_null() {
                (s.close)(pad);
            }
        }
        (s.free)(ids.cast());
    }
    held
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sticks_have_a_dead_middle() {
        assert_eq!(stick(0, 0), 0);
        assert_eq!(stick(9000, -9000), 0);
        assert_eq!(stick(-30000, 30000), LEFT | UP);
        assert_eq!(stick(0, i16::MIN.saturating_neg()), UP);
    }
}
