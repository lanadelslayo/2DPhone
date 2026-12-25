//! GPU capture of GTA VI's 512x1024 phone screen render target.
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

pub const PHONE_W: u32 = 512;
pub const PHONE_H: u32 = 1024;
const SLOTS: usize = 6;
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
static NEXT_SLOT: AtomicUsize = AtomicUsize::new(0);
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

fn now_ms() -> u64 {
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
}

unsafe impl Send for ReadbackSlot {}
unsafe impl Send for RingState {}

static RING: Mutex<RingState> = Mutex::new(RingState {
    device: 0,
    slots: Vec::new(),
});

/// Drops the ring *without* releasing its readback buffers and fences: a command
/// list recorded by `record_readback` may still be queued or executing on the GPU,
/// and releasing a resource it writes to can remove the D3D12 device. Leaks
/// ~12 MB per retirement (device change or plugin reload only).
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
        || groups.is_null()
    {
        unsafe { original(this, count, groups) };
        return;
    }

    // Throttle before touching TLS, Instant::now(), or COM interfaces.
    let now = now_ms();
    let interval = CAPTURE_INTERVAL_MS.load(Ordering::Relaxed);
    if now < LAST_CAPTURE_MS.load(Ordering::Relaxed) + interval {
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
                            let phone = is_phone_screen(&desc);
                            if !phone && (!want_log || !is_phone_shaped(&desc)) {
                                continue;
                            }
                            let will_cap = phone && to_readable && from_writable;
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

    if let Some((tex, sync_after, access_after, layout_after)) = captured_target {
        let t1 = Instant::now();
        LAST_CAPTURE_MS.store(now_ms(), Ordering::Relaxed);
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
    if ring.slots.is_empty() || ring.device != dev_ptr {
        if !ring.slots.is_empty() {
            log::info("capture: D3D12 device changed; reallocating readback ring");
            retire_slots(&mut ring);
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
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let bd = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: total,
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
            "capture: allocated {SLOTS} readback buffers ({}x{}, pitch={})",
            footprint.Footprint.Width, footprint.Footprint.Height, footprint.Footprint.RowPitch
        ));
    }

    let idx = NEXT_SLOT.fetch_add(1, Ordering::Relaxed) % ring.slots.len();
    let slot = &mut ring.slots[idx];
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
        log::info("capture: first 512x1024 phone screen frame captured");
    }
}

/// Lock-free session reset: invalidates any in-flight frames from the previous
/// phone session without blocking the game's script tick on `RING`.
pub fn clear_latest() {
    SESSION_ID.fetch_add(1, Ordering::AcqRel);
    HAS_CONTENT.store(false, Ordering::Release);
    LAST_CAPTURE_MS.store(0, Ordering::Relaxed);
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

/// Polls settled readback buffers and copies a newer frame into `out` (reusing
/// its allocation). Non-blocking (`try_lock`) so the DX12 Present thread never
/// stalls on readback allocation. Returns the new frame generation when updated.
pub fn poll_into(out: &mut Vec<u8>) -> Option<u64> {
    let now = now_ms();
    let session = SESSION_ID.load(Ordering::Acquire);
    let copied = {
        let Ok(mut ring) = RING.try_lock() else {
            return None;
        };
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
                let total = row_bytes * h;
                if out.len() != total {
                    out.resize(total, 0);
                }
                // The buffer ends right after the last row's bytes (no trailing pitch pad).
                let src_len = pitch * h.saturating_sub(1) + row_bytes;
                let src = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), src_len) };
                if pitch == row_bytes {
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
    if !HAS_CONTENT.load(Ordering::Relaxed) && !is_blank(out, w, h) {
        HAS_CONTENT.store(true, Ordering::Release);
        log::info("capture: phone screen has content; showing the 2D phone");
    }
    Some(FRAME_GEN.fetch_add(1, Ordering::AcqRel) + 1)
}
