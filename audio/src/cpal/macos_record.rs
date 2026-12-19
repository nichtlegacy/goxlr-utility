use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use cpal::traits::{DeviceTrait, StreamTrait};
use rtrb::{Consumer, Producer, RingBuffer};

use super::cpal_config::CpalConfiguration;
use crate::audio::{AudioInput, AudioSpecification, OpenInputStream};

// The recorder may reopen after stream errors or device changes. Keep process totals
// across opens, but never compare timestamps from two different streams.
#[derive(Default)]
struct Meter {
    streams: AtomicUsize,
    frames: AtomicUsize,
    callbacks: AtomicU64,
    gaps: AtomicU64,
    dropped: AtomicU64,
    errors: AtomicU64,
    max_delay_us: AtomicU64,
}

static METER: std::sync::LazyLock<Meter> = std::sync::LazyLock::new(Meter::default);

pub struct RecorderHealth {
    pub active: bool,
    pub frames: usize,
    pub callbacks: u64,
    pub gaps: u64,
    pub dropped: u64,
    pub errors: u64,
    pub max_delay_us: u64,
}

pub fn recorder_health() -> RecorderHealth {
    RecorderHealth {
        active: METER.streams.load(Relaxed) > 0,
        frames: METER.frames.load(Relaxed),
        callbacks: METER.callbacks.load(Relaxed),
        gaps: METER.gaps.load(Relaxed),
        dropped: METER.dropped.load(Relaxed),
        errors: METER.errors.load(Relaxed),
        max_delay_us: METER.max_delay_us.load(Relaxed),
    }
}

impl Meter {
    fn observe(&self, period: Duration, elapsed: Duration, timestamp_delta: Option<Duration>) {
        let late = elapsed.saturating_sub(period);
        self.max_delay_us
            .fetch_max(late.as_micros() as u64, Relaxed);
        // Ignore small timestamp jitter. A gap does not prove a ring overflow.
        if timestamp_delta.is_some_and(|delta| delta > period + period / 2) {
            self.gaps.fetch_add(1, Relaxed);
        }
    }

    fn enqueue(&self, producer: &mut Producer<f32>, data: &[f32], channels: usize) {
        let frames = data.len() / channels;
        self.frames.store(frames, Relaxed);
        self.callbacks.fetch_add(1, Relaxed);
        if producer.push_entire_slice(data).is_err() {
            self.dropped.fetch_add(frames as u64, Relaxed);
        }
    }
}

pub struct CpalRecord {
    stream: cpal::Stream,
    closed: Arc<AtomicBool>,
    consumer: Consumer<f32>,
}

impl OpenInputStream for CpalRecord {
    fn open(spec: AudioSpecification) -> Result<Box<dyn AudioInput>> {
        let device = match catch_unwind(|| CpalConfiguration::get_device(spec.device, true)) {
            Ok(device) => device?,
            Err(_) => bail!("Panic fetching sampler input device"),
        };
        let channels = spec.spec.channels.count();
        let rate = spec.spec.rate;
        let config = cpal::StreamConfig {
            channels: channels as u16,
            sample_rate: cpal::SampleRate(rate),
            buffer_size: cpal::BufferSize::Default,
        };

        // Two seconds of headroom for the non-realtime recorder worker.
        let (mut producer, consumer) = RingBuffer::new(rate as usize * channels * 2);
        let closed = Arc::new(AtomicBool::new(false));
        let stopped = closed.clone();
        let meter = &*METER;
        let mut previous = None;
        let stream = device.build_input_stream(
            &config,
            move |data: &[f32], info: &cpal::InputCallbackInfo| {
                let now = Instant::now();
                let stamp = info.timestamp().callback;
                let period = Duration::from_nanos(
                    (data.len() / channels) as u64 * 1_000_000_000 / u64::from(rate),
                );
                if let Some((last, timestamp, expected)) = previous.replace((now, stamp, period)) {
                    meter.observe(
                        expected,
                        now.duration_since(last),
                        stamp.duration_since(&timestamp),
                    );
                }
                meter.enqueue(&mut producer, data, channels);
            },
            move |_| {
                meter.errors.fetch_add(1, Relaxed);
                stopped.store(true, Relaxed);
            },
            None,
        )?;
        stream.play()?;
        meter.streams.fetch_add(1, Relaxed);
        Ok(Box::new(Self {
            stream,
            closed,
            consumer,
        }))
    }
}

impl AudioInput for CpalRecord {
    fn read(&mut self) -> Result<Vec<f32>> {
        // Only the worker waits. Return regularly so stop and device changes
        // are still handled when CoreAudio stops delivering input.
        if self.consumer.is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        if self.closed.load(Relaxed) {
            bail!("Sampler input stream failed");
        }
        let mut data = vec![0.0; self.consumer.slots()];
        self.consumer.pop_entire_slice(&mut data)?;
        Ok(data)
    }

    fn flush(&mut self) {
        let _ = self.stream.pause();
    }
}

impl Drop for CpalRecord {
    fn drop(&mut self) {
        METER.streams.fetch_sub(1, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_and_legacy_blocks_preserve_stereo_across_wrap_and_overflow() {
        for frames in [512, 960] {
            let meter = Meter::default();
            let (mut tx, mut rx) = RingBuffer::new(frames * 3);
            let block: Vec<_> = (0..frames * 2).map(|i| i as f32).collect();
            let mut out = vec![0.0; block.len()];
            for _ in 0..3 {
                meter.enqueue(&mut tx, &block, 2);
                meter.enqueue(&mut tx, &block, 2);
                rx.pop_entire_slice(&mut out).unwrap();
                assert_eq!(out, block);
                assert!(rx.is_empty());
            }
            assert_eq!(meter.dropped.load(Relaxed), 3 * frames as u64);
            assert_eq!(meter.callbacks.load(Relaxed), 6);
        }
    }

    #[test]
    fn scheduling_delay_is_distinct_from_a_missing_timestamp_period() {
        let meter = Meter::default();
        let period = Duration::from_millis(20);
        meter.observe(period, period * 2, Some(period));
        assert_eq!(meter.gaps.load(Relaxed), 0);
        assert_eq!(meter.max_delay_us.load(Relaxed), 20_000);
        meter.observe(period, period, Some(period * 2));
        assert_eq!(meter.gaps.load(Relaxed), 1);
        assert_eq!(meter.dropped.load(Relaxed), 0);
    }
}
