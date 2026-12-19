#![allow(deprecated)]

use dispatch2::Queue;
use enum_map::{Enum, EnumMap};
use log::{debug, warn};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{
    AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class,
    msg_send, sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationOptions, NSApplicationActivationPolicy,
    NSApplicationDelegate, NSApplicationTerminateReply, NSCellImagePosition, NSControl,
    NSControlStateValueOn, NSEvent, NSEventModifierFlags, NSEventSubtype, NSEventType, NSFont,
    NSImage, NSMenu, NSMenuDelegate, NSMenuItem, NSResponder, NSRunningApplication, NSSlider,
    NSStatusBar, NSTextField, NSView, NSWorkspace,
};
use objc2_foundation::{
    NSAutoreleasePool, NSData, NSDistributedNotificationCenter, NSNotification, NSNotificationName,
    NSPoint, NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize, NSString, NSTimeInterval, NSTimer,
};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::iter::once;
use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::Duration;
use strum::{Display, EnumIter, IntoEnumIterator};
use tokio::select;
use tokio::sync::Notify;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep_until};

use goxlr_ipc::{DaemonCommand, GoXLRCommand, HotkeyAction, MacosMicForward, PathTypes};
use goxlr_types::ChannelName;

use crate::ICON_MAC;
use crate::events::EventTriggers::Open;
use crate::events::{DaemonState, EventTriggers};
use crate::platform::macos::app_audio::{AppAudioHandle, PLAYBACK_NAMES, playback_route_enabled};
use crate::platform::macos::hotkeys::{self, HotkeyPress};
use crate::primary_worker::DeviceCommand;
use crate::tray::macos::TrayOption::{
    Configure, OpenPathIcons, OpenPathLogs, OpenPathMicProfiles, OpenPathPresets, OpenPathProfiles,
    OpenPathSamples, Quit,
};

// The order of the menubar volume sliders; which of them show is a setting.
const MENUBAR_CHANNEL_ORDER: [ChannelName; 11] = [
    ChannelName::System,
    ChannelName::Game,
    ChannelName::Chat,
    ChannelName::Music,
    ChannelName::Sample,
    ChannelName::Mic,
    ChannelName::LineIn,
    ChannelName::Console,
    ChannelName::Headphones,
    ChannelName::MicMonitor,
    ChannelName::LineOut,
];

fn channel_label(channel: ChannelName) -> &'static str {
    match channel {
        ChannelName::Mic => "Mic",
        ChannelName::LineIn => "Line In",
        ChannelName::Console => "Console",
        ChannelName::System => "System",
        ChannelName::Game => "Game",
        ChannelName::Chat => "Chat",
        ChannelName::Sample => "Sample",
        ChannelName::Music => "Music",
        ChannelName::Headphones => "Headphones",
        ChannelName::MicMonitor => "Mic Monitor",
        ChannelName::LineOut => "Line Out",
    }
}

// App route items are tagged `app index * APP_TAG_STRIDE + route + 1`, 0 being the app's own output.
const APP_TAG_STRIDE: usize = 8;

// A forwarded microphone plays into Sample unless chosen otherwise.
const MIC_DEFAULT_ROUTE: usize = 4;

// Per-app volumes run up to 200 %.
const APP_VOLUME_MAX: f64 = 200.;

// A mouse wheel notch moves a slider by this fraction of its range.
const SCROLL_STEP: f64 = 1. / 50.;

// Dragging a slider produces a stream of values, send at most one batch per interval.
const COMMAND_INTERVAL: Duration = Duration::from_millis(30);
const SAVE_DELAY: Duration = Duration::from_millis(300);

// Volume hotkeys move a channel by 5 % of its range, unmuting without a previous level goes to 50 %.
const HOTKEY_VOLUME_STEP: u8 = 13;
const HOTKEY_UNMUTE_VOLUME: u8 = 128;

#[derive(Clone)]
struct TrayDevice {
    serial: String,
    volumes: EnumMap<ChannelName, u8>,
    // The channels with a volume slider in the menu.
    channels: Vec<ChannelName>,
}

// Only the latest value of each control matters, so the menu overwrites these and the tray
// task applies whatever is there when it gets to it.
#[derive(Default)]
struct PendingChanges {
    volumes: EnumMap<ChannelName, Option<u8>>,
    app_routes: HashMap<String, Option<usize>>,
    app_volumes: HashMap<String, u16>,
    app_mutes: HashMap<String, bool>,
    // `Some(None)` stops forwarding the microphone.
    mic_device: Option<Option<String>>,
    mic_route: Option<usize>,
    mic_volume: Option<u16>,
}

// Shared by the AppKit main thread and the tray task. The main thread only ever holds these
// locks briefly, it never waits on the daemon.
struct TrayLink {
    device: Mutex<Option<TrayDevice>>,
    pending: Mutex<PendingChanges>,
    changed: Notify,
    app_audio: AppAudioHandle,
}

// MacOS is similar to Windows, except it expects the App loop to exist on the main thread..
pub fn handle_tray(state: DaemonState, tx: Sender<EventTriggers>) -> anyhow::Result<()> {
    // Eventually, we're going to need to spawn a new thread which can cause a shutdown from cocoa,
    // but until then.. eh..
    let show_tray = state.show_tray.clone();

    let link = Arc::new(TrayLink {
        device: Mutex::default(),
        pending: Mutex::default(),
        changed: Notify::new(),
        app_audio: state.app_audio.clone(),
    });

    let (tray_tx, tray_rx) = channel(10);
    tokio::spawn(run_tray(RunParams {
        tray_receiver: tray_rx,
        hotkeys: hotkeys::listen(),
        event_sender: tx.clone(),
        state: state.clone(),
        link: link.clone(),
    }));

    debug!("Starting MacOS Tray Runtime..");
    App::create(AppParams {
        sender: tray_tx,
        show_tray,
        state,
        global_tx: tx.clone(),
        link,
    });
    debug!("MacOS Tray Runtime Stopped..");

    Ok(())
}

struct RunParams {
    tray_receiver: Receiver<TrayOption>,
    hotkeys: Receiver<HotkeyPress>,
    event_sender: Sender<EventTriggers>,
    state: DaemonState,
    link: Arc<TrayLink>,
}

async fn run_tray(mut p: RunParams) {
    let mut patches = p.state.broadcast_tx.subscribe();
    let mut save_at: Option<Instant> = None;
    // The channel volumes before a mute hotkey, restored by the next one.
    let mut muted_volumes: EnumMap<ChannelName, Option<u8>> = EnumMap::default();
    refresh_device(&p).await;
    hotkeys::register_hotkeys(p.state.settings_handle.get_macos_hotkeys().await);

    loop {
        select! {
            Ok(_) | Err(RecvError::Lagged(_)) = patches.recv() => {
                // Something changed on a device, fetch the status once for the whole burst.
                while matches!(patches.try_recv(), Ok(_) | Err(TryRecvError::Lagged(_))) {}
                refresh_device(&p).await;
            },
            () = p.link.changed.notified() => {
                let (toggles, volumes) = apply_changes(&p).await;
                if toggles {
                    save_at = None;
                    p.state.settings_handle.save().await;
                } else if volumes {
                    save_at = Some(Instant::now() + SAVE_DELAY);
                }
                tokio::time::sleep(COMMAND_INTERVAL).await;
            },
            () = sleep_until(save_at.unwrap_or_else(Instant::now)), if save_at.is_some() => {
                save_at = None;
                p.state.settings_handle.save().await;
            },
            Some(press) = p.hotkeys.recv() => {
                debug!("Received Hotkey! {:?}", press);
                run_hotkey(&p, press, &mut muted_volumes).await;
            },
            Some(tray) = p.tray_receiver.recv() => {
                debug!("Received Tray Message! {:?}", tray);

                let tx = p.event_sender.clone();
                let _ = match tray {
                    Configure => tx.try_send(EventTriggers::Activate),
                    OpenPathProfiles => tx.try_send(Open(PathTypes::Profiles)),
                    OpenPathMicProfiles => tx.try_send(Open(PathTypes::MicProfiles)),
                    OpenPathPresets => tx.try_send(Open(PathTypes::Presets)),
                    OpenPathSamples => tx.try_send(Open(PathTypes::Samples)),
                    OpenPathIcons => tx.try_send(Open(PathTypes::Icons)),
                    OpenPathLogs => tx.try_send(Open(PathTypes::Logs)),
                    Quit => tx.try_send(EventTriggers::Stop(false))
                };
            },
            () = p.state.shutdown.recv() => {
                // Don't lose a slider or menu change that hasn't been applied or saved yet.
                let (toggles, volumes) = apply_changes(&p).await;
                if toggles || volumes || save_at.is_some() {
                    p.state.settings_handle.save().await;
                }
               debug!("Shutting Down, Attempting to kill the NSApp..");
                unsafe {
                    stop_ns_application();
                    break;
                }
            }
        }
    }
}

async fn refresh_device(p: &RunParams) {
    let (tx, rx) = oneshot::channel();
    if p.state
        .usb_tx
        .send(DeviceCommand::SendDaemonStatus(tx))
        .await
        .is_err()
    {
        return;
    }
    let Ok(status) = rx.await else {
        return;
    };
    let channels = status.config.macos_menubar_channels.unwrap_or_default();
    let device = status
        .mixers
        .iter()
        .min_by_key(|(serial, _)| *serial)
        .map(|(serial, mixer)| TrayDevice {
            serial: serial.clone(),
            volumes: mixer.levels.volumes,
            channels,
        });
    *p.link.device.lock().unwrap() = device;
}

async fn run_hotkey(
    p: &RunParams,
    press: HotkeyPress,
    muted_volumes: &mut EnumMap<ChannelName, Option<u8>>,
) {
    let channel = match press.action {
        HotkeyAction::VolumeUp(channel)
        | HotkeyAction::VolumeDown(channel)
        | HotkeyAction::ToggleMute(channel) => channel,
        HotkeyAction::ToggleFrontmostAppMute => {
            let Some(bundle_id) = press.frontmost else {
                debug!("No frontmost app to mute");
                return;
            };
            // Keep the route and volume, and go through the same path as the web UI.
            let rules = p.state.settings_handle.get_macos_app_rules().await;
            let rule = rules.get(&bundle_id).copied().unwrap_or_default();
            let command =
                DaemonCommand::SetMacOSAppRule(bundle_id, rule.route, rule.volume, !rule.muted);
            let (tx, rx) = oneshot::channel();
            let command = DeviceCommand::RunDaemonCommand(command, tx);
            if p.state.usb_tx.send(command).await.is_ok() {
                let _ = rx.await;
            }
            return;
        }
    };

    // Like a slider, update the known volume straight away so repeated presses add up.
    let volume = {
        let mut device = p.link.device.lock().unwrap();
        let Some(device) = device.as_mut() else {
            debug!("No GoXLR for the volume hotkey");
            return;
        };
        let current = device.volumes[channel];
        device.volumes[channel] = match press.action {
            HotkeyAction::VolumeUp(_) => current.saturating_add(HOTKEY_VOLUME_STEP),
            HotkeyAction::VolumeDown(_) => current.saturating_sub(HOTKEY_VOLUME_STEP),
            _ if current > 0 => {
                muted_volumes[channel] = Some(current);
                0
            }
            _ => muted_volumes[channel]
                .take()
                .unwrap_or(HOTKEY_UNMUTE_VOLUME),
        };
        device.volumes[channel]
    };
    p.link.pending.lock().unwrap().volumes[channel] = Some(volume);
    p.link.changed.notify_one();
}

// Returns whether app routes or mutes, and app volumes were changed, so the caller can save them.
async fn apply_changes(p: &RunParams) -> (bool, bool) {
    let changes = mem::take(&mut *p.link.pending.lock().unwrap());

    let serial = p
        .link
        .device
        .lock()
        .unwrap()
        .as_ref()
        .map(|d| d.serial.clone());
    if let Some(serial) = serial {
        for (channel, volume) in changes.volumes {
            let Some(volume) = volume else {
                continue;
            };
            let (tx, rx) = oneshot::channel();
            let command = GoXLRCommand::SetVolume(channel, volume);
            let command = DeviceCommand::RunDeviceCommand(serial.clone(), command, tx);
            if p.state.usb_tx.send(command).await.is_ok() {
                let _ = rx.await;
            }
        }
    }

    let settings = &p.state.settings_handle;
    let rules = settings.get_macos_app_rules().await;
    let bundle_ids: HashSet<&String> = changes
        .app_routes
        .keys()
        .chain(changes.app_volumes.keys())
        .chain(changes.app_mutes.keys())
        .collect();
    for bundle_id in bundle_ids {
        let mut rule = rules.get(bundle_id).copied().unwrap_or_default();
        if let Some(route) = changes.app_routes.get(bundle_id) {
            rule.route = *route;
        }
        if let Some(volume) = changes.app_volumes.get(bundle_id) {
            rule.volume = *volume;
        }
        if let Some(muted) = changes.app_mutes.get(bundle_id) {
            rule.muted = *muted;
        }
        settings.set_macos_app_rule(bundle_id.clone(), rule).await;
        p.link.app_audio.rule_changed(bundle_id.clone(), rule);
    }

    let mic_toggled = changes.mic_device.is_some() || changes.mic_route.is_some();
    if mic_toggled || changes.mic_volume.is_some() {
        let current = settings.get_macos_mic_forward().await;
        let mut forward = match changes.mic_device {
            Some(None) => None,
            Some(Some(uid)) => Some(MacosMicForward {
                uid,
                route: current.as_ref().map_or(MIC_DEFAULT_ROUTE, |f| f.route),
                volume: current.as_ref().map_or(100, |f| f.volume),
            }),
            None => current,
        };
        if let Some(forward) = forward.as_mut() {
            forward.route = changes.mic_route.unwrap_or(forward.route);
            forward.volume = changes.mic_volume.unwrap_or(forward.volume);
        }
        settings.set_macos_mic_forward(forward).await;
        p.link
            .app_audio
            .mic_forward_changed(settings.get_macos_mic_forward().await);
    }
    (
        !changes.app_routes.is_empty() || !changes.app_mutes.is_empty() || mic_toggled,
        !changes.app_volumes.is_empty() || changes.mic_volume.is_some(),
    )
}

unsafe fn stop_ns_application() {
    // First let the NSApplication know it's time to Stop..
    let main_queue = Queue::main();
    main_queue.exec_async(|| {
        let mtm = MainThreadMarker::new().unwrap();
        let app = NSApplication::sharedApplication(mtm);
        app.stop(None);

        // Next, we generate an Application Event..
        let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
            NSEventType::ApplicationDefined,
            NSPoint::new(0., 0.),
            NSEventModifierFlags::empty(),
            NSTimeInterval::default(),
            0,
            None,
            NSEventSubtype::WindowExposed.0,
            0,
            0,
        ).unwrap();

        // Then we send it to the NSApplication. The application RunLoop only stops after the 'next'
        // event, so we'll force one to ensure shutdown.
        app.postEvent_atStart(&event, true)
    });
}

#[derive(Display, Debug, Enum, EnumIter, Eq, PartialEq)]
enum TrayOption {
    Configure,
    OpenPathProfiles,
    OpenPathMicProfiles,
    OpenPathPresets,
    OpenPathSamples,
    OpenPathIcons,
    OpenPathLogs,
    Quit,
}

struct App {}

struct AppParams {
    sender: Sender<TrayOption>,
    show_tray: Arc<AtomicBool>,
    state: DaemonState,
    global_tx: Sender<EventTriggers>,
    link: Arc<TrayLink>,
}

impl App {
    pub fn create(p: AppParams) {
        debug!("Preparing Tray..");
        let mtm = MainThreadMarker::new().unwrap();

        // Step 1, create the initial release pool, and base menu..
        unsafe { NSAutoreleasePool::new() };

        // Configure the Application..
        let current = NSRunningApplication::currentApplication();
        current.activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);

        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        app.activateIgnoringOtherApps(true);

        // Setting the App Delegate..
        let delegate = UtilityDelegate::new(
            mtm,
            p.sender.clone(),
            p.global_tx.clone(),
            p.state.shutdown_blocking.clone(),
            p.link,
        );
        let object = ProtocolObject::from_ref(&*delegate);
        app.setDelegate(Some(object));

        let status = if p.show_tray.load(Ordering::Relaxed) {
            debug!("Spawning Tray..");
            let status = NSStatusBar::systemStatusBar().statusItemWithLength(-1.);

            let button = status.button(mtm);
            let data = NSData::with_bytes(ICON_MAC);
            if let Some(icon) = NSImage::initWithData(NSImage::alloc(), &data) {
                icon.setSize(NSSize::new(18., 18.));
                icon.setTemplate(false);

                if let Some(button) = button {
                    button.setImage(Some(&*icon));
                    button.setImagePosition(NSCellImagePosition::ImageLeft)
                }
            }

            Some(status)
        } else {
            None
        };

        // The menu is rebuilt every time it opens, so it shows the current volumes and apps.
        if let Some(status) = status {
            debug!("Building Menu..");
            let menu = NSMenu::new(mtm);
            menu.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            delegate.rebuild_menu(&menu);
            status.setMenu(Some(&*menu));
        }

        // Before we run, register with the observer to see if shutdown is going to happen..
        let workspace = NSWorkspace::sharedWorkspace();
        let notification_center = workspace.notificationCenter();

        // Get the Distributed Notification Center (for Lock / Unlock Notifications)
        let dnc = NSDistributedNotificationCenter::defaultCenter();

        debug!("Registering Event..");
        let event = "NSWorkspaceWillPowerOffNotification";
        let event = NSNotificationName::from_str(event);

        debug!("Registering Class..");
        unsafe {
            notification_center.addObserver_selector_name_object(
                &delegate,
                sel!(computerWillShutDownNotification:),
                Some(&event),
                None,
            );
        }

        // We probably shouldn't share pointers to the senders, but seeing as MacOS locks
        // the entire NS runtime into a single thread, we should be safe here.
        let event = "NSWorkspaceWillSleepNotification";
        let event = NSNotificationName::from_str(event);

        unsafe {
            notification_center.addObserver_selector_name_object(
                &delegate,
                sel!(computerWillSleepNotification:),
                Some(&event),
                None,
            );
        }

        let event = "NSWorkspaceDidWakeNotification";
        let event = NSNotificationName::from_str(event);
        unsafe {
            notification_center.addObserver_selector_name_object(
                &delegate,
                sel!(computerWillWakeNotification:),
                Some(&event),
                None,
            );
        }

        let event = "com.apple.screenIsLocked";
        let event = NSNotificationName::from_str(event);

        unsafe {
            dnc.addObserver_selector_name_object(
                &delegate,
                sel!(screenIsLocked:),
                Some(&event),
                None,
            );
        }

        let event = "com.apple.screenIsUnlocked";
        let event = NSNotificationName::from_str(event);
        unsafe {
            dnc.addObserver_selector_name_object(
                &delegate,
                sel!(screenIsUnlocked:),
                Some(&event),
                None,
            );
        }

        debug!("Running..");
        app.run();
    }

    fn get_label(mtm: MainThreadMarker, label: &str, option: TrayOption) -> Retained<NSMenuItem> {
        unsafe {
            let title = NSString::from_str(label);

            let item = NSMenuItem::new(mtm);
            item.setAction(Some(sel!(menu_item:)));
            item.setTitle(&title);

            // Two approaches for storing enum data in NSMenuItem:
            //
            // 1. Store enum variant index in tag (safer, simpler):
            //    - Convert enum to its index: option as isize
            //    - Retrieve with: TrayOption::iter().nth(item.tag() as usize).unwrap()
            //    - Limited to simple enums without associated data
            //
            // 2. Store pointer to boxed data in tag (more flexible but unsafe):
            //    let data = Box::new(option);
            //    let ptr = Box::into_raw(data);
            //    let tag_value = ptr as usize as isize;
            //    item.setTag(tag_value);
            //
            //    // Retrieve with:
            //    let ptr = item.tag() as usize as *mut TrayOption;
            //    let option = &*ptr;  // Note: must not take ownership to avoid double-free
            //
            //    // WARNING: This causes memory leaks as boxed data is never freed
            //    // Only use when necessary for complex data that can't be encoded as an index

            item.setTag(option as isize);

            item
        }
    }

    fn add_static_items(mtm: MainThreadMarker, menu: &NSMenu) {
        let sub_title = NSString::from_str("Open Path");

        // Create the Main Tray Labels..
        let configure = App::get_label(mtm, "Configure GoXLR", Configure);
        let quit = App::get_label(mtm, "Quit", Quit);

        // Create SubMenu Items..
        let profiles = App::get_label(mtm, "Profiles", OpenPathProfiles);
        let mic_profiles = App::get_label(mtm, "Mic Profiles", OpenPathMicProfiles);
        let presets = App::get_label(mtm, "Presets", OpenPathPresets);
        let samples = App::get_label(mtm, "Samples", OpenPathSamples);
        let icons = App::get_label(mtm, "Icons", OpenPathIcons);
        let logs = App::get_label(mtm, "Logs", OpenPathLogs);

        let sub_menu = {
            let menu_item = NSMenuItem::new(mtm);
            let menu = NSMenu::new(mtm);

            menu.setTitle(&sub_title);
            menu_item.setTitle(&sub_title);
            menu_item.setSubmenu(Some(&menu));

            menu.addItem(&profiles);
            menu.addItem(&mic_profiles);
            menu.addItem(&App::get_separator(mtm));
            menu.addItem(&presets);
            menu.addItem(&samples);
            menu.addItem(&icons);
            menu.addItem(&App::get_separator(mtm));
            menu.addItem(&logs);

            menu_item
        };

        menu.addItem(&configure);
        menu.addItem(&App::get_separator(mtm));
        menu.addItem(&sub_menu);
        menu.addItem(&App::get_separator(mtm));
        menu.addItem(&quit);
    }

    // An item without an action, which the menu shows disabled.
    fn get_header(mtm: MainThreadMarker, title: &str) -> Retained<NSMenuItem> {
        let item = NSMenuItem::new(mtm);
        item.setTitle(&NSString::from_str(title));
        item
    }

    fn get_separator(mtm: MainThreadMarker) -> Retained<NSMenuItem> {
        let separator = NSMenuItem::separatorItem(mtm);
        separator.retain();
        separator
    }
}

pub(crate) struct State {
    sender: Sender<TrayOption>,
    global_tx: Sender<EventTriggers>,
    shutdown_signal: Arc<AtomicBool>,
    link: Arc<TrayLink>,
    // The bundle IDs of the apps in the open menu, indexed by the app items' tags.
    menu_apps: RefCell<Vec<String>>,
    health_timer: RefCell<Option<Retained<NSTimer>>>,
    // The UIDs of the inputs in the open menu, indexed by the input items' tags minus one.
    menu_inputs: RefCell<Vec<String>>,
}

define_class! {
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "UtilityDelegate"]
    #[ivars = State]
    pub(crate) struct UtilityDelegate;

    unsafe impl NSObjectProtocol for UtilityDelegate {}

    unsafe impl NSApplicationDelegate for UtilityDelegate {
        // A Quit AppleEvent (Dock, Activity Monitor, a script, logging out) makes AppKit exit
        // the process from inside the run loop, so the daemon has to be stopped before agreeing.
        // Refusing instead would also cancel a logout.
        #[unsafe(method(applicationShouldTerminate:))]
        fn application_should_terminate(&self, _sender: &NSApplication) -> NSApplicationTerminateReply {
            debug!("Asked to Quit, Stopping the Daemon first..");
            self.stop_daemon();
            NSApplicationTerminateReply::TerminateNow
        }
    }

    unsafe impl NSMenuDelegate for UtilityDelegate {
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            if menu.title().to_string() == "Audio Health" {
                self.update_health(menu);
            } else {
                self.rebuild_menu(menu);
            }
        }

        #[unsafe(method(menuWillOpen:))]
        fn menu_will_open(&self, menu: &NSMenu) {
            if menu.title().to_string() != "Audio Health" { return; }
            // Common modes include menu tracking. Stop polling as soon as the submenu closes.
            unsafe {
                let timer = NSTimer::timerWithTimeInterval_target_selector_userInfo_repeats(
                    1.0, self, sel!(refreshHealth:), Some(menu), true,
                );
                NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
                if let Some(old) = self.ivars().health_timer.replace(Some(timer)) {
                    old.invalidate();
                }
            }
        }

        #[unsafe(method(menuDidClose:))]
        fn menu_did_close(&self, _menu: &NSMenu) {
            if let Some(timer) = self.ivars().health_timer.take() {
                timer.invalidate();
            }
        }
    }

    impl UtilityDelegate {
        #[unsafe(method(menu_item:))]
        unsafe fn menu_item(&self, item: &NSMenuItem) {
            if let Some(option) = TrayOption::iter().nth(item.tag() as usize)
                && self.ivars().sender.try_send(option).is_err() {
                    warn!("Failed to send Tray Signal");
                }
        }

        #[unsafe(method(refreshHealth:))]
        fn refresh_health(&self, timer: &NSTimer) {
            if let Some(menu) = timer.userInfo().and_then(|item| item.downcast::<NSMenu>().ok()) {
                self.update_health(&menu);
            }
        }

        #[unsafe(method(channelVolume:))]
        fn channel_volume(&self, slider: &ScrollSlider) {
            let channel = ChannelName::from_usize(slider.tag() as usize);
            let volume = slider.doubleValue().round() as u8;
            let link = &self.ivars().link;
            if let Some(device) = link.device.lock().unwrap().as_mut() {
                device.volumes[channel] = volume;
            }
            link.pending.lock().unwrap().volumes[channel] = Some(volume);
            link.changed.notify_one();
        }

        #[unsafe(method(appRoute:))]
        fn app_route(&self, item: &NSMenuItem) {
            let tag = item.tag() as usize;
            let Some(bundle_id) = self.menu_app(tag / APP_TAG_STRIDE) else {
                return;
            };
            let route = (tag % APP_TAG_STRIDE).checked_sub(1);
            let link = &self.ivars().link;
            link.pending.lock().unwrap().app_routes.insert(bundle_id, route);
            link.changed.notify_one();
        }

        #[unsafe(method(appVolume:))]
        fn app_volume(&self, slider: &ScrollSlider) {
            slider.update_label();
            let Some(bundle_id) = self.menu_app(slider.tag() as usize) else {
                return;
            };
            let volume = slider.doubleValue().round() as u16;
            let link = &self.ivars().link;
            link.pending.lock().unwrap().app_volumes.insert(bundle_id, volume);
            link.changed.notify_one();
        }

        #[unsafe(method(appMute:))]
        fn app_mute(&self, item: &NSMenuItem) {
            let Some(bundle_id) = self.menu_app(item.tag() as usize) else {
                return;
            };
            // The item shows the state the menu was built with, so toggle that.
            let muted = item.state() != NSControlStateValueOn;
            let link = &self.ivars().link;
            link.pending.lock().unwrap().app_mutes.insert(bundle_id, muted);
            link.changed.notify_one();
        }

        #[unsafe(method(micDevice:))]
        fn mic_device(&self, item: &NSMenuItem) {
            // Tag 0 is "Off", the inputs follow from 1.
            let device = match (item.tag() as usize).checked_sub(1) {
                None => None,
                Some(index) => match self.ivars().menu_inputs.borrow().get(index) {
                    Some(uid) => Some(uid.clone()),
                    None => return,
                },
            };
            let link = &self.ivars().link;
            link.pending.lock().unwrap().mic_device = Some(device);
            link.changed.notify_one();
        }

        #[unsafe(method(micRoute:))]
        fn mic_route(&self, item: &NSMenuItem) {
            let link = &self.ivars().link;
            link.pending.lock().unwrap().mic_route = Some(item.tag() as usize);
            link.changed.notify_one();
        }

        #[unsafe(method(micVolume:))]
        fn mic_volume(&self, slider: &ScrollSlider) {
            slider.update_label();
            let link = &self.ivars().link;
            link.pending.lock().unwrap().mic_volume = Some(slider.doubleValue().round() as u16);
            link.changed.notify_one();
        }

        #[unsafe(method(computerWillShutDownNotification:))]
        unsafe fn computer_will_shutdown(&self, notification: &NSNotification) {
            debug!("Received Shutdown Notification! {:?}", notification);
            self.stop_daemon();
        }

        #[unsafe(method(computerWillSleepNotification:))]
        unsafe fn computer_will_sleep(&self, notification: &NSNotification) {
            debug!("Received Sleep Notification! {:?}", notification);
                // Pretty much copypasta from Windows which behaves in a similar way..
                let (tx, mut rx) = oneshot::channel();

                // Give a maximum of 1 second for a response..
                let milli_wait = 5;
                let max_wait = 1000 / milli_wait;
                let mut count = 0;

                if self.ivars().global_tx.try_send(EventTriggers::Sleep(tx)).is_ok() {
                    debug!("Awaiting Sleep Response..");
                    while rx.try_recv().is_err() {
                        sleep(Duration::from_millis(milli_wait));
                        count += 1;
                        if count > max_wait {
                            debug!("Timeout Exceeded, bailing.");
                            break;
                        }
                    }
                    debug!("Task Completed, allowing MacOS to Sleep");
                }
        }

        #[unsafe(method(computerWillWakeNotification:))]
        unsafe fn computer_will_wake(&self, notification: &NSNotification) {
            debug!("Received Wake Notification! {:?}", notification);
            let (tx, _rx) = oneshot::channel();
            let _ = self.ivars().global_tx.try_send(EventTriggers::Wake(tx));
        }

        #[unsafe(method(screenIsLocked:))]
        unsafe fn screen_is_locked(&self, notification: &NSNotification) {
            debug!("Received Lock Notification.. {:?}", notification);
            let _ = self.ivars().global_tx.try_send(EventTriggers::Lock);
        }

        #[unsafe(method(screenIsUnlocked:))]
        unsafe fn screen_is_unlocked(&self, notification: &NSNotification) {
            debug!("Received Unlock Notification.. {:?}", notification);
            let _ = self.ivars().global_tx.try_send(EventTriggers::Unlock);
        }
    }
}

impl UtilityDelegate {
    fn new(
        mtm: MainThreadMarker,
        sender: Sender<TrayOption>,
        global_tx: Sender<EventTriggers>,
        shutdown_signal: Arc<AtomicBool>,
        link: Arc<TrayLink>,
    ) -> Retained<Self> {
        let delegate = mtm.alloc().set_ivars(State {
            sender,
            global_tx,
            shutdown_signal,
            link,
            menu_apps: RefCell::default(),
            health_timer: RefCell::default(),
            menu_inputs: RefCell::default(),
        });

        unsafe { msg_send![super(delegate), init] }
    }

    // Blocks the main thread, like Windows does, until the daemon has shut its devices down.
    fn stop_daemon(&self) {
        let _ = self.ivars().global_tx.try_send(EventTriggers::Stop(false));

        // Now wait (for up to 5 seconds) for the daemon to actually stop..
        let mut count = 0;
        while !self.ivars().shutdown_signal.load(Ordering::Relaxed) {
            if count >= 50 {
                warn!("Daemon did not stop in time, continuing shutdown");
                break;
            }
            debug!("Waiting..");
            sleep(Duration::from_millis(100));
            count += 1;
        }
    }

    fn menu_app(&self, index: usize) -> Option<String> {
        self.ivars().menu_apps.borrow().get(index).cloned()
    }

    fn rebuild_menu(&self, menu: &NSMenu) {
        let mtm = self.mtm();
        let device = self.ivars().link.device.lock().unwrap().clone();
        let snapshot = self.ivars().link.app_audio.snapshot();
        menu.removeAllItems();

        if let Some(device) = device {
            menu.addItem(&App::get_header(mtm, "Volume"));
            // 255 is the GoXLR's maximum for every channel, outputs included.
            for channel in MENUBAR_CHANNEL_ORDER {
                if !device.channels.contains(&channel) {
                    continue;
                }
                menu.addItem(&self.slider_item(
                    Some(channel_label(channel)),
                    device.volumes[channel].into(),
                    255.,
                    sel!(channelVolume:),
                    channel.into_usize(),
                ));
            }
            menu.addItem(&App::get_separator(mtm));
        }

        menu.addItem(&App::get_header(mtm, "Apps"));
        // A tapping mixer plays the apps it controls from its own process, so rules set here
        // don't reach them; say so rather than silently not working.
        for mixer in &snapshot.mixers {
            menu.addItem(&App::get_header(
                mtm,
                &format!("{mixer} is running, it overrides apps it controls"),
            ));
        }
        let apps: Vec<_> = snapshot
            .apps
            .iter()
            .filter(|app| {
                ((app.recent && app.device_route.is_some())
                    || snapshot.rules.contains_key(&app.bundle_id))
                    && !snapshot.hidden.contains(&app.bundle_id)
            })
            .collect();
        if apps.is_empty() {
            menu.addItem(&App::get_header(mtm, "No apps playing"));
        }
        for (index, app) in apps.iter().enumerate() {
            let rule = snapshot
                .rules
                .get(&app.bundle_id)
                .copied()
                .unwrap_or_default();
            let output = rule
                .route
                .or(app.device_route)
                .and_then(|route| PLAYBACK_NAMES.get(route))
                .map_or("Not GoXLR", |name| name);

            let submenu = NSMenu::new(mtm);
            let routes = (0..PLAYBACK_NAMES.len())
                .filter(|route| playback_route_enabled(snapshot.routes, *route))
                .map(Some);
            for choice in once(None).chain(routes) {
                let item = NSMenuItem::new(mtm);
                item.setTitle(&NSString::from_str(
                    choice.map_or("App's own output", |route| PLAYBACK_NAMES[route]),
                ));
                unsafe {
                    item.setTarget(Some(self.as_ref()));
                    item.setAction(Some(sel!(appRoute:)));
                }
                item.setTag(
                    (index * APP_TAG_STRIDE + choice.map_or(0, |route| route + 1)) as isize,
                );
                if choice == rule.route {
                    item.setState(NSControlStateValueOn);
                }
                submenu.addItem(&item);
            }
            submenu.addItem(&App::get_separator(mtm));
            let mute = NSMenuItem::new(mtm);
            mute.setTitle(&NSString::from_str("Mute"));
            unsafe {
                mute.setTarget(Some(self.as_ref()));
                mute.setAction(Some(sel!(appMute:)));
            }
            mute.setTag(index as isize);
            if rule.muted {
                mute.setState(NSControlStateValueOn);
            }
            submenu.addItem(&mute);
            submenu.addItem(&self.slider_item(
                None,
                rule.volume.into(),
                APP_VOLUME_MAX,
                sel!(appVolume:),
                index,
            ));

            let muted = if rule.muted { ", muted" } else { "" };
            let item = NSMenuItem::new(mtm);
            item.setTitle(&NSString::from_str(&format!(
                "{} — {output}{muted}",
                app.name
            )));
            item.setSubmenu(Some(&submenu));
            menu.addItem(&item);
        }
        *self.ivars().menu_apps.borrow_mut() =
            apps.iter().map(|app| app.bundle_id.clone()).collect();

        menu.addItem(&App::get_separator(mtm));
        self.add_mic_items(menu);
        let health = NSMenu::new(mtm);
        health.setTitle(&NSString::from_str("Audio Health"));
        health.setDelegate(Some(ProtocolObject::from_ref(self)));
        self.update_health(&health);
        let item = App::get_header(mtm, "Audio Health");
        item.setSubmenu(Some(&health));
        menu.addItem(&item);
        menu.addItem(&App::get_separator(mtm));
        App::add_static_items(mtm, menu);
    }

    fn update_health(&self, menu: &NSMenu) {
        let (mut lines, mut details) = {
            let health = self.ivars().link.app_audio.health.lock().unwrap();
            (health.lines(), health.details())
        };
        let recorder = goxlr_audio::recorder_health();
        let state = if recorder.active { "Open" } else { "Inactive" };
        lines.push(format!(
            "Sampler Recorder   ·   {state}   ·   Gaps: {}   ·   Dropped frames: {}",
            recorder.gaps, recorder.dropped
        ));
        details.push(vec![
            format!(
                "Last block: {} frames   ·   Callbacks: {}",
                recorder.frames, recorder.callbacks
            ),
            format!(
                "Max callback delay: {:.2} ms",
                recorder.max_delay_us as f64 / 1000.0
            ),
            format!(
                "Since launch   ·   Timestamp gaps: {}   ·   Stream errors: {}",
                recorder.gaps, recorder.errors
            ),
        ]);
        self.update_rows(menu, &lines);
        // An inactive bridge has only one header. Keep the recorder accessible
        // and preserve open submenus across timer updates.
        let first = lines.len() - details.len();
        for (index, rows) in details.iter().enumerate() {
            if let Some(item) = menu.itemAtIndex((first + index) as isize) {
                let submenu = item.submenu().unwrap_or_else(|| {
                    let submenu = NSMenu::new(self.mtm());
                    item.setSubmenu(Some(&submenu));
                    submenu
                });
                self.update_rows(&submenu, rows);
            }
        }
    }

    fn update_rows(&self, menu: &NSMenu, lines: &[String]) {
        if menu.numberOfItems() as usize != lines.len() {
            menu.removeAllItems();
            for line in lines {
                menu.addItem(&App::get_header(self.mtm(), line));
            }
        } else {
            for (index, line) in lines.iter().enumerate() {
                if let Some(item) = menu.itemAtIndex(index as isize) {
                    item.setTitle(&NSString::from_str(line));
                }
            }
        }
    }

    // A submenu to forward a microphone outside the GoXLR into one of its playback channels.
    fn add_mic_items(&self, menu: &NSMenu) {
        let mtm = self.mtm();
        let mic = self.ivars().link.app_audio.mic();
        let forward = mic.forward.as_ref();
        let submenu = NSMenu::new(mtm);

        let choices = once(None).chain(mic.inputs.iter().map(Some));
        for (tag, input) in choices.enumerate() {
            let item = NSMenuItem::new(mtm);
            item.setTitle(&NSString::from_str(
                input.map_or("Off", |input| &input.name),
            ));
            unsafe {
                item.setTarget(Some(self.as_ref()));
                item.setAction(Some(sel!(micDevice:)));
            }
            item.setTag(tag as isize);
            if input.map(|input| &input.uid) == forward.map(|forward| &forward.uid) {
                item.setState(NSControlStateValueOn);
            }
            submenu.addItem(&item);
        }
        // Keep a forwarded device listed while it's disconnected, so it can be turned off.
        let missing = forward.filter(|f| !mic.inputs.iter().any(|input| input.uid == f.uid));
        if missing.is_some() {
            submenu.addItem(&App::get_header(mtm, "Selected device not connected"));
        }

        if let Some(forward) = forward {
            submenu.addItem(&App::get_separator(mtm));
            submenu.addItem(&App::get_header(mtm, "Play into"));
            for (route, name) in PLAYBACK_NAMES.iter().enumerate() {
                let item = NSMenuItem::new(mtm);
                item.setTitle(&NSString::from_str(name));
                unsafe {
                    item.setTarget(Some(self.as_ref()));
                    item.setAction(Some(sel!(micRoute:)));
                }
                item.setTag(route as isize);
                if route == forward.route {
                    item.setState(NSControlStateValueOn);
                }
                submenu.addItem(&item);
            }
            submenu.addItem(&App::get_separator(mtm));
            submenu.addItem(&self.slider_item(
                None,
                forward.volume.into(),
                APP_VOLUME_MAX,
                sel!(micVolume:),
                0,
            ));
        }
        *self.ivars().menu_inputs.borrow_mut() =
            mic.inputs.iter().map(|input| input.uid.clone()).collect();

        let title = match forward {
            Some(forward) => {
                let name = mic
                    .inputs
                    .iter()
                    .find(|input| input.uid == forward.uid)
                    .map_or("not connected", |input| &input.name);
                let route = PLAYBACK_NAMES.get(forward.route).unwrap_or(&"?");
                format!("Extra Microphone — {name} → {route}")
            }
            None => "Extra Microphone — Off".to_string(),
        };
        let item = NSMenuItem::new(mtm);
        item.setTitle(&NSString::from_str(&title));
        item.setSubmenu(Some(&submenu));
        menu.addItem(&item);
    }

    // A menu row holding a label and a continuous slider which sends `action` to us. Without a
    // label, it shows the slider's value in percent.
    fn slider_item(
        &self,
        label: Option<&str>,
        value: f64,
        max: f64,
        action: Sel,
        tag: usize,
    ) -> Retained<NSMenuItem> {
        let mtm = self.mtm();
        let frame = NSRect::new(NSPoint::new(0., 0.), NSSize::new(260., 28.));
        let view = NSView::initWithFrame(NSView::alloc(mtm), frame);

        let text = NSTextField::labelWithString(&NSString::from_str(label.unwrap_or("")), mtm);
        text.setFont(Some(&NSFont::menuFontOfSize(0.)));
        text.setFrame(NSRect::new(NSPoint::new(20., 5.), NSSize::new(62., 18.)));

        let frame = NSRect::new(NSPoint::new(86., 4.), NSSize::new(158., 20.));
        let slider = ScrollSlider::new(mtm, frame, label.is_none().then(|| text.clone()));
        let target: &AnyObject = self.as_ref();
        slider.setMinValue(0.);
        slider.setMaxValue(max);
        slider.setDoubleValue(value);
        unsafe {
            slider.setTarget(Some(target));
            slider.setAction(Some(action));
        }
        slider.setContinuous(true);
        slider.setTag(tag as isize);
        slider.update_label();

        view.addSubview(&text);
        view.addSubview(&slider);
        let item = NSMenuItem::new(mtm);
        item.setView(Some(&view));
        item
    }
}

pub(crate) struct SliderState {
    // Shows the value in percent, for sliders without a name.
    percent_label: Option<Retained<NSTextField>>,
}

define_class! {
    // A menu slider that also follows the scroll wheel.
    #[unsafe(super(NSSlider, NSControl, NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "GoXLRScrollSlider"]
    #[ivars = SliderState]
    pub(crate) struct ScrollSlider;

    impl ScrollSlider {
        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            // Up (away from the user) raises the value, whatever the scroll direction setting.
            let mut delta = event.scrollingDeltaY();
            if event.isDirectionInvertedFromDevice() {
                delta = -delta;
            }
            // Trackpads report points rather than wheel notches.
            if event.hasPreciseScrollingDeltas() {
                delta /= 10.;
            }
            let (min, max) = (self.minValue(), self.maxValue());
            let current = self.doubleValue();
            let value = (current + delta * (max - min) * SCROLL_STEP).clamp(min, max);
            if value == current {
                return;
            }
            self.setDoubleValue(value);
            // Report it like a drag, so the change goes through the same path.
            unsafe {
                self.sendAction_to(self.action(), self.target().as_deref());
            }
        }
    }
}

impl ScrollSlider {
    fn new(
        mtm: MainThreadMarker,
        frame: NSRect,
        percent_label: Option<Retained<NSTextField>>,
    ) -> Retained<Self> {
        let slider = mtm.alloc().set_ivars(SliderState { percent_label });
        unsafe { msg_send![super(slider), initWithFrame: frame] }
    }

    fn update_label(&self) {
        if let Some(label) = &self.ivars().percent_label {
            let percent = self.doubleValue().round();
            label.setStringValue(&NSString::from_str(&format!("{percent} %")));
        }
    }
}
