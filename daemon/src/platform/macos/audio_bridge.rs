use super::audio_health::{Clock, Health, Meter, Monitor, Progress, Watch};
use anyhow::Result;
use coreaudio::audio_unit::audio_format::LinearPcmFlags;
use coreaudio::audio_unit::macos_helpers::audio_unit_from_device_id;
use coreaudio::audio_unit::render_callback::{self, data};
use coreaudio::audio_unit::{AudioUnit, Element, SampleFormat, Scope, StreamFormat};
use coreaudio_sys::{
    AudioConvertHostTimeToNanos, AudioDeviceID, AudioGetCurrentHostTime,
    kAudioUnitProperty_StreamFormat,
};
use goxlr_usb::PID_GOXLR_FULL;
use log::{debug, info, warn};
use rtrb::{Consumer, RingBuffer};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self as std_mpsc, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio::time;

use crate::platform::macos::app_audio::{
    AppAudioHandle, AppAudioSnapshot, AudioApp, BridgeSignal, LEVEL_INTERVAL, MicState,
    PLAYBACK_NAMES, ProcessWatch, installed_app_name, list_audio_apps, mark_recent,
    rules_string_with_taps, running_mixers,
};
use crate::platform::macos::core_audio::{
    InputDevice, get_device_id_for_uid, get_goxlr_devices, get_virtual_audio_app_rules,
    get_virtual_audio_routes, list_input_devices, set_virtual_audio_app_rules,
    set_virtual_audio_routes,
};
use crate::platform::macos::process_tap::TapManager;
use crate::settings::SettingsHandle;
use crate::shutdown::Shutdown;
use goxlr_ipc::{MacosInputDevice, MacosMicForward};

const SAMPLE_RATE: f64 = 48_000.0;
const RING_FRAMES: usize = 4096;
const INPUT_CHANNELS: usize = 23;
const OUTPUT_CHANNELS: usize = 10;
pub(crate) const CAPTURE_COUNT: usize = 12;
const PLAYBACK_COUNT: usize = 5;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
const TICK: Duration = Duration::from_secs(2);
// An app opening audio changes the process list several times in a row, list them once.
const APPS_CHANGED_DEBOUNCE: Duration = Duration::from_millis(100);

#[derive(Clone, Copy)]
struct CaptureRoute {
    name: &'static str,
    bridge_uid: &'static str,
    physical_channel: usize,
    channels: usize,
}

const CAPTURE_ROUTES: [CaptureRoute; CAPTURE_COUNT] = [
    CaptureRoute {
        name: "Broadcast Mix",
        bridge_uid: "GoXLRVirtual::BroadcastMix::Bridge",
        physical_channel: 0,
        channels: 2,
    },
    CaptureRoute {
        name: "Microphone",
        bridge_uid: "GoXLRVirtual::Microphone::Bridge",
        physical_channel: 2,
        channels: 2,
    },
    CaptureRoute {
        name: "Sampler Capture",
        bridge_uid: "GoXLRVirtual::SamplerCapture::Bridge",
        physical_channel: 4,
        channels: 2,
    },
    CaptureRoute {
        name: "Chat Mic",
        bridge_uid: "GoXLRVirtual::ChatMic::Bridge",
        physical_channel: 6,
        channels: 2,
    },
    CaptureRoute {
        name: "System Capture",
        bridge_uid: "GoXLRVirtual::SystemCapture::Bridge",
        physical_channel: 8,
        channels: 2,
    },
    CaptureRoute {
        name: "Game Capture",
        bridge_uid: "GoXLRVirtual::GameCapture::Bridge",
        physical_channel: 10,
        channels: 2,
    },
    CaptureRoute {
        name: "Chat Capture",
        bridge_uid: "GoXLRVirtual::ChatCapture::Bridge",
        physical_channel: 12,
        channels: 2,
    },
    CaptureRoute {
        name: "Music Capture",
        bridge_uid: "GoXLRVirtual::MusicCapture::Bridge",
        physical_channel: 14,
        channels: 2,
    },
    CaptureRoute {
        name: "Sample Capture",
        bridge_uid: "GoXLRVirtual::SampleCapture::Bridge",
        physical_channel: 16,
        channels: 2,
    },
    CaptureRoute {
        name: "Line-In",
        bridge_uid: "GoXLRVirtual::LineIn::Bridge",
        physical_channel: 18,
        channels: 2,
    },
    CaptureRoute {
        name: "Console",
        bridge_uid: "GoXLRVirtual::Console::Bridge",
        physical_channel: 20,
        channels: 2,
    },
    CaptureRoute {
        name: "Dry Mic",
        bridge_uid: "GoXLRVirtual::DryMic::Bridge",
        physical_channel: 22,
        channels: 1,
    },
];

#[derive(Clone, Copy)]
struct PlaybackRoute {
    bridge_uid: &'static str,
    physical_channel: usize,
}

const PLAYBACK_ROUTES: [PlaybackRoute; PLAYBACK_COUNT] = [
    PlaybackRoute {
        bridge_uid: "GoXLRVirtual::System::Bridge",
        physical_channel: 0,
    },
    PlaybackRoute {
        bridge_uid: "GoXLRVirtual::Game::Bridge",
        physical_channel: 2,
    },
    PlaybackRoute {
        bridge_uid: "GoXLRVirtual::Chat::Bridge",
        physical_channel: 4,
    },
    PlaybackRoute {
        bridge_uid: "GoXLRVirtual::Music::Bridge",
        physical_channel: 6,
    },
    PlaybackRoute {
        bridge_uid: "GoXLRVirtual::Sample::Bridge",
        physical_channel: 8,
    },
];

#[derive(Clone, Copy, PartialEq, Eq)]
struct VirtualIds {
    captures: [AudioDeviceID; CAPTURE_COUNT],
    playbacks: [AudioDeviceID; PLAYBACK_COUNT],
}

type Stereo = [f32; 2];
pub(super) type AudioArgs = render_callback::Args<data::Interleaved<f32>>;

fn stream_format(channels: usize, sample_rate: f64) -> StreamFormat {
    StreamFormat {
        sample_rate,
        sample_format: SampleFormat::F32,
        flags: LinearPcmFlags::IS_FLOAT | LinearPcmFlags::IS_PACKED,
        channels: channels as u32,
    }
}

// The HAL unit doesn't convert the sample rate of an input, so `sample_rate` must be the device's.
fn input_unit(id: AudioDeviceID, channels: usize, sample_rate: f64) -> Result<AudioUnit> {
    let mut unit = audio_unit_from_device_id(id, true)?;
    unit.set_property(
        kAudioUnitProperty_StreamFormat,
        Scope::Output,
        Element::Input,
        Some(&stream_format(channels, sample_rate).to_asbd()),
    )?;
    Ok(unit)
}

fn output_unit(id: AudioDeviceID, channels: usize) -> Result<AudioUnit> {
    let mut unit = audio_unit_from_device_id(id, false)?;
    unit.set_property(
        kAudioUnitProperty_StreamFormat,
        Scope::Input,
        Element::Output,
        Some(&stream_format(channels, SAMPLE_RATE).to_asbd()),
    )?;
    Ok(unit)
}

fn capture_pair(frame: &[f32], route: CaptureRoute) -> Stereo {
    [
        frame[route.physical_channel],
        if route.channels == 2 {
            frame[route.physical_channel + 1]
        } else {
            0.0
        },
    ]
}

fn set_pair(frame: &mut [f32], left: usize, pair: Stereo) {
    frame[left] = pair[0];
    frame[left + 1] = pair[1];
}

fn host_ns() -> u64 {
    unsafe { AudioConvertHostTimeToNanos(AudioGetCurrentHostTime()) }
}

// Commit a whole callback at once rather than publishing every frame separately.
struct StereoWriter {
    ready: Arc<AtomicBool>,
    clock: Clock,
    queue: rtrb::Producer<Stereo>,
    meter: Arc<Meter>,
}

impl StereoWriter {
    fn write(&mut self, frames: impl ExactSizeIterator<Item = Stereo>) {
        let count = frames.len();
        if !self.ready.load(Ordering::Acquire) || !self.meter.reader_ready.load(Relaxed) {
            self.meter.startup_input.fetch_add(count as u64, Relaxed);
            return;
        }
        let available = self.queue.slots().min(count);
        if let Ok(chunk) = self.queue.write_chunk_uninit(available) {
            chunk.fill_from_iter(frames);
        }
        if available < count {
            self.meter
                .dropped
                .fetch_add((count - available) as u64, Relaxed);
            if !self.meter.overflow_pending.swap(true, Ordering::Release) {
                self.meter.overflow(RING_FRAMES - available, host_ns());
            }
        }
    }
}

struct StereoReader {
    queue: Consumer<Stereo>,
    meter: Arc<Meter>,
    phase: f64,
    step: f64,
    started: bool,
    reserve: usize,
    primed: bool,
    clock: Clock,
    stable: usize,
}

fn stereo_pipe(name: String, rate: f64, health: &mut Health) -> (StereoWriter, StereoReader) {
    let (queue, consumer) = RingBuffer::new(RING_FRAMES);
    let reader = StereoReader::with_step(consumer, rate / SAMPLE_RATE);
    health.routes.push((name, rate, reader.meter.clone()));
    (
        StereoWriter {
            ready: health.ready.clone(),
            clock: Clock::default(),
            queue,
            meter: reader.meter.clone(),
        },
        reader,
    )
}

impl StereoReader {
    #[cfg(test)]
    fn new(queue: Consumer<Stereo>) -> Self {
        Self::with_step(queue, 1.0)
    }

    fn with_step(queue: Consumer<Stereo>, step: f64) -> Self {
        Self {
            queue,
            meter: Arc::default(),
            phase: 0.0,
            step,
            started: false,
            reserve: 0,
            primed: false,
            clock: Clock::default(),
            stable: 0,
        }
    }

    fn fill(&mut self, output: &mut [f32], channels: usize) {
        let frames = output.len() / channels;
        if !self.primed {
            self.meter.reader_ready.store(true, Relaxed);
        }
        // After a stalled consumer the ring contains old audio. Resume with fresh
        // samples rather than replaying the backlog into a live mic or output.
        if self.meter.overflow_pending.swap(false, Ordering::Acquire) {
            let stale = self.queue.slots();
            self.queue.read_chunk(stale).unwrap().commit_all();
            self.meter.dropped.fetch_add(stale as u64, Relaxed);
            self.phase = 0.0;
            self.stable = 0;
            self.started = false;
        }
        let available = self.queue.slots();
        // At 16 kHz one source block spans three output callbacks. Keep
        // another half block in reserve for clock drift between devices.
        let minimum = if self.step == 1.0 {
            2 * frames.max(512)
        } else if self.step == 16_000.0 / SAMPLE_RATE {
            768
        } else {
            512
        };
        let base = ((frames as f64 * self.step).ceil() as usize).max(minimum);
        let target = (base + self.reserve).min(RING_FRAMES);
        self.meter.queued.store(available, Relaxed);
        self.meter.target.store(target, Relaxed);
        // Keep partial blocks queued. Count a starvation episode only once.
        let drift = (available as f64 - target as f64) / target as f64;
        let rate = self.step * (1.0 + drift * 0.002).clamp(0.998, 1.002);
        let needed = (self.phase + frames.saturating_sub(1) as f64 * rate) as usize + 1;
        if (!self.started && available < target) || available < needed {
            output.fill(0.0);
            if self.started {
                self.meter.underrun(available, host_ns());
                self.reserve = (self.reserve + 512).min(1024);
                self.meter
                    .target
                    .store((base + self.reserve).min(RING_FRAMES), Relaxed);
                self.stable = 0;
                self.started = false;
                self.phase = 0.0;
            }
            if self.primed {
                self.meter.missing.fetch_add(frames as u64, Relaxed);
            } else {
                self.meter.startup_output.fetch_add(frames as u64, Relaxed);
            }
            return;
        }
        self.primed = true;
        self.started = true;
        // At equilibrium consume exactly one block, without popping a lookahead frame.
        let chunk = self.queue.read_chunk(available).unwrap();
        let (first, second) = chunk.as_slices();
        if rate == 1.0 && self.phase == 0.0 {
            for (dst, src) in output
                .chunks_exact_mut(channels)
                .zip(first.iter().chain(second))
            {
                dst.copy_from_slice(&src[..channels]);
            }
            self.phase = frames as f64;
        } else {
            let at = |i: usize| {
                if i < first.len() {
                    first[i]
                } else {
                    second[i - first.len()]
                }
            };
            for frame in output.chunks_exact_mut(channels) {
                let i = (self.phase as usize).min(available - 1);
                let a = at(i);
                let b = at((i + 1).min(available - 1));
                let fraction = (self.phase - i as f64) as f32;
                for ch in 0..channels {
                    frame[ch] = a[ch] + (b[ch] - a[ch]) * fraction;
                }
                self.phase += rate;
            }
        }
        let consumed = (self.phase as usize).min(available);
        chunk.commit(consumed);
        self.phase -= consumed as f64;
        if self.reserve > 0 {
            self.stable += frames;
            if self.stable >= 120 * SAMPLE_RATE as usize {
                self.reserve = self.reserve.saturating_sub(512);
                self.stable = 0;
            }
        }
    }
}

struct WatchedUnit {
    unit: AudioUnit,
    name: &'static str,
    callbacks: Arc<AtomicU64>,
    watch: Watch,
}

impl WatchedUnit {
    fn new(unit: AudioUnit, name: &'static str) -> Self {
        Self {
            unit,
            name,
            callbacks: Arc::default(),
            watch: Watch::new(),
        }
    }
}

/// A microphone outside the GoXLR, and the playback route it's played into.
#[derive(Debug, Clone, PartialEq)]
struct MicSource {
    device: InputDevice,
    route: usize,
}

fn mic_gain_bits(volume: u16) -> u32 {
    (f32::from(volume.min(200)) / 100.0).to_bits()
}

// Opens the microphone and queues its audio as stereo frames, read back at the GoXLR's rate.
fn mic_unit(mic: &MicSource, health: &mut Health) -> Result<(WatchedUnit, StereoReader)> {
    let channels = mic.device.channels;
    let mut unit = WatchedUnit::new(
        input_unit(mic.device.id, channels, mic.device.sample_rate)?,
        "External mic",
    );
    let rate = mic.device.sample_rate;
    let (mut producer, reader) = stereo_pipe("External mic".into(), rate, health);
    let callbacks = unit.callbacks.clone();
    unit.unit.set_input_callback(move |args: AudioArgs| {
        producer
            .clock
            .observe(&producer.meter.source, &args, rate, host_ns());
        producer.write(
            args.data
                .buffer
                .chunks_exact(channels)
                .take(args.num_frames)
                .map(|frame| {
                    let sample = if channels > 1 {
                        (frame[0] + frame[1]) * 0.5
                    } else {
                        frame[0]
                    };
                    [sample; 2]
                }),
        );
        callbacks.fetch_add(1, Relaxed);
        Ok(())
    })?;
    Ok((unit, reader))
}

struct Bridge {
    physical_uid: String,
    physical_id: AudioDeviceID,
    routes: u32,
    // The microphone being forwarded, `None` if none was asked for or it failed to open.
    mic: Option<MicSource>,
    units: Vec<WatchedUnit>,
    monitor: Monitor,
}

impl Bridge {
    // Only the bridge thread touches AudioUnits. Silence still advances the callback count.
    fn check_progress(&mut self, now: Instant) {
        let mut stalled = Vec::new();
        let mut attempts = 0;
        for stream in &mut self.units {
            let progress = stream.watch.check(stream.callbacks.load(Relaxed), now);
            if progress != Progress::Running {
                stalled.push(stream.name.to_owned());
            }
            if progress == Progress::Restart {
                attempts += 1;
                warn!("No callbacks from {}, restarting AudioUnit", stream.name);
                let _ = stream.unit.stop();
                if let Err(error) = stream.unit.start() {
                    warn!("Unable to restart {}: {error}", stream.name);
                }
            }
        }
        let mut health = self.monitor.lock().unwrap();
        health.stalled = stalled;
        health.restarts += attempts;
    }

    fn start(
        physical_uid: String,
        physical: AudioDeviceID,
        virtual_ids: VirtualIds,
        routes: u32,
        mic: Option<&MicSource>,
        mic_gain: Arc<AtomicU32>,
        monitor: Monitor,
    ) -> Result<Self> {
        let mut health = Health::default();
        let mut units = Vec::new();
        let mut capture_producers = Vec::with_capacity(CAPTURE_COUNT);
        let mut capture_units = Vec::with_capacity(CAPTURE_COUNT);
        for (index, (route, id)) in CAPTURE_ROUTES
            .into_iter()
            .zip(virtual_ids.captures)
            .enumerate()
        {
            if routes & (1 << index) == 0 {
                continue;
            }
            let name = route.name;
            let (producer, mut reader) =
                stereo_pipe(format!("In · {name}"), SAMPLE_RATE, &mut health);
            capture_producers.push((route, producer));
            let mut unit = WatchedUnit::new(output_unit(id, route.channels)?, name);
            let callbacks = unit.callbacks.clone();
            unit.unit.set_render_callback(move |args: AudioArgs| {
                reader
                    .clock
                    .observe(&reader.meter.sink, &args, SAMPLE_RATE, host_ns());
                reader.fill(args.data.buffer, route.channels);
                callbacks.fetch_add(1, Relaxed);
                Ok(())
            })?;
            capture_units.push(unit);
        }

        if !capture_producers.is_empty() {
            let mut physical_input = WatchedUnit::new(
                input_unit(physical, INPUT_CHANNELS, SAMPLE_RATE)?,
                "USB input",
            );
            let callbacks = physical_input.callbacks.clone();
            physical_input
                .unit
                .set_input_callback(move |args: AudioArgs| {
                    let now = host_ns();
                    for (route, producer) in &mut capture_producers {
                        producer
                            .clock
                            .observe(&producer.meter.source, &args, SAMPLE_RATE, now);
                        producer.write(
                            args.data
                                .buffer
                                .chunks_exact(INPUT_CHANNELS)
                                .take(args.num_frames)
                                .map(|frame| capture_pair(frame, *route)),
                        );
                    }
                    callbacks.fetch_add(1, Relaxed);
                    Ok(())
                })?;
            units.push(physical_input);
            units.extend(capture_units);
        }

        let mut playback_readers = Vec::with_capacity(PLAYBACK_COUNT);

        for (index, id) in virtual_ids.playbacks.into_iter().enumerate() {
            if routes & (1 << (CAPTURE_COUNT + index)) == 0 {
                continue;
            }
            let name = PLAYBACK_NAMES[index];
            let (mut producer, reader) =
                stereo_pipe(format!("Out · {name}"), SAMPLE_RATE, &mut health);
            let mut unit = WatchedUnit::new(input_unit(id, 2, SAMPLE_RATE)?, name);
            let callbacks = unit.callbacks.clone();
            unit.unit.set_input_callback(move |args: AudioArgs| {
                producer
                    .clock
                    .observe(&producer.meter.source, &args, SAMPLE_RATE, host_ns());
                producer.write(
                    args.data
                        .buffer
                        .chunks_exact(2)
                        .take(args.num_frames)
                        .map(|frame| [frame[0], frame[1]]),
                );
                callbacks.fetch_add(1, Relaxed);
                Ok(())
            })?;
            playback_readers.push((index, reader));
            units.push(unit);
        }

        let route_count = health.routes.len();
        let (mic_unit, mut mic_reader, mic) = match mic.map(|mic| (mic, mic_unit(mic, &mut health)))
        {
            Some((mic, Ok((unit, reader)))) => (Some(unit), Some(reader), Some(mic.clone())),
            Some((mic, Err(error))) => {
                health.routes.truncate(route_count);
                warn!("Unable to forward {}: {error}", mic.device.name);
                (None, None, None)
            }
            None => (None, None, None),
        };
        let mic_left = mic
            .as_ref()
            .map_or(0, |mic| PLAYBACK_ROUTES[mic.route].physical_channel);

        if !playback_readers.is_empty() || mic_reader.is_some() {
            let mut physical_output =
                WatchedUnit::new(output_unit(physical, OUTPUT_CHANNELS)?, "USB output");
            let callbacks = physical_output.callbacks.clone();
            // One reusable stereo block, including for 192 kHz microphones (4:1).
            const BLOCK: usize = 1024;
            let mut block = Box::new([0.0f32; BLOCK * 2]);
            physical_output
                .unit
                .set_render_callback(move |args: AudioArgs| {
                    let now = host_ns();
                    for reader in playback_readers
                        .iter_mut()
                        .map(|(_, reader)| reader)
                        .chain(mic_reader.iter_mut())
                    {
                        reader
                            .clock
                            .observe(&reader.meter.sink, &args, SAMPLE_RATE, now);
                    }
                    args.data.buffer.fill(0.0);
                    // Process arbitrary callback sizes without allocating on the audio thread.
                    for chunk in args.data.buffer.chunks_mut(BLOCK * OUTPUT_CHANNELS) {
                        let frames = chunk.len() / OUTPUT_CHANNELS;
                        for (route_index, reader) in &mut playback_readers {
                            reader.fill(&mut block[..frames * 2], 2);
                            let left = PLAYBACK_ROUTES[*route_index].physical_channel;
                            for (frame, pair) in chunk
                                .chunks_exact_mut(OUTPUT_CHANNELS)
                                .zip(block.chunks_exact(2))
                            {
                                set_pair(frame, left, [pair[0], pair[1]]);
                            }
                        }
                        if let Some(reader) = &mut mic_reader {
                            reader.fill(&mut block[..frames * 2], 2);
                            let gain = f32::from_bits(mic_gain.load(Ordering::Relaxed));
                            for (index, frame) in
                                chunk.chunks_exact_mut(OUTPUT_CHANNELS).enumerate()
                            {
                                frame[mic_left] += block[index * 2] * gain;
                                frame[mic_left + 1] += block[index * 2 + 1] * gain;
                            }
                        }
                    }
                    callbacks.fetch_add(1, Relaxed);
                    Ok(())
                })?;
            units.push(physical_output);
        }
        let mut bridge = Self {
            physical_uid,
            physical_id: physical,
            routes,
            mic,
            units: Vec::with_capacity(units.len() + 1),
            monitor,
        };
        for mut unit in units {
            unit.unit.start()?;
            bridge.units.push(unit);
        }

        // Like opening it, starting the microphone may fail (e.g. right after the device was
        // re-plugged). Keep the GoXLR's own audio running; with `mic: None` the loop marks the
        // forward as failed and retries it once the device or the settings change.
        if let Some(mut unit) = mic_unit {
            match unit.unit.start() {
                Ok(()) => bridge.units.push(unit),
                Err(error) => {
                    health.routes.truncate(route_count);
                    if let Some(mic) = bridge.mic.take() {
                        warn!("Unable to start forwarding {}: {error}", mic.device.name);
                    }
                }
            }
        }
        // All required units and the optional mic have completed their start attempts.
        health.ready.store(true, Ordering::Release);
        *bridge.monitor.lock().unwrap() = health;
        Ok(bridge)
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        *self.monitor.lock().unwrap() = Health::default();
        for unit in self.units.iter_mut().rev() {
            let _ = unit.unit.stop();
        }
    }
}

fn route_ids<const N: usize>(
    uids: impl IntoIterator<Item = &'static str>,
) -> Result<Option<[AudioDeviceID; N]>> {
    let mut ids = Vec::with_capacity(N);
    for uid in uids {
        let Some(id) = get_device_id_for_uid(uid)? else {
            return Ok(None);
        };
        ids.push(id);
    }
    Ok(Some(
        ids.try_into()
            .expect("route table length must match device count"),
    ))
}

fn virtual_ids() -> Result<Option<VirtualIds>> {
    let Some(captures) = route_ids(CAPTURE_ROUTES.map(|route| route.bridge_uid))? else {
        return Ok(None);
    };
    let Some(playbacks) = route_ids(PLAYBACK_ROUTES.map(|route| route.bridge_uid))? else {
        return Ok(None);
    };
    Ok(Some(VirtualIds {
        captures,
        playbacks,
    }))
}

fn report_error(last_error: &mut Option<String>, message: String) {
    if last_error.as_deref() != Some(&message) {
        warn!("GoXLR virtual audio bridge unavailable: {message}");
        *last_error = Some(message);
    }
}

pub async fn run(
    settings: SettingsHandle,
    app_audio: AppAudioHandle,
    mut stop: Shutdown,
) -> Result<()> {
    // CoreAudio HAL calls can block for seconds while coreaudiod is busy, so the bridge
    // lives on its own thread rather than stalling a tokio worker.
    let handle = Handle::current();
    let (signal_tx, signal_rx) = std_mpsc::channel();
    let (done_tx, done_rx) = oneshot::channel();
    app_audio.set_bridge(Some(signal_tx.clone()));
    let bridge_apps = app_audio.clone();
    let watch_tx = signal_tx.clone();
    thread::Builder::new()
        .name("goxlr-audio-bridge".into())
        .spawn(move || {
            // Without the watch, new apps still get their rules on the next tick.
            let _watch = ProcessWatch::new(watch_tx)
                .map_err(|error| warn!("{error}"))
                .ok();
            bridge_loop(&handle, &settings, &bridge_apps, &signal_rx);
            let _ = done_tx.send(());
        })?;

    stop.recv().await;
    app_audio.set_bridge(None);
    let _ = signal_tx.send(BridgeSignal::Stop);

    // Wait (bounded, in case the HAL is wedged) for the thread to stop the AudioUnits.
    if time::timeout(Duration::from_secs(5), done_rx)
        .await
        .is_err()
    {
        warn!("GoXLR virtual audio bridge did not stop within 5s");
    }
    Ok(())
}

// Publishes the app list for the tray and pushes the per-app rules to the plug-in when they
// differ from what it was last given.
fn sync_app_rules(
    handle: &Handle,
    settings: &SettingsHandle,
    app_audio: &AppAudioHandle,
    apps: &[AudioApp],
    routes: u32,
    applied: &mut Option<String>,
    taps: &mut TapManager,
    bridge_running: bool,
) -> Result<()> {
    let rules = handle.block_on(settings.get_macos_app_rules());
    let tap_pids = taps.sync(apps, &rules, routes, bridge_running);
    let value = rules_string_with_taps(apps, &rules, &tap_pids.active, &tap_pids.failed);
    // Keep the names of apps with rules, so the UI can list them while they aren't running.
    // Rules without a name yet (e.g. saved before names were kept) take the installed app's.
    let known = handle.block_on(settings.get_macos_app_names());
    let installed: Vec<(String, String)> = rules
        .keys()
        .filter(|id| !known.contains_key(*id) && !apps.iter().any(|app| &app.bundle_id == *id))
        .filter_map(|id| installed_app_name(id).map(|name| (id.clone(), name)))
        .collect();
    let seen = apps
        .iter()
        .map(|app| (app.bundle_id.as_str(), app.name.as_str()))
        .chain(
            installed
                .iter()
                .map(|(id, name)| (id.as_str(), name.as_str())),
        );
    if handle.block_on(settings.remember_macos_app_names(seen)) {
        handle.block_on(settings.save());
    }
    app_audio.publish(AppAudioSnapshot {
        apps: apps.to_vec(),
        rules,
        names: handle.block_on(settings.get_macos_app_names()),
        hidden: handle.block_on(settings.get_macos_hidden_apps()),
        routes,
        mixers: running_mixers(),
    });
    // Compare with what the plug-in actually holds, a restarted coreaudiod reloads it empty.
    if applied.as_deref() != Some(value.as_str())
        || get_virtual_audio_app_rules().ok().as_deref() != Some(value.as_str())
    {
        *applied = None;
        set_virtual_audio_app_rules(&value)?;
        debug!("Applied per-app audio rules: {value:?}");
        *applied = Some(value);
    }
    Ok(())
}

// Waits out a burst of signals after an AppsChanged. Everything but a stop is covered by the
// listing and rule sync that follow; returns false if a stop arrived.
fn debounce_apps_changed(signals: &std_mpsc::Receiver<BridgeSignal>) -> bool {
    let deadline = Instant::now() + APPS_CHANGED_DEBOUNCE;
    loop {
        match signals.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(BridgeSignal::Stop) | Err(RecvTimeoutError::Disconnected) => return false,
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => return true,
        }
    }
}

// Lists the inputs for the tray and status, applies the forward's volume, and returns the
// microphone to forward if its device is connected.
fn resolve_mic(
    handle: &Handle,
    settings: &SettingsHandle,
    app_audio: &AppAudioHandle,
    mic_gain: &AtomicU32,
) -> Option<MicSource> {
    let forward = handle.block_on(settings.get_macos_mic_forward());
    if let Some(forward) = &forward {
        mic_gain.store(mic_gain_bits(forward.volume), Ordering::Relaxed);
    }
    let inputs = list_input_devices()
        .map_err(|error| debug!("Unable to list input devices: {error}"))
        .unwrap_or_default();
    app_audio.publish_mic(MicState {
        inputs: inputs
            .iter()
            .map(|device| MacosInputDevice {
                uid: device.uid.clone(),
                name: device.name.clone(),
            })
            .collect(),
        forward: forward.clone(),
    });
    let MacosMicForward { uid, route, .. } = forward?;
    if route >= PLAYBACK_COUNT {
        return None;
    }
    let device = inputs.into_iter().find(|device| device.uid == uid)?;
    Some(MicSource { device, route })
}

fn bridge_loop(
    handle: &Handle,
    settings: &SettingsHandle,
    app_audio: &AppAudioHandle,
    signals: &std_mpsc::Receiver<BridgeSignal>,
) {
    let mut ids: Option<VirtualIds> = None;
    let mut active: Option<Bridge> = None;
    let mut last_error: Option<String> = None;
    // Only push the route mask and per-app rules to the plug-in when they change, or when
    // reading them back shows the plug-in lost them: a restarted coreaudiod can hand out the
    // same object ids with the plug-in back at its defaults.
    let mut applied_routes: Option<u32> = None;
    let mut applied_app_rules: Option<String> = None;
    let mut taps = TapManager::default();
    // Read by the output callback, so volume changes apply without restarting the bridge.
    let mic_gain = Arc::new(AtomicU32::new(mic_gain_bits(100)));
    // A microphone that failed to open isn't retried until its device or settings change.
    let mut mic_failed: Option<MicSource> = None;
    let mut apps: Vec<AudioApp> = Vec::new();
    let mut last_played = HashMap::new();
    // Each start attempt creates and starts up to 19 AudioUnits, so back off while the
    // physical device keeps refusing to start (e.g. right after it was plugged back in).
    let mut failures = 0u32;
    let mut retry_at: Option<Instant> = None;
    let mut next_tick = Instant::now();
    let mut next_levels = Instant::now();
    let mut metering = false;
    // Tick every 2 seconds until a stop is sent (or the sender goes away), and read the app
    // levels in between while a client wants them.
    loop {
        let now = Instant::now();
        let mut wait = next_tick.saturating_duration_since(now);
        if app_audio.levels_wanted() {
            wait = wait.min(next_levels.saturating_duration_since(now));
        }
        match signals.recv_timeout(wait) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(BridgeSignal::Levels) => {}
            Ok(signal @ (BridgeSignal::Refresh | BridgeSignal::AppsChanged)) => {
                // A rule changed in the tray (apply it to the apps we already know about), or
                // an app started or stopped using audio (list them again first).
                if matches!(signal, BridgeSignal::AppsChanged) {
                    if !debounce_apps_changed(signals) {
                        break;
                    }
                    match list_audio_apps() {
                        Ok(list) => {
                            apps = list;
                            mark_recent(&mut apps, &mut last_played);
                        }
                        Err(error) => debug!("Unable to list audio apps: {error}"),
                    }
                }
                if let Some(forward) = handle.block_on(settings.get_macos_mic_forward()) {
                    mic_gain.store(mic_gain_bits(forward.volume), Ordering::Relaxed);
                }
                if let Some(routes) = applied_routes
                    && let Err(error) = sync_app_rules(
                        handle,
                        settings,
                        app_audio,
                        &apps,
                        routes,
                        &mut applied_app_rules,
                        &mut taps,
                        active.is_some(),
                    )
                {
                    report_error(&mut last_error, error.to_string());
                }
            }
            Ok(BridgeSignal::Stop) | Err(RecvTimeoutError::Disconnected) => break,
        }
        let wanted = app_audio.levels_wanted();
        if metering && !wanted {
            taps.stop_metering();
        }
        metering = wanted;
        if wanted && Instant::now() >= next_levels {
            next_levels = Instant::now() + LEVEL_INTERVAL;
            // Without the plug-in there's nothing to read.
            if ids.is_some()
                && let Err(error) = app_audio.sample_levels(&apps, taps.take_levels())
            {
                debug!("Unable to read app levels: {error}");
            }
        }
        if Instant::now() < next_tick {
            continue;
        }
        next_tick = Instant::now() + TICK;

        let current_ids = match virtual_ids() {
            Ok(ids) => ids,
            Err(error) => {
                active = None;
                taps.clear();
                applied_routes = None;
                report_error(&mut last_error, error.to_string());
                continue;
            }
        };
        if current_ids != ids {
            active = None;
            taps.clear();
            applied_routes = None;
            ids = current_ids;
        }
        let Some(ids) = ids else {
            apps.clear();
            app_audio.publish(AppAudioSnapshot::default());
            continue;
        };
        let routes = handle.block_on(settings.get_macos_virtual_audio_routes());
        if applied_routes != Some(routes) || get_virtual_audio_routes().ok() != Some(routes) {
            if let Err(error) = set_virtual_audio_routes(routes) {
                active = None;
                taps.clear();
                applied_routes = None;
                report_error(&mut last_error, error.to_string());
                continue;
            }
            applied_routes = Some(routes);
            applied_app_rules = None;
        }

        match list_audio_apps() {
            Ok(list) => {
                apps = list;
                mark_recent(&mut apps, &mut last_played);
            }
            Err(error) => debug!("Unable to list audio apps: {error}"),
        }
        if let Err(error) = sync_app_rules(
            handle,
            settings,
            app_audio,
            &apps,
            routes,
            &mut applied_app_rules,
            &mut taps,
            active.is_some(),
        ) {
            report_error(&mut last_error, error.to_string());
        }
        let mic = resolve_mic(handle, settings, app_audio, &mic_gain);
        if mic_failed != mic {
            mic_failed = None;
        }
        let mic = mic.filter(|_| mic_failed.is_none());
        if active
            .as_ref()
            .is_some_and(|bridge| bridge.routes != routes || bridge.mic != mic)
        {
            active = None;
            taps.clear();
        }
        if routes == 0 {
            active = None;
            taps.clear();
            continue;
        }

        let devices = match get_goxlr_devices() {
            Ok(devices) => devices,
            Err(error) => {
                active = None;
                taps.clear();
                report_error(&mut last_error, error.to_string());
                continue;
            }
        };
        let full_devices: Vec<_> = devices
            .into_iter()
            .filter(|device| device.product_id == PID_GOXLR_FULL)
            .collect();
        if full_devices.len() != 1 {
            active = None;
            taps.clear();
            failures = 0;
            retry_at = None;
            if full_devices.len() > 1 {
                report_error(&mut last_error, "multiple GoXLR Full devices found".into());
            }
            continue;
        }
        let physical_uid = &full_devices[0].uid;
        let physical_id = match get_device_id_for_uid(physical_uid) {
            Ok(id) => id,
            Err(error) => {
                active = None;
                taps.clear();
                report_error(&mut last_error, error.to_string());
                continue;
            }
        };
        if active.as_ref().is_some_and(|bridge| {
            bridge.physical_uid != *physical_uid || Some(bridge.physical_id) != physical_id
        }) {
            active = None;
            taps.clear();
        }
        if let Some(bridge) = active.as_mut() {
            bridge.check_progress(Instant::now());
        } else {
            let Some(physical_id) = physical_id else {
                continue;
            };
            if retry_at.is_some_and(|at| Instant::now() < at) {
                continue;
            }
            match Bridge::start(
                physical_uid.clone(),
                physical_id,
                ids,
                routes,
                mic.as_ref(),
                mic_gain.clone(),
                app_audio.health.clone(),
            ) {
                Ok(bridge) => {
                    info!("GoXLR virtual audio bridge started");
                    if let Some(mic) = &bridge.mic {
                        info!(
                            "Forwarding {} into the GoXLR {} channel",
                            mic.device.name, PLAYBACK_NAMES[mic.route]
                        );
                    } else if mic.is_some() {
                        mic_failed = mic;
                    }
                    active = Some(bridge);
                    last_error = None;
                    failures = 0;
                    retry_at = None;
                    if let Err(error) = sync_app_rules(
                        handle,
                        settings,
                        app_audio,
                        &apps,
                        routes,
                        &mut applied_app_rules,
                        &mut taps,
                        true,
                    ) {
                        report_error(&mut last_error, error.to_string());
                    }
                }
                Err(error) => {
                    report_error(&mut last_error, error.to_string());
                    failures += 1;
                    let delay = MAX_RETRY_DELAY.min(Duration::from_secs(2 << failures.min(5)));
                    debug!(
                        "Retrying GoXLR virtual audio bridge in {}s",
                        delay.as_secs()
                    );
                    retry_at = Some(Instant::now() + delay);
                }
            }
        }
    }
    drop(active);
}

#[cfg(test)]
mod tests {
    use super::{
        BridgeSignal, CAPTURE_ROUTES, PLAYBACK_ROUTES, StereoReader, capture_pair,
        debounce_apps_changed, mic_gain_bits, set_pair,
    };
    use rtrb::RingBuffer;
    use std::sync::mpsc;

    #[test]
    fn debounces_app_changes_but_not_stops() {
        let (sender, signals) = mpsc::channel();
        for _ in 0..3 {
            sender.send(BridgeSignal::AppsChanged).unwrap();
        }
        sender.send(BridgeSignal::Refresh).unwrap();
        assert!(debounce_apps_changed(&signals));
        assert!(signals.try_recv().is_err());

        sender.send(BridgeSignal::AppsChanged).unwrap();
        sender.send(BridgeSignal::Stop).unwrap();
        sender.send(BridgeSignal::AppsChanged).unwrap();
        assert!(!debounce_apps_changed(&signals));

        drop(sender);
        assert!(!debounce_apps_changed(&signals));
    }

    #[test]
    fn routes_every_physical_channel_once() {
        let input: Vec<f32> = (0..23).map(|value| value as f32).collect();
        for (index, route) in CAPTURE_ROUTES.iter().copied().enumerate() {
            assert_eq!(route.physical_channel, index * 2);
            assert_eq!(
                capture_pair(&input, route),
                [
                    (index * 2) as f32,
                    if index == 11 {
                        0.0
                    } else {
                        (index * 2 + 1) as f32
                    },
                ]
            );
        }
        assert_eq!(
            CAPTURE_ROUTES[1].bridge_uid,
            "GoXLRVirtual::Microphone::Bridge"
        );
        assert_eq!(CAPTURE_ROUTES[11].channels, 1);

        let mut output = [0.0; 10];
        for (index, route) in PLAYBACK_ROUTES.iter().enumerate() {
            assert_eq!(route.physical_channel, index * 2);
            set_pair(
                &mut output,
                route.physical_channel,
                [(index * 2) as f32, (index * 2 + 1) as f32],
            );
        }
        assert_eq!(output, [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0]);
        assert_eq!(PLAYBACK_ROUTES[2].bridge_uid, "GoXLRVirtual::Chat::Bridge");
        assert_eq!(PLAYBACK_ROUTES[3].bridge_uid, "GoXLRVirtual::Music::Bridge");
    }

    #[test]
    fn stereo_reader_waits_for_audio_and_keeps_channels_together() {
        let (mut producer, consumer) = RingBuffer::new(2048);
        let mut reader = StereoReader::new(consumer);
        let mut output = [1.0; 128];
        reader.fill(&mut output, 2);
        assert!(output.iter().all(|sample| *sample == 0.0));

        for frame in 0..1024 {
            producer.push([frame as f32, -(frame as f32)]).unwrap();
        }
        reader.fill(&mut output, 2);
        for (index, frame) in output.chunks_exact(2).enumerate() {
            assert!((frame[0] - index as f32).abs() < 0.1);
            assert!((frame[1] + index as f32).abs() < 0.1);
        }
    }

    #[test]
    fn dry_mic_reader_writes_one_channel() {
        let (mut producer, consumer) = RingBuffer::new(2048);
        let mut reader = StereoReader::new(consumer);
        for frame in 0..1024 {
            producer.push([frame as f32, 999.0]).unwrap();
        }
        let mut output = [0.0; 64];
        reader.fill(&mut output, 1);
        for (index, sample) in output.iter().enumerate() {
            assert!((*sample - index as f32).abs() < 0.1);
        }
    }

    #[test]
    fn stereo_reader_upsamples_a_slower_source() {
        // A 16 kHz headset read at 48 kHz: three output frames per input frame.
        let (mut producer, consumer) = RingBuffer::new(2048);
        let mut reader = StereoReader::with_step(consumer, 16_000.0 / 48_000.0);
        for frame in 0..767 {
            producer.push([frame as f32; 2]).unwrap();
        }
        let mut output = [1.0; 96];
        reader.fill(&mut output, 2);
        assert_eq!(output, [0.0; 96]);
        producer.push([767.0; 2]).unwrap();
        reader.fill(&mut output, 2);
        for (index, frame) in output.chunks_exact(2).enumerate() {
            assert!(
                (frame[0] - index as f32 / 3.0).abs() < 0.05,
                "{index}: {frame:?}"
            );
            assert_eq!(frame[0], frame[1]);
        }
    }

    #[test]
    fn mic_gain_is_linear_and_capped() {
        assert_eq!(f32::from_bits(mic_gain_bits(100)), 1.0);
        assert_eq!(f32::from_bits(mic_gain_bits(50)), 0.5);
        assert_eq!(f32::from_bits(mic_gain_bits(500)), 2.0);
    }

    fn ready_pipe() -> (super::StereoWriter, StereoReader) {
        let mut health = super::Health::default();
        let (writer, mut reader) = super::stereo_pipe("Test".into(), 48000.0, &mut health);
        health.ready.store(true, super::Relaxed);
        reader.fill(&mut [0.0; 512], 1);
        (writer, reader)
    }

    #[test]
    fn startup_waits_for_units_and_consumer_without_filling_the_ring() {
        let mut health = super::Health::default();
        let (mut writer, mut reader) = super::stereo_pipe("Test".into(), 48000.0, &mut health);
        let mut out = [1.0; 512];
        for _ in 0..13 {
            writer.write(std::iter::repeat_n([9.0; 2], 512));
        }
        health.ready.store(true, super::Relaxed);
        writer.write(std::iter::repeat_n([9.0; 2], 512));
        reader.fill(&mut out, 1);
        assert_eq!(reader.queue.slots(), 0);
        assert_eq!(reader.meter.startup_input.load(super::Relaxed), 14 * 512);
        writer.write(std::iter::repeat_n([1.0; 2], 512));
        reader.fill(&mut out, 1);
        assert_eq!(out, [0.0; 512]);
        writer.write(std::iter::repeat_n([2.0; 2], 512));
        reader.fill(&mut out, 1);
        assert_eq!(out, [1.0; 512]);
        assert_eq!(reader.meter.startup_output.load(super::Relaxed), 1024);
        assert_eq!(reader.meter.missing.load(super::Relaxed), 0);
        assert_eq!(reader.meter.dropped.load(super::Relaxed), 0);
    }

    #[test]
    fn exact_blocks_survive_wraparound_without_gaps_or_resets() {
        for size in [512, 1024] {
            let (mut writer, mut reader) = ready_pipe();
            let mut out = vec![0.0; size * 2];
            let mut sent = 0;
            for block in 0..100 {
                let end = (block + 2) * size;
                writer.write((sent..end).map(|i| [i as f32, -(i as f32)]));
                sent = end;
                reader.fill(&mut out, 2);
                for (i, pair) in out.chunks_exact(2).enumerate() {
                    let x = (block * size + i) as f32;
                    assert_eq!(pair, [x, -x]);
                }
                assert!(reader.started);
            }
            assert_eq!(reader.meter.underruns.load(super::Relaxed), 0);
        }
    }

    #[test]
    fn reserve_covers_a_late_block_without_silence() {
        let (mut writer, mut reader) = ready_pipe();
        let mut out = [0.0; 512];
        for count in [1024, 0, 1024, 512] {
            writer.write(std::iter::repeat_n([1.0; 2], count));
            reader.fill(&mut out, 1);
            assert_eq!(out, [1.0; 512]);
        }
        assert_eq!(reader.meter.underruns.load(super::Relaxed), 0);
    }

    #[test]
    fn first_underrun_adds_a_block_until_two_stable_minutes() {
        let (mut writer, mut reader) = ready_pipe();
        let mut out = [0.0; 512];
        writer.write(std::iter::repeat_n([1.0; 2], 1024));
        reader.fill(&mut out, 1);
        reader.fill(&mut out, 1);
        reader.fill(&mut out, 1);
        assert_eq!(reader.reserve, 512);
        writer.write(std::iter::repeat_n([2.0; 2], 1024));
        reader.fill(&mut out, 1);
        assert_eq!(out, [0.0; 512]);
        assert_eq!(reader.meter.underruns.load(super::Relaxed), 1);
        assert_eq!(reader.meter.missing.load(super::Relaxed), 1024);
        // The slow drift correction left one source frame in the partial block.
        assert_eq!(reader.queue.slots(), 1025);
        let blocks = 120 * 48000 / 512;
        for block in 1..=blocks {
            writer.write(std::iter::repeat_n([2.0; 2], 512));
            reader.fill(&mut out, 1);
            assert_eq!(out[0], if block == 1 { 1.0 } else { 2.0 });
            assert!(out[1..].iter().all(|&x| x == 2.0));
            assert_eq!(reader.reserve, if block < blocks { 512 } else { 0 });
        }
    }

    #[test]
    fn stalled_consumer_skips_stale_audio_after_overflow() {
        let (mut writer, mut reader) = ready_pipe();
        let mut out = [0.0; 512];
        let count = super::RING_FRAMES + 32;
        writer.write(std::iter::repeat_n([1.0; 2], count));
        reader.fill(&mut out, 1);
        assert_eq!(out, [0.0; 512]);
        assert_eq!(reader.meter.dropped.load(super::Relaxed), count as u64);
        writer.write(std::iter::repeat_n([2.0; 2], 1024));
        reader.fill(&mut out, 1);
        assert_eq!(out, [2.0; 512]);
    }
}
