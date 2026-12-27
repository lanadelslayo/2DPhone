//! Surgical, reversible runtime code patches for GTA VI 1.0.2.1 (`game_scarlett_master.exe`).
//!
//! Keeps GTA VI's 100% native 3rd-person gameplay camera and 3rd-person movement
//! controls when opening the mobile phone on foot or in vehicles, while leaving:
//!   - 1st-person Camera app (CellCam, states 2/3/13/14) intact
//!   - Opening the phone while already in 1st-person mode intact
//!   - Live toggling via F6 (restores original bytes immediately)
//!
//! Every patch verifies a 14-byte instruction signature before writing anything,
//! and applies/restores bytes with a single hardware-atomic write on an aligned
//! word so concurrent threads can never observe a torn instruction.

use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU64, Ordering};

use windows_sys::Win32::System::Diagnostics::Debug::{FlushInstructionCache, ReadProcessMemory};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
    PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE,
    PAGE_WRITECOPY, VirtualProtect, VirtualQuery,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use crate::log;

fn is_readable_protect(protect: u32) -> bool {
    if (protect & (PAGE_GUARD | PAGE_NOACCESS)) != 0 {
        return false;
    }
    matches!(
        protect & 0xFF,
        PAGE_READONLY
            | PAGE_READWRITE
            | PAGE_WRITECOPY
            | PAGE_EXECUTE_READ
            | PAGE_EXECUTE_READWRITE
            | PAGE_EXECUTE_WRITECOPY
    )
}

fn is_readable_range(addr: usize, len: usize) -> bool {
    if addr < 0x10000 || len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let mut cur = addr;
    while cur < end {
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { zeroed() };
        let got = unsafe {
            VirtualQuery(
                cur as *const c_void,
                &mut mbi,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if got == 0 || mbi.State != MEM_COMMIT || !is_readable_protect(mbi.Protect) {
            return false;
        }
        let region_end = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
        if region_end <= cur {
            return false;
        }
        cur = region_end;
    }
    true
}

fn try_read<T: Copy>(addr: usize) -> Option<T> {
    if !is_readable_range(addr, size_of::<T>()) {
        return None;
    }
    Some(unsafe { std::ptr::read_unaligned(addr as *const T) })
}

fn try_read_bytes(addr: usize, out: &mut [u8]) -> bool {
    if !is_readable_range(addr, out.len()) {
        return false;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(addr as *const u8, out.as_mut_ptr(), out.len());
    }
    true
}

struct PatchSite {
    name: &'static str,
    /// RVA of the 14-byte verification signature.
    sig_rva: usize,
    /// Exact 14-byte expected signature (with original unpatched bytes).
    sig: [u8; 14],
    /// Offset of the patched bytes within `sig` (`patch_rva = sig_rva + patch_off`).
    patch_off: usize,
    /// Replacement bytes when active (length must be 1..=8).
    patch: &'static [u8],
}

/// Verified against GTA VI 1.0.2.1 (`ImageBase = 0x140000000`).
const SITES: [PatchSite; 5] = [
    // 1. IsFirstPersonPhoneState (`0x140551FA0`):
    //    `return state == 9 || state == 10 || state == 30 || state == 31;`
    //    Called by all 43 first-person phone camera / blackboard / fade-to-black /
    //    head-flag / movement-lock checks (`0x1401F16C0`, `0x143066845`, `0x14307630D`,
    //    `0x141CA3AFB`, `0x1427FDB2E`, `0x143CA5BEA`, `0x1404F1F55`, `0x1420DA92C`, ...).
    //    NOT called by `CanStartPhoneItemInteraction` (`0x1424B0260`) or
    //    `SET_MOBILE_PHONE_STATE_FOR_PED`, and CellCam states {2, 3, 13, 14} already
    //    return false here. Replacing the entry with `xor eax, eax; ret` cleanly
    //    suppresses all 1st-person phone transitions while keeping the phone alive.
    PatchSite {
        name: "IsFirstPersonPhoneState",
        sig_rva: 0x0055_1FA0,
        sig: [
            0x8D, 0x41, 0xF7, 0x83, 0xF8, 0x02, 0x0F, 0x92, 0xC2, 0x83, 0xE1, 0xFE, 0x83, 0xF9,
        ],
        patch_off: 0, // RVA 0x00551FA0 (8-byte aligned): xor eax, eax; ret
        patch: &[0x31, 0xC0, 0xC3],
    },
    // 2. CTaskItemInteraction::ShouldForceFirstPersonCameraForItem (`0x1430793B0`):
    //    Also blocks `UpdateFirstPersonCameraForItem` (`0x14114F180` -> blackboard
    //    `0xA6E929E1`) for the mobile phone even via item-state metadata flags.
    PatchSite {
        name: "ShouldForceFP_Phone",
        sig_rva: 0x0307_9438,
        sig: [
            0xE8, 0x03, 0x56, 0xEC, 0x01, 0x48, 0x85, 0xC0, 0x0F, 0x84, 0x67, 0x01, 0x00, 0x00,
        ],
        patch_off: 8, // RVA 0x03079440 (8-byte aligned): je +0x167 -> jmp +0x168; nop
        patch: &[0xE9, 0x68, 0x01, 0x00, 0x00, 0x90],
    },
    // 3. PhoneCamOrbit_Skip (`0x14307A490`, called unconditionally at `0x1430669BF`):
    //    Eliminates the brief phone-open camera orbit/spring kick by taking the clean
    //    spring-reset tail-call (`0x141FF15B0`) whenever the bypass is active.
    PatchSite {
        name: "PhoneCamOrbit_Skip",
        sig_rva: 0x0307_A4BB,
        sig: [
            0xE8, 0x30, 0x84, 0xD2, 0x01, 0x84, 0xC0, 0x74, 0x41, 0xE8, 0x87, 0x7D, 0x43, 0xFF,
        ],
        patch_off: 7, // RVA 0x0307A4C2: jz +0x41 -> jmp +0x41
        patch: &[0xEB],
    },
    // 4. PhoneBlackboard_52B7 (`0x143066828`):
    //    Prevents `0x14306688D` from setting camera blackboard flag `0x52B7301A = 1`
    //    via ped flags `[+0x73]&4` / `[+0xFF]&4` on phone open.
    PatchSite {
        name: "PhoneBlackboard_52B7",
        sig_rva: 0x0306_6828,
        sig: [
            0xE8, 0x13, 0x84, 0x29, 0x02, 0x20, 0xD8, 0x40, 0x38, 0xE8, 0x75, 0x6F, 0x48, 0x8B,
        ],
        patch_off: 10, // RVA 0x03066832: jnz +0x6f -> jmp +0x6f
        patch: &[0xEB],
    },
    // 5. PhoneCarShot (`0x1443F71A0`, the camera data's "ped's phone is in state X" check):
    //    The follow camera of a vehicle has a camera sequence of its own for taking out the
    //    phone, whose condition is data: (state 9 or 10 or any) while task 0x14B runs, in a
    //    vehicle. It cuts to a fixed view for about 0.85 s when the phone opens, and leaves
    //    a pitch override behind when the phone is put away. Those three checks are the only
    //    ones of all that are loaded that ask for task 0x14B (byte `+0x1B`), so failing that
    //    question alone turns off this sequence and nothing else.
    PatchSite {
        name: "PhoneCarShot",
        sig_rva: 0x043F_725C,
        sig: [
            0xE8, 0xDF, 0x77, 0xB4, 0x00, 0x48, 0x85, 0xC0, 0x74, 0x9C, 0x83, 0x7E, 0x14, 0xFF,
        ],
        patch_off: 8, // RVA 0x043F7264: je -0x64 (false) -> jmp -0x64
        patch: &[0xEB],
    },
];

static GAME_BASE: OnceLock<usize> = OnceLock::new();
/// Bit `i` set = `SITES[i]` currently patched.
static APPLIED: AtomicU8 = AtomicU8::new(0);
static PATCH_LOCK: Mutex<()> = Mutex::new(());

/// Every site enabled.
pub const ALL_SITES: u8 = (1 << SITES.len()) - 1;

pub fn is_active() -> bool {
    APPLIED.load(Ordering::Acquire) != 0
}

pub fn applied_mask() -> u8 {
    APPLIED.load(Ordering::Acquire)
}

fn mask_names(mask: u8) -> String {
    let names: Vec<&str> = SITES
        .iter()
        .enumerate()
        .filter(|(i, _)| mask & (1 << i) != 0)
        .map(|(_, s)| s.name)
        .collect();
    if names.is_empty() { "none".into() } else { names.join("+") }
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Verifies all patch signatures against `game_base` (and optional `image_size`).
/// Handles reloads cleanly if sites were left patched from a previous generation.
pub fn init(game_base: usize, image_size: usize) -> Result<(), String> {
    let _guard = PATCH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if GAME_BASE.get().is_some() {
        return Ok(());
    }
    if game_base == 0 {
        return Err("game base is 0".into());
    }

    let mut already_patched = [false; SITES.len()];
    for (i, site) in SITES.iter().enumerate() {
        if image_size > 0 && site.sig_rva.saturating_add(site.sig.len()) > image_size {
            return Err(format!(
                "signature {} (RVA {:#x}) exceeds image size {image_size:#x}",
                site.name, site.sig_rva
            ));
        }
        let mut actual = [0u8; 14];
        if !try_read_bytes(game_base + site.sig_rva, &mut actual) {
            return Err(format!(
                "unreadable signature memory at {} (RVA {:#x})",
                site.name, site.sig_rva
            ));
        }

        // Accept either the original bytes OR our already-patched bytes (in case of reload).
        let mut expected_patched = site.sig;
        expected_patched[site.patch_off..site.patch_off + site.patch.len()]
            .copy_from_slice(site.patch);

        if actual == expected_patched {
            already_patched[i] = true;
        } else if actual != site.sig {
            return Err(format!(
                "signature mismatch at {} (RVA {:#x}): expected [{}], got [{}]",
                site.name,
                site.sig_rva,
                hex_bytes(&site.sig),
                hex_bytes(&actual),
            ));
        }
    }

    // Normalize anything left patched (e.g. by a crashed previous generation)
    // back to vanilla bytes; the tick re-applies the wanted mask.
    let patched_count = already_patched.iter().filter(|&&b| b).count();
    for (i, site) in SITES.iter().enumerate() {
        if already_patched[i] {
            let addr = game_base + site.sig_rva + site.patch_off;
            let orig = &site.sig[site.patch_off..site.patch_off + site.patch.len()];
            let _ = unsafe { write_code_atomic(addr, orig) };
        }
    }
    APPLIED.store(0, Ordering::Release);

    let _ = GAME_BASE.set(game_base);
    log::info(&format!(
        "patch: verified all {} GTA VI 1.0.2.1 phone-camera sites at base {game_base:#x} (pre_patched={patched_count})",
        SITES.len()
    ));
    Ok(())
}

/// Writes `bytes` at `addr` atomically using an aligned `AtomicU8`/`AtomicU16`/`AtomicU64`,
/// wrapped in `VirtualProtect` + `FlushInstructionCache`.
unsafe fn write_code_atomic(addr: usize, bytes: &[u8]) -> Result<(), String> {
    let aligned_addr = addr & !7;
    let offset = addr - aligned_addr;
    if offset + bytes.len() > 8 {
        return Err(format!(
            "patch at {addr:#x} (len {}) crosses 8-byte boundary",
            bytes.len()
        ));
    }

    let mut old_prot = 0u32;
    let ok = unsafe {
        VirtualProtect(
            aligned_addr as *const _,
            8,
            PAGE_EXECUTE_READWRITE,
            &mut old_prot,
        )
    };
    if ok == 0 {
        return Err(format!("VirtualProtect(RWX) failed at {aligned_addr:#x}"));
    }

    if bytes.len() == 1 {
        unsafe { AtomicU8::from_ptr(addr as *mut u8).store(bytes[0], Ordering::SeqCst) };
    } else if bytes.len() == 2 && (addr & 1) == 0 {
        let val = u16::from_ne_bytes([bytes[0], bytes[1]]);
        unsafe { AtomicU16::from_ptr(addr as *mut u16).store(val, Ordering::SeqCst) };
    } else {
        let atom = unsafe { AtomicU64::from_ptr(aligned_addr as *mut u64) };
        let cur = atom.load(Ordering::SeqCst);
        let mut word = cur.to_ne_bytes();
        word[offset..offset + bytes.len()].copy_from_slice(bytes);
        atom.store(u64::from_ne_bytes(word), Ordering::SeqCst);
    }

    unsafe {
        FlushInstructionCache(GetCurrentProcess(), addr as *const _, bytes.len());
        let mut tmp = 0u32;
        let _ = VirtualProtect(aligned_addr as *const _, 8, old_prot, &mut tmp);
    }
    Ok(())
}

/// Patches exactly the sites in `mask` (bit `i` = `SITES[i]`) and restores the
/// original bytes of every other site. Safe to call every frame; only takes the
/// lock and touches code on change. A site that fails to write keeps its old state.
pub fn set_mask(mask: u8) {
    let mask = mask & ALL_SITES;
    if APPLIED.load(Ordering::Acquire) == mask {
        return;
    }
    let _guard = PATCH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(&base) = GAME_BASE.get() else {
        return;
    };
    let cur = APPLIED.load(Ordering::Acquire);
    if cur == mask {
        return;
    }

    let mut now = cur;
    for (i, site) in SITES.iter().enumerate() {
        let bit = 1u8 << i;
        let want = mask & bit != 0;
        if (cur & bit != 0) == want {
            continue;
        }
        let addr = base + site.sig_rva + site.patch_off;
        let bytes: &[u8] = if want {
            site.patch
        } else {
            &site.sig[site.patch_off..site.patch_off + site.patch.len()]
        };
        match unsafe { write_code_atomic(addr, bytes) } {
            Ok(()) => now = if want { now | bit } else { now & !bit },
            Err(e) => log::warn(&format!("patch: failed to update {}: {e}", site.name)),
        }
    }

    APPLIED.store(now, Ordering::Release);
    log::info(&format!(
        "patch: 3P phone camera sites -> {:#x} [{}]",
        now,
        mask_names(now)
    ));
}

pub fn restore() {
    set_mask(0);
}

/// GTA VI 1.0.2.1 gameplay director pointer (`camGameplayDirector`), its active
/// gameplay camera at `+0x910`, and the two pitch-hold flags the in-vehicle phone
/// sets on that camera (`+0x1454`, `+0x14B4`; 1 = held, 0 = free).
const GP_DIRECTOR_RVA: usize = 0x099F_ECE8;
const GP_DIRECTOR_CAM: usize = 0x910;
const CAM_PITCH_HOLD_FLAGS: [usize; 2] = [0x1454, 0x14B4];

fn is_writable_range(addr: usize, len: usize) -> bool {
    if addr < 0x10000 || len == 0 {
        return false;
    }
    let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { zeroed() };
    let got = unsafe {
        VirtualQuery(
            addr as *const c_void,
            &mut mbi,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    got != 0
        && mbi.State == MEM_COMMIT
        && (mbi.Protect & (PAGE_GUARD | PAGE_NOACCESS)) == 0
        && matches!(mbi.Protect & 0xFF, PAGE_READWRITE | PAGE_EXECUTE_READWRITE)
        && (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize) >= addr.saturating_add(len)
}

/// The active gameplay camera, if the director chain is readable.
fn gameplay_cam() -> Option<usize> {
    let &base = GAME_BASE.get()?;
    let dir = try_read::<usize>(base + GP_DIRECTOR_RVA)?;
    if dir < 0x10000 {
        return None;
    }
    let cam = try_read::<usize>(dir + GP_DIRECTOR_CAM)?;
    (cam >= 0x10000).then_some(cam)
}

/// Both hold flags, or `None` if unreadable or either is not 0/1 (unknown layout).
fn pitch_hold_flags(cam: usize) -> Option<[u32; 2]> {
    let mut out = [0u32; 2];
    for (slot, off) in out.iter_mut().zip(CAM_PITCH_HOLD_FLAGS) {
        *slot = try_read::<u32>(cam + off)?;
        if *slot > 1 {
            return None;
        }
    }
    Some(out)
}

/// Read-only, VirtualQuery-guarded check of the follow camera's phone pitch hold.
/// Returns `None` if the chain is unreadable or a flag holds anything but 0/1.
pub fn gameplay_cam_pitch_held() -> Option<bool> {
    let cam = gameplay_cam()?;
    Some(pitch_hold_flags(cam)?.contains(&1))
}

/// Release the phone pitch hold in place: clear whichever hold flag is 1, leaving the
/// camera's current pitch alone (unlike `_RESET_GAMEPLAY_CAM_PITCH`, which levels it).
/// Game thread only. Returns `Some(true)` if a flag was cleared, `None` if the camera
/// layout could not be verified or the memory is not writable.
pub fn release_gameplay_cam_pitch_hold() -> Option<bool> {
    let cam = gameplay_cam()?;
    let flags = pitch_hold_flags(cam)?;
    let mut cleared = false;
    for (val, off) in flags.into_iter().zip(CAM_PITCH_HOLD_FLAGS) {
        if val == 1 {
            let addr = cam + off;
            if !is_writable_range(addr, 4) {
                return None;
            }
            unsafe { std::ptr::write_volatile(addr as *mut u32, 0) };
            cleared = true;
        }
    }
    Some(cleared)
}

/// Reads our own process's memory without trusting the address. Used every frame, so not through
/// `VirtualQuery` as `try_read` is: that takes tens of ms in the game's large memory block.
fn read_checked<const N: usize>(addr: usize) -> Option<[u8; N]> {
    let mut out = [0u8; N];
    read_into(addr, &mut out).then_some(out)
}

fn read_into(addr: usize, out: &mut [u8]) -> bool {
    let mut got = 0usize;
    addr >= 0x10000
        && unsafe {
            ReadProcessMemory(
                GetCurrentProcess(),
                addr as *const c_void,
                out.as_mut_ptr().cast(),
                out.len(),
                &mut got,
            )
        } != 0
        && got == out.len()
}

/// True while the game's pause menu is up or closing. Works on any thread; false on a build this
/// mod does not know.
pub fn pause_menu_open() -> bool {
    GAME_BASE.get().is_some_and(|&base| pause_menu_open_at(base).unwrap_or(false))
}

/// Follows VISE's own check (`pause_visibility_thunk`, MIT), found for this mod by kunaiss
/// (https://github.com/lanadelslayo/2DPhone/pull/1). The HUD screen manager's table has the pause
/// menu under 0x01C46AD2. Its state byte is 1 in play, 2 shown, 3 closing.
fn pause_menu_open_at(base: usize) -> Option<bool> {
    const MANAGER: usize = 0x0999_ABD8;
    const PAUSE_MENU: u32 = 0x01C4_6AD2;
    let manager = usize::from_le_bytes(read_checked(base.wrapping_add(MANAGER))?);
    let head: [u8; 10] = read_checked(manager.checked_add(0x20)?)?;
    let entries = usize::from_le_bytes(head[..8].try_into().ok()?);
    let count = usize::from(u16::from_le_bytes([head[8], head[9]]));
    // 29 in 1.0.2.1; more than this is not that table.
    let mut table = [0u8; 128 * 0x10];
    let table = table.get_mut(..count * 0x10)?;
    if !read_into(entries, table) {
        return None;
    }
    let entry = table.chunks_exact(0x10).find(|e| e[..4] == PAUSE_MENU.to_le_bytes())?;
    let menu = usize::from_le_bytes(entry[8..16].try_into().ok()?);
    // +0x34 visibility bits, +0x38 hidden, +0x3A state
    let m: [u8; 7] = read_checked(menu.checked_add(0x34)?)?;
    let shown = m[4..6] == [0, 0] && (m[0] & 2 != 0 || m[0] & 1 == 0);
    Some(m[6] == 3 || (m[6] == 2 && shown))
}

/// Read-only diagnostic summary of `camManager` (`ms_DominantDirector`, `ms_RenderedCamera`)
/// and `camGameplayDirector` for logging camera state transitions in `Phone2D.log`.
pub fn debug_camera_summary() -> String {
    let Some(&base) = GAME_BASE.get() else {
        return "cam=<uninit>".into();
    };
    let read_cam = |cam: usize| -> (usize, u32) {
        if cam < 0x10000 {
            return (0, 0);
        }
        let vtbl = try_read::<usize>(cam).unwrap_or(0);
        let vtbl_rva = vtbl.wrapping_sub(base);
        let meta = try_read::<usize>(cam + 0x10).unwrap_or(0);
        let meta_hash = if meta >= 0x10000 {
            try_read::<u32>(meta + 8).unwrap_or(0)
        } else {
            0
        };
        (vtbl_rva, meta_hash)
    };

    let gp_dir = try_read::<usize>(base + 0x099F_ECE8).unwrap_or(0);
    let dom_dir = try_read::<usize>(base + 0x098C_14E8).unwrap_or(0);
    let ren_cam = try_read::<usize>(base + 0x098C_1580).unwrap_or(0);

    let dom_vtbl_rva = if dom_dir >= 0x10000 {
        try_read::<usize>(dom_dir).unwrap_or(0).wrapping_sub(base)
    } else {
        0
    };
    let is_gp_dom = dom_dir != 0 && dom_dir == gp_dir;
    let (ren_vtbl, ren_hash) = read_cam(ren_cam);

    if gp_dir < 0x10000 {
        return format!(
            "dom_vtbl={dom_vtbl_rva:#x}(gp={is_gp_dom}) ren_vtbl={ren_vtbl:#x} ren_hash={ren_hash:#010x} gp=<null>"
        );
    }
    let gp_cam = try_read::<usize>(gp_dir + 0x910).unwrap_or(0);
    let (gp_vtbl, gp_hash) = read_cam(gp_cam);
    let fp_ctx = try_read::<u8>(gp_dir + 0xBEB).unwrap_or(0);
    let use_fp = try_read::<u8>(gp_dir + 0xBEC).unwrap_or(0);
    let fp_act = try_read::<u8>(gp_dir + 0xBEE).unwrap_or(0);
    let fp_act2 = try_read::<u8>(gp_dir + 0xBEF).unwrap_or(0);
    format!(
        "dom_vtbl={dom_vtbl_rva:#x}(gp={is_gp_dom}) ren={ren_vtbl:#x}/{ren_hash:#010x} gp={gp_vtbl:#x}/{gp_hash:#010x} fp=[{fp_ctx},{use_fp},{fp_act},{fp_act2}]"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pause_menu_is_known_by_its_state() {
        // The structures the check follows, as in the game, with the image reduced to one pointer.
        let mut menu = [0u8; 0x40];
        let mut table = [0u8; 3 * 0x10];
        let mut manager = [0u8; 0x30];
        table[0x10..0x14].copy_from_slice(&0x01C4_6AD2u32.to_le_bytes());
        table[0x18..0x20].copy_from_slice(&(menu.as_ptr() as usize).to_le_bytes());
        manager[0x20..0x28].copy_from_slice(&(table.as_ptr() as usize).to_le_bytes());
        manager[0x28..0x2A].copy_from_slice(&3u16.to_le_bytes());
        let image = manager.as_ptr() as usize;
        let base = (&raw const image as usize).wrapping_sub(0x0999_ABD8);

        // (visibility bits, hidden, state) and whether it is up
        for (bits, hidden, state, open) in [
            (0u8, 0u8, 0u8, false),
            (0, 0, 1, false),
            (0, 0, 2, true),
            (1, 0, 2, false),
            (3, 0, 2, true),
            (0, 1, 2, false),
            (0, 0, 3, true),
        ] {
            (menu[0x34], menu[0x38], menu[0x3A]) = (bits, hidden, state);
            std::hint::black_box((&menu, &table, &manager, &image));
            assert_eq!(pause_menu_open_at(base), Some(open), "{bits} {hidden} {state}");
        }

        // Bad pointers and sizes are refused, not followed.
        table[0x18..0x20].copy_from_slice(&0x7FFF_0000_0000usize.to_le_bytes());
        std::hint::black_box(&table);
        assert_eq!(pause_menu_open_at(base), None);
        manager[0x28..0x2A].copy_from_slice(&u16::MAX.to_le_bytes());
        std::hint::black_box(&manager);
        assert_eq!(pause_menu_open_at(base), None);
        assert!(!pause_menu_open(), "no game, no pause menu");
    }
}
