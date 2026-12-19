//! Asynchronous file logger (`Phone2D.log` beside `Phone2D.asi`).
//!
//! All disk writes happen on a dedicated background thread (`phone2d-log`) so
//! logging from the game script tick, DX12 Present overlay, or D3D12 Barrier
//! hooks never stalls real-time threads on slow disks or asset streaming.
//! `shutdown()` flushes all pending lines and joins the writer thread before
//! `vise_plugin_shutdown` returns.

use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Instant;

const MAX_QUEUED_LINES: usize = 512;

struct LogQueue {
    lines: VecDeque<String>,
    dropped: u64,
    closed: bool,
}

struct LogState {
    queue: Mutex<LogQueue>,
    cv: Condvar,
    worker: Mutex<Option<JoinHandle<()>>>,
}

static STATE: OnceLock<LogState> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();

fn state() -> &'static LogState {
    STATE.get_or_init(|| LogState {
        queue: Mutex::new(LogQueue {
            lines: VecDeque::with_capacity(64),
            dropped: 0,
            closed: false,
        }),
        cv: Condvar::new(),
        worker: Mutex::new(None),
    })
}

pub fn init(dir: &Path) {
    let _ = START.set(Instant::now());
    let st = state();
    let mut worker_slot = st.worker.lock().unwrap_or_else(|e| e.into_inner());
    if worker_slot.is_some() {
        return;
    }
    {
        let mut q = st.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.closed = false;
    }

    let path = dir.join("Phone2D.log");
    let Ok(file) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
    else {
        return;
    };

    let handle = std::thread::Builder::new()
        .name("phone2d-log".into())
        .spawn(move || {
            let mut writer = BufWriter::with_capacity(8192, file);
            let mut batch: Vec<String> = Vec::with_capacity(32);
            let st = state();
            loop {
                let (dropped, closing) = {
                    let mut q = st.queue.lock().unwrap_or_else(|e| e.into_inner());
                    while q.lines.is_empty() && !q.closed {
                        q = st.cv.wait(q).unwrap_or_else(|e| e.into_inner());
                    }
                    batch.extend(q.lines.drain(..));
                    let d = q.dropped;
                    q.dropped = 0;
                    (d, q.closed)
                };

                if !batch.is_empty() || dropped > 0 {
                    for line in batch.drain(..) {
                        let _ = writer.write_all(line.as_bytes());
                    }
                    if dropped > 0 {
                        let _ = writeln!(writer, "[   WARN] dropped {dropped} log lines (queue full)");
                    }
                    let _ = writer.flush();
                }

                if closing {
                    break;
                }
            }
        })
        .ok();

    *worker_slot = handle;
}

pub fn shutdown() {
    let Some(st) = STATE.get() else { return };
    {
        let mut q = st.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.closed = true;
    }
    st.cv.notify_all();
    let handle = st.worker.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(h) = handle {
        let _ = h.join();
    }
}

fn enqueue(level: &str, msg: &str) {
    let Some(st) = STATE.get() else { return };
    let ms = START.get().map_or(0, |s| s.elapsed().as_millis());
    let line = format!("[{:7.3}s] [{level}] {msg}\n", ms as f64 / 1000.0);
    // Use try_lock so real-time game/render threads never wait on queue contention.
    if let Ok(mut q) = st.queue.try_lock() {
        if q.closed {
            return;
        }
        if q.lines.len() >= MAX_QUEUED_LINES {
            q.dropped += 1;
        } else {
            q.lines.push_back(line);
            st.cv.notify_one();
        }
    }
}

pub fn info(msg: &str) {
    enqueue("INFO", msg);
}

pub fn warn(msg: &str) {
    enqueue("WARN", msg);
}
