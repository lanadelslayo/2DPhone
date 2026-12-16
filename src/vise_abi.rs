//! Native C ABI bindings for VISE v0.6.2 (ABI 1.2..1.7), `ViseUiDrawBridge`,
//! and `vise_gameui_api_v1` (prefix through `phone_set_screen_rect`).
//!
//! Verified directly against `letilav0/VISE` tag `v0.6.2`:
//! - `sdk/include/vise.h` (ABI 1.7)
//! - `core/include/vise/core_runtime.h`
//! - `core/include/vise/dx12_imgui_overlay.hpp`
//! - `core/include/vise/game_ui.hpp`

#![allow(dead_code)]

use std::ffi::{CString, c_char, c_void};
use std::mem::{offset_of, size_of};
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

pub const VISE_ABI_MAJOR: u16 = 1;
pub const VISE_ABI_MIN_MINOR: u16 = 2;

pub const VISE_OK: i32 = 0;
pub const VISE_ERR_INVALID_ARG: i32 = 1;
pub const VISE_ERR_ABI_MISMATCH: i32 = 2;
pub const VISE_ERR_NOT_SUPPORTED: i32 = 3;
pub const VISE_ERR_ALREADY_REGISTERED: i32 = 4;

pub const VISE_LOG_INFO: i32 = 2;
pub const VISE_LOG_WARN: i32 = 3;

pub const VISE_KEY_MOD_SHIFT: u32 = 1 << 0;
pub const VISE_KEY_MOD_CTRL: u32 = 1 << 1;
pub const VISE_KEY_MOD_ALT: u32 = 1 << 2;
pub const VISE_KEY_MOD_REPEAT: u32 = 1 << 3;

pub const VISE_GAMEUI_NOTICE_TOAST: i32 = 1;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ViseStrView {
    pub data: *const c_char,
    pub len: usize,
}

impl ViseStrView {
    pub const fn from_bytes(s: &'static [u8]) -> Self {
        Self {
            data: s.as_ptr().cast(),
            len: s.len(),
        }
    }

    pub fn from_str(s: &str) -> Self {
        Self {
            data: s.as_ptr().cast(),
            len: s.len(),
        }
    }

    pub unsafe fn as_str<'a>(self) -> &'a str {
        if self.data.is_null() || self.len == 0 {
            return "";
        }
        let bytes = unsafe { std::slice::from_raw_parts(self.data.cast::<u8>(), self.len) };
        std::str::from_utf8(bytes).unwrap_or("")
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ViseHandle {
    pub id: u32,
    pub generation: u32,
}

impl ViseHandle {
    pub const fn is_valid(self) -> bool {
        self.id != 0
    }
}

#[repr(C)]
pub struct ViseDrawApiV1 {
    pub size: u32,
    pub ctx: *mut c_void,
    pub viewport_width: f32,
    pub viewport_height: f32,
    pub draw_rect: Option<
        unsafe extern "C" fn(*mut c_void, f32, f32, f32, f32, f32, f32, f32, f32, f32),
    >,
    pub draw_rect_outline: Option<
        unsafe extern "C" fn(*mut c_void, f32, f32, f32, f32, f32, f32, f32, f32, f32, f32),
    >,
    pub draw_line: Option<
        unsafe extern "C" fn(*mut c_void, f32, f32, f32, f32, f32, f32, f32, f32, f32),
    >,
    pub draw_text: Option<
        unsafe extern "C" fn(*mut c_void, f32, f32, ViseStrView, f32, f32, f32, f32, f32, i32),
    >,
    pub measure_text: Option<
        unsafe extern "C" fn(*mut c_void, ViseStrView, f32, *mut f32, *mut f32),
    >,
}

#[repr(C)]
pub struct ViseNativeCtxV1 {
    pub size: u32,
    pub arg_count: u32,
    pub return_count: u32,
    pub flags: u32,
    pub args: [u64; 32],
    pub returns: [u64; 4],
}

impl ViseNativeCtxV1 {
    pub fn new(args: &[u64]) -> Self {
        let mut ctx = Self {
            size: size_of::<Self>() as u32,
            arg_count: args.len().min(32) as u32,
            return_count: 0,
            flags: 0,
            args: [0; 32],
            returns: [0; 4],
        };
        for (i, &a) in args.iter().take(32).enumerate() {
            ctx.args[i] = a;
        }
        ctx
    }
}

#[repr(C)]
pub struct ViseTargetImageInfoV1 {
    pub size: u32,
    pub coff_timestamp: u32,
    pub base_address: u64,
    pub image_size: u64,
    pub build: ViseStrView,
}

impl Default for ViseTargetImageInfoV1 {
    fn default() -> Self {
        Self {
            size: size_of::<Self>() as u32,
            coff_timestamp: 0,
            base_address: 0,
            image_size: 0,
            build: ViseStrView {
                data: std::ptr::null(),
                len: 0,
            },
        }
    }
}

#[repr(C)]
pub struct VisePluginInfoV1 {
    pub size: u32,
    pub abi_major: u16,
    pub abi_minor: u16,
    pub name: ViseStrView,
    pub version: ViseStrView,
    pub author: ViseStrView,
}

pub type ViseTickFn = unsafe extern "C" fn(*mut c_void, f64);
pub type ViseUiFn = unsafe extern "C" fn(*mut c_void);
pub type ViseHudFn = unsafe extern "C" fn(*mut c_void, *const ViseDrawApiV1);
pub type ViseKeyFn = unsafe extern "C" fn(*mut c_void, u32, i32, u32);

#[repr(C)]
pub struct ViseHostApiV1 {
    pub size: u32,
    pub abi_major: u16,
    pub abi_minor: u16,
    pub ctx: *mut c_void,

    // ABI 1.0
    pub log: Option<unsafe extern "C" fn(*mut c_void, i32, ViseStrView)>,
    pub register_tick:
        Option<unsafe extern "C" fn(*mut c_void, ViseTickFn, *mut c_void, *mut ViseHandle) -> i32>,
    pub unregister_tick: Option<unsafe extern "C" fn(*mut c_void, ViseHandle) -> i32>,
    pub query_capability:
        Option<unsafe extern "C" fn(*mut c_void, ViseStrView, *mut i32) -> i32>,
    pub register_ui: Option<
        unsafe extern "C" fn(
            *mut c_void,
            ViseStrView,
            ViseUiFn,
            *mut c_void,
            *mut ViseHandle,
        ) -> i32,
    >,
    pub unregister_ui: Option<unsafe extern "C" fn(*mut c_void, ViseHandle) -> i32>,

    // ABI 1.1
    pub invoke_native:
        Option<unsafe extern "C" fn(*mut c_void, u64, *mut ViseNativeCtxV1) -> i32>,
    pub invoke_interface:
        Option<unsafe extern "C" fn(*mut c_void, u32, u32, *mut ViseNativeCtxV1) -> i32>,
    pub resolve_native_name:
        Option<unsafe extern "C" fn(*mut c_void, ViseStrView, *mut u64) -> i32>,

    // ABI 1.2
    pub is_menu_open: Option<unsafe extern "C" fn(*mut c_void, *mut i32) -> i32>,
    pub target_image:
        Option<unsafe extern "C" fn(*mut c_void, *mut ViseTargetImageInfoV1) -> i32>,

    // ABI 1.3
    pub subscribe_event: *const c_void,
    pub unsubscribe_event: *const c_void,
    pub emit_event: *const c_void,

    // ABI 1.4
    pub register_script: *const c_void,
    pub unregister_script: *const c_void,
    pub script_wait: *const c_void,
    pub register_hud:
        Option<unsafe extern "C" fn(*mut c_void, ViseHudFn, *mut c_void, *mut ViseHandle) -> i32>,
    pub unregister_hud: Option<unsafe extern "C" fn(*mut c_void, ViseHandle) -> i32>,
    pub register_key:
        Option<unsafe extern "C" fn(*mut c_void, ViseKeyFn, *mut c_void, *mut ViseHandle) -> i32>,
    pub unregister_key: Option<unsafe extern "C" fn(*mut c_void, ViseHandle) -> i32>,

    // ABI 1.5
    pub register_pause_entry: *const c_void,
    pub unregister_pause_entry: *const c_void,
    pub set_pause_page_active: *const c_void,
    pub return_to_pause_entry: *const c_void,

    // ABI 1.6
    pub register_hook: *const c_void,
    pub unregister_hook: *const c_void,

    // ABI 1.7
    pub read_log: *const c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ViseUiDrawBridge {
    pub size: u32,
    pub ctx: *mut c_void,

    pub begin_window:
        Option<unsafe extern "C" fn(*mut c_void, *const c_char, f32, f32, f32, f32, u32) -> i32>,
    pub end_window: Option<unsafe extern "C" fn(*mut c_void)>,
    pub text: Option<unsafe extern "C" fn(*mut c_void, *const c_char)>,
    pub button: Option<unsafe extern "C" fn(*mut c_void, *const c_char) -> i32>,
    pub checkbox: Option<unsafe extern "C" fn(*mut c_void, *const c_char, *mut i32) -> i32>,
    pub slider_float:
        Option<unsafe extern "C" fn(*mut c_void, *const c_char, *mut f32, f32, f32) -> i32>,
    pub slider_int:
        Option<unsafe extern "C" fn(*mut c_void, *const c_char, *mut i32, i32, i32) -> i32>,
    pub separator: Option<unsafe extern "C" fn(*mut c_void)>,
    pub same_line: Option<unsafe extern "C" fn(*mut c_void)>,
    pub push_style_color: Option<unsafe extern "C" fn(*mut c_void, u32, f32, f32, f32, f32)>,
    pub pop_style_color: Option<unsafe extern "C" fn(*mut c_void, i32)>,
    pub draw_rect:
        Option<unsafe extern "C" fn(*mut c_void, f32, f32, f32, f32, f32, f32, f32, f32, f32)>,
    pub draw_text:
        Option<unsafe extern "C" fn(*mut c_void, f32, f32, *const c_char, f32, f32, f32, f32)>,
    pub draw_line:
        Option<unsafe extern "C" fn(*mut c_void, f32, f32, f32, f32, f32, f32, f32, f32, f32)>,
    pub draw_image: Option<
        unsafe extern "C" fn(*mut c_void, *const c_char, f32, f32, f32, f32, f32, f32, f32, f32) -> i32,
    >,
    pub load_font: Option<unsafe extern "C" fn(*mut c_void, *const c_char, f32) -> u32>,
    pub push_font: Option<unsafe extern "C" fn(*mut c_void, u32) -> i32>,
    pub pop_font: Option<unsafe extern "C" fn(*mut c_void)>,
    pub measure_text:
        Option<unsafe extern "C" fn(*mut c_void, *const c_char, u32, *mut f32, *mut f32)>,
    pub draw_text_ex: Option<
        unsafe extern "C" fn(*mut c_void, f32, f32, *const c_char, f32, f32, f32, f32, u32),
    >,

    // Appended for live streaming RGBA8 canvases and clipped phone/HUD layout.
    pub create_canvas: Option<unsafe extern "C" fn(*mut c_void, u32, u32) -> u32>,
    pub update_canvas:
        Option<unsafe extern "C" fn(*mut c_void, u32, *const u8, usize, u32) -> i32>,
    pub draw_canvas:
        Option<unsafe extern "C" fn(*mut c_void, u32, f32, f32, f32, f32, f32, f32, f32, f32) -> i32>,
    pub destroy_canvas: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    pub get_viewport_size: Option<unsafe extern "C" fn(*mut c_void, *mut f32, *mut f32)>,
    pub push_clip_rect: Option<unsafe extern "C" fn(*mut c_void, f32, f32, f32, f32)>,
    pub pop_clip_rect: Option<unsafe extern "C" fn(*mut c_void)>,
    pub draw_rect_outline: Option<
        unsafe extern "C" fn(*mut c_void, f32, f32, f32, f32, f32, f32, f32, f32, f32, f32),
    >,
}

unsafe impl Send for ViseUiDrawBridge {}
unsafe impl Sync for ViseUiDrawBridge {}

/// Prefix of `vise_gameui_api_v1` (`core/include/vise/game_ui.hpp`) up through
/// `phone_set_screen_rect`. `vise_core_get_gameui_api` safely copies up to the
/// caller's buffer size and writes the copied byte count into `size`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ViseGameUiApiPrefix {
    pub size: u32,
    pub version: u32,
    pub available: u32,
    pub reserved: u32,
    pub ctx: *mut c_void,

    pub status: Option<unsafe extern "C" fn(*mut c_void, *mut *const c_char) -> i32>,
    pub notice_show: Option<
        unsafe extern "C" fn(
            *mut c_void,
            i32,
            *const c_char,
            *const c_char,
            u64,
            f32,
            *const *const c_char,
            u32,
            *mut u32,
        ) -> i32,
    >,
    pub notice_cancel: *const c_void,
    pub hud_show: *const c_void,
    pub hud_poll: *const c_void,
    pub prompt_show: *const c_void,
    pub prompt_pressed: *const c_void,
    pub prompt_hide: *const c_void,
    pub group_show: *const c_void,
    pub group_poll: *const c_void,
    pub group_close: *const c_void,
    pub page_show: *const c_void,
    pub page_close: *const c_void,
    pub page_update: *const c_void,
    pub page_poll: *const c_void,
    pub phone_app_add: *const c_void,
    pub phone_app_remove: *const c_void,
    pub phone_reminder_add: *const c_void,
    pub phone_message_send: *const c_void,
    pub phone_feed_post: *const c_void,
    pub phone_wallpaper_set: *const c_void,
    pub phone_picture_set: *const c_void,
    pub pause_row_add: *const c_void,
    pub pause_row_remove: *const c_void,
    pub settings_section_add: *const c_void,
    pub settings_section_remove: *const c_void,
    pub settings_row_add: *const c_void,
    pub settings_row_remove: *const c_void,
    pub settings_row_add_ex: *const c_void,
    pub settings_row_poll: *const c_void,
    pub radio_station_add: *const c_void,
    pub radio_station_remove: *const c_void,
    pub radio_tile_set: *const c_void,
    pub picture_load: *const c_void,
    pub picture_release: *const c_void,
    pub picture_bind: *const c_void,
    pub game_atlas: *const c_void,
    pub texture_set_request: *const c_void,
    pub texture_set_release: *const c_void,
    pub phone_is_open: Option<unsafe extern "C" fn(*mut c_void, *mut i32) -> i32>,
    pub phone_screen_rect:
        Option<unsafe extern "C" fn(*mut c_void, *mut f32, *mut f32, *mut f32, *mut f32) -> i32>,
    pub phone_set_screen_rect:
        Option<unsafe extern "C" fn(*mut c_void, f32, f32, f32, f32) -> i32>,
}

unsafe impl Send for ViseGameUiApiPrefix {}
unsafe impl Sync for ViseGameUiApiPrefix {}

// Compile-time ABI layout assertions verified against VISE v0.6.2 C headers.
const _: () = {
    assert!(size_of::<ViseStrView>() == 16);
    assert!(size_of::<ViseHandle>() == 8);
    assert!(size_of::<ViseDrawApiV1>() == 64);
    assert!(size_of::<ViseNativeCtxV1>() == 304);
    assert!(size_of::<ViseTargetImageInfoV1>() == 40);
    assert!(size_of::<VisePluginInfoV1>() == 56);
    assert!(offset_of!(ViseHostApiV1, resolve_native_name) + 8 == 88);
    assert!(offset_of!(ViseHostApiV1, target_image) + 8 == 104);
    assert!(offset_of!(ViseHostApiV1, unregister_key) + 8 == 184);
    assert!(offset_of!(ViseHostApiV1, unregister_hook) + 8 == 232);
    assert!(size_of::<ViseHostApiV1>() == 240);
    assert!(offset_of!(ViseUiDrawBridge, create_canvas) == 176);
    assert!(offset_of!(ViseUiDrawBridge, draw_rect_outline) == 232);
    assert!(size_of::<ViseUiDrawBridge>() == 240);
    assert!(offset_of!(ViseGameUiApiPrefix, notice_show) == 32);
    assert!(offset_of!(ViseGameUiApiPrefix, phone_is_open) == 336);
    assert!(offset_of!(ViseGameUiApiPrefix, phone_set_screen_rect) == 352);
    assert!(size_of::<ViseGameUiApiPrefix>() == 360);
};

pub const HOST_ABI_1_2_SIZE: u32 = (offset_of!(ViseHostApiV1, target_image) + 8) as u32;
pub const HOST_ABI_1_4_SIZE: u32 = (offset_of!(ViseHostApiV1, unregister_key) + 8) as u32;

/// Thread-safe handle to the host API pointer valid between `vise_plugin_init`
/// and `vise_plugin_shutdown`.
#[derive(Clone, Copy)]
pub struct HostPtr(pub *const ViseHostApiV1);
unsafe impl Send for HostPtr {}
unsafe impl Sync for HostPtr {}

impl HostPtr {
    pub fn log_info(self, msg: &str) {
        if self.0.is_null() {
            return;
        }
        unsafe {
            let h = &*self.0;
            if let Some(f) = h.log {
                f(h.ctx, VISE_LOG_INFO, ViseStrView::from_str(msg));
            }
        }
    }

    pub fn has_capability(self, name: &str) -> bool {
        if self.0.is_null() {
            return false;
        }
        unsafe {
            let h = &*self.0;
            let Some(f) = h.query_capability else {
                return false;
            };
            let mut present = 0i32;
            f(h.ctx, ViseStrView::from_str(name), &mut present) == VISE_OK && present != 0
        }
    }

    pub fn supports_abi_1_4(self) -> bool {
        if self.0.is_null() {
            return false;
        }
        unsafe {
            let h = &*self.0;
            h.abi_minor >= 4 && h.size >= HOST_ABI_1_4_SIZE
        }
    }

    pub fn invoke_native(self, hash: u64, args: &[u64]) -> Option<[u64; 2]> {
        if self.0.is_null() {
            return None;
        }
        unsafe {
            let h = &*self.0;
            let f = h.invoke_native?;
            let mut ctx = ViseNativeCtxV1::new(args);
            if f(h.ctx, hash, &mut ctx) == VISE_OK {
                Some([ctx.returns[0], ctx.returns[1]])
            } else {
                None
            }
        }
    }

    pub fn target_image(self) -> Option<(usize, usize, String)> {
        if self.0.is_null() {
            return None;
        }
        unsafe {
            let h = &*self.0;
            let f = h.target_image?;
            let mut info = ViseTargetImageInfoV1::default();
            if f(h.ctx, &mut info) == VISE_OK && info.base_address != 0 {
                let build = info.build.as_str().to_string();
                Some((info.base_address as usize, info.image_size as usize, build))
            } else {
                None
            }
        }
    }
}

type FnGetUiBridge = unsafe extern "C" fn(*mut c_void, u32) -> i32;
type FnGetGameUiApi = unsafe extern "C" fn(*mut c_void, u32) -> i32;

fn vise_core_module() -> *mut c_void {
    let name: Vec<u16> = "vise_core.dll\0".encode_utf16().collect();
    unsafe { GetModuleHandleW(name.as_ptr()) }
}

static UI_BRIDGE: OnceLock<ViseUiDrawBridge> = OnceLock::new();
static GAMEUI_BRIDGE: Mutex<Option<ViseGameUiApiPrefix>> = Mutex::new(None);

/// Fetches and caches `ViseUiDrawBridge` from `vise_core.dll` (requires canvas support).
pub fn ui_bridge() -> Option<&'static ViseUiDrawBridge> {
    if let Some(b) = UI_BRIDGE.get() {
        return Some(b);
    }
    let module = vise_core_module();
    if module.is_null() {
        return None;
    }
    let proc = unsafe { GetProcAddress(module, b"vise_core_get_ui_bridge\0".as_ptr()) }?;
    let get_bridge: FnGetUiBridge = unsafe { std::mem::transmute_copy(&proc) };
    let mut bridge: ViseUiDrawBridge = unsafe { std::mem::zeroed() };
    bridge.size = size_of::<ViseUiDrawBridge>() as u32;
    let ok = unsafe {
        get_bridge(
            (&mut bridge as *mut ViseUiDrawBridge).cast(),
            size_of::<ViseUiDrawBridge>() as u32,
        )
    };
    let min_canvas_size = (offset_of!(ViseUiDrawBridge, draw_rect_outline) + 8) as u32;
    if ok == 0 || bridge.size < min_canvas_size || bridge.create_canvas.is_none() {
        return None;
    }
    let _ = UI_BRIDGE.set(bridge);
    UI_BRIDGE.get()
}

/// Fetches and caches `vise_gameui_api_v1` prefix once `vise_core.dll` publishes it.
pub fn gameui_api() -> Option<ViseGameUiApiPrefix> {
    if let Ok(guard) = GAMEUI_BRIDGE.lock() {
        if let Some(api) = *guard {
            return Some(api);
        }
    }
    let module = vise_core_module();
    if module.is_null() {
        return None;
    }
    let proc = unsafe { GetProcAddress(module, b"vise_core_get_gameui_api\0".as_ptr()) }?;
    let get_api: FnGetGameUiApi = unsafe { std::mem::transmute_copy(&proc) };
    let mut api: ViseGameUiApiPrefix = unsafe { std::mem::zeroed() };
    api.size = size_of::<ViseGameUiApiPrefix>() as u32;
    let ok = unsafe {
        get_api(
            (&mut api as *mut ViseGameUiApiPrefix).cast(),
            size_of::<ViseGameUiApiPrefix>() as u32,
        )
    };
    if ok == 0 || api.available == 0 {
        return None;
    }
    if let Ok(mut guard) = GAMEUI_BRIDGE.lock() {
        *guard = Some(api);
    }
    Some(api)
}

pub fn gameui_reset() {
    if let Ok(mut guard) = GAMEUI_BRIDGE.lock() {
        *guard = None;
    }
}

/// Shows a native GTA VI HUD toast via `vise_gameui_api_v1::notice_show`.
/// Must be called on the script tick thread.
pub fn show_toast(title: &str, body: &str) {
    let Some(api) = gameui_api() else { return };
    let min_sz = (offset_of!(ViseGameUiApiPrefix, notice_show) + 8) as u32;
    if api.size < min_sz {
        return;
    }
    let Some(f) = api.notice_show else { return };
    let Ok(ctitle) = CString::new(title) else { return };
    let Ok(cbody) = CString::new(body) else { return };
    let mut out_id = 0u32;
    unsafe {
        let _ = f(
            api.ctx,
            VISE_GAMEUI_NOTICE_TOAST,
            ctitle.as_ptr(),
            cbody.as_ptr(),
            0,
            2.5,
            std::ptr::null(),
            0,
            &mut out_id,
        );
    }
}

pub fn phone_screen_rect() -> Option<[f32; 4]> {
    let api = gameui_api()?;
    let min_sz = (offset_of!(ViseGameUiApiPrefix, phone_screen_rect) + 8) as u32;
    if api.size < min_sz {
        return None;
    }
    let f = api.phone_screen_rect?;
    let (mut x, mut y, mut w, mut h) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    if unsafe { f(api.ctx, &mut x, &mut y, &mut w, &mut h) } == VISE_OK {
        Some([x, y, w, h])
    } else {
        None
    }
}

pub fn phone_set_screen_rect(rect: [f32; 4]) -> bool {
    let Some(api) = gameui_api() else {
        return false;
    };
    let min_sz = (offset_of!(ViseGameUiApiPrefix, phone_set_screen_rect) + 8) as u32;
    if api.size < min_sz {
        return false;
    }
    let Some(f) = api.phone_set_screen_rect else {
        return false;
    };
    unsafe { f(api.ctx, rect[0], rect[1], rect[2], rect[3]) == VISE_OK }
}
