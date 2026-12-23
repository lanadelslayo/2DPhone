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
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU64, Ordering};

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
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
const SITES: [PatchSite; 4] = [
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
];

static GAME_BASE: OnceLock<usize> = OnceLock::new();
static APPLIED: AtomicBool = AtomicBool::new(false);
static PATCH_LOCK: Mutex<()> = Mutex::new(());

pub fn is_active() -> bool {
    APPLIED.load(Ordering::Acquire)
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

    let patched_count = already_patched.iter().filter(|&&b| b).count();
    if patched_count == SITES.len() {
        APPLIED.store(true, Ordering::Release);
    } else if patched_count > 0 {
        // Normalize any partial state back to vanilla bytes before enabling.
        for (i, site) in SITES.iter().enumerate() {
            if already_patched[i] {
                let addr = game_base + site.sig_rva + site.patch_off;
                let orig = &site.sig[site.patch_off..site.patch_off + site.patch.len()];
                let _ = unsafe { write_code_atomic(addr, orig) };
            }
        }
        APPLIED.store(false, Ordering::Release);
    }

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

/// Enables or disables (restores original bytes) the 3rd-person phone camera
/// patches. Safe to call every frame; only acquires the lock and touches memory
/// on state change, rolling back partial updates on error.
pub fn set_enabled(enable: bool) {
    if APPLIED.load(Ordering::Acquire) == enable {
        return;
    }
    let _guard = PATCH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(&base) = GAME_BASE.get() else {
        return;
    };
    if APPLIED.load(Ordering::Acquire) == enable {
        return;
    }

    for (idx, site) in SITES.iter().enumerate() {
        let addr = base + site.sig_rva + site.patch_off;
        let bytes: &[u8] = if enable {
            site.patch
        } else {
            &site.sig[site.patch_off..site.patch_off + site.patch.len()]
        };
        if let Err(e) = unsafe { write_code_atomic(addr, bytes) } {
            log::warn(&format!("patch: failed to update {}: {e}; rolling back", site.name));
            for prev in &SITES[..idx] {
                let paddr = base + prev.sig_rva + prev.patch_off;
                let rollback: &[u8] = if enable {
                    &prev.sig[prev.patch_off..prev.patch_off + prev.patch.len()]
                } else {
                    prev.patch
                };
                let _ = unsafe { write_code_atomic(paddr, rollback) };
            }
            return;
        }
    }

    APPLIED.store(enable, Ordering::Release);
    log::info(&format!(
        "patch: native 3P phone camera bypass -> {}",
        if enable { "ACTIVE" } else { "RESTORED (vanilla 1P)" }
    ));
}

pub fn restore() {
    set_enabled(false);
}

/// True while the game's pause menu is up or closing.
///
/// Follows VISE's own check (`pause_visibility_thunk`, MIT): the HUD screen manager's table has
/// the pause menu under 0x01C46AD2, and its state byte is 1 in play, 2 shown, 3 closing.
/// Works on any thread; every read is checked first. False on a build this mod does not know.
pub fn pause_menu_open() -> bool {
    const MANAGER: usize = 0x0999_ABD8;
    const PAUSE_MENU: u32 = 0x01C4_6AD2;
    let state = || -> Option<u8> {
        let base = *GAME_BASE.get()?;
        let manager = try_read::<usize>(base + MANAGER)?;
        let entries = try_read::<usize>(manager.checked_add(0x20)?)?;
        let count = try_read::<u16>(manager.checked_add(0x28)?)? as usize;
        if count == 0 || count > 512 {
            return None;
        }
        let mut table = vec![0u8; count * 0x10];
        if !try_read_bytes(entries, &mut table) {
            return None;
        }
        let entry = table
            .chunks_exact(0x10)
            .find(|e| e[..4] == PAUSE_MENU.to_le_bytes())?;
        let menu = usize::from_le_bytes(entry[8..16].try_into().ok()?);
        try_read::<u8>(menu.checked_add(0x3A)?)
    };
    matches!(state(), Some(2 | 3))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_pause_menu_state() {
        // A game image with nothing in it but the pointer, and the structures it leads to.
        let mut image = vec![0u8; 0x0999_ABE0];
        let mut manager = [0u8; 0x30];
        let mut table = [0u8; 0x30];
        let mut menu = [0u8; 0x40];
        assert!(!pause_menu_open());
        GAME_BASE.set(image.as_ptr() as usize).unwrap();
        assert!(!pause_menu_open());

        image[0x0999_ABD8..].copy_from_slice(&(manager.as_ptr() as usize).to_le_bytes());
        manager[0x20..0x28].copy_from_slice(&(table.as_ptr() as usize).to_le_bytes());
        manager[0x28..0x2A].copy_from_slice(&3u16.to_le_bytes());
        table[0x10..0x14].copy_from_slice(&0x01C4_6AD2u32.to_le_bytes());
        table[0x18..0x20].copy_from_slice(&(menu.as_ptr() as usize).to_le_bytes());
        for (state, open) in [(0u8, false), (1, false), (2, true), (3, true), (1, false)] {
            unsafe { std::ptr::write_volatile(&mut menu[0x3A], state) };
            std::hint::black_box((&image, &manager, &table, &menu));
            assert_eq!(pause_menu_open(), open, "state {state}");
        }
        // A bad pointer is refused, not followed.
        table[0x18..0x20].copy_from_slice(&0x10usize.to_le_bytes());
        std::hint::black_box(&table);
        assert!(!pause_menu_open());
    }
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
