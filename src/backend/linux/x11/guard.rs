//! Observe XI2 raw keys and buttons on a thread for the lifetime of a plan.
//!
//! Raw input has a source device but no originating client ID. Other programs
//! using XTEST use the same virtual devices as us, so ignoring these devices
//! would miss that input. Instead, issue our presses on the observing connection
//! inside a short server grab. Drain older events after acquiring the grab, then
//! count out just one matching press from an XTEST source before ungrabbing.
//! No competing client request can run between those two barriers; physical
//! input can still arrive, but has a different source. An absent matching event
//! does not leave a credit that could consume later foreign XTEST input.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xinput::{ConnectionExt as _, Device, DeviceType, EventMask, KeyEventFlags, XIEventMask};
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use super::{windows::Xserver, x};
use crate::backend::x11_logic::keysym;
use crate::backend::{AppInfo, InputGuard, Interruption, TakeoverError};
use crate::keys::Key;

const POLL_INTERVAL: Duration = Duration::from_millis(8);
const ESC_WINDOW_MS: u32 = 1000;

static CURRENT: Mutex<Weak<Mutex<Watch>>> = Mutex::new(Weak::new());

fn require_xi2(conn: &RustConnection) -> Result<u16, String> {
    let version = x(
        x(conn.xinput_xi_query_version(2, 2), "querying XInput 2")?.reply(),
        "XInput 2 is not available on this X server",
    )?;
    if version.major_version < 2 {
        return Err("XInput 2 is not available on this X server".into());
    }
    Ok(version.minor_version)
}

pub fn input_watch_support() -> Result<(), String> {
    let (conn, _) = x(super::connect(), "cannot connect to the X server")?;
    require_xi2(&conn).map(|_| ())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Delivery,
    ReadOnly,
    Control,
}

pub(super) struct Watch {
    server: Xserver,
    app: Option<AppInfo>,
    /// Cached in event order under an EWMH WM. The click that changes the
    /// active window still belongs to the state before its PropertyNotify.
    target_active: Option<bool>,
    xtest_keys: Vec<u16>,
    xtest_buttons: Vec<u16>,
    own_held_keys: HashSet<u8>,
    strict: bool,
    mode: Mode,
    escape: Option<u8>,
    last_escape: Option<u32>,
    interrupted: Option<Interruption>,
    warning: Option<String>,
    last_keyboard_or_click: Option<Instant>,
}

impl Watch {
    fn select(server: &Xserver, strict: bool, mode: Mode) -> Result<(), String> {
        let mut events = XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_BUTTON_PRESS;
        if strict {
            events |= XIEventMask::RAW_KEY_RELEASE | XIEventMask::RAW_BUTTON_RELEASE | XIEventMask::RAW_MOTION;
        }
        let raw = EventMask { deviceid: Device::ALL_MASTER.into(), mask: vec![events] };
        let with_hierarchy;
        let masks = if mode == Mode::Delivery {
            std::slice::from_ref(&raw)
        } else {
            with_hierarchy = [raw, EventMask { deviceid: Device::ALL.into(), mask: vec![XIEventMask::HIERARCHY] }];
            &with_hierarchy
        };
        for root in &server.conn.setup().roots {
            x(
                x(
                    server.conn.xinput_xi_select_events(root.root, masks),
                    "selecting XInput 2 raw events",
                )?.check(),
                "selecting XInput 2 raw events",
            )?;
        }
        Ok(())
    }

    fn xtest_devices(server: &Xserver) -> Result<(Vec<u16>, Vec<u16>), String> {
        let devices = x(
            x(
                server.conn.xinput_xi_query_device(Device::ALL),
                "listing XInput 2 devices",
            )?
            .reply(),
            "listing XInput 2 devices",
        )?;
        let mut xtest_keys = Vec::new();
        let mut xtest_buttons = Vec::new();
        for device in devices.infos {
            if device.name.ends_with(b" XTEST keyboard") {
                xtest_keys.push(device.deviceid);
            } else if device.name.ends_with(b" XTEST pointer") {
                xtest_buttons.push(device.deviceid);
            }
        }
        if server.check_xtest().is_ok() && (xtest_keys.is_empty() || xtest_buttons.is_empty()) {
            return Err("XInput 2 did not identify the XTEST source devices".into());
        }
        Ok((xtest_keys, xtest_buttons))
    }

    fn start(app: Option<&AppInfo>, mode: Mode) -> Result<Self, String> {
        let server = Xserver::connect()?;
        let minor = require_xi2(&server.conn)?;
        Self::select(&server, false, mode)?;
        let (xtest_keys, xtest_buttons) = Self::xtest_devices(&server)?;
        let target_active = if let Some(app) = app.filter(|_| server.active_property().is_some()) {
            x(
                x(
                    server.conn.change_window_attributes(
                        server.root,
                        &xproto::ChangeWindowAttributesAux::new()
                            .event_mask(xproto::EventMask::PROPERTY_CHANGE),
                    ),
                    "watching X window activation",
                )?
                .check(),
                "watching X window activation",
            )?;
            Some(target_is_active(&server, app))
        } else {
            None
        };
        let escape = server
            .keymap()?
            .lookup(keysym(Key::Escape))
            .map(|key| key.keycode);
        let warning = if minor == 0 {
            Some("XInput 2.0 cannot observe input during another client's device grab.".into())
        } else if escape.is_none() {
            Some(
                "The keyboard mapping has no Escape key; double Escape cannot stop this run."
                    .into(),
            )
        } else {
            None
        };
        Ok(Self {
            server,
            app: app.cloned(),
            target_active,
            xtest_keys,
            xtest_buttons,
            escape,
            last_escape: None,
            interrupted: None,
            warning,
            own_held_keys: HashSet::new(),
            strict: false,
            mode,
            last_keyboard_or_click: None,
        })
    }

    fn drain(&mut self, mut own_press: Option<(u8, u8)>) -> Result<(), String> {
        while let Some(event) = x(
            self.server.conn.poll_for_event(),
            "reading XInput 2 raw events",
        )? {
            let (kind, source, detail, repeat, time) = match event {
                Event::XinputRawKeyPress(e) => (
                    xproto::KEY_PRESS_EVENT,
                    e.sourceid,
                    e.detail,
                    e.flags.contains(KeyEventFlags::KEY_REPEAT),
                    e.time,
                ),
                Event::XinputRawButtonPress(e) => (
                    xproto::BUTTON_PRESS_EVENT,
                    e.sourceid,
                    e.detail,
                    false,
                    e.time,
                ),
                Event::XinputRawKeyRelease(e) if self.strict => (
                    xproto::KEY_RELEASE_EVENT, e.sourceid, e.detail, false, e.time,
                ),
                Event::XinputRawButtonRelease(e) if self.strict => (
                    xproto::BUTTON_RELEASE_EVENT, e.sourceid, e.detail, false, e.time,
                ),
                Event::XinputRawMotion(e) if self.strict => (
                    xproto::MOTION_NOTIFY_EVENT, e.sourceid, 0, false, e.time,
                ),
                Event::PropertyNotify(e)
                    if e.window == self.server.root
                        && Some(e.atom) == self.server.active_property() =>
                {
                    self.target_active = self
                        .app
                        .as_ref()
                        .map(|app| target_is_active(&self.server, app));
                    continue;
                }
                Event::XinputHierarchy(_) if self.mode != Mode::Delivery => {
                    // A background plan can add its XTEST seat after a reader
                    // opens. Refresh before processing the seat's raw events.
                    (self.xtest_keys, self.xtest_buttons) = Self::xtest_devices(&self.server)?;
                    continue;
                }
                Event::MappingNotify(_) => {
                    self.escape = self
                        .server
                        .keymap()?
                        .lookup(keysym(Key::Escape))
                        .map(|key| key.keycode);
                    continue;
                }
                _ => continue,
            };
            let Ok(detail) = u8::try_from(detail) else {
                continue;
            };
            let key_press = kind == xproto::KEY_PRESS_EVENT;
            let xtest = if key_press || kind == xproto::KEY_RELEASE_EVENT {
                &self.xtest_keys
            } else {
                &self.xtest_buttons
            }
            .contains(&source);
            if xtest && own_press == Some((kind, detail)) && !repeat {
                own_press = None;
                continue;
            }
            if xtest && key_press && repeat && self.own_held_keys.contains(&detail) {
                continue;
            }
            // Independent watchers cannot attribute a request to a sender.
            // Only the delivery watcher can match and subtract its own events.
            if xtest && self.mode != Mode::Delivery {
                continue;
            }
            if let Some(last) = &mut self.last_keyboard_or_click {
                *last = Instant::now();
            }
            if key_press && !repeat && Some(detail) == self.escape {
                if self
                    .last_escape
                    .is_some_and(|last| time.wrapping_sub(last) <= ESC_WINDOW_MS)
                {
                    self.interrupted = Some(Interruption::UserAbort);
                    self.last_escape = None;
                } else {
                    self.last_escape = Some(time);
                }
            }
            if self.mode != Mode::Control && self.interrupted.is_none()
                && (self.strict || self.app.as_ref().is_none_or(|app| {
                    self.target_active
                        .unwrap_or_else(|| target_is_active(&self.server, app))
                }))
            {
                self.interrupted = Some(Interruption::UserIntervened);
            }
        }
        Ok(())
    }

    fn fake(
        &mut self,
        kind: u8,
        detail: u8,
        at: (i16, i16),
        check: Option<impl FnOnce(&Xserver) -> Result<(), TakeoverError>>,
    ) -> Result<(), TakeoverError> {
        let press = matches!(kind, xproto::KEY_PRESS_EVENT | xproto::BUTTON_PRESS_EVENT);
        if !press && check.is_none() && !self.strict {
            let sent = send(&self.server, kind, detail, at);
            if kind == xproto::KEY_RELEASE_EVENT {
                self.own_held_keys.remove(&detail);
            }
            return sent.map_err(TakeoverError::failed);
        }
        grab(&self.server)?;
        let result = (|| {
            self.drain(None).map_err(TakeoverError::failed)?;
            if let Some(check) = check {
                if self.interrupted.is_some() {
                    return Err(TakeoverError::new(
                        crate::backend::takeover::TakeoverErrorKind::Stopped,
                        "user input interrupted the takeover",
                    ));
                }
                check(&self.server)?;
            }
            send(&self.server, kind, detail, at).map_err(TakeoverError::failed)?;
            if press || self.strict {
                self.drain(Some((kind, detail)))
                    .map_err(TakeoverError::failed)?;
            }
            if kind == xproto::KEY_PRESS_EVENT {
                self.own_held_keys.insert(detail);
            } else if kind == xproto::KEY_RELEASE_EVENT {
                self.own_held_keys.remove(&detail);
            }
            Ok(())
        })();
        result.and(ungrab(&self.server))
    }
}

fn target_is_active(server: &Xserver, wanted: &AppInfo) -> bool {
    server.active_window().is_some_and(|window| {
        let actual = server.window_app(window);
        actual.pid == wanted.pid
            || (actual.pid == 0
                && wanted
                    .aliases
                    .iter()
                    .chain([&wanted.name, &wanted.process])
                    .any(|name| {
                        actual
                            .aliases
                            .iter()
                            .any(|alias| name.eq_ignore_ascii_case(alias))
                    }))
    })
}

pub(super) type Feed = Weak<Mutex<Watch>>;

pub(super) fn with_sender<T>(
    server: &Xserver,
    feed: &Feed,
    action: impl FnOnce(&Xserver) -> T,
) -> T {
    if let Some(watch) = feed.upgrade() {
        action(&watch.lock().unwrap().server)
    } else {
        action(server)
    }
}

pub(super) fn current() -> Weak<Mutex<Watch>> {
    CURRENT.lock().unwrap().clone()
}

pub(super) fn track_held(feed: &Feed, enable: bool) -> Result<(), TakeoverError> {
    let watch = feed.upgrade().ok_or_else(|| TakeoverError::unavailable("cannot monitor the held X11 input"))?;
    let mut watch = watch.lock().unwrap();
    if watch.strict != enable {
        Watch::select(&watch.server, enable, watch.mode).map_err(TakeoverError::failed)?;
        watch.strict = enable;
    }
    Ok(())
}

pub(super) fn interrupted(feed: &Weak<Mutex<Watch>>) -> bool {
    feed.upgrade()
        .is_some_and(|watch| watch.lock().unwrap().interrupted.is_some())
}

pub(super) fn fake(
    server: &Xserver,
    feed: &Weak<Mutex<Watch>>,
    kind: u8,
    detail: u8,
    at: (i16, i16),
) -> Result<(), String> {
    if let Some(watch) = feed.upgrade() {
        watch
            .lock()
            .unwrap()
            .fake(
                kind,
                detail,
                at,
                None::<fn(&Xserver) -> Result<(), TakeoverError>>,
            )
            .map_err(|e| e.message)
    } else {
        send(server, kind, detail, at)
    }
}

/// Check the recipient and send on the same grabbed connection so another X
/// client cannot change stacking or input shape between those requests.
pub(super) fn fake_checked(
    server: &Xserver,
    feed: &Weak<Mutex<Watch>>,
    kind: u8,
    detail: u8,
    at: (i16, i16),
    check: impl FnOnce(&Xserver) -> Result<(), TakeoverError>,
) -> Result<(), TakeoverError> {
    if let Some(watch) = feed.upgrade() {
        return watch.lock().unwrap().fake(kind, detail, at, Some(check));
    }
    grab(server)?;
    let result =
        check(server).and_then(|()| send(server, kind, detail, at).map_err(TakeoverError::failed));
    result.and(ungrab(server))
}

fn grab(server: &Xserver) -> Result<(), TakeoverError> {
    x(server.conn.grab_server(), "serializing XTEST input")
        .and_then(|cookie| x(cookie.check(), "serializing XTEST input"))
        .map_err(TakeoverError::failed)
}

fn ungrab(server: &Xserver) -> Result<(), TakeoverError> {
    x(server.conn.ungrab_server(), "releasing the X server")
        .and_then(|cookie| {
            cookie.ignore_error();
            x(server.conn.flush(), "releasing the X server")
        })
        .map_err(TakeoverError::failed)
}

pub(crate) fn release_guard_event(value: serde_json::Value) {
    let Some(kind) = value["kind"].as_u64().and_then(|v| u8::try_from(v).ok()) else {
        return;
    };
    let Some(detail) = value["detail"].as_u64().and_then(|v| u8::try_from(v).ok()) else {
        return;
    };
    if matches!(kind, xproto::KEY_RELEASE_EVENT | xproto::BUTTON_RELEASE_EVENT) {
        if let Ok(server) = Xserver::connect() {
            let _ = send(&server, kind, detail, (0, 0));
        }
    }
}

fn send(server: &Xserver, kind: u8, detail: u8, at: (i16, i16)) -> Result<(), String> {
    let sent = x(
        server
            .conn
            .xtest_fake_input(kind, detail, 0, server.root, at.0, at.1, 0),
        "sending XTEST input",
    )?;
    // Use the same server round trip for device-event delivery and checking
    // the preceding request's error; the check needs no second round trip.
    x(
        x(server.conn.get_input_focus(), "synchronizing XTEST input")?.reply(),
        "synchronizing XTEST input",
    )?;
    x(sent.check(), "sending XTEST input")
}

struct Guard {
    watch: Option<Arc<Mutex<Watch>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    warning: Option<String>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.thread.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

impl InputGuard for Guard {
    fn poll(&mut self) -> Option<Interruption> {
        self.watch.as_ref()?.lock().unwrap().interrupted
    }

    fn warnings(&self) -> Vec<String> {
        self.warning
            .iter()
            .cloned()
            .chain(
                self.watch
                    .as_ref()
                    .and_then(|watch| watch.lock().unwrap().warning.clone()),
            )
            .collect()
    }
}

pub(in crate::backend::linux) fn idle_check(quiet: Duration) -> Result<crate::backend::IdleCheck, String> {
    let mut watch = Watch::start(None, Mode::Delivery)?;
    if require_xi2(&watch.server.conn)? == 0 {
        return Err("XInput 2.0 cannot observe input during another client's device grab".into());
    }
    let devices = x(
        x(watch.server.conn.xinput_xi_query_device(Device::ALL), "listing X11 seats")?.reply(),
        "listing X11 seats",
    )?;
    let owned = super::background::owned_pointer(&watch.server, &devices.infos);
    let mut pointers = devices.infos.iter()
        .filter(|device| device.type_ == DeviceType::MASTER_POINTER && Some(device.deviceid) != owned);
    let pointer = pointers.next().filter(|_| pointers.next().is_none())
        .ok_or("cannot verify keyboard state on a display with more than one X11 seat")?
        .deviceid;
    watch.last_keyboard_or_click = Some(Instant::now());
    Ok(crate::backend::IdleCheck::new(move || {
        watch.drain(None)?;
        if watch.last_keyboard_or_click.is_some_and(|last| last.elapsed() < quiet) {
            return Ok(false);
        }
        let server = &watch.server;
        let keys = x(x(server.conn.query_keymap(), "checking for held X11 keys")?.reply(), "checking for held X11 keys")?;
        let state = x(
            x(server.conn.xinput_xi_query_pointer(server.root, pointer), "checking for held X11 buttons")?.reply(),
            "checking for held X11 buttons",
        )?;
        let held = keys.keys.iter().any(|&word| word != 0)
            || state.buttons.iter().any(|&word| word != 0)
            || state.mods.base != 0
            || state.mods.latched != 0;
        watch.drain(None)?;
        Ok(!held && watch.last_keyboard_or_click.is_some_and(|last| last.elapsed() >= quiet))
    }))
}

pub fn input_guard(app: Option<&AppInfo>) -> Box<dyn InputGuard> {
    create_guard(app, Mode::Delivery)
}

pub(in crate::backend::linux) fn read_input_guard(app: Option<&AppInfo>) -> Box<dyn InputGuard> {
    create_guard(app, Mode::ReadOnly)
}

pub(super) fn control_guard() -> Box<dyn InputGuard> {
    create_guard(None, Mode::Control)
}

fn create_guard(app: Option<&AppInfo>, mode: Mode) -> Box<dyn InputGuard> {
    let mut guard = Guard {
        watch: None,
        stop: Arc::new(AtomicBool::new(false)),
        thread: None,
        warning: None,
    };
    let started = Watch::start(app, mode).and_then(|watch| {
        let watch = Arc::new(Mutex::new(watch));
        let stop = Arc::clone(&guard.stop);
        let reader = Arc::clone(&watch);
        let worker = thread::Builder::new()
            .name("x11-input-watch".into())
            .spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    {
                        let mut reader = reader.lock().unwrap();
                        if let Err(reason) = reader.drain(None) {
                            reader.warning =
                                Some(format!("The X11 input monitor stopped: {reason}."));
                            break;
                        }
                    }
                    thread::park_timeout(POLL_INTERVAL);
                }
            })
            .map_err(|e| format!("cannot start the XInput 2 monitor: {e}"))?;
        if mode == Mode::Delivery {
            *CURRENT.lock().unwrap() = Arc::downgrade(&watch);
        }
        Ok((watch, worker))
    });
    match started {
        Ok((watch, worker)) => {
            guard.watch = Some(watch);
            guard.thread = Some(worker);
        }
        Err(reason) => {
            guard.warning = Some(format!("X11 user input is not monitored: {reason}. Typing, clicking, and double Escape will not interrupt this run."));
        }
    }
    Box::new(guard)
}
