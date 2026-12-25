//! Phone2D's page in the game's pause menu, under "VISE Plugins" (VISE v0.9.8+).
//!
//! VISE lists the entry and holds the game's own menu still while the page is up. The page is drawn here, over
//! VISE's sidebar, and reads the keyboard, mouse and pads itself: VISE only passes on that something was pressed.
//! Settings take effect at once (`hud.rs` shows the 2D phone beside the page, so size and place can be seen) and
//! are written to `Phone2D.ini` when the page closes. The look and the way it works are ReaperVI's.

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::config::{self, Config};
use crate::vise_abi::{
    DrawApiPtr, FnDrawRect, FnDrawRectGradient, FnDrawTextPx, FnMeasureTextPx, HostPtr, VISE_OK,
    VISE_TEXT_ALIGN_CENTER, VISE_TEXT_ALIGN_LEFT, VISE_TEXT_ALIGN_RIGHT, ViseHandle,
    VisePauseCommandV1, VisePauseEntryDescV1, ViseStrView,
};
use crate::{USER_ENABLED, keys, log, pads};

enum Row {
    Switch(fn(&mut Config) -> &mut bool),
    Slider {
        get: fn(&Config) -> f32,
        set: fn(&mut Config, f32),
        range: [f32; 2],
        step: f32,
        say: fn(f32) -> String,
    },
}

struct Line {
    /// The heading above it, if it is the first under one.
    head: &'static str,
    label: &'static str,
    /// The setting's name in the ini.
    key: &'static str,
    about: &'static str,
    row: Row,
}

fn pixels(v: f32) -> String {
    format!("{v:.0} px")
}

const LINES: [Line; 8] = [
    Line {
        head: "PHONE",
        label: "2D phone",
        key: "enabled",
        about: "Off gives you back the game's own first-person phone.",
        row: Row::Switch(|c| &mut c.enabled),
    },
    Line {
        head: "",
        label: "Stay in third person",
        key: "keep_third_person",
        about: "The camera stays behind you when you take the phone out. Off, the game goes to first person.",
        row: Row::Switch(|c| &mut c.keep_third_person),
    },
    Line {
        head: "",
        label: "Camera app in first person",
        key: "allow_camera_app_first_person",
        about: "The Camera app still uses the game's own first-person view.",
        row: Row::Switch(|c| &mut c.allow_camera_app_first_person),
    },
    Line {
        head: "",
        label: "Also in first person",
        key: "always_show_in_first_person",
        about: "Shows the 2D phone as well when you play in first person.",
        row: Row::Switch(|c| &mut c.always_show_in_first_person),
    },
    Line {
        head: "ON THE SCREEN",
        label: "Size",
        key: "phone_scale",
        about: "How much of the screen's height the phone takes up.",
        row: Row::Slider {
            get: |c| c.phone_scale,
            set: |c, v| c.phone_scale = v,
            range: [0.20, 0.85],
            step: 0.05,
            say: |v| format!("{:.0}%", v * 100.0),
        },
    },
    Line {
        head: "",
        label: "From the right",
        key: "margin_right",
        about: "The gap between the phone and the right of the screen.",
        row: Row::Slider {
            get: |c| c.margin_right as f32,
            set: |c, v| c.margin_right = v as i32,
            range: [0.0, 1000.0],
            step: 10.0,
            say: pixels,
        },
    },
    Line {
        head: "",
        label: "From the bottom",
        key: "margin_bottom",
        about: "The gap between the phone and the bottom of the screen.",
        row: Row::Slider {
            get: |c| c.margin_bottom as f32,
            set: |c, v| c.margin_bottom = v as i32,
            range: [0.0, 1000.0],
            step: 10.0,
            say: pixels,
        },
    },
    Line {
        head: "",
        label: "Refresh rate",
        key: "capture_fps",
        about: "How often the phone's screen is copied. Lower costs less.",
        row: Row::Slider {
            get: |c| c.capture_fps as f32,
            set: |c, v| c.capture_fps = v as u32,
            range: [5.0, 60.0],
            step: 5.0,
            say: |v| format!("{v:.0} fps"),
        },
    },
];

/// The page while it is up.
struct Page {
    at: usize,
    /// Settings that have been changed, by their name in the ini.
    changed: Vec<&'static str>,
    held: u32,
    mouse: [f32; 2],
    fresh: bool,
    repeat: u32,
    repeat_at: Instant,
    opened: Instant,
    /// Set by Back, for as long as the page has yet to close (`leaving`).
    closing: Option<Instant>,
}

impl Page {
    fn new() -> Self {
        let now = Instant::now();
        Page {
            at: 0,
            changed: Vec::new(),
            held: 0,
            mouse: [0.0; 2],
            fresh: true,
            repeat: 0,
            repeat_at: now,
            opened: now,
            closing: None,
        }
    }

    /// Up and down.
    fn step(&mut self, by: isize) {
        self.at = (self.at as isize + by).rem_euclid(LINES.len() as isize) as usize;
    }

    /// Left (-1), right (1) or Accept (0) on the line it is at. Whether that did anything.
    fn press(&mut self, by: i32, cfg: &mut Config) -> bool {
        let line = &LINES[self.at];
        let was = cfg.clone();
        match line.row {
            Row::Switch(of) => {
                let v = of(cfg);
                *v = match by {
                    0 => !*v,
                    by => by > 0,
                };
            }
            Row::Slider { get, set, range, step, .. } => {
                if by != 0 {
                    // (To the next whole step, wherever the ini had it)
                    let n = get(cfg) / step;
                    let n = if by > 0 { (n + 0.01).floor() + 1.0 } else { (n - 0.01).ceil() - 1.0 };
                    set(cfg, (n * step).clamp(range[0], range[1]));
                }
            }
        }
        let did = *cfg != was;
        if did && !self.changed.contains(&line.key) {
            self.changed.push(line.key);
        }
        did
    }

    /// How far the page has faded out (1 is gone), or `None` while it is staying. It stays until what closed it
    /// has been let go of for a moment: the game must not get that same press, or it closes its whole menu.
    fn leaving(&mut self, held: u32, now: Instant) -> Option<f32> {
        let since = self.closing.as_mut()?;
        if held & (pads::BACK | pads::CLICK) != 0 {
            *since = now;
        }
        Some((now.duration_since(*since).as_secs_f32() / CLOSE_S).min(1.0))
    }

    /// The text at the foot of the page.
    fn about(&self, cfg: &Config) -> String {
        let line = &LINES[self.at];
        let key = config::toggle_vk(cfg.toggle_key);
        match (line.key, key) {
            ("enabled", 1..) => format!("{} {} does the same as you play.", line.about, keys::name(key)),
            _ => line.about.into(),
        }
    }
}

// ---- The look, as VISE draws its own list: sizes are for a screen 1,024 high ------------------------

const W: f32 = 516.0;
const LEFT: f32 = 31.0;
const TOP: f32 = 112.0;
const ROW_H: f32 = 33.0;
const HEAD_H: f32 = 32.0;
const ABOUT_Y: f32 = 886.0;
const FOOT_Y: f32 = 958.0;
/// The right part of a line, where its value is.
const VALUE_W: f32 = 190.0;
/// How long the page takes to go, as VISE's own does.
const CLOSE_S: f32 = 0.12;
const REGULAR: i32 = 0;
const SEMIBOLD: i32 = 1;
const BOLD: i32 = 2;
const BLUE: [f32; 3] = [0.16, 0.47, 0.90];
const WHITE: [f32; 3] = [0.96, 0.96, 0.98];
const GREY: [f32; 3] = [0.68, 0.68, 0.74];
const DARK: [f32; 3] = [0.07, 0.07, 0.10];

/// How far down each line is.
fn tops() -> [f32; LINES.len()] {
    let mut y = TOP;
    std::array::from_fn(|i| {
        if !LINES[i].head.is_empty() {
            y += HEAD_H;
        }
        y += ROW_H;
        y - ROW_H
    })
}

/// Which line a point is on, and whether left (-1), right (1) or neither side of its value.
fn under(mouse: [f32; 2], s: f32) -> Option<(usize, i32)> {
    let [x, y] = mouse.map(|v| v / s);
    if !(LEFT..W - LEFT).contains(&x) {
        return None;
    }
    let i = tops().iter().position(|&t| (t..t + ROW_H).contains(&y))?;
    let mid = W - LEFT - VALUE_W * 0.5;
    let side = if x < W - LEFT - VALUE_W {
        0
    } else if x < mid {
        -1
    } else {
        1
    };
    Some((i, side))
}

/// What the page draws with: only on hosts that have all of it.
struct Brush {
    ctx: *mut c_void,
    rect: FnDrawRect,
    fade: FnDrawRectGradient,
    text: FnDrawTextPx,
    measure: FnMeasureTextPx,
    s: f32,
    a: f32,
}

impl Brush {
    fn new(d: DrawApiPtr, s: f32, a: f32) -> Option<Self> {
        Some(Brush {
            ctx: d.ctx(),
            rect: d.draw_rect()?,
            fade: d.draw_rect_gradient()?,
            text: d.draw_text_px()?,
            measure: d.measure_text_px()?,
            s,
            a,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn text(&self, x: f32, y: f32, text: &str, px: f32, weight: i32, c: [f32; 3], align: i32) {
        let px = (px * self.s).round().max(1.0);
        let text = ViseStrView::from_str(text);
        unsafe { (self.text)(self.ctx, x * self.s, y * self.s, text, px, weight, c[0], c[1], c[2], self.a, align) };
    }

    fn width(&self, text: &str, px: f32) -> f32 {
        let (mut w, mut h) = (0.0f32, 0.0f32);
        unsafe { (self.measure)(self.ctx, ViseStrView::from_str(text), px * self.s, REGULAR, &mut w, &mut h) };
        if w > 0.0 { w / self.s } else { text.chars().count() as f32 * px * 0.52 }
    }

    #[allow(clippy::too_many_arguments)]
    fn rect(&self, x: f32, y: f32, w: f32, h: f32, c: [f32; 3], a: f32, round: f32) {
        let s = self.s;
        unsafe { (self.rect)(self.ctx, x * s, y * s, w * s, h * s, c[0], c[1], c[2], a * self.a, round * s) };
    }

    /// Left to right.
    fn fade(&self, x: f32, y: f32, w: f32, h: f32, from: ([f32; 3], f32), to: ([f32; 3], f32)) {
        let (s, (c, a), (e, b)) = (self.s, from, to);
        let (a, b) = (a * self.a, b * self.a);
        unsafe { (self.fade)(self.ctx, x * s, y * s, w * s, h * s, c[0], c[1], c[2], a, e[0], e[1], e[2], b, 0) };
    }
}

/// `gone`: how far it has faded out.
fn paint(b: &mut Brush, page: &Page, cfg: &mut Config, gone: f32) {
    // VISE draws the same column under every page of a plugin. Again here, so the page never lacks it
    b.a = 1.0;
    b.rect(0.0, 0.0, W, 1024.0, [32.0 / 255.0, 32.0 / 255.0, 44.0 / 255.0], 1.0, 0.0);
    b.a = 1.0 - (1.0 - (page.opened.elapsed().as_secs_f32() / 0.14).min(1.0)).powi(3);
    b.a *= 1.0 - gone * gone * (3.0 - 2.0 * gone);
    let right = W - LEFT;
    b.text(LEFT + 2.0, 41.0, "PHONE2D", 42.0, BOLD, WHITE, VISE_TEXT_ALIGN_LEFT);
    b.fade(LEFT, 103.0, right - LEFT, 1.5, ([1.0; 3], 0.28), ([1.0; 3], 0.08));
    for (i, (line, y)) in LINES.iter().zip(tops()).enumerate() {
        if !line.head.is_empty() {
            b.text(LEFT + 10.0, y - 25.0, line.head, 15.0, BOLD, [0.45, 0.68, 1.0], VISE_TEXT_ALIGN_LEFT);
        }
        let on = i == page.at;
        if on {
            let hi = 249.0 / 255.0;
            let split = (right - LEFT) * 0.45;
            b.rect(LEFT, y, split, ROW_H - 1.0, [hi; 3], 1.0, 0.0);
            let rest = right - LEFT - split;
            b.fade(LEFT + split, y, rest, ROW_H - 1.0, ([hi; 3], 1.0), ([0.62, 0.62, 0.66], 1.0));
        }
        let (ink, value_ink) = if on { (DARK, DARK) } else { (WHITE, GREY) };
        b.text(LEFT + 10.0, y + 7.0, line.label, 21.0, SEMIBOLD, ink, VISE_TEXT_ALIGN_LEFT);
        match line.row {
            Row::Switch(of) => {
                let v = *of(cfg);
                let (w, h, x) = (44.0, 22.0, right - 54.0);
                let y = y + (ROW_H - 1.0 - h) * 0.5;
                let back = match (v, on) {
                    (true, _) => BLUE,
                    (false, true) => [0.45, 0.45, 0.50],
                    (false, false) => [0.30, 0.30, 0.36],
                };
                b.rect(x, y, w, h, back, 1.0, h * 0.5);
                let knob = h - 6.0;
                b.rect(if v { x + w - knob - 3.0 } else { x + 3.0 }, y + 3.0, knob, knob, WHITE, 1.0, knob * 0.5);
            }
            Row::Slider { get, say, .. } => {
                // What can be stepped through shows it on the line you are at
                let text = say(get(cfg));
                let text = if on { format!("<  {text}  >") } else { text };
                b.text(right - 10.0, y + 8.0, &text, 19.0, SEMIBOLD, value_ink, VISE_TEXT_ALIGN_RIGHT);
            }
        }
    }
    let about = wrap(&page.about(cfg), right - LEFT - 12.0, |t| b.width(t, 17.0));
    for (i, text) in about.iter().take(2).enumerate() {
        b.text(LEFT + 6.0, ABOUT_Y + 23.0 * i as f32, text, 17.0, REGULAR, [0.84, 0.84, 0.89], VISE_TEXT_ALIGN_LEFT);
    }
    b.fade(LEFT, 941.0, right - LEFT, 1.5, ([1.0; 3], 0.28), ([1.0; 3], 0.08));
    // What the keys do here: by a pad's own names if one was used last
    let pad = pads::last_was_a_pad();
    let change = match LINES[page.at].row {
        Row::Slider { .. } => (if pad { "D-PAD" } else { "A / D" }, "Change"),
        Row::Switch(_) => (if pad { "A" } else { "ENTER" }, "Switch"),
    };
    let mut x = right;
    for (key, what) in [(if pad { "B" } else { "R" }, "Back"), change] {
        x -= b.width(what, 16.0) + 4.0;
        b.text(x, FOOT_Y + 2.0, what, 16.0, SEMIBOLD, WHITE, VISE_TEXT_ALIGN_LEFT);
        let w = b.width(key, 13.0) + 16.0;
        x -= w + 7.0;
        b.rect(x, FOOT_Y, w, 22.0, WHITE, 1.0, 4.0);
        b.text(x + w * 0.5, FOOT_Y + 3.0, key, 13.0, BOLD, DARK, VISE_TEXT_ALIGN_CENTER);
        x -= 14.0;
    }
}

/// Breaks a text into lines no wider than `most`.
fn wrap(text: &str, most: f32, width: impl Fn(&str) -> f32) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split(' ') {
        match lines.last_mut() {
            Some(l) if width(&format!("{l} {word}")) <= most => {
                l.push(' ');
                l.push_str(word);
            }
            _ => lines.push(word.into()),
        }
    }
    lines
}

// ---- With VISE --------------------------------------------------------------------------------------

static ENTRY: Mutex<Option<(HostPtr, ViseHandle)>> = Mutex::new(None);
static PAGE: Mutex<Option<Page>> = Mutex::new(None);
/// Whether there is a `PAGE`, for the game's thread, which mustn't wait for the overlay's.
static UP: AtomicBool = AtomicBool::new(false);

/// Accept on the entry in the list.
unsafe extern "C" fn on_select(_user: *mut c_void, entry: ViseHandle) -> i32 {
    let Some((host, _)) = *ENTRY.lock().unwrap_or_else(|e| e.into_inner()) else {
        return 1;
    };
    let rc = host.set_pause_page_active(entry, true);
    if rc == VISE_OK {
        *PAGE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Page::new());
        UP.store(true, Ordering::Release);
    } else {
        log::warn(&format!("pause menu: VISE didn't open the page ({rc})"));
    }
    1
}

/// Anything pressed in the game's menu. None of it is for the game while the page is up.
unsafe extern "C" fn on_command(
    _user: *mut c_void,
    _entry: ViseHandle,
    _command: *const VisePauseCommandV1,
) -> i32 {
    i32::from(is_up())
}

/// Adds the entry. Without it (an older VISE, or no overlay) all of this is still in the Insert menu.
pub fn register(host: HostPtr) {
    if !host.supports_pause_page() {
        log::info("pause menu: this VISE has no page for plugins there (it takes 0.9.8)");
        return;
    }
    let desc = VisePauseEntryDescV1::new("Phone2D", on_select, on_command);
    match host.register_pause_entry(&desc) {
        Ok(handle) => {
            *ENTRY.lock().unwrap_or_else(|e| e.into_inner()) = Some((host, handle));
            log::info("pause menu: Phone2D is under VISE Plugins");
        }
        Err(rc) => log::warn(&format!("pause menu: VISE didn't take the entry ({rc})")),
    }
}

pub fn unregister() {
    UP.store(false, Ordering::Release);
    if let Some(page) = PAGE.lock().unwrap_or_else(|e| e.into_inner()).take() {
        config::save(&page.changed);
    }
    let entry = ENTRY.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some((host, handle)) = entry {
        host.unregister_pause_entry(handle);
    }
}

pub fn is_up() -> bool {
    UP.load(Ordering::Acquire)
}

/// Once a frame, on the overlay's thread.
pub fn frame(d: DrawApiPtr) {
    if !is_up() {
        return;
    }
    let (vw, vh) = d.viewport();
    let s = vh / 1024.0;
    let Some(mut brush) = Brush::new(d, s, 1.0) else {
        return;
    };
    let input = pads::read(vw, vh);
    let mut cfg = config::current();
    // (The hotkey's doing gets into the config with the next tick, and there may be none while the game is paused)
    cfg.enabled = USER_ENABLED.load(Ordering::Relaxed);
    let changed = {
        let mut slot = PAGE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(page) = slot.as_mut() else { return };
        // (What opened the page may still be down)
        if page.fresh {
            (page.fresh, page.held, page.mouse) = (false, input.held, input.mouse);
        }
        let mut pressed = input.held & !page.held;
        page.held = input.held;
        let ways = input.held & (pads::UP | pads::DOWN | pads::LEFT | pads::RIGHT);
        let now = Instant::now();
        if ways != page.repeat {
            (page.repeat, page.repeat_at) = (ways, now + Duration::from_millis(320));
        } else if ways != 0 && now >= page.repeat_at {
            pressed |= ways;
            page.repeat_at = now + Duration::from_millis(90);
        }
        let moved = std::mem::replace(&mut page.mouse, input.mouse) != input.mouse;
        let click = pressed & pads::CLICK != 0;
        let spot = if moved || click { under(input.mouse, s) } else { None };
        if let Some((i, _)) = spot {
            page.at = i;
        }
        let mut did = false;
        if page.closing.is_some() {
            // On its way out: nothing else counts
        } else if pressed & pads::BACK != 0 || (click && input.mouse[0] > W * s) {
            page.closing = Some(now);
        } else if let (true, Some((_, side))) = (click, spot) {
            // A click on a value steps it. A switch has only the one thing to do
            did = page.press(if matches!(LINES[page.at].row, Row::Switch(_)) { 0 } else { side }, &mut cfg);
        } else if pressed & pads::ACCEPT != 0 {
            did = page.press(0, &mut cfg);
        } else if pressed & pads::UP != 0 {
            page.step(-1);
        } else if pressed & pads::DOWN != 0 {
            page.step(1);
        } else if pressed & pads::LEFT != 0 {
            did = page.press(-1, &mut cfg);
        } else if pressed & pads::RIGHT != 0 {
            did = page.press(1, &mut cfg);
        }
        if did {
            // Only this line's setting, so nothing done elsewhere at the same moment is undone
            match LINES[page.at].row {
                Row::Switch(of) => {
                    let v = *of(&mut cfg);
                    if LINES[page.at].key == "enabled" {
                        USER_ENABLED.store(v, Ordering::Relaxed);
                    }
                    config::change(|c| *of(c) = v);
                }
                Row::Slider { get, set, .. } => {
                    let v = get(&cfg);
                    config::change(|c| set(c, v));
                }
            }
        }
        let gone = page.leaving(input.held, now);
        if gone.is_none_or(|g| g < 1.0) {
            paint(&mut brush, page, &mut cfg, gone.unwrap_or(0.0));
            return;
        }
        let changed = std::mem::take(&mut page.changed);
        *slot = None;
        UP.store(false, Ordering::Release);
        changed
    };
    config::save(&changed);
    let entry = *ENTRY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((host, handle)) = entry {
        host.return_to_pause_entry(handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vise_abi::ViseDrawApiV1;

    fn at(label: &str) -> Page {
        let mut p = Page::new();
        p.at = LINES.iter().position(|l| l.label == label).unwrap();
        p
    }

    #[test]
    fn the_page_fits_and_the_mouse_finds_its_lines() {
        let t = tops();
        assert!(t[LINES.len() - 1] + ROW_H <= ABOUT_Y, "{t:?}");
        for (i, y) in t.iter().enumerate() {
            let y = (y + ROW_H * 0.5) * 1.5;
            assert_eq!(under([LEFT * 1.5 + 9.0, y], 1.5), Some((i, 0)));
            assert_eq!(under([(W - LEFT - VALUE_W + 9.0) * 1.5, y], 1.5), Some((i, -1)));
            assert_eq!(under([(W - LEFT - 9.0) * 1.5, y], 1.5), Some((i, 1)));
        }
        assert_eq!(under([W * 1.5 + 5.0, 400.0], 1.5), None);
    }

    #[test]
    fn settings_change_by_whole_steps_within_their_range() {
        let mut cfg = Config::default();
        let mut p = at("Size");
        assert!(p.press(1, &mut cfg));
        assert!((cfg.phone_scale - 0.45).abs() < 1e-4, "{}", cfg.phone_scale);
        for want in [0.50f32, 0.55, 0.60, 0.65, 0.70, 0.75, 0.80, 0.85, 0.85] {
            p.press(1, &mut cfg);
            assert!((cfg.phone_scale - want).abs() < 1e-4, "{}", cfg.phone_scale);
        }
        assert!(!p.press(1, &mut cfg) && !p.press(0, &mut cfg));
        assert_eq!(p.changed, ["phone_scale"]);
        let mut p = at("From the right");
        p.press(-1, &mut cfg);
        assert_eq!(cfg.margin_right, 40);
        for _ in 0..9 {
            p.press(-1, &mut cfg);
        }
        assert_eq!(cfg.margin_right, 0);
        let mut p = at("Refresh rate");
        for _ in 0..12 {
            p.press(1, &mut cfg);
        }
        assert_eq!(cfg.capture_fps, 60);
        let mut p = at("2D phone");
        p.press(1, &mut cfg);
        assert!(cfg.enabled && p.changed.is_empty());
        p.press(0, &mut cfg);
        assert!(!cfg.enabled);
        assert_eq!(p.changed, ["enabled"]);
        p.step(-1);
        assert_eq!(p.at, LINES.len() - 1);
    }

    #[test]
    fn it_stays_until_the_key_that_closes_it_is_let_go() {
        let mut p = Page::new();
        let t = Instant::now();
        let at = |ms: u64| t + Duration::from_millis(ms);
        assert_eq!(p.leaving(pads::BACK, t), None);
        p.closing = Some(t);
        assert_eq!(p.leaving(pads::BACK, at(5)), Some(0.0));
        assert_eq!(p.leaving(pads::BACK, at(3000)), Some(0.0));
        assert!(p.leaving(0, at(3060)).is_some_and(|g| g > 0.4 && g < 0.6));
        assert_eq!(p.leaving(0, at(3121)), Some(1.0));
    }

    #[test]
    fn texts_name_the_hotkey_and_fit() {
        let mut cfg = Config::default();
        assert!(at("2D phone").about(&cfg).ends_with(" F6 does the same as you play."));
        for p in LINES.iter().map(|l| at(l.label)) {
            let text = p.about(&cfg);
            assert!(wrap(&text, 442.0, |t| t.len() as f32 * 17.0 * 0.52).len() <= 2, "{text}");
        }
        cfg.toggle_key = 0;
        assert!(at("2D phone").about(&cfg).ends_with("first-person phone."));
    }

    /// Every drawing call of the page as a line of text, to look at it without the game.
    #[test]
    #[ignore]
    fn print_page() {
        unsafe extern "C" fn rect(_: *mut c_void, x: f32, y: f32, w: f32, h: f32, r: f32, g: f32, b: f32, a: f32, round: f32) {
            println!("PAGE rect {x} {y} {w} {h} {r} {g} {b} {a} {round}");
        }
        unsafe extern "C" fn fade(
            _: *mut c_void, x: f32, y: f32, w: f32, h: f32, r: f32, g: f32, b: f32, a: f32, r1: f32, g1: f32, b1: f32, a1: f32, _: i32,
        ) {
            println!("PAGE fade {x} {y} {w} {h} {r} {g} {b} {a} {r1} {g1} {b1} {a1}");
        }
        unsafe extern "C" fn text(
            _: *mut c_void, x: f32, y: f32, t: ViseStrView, px: f32, weight: i32, r: f32, g: f32, b: f32, a: f32, align: i32,
        ) {
            println!("PAGE text {x} {y} {px} {weight} {r} {g} {b} {a} {align} {}", unsafe { t.as_str() });
        }
        unsafe extern "C" fn measure(_: *mut c_void, t: ViseStrView, px: f32, _: i32, w: *mut f32, _: *mut f32) {
            unsafe { *w = t.len as f32 * px * 0.52 };
        }
        let mut d: ViseDrawApiV1 = unsafe { std::mem::zeroed() };
        (d.size, d.viewport_width, d.viewport_height) = (size_of::<ViseDrawApiV1>() as u32, 2560.0, 1440.0);
        d.draw_rect = Some(rect);
        d.draw_rect_gradient = Some(fade);
        d.draw_text_px = Some(text);
        d.measure_text_px = Some(measure);
        let d = unsafe { DrawApiPtr::from_raw(&d) }.unwrap();
        for label in ["2D phone", "Size"] {
            println!("PAGE new");
            let mut p = at(label);
            p.opened = Instant::now() - Duration::from_secs(1);
            paint(&mut Brush::new(d, 1440.0 / 1024.0, 1.0).unwrap(), &p, &mut Config::default(), 0.0);
        }
    }
}
