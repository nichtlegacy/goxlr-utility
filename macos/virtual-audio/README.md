# Local macOS virtual audio build

The GoXLR Full exposes five stereo playback pairs and 23 capture channels through
17 selectable 48 kHz macOS devices. Microphone, System, Game, Chat, and Music
are visible by default; the other routes can be shown in Utility settings.
Dry Mic is mono. The channel map is in
`docs/plans/2026-09-23-macos-full-audio-design.md`.

The audio path needs both the HAL plug-in and the daemon bridge. The daemon runs
from a separate `GoXLR Audio Bridge.app` inside the Utility app so macOS treats
its microphone permission separately and opening `GoXLR Utility.app` still
opens the UI. The helper bundle includes `NSMicrophoneUsageDescription`.

## Audio Health

Open **Audio Health** from the macOS menu bar. The submenu refreshes once per
second while open. Each enabled route shows the queue depth before the last
render, its target in source frames, and the corresponding queued time at the
source sample rate. This measures the bridge queue only. It excludes USB,
driver and application latency.

For the standard 512-frame GoXLR callback at 48 kHz, the bridge waits for
1,024 frames before the first render. This leaves one block in reserve and
adds about 10.7 ms compared with the old single-block target. Larger 48 kHz
render blocks use a two-block target within the 4,096-frame ring. A resampled
16 kHz microphone such as Astro A50 Voice targets at least 768 source frames
(48 ms). Other resampled inputs retain their 512-source-frame minimum.

The first underrun adds 512 source frames to that route's target, up to 1,024
extra. Each 120 seconds of stable rendered audio removes one step. The target
never falls below the route's base. While refilling, the reader retains partial
blocks and sends silence.

Open a channel in **Audio Health** to examine its counters. They reset when
the bridge is rebuilt, including after a route change.

- **Startup** separates source frames skipped until all units have completed
  their start attempts and the route's reader has run, and output frames
  silenced during initial buffering.
- **Underruns** count starvation episodes after the first successful render.
  The menu shows the last minute, last hour (one-second buckets), and total.
  **Missing** counts silent output frames during runtime refills.
- **Dropped** counts rejected source frames and stale frames flushed after an
  overflow. Each event type shows its last local time, queue depth before the
  failed read or write, and input/output callback delay. Delay estimates use
  the excess over the preceding block's nominal duration or the overdue time
  of an outstanding callback. They are not measurements of audible latency.
- **Source vs output clock** compares sample and host timestamp deltas over
  ten-second windows, normalized by each endpoint's nominal rate. Positive
  ppm means the source runs faster. Missing or discontinuous timestamps reset
  the measurement. The estimate is diagnostic only.

The bridge checks callback progress every two seconds. If a unit stays stuck
for four seconds after the first unchanged check, the bridge tries to stop and
start that unit. Retry delays grow from 8 to 60 seconds. Silence alone does
not trigger recovery. The menu shows stalled units and restart attempts.
The watchdog cannot recover a blocked CoreAudio call on the control thread.

Inactive input or output directions no longer require a physical stream.
Forwarding an external mic still requires an output. App taps stay connected
across pauses, but only calculate peaks while a client requests levels and
for the two-second grace period afterwards.

## Sampler pads

In Utility settings, enable **Sample** for playback and **Sampler Capture**
for recording. CoreAudio lists them as `GoXLR Sample` and `GoXLR Sampler Capture`.
**Sample Capture** uses channels 17–18. The recorder needs the sampler mix
on channels 5–6. The legacy `Sample` and `Sampler` aggregate
devices still work. If a named device is unavailable when opening a stream,
the sampler will not switch to the default microphone or speakers.

### Sampler Recorder in Audio Health

**Sampler Capture** measures the bridge feeding the virtual device. **Sampler
Recorder** measures the separate input stream reading that device, even when
no pad is recording. The recorder uses the device default instead of requesting
960 frames (20 ms at 48 kHz). Check **Last block** for the actual callback size.

The callback copies complete blocks into a two-second lock-free ring. Only the
worker waits for data, checking again after 5 ms when empty. The pad pre-roll
is separate. Recorder counters cover all input streams since daemon launch,
including streams reopened after a stream error or device change. On macOS,
silence leaves the input open even when the pads are idle for 15 minutes.

- **Timestamp gaps** count forward jumps exceeding 1.5 times the previous
  block duration within one stream. These indicate possible skipped cycles.
- **Dropped frames** count whole blocks rejected by the recorder ring, in
  frames. A gap upstream can occur with zero drops here.
- **Max callback delay** is the largest excess of the interval between callback
  arrivals over the previous block duration. It does not measure processing time.
- **Stream errors** count CPAL error callbacks. The worker reports stream
  failure outside the audio callback and retries opening the device.

## Build

Clone the `macos-ui-stability` branch of
[`nichtlegacy/goxlr-utility-ui-wrapper-app`](https://github.com/nichtlegacy/goxlr-utility-ui-wrapper-app/tree/macos-ui-stability)
alongside this repository, then run:

```sh
./ci/build-macos-local ../goxlr-utility-ui-wrapper-app /tmp/goxlr-local-build
```

The optional third argument is a local code-signing identity. Without it, the
script uses an ad-hoc signature. A stable signing identity is preferable for
microphone permission across rebuilds. The script builds the Rust utility and
UI wrapper, builds and tests the CMake driver, then verifies both signed bundles.
It writes `GoXLR Utility.app` and `GoXLRVirtual.driver` to the output directory.
The daemon serves the checked-in `daemon/web-content` UI; rebuild that directory
from the separate `goxlr-ui` repository when changing the UI source.

## Verify driver changes

Before installing a driver change, run the CMake tests for overlapping capture
reads and short playback streams on the candidate build. Use the
[audio measurement guide](tools/README.md) to record a live baseline with one and
two capture clients and with a short sound on an idle playback route. Repeat the
measurements after installation with the same routes and signal.

The [2026-11-22 incident note](incidents/2026-11-22-dry-mic.md) records the Dry Mic
failure, the update race, and the checks for silent macOS alerts.

For timing investigations, check the CoreAudio log from **before** running
`collect-diagnostics.sh`. Its stack sampling can delay audio callbacks and
produce a burst of `ClientTimeoutStart` and `Overload` events. Compare timestamps
with the sampling window before attributing these events to normal playback.

## Local installation

Back up any existing app, HAL driver, and GoXLR LaunchAgent before replacing
them. Stop the running GoXLR LaunchAgent, install the built app in
`/Applications` and the driver in `/Library/Audio/Plug-Ins/HAL`, and restart
`coreaudiod`. Install `ci/macos/audio-bridge.launchagent.plist` as
`~/Library/LaunchAgents/com.github.goxlr-on-linux.goxlr-utility.plist`, then
bootstrap it in the user's GUI launchd domain. Grant **GoXLR Audio Bridge**
microphone access when macOS asks. The targeted `install-local.sh` and
`uninstall-local.sh` scripts remain available for first-time driver-only tests;
`install-local.sh` intentionally refuses to replace an existing driver.

Run driver-only updates of an existing installation from the logged-in user's
terminal.

```sh
./macos/virtual-audio/update-local.sh /tmp/goxlr-local-build/GoXLRVirtual.driver
```

The script requests sudo for the driver swap and CoreAudio restart. It saves the
previous driver under `/Library/Audio/Plug-Ins/GoXLRVirtual-backups` and waits for
the LaunchAgent to finish unloading before starting it again in the GUI domain.
Re-running it with the same signed driver starts the agent if needed.

Moving an app from another output to a GoXLR playback device uses a CoreAudio
process tap. Grant **System Audio Recording** access to GoXLR Audio Bridge when
macOS asks. Each helper process is routed independently. A process already on
its selected GoXLR device uses the driver's volume rule without a tap. If tap
creation fails, the process stays on its original output.

A missing process or a different bundle ID for the same PID and CoreAudio
object starts a shared three-second grace period. The tap keeps the original
app's route, including live volume and mute changes. A matching scan resets
the timer. The first still-unconfirmed scan after the deadline releases the
tap and applies the current app's rules. A new CoreAudio object, an output
already on target, a removed or redirected rule, a disabled route or a dead
aggregate bypasses the wait.

Look for `App audio tap held`, `resumed` and `removed` in the daemon debug log.
Hold and removal messages include the PID, expected bundle and object ID,
and the observed pair or `None` if the process was missing.

The existing release `.pkg` still lacks the HAL driver and nested helper app.
Use this local build path until that installer is updated. Existing legacy
Aggregate devices can remain enabled in settings and appear alongside the new
virtual devices; they are not required for these routes. Loopback can remain
installed as a fallback but is not part of this audio path.
