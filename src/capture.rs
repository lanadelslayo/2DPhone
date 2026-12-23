//! GPU capture of GTA VI's 512x1024 phone screen render target.
//!
//! Hooks `ID3D12CommandQueue::ExecuteCommandLists` and
//! `ID3D12GraphicsCommandList7::Barrier` via race-free CAS vtable slot swapping.
//!
//! Captures **after** calling the original `Barrier`, so if PandaMart (`phonemod`)
//! is also installed, PandaMart's icon and pages are already drawn onto the phone
//! screen texture before we copy it out — regardless of hook order.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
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

use crate::{SHOW_2D_PHONE, app_screen, log, perf};

pub const PHONE_W: u32 = 512;
pub const PHONE_H: u32 = 1024;
const SLOTS: usize = 10; // enough for a GPU five frames behind
/// The GPU says itself when a copy is done (`ReadbackSlot::landed`). Only where it cannot, a copy
/// counts as done after this long. A shorter guess shows the buffer's previous picture when the
/// GPU runs a few frames behind: at 20 fps that is well over 100 ms.
const SETTLE_MS: u64 = 300;
/// A copy that has not landed by now was in a command list that never ran.
const LOST_MS: u64 = 1000;
/// Frames recorded longer ago than this are not shown any more.
const FRAME_MAX_AGE_MS: u64 = 1000;

/// Minimum time between phone-screen captures (set from `capture_fps`).
static CAPTURE_INTERVAL_MS: AtomicU64 = AtomicU64::new(33);
static INSTALLED: AtomicBool = AtomicBool::new(false);
static UNLOADING: AtomicBool = AtomicBool::new(false);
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

static LAST_CAPTURE_MS: AtomicU64 = AtomicU64::new(0);
/// The pause menu is up: nothing is captured or drawn, so the last frame stays.
static PAUSED: AtomicBool = AtomicBool::new(false);
/// An app shows a screen of its own on the phone in the hand.
static APP_ON: AtomicBool = AtomicBool::new(false);
static LAST_APP_MS: AtomicU64 = AtomicU64::new(0);
/// Home screen frames drawn since the app's screen was last drawn.
static APP_MISSES: AtomicU32 = AtomicU32::new(0);
/// Counted in frames, not in time, so a hitch does not look like a closed app.
const APP_MISSES_MAX: u32 = 8;
const APP_GONE_MS: u64 = 3000;
/// After an app closed, frames already on their way to the GPU can still draw its screen.
static APP_IGNORE_UNTIL: AtomicU64 = AtomicU64::new(0);
const APP_IGNORE_MS: u64 = 250;
/// While no app screen is known, look for one this often, for at least one slow frame.
const APP_PROBE_EVERY_MS: u64 = 300;
const APP_PROBE_FOR_MS: u64 = 100;
static CAPTURES: AtomicU64 = AtomicU64::new(0);
static FRAME_GEN: AtomicU64 = AtomicU64::new(0);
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

pub fn installed() -> bool {
    INSTALLED.load(Ordering::Acquire)
}

pub fn session_id() -> u64 {
    SESSION_ID.load(Ordering::Acquire)
}

fn app_on(now: u64) -> bool {
    if !APP_ON.load(Ordering::Acquire) {
        return false;
    }
    if now > LAST_APP_MS.load(Ordering::Acquire) + APP_GONE_MS {
        app_closed(now);
        return false;
    }
    true
}

/// The app's screen was drawn. False when it is only a leftover of an app just closed.
fn app_drawn(now: u64) -> bool {
    if now < APP_IGNORE_UNTIL.load(Ordering::Acquire) {
        return false;
    }
    LAST_APP_MS.store(now, Ordering::Release);
    APP_MISSES.store(0, Ordering::Release);
    APP_ON.store(true, Ordering::Release);
    true
}

/// The home screen was drawn while an app is open: once per frame it is too.
fn home_drawn(now: u64) {
    if APP_MISSES.fetch_add(1, Ordering::AcqRel) + 1 >= APP_MISSES_MAX {
        app_closed(now);
    }
}

fn app_closed(now: u64) {
    APP_IGNORE_UNTIL.store(now + APP_IGNORE_MS, Ordering::Release);
    APP_ON.store(false, Ordering::Release);
}

/// Stops capturing while the game is paused.
pub fn set_paused(paused: bool) {
    if PAUSED.swap(paused, Ordering::AcqRel) && !paused {
        LAST_APP_MS.store(now_ms(), Ordering::Release); // the pause does not count
    }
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
    unsafe { original(this, count, lists) }
}

struct ReadbackSlot {
    /// Always there, except in tests.
    buffer: Option<ID3D12Resource>,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    /// The buffer, mapped for good: `footprint` first, the GPU's mark at `mark`.
    map: *const u8,
    mark: usize,
    /// The GPU marks this copy when it is done.
    marked: bool,
    written_ms: u64,
    /// When the copy was first seen to be done, 0 before.
    landed_ms: u64,
    seq: u64,
    session: u64,
    read: bool,
}

impl ReadbackSlot {
    fn landed(&mut self, now: u64) -> bool {
        if self.landed_ms == 0 && self.seq != 0 {
            let done = if self.marked {
                let mark = unsafe { self.map.add(self.mark).cast::<u32>().read_volatile() };
                mark == self.seq as u32
            } else {
                now >= self.written_ms + SETTLE_MS
            };
            if done {
                self.landed_ms = now;
            }
        }
        self.landed_ms != 0
    }

    /// The GPU does not write into it any more.
    fn free(&mut self, now: u64) -> bool {
        self.seq == 0 || self.landed(now) || now > self.written_ms + LOST_MS
    }
}

struct RingState {
    device: usize,
    slots: Vec<ReadbackSlot>,
    /// The newest frame handed out: an older one never follows it.
    shown: u64,
}

impl RingState {
    /// The newest frame that is ready to be shown, marked as read.
    fn take_newest(&mut self, now: u64, session: u64) -> Option<usize> {
        let shown = self.shown;
        let best = self
            .slots
            .iter_mut()
            .enumerate()
            .filter_map(|(i, s)| {
                let ready = !s.read
                    && s.session == session
                    && s.seq > shown
                    && now < s.written_ms + FRAME_MAX_AGE_MS
                    && s.landed(now)
                    && now > s.landed_ms + 1; // the mark may be seen a moment before the last pixels
                ready.then_some((i, s.seq))
            })
            .max_by_key(|&(_, seq)| seq);
        let (i, seq) = best?;
        self.shown = seq;
        self.slots[i].read = true;
        Some(i)
    }

    /// The slot for the next copy: the one used longest ago, if the GPU is done with it.
    fn next_free(&mut self, now: u64) -> Option<usize> {
        let mut best: Option<(usize, u64)> = None;
        for (i, s) in self.slots.iter_mut().enumerate() {
            if s.free(now) && best.is_none_or(|(_, seq)| s.seq < seq) {
                best = Some((i, s.seq));
            }
        }
        best.map(|(i, _)| i)
    }
}

unsafe impl Send for ReadbackSlot {}
unsafe impl Send for RingState {}

/// One ring for the phone's own screen, one for an app's own screen. They differ in size and
/// stay allocated, so no buffer is freed while the GPU may still copy into it.
const PHONE: usize = 0;
const APP: usize = 1;
static RINGS: [Mutex<RingState>; 2] = [const {
    Mutex::new(RingState {
        device: 0,
        slots: Vec::new(),
        shown: 0,
    })
}; 2];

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

    for ring in &RINGS {
        if let Ok(mut ring) = ring.lock() {
            ring.slots.clear();
            ring.device = 0;
        }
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

fn is_phone_screen(d: &D3D12_RESOURCE_DESC) -> bool {
    d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && d.Width == u64::from(PHONE_W)
        && d.Height == PHONE_H
        && (d.Format == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
            || d.Format == DXGI_FORMAT_R8G8B8A8_UNORM
            || d.Format == DXGI_FORMAT_R8G8B8A8_TYPELESS)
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

    // Throttle before touching TLS, Instant::now(), or COM interfaces.
    let now = now_ms();
    let interval = CAPTURE_INTERVAL_MS.load(Ordering::Relaxed);
    let due = now >= LAST_CAPTURE_MS.load(Ordering::Relaxed) + interval;
    let app_on = app_on(now);
    let probe = !app_on && now % APP_PROBE_EVERY_MS < APP_PROBE_FOR_MS;
    if !due && !probe {
        unsafe { original(this, count, groups) };
        return;
    }

    let t0 = Instant::now();

    // Identify a phone-screen texture leaving RENDER_TARGET or COPY_DEST before
    // running the original barrier, then capture *after* original() so we also
    // see anything PandaMart drew onto the texture.
    let mut captured_target: Option<(
        ID3D12Resource,
        D3D12_BARRIER_SYNC,
        D3D12_BARRIER_ACCESS,
        D3D12_BARRIER_LAYOUT,
        usize,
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
                            // An app that draws a screen of its own (ViceGarage) puts it on the
                            // phone in the hand; the phone's texture still holds the home screen.
                            let app = app_screen::is_app_screen(&desc);
                            if app && to_readable && from_writable {
                                if !app_drawn(now) {
                                    continue;
                                }
                                if !app_on {
                                    log::info(&format!(
                                        "capture: an app shows its own screen ({}x{} fmt={}); showing that",
                                        desc.Width, desc.Height, desc.Format.0
                                    ));
                                }
                                captured_target = Some((
                                    tex.clone(),
                                    b.SyncAfter,
                                    b.AccessAfter,
                                    to,
                                    APP,
                                ));
                                break 'outer;
                            }
                            let phone = is_phone_screen(&desc);
                            if !phone && (!want_log || !is_phone_shaped(&desc)) {
                                continue;
                            }
                            let drawn = phone && to_readable && from_writable;
                            if drawn && app_on {
                                home_drawn(now);
                            }
                            let will_cap = drawn && due && !app_on;
                            if want_log {
                                let n = SESSION_LOGGED.fetch_add(1, Ordering::Relaxed);
                                if n < SESSION_LOG_MAX {
                                    log::info(&format!(
                                        "capture: session barrier #{n} tex={}x{} fmt={} from={} to={} cap={will_cap}",
                                        desc.Width, desc.Height, desc.Format.0, from.0, to.0
                                    ));
                                }
                            }
                            if will_cap {
                                captured_target = Some((
                                    tex.clone(),
                                    b.SyncAfter,
                                    b.AccessAfter,
                                    to,
                                    PHONE,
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

    if let Some((tex, sync_after, access_after, layout_after, kind)) = captured_target {
        let t1 = Instant::now();
        LAST_CAPTURE_MS.store(now_ms(), Ordering::Relaxed);
        IN_READBACK.with(|c| c.set(true));
        unsafe { record_readback(this, &tex, sync_after, access_after, layout_after, original, kind) };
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
    kind: usize,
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

    let Ok(mut ring) = RINGS[kind].try_lock() else { return };
    if ring.slots.is_empty() || ring.device != dev_ptr {
        if !ring.slots.is_empty() {
            log::info("capture: D3D12 device changed; reallocating readback ring");
            ring.slots.clear();
        }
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
        let mark = (total as usize).next_multiple_of(4);
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS3::default();
        let marks = unsafe {
            device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS3,
                (&raw mut options).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS3>() as u32,
            )
        }
        .is_ok()
            && options.WriteBufferImmediateSupportFlags.0 & D3D12_COMMAND_LIST_SUPPORT_FLAG_DIRECT.0 != 0;
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let bd = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: mark as u64 + 4,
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
                ring.slots.clear();
                ring.device = 0;
                return;
            }
            let mut map = std::ptr::null_mut();
            let mapped = buffer
                .as_ref()
                .is_some_and(|b| unsafe { b.Map(0, None, Some(&mut map)) }.is_ok());
            if !mapped || map.is_null() {
                ring.slots.clear();
                ring.device = 0;
                return;
            }
            ring.slots.push(ReadbackSlot {
                buffer,
                footprint,
                map: map.cast(),
                mark,
                marked: marks,
                written_ms: 0,
                landed_ms: 0,
                seq: 0,
                session: 0,
                read: true,
            });
        }
        ring.device = dev_ptr;
        log::info(&format!(
            "capture: allocated {SLOTS} readback buffers ({}x{}, pitch={}, the GPU reports finished copies: {marks})",
            footprint.Footprint.Width, footprint.Footprint.Height, footprint.Footprint.RowPitch
        ));
    }

    let Some(idx) = ring.next_free(now_ms()) else {
        return; // the GPU is far behind: skip this frame rather than write over one in flight
    };
    let slot = &mut ring.slots[idx];
    let Some(buffer) = slot.buffer.clone() else { return };
    let seq = CAPTURES.fetch_add(1, Ordering::Relaxed) + 1;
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
    let mut back = D3D12_TEXTURE_BARRIER {
        SyncBefore: D3D12_BARRIER_SYNC_COPY,
        SyncAfter: sb,
        AccessBefore: D3D12_BARRIER_ACCESS_COPY_SOURCE,
        AccessAfter: ab,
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
        pResource: std::mem::ManuallyDrop::new(Some(buffer.clone())),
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
        if slot.marked {
            // Written once everything before it in this list is done.
            if let Ok(gl2) = gl.cast::<ID3D12GraphicsCommandList2>() {
                gl2.WriteBufferImmediate(
                    1,
                    &D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                        Dest: buffer.GetGPUVirtualAddress() + slot.mark as u64,
                        Value: seq as u32,
                    },
                    Some(&D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_OUT),
                );
            } else {
                slot.marked = false;
            }
        }
        std::mem::ManuallyDrop::drop(&mut to_src.pResource);
        std::mem::ManuallyDrop::drop(&mut back.pResource);
        std::mem::ManuallyDrop::drop(&mut dest.pResource);
        std::mem::ManuallyDrop::drop(&mut src.pResource);
    }

    slot.written_ms = now_ms();
    slot.landed_ms = 0;
    slot.seq = seq;
    slot.session = SESSION_ID.load(Ordering::Acquire);
    slot.read = false;
    if seq == 1 && kind == PHONE {
        log::info("capture: first 512x1024 phone screen frame captured");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ring whose "GPU" is this test: `mem[i]` is slot i's buffer, only the mark.
    fn ring(mem: &mut [u32]) -> RingState {
        let slots = mem
            .iter_mut()
            .map(|m| ReadbackSlot {
                buffer: None,
                footprint: Default::default(),
                map: (m as *mut u32).cast(),
                mark: 0,
                marked: true,
                written_ms: 0,
                landed_ms: 0,
                seq: 0,
                session: 0,
                read: true,
            })
            .collect();
        RingState { device: 1, slots, shown: 0 }
    }

    /// 20 fps with the GPU 1 to 5 frames behind, as in the game: every frame shown is one that is
    /// finished, and never an older one than before.
    #[test]
    fn never_shows_unfinished_or_older_frames() {
        for behind in 1..=5u64 {
            let mut mem = [0u32; SLOTS];
            let at = mem.as_mut_ptr();
            let mut r = ring(&mut mem);
            let mut flight: Vec<(u64, usize, u64)> = Vec::new(); // done at, slot, seq
            let (mut seq, mut last, mut shown) = (0u64, 0u64, 0);
            for now in 1..4000u64 {
                flight.retain(|&(done, i, n)| {
                    if now >= done {
                        unsafe { at.add(i).write_volatile(n as u32) };
                    }
                    now < done
                });
                if now % 50 == 0 {
                    if let Some(i) = r.next_free(now) {
                        assert!(flight.iter().all(|f| f.1 != i), "slot still in use by the GPU");
                        seq += 1;
                        let s = &mut r.slots[i];
                        (s.seq, s.written_ms, s.landed_ms, s.session, s.read) = (seq, now, 0, 7, false);
                        // Uneven, but the GPU works in order.
                        let done = (now + behind * 50 + seq * 13 % 40).max(flight.last().map_or(0, |f| f.0));
                        flight.push((done, i, seq));
                    }
                }
                if now % 16 == 0 {
                    if let Some(i) = r.take_newest(now, 7) {
                        let n = r.slots[i].seq;
                        assert_eq!(unsafe { at.add(i).read_volatile() }, n as u32, "unfinished frame");
                        assert!(n > last, "went back from {last} to {n}");
                        (last, shown) = (n, shown + 1);
                    }
                }
            }
            assert!(shown > 60, "{behind} behind: only {shown} of {seq} shown");
        }
    }

    #[test]
    fn a_lost_copy_frees_its_slot() {
        let mut mem = [0u32; 1];
        let mut r = ring(&mut mem);
        (r.slots[0].seq, r.slots[0].written_ms) = (1, 10);
        assert_eq!(r.next_free(500), None);
        assert_eq!(r.next_free(10 + LOST_MS + 1), Some(0));
    }

    #[test]
    fn an_app_opens_and_closes() {
        let _one = crate::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_latest();
        APP_IGNORE_UNTIL.store(0, Ordering::Release);
        let now = now_ms();
        assert!(!app_on(now));
        assert!(app_drawn(now) && app_on(now + 900), "a hitch does not close it");
        for _ in 0..APP_MISSES_MAX - 1 {
            home_drawn(now);
        }
        assert!(app_on(now));
        home_drawn(now);
        assert!(!app_on(now), "only the home screen is drawn: closed");
        assert!(!app_drawn(now + 50) && !app_on(now + 50), "a late frame does not open it again");
        assert!(app_drawn(now + 2 * APP_IGNORE_MS), "opening it again works");
        clear_latest();
    }
}

/// Lock-free session reset: invalidates any in-flight frames from the previous
/// phone session without blocking the game's script tick on `RING`.
pub fn clear_latest() {
    SESSION_ID.fetch_add(1, Ordering::AcqRel);
    HAS_CONTENT.store(false, Ordering::Release);
    LAST_CAPTURE_MS.store(0, Ordering::Relaxed);
    APP_ON.store(false, Ordering::Release);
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

fn is_blank(rgba: &[u8], w: usize, h: usize) -> bool {
    for y in (0..h).step_by(8) {
        for x in (0..w).step_by(8) {
            let o = (y * w + x) * 4;
            if rgba[o].max(rgba[o + 1]).max(rgba[o + 2]) > 10 {
                return false;
            }
        }
    }
    true
}

/// A new 512x1024 frame for the 2D phone in `out`: the open app's own screen when it has one,
/// else the phone's. `raw` keeps the last app frame, to skip the work when nothing changed.
pub fn poll_into(out: &mut Vec<u8>, raw: &mut AppFrame) -> Option<u64> {
    if !app_on(now_ms()) {
        let got = poll_ring(PHONE, out);
        if got.is_some() {
            raw.shown = false;
        }
        return got;
    }
    let got = poll_ring(APP, &mut raw.next)?;
    // An app that has not drawn anything yet: what is shown now stays until it has.
    if app_screen::is_empty(&raw.next) || (raw.shown && raw.next == raw.last) {
        return None;
    }
    app_screen::to_phone(&raw.next, out, PHONE_W as usize, PHONE_H as usize);
    std::mem::swap(&mut raw.next, &mut raw.last);
    raw.shown = true;
    Some(got)
}

#[derive(Default)]
pub struct AppFrame {
    next: Vec<u8>,
    last: Vec<u8>,
    /// `last` is what the 2D phone shows now.
    shown: bool,
}

impl AppFrame {
    /// The 2D phone lost its picture: the next app frame counts as new.
    pub fn forget(&mut self) {
        self.shown = false;
    }
}

/// Polls settled readback buffers and copies a newer frame into `out` (reusing
/// its allocation). Non-blocking (`try_lock`) so the DX12 Present thread never
/// stalls on readback allocation. Returns the new frame generation when updated.
fn poll_ring(kind: usize, out: &mut Vec<u8>) -> Option<u64> {
    let now = now_ms();
    let session = SESSION_ID.load(Ordering::Acquire);
    let copied: Option<(usize, usize)> = {
        let Ok(mut ring) = RINGS[kind].try_lock() else {
            return None;
        };
        let i = ring.take_newest(now, session)?;
        let s = &ring.slots[i];
        let f = s.footprint.Footprint;
        let (w, h, pitch) = (f.Width as usize, f.Height as usize, f.RowPitch as usize);
        let row_bytes = w * 4;
        out.resize(row_bytes * h, 0);
        let src = unsafe { std::slice::from_raw_parts(s.map, pitch * (h - 1) + row_bytes) };
        for (row, line) in out.chunks_exact_mut(row_bytes).zip(src.chunks(pitch)) {
            row.copy_from_slice(&line[..row_bytes]);
        }
        Some((w, h))
    };

    let (w, h) = copied?;
    // Ignore if the phone session rolled over while we were copying.
    if SESSION_ID.load(Ordering::Acquire) != session {
        return None;
    }
    if !HAS_CONTENT.load(Ordering::Relaxed) && !is_blank(out, w, h) {
        HAS_CONTENT.store(true, Ordering::Release);
        log::info("capture: phone screen has content; showing the 2D phone");
    }
    Some(FRAME_GEN.fetch_add(1, Ordering::AcqRel) + 1)
}
