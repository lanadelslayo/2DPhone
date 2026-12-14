//! GPU capture of GTA VI's 512x1024 phone screen render target.
//!
//! Hooks `ID3D12CommandQueue::ExecuteCommandLists` and
//! `ID3D12GraphicsCommandList7::Barrier` via vtable slot swapping.
//!
//! Captures **after** calling the original `Barrier`, so if `PandaMart.asi` is
//! also installed, PandaMart's icon and pages are already drawn onto the phone
//! screen texture before we copy it out!

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
    DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;
use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};

use crate::{SHOW_2D_PHONE, log};

pub const PHONE_W: u32 = 512;
pub const PHONE_H: u32 = 1024;
const SLOTS: usize = 4;
const CAPTURE_INTERVAL_MS: u64 = 16; // ~60 Hz
const SETTLE_MS: u64 = 32; // ~2 frames for GPU to finish copy

static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static TABLES: [AtomicUsize; 8] = [const { AtomicUsize::new(0) }; 8];
static ORIGINALS: [AtomicUsize; 8] = [const { AtomicUsize::new(0) }; 8];
static ECL_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static LAST_RT_CAPTURE_MS: AtomicU64 = AtomicU64::new(0);
static LAST_COPY_CAPTURE_MS: AtomicU64 = AtomicU64::new(0);
static NEXT_SLOT: AtomicUsize = AtomicUsize::new(0);
static CAPTURES: AtomicU64 = AtomicU64::new(0);
static FRAME_GEN: AtomicU64 = AtomicU64::new(0);
/// Phone-shaped texture transitions logged in the current phone session.
static SESSION_LOGGED: AtomicU64 = AtomicU64::new(0);
const SESSION_LOG_MAX: u64 = 10;
/// A non-blank phone screen frame has been read back in the current phone session.
static HAS_CONTENT: AtomicBool = AtomicBool::new(false);

thread_local! {
    static IN_READBACK: Cell<bool> = const { Cell::new(false) };
}

fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

unsafe fn swap_slot(slot: usize, to: usize) -> Option<usize> {
    let mut old = 0u32;
    unsafe {
        if VirtualProtect(slot as *const _, 8, PAGE_READWRITE, &mut old) == 0 {
            return None;
        }
        let was = AtomicUsize::from_ptr(slot as *mut usize).swap(to, Ordering::AcqRel);
        VirtualProtect(slot as *const _, 8, old, &mut old);
        Some(was)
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
    if original_for(table) != 0 {
        return true;
    }
    let Some(free) = TABLES.iter().position(|t| t.load(Ordering::Acquire) == 0) else {
        return false;
    };
    let Some(was) = (unsafe { swap_slot(table + slot * 8, barrier as *const () as usize) }) else {
        return false;
    };
    ORIGINALS[free].store(was, Ordering::Release);
    TABLES[free].store(table, Ordering::Release);
    log::info(&format!("capture: wrapped Barrier vtable {table:#x} (prev={was:#x})"));
    true
}

type Ecl = unsafe extern "system" fn(*mut core::ffi::c_void, u32, *const *mut core::ffi::c_void);
type Barrier = unsafe extern "system" fn(*mut core::ffi::c_void, u32, *const D3D12_BARRIER_GROUP);

unsafe extern "system" fn execute(
    this: *mut core::ffi::c_void,
    count: u32,
    lists: *const *mut core::ffi::c_void,
) {
    if !lists.is_null() {
        for &list in unsafe { std::slice::from_raw_parts(lists, count as usize) } {
            if list.is_null() {
                continue;
            }
            let table = unsafe { *(list as *const usize) };
            if original_for(table) != 0 {
                continue;
            }
            let graphics = unsafe { ID3D12CommandList::from_raw_borrowed(&list) }
                .and_then(|l| l.cast::<ID3D12GraphicsCommandList7>().ok());
            if let Some(g) = graphics {
                let gtable = unsafe { *(g.as_raw() as *const usize) };
                let slot = std::mem::offset_of!(ID3D12GraphicsCommandList7_Vtbl, Barrier) / 8;
                let _ = unsafe { wrap_table(gtable, slot) };
            }
        }
    }
    let original: Ecl = unsafe { std::mem::transmute(ECL_ORIGINAL.load(Ordering::Acquire)) };
    unsafe { original(this, count, lists) }
}

struct ReadbackSlot {
    buffer: ID3D12Resource,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    written_ms: u64,
    seq: u64,
    read: bool,
}

unsafe impl Send for ReadbackSlot {}

static RING: Mutex<Vec<ReadbackSlot>> = Mutex::new(Vec::new());
static LATEST: Mutex<Option<(u64, Arc<Vec<u8>>)>> = Mutex::new(None);

pub fn install() -> Result<(), String> {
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
        let table = *(list7.as_raw() as *const usize);
        let slot = std::mem::offset_of!(ID3D12GraphicsCommandList7_Vtbl, Barrier) / 8;
        if !wrap_table(table, slot) {
            return Err("command list vtable not writable".into());
        }
        ORIGINAL.store(original_for(table), Ordering::Release);
        let _ = list.Close();

        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
            .map_err(|e| e.to_string())?;
        let qtable = *(queue.as_raw() as *const usize);
        let qslot = std::mem::offset_of!(ID3D12CommandQueue_Vtbl, ExecuteCommandLists) / 8;
        let was = swap_slot(qtable + qslot * 8, execute as *const () as usize)
            .ok_or("command queue vtable not writable")?;
        ECL_ORIGINAL.store(was, Ordering::Release);

        std::mem::forget(queue);
        std::mem::forget(device);
    }
    Ok(())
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
    let table = unsafe { *(this as *const usize) };
    let at = match original_for(table) {
        0 => ORIGINAL.load(Ordering::Acquire),
        f => f,
    };
    let original: Barrier = unsafe { std::mem::transmute(at) };

    // Identify a phone-screen texture leaving RENDER_TARGET or COPY_DEST before
    // running the original barrier, then capture *after* original() so we also
    // see anything PandaMart drew onto the texture!
    let mut captured_target: Option<(
        ID3D12Resource,
        D3D12_BARRIER_SYNC,
        D3D12_BARRIER_ACCESS,
        D3D12_BARRIER_LAYOUT,
        bool, // is_copy_dest
    )> = None;

    let in_readback = IN_READBACK.with(Cell::get);
    if !in_readback && SHOW_2D_PHONE.load(Ordering::Acquire) && !groups.is_null() {
        let now = now_ms();
        let allow_rt = now >= LAST_RT_CAPTURE_MS.load(Ordering::Relaxed) + CAPTURE_INTERVAL_MS;
        let allow_copy = now >= LAST_COPY_CAPTURE_MS.load(Ordering::Relaxed) + CAPTURE_INTERVAL_MS;
        if allow_rt || allow_copy {
            let direct = unsafe { ID3D12CommandList::from_raw_borrowed(&this) }
                .is_some_and(|l| unsafe { l.GetType() } == D3D12_COMMAND_LIST_TYPE_DIRECT);
            if direct {
                let gs = unsafe { std::slice::from_raw_parts(groups, count as usize) };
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
                        if let Some(tex) = b.pResource.as_ref() {
                            let desc = unsafe { tex.GetDesc() };
                            let phone = is_phone_screen(&desc);
                            if !phone && !is_phone_shaped(&desc) {
                                continue;
                            }
                            let from = b.LayoutBefore;
                            let to = b.LayoutAfter;
                            let to_readable = to != from
                                && to != D3D12_BARRIER_LAYOUT_UNDEFINED
                                && to != D3D12_BARRIER_LAYOUT_RENDER_TARGET
                                && to != D3D12_BARRIER_LAYOUT_COPY_DEST
                                && to != D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_COPY_DEST;
                            let is_rt = from == D3D12_BARRIER_LAYOUT_RENDER_TARGET;
                            let is_copy = from == D3D12_BARRIER_LAYOUT_COPY_DEST
                                || from == D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_COPY_DEST
                                || from == D3D12_BARRIER_LAYOUT_COMMON;
                            let will_cap = phone
                                && to_readable
                                && ((is_rt && allow_rt) || (is_copy && allow_copy));
                            if SESSION_LOGGED.load(Ordering::Relaxed) < SESSION_LOG_MAX {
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
                                    is_copy,
                                ));
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }
    }

    // Run original Barrier (includes PandaMart's draw if Phone2D sits on the outside).
    unsafe { original(this, count, groups) };

    if let Some((tex, sync_after, access_after, layout_after, is_copy)) = captured_target {
        let ts = now_ms();
        if is_copy {
            LAST_COPY_CAPTURE_MS.store(ts, Ordering::Relaxed);
        } else {
            LAST_RT_CAPTURE_MS.store(ts, Ordering::Relaxed);
        }
        IN_READBACK.with(|c| c.set(true));
        unsafe { record_readback(this, &tex, sync_after, access_after, layout_after, original) };
        IN_READBACK.with(|c| c.set(false));
    }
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
    let Ok(mut ring) = RING.try_lock() else { return };
    if ring.is_empty() {
        let mut device: Option<ID3D12Device> = None;
        if unsafe { gl.GetDevice(&mut device) }.is_err() {
            return;
        }
        let Some(device) = device else { return };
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
                return;
            }
            let Some(buffer) = buffer else { return };
            ring.push(ReadbackSlot {
                buffer,
                footprint,
                written_ms: 0,
                seq: 0,
                read: true,
            });
        }
        log::info(&format!(
            "capture: allocated {SLOTS} readback buffers ({}x{}, pitch={})",
            footprint.Footprint.Width, footprint.Footprint.Height, footprint.Footprint.RowPitch
        ));
    }

    let idx = NEXT_SLOT.fetch_add(1, Ordering::Relaxed) % ring.len();
    let slot = &mut ring[idx];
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

    let seq = CAPTURES.fetch_add(1, Ordering::Relaxed) + 1;
    slot.written_ms = now_ms();
    slot.seq = seq;
    slot.read = false;
    if seq == 1 {
        log::info("capture: first 512x1024 phone screen frame captured");
    }
}

/// Drops every frame of the previous phone session so a new one never flashes stale content.
pub fn clear_latest() {
    *LATEST.lock().unwrap_or_else(|e| e.into_inner()) = None;
    HAS_CONTENT.store(false, Ordering::Release);
    let mut ring = RING.lock().unwrap_or_else(|e| e.into_inner());
    for s in ring.iter_mut() {
        s.read = true;
    }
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

/// Polls settled readback buffers and returns the newest 512x1024 RGBA frame.
pub fn poll_latest() -> Option<(u64, Arc<Vec<u8>>)> {
    let now = now_ms();
    let newest_rgba = {
        let mut ring = RING.lock().unwrap_or_else(|e| e.into_inner());
        let best_idx = ring
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.read && s.written_ms != 0 && now >= s.written_ms + SETTLE_MS)
            .max_by_key(|(_, s)| s.seq)
            .map(|(i, _)| i);

        if let Some(i) = best_idx {
            let best_seq = ring[i].seq;
            // Mark older unread slots as skipped.
            for (j, s) in ring.iter_mut().enumerate() {
                if j != i && !s.read && s.seq <= best_seq {
                    s.read = true;
                }
            }
            let s = &mut ring[i];
            s.read = true;
            let f = s.footprint.Footprint;
            let mut ptr = std::ptr::null_mut();
            if unsafe { s.buffer.Map(0, None, Some(&mut ptr)) }.is_ok() && !ptr.is_null() {
                let (w, h, pitch) = (f.Width as usize, f.Height as usize, f.RowPitch as usize);
                let src = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), pitch * h) };
                let mut out = vec![0u8; w * h * 4];
                for y in 0..h {
                    out[y * w * 4..(y + 1) * w * 4]
                        .copy_from_slice(&src[y * pitch..y * pitch + w * 4]);
                }
                unsafe { s.buffer.Unmap(0, None) };
                if !HAS_CONTENT.load(Ordering::Relaxed) && !is_blank(&out, w, h) {
                    HAS_CONTENT.store(true, Ordering::Release);
                    log::info("capture: phone screen has content; showing the 2D phone");
                }
                Some(out)
            } else {
                None
            }
        } else {
            None
        }
    };

    if let Some(rgba) = newest_rgba {
        let generation = FRAME_GEN.fetch_add(1, Ordering::AcqRel) + 1;
        let arc = Arc::new(rgba);
        *LATEST.lock().unwrap_or_else(|e| e.into_inner()) = Some((generation, arc.clone()));
        return Some((generation, arc));
    }

    LATEST.lock().unwrap_or_else(|e| e.into_inner()).clone()
}
