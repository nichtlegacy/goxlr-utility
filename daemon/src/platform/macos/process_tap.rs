use std::collections::{HashMap, HashSet};
use std::ffi::{CString, c_char, c_void};
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use log::{debug, info, warn};

use super::app_audio::{AudioApp, AudioProcess, PLAYBACK_NAMES, playback_route_enabled};
use crate::settings::MacosAppRule;

unsafe extern "C" {
    fn goxlr_process_tap_create(
        pid: i32,
        object: u32,
        output_uid: *const c_char,
        gain: f32,
        error: *mut i32,
    ) -> *mut c_void;
    fn goxlr_process_tap_gain(tap: *mut c_void, gain: f32);
    fn goxlr_process_tap_take_peak(tap: *mut c_void, enabled: bool) -> f32;
    fn goxlr_process_tap_alive(tap: *mut c_void) -> bool;
    fn goxlr_process_tap_destroy(tap: *mut c_void);
}

// Cover transient omissions and app attribution changes across the bridge's two-second process scans.
const PROCESS_GRACE: Duration = Duration::from_secs(3);

struct Tap {
    pointer: NonNull<c_void>,
    target: Target,
    unconfirmed_since: Option<Instant>,
}

impl Tap {
    fn alive(&self) -> bool {
        unsafe { goxlr_process_tap_alive(self.pointer.as_ptr()) }
    }

    fn set_gain(&self, gain: f32) {
        unsafe { goxlr_process_tap_gain(self.pointer.as_ptr(), gain) }
    }

    fn take_peak(&self, enabled: bool) -> f32 {
        unsafe { goxlr_process_tap_take_peak(self.pointer.as_ptr(), enabled) }
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        unsafe { goxlr_process_tap_destroy(self.pointer.as_ptr()) }
    }
}

struct Target {
    bundle_id: String,
    object: u32,
    route: usize,
}

struct Failed {
    target: Target,
    retry_at: Instant,
}

#[derive(Default)]
pub(super) struct TapManager {
    active: HashMap<i32, Tap>,
    failed: HashMap<i32, Failed>,
}

pub(super) struct TapPids {
    pub active: HashSet<i32>,
    pub failed: HashSet<i32>,
}

fn tap_gain(rule: &MacosAppRule) -> f32 {
    if rule.muted {
        0.0
    } else {
        f32::from(rule.volume.min(200)) / 100.0
    }
}

impl Target {
    fn keep_tap(
        &self,
        rule: Option<&MacosAppRule>,
        routes: u32,
        current: Option<(&str, &AudioProcess)>,
        unconfirmed_since: &mut Option<Instant>,
        now: Instant,
    ) -> Result<f32, &'static str> {
        let rule = rule.ok_or("rule removed")?;
        if rule.route != Some(self.route) {
            return Err("target changed");
        }
        if !playback_route_enabled(routes, self.route) {
            return Err("target disabled");
        }
        // The PID is the map key. A new CoreAudio object requires a new tap,
        // but the same helper can briefly be attributed to another bundle.
        let reason = match current {
            Some((_, process)) if process.object != self.object => {
                return Err("CoreAudio object replaced");
            }
            Some((_, process)) if process.device_route == Some(self.route) => {
                return Err("already on target");
            }
            Some((owner, _)) if owner == self.bundle_id => {
                *unconfirmed_since = None;
                return Ok(tap_gain(rule));
            }
            Some(_) => "app attribution changed past grace period",
            None => "process absent past grace period",
        };
        if now.duration_since(*unconfirmed_since.get_or_insert(now)) >= PROCESS_GRACE {
            return Err(reason);
        }
        Ok(tap_gain(rule))
    }
}

impl TapManager {
    pub fn take_levels(&self) -> HashMap<String, f32> {
        let mut levels = HashMap::<String, f32>::new();
        for tap in self.active.values() {
            let peak = tap.take_peak(true).min(1.0);
            if peak > 0.0 {
                let entry = levels.entry(tap.target.bundle_id.clone()).or_default();
                *entry = entry.max(peak);
            }
        }
        levels
    }

    pub fn stop_metering(&self) {
        for tap in self.active.values() {
            tap.take_peak(false);
        }
    }

    pub fn clear(&mut self) {
        if !self.active.is_empty() {
            debug!(
                "Clearing {} app audio taps on bridge reset",
                self.active.len()
            );
        }
        self.active.clear();
        self.failed.clear();
    }

    /// Activate only routes whose app currently outputs somewhere else. The native output
    /// stays available if CoreAudio refuses a tap; the driver then applies gain only.
    pub fn sync(
        &mut self,
        apps: &[AudioApp],
        rules: &HashMap<String, MacosAppRule>,
        routes: u32,
        bridge_running: bool,
    ) -> TapPids {
        let now = Instant::now();
        // Browser helpers can use different outputs. Only the UI uses the
        // app-wide route. A process already on its target needs no tap.
        let processes: HashMap<_, _> = apps
            .iter()
            .flat_map(|app| {
                app.processes
                    .iter()
                    .map(move |(&pid, process)| (pid, (app, process)))
            })
            .collect();

        if !bridge_running {
            self.clear();
        }
        self.active.retain(|pid, tap| {
            let rule = rules.get(&tap.target.bundle_id);
            let current = processes
                .get(pid)
                .map(|(app, process)| (app.bundle_id.as_str(), *process));
            let observed = current.map(|(owner, process)| (owner, process.object));
            let previous_since = tap.unconfirmed_since;
            let decision = tap
                .target
                .keep_tap(rule, routes, current, &mut tap.unconfirmed_since, now);
            let reason = match decision {
                Err(reason) => reason,
                Ok(_) if !tap.alive() => "aggregate unavailable",
                Ok(gain) => {
                    tap.set_gain(gain);
                    match (previous_since, tap.unconfirmed_since) {
                        (None, Some(_)) => debug!(
                            "App audio tap held for PID {pid}: expected bundle {} object {}, observed {observed:?}",
                            tap.target.bundle_id, tap.target.object
                        ),
                        (Some(since), None) => debug!(
                            "App audio tap resumed for {} ({pid}), object {} after {} ms",
                            tap.target.bundle_id,
                            tap.target.object,
                            now.duration_since(since).as_millis()
                        ),
                        _ => {}
                    }
                    return true;
                }
            };
            debug!(
                "App audio tap removed for PID {pid} on {2}: {reason}, expected bundle {0} object {1}, observed {observed:?}",
                tap.target.bundle_id, tap.target.object, PLAYBACK_NAMES[tap.target.route]
            );
            false
        });
        let mut active: HashSet<_> = self.active.keys().copied().collect();
        let mut failed = HashSet::new();
        for (pid, (app, process)) in processes {
            if active.contains(&pid) {
                continue;
            }
            let Some(rule) = rules.get(&app.bundle_id) else {
                continue;
            };
            let Some(route) = rule.route.filter(|&route| {
                route < PLAYBACK_NAMES.len() && process.device_route != Some(route)
            }) else {
                continue;
            };
            if !bridge_running {
                failed.insert(pid);
                continue;
            }
            if !playback_route_enabled(routes, route) {
                continue;
            }
            let gain = tap_gain(rule);
            if self.failed.get(&pid).is_some_and(|failure| {
                failure.target.bundle_id == app.bundle_id
                    && failure.target.route == route
                    && failure.target.object == process.object
                    && now < failure.retry_at
            }) {
                failed.insert(pid);
                continue;
            }
            let uid = CString::new(format!("GoXLRVirtual::{}", PLAYBACK_NAMES[route])).unwrap();
            let mut error = 0;
            let pointer = unsafe {
                goxlr_process_tap_create(pid, process.object, uid.as_ptr(), gain, &mut error)
            };
            let target = Target {
                object: process.object,
                bundle_id: app.bundle_id.clone(),
                route,
            };
            if let Some(pointer) = NonNull::new(pointer) {
                info!(
                    "App audio tap active for {} ({pid}) on {}, object {}, source {:?}",
                    app.name, PLAYBACK_NAMES[route], process.object, process.device_route
                );
                self.failed.remove(&pid);
                self.active.insert(
                    pid,
                    Tap {
                        pointer,
                        target,
                        unconfirmed_since: None,
                    },
                );
                active.insert(pid);
            } else {
                if !self.failed.contains_key(&pid) {
                    warn!(
                        "App audio tap for {} ({pid}) failed (CoreAudio {error}); check System Audio Recording permission",
                        app.name
                    );
                }
                self.failed.insert(
                    pid,
                    Failed {
                        target,
                        retry_at: Instant::now() + Duration::from_secs(30),
                    },
                );
                failed.insert(pid);
            }
        }
        self.failed.retain(|pid, _| failed.contains(pid));
        TapPids { active, failed }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chrome() -> (Target, MacosAppRule) {
        (
            Target {
                bundle_id: "com.google.Chrome".into(),
                object: 1,
                route: 3,
            },
            MacosAppRule {
                route: Some(3),
                volume: 50,
                muted: false,
            },
        )
    }

    #[test]
    fn temporary_omission_keeps_gain_and_resets_grace_on_return() {
        let (target, mut rule) = chrome();
        let process = AudioProcess {
            object: 1,
            device_route: Some(2),
        };
        let mut missing = None;
        let start = Instant::now();
        let later = start + Duration::from_secs(2);
        let mut check = |rule: &MacosAppRule, process, now| {
            target.keep_tap(Some(rule), u32::MAX, process, &mut missing, now)
        };
        assert_eq!(check(&rule, None, start), Ok(0.5));
        rule.muted = true;
        assert_eq!(check(&rule, None, later), Ok(0.0));
        rule.muted = false;
        rule.volume = 75;
        assert_eq!(
            check(&rule, Some((&target.bundle_id, &process)), later),
            Ok(0.75)
        );
        let next = later + Duration::from_secs(2);
        assert_eq!(check(&rule, None, next), Ok(0.75));
        assert!(check(&rule, None, next + PROCESS_GRACE).is_err());
    }

    #[test]
    fn helper_attribution_can_flap_without_replacing_the_audio_process() {
        let (target, mut rule) = chrome();
        let process = AudioProcess {
            object: target.object,
            device_route: Some(2),
        };
        let helper = Some(("com.google.Chrome.helper", &process));
        let start = Instant::now();
        let mut since = None;
        let mut check = |rule: &MacosAppRule, current, seconds| {
            target.keep_tap(
                Some(rule),
                u32::MAX,
                current,
                &mut since,
                start + Duration::from_secs(seconds),
            )
        };
        assert_eq!(check(&rule, helper, 0), Ok(0.5));
        rule.muted = true;
        assert_eq!(check(&rule, helper, 1), Ok(0.0));
        assert_eq!(
            check(&rule, Some((&target.bundle_id, &process)), 2),
            Ok(0.0)
        );
        // Alternating missing and misattributed scans must not extend the deadline.
        assert_eq!(check(&rule, None, 4), Ok(0.0));
        assert_eq!(check(&rule, helper, 6), Ok(0.0));
        assert!(check(&rule, helper, 7).is_err());
    }

    #[test]
    fn grace_never_overrides_an_explicit_change_or_process_replacement() {
        let (target, rule) = chrome();
        let now = Instant::now();
        let mut missing = Some(now);
        let mut check =
            |rule, routes, process| target.keep_tap(rule, routes, process, &mut missing, now);
        let replacement = AudioProcess {
            object: 2,
            device_route: Some(2),
        };
        let native = AudioProcess {
            object: 1,
            device_route: Some(3),
        };
        assert!(check(None, u32::MAX, None).is_err());
        assert!(check(Some(&rule), 0, None).is_err());
        for process in [&replacement, &native] {
            assert!(check(Some(&rule), u32::MAX, Some((&target.bundle_id, process))).is_err());
            assert!(check(Some(&rule), u32::MAX, Some(("other.app", process))).is_err());
        }
        let other = MacosAppRule {
            route: Some(2),
            ..rule
        };
        assert!(check(Some(&other), u32::MAX, None).is_err());
    }

    #[test]
    fn bridge_outage_preserves_app_output() {
        let app = AudioApp {
            bundle_id: "com.google.Chrome".into(),
            name: "Chrome".into(),
            processes: HashMap::from([
                (
                    42,
                    AudioProcess {
                        object: 1,
                        device_route: Some(2),
                    },
                ),
                (
                    43,
                    AudioProcess {
                        object: 2,
                        device_route: Some(3),
                    },
                ),
            ]),
            playing: true,
            recent: true,
            device_route: Some(3),
        };
        let rules = HashMap::from([(
            app.bundle_id.clone(),
            MacosAppRule {
                route: Some(3),
                volume: 50,
                muted: false,
            },
        )]);
        let pids = TapManager::default().sync(&[app], &rules, u32::MAX, false);
        assert!(pids.active.is_empty());
        assert_eq!(pids.failed, HashSet::from([42]));
    }
}
