use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use coreaudio_sys::{AudioConvertHostTimeToNanos, kAudioTimeStampSampleHostTimeValid};

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// One writer per endpoint. Use CoreAudio's clock pairs for drift, never the
// arrival times of scheduled callbacks. A discontinuity starts a fresh window.
#[derive(Default)]
pub(super) struct Clock {
    anchor: Option<(u64, f64)>,
    previous: Option<(u64, f64)>,
}

#[derive(Default)]
pub(super) struct Timing {
    due_ns: AtomicU64,
    late_ns: AtomicU64,
    ratio_bits: AtomicU64,
}

impl Clock {
    pub fn observe(
        &mut self,
        timing: &Timing,
        args: &super::audio_bridge::AudioArgs,
        rate: f64,
        now: u64,
    ) {
        let frames = args.num_frames;
        let stamp = &args.time_stamp;
        let due = timing
            .due_ns
            .swap(now + (frames as f64 * 1e9 / rate) as u64, Relaxed);
        timing
            .late_ns
            .store(if due == 0 { 0 } else { now.saturating_sub(due) }, Relaxed);
        let valid = kAudioTimeStampSampleHostTimeValid;
        if stamp.mFlags.bits() & valid != valid || !stamp.mSampleTime.is_finite() {
            *self = Self::default();
            timing.ratio_bits.store(0, Relaxed);
            return;
        }
        let host = unsafe { AudioConvertHostTimeToNanos(stamp.mHostTime) };
        self.measure(timing, host, stamp.mSampleTime, frames, rate);
    }

    fn measure(&mut self, timing: &Timing, host: u64, sample: f64, frames: usize, rate: f64) {
        if self.previous.is_some_and(|(prev, expected)| {
            host <= prev || (sample - expected).abs() > 0.5 || host - prev > 1_000_000_000
        }) {
            self.anchor = None;
            timing.ratio_bits.store(0, Relaxed);
        }
        self.previous = Some((host, sample + frames as f64));
        let (start, first) = *self.anchor.get_or_insert((host, sample));
        if host - start >= 10_000_000_000 {
            let ratio = (sample - first) * 1e9 / ((host - start) as f64 * rate);
            timing.ratio_bits.store(ratio.to_bits(), Relaxed);
            self.anchor = Some((host, sample));
        }
    }
}

struct History(Box<[AtomicU64]>);

impl Default for History {
    fn default() -> Self {
        Self((0..3600).map(|_| AtomicU64::default()).collect())
    }
}

#[derive(Default)]
struct LastEvent {
    time: AtomicU64,
    queue: AtomicUsize,
    source_late: AtomicU64,
    sink_late: AtomicU64,
}

impl Timing {
    fn late(&self, now: u64) -> u64 {
        let due = self.due_ns.load(Relaxed);
        if due == 0 {
            return 0;
        }
        now.saturating_sub(due).max(self.late_ns.load(Relaxed))
    }
}

impl LastEvent {
    fn capture(&self, meter: &Meter, queued: usize, now: u64) -> u64 {
        let second = unix_seconds();
        self.source_late.store(meter.source.late(now), Relaxed);
        self.sink_late.store(meter.sink.late(now), Relaxed);
        self.queue.store(queued, Relaxed);
        self.time.store(second, Relaxed);
        second
    }

    fn append(&self, lines: &mut Vec<String>, kind: &str) {
        let last = self.time.load(Relaxed);
        if last == 0 {
            return;
        }
        let time = chrono::DateTime::from_timestamp(last as i64, 0)
            .unwrap()
            .with_timezone(&chrono::Local);
        lines.push(format!(
            "Last {kind}   ·   {}   ·   {} frames queued",
            time.format("%H:%M:%S"),
            self.queue.load(Relaxed)
        ));
        lines.push(format!(
            "Callback delay   ·   In {:.2} ms   ·   Out {:.2} ms",
            self.source_late.load(Relaxed) as f64 / 1e6,
            self.sink_late.load(Relaxed) as f64 / 1e6
        ));
    }
}

impl Meter {
    pub fn underrun(&self, queued: usize, now: u64) {
        self.record(self.last_underrun.capture(self, queued, now));
    }

    pub fn overflow(&self, queued: usize, now: u64) {
        self.last_overflow.capture(self, queued, now);
    }

    // One atomic per second packs Unix seconds and count. The audio thread
    // touches only the current slot; only the open menu scans history.
    fn record(&self, second: u64) {
        let slot = &self.history.0[second as usize % 3600];
        let old = slot.load(Relaxed);
        slot.store(
            if old >> 32 == second {
                old + 1
            } else {
                (second << 32) | 1
            },
            Relaxed,
        );
        self.underruns.fetch_add(1, Relaxed);
    }

    fn windows(&self, now: u64) -> (u64, u64) {
        let mut minute = 0;
        let mut hour = 0;
        for slot in &self.history.0 {
            let word = slot.load(Relaxed);
            let Some(age) = now.checked_sub(word >> 32) else {
                continue;
            };
            let count = word & 0xffff_ffff;
            if age < 60 {
                minute += count;
            }
            if age < 3600 {
                hour += count;
            }
        }
        (minute, hour)
    }

    fn details(&self) -> Vec<String> {
        let (minute, hour) = self.windows(unix_seconds());
        let src = f64::from_bits(self.source.ratio_bits.load(Relaxed));
        let dst = f64::from_bits(self.sink.ratio_bits.load(Relaxed));
        let drift = if src > 0.0 && dst > 0.0 {
            format!("{:+.1} ppm", (src / dst - 1.0) * 1e6)
        } else {
            "Waiting for timestamps".into()
        };
        let mut lines = vec![
            format!(
                "Underruns   ·   1 min: {minute}   ·   1 h: {hour}   ·   Since start: {}",
                self.underruns.load(Relaxed)
            ),
            format!("Source vs output clock   ·   {drift}"),
            format!(
                "Startup   ·   {} input frames skipped   ·   {} output frames waiting",
                self.startup_input.load(Relaxed),
                self.startup_output.load(Relaxed)
            ),
        ];
        self.last_underrun.append(&mut lines, "underrun");
        self.last_overflow.append(&mut lines, "overflow");
        lines
    }
}

// The audio threads only touch atomics. Menus read a best-effort snapshot on demand.
#[derive(Default)]
pub(super) struct Meter {
    pub reader_ready: AtomicBool,
    pub startup_input: AtomicU64,
    pub startup_output: AtomicU64,
    pub source: Timing,
    pub sink: Timing,
    last_underrun: LastEvent,
    last_overflow: LastEvent,
    history: History,
    pub queued: AtomicUsize,
    pub target: AtomicUsize,
    pub underruns: AtomicU64,
    pub missing: AtomicU64,
    pub dropped: AtomicU64,
    pub overflow_pending: AtomicBool,
}

#[derive(Default)]
pub(crate) struct Health {
    pub(super) ready: Arc<AtomicBool>,
    pub(super) routes: Vec<(String, f64, Arc<Meter>)>,
    pub(super) stalled: Vec<String>,
    pub(super) restarts: u64,
}

pub(crate) type Monitor = Arc<Mutex<Health>>;

impl Health {
    pub(crate) fn details(&self) -> Vec<Vec<String>> {
        self.routes
            .iter()
            .map(|(_, _, meter)| meter.details())
            .collect()
    }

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
    fn overflow_and_underrun_keep_separate_queue_snapshots() {
        let meter = Meter::default();
        meter.overflow(4000, 1000);
        meter.underrun(42, 2000);
        assert_eq!(meter.last_overflow.queue.load(Relaxed), 4000);
        assert_eq!(meter.last_underrun.queue.load(Relaxed), 42);
        assert_eq!(meter.underruns.load(Relaxed), 1);
    }

    #[test]
    fn history_expires_and_reuses_slots_without_changing_totals() {
        let meter = Meter::default();
        for t in [4000, 4000, 4059, 4060, 7599] {
            meter.record(t);
        }
        assert_eq!(meter.windows(7599), (1, 5));
        assert_eq!(meter.windows(7600), (1, 3));
        meter.record(7600);
        assert_eq!(meter.windows(7600), (2, 4));
        assert_eq!(meter.underruns.load(Relaxed), 6);
    }

    #[test]
    fn clock_measures_relative_rate_and_resets_on_sample_jumps() {
        let mut clock = Clock::default();
        let timing = Timing::default();
        for n in 0..=1001 {
            clock.measure(&timing, n * 9_999_900, (n * 480) as f64, 480, 48000.);
        }
        let ratio = f64::from_bits(timing.ratio_bits.load(Relaxed));
        assert!(((ratio - 1.) * 1e6 - 10.).abs() < 0.01);
        clock.measure(&timing, 10_020_000_000, 20., 480, 48000.);
        assert_eq!(timing.ratio_bits.load(Relaxed), 0);
    }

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
