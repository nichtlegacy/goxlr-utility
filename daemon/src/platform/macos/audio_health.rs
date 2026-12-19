use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// The audio threads only touch atomics. Menus read a best-effort snapshot on demand.
#[derive(Default)]
pub(super) struct Meter {
    pub queued: AtomicUsize,
    pub target: AtomicUsize,
    pub underruns: AtomicU64,
    pub missing: AtomicU64,
    pub dropped: AtomicU64,
    pub overflow: AtomicBool,
}

#[derive(Default)]
pub(crate) struct Health {
    pub(super) routes: Vec<(String, f64, Arc<Meter>)>,
    pub(super) stalled: Vec<String>,
    pub(super) restarts: u64,
}

pub(crate) type Monitor = Arc<Mutex<Health>>;

impl Health {
    pub(crate) fn lines(&self) -> Vec<String> {
        if self.routes.is_empty() {
            return vec!["Bridge inactive".into()];
        }
        let status = if self.stalled.is_empty() {
            "Running".to_string()
        } else {
            format!("Stalled · {}", self.stalled.join(", "))
        };
        let mut lines = vec![
            format!("{status}   ·   Restart attempts: {}", self.restarts),
            "Queue / target (frames)   ·   Queue time   ·   Underruns   ·   Missing / dropped frames".into(),
        ];
        for (name, rate, meter) in &self.routes {
            let queued = meter.queued.load(Relaxed);
            lines.push(format!(
                "{name}    {queued} / {}   ·   {:.1} ms   ·   {}   ·   {} / {}",
                meter.target.load(Relaxed),
                queued as f64 * 1000.0 / rate,
                meter.underruns.load(Relaxed),
                meter.missing.load(Relaxed),
                meter.dropped.load(Relaxed),
            ));
        }
        lines
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Progress {
    Running,
    Stalled,
    Restart,
}

// Ignore the first unchanged tick (including the first observation after waking).
// Back off if restarting the same AudioUnit fails to restore callbacks.
pub(super) struct Watch {
    last: u64,
    unchanged: Option<Instant>,
    retry: Option<Instant>,
    delay: Duration,
}

impl Watch {
    pub fn new() -> Self {
        Self {
            last: 0,
            unchanged: None,
            retry: None,
            delay: Duration::from_secs(8),
        }
    }

    pub fn check(&mut self, count: u64, now: Instant) -> Progress {
        if count != self.last {
            self.last = count;
            self.unchanged = None;
            self.delay = Duration::from_secs(8);
            return Progress::Running;
        }
        let since = *self.unchanged.get_or_insert(now);
        if now.duration_since(since) < Duration::from_secs(4) {
            return Progress::Running;
        }
        if self.retry.is_some_and(|at| now < at) {
            return Progress::Stalled;
        }
        self.retry = Some(now + self.delay);
        self.delay = (self.delay * 2).min(Duration::from_secs(60));
        Progress::Restart
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_recovers_only_stalled_callbacks_and_backs_off() {
        let mut watch = Watch::new();
        let now = Instant::now();
        let mut check = |count, seconds| watch.check(count, now + Duration::from_secs(seconds));
        assert_eq!(check(1, 0), Progress::Running);
        assert_eq!(check(2, 20), Progress::Running);
        assert_eq!(check(2, 22), Progress::Running);
        assert_eq!(check(2, 26), Progress::Restart);
        assert_eq!(check(2, 30), Progress::Stalled);
        assert_eq!(check(2, 34), Progress::Restart);
        assert_eq!(check(2, 44), Progress::Stalled);
        assert_eq!(check(3, 46), Progress::Running);
    }
}
