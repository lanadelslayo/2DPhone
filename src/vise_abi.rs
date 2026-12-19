//! Native C ABI bindings for VISE v0.6.2..v0.9.0+ (ABI 1.2..1.10),
//! `ViseUiDrawBridge`, and `vise_gameui_api_v1` (prefix through `phone_set_screen_rect`).
//!
//! Verified directly against `letilav0/VISE` tag `v0.9.0`:
//! - `sdk/include/vise.h` (ABI 1.10)
//! - `core/include/vise/core_runtime.h`
//! - `core/include/vise/dx12_imgui_overlay.hpp`
//! - `core/include/vise/game_ui.hpp`

#![allow(dead_code)]

use std::ffi::{CString, c_char, c_void};
use std::mem::{offset_of, size_of};
use std::ptr::addr_of;
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

pub const VISE_ABI_MAJOR: u16 = 1;
pub const VISE_ABI_MIN_MINOR: u16 = 2;
pub const VISE_ABI_MAX_MINOR: u16 = 10;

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

pub const VISE_GRADIENT_HORIZONTAL: i32 = 0;
pub const VISE_GRADIENT_VERTICAL: i32 = 1;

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

pub type FnDrawRect =
    unsafe extern "C" fn(*mut c_void, f32, f32, f32, f32, f32, f32, f32, f32, f32);
pub type FnDrawRectOutline =
    unsafe extern "C" fn(*mut c_void, f32, f32, f32, f32, f32, f32, f32, f32, f32, f32);
pub type FnDrawRectGradient = unsafe extern "C" fn(
    *mut c_void,
    f32,
    f32,
    f32,
    f32,
    f32,
    f32,
    f32,
    f32,
    f32,
    f32,
    f32,
    f32,
    i32,
);
pub type FnCreateCanvas = unsafe extern "C" fn(*mut c_void, u32, u32) -> u32;
pub type FnUpdateCanvas = unsafe extern "C" fn(*mut c_void, u32, *const u8, usize, u32) -> i32;
pub type FnDrawCanvas =
    unsafe extern "C" fn(*mut c_void, u32, f32, f32, f32, f32, f32, f32, f32, f32) -> i32;
pub type FnDestroyCanvas = unsafe extern "C" fn(*mut c_void, u32);

/// Full ABI 1.10 `vise_draw_api_v1` layout. Older hosts (ABI 1.4..1.9) may pass
/// a smaller prefix (`64` or `80` bytes), so always read fields through
/// `DrawApiPtr` after checking `size`.
#[repr(C)]
pub struct ViseDrawApiV1 {
    pub size: u32,
    pub ctx: *mut c_void,
    pub viewport_width: f32,
    pub viewport_height: f32,

    // ABI 1.4 (64 bytes)
    pub draw_rect: Option<FnDrawRect>,
    pub draw_rect_outline: Option<FnDrawRectOutline>,
    pub draw_line: Option<
        unsafe extern "C" fn(*mut c_void, f32, f32, f32, f32, f32, f32, f32, f32, f32),
    >,
    pub draw_text: Option<
        unsafe extern "C" fn(*mut c_void, f32, f32, ViseStrView, f32, f32, f32, f32, f32, i32),
    >,
    pub measure_text: Option<
        unsafe extern "C" fn(*mut c_void, ViseStrView, f32, *mut f32, *mut f32),
    >,

    // ABI 1.8 (80 bytes)
    pub draw_text_px: Option<
        unsafe extern "C" fn(
            *mut c_void,
            f32,
            f32,
            ViseStrView,
            f32,
            i32,
            f32,
            f32,
            f32,
            f32,
            i32,
        ),
    >,
    pub measure_text_px: Option<
        unsafe extern "C" fn(*mut c_void, ViseStrView, f32, i32, *mut f32, *mut f32),
    >,

    // ABI 1.10 (136 bytes)
    pub draw_rect_gradient: Option<FnDrawRectGradient>,
    pub push_clip_rect: Option<unsafe extern "C" fn(*mut c_void, f32, f32, f32, f32)>,
    pub pop_clip_rect: Option<unsafe extern "C" fn(*mut c_void)>,
    pub create_canvas: Option<FnCreateCanvas>,
    pub update_canvas: Option<FnUpdateCanvas>,
    pub draw_canvas: Option<FnDrawCanvas>,
    pub destroy_canvas: Option<FnDestroyCanvas>,
}

pub const DRAW_API_1_4_SIZE: u32 = (offset_of!(ViseDrawApiV1, measure_text) + 8) as u32;
pub const DRAW_API_1_8_SIZE: u32 = (offset_of!(ViseDrawApiV1, measure_text_px) + 8) as u32;
pub const DRAW_API_1_10_SIZE: u32 = (offset_of!(ViseDrawApiV1, destroy_canvas) + 8) as u32;

/// Size-checked reader for a host-provided `*const ViseDrawApiV1` that never
/// constructs an over-wide `&ViseDrawApiV1` reference on ABI 1.4..1.9 hosts.
#[derive(Clone, Copy)]
pub struct DrawApiPtr {
    ptr: *const ViseDrawApiV1,
    size: u32,
}

impl DrawApiPtr {
    pub unsafe fn from_raw(ptr: *const ViseDrawApiV1) -> Option<Self> {
        if ptr.is_null() {
            return None;
        }
        let size = unsafe { addr_of!((*ptr).size).read() };
        if size < DRAW_API_1_4_SIZE {
            return None;
        }
        Some(Self { ptr, size })
    }

    pub fn ctx(self) -> *mut c_void {
        unsafe { addr_of!((*self.ptr).ctx).read() }
    }

    pub fn viewport(self) -> (f32, f32) {
        unsafe {
            (
                addr_of!((*self.ptr).viewport_width).read(),
                addr_of!((*self.ptr).viewport_height).read(),
            )
        }
    }

    pub fn draw_rect(self) -> Option<FnDrawRect> {
        unsafe { addr_of!((*self.ptr).draw_rect).read() }
    }

    pub fn draw_rect_outline(self) -> Option<FnDrawRectOutline> {
        unsafe { addr_of!((*self.ptr).draw_rect_outline).read() }
    }

    pub fn has_canvas_abi_1_10(self) -> bool {
        self.size >= DRAW_API_1_10_SIZE
            && self.create_canvas().is_some()
            && self.update_canvas().is_some()
            && self.draw_canvas().is_some()
            && self.destroy_canvas().is_some()
    }

    pub fn create_canvas(self) -> Option<FnCreateCanvas> {
        if self.size < DRAW_API_1_10_SIZE {
            return None;
        }
        unsafe { addr_of!((*self.ptr).create_canvas).read() }
    }

    pub fn update_canvas(self) -> Option<FnUpdateCanvas> {
        if self.size < DRAW_API_1_10_SIZE {
            return None;
        }
        unsafe { addr_of!((*self.ptr).update_canvas).read() }
    }

    pub fn draw_canvas(self) -> Option<FnDrawCanvas> {
        if self.size < DRAW_API_1_10_SIZE {
            return None;
        }
        unsafe { addr_of!((*self.ptr).draw_canvas).read() }
    }

    pub fn destroy_canvas(self) -> Option<FnDestroyCanvas> {
        if self.size < DRAW_API_1_10_SIZE {
            return None;
        }
        unsafe { addr_of!((*self.ptr).destroy_canvas).read() }
    }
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

    // ABI 1.7 (unchanged through ABI 1.10)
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
    pub draw_rect: Option<FnDrawRect>,
    pub draw_text:
        Option<unsafe extern "C" fn(*mut c_void, f32, f32, *const c_char, f32, f32, f32, f32)>,
    pub draw_line: Option<
        unsafe extern "C" fn(*mut c_void, f32, f32, f32, f32, f32, f32, f32, f32, f32),
    >,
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
    pub create_canvas: Option<FnCreateCanvas>,
    pub update_canvas: Option<FnUpdateCanvas>,
    pub draw_canvas: Option<FnDrawCanvas>,
    pub destroy_canvas: Option<FnDestroyCanvas>,
    pub get_viewport_size: Option<unsafe extern "C" fn(*mut c_void, *mut f32, *mut f32)>,
    pub push_clip_rect: Option<unsafe extern "C" fn(*mut c_void, f32, f32, f32, f32)>,
    pub pop_clip_rect: Option<unsafe extern "C" fn(*mut c_void)>,
    pub draw_rect_outline: Option<FnDrawRectOutline>,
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

// Compile-time ABI layout assertions verified against VISE v0.9.0 C headers.
const _: () = {
    assert!(size_of::<ViseStrView>() == 16);
    assert!(size_of::<ViseHandle>() == 8);
    assert!(DRAW_API_1_4_SIZE == 64);
    assert!(DRAW_API_1_8_SIZE == 80);
    assert!(DRAW_API_1_10_SIZE == 136);
    assert!(size_of::<ViseDrawApiV1>() == 136);
    assert!(offset_of!(ViseDrawApiV1, draw_rect_gradient) == 80);
    assert!(offset_of!(ViseDrawApiV1, create_canvas) == 104);
    assert!(offset_of!(ViseDrawApiV1, destroy_canvas) == 128);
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
/// and `vise_plugin_shutdown`. Always uses size-checked raw reads so older
/// ABI 1.2..1.6 hosts never suffer out-of-bounds references.
#[derive(Clone, Copy)]
pub struct HostPtr(pub *const ViseHostApiV1);
unsafe impl Send for HostPtr {}
unsafe impl Sync for HostPtr {}

impl HostPtr {
    pub fn header(self) -> Option<(u32, u16, u16, *mut c_void)> {
        if self.0.is_null() {
            return None;
        }
        unsafe {
            let size = addr_of!((*self.0).size).read();
            let major = addr_of!((*self.0).abi_major).read();
            let minor = addr_of!((*self.0).abi_minor).read();
            let ctx = addr_of!((*self.0).ctx).read();
            Some((size, major, minor, ctx))
        }
    }

    pub fn ctx(self) -> *mut c_void {
        if self.0.is_null() {
            return std::ptr::null_mut();
        }
        unsafe { addr_of!((*self.0).ctx).read() }
    }

    pub fn abi_version(self) -> (u16, u16) {
        self.header().map_or((0, 0), |(_, maj, min, _)| (maj, min))
    }

    pub fn supports_abi_1_4(self) -> bool {
        self.header()
            .is_some_and(|(size, _, minor, _)| minor >= 4 && size >= HOST_ABI_1_4_SIZE)
    }

    pub fn log_info(self, msg: &str) {
        if self.0.is_null() {
            return;
        }
        unsafe {
            if let Some(f) = addr_of!((*self.0).log).read() {
                f(self.ctx(), VISE_LOG_INFO, ViseStrView::from_str(msg));
            }
        }
    }

    pub fn has_capability(self, name: &str) -> bool {
        if self.0.is_null() {
            return false;
        }
        unsafe {
            let Some(f) = addr_of!((*self.0).query_capability).read() else {
                return false;
            };
            let mut present = 0i32;
            f(self.ctx(), ViseStrView::from_str(name), &mut present) == VISE_OK && present != 0
        }
    }

    pub fn register_tick(self, f_cb: ViseTickFn) -> Result<ViseHandle, i32> {
        let mut handle = ViseHandle::default();
        if self.0.is_null() {
            return Err(VISE_ERR_INVALID_ARG);
        }
        unsafe {
            let Some(reg) = addr_of!((*self.0).register_tick).read() else {
                return Err(VISE_ERR_NOT_SUPPORTED);
            };
            let rc = reg(self.ctx(), f_cb, std::ptr::null_mut(), &mut handle);
            if rc == VISE_OK { Ok(handle) } else { Err(rc) }
        }
    }

    pub fn unregister_tick(self, handle: ViseHandle) {
        if self.0.is_null() || !handle.is_valid() {
            return;
        }
        unsafe {
            if let Some(f) = addr_of!((*self.0).unregister_tick).read() {
                let _ = f(self.ctx(), handle);
            }
        }
    }

    pub fn register_ui(self, tab_name: &'static [u8], f_cb: ViseUiFn) -> Result<ViseHandle, i32> {
        let mut handle = ViseHandle::default();
        if self.0.is_null() {
            return Err(VISE_ERR_INVALID_ARG);
        }
        unsafe {
            let Some(reg) = addr_of!((*self.0).register_ui).read() else {
                return Err(VISE_ERR_NOT_SUPPORTED);
            };
            let rc = reg(
                self.ctx(),
                ViseStrView::from_bytes(tab_name),
                f_cb,
                std::ptr::null_mut(),
                &mut handle,
            );
            if rc == VISE_OK { Ok(handle) } else { Err(rc) }
        }
    }

    pub fn unregister_ui(self, handle: ViseHandle) {
        if self.0.is_null() || !handle.is_valid() {
            return;
        }
        unsafe {
            if let Some(f) = addr_of!((*self.0).unregister_ui).read() {
                let _ = f(self.ctx(), handle);
            }
        }
    }

    pub fn register_hud(self, f_cb: ViseHudFn) -> Result<ViseHandle, i32> {
        if !self.supports_abi_1_4() {
            return Err(VISE_ERR_NOT_SUPPORTED);
        }
        let mut handle = ViseHandle::default();
        unsafe {
            let Some(reg) = addr_of!((*self.0).register_hud).read() else {
                return Err(VISE_ERR_NOT_SUPPORTED);
            };
            let rc = reg(self.ctx(), f_cb, std::ptr::null_mut(), &mut handle);
            if rc == VISE_OK { Ok(handle) } else { Err(rc) }
        }
    }

    pub fn unregister_hud(self, handle: ViseHandle) {
        if !self.supports_abi_1_4() || !handle.is_valid() {
            return;
        }
        unsafe {
            if let Some(f) = addr_of!((*self.0).unregister_hud).read() {
                let _ = f(self.ctx(), handle);
            }
        }
    }

    pub fn register_key(self, f_cb: ViseKeyFn) -> Result<ViseHandle, i32> {
        if !self.supports_abi_1_4() {
            return Err(VISE_ERR_NOT_SUPPORTED);
        }
        let mut handle = ViseHandle::default();
        unsafe {
            let Some(reg) = addr_of!((*self.0).register_key).read() else {
                return Err(VISE_ERR_NOT_SUPPORTED);
            };
            let rc = reg(self.ctx(), f_cb, std::ptr::null_mut(), &mut handle);
            if rc == VISE_OK { Ok(handle) } else { Err(rc) }
        }
    }

    pub fn unregister_key(self, handle: ViseHandle) {
        if !self.supports_abi_1_4() || !handle.is_valid() {
            return;
        }
        unsafe {
            if let Some(f) = addr_of!((*self.0).unregister_key).read() {
                let _ = f(self.ctx(), handle);
            }
        }
    }

    pub fn invoke_native(self, hash: u64, args: &[u64]) -> Option<[u64; 2]> {
        if self.0.is_null() {
            return None;
        }
        unsafe {
            let f = addr_of!((*self.0).invoke_native).read()?;
            let mut ctx = ViseNativeCtxV1::new(args);
            if f(self.ctx(), hash, &mut ctx) == VISE_OK {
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
            let f = addr_of!((*self.0).target_image).read()?;
            let mut info = ViseTargetImageInfoV1::default();
            if f(self.ctx(), &mut info) == VISE_OK && info.base_address != 0 {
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

/// Fetches and caches `ViseUiDrawBridge` from `vise_core.dll` (used for the
/// `register_ui` settings tab and as a fallback canvas bridge on ABI 1.4..1.9).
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
