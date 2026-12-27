//! GPU capture of what the phone shows: the game's own 512x1024 phone screen, or the
//! 690x1206 render target that VISE phone apps put on the phone in its place.
//!
//! Hooks `ID3D12CommandQueue::ExecuteCommandLists` and
//! `ID3D12GraphicsCommandList7::Barrier` via race-free CAS vtable slot swapping.
//!
//! Captures **after** calling the original `Barrier`, so if PandaMart (`phonemod`)
//! is also installed, PandaMart's icon and pages are already drawn onto the phone
//! screen texture before we copy it out — regardless of hook order.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
    DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW,
};
use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};

use crate::{SHOW_2D_PHONE, log, perf};

/// Which of the two pictures a frame shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Screen {
    /// The game's own phone screen (the home screen, the game's apps, PandaMart's pages).
    Home = 0,
    /// The render target of a VISE phone app (the vise-apps folder, Shrike, Discord RPC): it
    /// covers the game's own screen, which stays as it was under it.
    App = 1,
}

impl Screen {
    pub const ALL: [Screen; 2] = [Screen::Home, Screen::App];

    pub const fn size(self) -> (u32, u32) {
        match self {
            Screen::Home => (512, 1024),
            Screen::App => (690, 1206),
        }
    }

    /// The size it is handed on in: VISE takes no canvas over 1024 pixels a side
    /// (`kMaxLiveCanvasDim`), so an app's picture is made less tall.
    pub const fn canvas_size(self) -> (u32, u32) {
        let (w, h) = self.size();
        (w, if h > CANVAS_MAX { CANVAS_MAX } else { h })
    }

    fn of_size(w: u64, h: u32) -> Option<Screen> {
        Screen::ALL
            .into_iter()
            .find(|s| (w, h) == (u64::from(s.size().0), s.size().1))
    }
}

const CANVAS_MAX: u32 = 1024;

/// The game redraws both screens only now and then in third person: 40 to 900 ms between two
/// pictures, and an app once went 1228 ms without one. So an app that says nothing when it goes is
/// taken to be gone only after this long, and once the game's own screen was drawn this often
/// without it. The time covers a screen drawn often, the count one drawn rarely and a stutter.
const APP_GONE_MS: u64 = 1500;
const APP_GONE_HOME_DRAWS: u64 = 8;
/// After the vise-apps folder said that it left, a picture of it can still be on its way.
const LEFT_QUIET_MS: u64 = 400;
const SLOTS: usize = 8;
/// Bytes of a readback buffer that holds either screen (rows padded to 256 bytes).
const SLOT_BYTES: u64 = {
    let mut most = 0;
    let mut i = 0;
    while i < Screen::ALL.len() {
        let (w, h) = Screen::ALL[i].size();
        let bytes = (w as u64 * 4).next_multiple_of(256) * h as u64;
        if bytes > most {
            most = bytes;
        }
        i += 1;
    }
    most
};
/// Fallback settle time for a readback whose command list was never matched in
/// `ExecuteCommandLists` (so no per-slot fence was signalled for it).
const UNMATCHED_SETTLE_MS: u64 = 250;
/// `SLOT_FENCE_VALUE` marker: copy recorded but its command list not yet submitted.
const NOT_SUBMITTED: u64 = u64::MAX;

/// Per-slot command list that recorded the copy and is awaiting submission (0 = none).
static PENDING_LIST: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];
/// Raw `ID3D12Fence` per slot. Fences are intentionally leaked (never released)
/// so `execute` can signal them lock-free on any queue thread.
static SLOT_FENCE: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];
/// Fence value signalled right after the slot's command list was submitted.
static SLOT_FENCE_VALUE: [AtomicU64; SLOTS] = [const { AtomicU64::new(NOT_SUBMITTED) }; SLOTS];
static FENCE_COUNTER: AtomicU64 = AtomicU64::new(0);
static FALLBACK_LOGGED: AtomicBool = AtomicBool::new(false);
static FENCE_LOGGED: AtomicBool = AtomicBool::new(false);

/// Minimum time between phone-screen captures (set from `capture_fps`).
static CAPTURE_INTERVAL_MS: AtomicU64 = AtomicU64::new(33);
static INSTALLED: AtomicBool = AtomicBool::new(false);
static UNLOADING: AtomicBool = AtomicBool::new(false);
/// The game is paused: nothing is copied, so the last picture stays.
static PAUSED: AtomicBool = AtomicBool::new(false);
static IN_HOOK_COUNT: AtomicUsize = AtomicUsize::new(0);

static LIFECYCLE_LOCK: Mutex<()> = Mutex::new(());
static WRAP_LOCK: Mutex<()> = Mutex::new(());

static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static TABLES: [AtomicUsize; 16] = [const { AtomicUsize::new(0) }; 16];
static ORIGINALS: [AtomicUsize; 16] = [const { AtomicUsize::new(0) }; 16];
static BARRIER_SLOT: AtomicUsize = AtomicUsize::new(0);
static ECL_SLOT_ADDR: AtomicUsize = AtomicUsize::new(0);
static ECL_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
/// Command-list vtables `execute` has already inspected (wrapped or not), so it
/// never repeats a QueryInterface for the same list type.
static SEEN: [AtomicUsize; 32] = [const { AtomicUsize::new(0) }; 32];

/// When each screen was last copied (indexed by `Screen`).
static LAST_CAPTURE_MS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static COVER: Cover = Cover::new();
/// The `Screen` copied last, +1 (0 = none), to log each change once.
static LAST_SCREEN: AtomicUsize = AtomicUsize::new(0);
static CAPTURES: AtomicU64 = AtomicU64::new(0);
/// Bumped lock-free on phone open/close so the script tick never blocks on `RING`.
static SESSION_ID: AtomicU64 = AtomicU64::new(1);
/// Phone-shaped texture transitions logged in the current phone session.
static SESSION_LOGGED: AtomicU64 = AtomicU64::new(0);
const SESSION_LOG_MAX: u64 = 10;
/// A non-blank phone screen frame has been read back in the current phone session.
static HAS_CONTENT: AtomicBool = AtomicBool::new(false);

thread_local! {
    static IN_READBACK: Cell<bool> = const { Cell::new(false) };
}

pub fn set_capture_fps(fps: u32) {
    let fps = fps.clamp(5, 60) as u64;
    CAPTURE_INTERVAL_MS.store(1000 / fps, Ordering::Relaxed);
}

pub fn capture_interval_ms() -> u64 {
    CAPTURE_INTERVAL_MS.load(Ordering::Relaxed)
}

pub fn installed() -> bool {
    INSTALLED.load(Ordering::Acquire)
}

pub fn session_id() -> u64 {
    SESSION_ID.load(Ordering::Acquire)
}

fn seen(table: usize) -> bool {
    SEEN.iter().any(|t| t.load(Ordering::Relaxed) == table)
}

fn mark_seen(table: usize) {
    for t in &SEEN {
        match t.compare_exchange(0, table, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return,
            Err(cur) if cur == table => return,
            Err(_) => {}
        }
    }
}

pub fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// Atomically installs `to` at vtable `slot`, publishing the replaced function
/// pointer into `orig_store` *before* the CAS commits so concurrent callers
/// never observe `0` or self-recurse on a copied vtable.
unsafe fn install_slot_safe(
    slot: usize,
    to: usize,
    orig_store: &AtomicUsize,
) -> Result<usize, &'static str> {
    let mut old = 0u32;
    if unsafe { VirtualProtect(slot as *const _, 8, PAGE_READWRITE, &mut old) } == 0 {
        return Err("vtable slot not writable");
    }
    let atom = unsafe { AtomicUsize::from_ptr(slot as *mut usize) };
    let mut cur = atom.load(Ordering::Acquire);
    let result = loop {
        if cur == 0 {
            break Err("vtable slot is null");
        }
        if cur == to {
            break Err("already hooked");
        }
        orig_store.store(cur, Ordering::Release);
        match atom.compare_exchange_weak(cur, to, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break Ok(cur),
            Err(next) => cur = next,
        }
    };
    unsafe { VirtualProtect(slot as *const _, 8, old, &mut old) };
    result
}

unsafe fn restore_slot_if(slot: usize, expected: usize, to: usize) -> bool {
    let mut old = 0u32;
    unsafe {
        if VirtualProtect(slot as *const _, 8, PAGE_READWRITE, &mut old) == 0 {
            return false;
        }
        let ok = AtomicUsize::from_ptr(slot as *mut usize)
            .compare_exchange(expected, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        VirtualProtect(slot as *const _, 8, old, &mut old);
        ok
    }
}

struct HookGuard;
impl HookGuard {
    #[inline]
    fn enter() -> Self {
        IN_HOOK_COUNT.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for HookGuard {
    #[inline]
    fn drop(&mut self) {
        IN_HOOK_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
}

fn original_for(table: usize) -> usize {
    for (i, t) in TABLES.iter().enumerate() {
        if t.load(Ordering::Acquire) == table {
            return ORIGINALS[i].load(Ordering::Acquire);
        }
    }
    0
}

unsafe fn wrap_table(table: usize, slot: usize) -> bool {
    let _lock = WRAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if UNLOADING.load(Ordering::Acquire) {
        return false;
    }
    if original_for(table) != 0 {
        return true;
    }
    let detour = barrier as *const () as usize;
    let slot_addr = table + slot * 8;
    let cur = unsafe { AtomicUsize::from_ptr(slot_addr as *mut usize).load(Ordering::Acquire) };
    if cur == 0 {
        return false;
    }
    // Heap-copied vtables (e.g. Streamline/D3D12 templates copied after we wrapped
    // the base vtable) can already point to `barrier`: never wrap them again or
    // `ORIGINALS[free]` would point back to `barrier` and stack-overflow.
    if cur == detour {
        log::info(&format!(
            "capture: Barrier vtable {table:#x} already routes to Phone2D; skipping self-wrap"
        ));
        return true;
    }
    let Some(free) = TABLES.iter().position(|t| t.load(Ordering::Acquire) == 0) else {
        return false;
    };

    // Publish table metadata *before* the CAS activates our detour so concurrent
    // Barrier calls on other threads immediately resolve ORIGINALS[free].
    BARRIER_SLOT.store(slot, Ordering::Release);
    ORIGINALS[free].store(cur, Ordering::Release);
    TABLES[free].store(table, Ordering::Release);

    match unsafe { install_slot_safe(slot_addr, detour, &ORIGINALS[free]) } {
        Ok(was) => {
            log::info(&format!("capture: wrapped Barrier vtable {table:#x} (prev={was:#x})"));
            true
        }
        Err(reason) => {
            TABLES[free].store(0, Ordering::Release);
            ORIGINALS[free].store(0, Ordering::Release);
            if reason == "already hooked" {
                true
            } else {
                log::warn(&format!("capture: wrap_table({table:#x}) failed: {reason}"));
                false
            }
        }
    }
}

type Ecl = unsafe extern "system" fn(*mut core::ffi::c_void, u32, *const *mut core::ffi::c_void);
type Barrier = unsafe extern "system" fn(*mut core::ffi::c_void, u32, *const D3D12_BARRIER_GROUP);

unsafe extern "system" fn execute(
    this: *mut core::ffi::c_void,
    count: u32,
    lists: *const *mut core::ffi::c_void,
) {
    let _guard = HookGuard::enter();
    perf::ECL_CALLS.fetch_add(1, Ordering::Relaxed);
    if !UNLOADING.load(Ordering::Acquire) && !lists.is_null() {
        for &list in unsafe { std::slice::from_raw_parts(lists, count as usize) } {
            if list.is_null() {
                continue;
            }
            let table = unsafe { *(list as *const usize) };
            if seen(table) {
                continue;
            }
            perf::ECL_QI.fetch_add(1, Ordering::Relaxed);
            let graphics = unsafe { ID3D12CommandList::from_raw_borrowed(&list) }
                .and_then(|l| l.cast::<ID3D12GraphicsCommandList7>().ok());
            if let Some(g) = graphics {
                let gtable = unsafe { *(g.as_raw() as *const usize) };
                let slot = std::mem::offset_of!(ID3D12GraphicsCommandList7_Vtbl, Barrier) / 8;
                let _ = unsafe { wrap_table(gtable, slot) };
                mark_seen(gtable);
            }
            mark_seen(table);
        }
    }
    let orig_addr = ECL_ORIGINAL.load(Ordering::Acquire);
    if orig_addr == 0 || orig_addr == execute as *const () as usize {
        return;
    }
    let original: Ecl = unsafe { std::mem::transmute(orig_addr) };
    unsafe { original(this, count, lists) };

    // Signal the per-slot fence of any readback copy that was just submitted, so
    // `poll_into` maps the buffer only after the GPU really finished the copy.
    if !lists.is_null() && count > 0 && PENDING_LIST.iter().any(|p| p.load(Ordering::Acquire) != 0) {
        let submitted = unsafe { std::slice::from_raw_parts(lists, count as usize) };
        for i in 0..SLOTS {
            let p = PENDING_LIST[i].load(Ordering::Acquire);
            if p == 0 || !submitted.iter().any(|&l| l as usize == p) {
                continue;
            }
            if PENDING_LIST[i]
                .compare_exchange(p, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }
            let fence_ptr = SLOT_FENCE[i].load(Ordering::Acquire) as *mut core::ffi::c_void;
            let queue = unsafe { ID3D12CommandQueue::from_raw_borrowed(&this) };
            let fence = unsafe { ID3D12Fence::from_raw_borrowed(&fence_ptr) };
            if let (Some(q), Some(f)) = (queue, fence) {
                let v = FENCE_COUNTER.fetch_add(1, Ordering::AcqRel) + 1;
                if unsafe { q.Signal(f, v) }.is_ok() {
                    SLOT_FENCE_VALUE[i].store(v, Ordering::Release);
                }
            }
        }
    }
}

struct ReadbackSlot {
    buffer: ID3D12Resource,
    _fence: ID3D12Fence,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    written_ms: u64,
    seq: u64,
    session: u64,
    read: bool,
}

struct RingState {
    device: usize,
    slots: Vec<ReadbackSlot>,
    /// The app picture handed on last, as it was read, and the phone session it was in.
    last_app: Vec<u8>,
    shown_app: u64,
}

unsafe impl Send for ReadbackSlot {}
unsafe impl Send for RingState {}

static RING: Mutex<RingState> = Mutex::new(RingState {
    device: 0,
    slots: Vec::new(),
    last_app: Vec::new(),
    shown_app: 0,
});

/// Drops the ring *without* releasing its readback buffers and fences: a command
/// list recorded by `record_readback` may still be queued or executing on the GPU,
/// and releasing a resource it writes to can remove the D3D12 device. Leaks
/// ~27 MB per retirement (device change or plugin reload only).
fn retire_slots(ring: &mut RingState) {
    for i in 0..SLOTS {
        PENDING_LIST[i].store(0, Ordering::Release);
        SLOT_FENCE_VALUE[i].store(NOT_SUBMITTED, Ordering::Release);
    }
    std::mem::forget(std::mem::take(&mut ring.slots));
    ring.device = 0;
}

pub fn install() -> Result<(), String> {
    let _guard = LIFECYCLE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if UNLOADING.load(Ordering::Acquire) {
        return Err("shutting down".into());
    }
    if INSTALLED.load(Ordering::Acquire) {
        return Ok(());
    }

    unsafe {
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(None, D3D_FEATURE_LEVEL_11_0, &mut device)
            .map_err(|e| format!("D3D12CreateDevice: {e}"))?;
        let device = device.ok_or("no D3D12 device")?;
        let allocator: ID3D12CommandAllocator = device
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
            .map_err(|e| e.to_string())?;
        let list: ID3D12GraphicsCommandList = device
            .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
            .map_err(|e| e.to_string())?;
        let list7: ID3D12GraphicsCommandList7 = list
            .cast()
            .map_err(|e| format!("no ID3D12GraphicsCommandList7: {e}"))?;
        // Read the Barrier entry point as fallback for copied vtables; the game's
        // own command-list vtables are wrapped lazily from ExecuteCommandLists.
        let table = *(list7.as_raw() as *const usize);
        let slot = std::mem::offset_of!(ID3D12GraphicsCommandList7_Vtbl, Barrier) / 8;
        let real_barrier = *((table + slot * 8) as *const usize);
        if real_barrier == 0 || real_barrier == barrier as *const () as usize {
            return Err("command list Barrier slot is invalid".into());
        }
        ORIGINAL.store(real_barrier, Ordering::Release);
        let _ = list.Close();
        drop(list7);
        drop(list);
        drop(allocator);

        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
            .map_err(|e| e.to_string())?;
        let qtable = *(queue.as_raw() as *const usize);
        let qslot = std::mem::offset_of!(ID3D12CommandQueue_Vtbl, ExecuteCommandLists) / 8;
        let qslot_addr = qtable + qslot * 8;
        ECL_SLOT_ADDR.store(qslot_addr, Ordering::Release);
        let was = install_slot_safe(qslot_addr, execute as *const () as usize, &ECL_ORIGINAL)
            .map_err(|e| format!("ExecuteCommandLists hook failed: {e}"))?;
        INSTALLED.store(true, Ordering::Release);
        log::info(&format!(
            "capture: hooked ExecuteCommandLists vtable {qtable:#x} (prev={was:#x})"
        ));

        // The queue vtable is shared with the game's queues, so our probe queue and
        // device reference can be released immediately.
        drop(queue);
        drop(device);
    }
    Ok(())
}

/// Safely tears down D3D12 vtable hooks on VISE plugin shutdown / reload.
/// Restores any vtable slot that still points to us; if another mod (such as
/// PandaMart) chained on top of our hook, pins our DLL in memory as a
/// zero-overhead passthrough so unloading never jumps into unmapped code.
pub fn uninstall() {
    let _guard = LIFECYCLE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    UNLOADING.store(true, Ordering::Release);
    if !INSTALLED.swap(false, Ordering::AcqRel) {
        return;
    }

    let mut all_restored = true;
    let ecl_addr = ECL_SLOT_ADDR.load(Ordering::Acquire);
    let ecl_orig = ECL_ORIGINAL.load(Ordering::Acquire);
    if ecl_addr != 0 && ecl_orig != 0 {
        if !unsafe { restore_slot_if(ecl_addr, execute as *const () as usize, ecl_orig) } {
            all_restored = false;
        }
    }

    let bslot = BARRIER_SLOT.load(Ordering::Acquire);
    if bslot != 0 {
        let _wlock = WRAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for i in 0..TABLES.len() {
            let tbl = TABLES[i].load(Ordering::Acquire);
            let orig = ORIGINALS[i].load(Ordering::Acquire);
            if tbl != 0 && orig != 0 {
                if !unsafe {
                    restore_slot_if(tbl + bslot * 8, barrier as *const () as usize, orig)
                } {
                    all_restored = false;
                }
            }
        }
    }

    // Drain any concurrent calls already inside our detours.
    let start = Instant::now();
    while IN_HOOK_COUNT.load(Ordering::Acquire) > 0 && start.elapsed().as_millis() < 50 {
        std::thread::yield_now();
    }

    if let Ok(mut ring) = RING.lock() {
        retire_slots(&mut ring);
    }

    if !all_restored || IN_HOOK_COUNT.load(Ordering::Acquire) > 0 {
        let mut pinned = std::ptr::null_mut();
        unsafe {
            let _ = GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
                barrier as *const () as *const u16,
                &mut pinned,
            );
        }
        log::info("capture: chained vtable hook detected on unload; pinned module as passthrough");
    } else {
        log::info("capture: cleanly restored all D3D12 vtable hooks");
    }
}

fn is_phone_shaped(d: &D3D12_RESOURCE_DESC) -> bool {
    d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && (128..=1024).contains(&d.Width)
        && u64::from(d.Height) == d.Width * 2
}

fn phone_screen(d: &D3D12_RESOURCE_DESC) -> Option<Screen> {
    let rgba8 = d.Format == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        || d.Format == DXGI_FORMAT_R8G8B8A8_UNORM
        || d.Format == DXGI_FORMAT_R8G8B8A8_TYPELESS;
    if d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || !rgba8 {
        return None;
    }
    Screen::of_size(d.Width, d.Height)
}

/// Whether a phone app covers the game's own phone screen. Lock-free, as the render threads
/// tell it what they draw.
struct Cover {
    /// When an app was last drawn (0 = none is up).
    app_seen: AtomicU64,
    /// How often the game's own screen was drawn since.
    home_draws: AtomicU64,
    /// Until when an app's picture does not count, as the folder has just left.
    quiet_until: AtomicU64,
    /// The longest an app went without being drawn while it was up, for the log: in ms, and in
    /// draws of the game's own screen.
    longest_gap: AtomicU64,
    most_home_draws: AtomicU64,
}

impl Cover {
    const fn new() -> Self {
        Self {
            app_seen: AtomicU64::new(0),
            home_draws: AtomicU64::new(0),
            quiet_until: AtomicU64::new(0),
            longest_gap: AtomicU64::new(0),
            most_home_draws: AtomicU64::new(0),
        }
    }

    /// Takes note of a screen that was just drawn. True if it is the one the phone shows.
    fn drawn(&self, screen: Screen, now: u64) -> bool {
        match screen {
            Screen::App => {
                if now < self.quiet_until.load(Ordering::Relaxed) {
                    return false;
                }
                let before = self.app_seen.swap(now, Ordering::Relaxed);
                if before != 0 {
                    self.longest_gap.fetch_max(now.saturating_sub(before), Ordering::Relaxed);
                }
                let draws = self.home_draws.swap(0, Ordering::Relaxed);
                if before != 0 {
                    self.most_home_draws.fetch_max(draws, Ordering::Relaxed);
                }
                true
            }
            Screen::Home => {
                let seen = self.app_seen.load(Ordering::Relaxed);
                if seen == 0 {
                    return true;
                }
                let draws = self.home_draws.fetch_add(1, Ordering::Relaxed) + 1;
                let gone = now >= seen + APP_GONE_MS && draws >= APP_GONE_HOME_DRAWS;
                if gone {
                    self.app_seen.store(0, Ordering::Relaxed);
                }
                gone
            }
        }
    }

    fn left(&self, now: u64) {
        self.quiet_until.store(now + LEFT_QUIET_MS, Ordering::Relaxed);
        self.app_seen.store(0, Ordering::Relaxed);
    }

    /// The game was paused: that time does not count.
    fn resume(&self, now: u64) {
        if self.app_seen.load(Ordering::Relaxed) != 0 {
            self.app_seen.store(now, Ordering::Relaxed);
            self.home_draws.store(0, Ordering::Relaxed);
        }
    }

    /// Back to the home screen, for a new phone session. Gives the longest gap of the old one, in
    /// ms and in draws of the game's own screen.
    fn reset(&self) -> (u64, u64) {
        self.app_seen.store(0, Ordering::Relaxed);
        self.home_draws.store(0, Ordering::Relaxed);
        self.quiet_until.store(0, Ordering::Relaxed);
        (
            self.longest_gap.swap(0, Ordering::Relaxed),
            self.most_home_draws.swap(0, Ordering::Relaxed),
        )
    }
}

/// The vise-apps folder was closed, or an app was chosen in it: the phone has its own screen again.
pub fn folder_left() {
    COVER.left(now_ms());
}

/// Nothing is copied while the game is paused.
pub fn set_paused(paused: bool) {
    if PAUSED.swap(paused, Ordering::AcqRel) && !paused {
        COVER.resume(now_ms());
    }
}

unsafe extern "system" fn barrier(
    this: *mut core::ffi::c_void,
    count: u32,
    groups: *const D3D12_BARRIER_GROUP,
) {
    let _guard = HookGuard::enter();
    let table = unsafe { *(this as *const usize) };
    let self_addr = barrier as *const () as usize;
    let mut at = original_for(table);
    if at == 0 || at == self_addr {
        at = ORIGINAL.load(Ordering::Acquire);
    }
    if at == 0 || at == self_addr {
        return;
    }
    let original: Barrier = unsafe { std::mem::transmute(at) };
    perf::BARRIER_CALLS.fetch_add(1, Ordering::Relaxed);

    // Fast path: unloading or phone not on screen -> zero extra work.
    if UNLOADING.load(Ordering::Relaxed)
        || !SHOW_2D_PHONE.load(Ordering::Relaxed)
        || PAUSED.load(Ordering::Relaxed)
        || groups.is_null()
    {
        unsafe { original(this, count, groups) };
        return;
    }

    let now = now_ms();
    let interval = CAPTURE_INTERVAL_MS.load(Ordering::Relaxed);
    let t0 = Instant::now();

    // Identify a phone-screen texture leaving RENDER_TARGET or COPY_DEST before
    // running the original barrier, then capture *after* original() so we also
    // see anything PandaMart drew onto the texture.
    let mut captured_target: Option<(
        Screen,
        ID3D12Resource,
        D3D12_BARRIER_SYNC,
        D3D12_BARRIER_ACCESS,
        D3D12_BARRIER_LAYOUT,
    )> = None;

    let in_readback = IN_READBACK.with(Cell::get);
    if !in_readback {
        let gs = unsafe { std::slice::from_raw_parts(groups, count as usize) };
        let has_tex = gs
            .iter()
            .any(|g| g.Type == D3D12_BARRIER_TYPE_TEXTURE && g.NumBarriers > 0);
        if has_tex {
            perf::BARRIER_SCANS.fetch_add(1, Ordering::Relaxed);
            let direct = unsafe { ID3D12CommandList::from_raw_borrowed(&this) }
                .is_some_and(|l| unsafe { l.GetType() } == D3D12_COMMAND_LIST_TYPE_DIRECT);
            if direct {
                let want_log = SESSION_LOGGED.load(Ordering::Relaxed) < SESSION_LOG_MAX;
                'outer: for g in gs
                    .iter()
                    .filter(|g| g.Type == D3D12_BARRIER_TYPE_TEXTURE && g.NumBarriers > 0)
                {
                    let ptr = unsafe { g.Anonymous.pTextureBarriers };
                    if ptr.is_null() {
                        continue;
                    }
                    let bs = unsafe { std::slice::from_raw_parts(ptr, g.NumBarriers as usize) };
                    for b in bs {
                        let from = b.LayoutBefore;
                        let to = b.LayoutAfter;
                        let to_readable = to != from
                            && to != D3D12_BARRIER_LAYOUT_UNDEFINED
                            && to != D3D12_BARRIER_LAYOUT_RENDER_TARGET
                            && to != D3D12_BARRIER_LAYOUT_COPY_DEST
                            && to != D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_COPY_DEST;
                        let from_writable = from == D3D12_BARRIER_LAYOUT_RENDER_TARGET
                            || from == D3D12_BARRIER_LAYOUT_COPY_DEST
                            || from == D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_COPY_DEST
                            || from == D3D12_BARRIER_LAYOUT_COMMON;
                        // Filter by plain struct fields before paying for COM GetDesc().
                        if !want_log && !(to_readable && from_writable) {
                            continue;
                        }
                        if let Some(tex) = b.pResource.as_ref() {
                            let desc = unsafe { tex.GetDesc() };
                            let screen = phone_screen(&desc);
                            if screen.is_none() && (!want_log || !is_phone_shaped(&desc)) {
                                continue;
                            }
                            let drawn = screen.filter(|_| to_readable && from_writable);
                            let target = drawn.filter(|&s| {
                                COVER.drawn(s, now)
                                    && now
                                        >= LAST_CAPTURE_MS[s as usize].load(Ordering::Relaxed)
                                            + interval
                            });
                            let will_cap = target.is_some();
                            if want_log {
                                let n = SESSION_LOGGED.fetch_add(1, Ordering::Relaxed);
                                if n < SESSION_LOG_MAX {
                                    log::info(&format!(
                                        "capture: session barrier #{n} tex={}x{} fmt={} from={} to={} cap={will_cap}",
                                        desc.Width, desc.Height, desc.Format.0, from.0, to.0
                                    ));
                                }
                            }
                            if let Some(s) = target {
                                captured_target = Some((
                                    s,
                                    tex.clone(),
                                    b.SyncAfter,
                                    b.AccessAfter,
                                    to,
                                ));
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }
    }

    let mut spent = perf::ns_since(t0);

    // Run original Barrier (includes PandaMart's draw if Phone2D sits on the outside).
    unsafe { original(this, count, groups) };

    if let Some((screen, tex, sync_after, access_after, layout_after)) = captured_target {
        let t1 = Instant::now();
        LAST_CAPTURE_MS[screen as usize].store(now_ms(), Ordering::Relaxed);
        if LAST_SCREEN.swap(screen as usize + 1, Ordering::Relaxed) != screen as usize + 1 {
            let (w, h) = screen.size();
            log::info(&format!("capture: the phone shows {screen:?} ({w}x{h})"));
        }
        IN_READBACK.with(|c| c.set(true));
        unsafe { record_readback(this, &tex, sync_after, access_after, layout_after, original) };
        IN_READBACK.with(|c| c.set(false));
        perf::CAPTURES.fetch_add(1, Ordering::Relaxed);
        spent += perf::ns_since(t1);
    }
    perf::BARRIER_NS.fetch_add(spent, Ordering::Relaxed);
}

unsafe fn record_readback(
    list: *mut core::ffi::c_void,
    texture: &ID3D12Resource,
    sync_after: D3D12_BARRIER_SYNC,
    access_after: D3D12_BARRIER_ACCESS,
    layout_after: D3D12_BARRIER_LAYOUT,
    original: Barrier,
) {
    let Some(gl) = (unsafe { ID3D12GraphicsCommandList::from_raw_borrowed(&list) }) else {
        return;
    };
    let mut device: Option<ID3D12Device> = None;
    if unsafe { gl.GetDevice(&mut device) }.is_err() {
        return;
    }
    let Some(device) = device else { return };
    let dev_ptr = device.as_raw() as usize;

    let Ok(mut ring) = RING.try_lock() else { return };
    // The two screens differ in size, so the layout in the buffer belongs to each copy.
    let desc = unsafe { texture.GetDesc() };
    let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut total = 0u64;
    unsafe {
        device.GetCopyableFootprints(
            &desc,
            0,
            1,
            0,
            Some(&mut footprint),
            None,
            None,
            Some(&mut total),
        );
    }
    if total > SLOT_BYTES {
        return;
    }
    if ring.slots.is_empty() || ring.device != dev_ptr {
        if !ring.slots.is_empty() {
            log::info("capture: D3D12 device changed; reallocating readback ring");
            retire_slots(&mut ring);
        }
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let bd = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: SLOT_BYTES,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        for _ in 0..SLOTS {
            let mut buffer: Option<ID3D12Resource> = None;
            if unsafe {
                device.CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &bd,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut buffer,
                )
            }
            .is_err()
            {
                retire_slots(&mut ring);
                return;
            }
            let Some(buffer) = buffer else {
                retire_slots(&mut ring);
                return;
            };
            let fence: ID3D12Fence = match unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) } {
                Ok(f) => f,
                Err(e) => {
                    log::warn(&format!("capture: CreateFence failed: {e}"));
                    retire_slots(&mut ring);
                    return;
                }
            };
            let i = ring.slots.len();
            SLOT_FENCE[i].store(fence.as_raw() as usize, Ordering::Release);
            ring.slots.push(ReadbackSlot {
                buffer,
                _fence: fence,
                footprint,
                written_ms: 0,
                seq: 0,
                session: 0,
                read: true,
            });
        }
        ring.device = dev_ptr;
        log::info(&format!(
            "capture: allocated {SLOTS} readback buffers ({SLOT_BYTES} bytes each, either screen)"
        ));
    }

    // With the GPU far behind, a frame is left out rather than written over one still in flight.
    let now = now_ms();
    let in_flight = ring.slots.iter().enumerate().map(|(i, s)| (s.seq, copy_in_flight(i, s, now)));
    let Some(idx) = oldest_free(in_flight) else { return };
    let slot = &mut ring.slots[idx];
    slot.footprint = footprint;
    let range = D3D12_BARRIER_SUBRESOURCE_RANGE {
        IndexOrFirstMipLevel: 0,
        NumMipLevels: 1,
        FirstArraySlice: 0,
        NumArraySlices: 1,
        FirstPlane: 0,
        NumPlanes: 1,
    };
    let sb = if sync_after == D3D12_BARRIER_SYNC_NONE {
        D3D12_BARRIER_SYNC_ALL
    } else {
        sync_after
    };
    let ab = if sync_after == D3D12_BARRIER_SYNC_NONE {
        D3D12_BARRIER_ACCESS_NO_ACCESS
    } else {
        access_after
    };
    let mut to_src = D3D12_TEXTURE_BARRIER {
        SyncBefore: sb,
        SyncAfter: D3D12_BARRIER_SYNC_COPY,
        AccessBefore: ab,
        AccessAfter: D3D12_BARRIER_ACCESS_COPY_SOURCE,
        LayoutBefore: layout_after,
        LayoutAfter: D3D12_BARRIER_LAYOUT_COPY_SOURCE,
        pResource: std::mem::ManuallyDrop::new(Some(texture.clone())),
        Subresources: range,
        Flags: D3D12_TEXTURE_BARRIER_FLAG_NONE,
    };
    // Hand the texture back with the game's own post-barrier sync/access/layout.
    let mut back = D3D12_TEXTURE_BARRIER {
        SyncBefore: D3D12_BARRIER_SYNC_COPY,
        SyncAfter: sync_after,
        AccessBefore: D3D12_BARRIER_ACCESS_COPY_SOURCE,
        AccessAfter: access_after,
        LayoutBefore: D3D12_BARRIER_LAYOUT_COPY_SOURCE,
        LayoutAfter: layout_after,
        pResource: std::mem::ManuallyDrop::new(Some(texture.clone())),
        Subresources: range,
        Flags: D3D12_TEXTURE_BARRIER_FLAG_NONE,
    };
    let group = |tb: &D3D12_TEXTURE_BARRIER| D3D12_BARRIER_GROUP {
        Type: D3D12_BARRIER_TYPE_TEXTURE,
        NumBarriers: 1,
        Anonymous: D3D12_BARRIER_GROUP_0 { pTextureBarriers: tb },
    };
    let mut dest = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(slot.buffer.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: slot.footprint },
    };
    let mut src = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(texture.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
    };

    unsafe {
        original(list, 1, &group(&to_src));
        gl.CopyTextureRegion(&dest, 0, 0, 0, &src, None);
        original(list, 1, &group(&back));
        std::mem::ManuallyDrop::drop(&mut to_src.pResource);
        std::mem::ManuallyDrop::drop(&mut back.pResource);
        std::mem::ManuallyDrop::drop(&mut dest.pResource);
        std::mem::ManuallyDrop::drop(&mut src.pResource);
    }

    SLOT_FENCE_VALUE[idx].store(NOT_SUBMITTED, Ordering::Release);
    PENDING_LIST[idx].store(list as usize, Ordering::Release);

    let seq = CAPTURES.fetch_add(1, Ordering::Relaxed) + 1;
    slot.written_ms = now_ms();
    slot.seq = seq;
    slot.session = SESSION_ID.load(Ordering::Acquire);
    slot.read = false;
    if seq == 1 {
        log::info("capture: first phone screen frame captured");
    }
}

/// Lock-free session reset: invalidates any in-flight frames from the previous
/// phone session without blocking the game's script tick on `RING`.
pub fn clear_latest() {
    SESSION_ID.fetch_add(1, Ordering::AcqRel);
    HAS_CONTENT.store(false, Ordering::Release);
    for last in &LAST_CAPTURE_MS {
        last.store(0, Ordering::Relaxed);
    }
    let (gap, draws) = COVER.reset();
    if gap != 0 {
        log::info(&format!(
            "capture: phone apps were drawn at most {gap} ms apart, with at most {draws} home screens in between"
        ));
    }
    LAST_SCREEN.store(0, Ordering::Relaxed);
}

/// Called when the phone opens: fresh frames and fresh diagnostics for this session.
pub fn begin_session() {
    clear_latest();
    SESSION_LOGGED.store(0, Ordering::Release);
}

/// True once this phone session has produced a real (non-black) phone screen frame.
pub fn has_content() -> bool {
    HAS_CONTENT.load(Ordering::Acquire)
}

/// Nothing brighter than `black` in it (every eighth pixel of every eighth row is looked at).
fn is_blank(rgba: &[u8], w: usize, h: usize, black: u8) -> bool {
    for y in (0..h).step_by(8) {
        for x in (0..w).step_by(8) {
            let o = (y * w + x) * 4;
            if rgba[o].max(rgba[o + 1]).max(rgba[o + 2]) > black {
                return false;
            }
        }
    }
    true
}

/// The GPU may still write into this slot's buffer.
fn copy_in_flight(i: usize, s: &ReadbackSlot, now: u64) -> bool {
    if s.seq == 0 {
        return false;
    }
    match SLOT_FENCE_VALUE[i].load(Ordering::Acquire) {
        NOT_SUBMITTED => now < s.written_ms + UNMATCHED_SETTLE_MS,
        v => (unsafe { s._fence.GetCompletedValue() }) < v,
    }
}

/// The slot used longest ago that the GPU is done with, from each slot's `(seq, in flight)`.
fn oldest_free(slots: impl Iterator<Item = (u64, bool)>) -> Option<usize> {
    slots
        .enumerate()
        .filter(|(_, (_, in_flight))| !in_flight)
        .min_by_key(|(_, (seq, _))| *seq)
        .map(|(i, _)| i)
}

/// A readback slot is ready once the fence signalled after its command list was
/// submitted has completed. If its list was never seen in `ExecuteCommandLists`
/// (no fence value), fall back to a conservative wall-clock settle.
fn slot_ready(i: usize, s: &ReadbackSlot, now: u64) -> bool {
    let v = SLOT_FENCE_VALUE[i].load(Ordering::Acquire);
    if v != NOT_SUBMITTED {
        let done = unsafe { s._fence.GetCompletedValue() } >= v;
        if done && !FENCE_LOGGED.swap(true, Ordering::Relaxed) {
            log::info("capture: readback completion tracked by GPU fence");
        }
        return done;
    }
    let fallback = now >= s.written_ms + UNMATCHED_SETTLE_MS;
    if fallback && !FALLBACK_LOGGED.swap(true, Ordering::Relaxed) {
        log::warn("capture: readback list never matched a submission; using time-based settle");
    }
    fallback
}

/// Full light in the table below: a blend of two bytes in 1/256 goes up to 255 * 256, this is
/// 1/16 of that.
const FULL_LIGHT: usize = 255 * 16;

/// Linear light to an sRGB byte. An app's render target is plain UNORM and the phone takes what is
/// in it as linear light, while the overlay takes sRGB bytes, as the home screen's texture has.
/// (Found by kunaiss, https://github.com/lanadelslayo/2DPhone/pull/1.)
/// 4096 places, so a masked index needs no bounds check.
fn srgb_table() -> &'static [u8; 4096] {
    static TABLE: OnceLock<[u8; 4096]> = OnceLock::new();
    TABLE.get_or_init(|| {
        std::array::from_fn(|i| {
            let l = i.min(FULL_LIGHT) as f32 / FULL_LIGHT as f32;
            let s = if l <= 0.003_130_8 { l * 12.92 } else { 1.055 * l.powf(1.0 / 2.4) - 0.055 };
            (s * 255.0).round() as u8
        })
    })
}

/// Copies an app's picture of `h` rows, `pitch` bytes apart, into `out` with fewer rows of
/// `row_bytes`: each is blended from the two nearest it. `linear`: it holds linear light and
/// becomes sRGB. Alpha means nothing in the result; the caller sets it.
fn app_picture(src: &[u8], pitch: usize, h: usize, out: &mut [u8], row_bytes: usize, linear: bool) {
    let out_h = out.len() / row_bytes;
    let table = srgb_table();
    for (y, to) in out.chunks_exact_mut(row_bytes).enumerate() {
        // The middle of this row among the source's rows, in 1/256 of a row.
        let at = (((2 * y + 1) * h * 128) / out_h).saturating_sub(128);
        let (top, low) = (at / 256, (at % 256) as u32);
        let below = (top + 1).min(h - 1);
        let a = &src[top * pitch..][..row_bytes];
        let b = &src[below * pitch..][..row_bytes];
        if !linear {
            for ((t, &a), &b) in to.iter_mut().zip(a).zip(b) {
                *t = ((u32::from(a) * (256 - low) + u32::from(b) * low) >> 8) as u8;
            }
            continue;
        }
        // Most of an app's screen is flat colour: eight pixels like the eight before them are
        // not worked out again.
        const RUN: usize = 32;
        let encode = |t: &mut [u8], a: &[u8], b: &[u8]| {
            for ((t, &a), &b) in t.iter_mut().zip(a).zip(b) {
                *t = table[((u32::from(a) * (256 - low) + u32::from(b) * low) >> 4) as usize & 4095];
            }
        };
        let whole = row_bytes / RUN * RUN;
        let mut done = [0u8; RUN];
        for x in (0..whole).step_by(RUN) {
            let (a8, b8) = (&a[x..x + RUN], &b[x..x + RUN]);
            if x == 0 || a8 != &a[x - RUN..x] || b8 != &b[x - RUN..x] {
                encode(&mut done, a8, b8);
            }
            to[x..x + RUN].copy_from_slice(&done);
        }
        encode(&mut to[whole..], &a[whole..], &b[whole..]);
    }
}

/// Polls settled readback buffers and copies a newer frame into `out` (reusing
/// its allocation). Non-blocking (`try_lock`) so the DX12 Present thread never
/// stalls on readback allocation. Returns which screen the new frame shows when updated;
/// `showing` is the one on the 2D phone now.
pub fn poll_into(out: &mut Vec<u8>, showing: Option<Screen>) -> Option<Screen> {
    let now = now_ms();
    let session = SESSION_ID.load(Ordering::Acquire);
    let copied = {
        let Ok(mut guard) = RING.try_lock() else {
            return None;
        };
        let ring = &mut *guard;
        let best_idx = ring
            .slots
            .iter()
            .enumerate()
            .filter(|(i, s)| {
                !s.read && s.session == session && s.written_ms != 0 && slot_ready(*i, s, now)
            })
            .max_by_key(|(_, s)| s.seq)
            .map(|(i, _)| i);

        if let Some(i) = best_idx {
            let best_seq = ring.slots[i].seq;
            // Mark older unread slots as skipped.
            for (j, s) in ring.slots.iter_mut().enumerate() {
                if j != i && !s.read && s.seq <= best_seq {
                    s.read = true;
                }
            }
            let s = &mut ring.slots[i];
            s.read = true;
            let f = s.footprint.Footprint;
            let mut ptr = std::ptr::null_mut();
            if unsafe { s.buffer.Map(0, None, Some(&mut ptr)) }.is_ok() && !ptr.is_null() {
                let (w, h, pitch) = (f.Width as usize, f.Height as usize, f.RowPitch as usize);
                let row_bytes = w * 4;
                let out_h = h.min(CANVAS_MAX as usize);
                let total = row_bytes * out_h;
                if out.len() != total {
                    out.resize(total, 0);
                }
                // The buffer ends right after the last row's bytes (no trailing pitch pad).
                let src_len = pitch * h.saturating_sub(1) + row_bytes;
                let src = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), src_len) };
                if out_h != h {
                    // Most of an app's pictures are the one before again.
                    let same = showing == Some(Screen::App)
                        && ring.shown_app == session
                        && ring.last_app == src;
                    if same {
                        let written_none = D3D12_RANGE { Begin: 0, End: 0 };
                        unsafe { ring.slots[i].buffer.Unmap(0, Some(&written_none)) };
                        return None;
                    }
                    ring.last_app.clear();
                    ring.last_app.extend_from_slice(src);
                    ring.shown_app = session;
                    app_picture(src, pitch, h, out, row_bytes, f.Format != DXGI_FORMAT_R8G8B8A8_UNORM_SRGB);
                } else if pitch == row_bytes {
                    out.copy_from_slice(&src[..total]);
                } else {
                    for y in 0..h {
                        out[y * row_bytes..(y + 1) * row_bytes]
                            .copy_from_slice(&src[y * pitch..y * pitch + row_bytes]);
                    }
                }
                let written_none = D3D12_RANGE { Begin: 0, End: 0 };
                unsafe { s.buffer.Unmap(0, Some(&written_none)) };
                Some((w, h))
            } else {
                None
            }
        } else {
            None
        }
    };

    let (w, h) = copied?;
    // Ignore if the phone session rolled over while we were copying.
    if SESSION_ID.load(Ordering::Acquire) != session {
        return None;
    }
    let screen = Screen::of_size(w as u64, h as u32)?;
    let opening = screen == Screen::App && showing == Some(Screen::Home);
    if opening || !HAS_CONTENT.load(Ordering::Relaxed) {
        // Black in linear light comes out a little brighter.
        let black = if screen == Screen::App { 24 } else { 10 };
        let blank = is_blank(out, w, h.min(CANVAS_MAX as usize), black);
        if blank && opening {
            return None; // the app has not drawn anything yet: the home screen stays until it has
        }
        if !blank && !HAS_CONTENT.swap(true, Ordering::AcqRel) {
            log::info("capture: phone screen has content; showing the 2D phone");
        }
    }
    Some(screen)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVERY: u64 = 33;

    #[test]
    fn a_screen_is_known_by_its_size() {
        assert_eq!(Screen::of_size(512, 1024), Some(Screen::Home));
        assert_eq!(Screen::of_size(690, 1206), Some(Screen::App));
        assert_eq!(Screen::of_size(1024, 512), None);
        assert_eq!(Screen::of_size(320, 1280), None);
    }

    #[test]
    fn a_readback_buffer_holds_either_screen() {
        for s in Screen::ALL {
            let (w, h) = s.size();
            assert!(u64::from(w * 4).next_multiple_of(256) * u64::from(h) <= SLOT_BYTES);
        }
        assert_eq!(SLOT_BYTES, 2816 * 1206);
    }

    #[test]
    fn no_canvas_is_larger_than_vise_takes() {
        assert_eq!(Screen::Home.canvas_size(), (512, 1024));
        assert_eq!(Screen::App.canvas_size(), (690, 1024));
    }

    #[test]
    fn an_apps_picture_is_squeezed_whole() {
        let ((w, h), (_, out_h)) = (Screen::App.size(), Screen::App.canvas_size());
        let (w, h, out_h) = (w as usize, h as usize, out_h as usize);
        let (row, pitch) = (w * 4, 2816);
        // Rows that get brighter downwards, with the padding between them set to stand out.
        let shade = |y: usize| (y * 200 / h) as u8;
        let mut src = vec![255u8; pitch * (h - 1) + row];
        for y in 0..h {
            src[y * pitch..][..row].fill(shade(y));
        }
        let mut out = vec![0u8; row * out_h];
        app_picture(&src, pitch, h, &mut out, row, false);
        for (y, r) in out.chunks_exact(row).enumerate() {
            let want = shade(((2 * y + 1) * h / (2 * out_h)).min(h - 1));
            let ok = r.chunks_exact(4).all(|p| p[..3].iter().all(|&v| v.abs_diff(want) <= 1));
            assert!(ok, "row {y}: {} not {want}", r[0]);
        }
        assert!(out[row * (out_h - 1)] >= shade(h - 1) - 1, "the last rows are in it");
    }

    #[test]
    fn an_apps_colours_come_out_as_the_phone_shows_them() {
        let ((w, h), (_, out_h)) = (Screen::App.size(), Screen::App.canvas_size());
        let (row, pitch) = (w as usize * 4, 2816);
        // Linear light, and the same as sRGB. The first pixels differ from the rest of their row.
        let mut src = [4u8, 105, 215, 0].repeat(pitch / 4 * h as usize);
        for line in src.chunks_exact_mut(pitch) {
            line[..8].copy_from_slice(&[0, 255, 1, 9, 55, 55, 55, 9]);
        }
        let mut out = vec![0u8; row * out_h as usize];
        app_picture(&src, pitch, h as usize, &mut out, row, true);
        for r in out.chunks_exact(row) {
            assert_eq!((&r[..3], &r[4..7]), (&[0, 255, 13][..], &[128, 128, 128][..]));
            assert!(r[8..].chunks_exact(4).all(|p| p[..3] == [34, 172, 237]));
        }
    }

    #[test]
    fn a_frame_never_goes_where_the_gpu_still_writes() {
        // (seq, in flight): the oldest one that is done, a new one first, none if all are busy.
        assert_eq!(oldest_free([(5, false), (2, true), (3, false), (4, false)].into_iter()), Some(2));
        assert_eq!(oldest_free([(5, false), (0, false)].into_iter()), Some(1));
        assert_eq!(oldest_free([(1, true), (2, true)].into_iter()), None);
    }

    /// How long an app's picture takes on the overlay's thread:
    /// `cargo test --release picture_cost -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn picture_cost() {
        let (w, h) = (Screen::App.size().0 as usize, Screen::App.size().1 as usize);
        let (row, pitch) = (w * 4, 2816);
        let mut out = vec![0u8; row * 1024];
        let mut seed = 1u32;
        let noise: Vec<u8> = (0..pitch * h)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
            .collect();
        let flat: Vec<u8> = (0..pitch * h).map(|i| if i % 400 < 40 { noise[i] } else { 50 }).collect();
        for (name, src) in [("a tenth detail", &flat), ("all detail (worst)", &noise)] {
            for linear in [false, true] {
                let mut ms: Vec<f64> = (0..300)
                    .map(|_| {
                        let t = Instant::now();
                        app_picture(std::hint::black_box(src), pitch, h, &mut out, row, linear);
                        t.elapsed().as_secs_f64() * 1000.0
                    })
                    .collect();
                ms.sort_by(f64::total_cmp);
                println!("{name}, to sRGB {linear}: best {:.2} ms, median {:.2} ms", ms[0], ms[150]);
            }
        }
    }

    /// Plays `(ms, what was drawn)` through and gives what was copied, and when.
    fn play(cover: &Cover, drawn: &[(u64, Screen)]) -> Vec<(u64, Screen)> {
        let mut last = [0u64; 2];
        drawn
            .iter()
            .copied()
            .filter(|&(now, s)| {
                let copy = cover.drawn(s, now) && now >= last[s as usize] + EVERY;
                if copy {
                    last[s as usize] = now;
                }
                copy
            })
            .collect()
    }

    /// Home every 40 ms from 1000 to `end`, and an app at the given times.
    fn with_home(end: u64, app: &[u64]) -> Vec<(u64, Screen)> {
        let mut all: Vec<_> = (1000..end).step_by(40).map(|t| (t, Screen::Home)).collect();
        all.extend(app.iter().map(|&t| (t, Screen::App)));
        all.sort_by_key(|&(t, s)| (t, s as usize));
        all
    }

    #[test]
    fn an_app_drawn_now_and_then_stays_up() {
        // The gaps of the run of 2026-12-27: 70 to about 700 ms between two draws.
        let app = [2000, 2264, 2495, 2565, 3050, 3750, 4230, 4300];
        let copied = play(&Cover::new(), &with_home(4400, &app));
        assert!(copied.iter().any(|&(t, s)| s == Screen::Home && t < 2000));
        // At 2000 home is drawn just before the app's first picture.
        let flashes: Vec<_> = copied.iter().filter(|c| c.1 == Screen::Home && c.0 > 2000).collect();
        assert!(flashes.is_empty(), "home flashed: {flashes:?}");
        assert_eq!(copied.iter().filter(|c| c.1 == Screen::App).count(), app.len());
    }

    #[test]
    fn an_app_that_just_stops_gives_way() {
        let copied = play(&Cover::new(), &with_home(5000, &[2000, 2200]));
        let back = copied.iter().find(|&&(t, s)| t > 2200 && s == Screen::Home).unwrap().0;
        assert!((3700..=3740).contains(&back), "home came back at {back}");
    }

    #[test]
    fn a_stall_of_the_game_does_not_end_an_app() {
        // Nothing at all is drawn for 3 s, then home happens to be first.
        let mut all = with_home(2010, &[2000]);
        all.extend([(5000, Screen::Home), (5005, Screen::App), (5040, Screen::Home)]);
        let copied = play(&Cover::new(), &all);
        assert!(copied.iter().all(|&(t, s)| s == Screen::App || t <= 2000));
    }

    #[test]
    fn an_app_stays_up_when_both_screens_are_drawn_rarely() {
        // As logged in third person: the longest gap was 1228 ms, with fewer than 5 home screens.
        let app = [2000u64, 3228, 5000];
        let home = (1000..5000).step_by(290).map(|t| (t, Screen::Home));
        let mut all: Vec<_> = home.chain(app.map(|t| (t, Screen::App))).collect();
        all.sort_by_key(|&(t, _)| t);
        let copied = play(&Cover::new(), &all);
        assert!(copied.iter().all(|&(t, s)| s == Screen::App || t <= 2000), "home flashed: {copied:?}");
    }

    #[test]
    fn a_pause_does_not_end_an_app() {
        let cover = Cover::new();
        play(&cover, &with_home(2300, &[2000]));
        cover.resume(60_000);
        let home: Vec<_> = (0..20).map(|i| (60_010 + i * 40, Screen::Home)).collect();
        assert_eq!(play(&cover, &home), []);
        cover.reset();
        cover.resume(70_000);
        assert_eq!(play(&cover, &[(70_010, Screen::Home)]).len(), 1, "without an app it changes nothing");
    }

    #[test]
    fn home_is_back_at_once_when_the_folder_says_it_left() {
        let cover = Cover::new();
        play(&cover, &with_home(2100, &[2000, 2090]));
        cover.left(2100);
        // A last picture of the folder still on its way does not bring it back.
        let copied = play(&cover, &[(2110, Screen::Home), (2300, Screen::App), (2310, Screen::Home)]);
        assert_eq!(copied, [(2110, Screen::Home), (2310, Screen::Home)]);
        // The app chosen in it does come up.
        let copied = play(&cover, &[(2510, Screen::App), (2520, Screen::Home)]);
        assert_eq!(copied, [(2510, Screen::App)]);
    }

    #[test]
    fn a_new_phone_session_starts_on_the_home_screen() {
        let cover = Cover::new();
        play(&cover, &[(2000, Screen::App), (2300, Screen::App)]);
        assert_eq!(cover.reset(), (300, 0));
        assert_eq!(play(&cover, &[(2310, Screen::Home)]), [(2310, Screen::Home)]);
    }
}
