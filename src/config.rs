//! `Phone2D.ini` configuration beside `Phone2D.asi` with live hot-reload.
//!
//! After start-up only the `phone2d-bg` thread touches the file (`poll_reload`, `write_pending`), so the
//! game and render threads never wait for the disk and a reload can never see a half-written file.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use crate::patch::ALL_SITES;
use crate::{USER_ENABLED, keys, log};

const RELOAD_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// `toggle_key` while it is left to the launcher (`Auto`).
pub const AUTO_KEY: i32 = -1;
const VK_F6: i32 = 0x75;
const VK_END: i32 = 0x23;

/// The key `Auto` stands for in the game process called `exe`. LarpMoreBetter (`larp.exe`, `larp-znver5.exe`)
/// has F6 for itself: it lets go of the mouse, so the camera no longer follows it.
fn auto_key(exe: &str) -> i32 {
    if exe.to_ascii_lowercase().starts_with("larp") { VK_END } else { VK_F6 }
}

/// What `Auto` stands for here.
fn auto_vk() -> i32 {
    static KEY: OnceLock<i32> = OnceLock::new();
    *KEY.get_or_init(|| {
        let exe = std::env::current_exe().ok();
        auto_key(exe.as_deref().and_then(Path::file_name).and_then(|n| n.to_str()).unwrap_or(""))
    })
}

/// The virtual-key code of a `toggle_key`, 0 for none.
pub fn toggle_vk(key: i32) -> i32 {
    if key == AUTO_KEY { auto_vk() } else { key }
}

/// Whether `key` is one the launcher uses for something else at the same press.
pub fn launcher_uses(key: i32) -> bool {
    toggle_vk(key) == VK_F6 && auto_vk() != VK_F6
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub enabled: bool,
    pub keep_third_person: bool,
    pub allow_camera_app_first_person: bool,
    pub always_show_in_first_person: bool,
    pub phone_scale: f32,
    pub margin_right: i32,
    pub margin_bottom: i32,
    /// A virtual-key code, 0 for none, or `AUTO_KEY`. `toggle_vk` gives the key that is meant.
    pub toggle_key: i32,
    pub debug_log: bool,
    pub capture_fps: u32,
    pub perf_log: bool,
    /// Patch sites used on foot (bit 0 IsFirstPersonPhoneState, 1 ShouldForceFP_Phone,
    /// 2 PhoneCamOrbit_Skip, 3 PhoneBlackboard_52B7, 4 PhoneCarShot).
    pub patch_mask: u8,
    /// Patch sites used while the player is in a vehicle.
    pub vehicle_patch_mask: u8,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            keep_third_person: true,
            allow_camera_app_first_person: true,
            always_show_in_first_person: false,
            phone_scale: 0.44,
            margin_right: 44,
            margin_bottom: 36,
            toggle_key: AUTO_KEY,
            debug_log: false,
            capture_fps: 30,
            perf_log: false,
            patch_mask: ALL_SITES,
            vehicle_patch_mask: ALL_SITES,
        }
    }
}

const DEFAULT_INI: &str = r#"; Phone2D configuration — GTA V-style 2D 3rd-person phone HUD for GTA VI
; Changes hot-reload live in-game (no restart needed).

[Phone2D]
; Master toggle on startup (toggle_key turns it on/off in-game)
enabled = true

; Keep the camera in 3rd person when opening the phone while in 3rd person
keep_third_person = true

; Still allow 1st-person view when you open the phone's Camera app
allow_camera_app_first_person = true

; Also show the 2D phone HUD if you were already in 1st person
always_show_in_first_person = false

; Height of the 2D phone as a fraction of the game window height (0.20 .. 0.85)
phone_scale = 0.44

; Distance from the bottom-right corner of the game window (in pixels)
margin_right = 44
margin_bottom = 36

; Key that turns Phone2D on/off in-game: Auto, F6, K, Home, Num5, PageUp ... or None
; Auto is F6, or End on LarpMoreBetter, where F6 lets go of the mouse.
toggle_key = Auto

; Verbose state logging to Phone2D.log
debug_log = false

; How often the 2D phone screen refreshes while open (5 .. 60). Lower = cheaper.
capture_fps = 30

; Write a short performance summary to Phone2D.log every 10-60 s
perf_log = false

; Which 3rd-person camera patches to use (bit mask, 0x0 .. 0x1F), on foot and in vehicles.
; 0x1 IsFirstPersonPhoneState, 0x2 ShouldForceFP_Phone, 0x4 PhoneCamOrbit_Skip,
; 0x8 PhoneBlackboard_52B7, 0x10 PhoneCarShot. Changes apply the next time the phone is closed.
patch_mask = 0x1F
vehicle_patch_mask = 0x1F
"#;

static INI_PATH: OnceLock<PathBuf> = OnceLock::new();
static CURRENT: OnceLock<Mutex<Config>> = OnceLock::new();
static WATCH: OnceLock<Mutex<(Option<SystemTime>, Instant)>> = OnceLock::new();
/// Bumped on every reload so hot paths can cache `Config` and skip the mutex.
static GENERATION: AtomicU64 = AtomicU64::new(1);

pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn parse_int(v: &str) -> Option<i32> {
    let t = v.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        i32::from_str_radix(hex, 16).ok()
    } else {
        t.parse().ok()
    }
}

/// A key by its name (`F6`), or by its virtual-key code as before v0.6.0 (`0x75`, `117`). `0` is none.
fn parse_key(v: &str) -> Option<i32> {
    match v.trim() {
        "0" => Some(0),
        v if v.eq_ignore_ascii_case("auto") => Some(AUTO_KEY),
        v => keys::code(v).or_else(|| v.parse().ok().filter(|n| (0..=0xFE).contains(n))),
    }
}

/// What `parse_key` reads back as `vk`.
fn key_text(vk: i32) -> String {
    match vk {
        AUTO_KEY => "Auto".into(),
        // (The name of the `0` key would be read as none)
        0x30 => "0x30".into(),
        _ => keys::name(vk),
    }
}

/// A line without its remark, as key and value.
fn setting(line: &str) -> Option<(&str, &str)> {
    let (k, v) = line.split([';', '#']).next()?.split_once('=')?;
    Some((k.trim(), v.trim()))
}

fn parse_ini(text: &str) -> Config {
    let mut cfg = Config::default();
    for (k, v) in text.lines().filter_map(setting) {
        match k.to_ascii_lowercase().as_str() {
            "enabled" => {
                if let Some(b) = parse_bool(v) {
                    cfg.enabled = b;
                }
            }
            "keep_third_person" => {
                if let Some(b) = parse_bool(v) {
                    cfg.keep_third_person = b;
                }
            }
            "allow_camera_app_first_person" => {
                if let Some(b) = parse_bool(v) {
                    cfg.allow_camera_app_first_person = b;
                }
            }
            "always_show_in_first_person" => {
                if let Some(b) = parse_bool(v) {
                    cfg.always_show_in_first_person = b;
                }
            }
            "phone_scale" => {
                if let Some(f) = v.parse::<f32>().ok().filter(|f| f.is_finite()) {
                    cfg.phone_scale = f.clamp(0.20, 0.85);
                }
            }
            "margin_right" => {
                if let Some(i) = parse_int(v) {
                    cfg.margin_right = i.clamp(0, 1000);
                }
            }
            "margin_bottom" => {
                if let Some(i) = parse_int(v) {
                    cfg.margin_bottom = i.clamp(0, 1000);
                }
            }
            "toggle_key" => {
                if let Some(i) = parse_key(v) {
                    cfg.toggle_key = i;
                }
            }
            "debug_log" => {
                if let Some(b) = parse_bool(v) {
                    cfg.debug_log = b;
                }
            }
            "capture_fps" => {
                if let Some(i) = parse_int(v) {
                    cfg.capture_fps = i.clamp(5, 60) as u32;
                }
            }
            "perf_log" => {
                if let Some(b) = parse_bool(v) {
                    cfg.perf_log = b;
                }
            }
            "patch_mask" => {
                if let Some(i) = parse_int(v) {
                    cfg.patch_mask = (i & i32::from(ALL_SITES)) as u8;
                }
            }
            "vehicle_patch_mask" => {
                if let Some(i) = parse_int(v) {
                    cfg.vehicle_patch_mask = (i & i32::from(ALL_SITES)) as u8;
                }
            }
            _ => {}
        }
    }
    cfg
}

/// Every setting by its name in the ini, with its value as written there.
fn settings(c: &Config) -> [(&'static str, String); 13] {
    [
        ("enabled", c.enabled.to_string()),
        ("keep_third_person", c.keep_third_person.to_string()),
        ("allow_camera_app_first_person", c.allow_camera_app_first_person.to_string()),
        ("always_show_in_first_person", c.always_show_in_first_person.to_string()),
        ("phone_scale", format!("{:.2}", c.phone_scale)),
        ("margin_right", c.margin_right.to_string()),
        ("margin_bottom", c.margin_bottom.to_string()),
        ("toggle_key", key_text(c.toggle_key)),
        ("debug_log", c.debug_log.to_string()),
        ("capture_fps", c.capture_fps.to_string()),
        ("perf_log", c.perf_log.to_string()),
        ("patch_mask", format!("{:#X}", c.patch_mask).replace("0X", "0x")),
        ("vehicle_patch_mask", format!("{:#X}", c.vehicle_patch_mask).replace("0X", "0x")),
    ]
}

fn has_setting(text: &str, key: &str) -> bool {
    text.lines().filter_map(setting).any(|(k, _)| k.eq_ignore_ascii_case(key))
}

/// `text` with this one setting changed, and every other line and remark as it was.
fn with_value(text: &str, key: &str, value: &str) -> String {
    let mut out = String::with_capacity(text.len() + 32);
    for line in text.lines() {
        if setting(line).is_some_and(|(k, _)| k.eq_ignore_ascii_case(key)) {
            // (The last of two counts, so all of them change)
            out += &format!("{key} = {value}");
            if let Some(at) = line.find([';', '#']) {
                out.push(' ');
                out += &line[at..];
            }
        } else {
            out += line;
        }
        out.push('\n');
    }
    if !has_setting(text, key) {
        out += &format!("{key} = {value}\n");
    }
    out
}

/// `text` with those of the settings called `keys` that are different in `cfg`.
fn merged(text: &str, cfg: &Config, keys: &[&str]) -> String {
    let (old, new) = (settings(&parse_ini(text)), settings(cfg));
    old.iter().zip(&new).fold(text.to_string(), |text, ((key, was), (_, is))| {
        if keys.contains(key) && (was != is || !has_setting(&text, key)) {
            with_value(&text, key, is)
        } else {
            text
        }
    })
}

/// An ini from an older version, as this one writes it: the key by its name, remarks that no longer hold
/// put right, and the settings it doesn't have yet added with theirs. No value changes, but for the key: every
/// ini up to v0.5.6 was written with F6 by its code, which is `Auto` now.
fn upgraded(text: &str) -> String {
    const KEY: &str = "; Key that turns Phone2D on/off in-game: Auto, F6, K, Home, Num5, PageUp ... or None\n; Auto is F6, or End on LarpMoreBetter, where F6 lets go of the mouse.";
    const FIVE_SITES: &str = "; Which 3rd-person camera patches to use (bit mask, 0x0 .. 0x1F), on foot and in vehicles.";
    const REMARKS: [(&str, &str); 6] = [
        ("; Changes take effect on the next game launch.", "; Changes hot-reload live in-game (no restart needed)."),
        (
            "; Master toggle on startup (press F6 in-game to toggle live)",
            "; Master toggle on startup (toggle_key turns it on/off in-game)",
        ),
        ("; Virtual-key code to toggle Phone2D on/off in-game (0x75 = F6, 0 = disabled)", KEY),
        ("; Key that turns Phone2D on/off in-game: F6, K, Home, Num5, PageUp ... or None", KEY),
        ("; Which 3rd-person camera patches to use (bit mask, 0x0 .. 0xF), on foot and in vehicles.", FIVE_SITES),
        (
            "; 0x8 PhoneBlackboard_52B7. Changes apply the next time the phone is closed.",
            "; 0x8 PhoneBlackboard_52B7, 0x10 PhoneCarShot. Changes apply the next time the phone is closed.",
        ),
    ];
    let mut out = String::with_capacity(text.len() + 256);
    for line in text.lines() {
        let now = REMARKS.iter().find(|(was, _)| *was == line.trim()).map_or(line, |(_, now)| now);
        out += now;
        out.push('\n');
    }
    let cfg = parse_ini(text);
    let by_code = |v: &str| v == "0" || (v.len() > 1 && v.starts_with(|c: char| c.is_ascii_digit()));
    if text.lines().filter_map(setting).any(|(k, v)| k.eq_ignore_ascii_case("toggle_key") && by_code(v)) {
        let key = if cfg.toggle_key == VK_F6 { AUTO_KEY } else { cfg.toggle_key };
        out = with_value(&out, "toggle_key", &key_text(key));
    }
    // 0xF was every site while there were four, so it still means that in an ini from then
    if !text.lines().any(|l| l.trim() == FIVE_SITES) {
        for (key, mask) in [("patch_mask", cfg.patch_mask), ("vehicle_patch_mask", cfg.vehicle_patch_mask)] {
            if mask == 0xF && has_setting(text, key) {
                out = with_value(&out, key, "0x1F");
            }
        }
    }
    // A paragraph of the default ini is one or more settings under their remark
    for part in DEFAULT_INI.split("\n\n") {
        let missing = |line: &str| setting(line).is_some_and(|(k, _)| !has_setting(text, k));
        if part.lines().any(missing) {
            out.push('\n');
            for line in part.lines().filter(|l| l.starts_with(';') || missing(l)) {
                out += line;
                out.push('\n');
            }
        }
    }
    out
}

/// The ini's text. (An editor may have saved it in another encoding: only remarks can suffer from that.)
fn read(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Writes it with the line ends that `was` has.
fn write(path: &Path, was: &str, text: &str) -> std::io::Result<()> {
    let text = text.replace("\r\n", "\n");
    std::fs::write(path, if was.contains("\r\n") { text.replace('\n', "\r\n") } else { text })
}

pub fn load_or_create(dir: &Path) -> Config {
    let path = dir.join("Phone2D.ini");
    if !path.exists() {
        let _ = std::fs::write(&path, DEFAULT_INI);
    }
    let text = read(&path).unwrap_or_default();
    let mut cfg = parse_ini(&text);
    if !text.trim().is_empty() {
        let new = upgraded(&text);
        cfg = parse_ini(&new);
        if new.lines().ne(text.lines()) {
            match write(&path, &text, &new) {
                Ok(()) => log::info("config: brought Phone2D.ini up to date"),
                Err(e) => log::warn(&format!("config: could not update Phone2D.ini: {e}")),
            }
        }
    }
    let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
    let _ = INI_PATH.set(path);
    let _ = CURRENT.set(Mutex::new(cfg.clone()));
    let _ = WATCH.set(Mutex::new((mtime, Instant::now())));
    crate::capture::set_capture_fps(cfg.capture_fps);
    cfg
}

/// Returns the latest loaded configuration.
pub fn current() -> Config {
    CURRENT
        .get()
        .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .unwrap_or_default()
}

/// Changes the configuration in memory (from VISE's in-game UI tab or the pause menu)
/// immediately and bumps the hot-path generation counter.
pub fn change(f: impl FnOnce(&mut Config)) {
    let Some(m) = CURRENT.get() else { return };
    let mut cur = m.lock().unwrap_or_else(|e| e.into_inner());
    let was = cur.clone();
    f(&mut cur);
    if *cur != was {
        crate::capture::set_capture_fps(cur.capture_fps);
        crate::runtime::set_toggle_key(toggle_vk(cur.toggle_key));
        GENERATION.fetch_add(1, Ordering::AcqRel);
    }
}

/// Syncs `enabled` into the in-memory config when toggled via hotkey so
/// "Save to Phone2D.ini" and external INI reloads stay consistent.
pub fn set_enabled(enabled: bool) {
    change(|c| c.enabled = enabled);
}

/// Settings waiting to be written, by their name in the ini.
static TO_SAVE: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

/// Asks the background thread to write these settings to `Phone2D.ini`.
pub fn save(keys: &[&'static str]) {
    if keys.is_empty() {
        return;
    }
    TO_SAVE.lock().unwrap_or_else(|e| e.into_inner()).extend(keys);
    crate::notify_bg();
}

/// `save` for every setting.
pub fn save_all() {
    save(&settings(&Config::default()).map(|(key, _)| key));
}

/// Writes what `save` was asked for, if anything. Only lines whose value changed are touched. Background
/// thread only (and once more at shutdown, after that thread has ended).
pub fn write_pending() {
    let keys = std::mem::take(&mut *TO_SAVE.lock().unwrap_or_else(|e| e.into_inner()));
    let Some(path) = INI_PATH.get().filter(|_| !keys.is_empty()) else { return };
    let was = read(path).filter(|t| !t.trim().is_empty()).unwrap_or_else(|| DEFAULT_INI.into());
    let cfg = current();
    let new = merged(&was, &cfg, &keys);
    if new.lines().eq(was.lines()) && path.exists() {
        log::info("config: Phone2D.ini already has these settings");
        return;
    }
    if let Err(e) = write(path, &was, &new) {
        log::warn(&format!("config: could not save Phone2D.ini: {e}"));
        return;
    }
    // What was just written is what is in memory already: no reload for it
    if let Some(watch) = WATCH.get() {
        let mut guard = watch.lock().unwrap_or_else(|e| e.into_inner());
        *guard = (std::fs::metadata(path).and_then(|m| m.modified()).ok(), Instant::now());
    }
    let before = settings(&parse_ini(&was));
    let changed: Vec<String> = settings(&parse_ini(&new))
        .iter()
        .zip(&before)
        .filter(|(is, was)| is != was)
        .map(|((key, value), _)| format!("{key} = {value}"))
        .collect();
    log::info(&format!("config: saved {}", changed.join(", ")));
}

/// Checks `Phone2D.ini` mtime at most every 500 ms and hot-reloads on change.
pub fn poll_reload() -> Config {
    let Some(path) = INI_PATH.get() else {
        return current();
    };
    let Some(watch) = WATCH.get() else {
        return current();
    };

    let should_reload = {
        let mut guard = watch.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if now.duration_since(guard.1) < RELOAD_POLL_INTERVAL {
            false
        } else {
            guard.1 = now;
            let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
            if mtime.is_some() && mtime != guard.0 {
                guard.0 = mtime;
                true
            } else {
                false
            }
        }
    };

    if should_reload {
        // (Empty while an editor is still writing it: look again next time)
        let text = read(path).filter(|t| !t.trim().is_empty());
        if text.is_none() {
            watch.lock().unwrap_or_else(|e| e.into_inner()).0 = None;
        }
        if let Some(text) = text {
            let new_cfg = parse_ini(&text);
            let mut cur = CURRENT
                .get()
                .expect("config initialized")
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *cur != new_cfg {
                if new_cfg.enabled != cur.enabled {
                    USER_ENABLED.store(new_cfg.enabled, Ordering::Relaxed);
                }
                *cur = new_cfg.clone();
                crate::capture::set_capture_fps(new_cfg.capture_fps);
                crate::runtime::set_toggle_key(toggle_vk(new_cfg.toggle_key));
                GENERATION.fetch_add(1, Ordering::AcqRel);
                log::info(&format!(
                    "config: reloaded Phone2D.ini (enabled={}, keep_3p={}, scale={:.2}, margin=({},{}), toggle_key={}, patch_mask={:#x}, vehicle_patch_mask={:#x})",
                    new_cfg.enabled,
                    new_cfg.keep_third_person,
                    new_cfg.phone_scale,
                    new_cfg.margin_right,
                    new_cfg.margin_bottom,
                    keys::name(toggle_vk(new_cfg.toggle_key)),
                    new_cfg.patch_mask,
                    new_cfg.vehicle_patch_mask,
                ));
            }
            return cur.clone();
        }
    }

    current()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The user's ini as v0.5.6 left it.
    const OLD: &str = "; Phone2D configuration\n; Changes take effect on the next game launch.\n\n[Phone2D]\n; Master toggle\nenabled = true\n\nkeep_third_person = true\nallow_camera_app_first_person = true\nalways_show_in_first_person = false\nphone_scale = 0.55 ; bigger\nmargin_right = 44\nmargin_bottom = 36\n\n; Virtual-key code to toggle Phone2D on/off in-game (0x75 = F6, 0 = disabled)\ntoggle_key = 0x75\ndebug_log = false\npatch_mask = 0xF\nvehicle_patch_mask = 0xF\n";

    #[test]
    fn the_default_ini_is_the_default() {
        assert_eq!(parse_ini(DEFAULT_INI), Config::default());
        for (key, _) in settings(&Config::default()) {
            assert!(has_setting(DEFAULT_INI, key), "{key}");
        }
        assert_eq!(upgraded(DEFAULT_INI), DEFAULT_INI);
    }

    #[test]
    fn keys_go_by_name_or_by_their_old_code() {
        for (text, vk) in [("Auto", AUTO_KEY), ("auto", AUTO_KEY), ("F6", 0x75), ("0x75", 0x75), ("0X75", 0x75), ("117", 0x75), ("0", 0), ("None", 0), ("Home", 0x24), ("7", 0x37)] {
            assert_eq!(parse_ini(&format!("toggle_key = {text}\n")).toggle_key, vk, "{text}");
        }
        assert_eq!(parse_ini("toggle_key = banana\n").toggle_key, AUTO_KEY);
        for vk in AUTO_KEY..=0xFE {
            assert_eq!(parse_key(&key_text(vk)), Some(vk), "{vk:#x}");
        }
    }

    #[test]
    fn auto_keeps_clear_of_the_launchers_own_key() {
        for exe in ["larp.exe", "larp-znver5.exe", "LARP.EXE"] {
            assert_eq!(auto_key(exe), VK_END, "{exe}");
        }
        for exe in ["game_scarlett_master.exe", "vodka.exe", ""] {
            assert_eq!(auto_key(exe), VK_F6, "{exe}");
        }
    }

    #[test]
    fn a_key_somebody_chose_stays() {
        assert_eq!(parse_ini(&upgraded("toggle_key = F6\n")).toggle_key, VK_F6);
        assert_eq!(parse_ini(&upgraded("toggle_key = 0x24\n")).toggle_key, 0x24);
        assert_eq!(parse_ini(&upgraded("toggle_key = 0\n")).toggle_key, 0);
    }

    #[test]
    fn an_old_ini_keeps_its_values_and_gets_what_it_lacks() {
        let new = upgraded(OLD);
        assert_eq!(parse_ini(&new), Config { toggle_key: AUTO_KEY, patch_mask: ALL_SITES, vehicle_patch_mask: ALL_SITES, ..parse_ini(OLD) });
        assert_eq!(parse_ini(&new).phone_scale, 0.55);
        assert!(new.contains("\ntoggle_key = Auto\n") && !new.contains("0x75"), "{new}");
        assert!(new.contains("phone_scale = 0.55 ; bigger\n"));
        assert!(!new.contains("next game launch"));
        assert!(new.contains("; How often the 2D phone screen refreshes") && new.contains("\ncapture_fps = 30\n"), "{new}");
        assert!(new.contains("\nperf_log = false\n"));
        assert_eq!(new.matches("patch_mask = 0x1F").count(), 2);
        assert_eq!(upgraded(&new), new);
    }

    #[test]
    fn all_four_sites_becomes_all_five() {
        let was = "; Which 3rd-person camera patches to use (bit mask, 0x0 .. 0xF), on foot and in vehicles.\npatch_mask = 0xF\nvehicle_patch_mask = 0xB\n";
        let new = upgraded(was);
        let masks = |t: &str| (parse_ini(t).patch_mask, parse_ini(t).vehicle_patch_mask);
        assert_eq!(masks(&new), (0x1F, 0xB), "{new}");
        assert_eq!(upgraded(&new), new);
        // Chosen since then
        let chosen = new.replace("0x1F\n", "0xF\n");
        assert_eq!(masks(&upgraded(&chosen)), (0xF, 0xB));
    }

    #[test]
    fn an_upgraded_ini_counts_from_the_same_start() {
        let dir = std::env::temp_dir().join(format!("phone2d-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Phone2D.ini"), OLD).unwrap();
        let cfg = load_or_create(&dir);
        let saved = std::fs::read_to_string(dir.join("Phone2D.ini")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!((cfg.patch_mask, cfg.vehicle_patch_mask, cfg.toggle_key), (ALL_SITES, ALL_SITES, AUTO_KEY));
        assert_eq!(cfg, parse_ini(&saved));
    }

    #[test]
    fn saving_touches_only_what_changed() {
        let mut cfg = parse_ini(OLD);
        assert_eq!(merged(OLD, &cfg, &["phone_scale", "margin_right"]), OLD);
        cfg.phone_scale = 0.6;
        cfg.margin_right = 100;
        cfg.enabled = false;
        let new = merged(OLD, &cfg, &["phone_scale", "margin_right"]);
        assert_eq!(new, OLD.replace("0.55 ;", "0.60 ;").replace("margin_right = 44", "margin_right = 100"));
        let all = merged(OLD, &cfg, &settings(&cfg).map(|(k, _)| k));
        assert_eq!(parse_ini(&all), cfg);
        assert_eq!(parse_ini(&merged("", &cfg, &settings(&cfg).map(|(k, _)| k))), cfg);
    }
}
