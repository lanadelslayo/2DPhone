//! Lightweight self-profiling: counts hook calls and the time Phone2D's own code
//! spends per second, then logs one summary line every 10 s (first 5 min) and
//! every 60 s afterwards. The fiber tick rate is a good proxy for the game's fps.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::log;

pub static BARRIER_CALLS: AtomicU64 = AtomicU64::new(0);
pub static BARRIER_SCANS: AtomicU64 = AtomicU64::new(0);
pub static BARRIER_NS: AtomicU64 = AtomicU64::new(0);
pub static ECL_CALLS: AtomicU64 = AtomicU64::new(0);
pub static ECL_QI: AtomicU64 = AtomicU64::new(0);
pub static CAPTURES: AtomicU64 = AtomicU64::new(0);
pub static FIBER_TICKS: AtomicU64 = AtomicU64::new(0);
pub static FIBER_NS: AtomicU64 = AtomicU64::new(0);
pub static OVERLAY_NS: AtomicU64 = AtomicU64::new(0);
pub static PRESENTS: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn ns_since(t: Instant) -> u64 {
    t.elapsed().as_nanos() as u64
}

pub struct Reporter {
    started: Instant,
    last: Instant,
}

impl Reporter {
    pub fn new() -> Self {
        let now = Instant::now();
        Self { started: now, last: now }
    }

    /// Call often; logs a summary when the reporting interval has elapsed.
    pub fn tick(&mut self, enabled: bool) {
        let every = if self.started.elapsed() < Duration::from_secs(300) {
            Duration::from_secs(10)
        } else {
            Duration::from_secs(60)
        };
        let dt = self.last.elapsed();
        if dt < every {
            return;
        }
        self.last = Instant::now();
        let s = dt.as_secs_f64().max(0.001);
        let take = |a: &AtomicU64| a.swap(0, Relaxed);
        let (bc, bs, bns) = (take(&BARRIER_CALLS), take(&BARRIER_SCANS), take(&BARRIER_NS));
        let (ec, eq, cap) = (take(&ECL_CALLS), take(&ECL_QI), take(&CAPTURES));
        let (ft, fns, ons, pr) = (
            take(&FIBER_TICKS),
            take(&FIBER_NS),
            take(&OVERLAY_NS),
            take(&PRESENTS),
        );
        if !enabled {
            return;
        }
        let ms_per_s = |ns: u64| ns as f64 / 1e6 / s;
        log::info(&format!(
            "perf: fiber {:.1} ticks/s ({:.3} ms/s) | barrier {:.0}/s scans {:.0}/s ({:.3} ms/s) | ecl {:.0}/s qi {:.1}/s | captures {:.1}/s | overlay {:.3} ms/s presents {:.1}/s",
            ft as f64 / s,
            ms_per_s(fns),
            bc as f64 / s,
            bs as f64 / s,
            ms_per_s(bns),
            ec as f64 / s,
            eq as f64 / s,
            cap as f64 / s,
            ms_per_s(ons),
            pr as f64 / s,
        ));
    }
}
