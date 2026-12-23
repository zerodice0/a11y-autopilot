//! Synthetic input, window geometry and screenshots on Wayland.

mod banner;
mod capture;
mod kwin;
mod umbriel;
mod umbriel_capture;
mod wire;
use super::password;
pub(super) use banner::show as show_banner;

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use super::atspi::{self, state, AtspiRef, Bus};
use super::native::{self, NativeWindow};
use super::{portal, SCREENSHOT_WAIT};
use crate::backend::{
    AppInfo, BackendError, BackendResult, Button, Capture, CaptureRequest, ClickOpts, DisplayInfo,
    DragOpts, InputGuard, InputSession, NoGuard, Rect, SessionTarget, StopCheck, TakeoverError,
    TakeoverErrorKind as Kind, WindowInfo, WindowState,
};
use crate::banner::Banner;
use crate::keys::{Key, KeyCombo, Modifiers};
use crate::safety;
use kwin::{Snapshot, Window};
use password::scan_password_fields;
use portal::RemoteDesktop;

type Outcome = Result<(), TakeoverError>;
const POLL: Duration = Duration::from_millis(12);

/// Whether the Wayland portal advertises synthetic keyboard and pointer input.
pub fn support() -> Outcome {
    if umbriel::session() {
        umbriel::support().map_err(TakeoverError::unavailable)
    } else {
        portal::input_support()
    }
}

pub fn displays() -> BackendResult<Vec<DisplayInfo>> {
    if umbriel::session() {
        umbriel::displays()
    } else {
        snapshot().map(|desktop| desktop.displays())
    }
    .map_err(BackendError::unsupported)
}

fn snapshot() -> Result<Snapshot, String> {
    Desktop::connect()?.snapshot()
}

/// Lists compositor toplevels whether or not their apps register with AT-SPI.
pub fn native_windows() -> BackendResult<Vec<NativeWindow>> {
    let desktop = snapshot().map_err(BackendError::unsupported)?;
    Ok(desktop
        .windows
        .into_iter()
        .filter(|window| window.toplevel)
        .map(|window| {
            let frame = window.frame();
            let focused = desktop.active.as_deref() == Some(window.id.as_str());
            let app_id = if window.app_id.is_empty() {
                window.class
            } else {
                window.app_id
            };
            NativeWindow {
                id: window.id,
                pid: u32::try_from(window.pid).ok().filter(|pid| *pid != 0),
                title: window.caption,
                app_id: (!app_id.is_empty()).then_some(app_id),
                frame,
                focused,
                minimized: window.minimized,
            }
        })
        .collect())
}

enum Desktop {
    KWin(kwin::KWin),
    Umbriel,
}

impl Desktop {
    fn connect() -> Result<Self, String> {
        if umbriel::session() {
            Ok(Self::Umbriel)
        } else {
            kwin::KWin::connect().map(Self::KWin)
        }
    }

    fn snapshot(&self) -> Result<Snapshot, String> {
        match self {
            Self::KWin(kwin) => kwin.snapshot(),
            Self::Umbriel => umbriel::snapshot(),
        }
    }

    fn activate(&self, id: &str, expected: Option<&str>) -> Result<Snapshot, String> {
        match self {
            Self::KWin(kwin) => kwin.activate(id, expected),
            Self::Umbriel => umbriel::activate(id, expected),
        }
    }
}

enum Input {
    Portal(RemoteDesktop),
    Umbriel(Option<Box<umbriel::Input>>),
}

impl Input {
    fn supports_point(&self, x: f64, y: f64) -> bool {
        match self {
            Self::Portal(portal) => portal.streams.iter().any(|(_, rect)| rect.contains(x, y)),
            Self::Umbriel(input) => input
                .as_ref()
                .is_some_and(|input| input.bounds.iter().any(|rect| rect.contains(x, y))),
        }
    }

    fn deliver(
        &mut self,
        portal: impl FnOnce(&RemoteDesktop) -> Outcome,
        umbriel: impl FnOnce(&mut umbriel::Input) -> Result<(), String>,
    ) -> Outcome {
        match self {
            Self::Portal(input) => portal(input),
            Self::Umbriel(Some(input)) => umbriel(input).map_err(TakeoverError::failed),
            Self::Umbriel(None) => {
                Err(TakeoverError::failed("the Umbriel input session has ended"))
            }
        }
    }

    fn motion(&mut self, x: f64, y: f64) -> Outcome {
        self.deliver(|portal| portal.motion(x, y), |input| input.motion(x, y))
    }

    fn scroll(&mut self, axis: u32, ticks: i32) -> Outcome {
        self.deliver(
            |portal| portal.scroll(axis, ticks),
            |input| input.scroll(axis, ticks),
        )
    }

    fn close(&mut self) -> bool {
        match self {
            Self::Portal(portal) => portal.close(),
            Self::Umbriel(input) => {
                input.take();
                true
            }
        }
    }
}

/// Position, focus and minimized state of windows, in input order.
pub fn window_states(_bus: &Bus, windows: &[&WindowInfo<AtspiRef>]) -> Vec<WindowState> {
    let Ok(desktop) = snapshot() else {
        return vec![WindowState::default(); windows.len()];
    };
    windows
        .iter()
        .map(|window| match desktop.pick(window) {
            Ok(window) => WindowState {
                frame: Some(window.frame()),
                focused: desktop.active.as_deref() == Some(window.id.as_str()),
                minimized: window.minimized,
            },
            Err(_) => WindowState::default(),
        })
        .collect()
}

/// Translate a toolkit's window-relative AT-SPI geometry to logical screen points.
pub fn frame(
    bus: &Bus,
    window: &WindowInfo<AtspiRef>,
    el: &AtspiRef,
) -> BackendResult<Option<Rect>> {
    let Ok(desktop) = snapshot() else {
        return Ok(None);
    };
    let matched = desktop.pick(window)?;
    if el == &window.element {
        return Ok(Some(matched.frame()));
    }
    let (x, y, width, height) = bus
        .window_extents(el)
        .map_err(|e| atspi::backend_error(&e, "reading window-relative geometry"))?;
    if width <= 0 || height <= 0 || x == i32::MIN || y == i32::MIN {
        return Ok(None);
    }
    let origin = atspi_origin(matched);
    Ok(Some(Rect::new(
        origin.x + f64::from(x),
        origin.y + f64::from(y),
        width.into(),
        height.into(),
    )))
}

fn atspi_origin(window: &Window) -> Rect {
    if window.client() != window.frame() {
        window.client()
    } else {
        window.buffer()
    }
}

/// Offset used to convert between GetAccessibleAtPoint's window coordinates
/// and the compositor's global coordinates, including client decorations.
pub fn window_atspi_origin(window: &WindowInfo<AtspiRef>) -> BackendResult<(f64, f64)> {
    let desktop = snapshot().map_err(BackendError::unsupported)?;
    let origin = atspi_origin(desktop.pick(window)?);
    Ok((origin.x, origin.y))
}

pub fn capture(_bus: &Bus, request: &CaptureRequest<'_, AtspiRef>) -> BackendResult<Capture> {
    capture::capture(request)
}

/// RemoteDesktop has no passive physical-input stream. InputCapture diverts
/// devices and cannot be used as an input watcher during a takeover.
pub fn input_guard(_app: Option<&AppInfo>) -> Box<dyn InputGuard> {
    Box::new(NoGuard)
}

pub fn begin(
    bus: Arc<Bus>,
    target: SessionTarget<'_, AtspiRef>,
) -> Result<Box<dyn InputSession>, TakeoverError> {
    let desktop = Desktop::connect().map_err(|e| TakeoverError::unavailable(match target {
        SessionTarget::Window(_) => format!("window takeover needs KWin scripting or Umbriel compositor IPC: {e}"),
        SessionTarget::Screen => format!("cannot verify the focused window or what is under the pointer without compositor geometry: {e}"),
    }))?;
    let target = match target {
        SessionTarget::Screen => None,
        SessionTarget::Window(window) => {
            if let Some(reason) = safety::forbidden_reason(&window.app) {
                return Err(TakeoverError::new(Kind::Obstructed, reason));
            }
            let snapshot = desktop.snapshot().map_err(activation)?;
            let matched = snapshot.pick(window).map_err(|e| activation(e.message))?;
            window_safety(matched)?;
            let id = matched.id.clone();
            Some(Target {
                id,
                element: window.element.clone(),
                name: window.app.name.clone(),
            })
        }
    };
    let input = match desktop {
        Desktop::KWin(_) => Input::Portal(RemoteDesktop::start()?),
        Desktop::Umbriel => Input::Umbriel(Some(Box::new(
            umbriel::Input::start().map_err(TakeoverError::unavailable)?,
        ))),
    };
    let banner = Banner::start().map_err(|e| {
        TakeoverError::new(
            Kind::Banner,
            format!("cannot show the Wayland takeover banner: {e}"),
        )
    })?;
    let saved = desktop.snapshot().map_err(activation)?;
    let session = Takeover {
        desktop,
        bus,
        target,
        input,
        banner: Some(banner),
        previous_active: saved.active,
        previous_pointer: saved.pointer,
        last_pointer: None,
        keep_front: false,
    };
    if let Some(target) = &session.target {
        if matches!(session.desktop, Desktop::Umbriel)
            || session.previous_active.as_deref() != Some(target.id.as_str())
        {
            let restored = session
                .desktop
                .activate(&target.id, session.previous_active.as_deref())
                .map_err(activation)?;
            if restored.active.as_deref() != Some(target.id.as_str()) {
                return Err(activation(format!(
                    "the Wayland compositor did not activate {:?}; no input was sent",
                    target.name
                )));
            }
        }
    }
    Ok(Box::new(session))
}

fn activation(e: impl Into<String>) -> TakeoverError {
    TakeoverError::new(Kind::Activation, e)
}

struct Target {
    id: String,
    element: AtspiRef,
    name: String,
}

struct Takeover {
    desktop: Desktop,
    bus: Arc<Bus>,
    input: Input,
    target: Option<Target>,
    banner: Option<Banner>,
    previous_active: Option<String>,
    previous_pointer: Option<(f64, f64)>,
    last_pointer: Option<(f64, f64)>,
    keep_front: bool,
}

fn same_point(a: (f64, f64), b: (f64, f64)) -> bool {
    // KWin exposes an integer cursor position, even on a fractional-scale output.
    (a.0 - b.0).abs() <= 1.0 && (a.1 - b.1).abs() <= 1.0
}

fn window_safety(window: &Window) -> Outcome {
    let process = if window.pid > 0 {
        std::fs::read_to_string(format!("/proc/{}/comm", window.pid)).unwrap_or_default()
    } else {
        String::new()
    };
    let app = AppInfo {
        name: window.caption.clone(),
        bundle_id: (!window.app_id.is_empty()).then(|| window.app_id.clone()),
        process,
        pid: u32::try_from(window.pid).unwrap_or(0),
        aliases: vec![window.class.clone(), window.resource.clone()],
        handle: String::new(),
    };
    if let Some(reason) = safety::forbidden_reason(&app) {
        return Err(TakeoverError::new(
            Kind::Obstructed,
            format!("{}: {reason}; nothing was sent", window.caption),
        ));
    }
    Ok(())
}

impl Takeover {
    /// A native-only window has no accessible password field to inspect. Its
    /// compositor identity is still checked against forbidden apps, and the
    /// compositor retains enforcement for its lock screen and security UI.
    fn focused_root(&self, active: &Window) -> Result<Option<AtspiRef>, TakeoverError> {
        if let Some(target) = &self.target {
            return Ok(native::window_id(&target.element)
                .is_none()
                .then(|| target.element.clone()));
        }
        let registry = AtspiRef::new(atspi::REGISTRY_BUS, atspi::ROOT_PATH);
        let apps = self.bus.children(&registry).map_err(|e| {
            TakeoverError::failed(format!("cannot identify the focused app in AT-SPI: {e}"))
        })?;
        let probes = self.bus.app_probes(&apps);
        let roots = apps.into_iter().zip(probes).filter_map(|(root, (_, pid))| {
            pid.ok()
                .filter(|pid| *pid != 0 && i32::try_from(*pid) == Ok(active.pid))
                .map(|_| root)
        });
        let mut windows = Vec::new();
        for root in roots {
            windows.extend(self.bus.children(&root).map_err(|e| {
                TakeoverError::failed(format!(
                    "cannot identify the focused accessible window: {e}"
                ))
            })?);
        }
        match windows.len() {
            0 => Ok(None), // Self-drawn applications need not register with AT-SPI.
            1 => Ok(windows.pop()),
            _ => {
                let names = self.bus.names(&windows);
                let mut matching = windows.into_iter().zip(names).filter(|(_, name)| {
                    name.as_ref().ok().and_then(|name| name.as_deref())
                        == Some(active.caption.as_str())
                });
                let (first, second) = (matching.next(), matching.next());
                match (first, second) {
                    (Some((window, _)), None) => Ok(Some(window)),
                    _ => Err(TakeoverError::failed("cannot uniquely identify the focused accessible window to check password fields; no keyboard input was sent")),
                }
            }
        }
    }

    fn check_password(&self, active: &Window) -> Outcome {
        if let Some(root) = self.focused_root(active)? {
            let scan = scan_password_fields(&self.bus, &root);
            for field in &scan.fields {
                if self
                    .bus
                    .role_and_state(field)
                    .is_ok_and(|(_, words)| state::has(&words, state::FOCUSED))
                {
                    return Err(TakeoverError::new(
                        Kind::SecureField,
                        "the focused element is a password field; nothing was sent",
                    ));
                }
            }
            if !scan.complete {
                return Err(TakeoverError::new(Kind::SecureInput, "the focused window has too many accessibility elements to check for a password field; no keyboard input was sent"));
            }
        }
        Ok(())
    }

    fn ready(&mut self, point: Option<(f64, f64)>, keyboard: bool) -> Outcome {
        if !self.banner.as_mut().is_some_and(Banner::is_running) {
            return Err(TakeoverError::new(
                Kind::Banner,
                "the takeover banner is no longer on screen; nothing was sent",
            ));
        }
        let banner_pid = self
            .banner
            .as_ref()
            .and_then(|banner| i32::try_from(banner.pid()).ok());
        let snapshot = self.desktop.snapshot().map_err(|e| {
            TakeoverError::failed(format!(
                "cannot verify safe Wayland input delivery: {e}; nothing was sent"
            ))
        })?;
        let active = snapshot.active_window();
        if let Some(target) = &self.target {
            if active.is_none_or(|active| {
                active.id != target.id || !active.on_desktop || active.minimized
            }) {
                return Err(TakeoverError::new(
                    Kind::FocusLost,
                    format!(
                        "{:?} is in front instead of {:?}; nothing was sent",
                        active.map_or("no window", |window| window.caption.as_str()),
                        target.name
                    ),
                ));
            }
        }
        if let Some(active) = active {
            window_safety(active)?;
        }
        if let Some((x, y)) = point {
            if !self.input.supports_point(x, y) {
                return Err(TakeoverError::new(
                    Kind::Offscreen,
                    "the point is outside the shared Wayland monitors",
                ));
            }
            let candidates = snapshot
                .at(x, y)
                .filter(|window| Some(window.pid) != banner_pid);
            if matches!(self.desktop, Desktop::Umbriel) {
                if let Some(target) = active.filter(|_| self.target.is_some()) {
                    if !target.frame().contains(x, y) {
                        return Err(TakeoverError::new(
                            Kind::Obstructed,
                            "the point does not land in the target window; nothing was sent",
                        ));
                    }
                    for other in candidates {
                        // Surface input regions are not exposed. A transparent
                        // hole can still pass through to a protected surface.
                        window_safety(other)?;
                        if umbriel::covers(other, target) {
                            return Err(TakeoverError::new(
                                Kind::Obstructed,
                                format!(
                                    "cannot prove {:?} is above {:?} at the point; nothing was sent",
                                    target.caption, other.caption
                                ),
                            ));
                        }
                    }
                } else {
                    // Screen input has no known raise order. Check every
                    // candidate that could receive the event.
                    for window in candidates {
                        window_safety(window)?;
                    }
                }
            } else if let Some(window) = candidates.max_by_key(|window| window.stack) {
                window_safety(window)?;
                if self.target.is_some() && active.is_some_and(|active| active.pid != window.pid) {
                    return Err(TakeoverError::new(
                        Kind::Obstructed,
                        format!(
                            "the point is covered by {:?}; nothing was sent",
                            window.caption
                        ),
                    ));
                }
            } else if self.target.is_some() {
                return Err(TakeoverError::new(
                    Kind::Obstructed,
                    "the point does not land in the target window; nothing was sent",
                ));
            }
        }
        if let Some(last) = self.last_pointer {
            if snapshot
                .pointer
                .is_some_and(|pointer| !same_point(last, pointer))
            {
                return Err(TakeoverError::new(
                    Kind::FocusLost,
                    "the pointer moved outside the Wayland takeover; nothing was sent",
                ));
            }
        }
        if keyboard {
            let active = active.ok_or_else(|| {
                TakeoverError::new(
                    Kind::FocusLost,
                    "no window has keyboard focus; no key was sent",
                )
            })?;
            self.check_password(active)?;
            let current = self.desktop.snapshot().map_err(TakeoverError::failed)?;
            if current.active.as_deref() != Some(active.id.as_str()) {
                return Err(TakeoverError::new(Kind::FocusLost, "the focused window changed while checking for a password field; no key was sent"));
            }
        }
        Ok(())
    }

    /// Moves to where something is about to be pressed or scrolled. Umbriel only
    /// tells a window that the pointer entered it, and GTK gives a press that
    /// follows directly to the window instead of the widget under the pointer.
    /// Coming from beside the point makes the window see a movement as well.
    fn approach(&mut self, point: (f64, f64)) -> Outcome {
        if matches!(self.desktop, Desktop::Umbriel) {
            let beside = [(point.0 - 1.0, point.1), (point.0 + 1.0, point.1)]
                .into_iter()
                .find(|&(x, y)| self.input.supports_point(x, y))
                .unwrap_or(point);
            // GTK merges the movements of one display frame.
            for step in [beside, point] {
                self.motion(step)?;
                thread::sleep(Duration::from_millis(20));
            }
            return Ok(());
        }
        self.motion(point)
    }

    fn motion(&mut self, point: (f64, f64)) -> Outcome {
        self.input.motion(point.0, point.1)?;
        if matches!(self.desktop, Desktop::Umbriel) {
            self.last_pointer = Some(point);
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            let snapshot = self.desktop.snapshot().map_err(TakeoverError::failed)?;
            if snapshot
                .pointer
                .is_some_and(|pointer| same_point(pointer, point))
            {
                self.last_pointer = snapshot.pointer;
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(TakeoverError::failed("KWin did not move the pointer to the shared screen point; no button was pressed"));
            }
            thread::sleep(POLL);
        }
    }

    fn send(&mut self, event: Hold, down: bool) -> Outcome {
        self.input.deliver(
            |portal| match event {
                Hold::Key(key) => portal.keycode(key, down),
                Hold::Symbol(symbol) => portal.keysym(symbol, down),
                Hold::Button(button) => portal.button(button, down),
            },
            |input| match event {
                Hold::Key(key) => input.keycode(key, down),
                Hold::Symbol(symbol) => input.keysym(symbol, down),
                Hold::Button(button) => input.button(button, down),
            },
        )
    }

    /// Always attempts release, including a timed-out press that may have reached the portal.
    fn held(&mut self, event: Hold, f: impl FnOnce(&mut Self) -> Outcome) -> Outcome {
        let outcome = self.send(event, true).and_then(|()| f(self));
        let released = self.send(event, false);
        if released.is_err() {
            // Closing the portal session drops all emulated devices and their keys.
            self.input.close();
        }
        outcome.and(released)
    }

    fn with_keys(&mut self, keys: &[i32], action: impl FnOnce(&mut Self) -> Outcome) -> Outcome {
        if let Some((key, rest)) = keys.split_first() {
            self.held(Hold::Key(*key), |session| session.with_keys(rest, action))
        } else {
            action(self)
        }
    }
}

#[derive(Clone, Copy)]
enum Hold {
    Key(i32),
    Symbol(i32),
    Button(i32),
}

fn stopped(stop: &mut StopCheck<'_>) -> Outcome {
    if stop() {
        Err(TakeoverError::new(
            Kind::Stopped,
            "the input operation was stopped",
        ))
    } else {
        Ok(())
    }
}

fn pause(duration: Duration, stop: &mut StopCheck<'_>) -> Outcome {
    let until = Instant::now() + duration;
    loop {
        stopped(stop)?;
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        thread::sleep(POLL.min(left));
    }
}

fn button_code(button: Button) -> i32 {
    match button {
        Button::Left => 0x110,
        Button::Right => 0x111,
        Button::Middle => 0x112,
    }
}

fn key_code(key: Key) -> Result<i32, TakeoverError> {
    // Linux evdev codes (not X11's evdev code + 8).
    let code = match key {
        Key::Char(c) => {
            const ROWS: [(i32, &str); 4] = [
                (2, "1234567890-="),
                (16, "qwertyuiop[]"),
                (30, "asdfghjkl;'`"),
                (43, "\\zxcvbnm,./"),
            ];
            ROWS.iter()
                .find_map(|(base, row)| row.find(c).map(|offset| base + offset as i32))
                .ok_or_else(|| {
                    TakeoverError::failed(format!("{c:?} does not name a Linux evdev key"))
                })?
        }
        Key::Escape => 1,
        Key::Backspace => 14,
        Key::Tab => 15,
        Key::Return => 28,
        Key::Space => 57,
        Key::Home => 102,
        Key::Up => 103,
        Key::PageUp => 104,
        Key::Left => 105,
        Key::Right => 106,
        Key::End => 107,
        Key::Down => 108,
        Key::PageDown => 109,
        Key::ForwardDelete => 111,
        Key::F(n @ 1..=10) => 58 + i32::from(n),
        Key::F(11) => 87,
        Key::F(12) => 88,
        Key::F(n @ 13..=20) => 170 + i32::from(n),
        Key::F(n) => {
            return Err(TakeoverError::failed(format!(
                "F{n} has no supported Linux keycode"
            )))
        }
    };
    Ok(code)
}

fn keys_for(modifiers: Modifiers, extra: &[Key]) -> Result<Vec<i32>, TakeoverError> {
    let mut keys = Vec::with_capacity(extra.len() + 4);
    keys.extend(
        [
            (modifiers.ctrl, 29),
            (modifiers.shift, 42),
            (modifiers.alt, 56),
            (modifiers.meta, 125),
        ]
        .into_iter()
        .filter_map(|(held, code)| held.then_some(code)),
    );
    for &key in extra {
        let code = key_code(key)?;
        if !keys.contains(&code) {
            keys.push(code);
        }
    }
    Ok(keys)
}

fn text_event(c: char, virtual_keyboard: bool) -> Result<(Hold, bool), TakeoverError> {
    // KWin's RemoteDesktop keysym channel cannot guarantee a client receives a
    // temporary Unicode keymap. Preflight instead of accepting silently lost characters.
    let event = match c {
        '\n' | '\r' => (Hold::Key(28), false),
        '\t' => (Hold::Key(15), false),
        'A'..='Z' => (Hold::Key(key_code(Key::Char(c.to_ascii_lowercase()))?), true),
        'a'..='z' | '0'..='9' => (Hold::Key(key_code(Key::Char(c))?), false),
        ' ' if !virtual_keyboard => (Hold::Symbol(' ' as i32), false),
        ' ' => (Hold::Key(57), false),
        _ if r#"~!@#$%^&*()_+{}|:"<>?"#.contains(c) => {
            const SHIFTED: &str = r#"~!@#$%^&*()_+{}|:"<>?"#;
            const UNSHIFTED: &[u8] = b"`1234567890-=[]\\;',./";
            let index = SHIFTED.find(c).expect("shifted punctuation");
            (Hold::Key(key_code(Key::Char(char::from(UNSHIFTED[index])))?), true)
        }
        '\u{21}'..='\u{7e}' => (Hold::Key(key_code(Key::Char(c))?), false),
        c if virtual_keyboard && !c.is_control() => (Hold::Symbol(c as i32), false),
        _ => return Err(TakeoverError::failed(format!(
            "cannot reliably type U+{:04X} through this Wayland input path; no text was sent. Use insertText or setValue on the accessible field, or explicitly write with desktop_clipboard and paste with ctrl+v (ctrl+shift+v in terminals)",
            u32::from(c)
        ))),
    };
    Ok(event)
}

impl InputSession for Takeover {
    fn click(&mut self, x: f64, y: f64, opts: &ClickOpts, stop: &mut StopCheck<'_>) -> Outcome {
        let keys = keys_for(opts.modifiers, &opts.keys)?;
        let point = Some((x, y));
        stopped(stop)?;
        self.ready(point, !keys.is_empty())?;
        self.approach((x, y))?;
        self.ready(point, !keys.is_empty())?;
        self.with_keys(&keys, |session| {
            for i in 0..opts.count {
                if i != 0 {
                    pause(Duration::from_millis(35), stop)?;
                    session.ready(point, !keys.is_empty())?;
                }
                stopped(stop)?;
                session.held(Hold::Button(button_code(opts.button)), |_| {
                    pause(opts.hold.max(POLL), stop)
                })?;
            }
            Ok(())
        })
    }

    fn move_to(&mut self, x: f64, y: f64) -> Outcome {
        self.ready(Some((x, y)), false)?;
        self.approach((x, y))
    }

    fn drag(&mut self, path: &[(f64, f64)], opts: &DragOpts, stop: &mut StopCheck<'_>) -> Outcome {
        let Some((&first, rest)) = path.split_first().filter(|(_, rest)| !rest.is_empty()) else {
            return Err(TakeoverError::failed(
                "a drag needs at least two screen points",
            ));
        };
        let keys = keys_for(opts.modifiers, &opts.keys)?;
        stopped(stop)?;
        for &point in path {
            self.ready(Some(point), !keys.is_empty())?;
        }
        self.approach(first)?;
        self.ready(Some(first), !keys.is_empty())?;
        let duration = if opts.duration.is_zero() {
            Duration::from_millis(300)
        } else {
            opts.duration
        };
        let segment = duration / (rest.len() as u32);
        self.with_keys(&keys, |session| {
            session.held(Hold::Button(button_code(opts.button)), |session| {
                let mut start = first;
                for &finish in rest {
                    let samples = ((segment.as_millis() / 35).clamp(1, 120)) as u32;
                    for i in 1..=samples {
                        pause(segment / samples, stop)?;
                        let t = f64::from(i) / f64::from(samples);
                        let point = (
                            start.0 + (finish.0 - start.0) * t,
                            start.1 + (finish.1 - start.1) * t,
                        );
                        session.ready(Some(point), false)?;
                        session.motion(point)?;
                    }
                    start = finish;
                }
                Ok(())
            })
        })
    }

    fn scroll(&mut self, x: f64, y: f64, dx: f64, dy: f64, modifiers: Modifiers) -> Outcome {
        let keys = keys_for(modifiers, &[])?;
        let point = Some((x, y));
        self.ready(point, !keys.is_empty())?;
        self.approach((x, y))?;
        self.ready(point, !keys.is_empty())?;
        self.with_keys(&keys, |session| {
            for (axis, delta) in [(0, dy), (1, dx)] {
                if delta != 0.0 {
                    let ticks = (delta / 100.0).abs().round().max(1.0).copysign(delta) as i32;
                    session.input.scroll(axis, ticks)?;
                }
            }
            Ok(())
        })
    }

    fn key(&mut self, combo: &KeyCombo, hold: Duration, stop: &mut StopCheck<'_>) -> Outcome {
        let keys = keys_for(combo.modifiers, &[])?;
        let key = key_code(combo.key)?;
        stopped(stop)?;
        self.ready(None, true)?;
        self.with_keys(&keys, |session| {
            session.held(Hold::Key(key), |_| pause(hold.max(POLL), stop))
        })
    }

    fn check_text(&mut self, text: &str) -> Outcome {
        let virtual_keyboard = matches!(self.input, Input::Umbriel(_));
        text.chars()
            .try_for_each(|c| text_event(c, virtual_keyboard).map(|_| ()))
    }

    fn type_text(&mut self, text: &str) -> Outcome {
        let virtual_keyboard = matches!(self.input, Input::Umbriel(_));
        for c in text.chars() {
            let (event, shifted) = text_event(c, virtual_keyboard)?;
            self.ready(None, true)?;
            let keys: &[i32] = if shifted { &[42] } else { &[] };
            self.with_keys(keys, |session| {
                session.held(event, |_| {
                    thread::sleep(POLL);
                    Ok(())
                })
            })?;
        }
        Ok(())
    }

    fn keep_in_front(&mut self) {
        self.keep_front = true;
    }

    fn end(&mut self) -> Vec<String> {
        if self.banner.is_none() {
            return Vec::new();
        }
        let mut warnings = Vec::new();
        if !self.banner.as_mut().is_some_and(Banner::is_running) {
            warnings
                .push("the Wayland takeover banner closed before input could be restored".into());
        } else {
            match self.desktop.snapshot() {
                Ok(snapshot) => {
                    if let (Some(last), Some(current), Some(previous)) =
                        (self.last_pointer, snapshot.pointer, self.previous_pointer)
                    {
                        if same_point(last, current) {
                            if let Err(e) = self.motion(previous) {
                                warnings.push(format!("could not restore the pointer: {e}"));
                            }
                        }
                    } else if self.last_pointer.is_some()
                        && matches!(self.desktop, Desktop::Umbriel)
                    {
                        warnings.push("Umbriel does not report the cursor position; the pointer was not restored".into());
                    }
                    if let (false, Some(target), Some(previous)) =
                        (self.keep_front, &self.target, &self.previous_active)
                    {
                        if previous != &target.id
                            && snapshot.active.as_deref() == Some(target.id.as_str())
                            && snapshot
                                .window(previous)
                                .is_some_and(|window| window.toplevel)
                        {
                            match self.desktop.activate(previous, Some(&target.id)) {
                                Ok(restored) if restored.active.as_ref() == Some(previous) => (),
                                Ok(_) => warnings.push(
                                    "the Wayland compositor did not restore the previously active window".into(),
                                ),
                                Err(e) => warnings.push(format!(
                                    "could not restore the previously active window: {e}"
                                )),
                            }
                        }
                    }
                }
                Err(e) => warnings.push(format!(
                    "could not verify the pointer or previous window to restore: {e}"
                )),
            }
        }
        if !self.input.close() {
            warnings
                .push("the Wayland portal did not acknowledge closing the input session".into());
        }
        self.banner.take();
        warnings
    }
}

impl Drop for Takeover {
    fn drop(&mut self) {
        self.end();
    }
}
