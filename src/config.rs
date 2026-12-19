//! `Phone2D.ini` configuration beside `Phone2D.asi` with live hot-reload.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use crate::{USER_ENABLED, log};

const RELOAD_POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub enabled: bool,
    pub keep_third_person: bool,
    pub allow_camera_app_first_person: bool,
    pub always_show_in_first_person: bool,
    pub phone_scale: f32,
    pub margin_right: i32,
    pub margin_bottom: i32,
    pub toggle_key: i32,
    pub debug_log: bool,
    pub capture_fps: u32,
    pub perf_log: bool,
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
            toggle_key: 0x75, // VK_F6
            debug_log: false,
            capture_fps: 30,
            perf_log: false,
        }
    }
}

const DEFAULT_INI: &str = r#"; Phone2D configuration — GTA V-style 2D 3rd-person phone HUD for GTA VI
; Changes hot-reload live in-game (no restart needed).

[Phone2D]
; Master toggle on startup (press F6 in-game to toggle live)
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

; Virtual-key code to toggle Phone2D on/off in-game (0x75 = F6, 0 = disabled)
toggle_key = 0x75

; Verbose state logging to Phone2D.log
debug_log = false

; How often the 2D phone screen refreshes while open (5 .. 60). Lower = cheaper.
capture_fps = 30

; Write a short performance summary to Phone2D.log every 10-60 s
perf_log = false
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

fn parse_ini(text: &str) -> Config {
    let mut cfg = Config::default();
    for raw in text.lines() {
        let line = raw
            .split(';')
            .next()
            .unwrap_or("")
            .split('#')
            .next()
            .unwrap_or("")
            .trim();
        if line.is_empty() || line.starts_with('[') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim().to_ascii_lowercase();
        let v = v.trim();
        match k.as_str() {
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
                if let Ok(f) = v.parse::<f32>() {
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
                if let Some(i) = parse_int(v) {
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
            _ => {}
        }
    }
    cfg
}

pub fn load_or_create(dir: &Path) -> Config {
    let path = dir.join("Phone2D.ini");
    if !path.exists() {
        let _ = std::fs::write(&path, DEFAULT_INI);
    }
    let cfg = std::fs::read_to_string(&path)
        .map(|text| parse_ini(&text))
        .unwrap_or_default();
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

/// Applies an in-memory configuration update (e.g. from VISE's in-game UI tab)
/// immediately and bumps the hot-path generation counter.
pub fn update(new_cfg: Config) {
    let Some(m) = CURRENT.get() else { return };
    let mut cur = m.lock().unwrap_or_else(|e| e.into_inner());
    if *cur != new_cfg {
        *cur = new_cfg.clone();
        crate::capture::set_capture_fps(new_cfg.capture_fps);
        crate::runtime::set_toggle_key(new_cfg.toggle_key);
        GENERATION.fetch_add(1, Ordering::AcqRel);
    }
}

/// Syncs `enabled` into the in-memory config when toggled via hotkey so
/// "Save to Phone2D.ini" and external INI reloads stay consistent.
pub fn set_enabled(enabled: bool) {
    let Some(m) = CURRENT.get() else { return };
    let mut cur = m.lock().unwrap_or_else(|e| e.into_inner());
    if cur.enabled != enabled {
        cur.enabled = enabled;
        GENERATION.fetch_add(1, Ordering::AcqRel);
    }
}

/// Writes the current configuration back to `Phone2D.ini` and refreshes the
/// watched file mtime so the write does not trigger a redundant hot-reload.
pub fn save() -> Result<(), String> {
    let path = INI_PATH.get().ok_or("config not initialized")?;
    let cfg = current();
    let text = format!(
        "; Phone2D configuration — GTA V-style 2D 3rd-person phone HUD for GTA VI\n\
         ; Changes hot-reload live in-game (no restart needed).\n\n\
         [Phone2D]\n\
         enabled = {}\n\
         keep_third_person = {}\n\
         allow_camera_app_first_person = {}\n\
         always_show_in_first_person = {}\n\
         phone_scale = {:.2}\n\
         margin_right = {}\n\
         margin_bottom = {}\n\
         toggle_key = {:#x}\n\
         debug_log = {}\n\
         capture_fps = {}\n\
         perf_log = {}\n",
        cfg.enabled,
        cfg.keep_third_person,
        cfg.allow_camera_app_first_person,
        cfg.always_show_in_first_person,
        cfg.phone_scale,
        cfg.margin_right,
        cfg.margin_bottom,
        cfg.toggle_key,
        cfg.debug_log,
        cfg.capture_fps,
        cfg.perf_log,
    );
    std::fs::write(path, text).map_err(|e| e.to_string())?;
    if let Some(watch) = WATCH.get() {
        let mut guard = watch.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        guard.1 = Instant::now();
    }
    log::info(&format!("config: saved {}", path.display()));
    Ok(())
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
        if let Ok(text) = std::fs::read_to_string(path) {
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
                crate::runtime::set_toggle_key(new_cfg.toggle_key);
                GENERATION.fetch_add(1, Ordering::AcqRel);
                log::info(&format!(
                    "config: reloaded Phone2D.ini (enabled={}, keep_3p={}, scale={:.2}, margin=({},{}), toggle_vk={:#x})",
                    new_cfg.enabled,
                    new_cfg.keep_third_person,
                    new_cfg.phone_scale,
                    new_cfg.margin_right,
                    new_cfg.margin_bottom,
                    new_cfg.toggle_key,
                ));
            }
            return cur.clone();
        }
    }

    current()
}
