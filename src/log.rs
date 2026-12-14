//! Simple file logger (`Phone2D.log` beside `Phone2D.asi`).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

static LOG: OnceLock<Mutex<File>> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();

pub fn init(dir: &Path) {
    let _ = START.set(Instant::now());
    let path = dir.join("Phone2D.log");
    if let Ok(f) = OpenOptions::new().create(true).write(true).truncate(true).open(path) {
        let _ = LOG.set(Mutex::new(f));
    }
}

fn write_line(level: &str, msg: &str) {
    let ms = START.get().map_or(0, |s| s.elapsed().as_millis());
    if let Some(m) = LOG.get() {
        if let Ok(mut f) = m.lock() {
            let _ = writeln!(f, "[{:7.3}s] [{level}] {msg}", ms as f64 / 1000.0);
            let _ = f.flush();
        }
    }
}

pub fn info(msg: &str) {
    write_line("INFO", msg);
}

pub fn warn(msg: &str) {
    write_line("WARN", msg);
}
