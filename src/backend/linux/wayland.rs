//! Synthetic input, window geometry and screenshots on Wayland.

mod activity;
mod banner;
mod capture;
pub(super) mod ei;
mod held_input;
mod idle;
mod keymap;
mod kwin;
mod outputs;
mod overlay;
mod pipewire;
mod pointer;
mod sway;
pub(super) use overlay::Wayland as Overlay;
pub(crate) use overlay::confirm_exited as confirm_overlay_exit;
mod umbriel;
mod umbriel_capture;
mod window_watch;
pub(super) use window_watch::watch_windows;
mod wire;
use super::password;
pub(super) use banner::{show as show_banner, worker as banner_worker};
pub(super) use capture::{stream, stream_support};
pub(super) use outputs::OutputWatch;
pub use held_input::{run_child as run_held_input_worker, SUBCOMMAND as HELD_INPUT_WORKER};

pub(super) fn portal_layout() -> Result<Vec<DisplayInfo>, String> {
    outputs::displays()
}

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use super::atspi::{self, AtspiRef, Bus};
use super::native::{self, NativeWindow};
use super::noctalia::{self, Noctalia};
use super::x11::XWaylandText;
use super::{portal, SCREENSHOT_WAIT};
use crate::backend::takeover::{GestureKey, KeyTransaction, TextTransaction};
use crate::backend::{
    AppInfo, BackendError, BackendResult, Button, Capture, CaptureRequest, ClickOpts, DisplayInfo,
    DragOpts, InputGuard, InputSession, Rect, SessionTarget, StopCheck, TakeoverError,
    TakeoverErrorKind as Kind, WindowInfo, WindowState,
};
use crate::banner::Banner;
use crate::keys::{Key, KeyCombo, Modifiers};
use crate::safety;
pub(super) use activity::Activity;
use activity::Observer;
use kwin::{Snapshot, Window};
use password::scan_password_fields;
use portal::RemoteDesktop;

type Outcome = Result<(), TakeoverError>;
pub(super) const DEFAULT_DRAG_DURATION: Duration = Duration::from_millis(300);
const POLL: Duration = Duration::from_millis(12);
// A compositor can acknowledge input before its input method returns the key
// to the seat. Leave room for the observed ~100 ms round trip before switching.
const IME_DRAIN: Duration = Duration::from_millis(150);
const TEXT_WATCH_CHARS: u8 = 16;

/// Queries input capabilities without requesting portal permission.
pub fn support() -> Outcome {
    match Desktop::connect() {
        Desktop::Umbriel => umbriel::support().map_err(TakeoverError::unavailable),
        Desktop::KWin(_) => portal::input_support(),
        Desktop::Sway(_) | Desktop::Generic => generic_route().map(|_| ()),
    }
}

enum Route {
    Portal,
    Virtual,
    Direct,
}

fn generic_route() -> Result<Route, TakeoverError> {
    if std::env::var_os("LIBEI_SOCKET").is_some_and(|path| !path.is_empty()) && ei::available() {
        return Ok(Route::Direct);
    }
    match portal::input_support() {
        Ok(()) => Ok(Route::Portal),
        Err(portal) => umbriel::virtual_input_support()
            .map(|()| Route::Virtual)
            .map_err(|virtual_input| TakeoverError::unavailable(format!("{}; {virtual_input}", portal.message))),
    }
}

pub(super) fn input_watch_support() -> Result<(), String> {
    idle::Idle::open()?;
    match Desktop::connect() {
        Desktop::Umbriel => Ok(()),
        Desktop::KWin(_) => portal::eis_support(),
        Desktop::Sway(_) | Desktop::Generic => match generic_route().map_err(|e| e.message)? {
            Route::Portal => portal::eis_support_generic(),
            Route::Virtual | Route::Direct => Ok(()),
        },
    }
}

pub(super) fn control_guard(activity: &Activity) -> Result<Box<dyn InputGuard>, TakeoverError> {
    input_watch_support().map_err(TakeoverError::unavailable)?;
    let observer = match Desktop::connect() {
        Desktop::KWin(kwin) => Some(Observer::KWin(kwin)),
        Desktop::Umbriel => umbriel::displays()
            .and_then(pointer::Pointer::start)
            .ok()
            .map(Observer::Umbriel),
        Desktop::Sway(_) | Desktop::Generic => None,
    };
    activity.control(observer)
        .map(|guard| Box::new(guard) as Box<dyn InputGuard>)
        .map_err(TakeoverError::unavailable)
}

pub(super) fn idle_check(quiet: Duration) -> Result<crate::backend::IdleCheck, String> {
    let mut idle = idle::Idle::open()?;
    idle.subscribe(quiet.as_millis() as u32)?;
    let mut probe = crate::backend::IdleCheck::new(move || idle.is_idle());
    probe.warning = Some("The Wayland compositor reports inactivity, but held keys, modifiers and mouse buttons could not be checked.");
    Ok(probe)
}

pub fn displays() -> BackendResult<Vec<DisplayInfo>> {
    match Desktop::connect() {
        Desktop::Umbriel => umbriel::displays(),
        Desktop::KWin(kwin) => kwin.snapshot().map(|desktop| desktop.displays()),
        Desktop::Sway(_) | Desktop::Generic => outputs::displays(),
    }
    .map_err(BackendError::unsupported)
}

fn snapshot() -> Result<Snapshot, String> {
    Desktop::connect().snapshot()
}

pub(super) fn ax_only_focus() -> bool {
    matches!(Desktop::connect(), Desktop::Generic)
}

pub(super) fn ax_keyboard_window(bus: &Bus) -> BackendResult<Option<WindowInfo<AtspiRef>>> {
    // The root ACTIVE hint, unlike a widget's cached FOCUSED state, names the
    // current toplevel. Require a unique, readable match before enabling keys.
    const ACTIVE: u32 = 1; // AtspiStateType::ATSPI_STATE_ACTIVE
    let deadline = Instant::now() + Duration::from_millis(500);
    let context = "identifying the active Wayland window through AT-SPI";
    let roots = bus.app_roots(|pid| pid != 0 && pid != std::process::id())
        .map_err(|e| atspi::backend_error(&e, context))?;
    let candidates: Vec<_> = roots.iter().map(|(root, _)| Some(root.clone())).collect();
    let mut active = None;
    let mut incomplete = None;
    for ((root, pid), rows) in roots.into_iter().zip(bus.top_levels_many(&candidates)) {
        let rows = match rows {
            Ok(rows) => rows,
            Err(error) => {
                incomplete.get_or_insert_with(|| atspi::backend_error(&error, context));
                continue;
            }
        };
        for (element, title) in rows {
            let words = match bus.state_before(&element, deadline) {
                Ok(words) => words,
                Err(error) => {
                    incomplete.get_or_insert_with(|| atspi::backend_error(&error, context));
                    continue;
                }
            };
            if !atspi::state::has(&words, ACTIVE) || atspi::state::has(&words, atspi::state::ICONIFIED) {
                continue;
            }
            let name = bus.name(&root).unwrap_or_else(|error| {
                incomplete.get_or_insert_with(|| atspi::backend_error(&error, context));
                None
            }).unwrap_or_default();
            let app = super::accessible_app(&root, pid, name);
            if let Some(reason) = safety::forbidden_reason(&app) {
                return Err(BackendError::new(crate::backend::ErrorKind::Permission, reason));
            }
            if active.is_some() {
                incomplete.get_or_insert_with(|| BackendError::failed("AT-SPI reported more than one active Wayland window"));
            }
            active = Some(WindowInfo { element, title: title.unwrap_or_default(), app });
        }
    }
    // An unreadable or second window must not hide a known protected app.
    incomplete.map_or(Ok(active), Err)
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

pub(super) fn screen_window_owners(x: f64, y: f64) -> BackendResult<Vec<(u32, String)>> {
    let desktop = Desktop::connect();
    let snapshot = desktop.snapshot().map_err(BackendError::unsupported)?;
    Ok(screen_owners(
        snapshot,
        matches!(desktop, Desktop::Umbriel | Desktop::Sway(_)),
        x,
        y,
    ))
}

fn screen_owners(snapshot: Snapshot, umbriel: bool, x: f64, y: f64) -> Vec<(u32, String)> {
    let windows = snapshot.windows.into_iter().filter(|window| {
        window.toplevel
            && window.on_desktop
            && !window.minimized
            && window.frame().contains(x, y)
            && !crate::overlay::owns_surface(window.pid)
    });
    let identity = |window: Window| {
        let pid = u32::try_from(window.pid).ok().filter(|pid| *pid != 0)?;
        Some((pid, window.caption))
    };
    if umbriel {
        // Umbriel does not provide a definitive input stacking order.
        windows.filter_map(identity).collect()
    } else {
        windows
            .max_by_key(|window| window.stack)
            .and_then(identity)
            .into_iter()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(pid: i32, stack: i32, on_desktop: bool, caption: &str) -> Window {
        Window {
            id: pid.to_string(),
            pid,
            caption: caption.into(),
            app_id: String::new(),
            class: String::new(),
            resource: String::new(),
            frame: [0.0, 0.0, 200.0, 200.0],
            buffer: [0.0, 0.0, 200.0, 200.0],
            client: [0.0, 0.0, 200.0, 200.0],
            minimized: false,
            on_desktop,
            stack,
            xwayland: false,
            parent: String::new(),
            output: String::new(),
            toplevel: true,
        }
    }

    #[test]
    fn pointer_action_can_revalidate_after_a_window_resize() {
        let mut presented = Some(Rect::new(0.0, 0.0, 420.0, 560.0));
        observe_presentation(&mut presented, Some(Rect::new(0.0, 0.0, 500.0, 560.0)));
        assert!(presented.is_none());
    }

    #[test]
    fn screen_hit_ignores_windows_on_other_desktops() {
        for umbriel in [false, true] {
            let snapshot = Snapshot {
                windows: vec![
                    window(10, 0, true, "visible"),
                    window(11, 5, false, "hidden"),
                ],
                active: None,
                pointer: None,
                displays: Vec::new(),
            };
            assert_eq!(
                screen_owners(snapshot, umbriel, 100.0, 100.0),
                vec![(10, "visible".into())]
            );
        }
    }
}

enum Desktop {
    KWin(kwin::KWin),
    Umbriel,
    Sway(sway::Sway),
    Generic,
}

impl Desktop {
    fn connect() -> Self {
        if umbriel::session() {
            Self::Umbriel
        } else if let Ok(kwin) = kwin::KWin::connect() {
            Self::KWin(kwin)
        } else if let Ok(sway) = sway::Sway::connect() {
            Self::Sway(sway)
        } else {
            Self::Generic
        }
    }

    fn generic(&self) -> bool {
        matches!(self, Self::Sway(_) | Self::Generic)
    }

    fn snapshot(&self) -> Result<Snapshot, String> {
        match self {
            Self::KWin(kwin) => kwin.snapshot(),
            Self::Umbriel => umbriel::snapshot(),
            Self::Sway(sway) => sway.snapshot(),
            Self::Generic => Err("this Wayland compositor does not expose native window geometry or activation; use a display plan".into()),
        }
    }

    fn activate(&self, id: &str, expected: Option<&str>) -> Result<Snapshot, String> {
        match self {
            Self::KWin(kwin) => kwin.activate(id, expected),
            Self::Umbriel => umbriel::activate(id, expected),
            Self::Sway(sway) => sway.activate(id, expected),
            Self::Generic => Err("this Wayland compositor does not expose window activation; use a display plan".into()),
        }
    }
}

enum Input {
    Portal(RemoteDesktop),
    Umbriel(Option<Box<umbriel::Input>>),
    Direct(Option<ei::Sender>),
    Held(Option<held_input::HeldInput>),
}

impl Input {
    fn supports_point(&self, x: f64, y: f64) -> bool {
        match self {
            Self::Portal(portal) => portal.streams.iter().any(|(_, rect)| rect.contains(x, y)),
            Self::Direct(sender) => sender.as_ref().is_some_and(|sender| sender.contains(x, y)),
            Self::Held(sender) => sender.as_ref().is_some_and(|sender| sender.bounds.iter().any(|rect| rect.contains(x, y))),
            Self::Umbriel(input) => input.as_ref().is_some_and(|input| {
                input
                    .displays
                    .iter()
                    .any(|display| display.bounds.contains(x, y))
            }),
        }
    }

    fn deliver(
        &mut self,
        portal: impl FnOnce(&mut RemoteDesktop) -> Outcome,
        umbriel: impl FnOnce(&mut umbriel::Input) -> Result<(), String>,
    ) -> Outcome {
        match self {
            Self::Portal(input) => portal(input),
            Self::Umbriel(Some(input)) => umbriel(input).map_err(TakeoverError::failed),
            _ => Err(TakeoverError::failed("the Wayland input session has ended")),
        }
    }

    fn send(&mut self, event: Hold, down: bool) -> Outcome {
        match self {
            Self::Held(Some(sender)) => return sender.send(event, down),
            Self::Direct(Some(sender)) => return match event {
                Hold::Key(code) => sender.key(code, down),
                Hold::Button(code) => sender.button(code, down),
            }.map_err(TakeoverError::failed),
            _ => {}
        }
        self.deliver(
            |portal| match event {
                Hold::Key(key) => portal.keycode(key, down),
                Hold::Button(button) => portal.button(button, down),
            },
            |input| match event {
                Hold::Key(key) => input.keycode(key, down),
                Hold::Button(button) => input.button(button, down),
            },
        )
    }

    fn motion(&mut self, x: f64, y: f64) -> Outcome {
        if let Self::Held(Some(sender)) = self {
            return sender.motion(x, y);
        }
        if let Self::Direct(Some(sender)) = self {
            return sender.motion(x, y).map_err(TakeoverError::failed);
        }
        self.deliver(|portal| portal.motion(x, y), |input| input.motion(x, y))
    }

    fn scroll(&mut self, axis: u32, ticks: i32) -> Outcome {
        if let Self::Held(Some(sender)) = self {
            return sender.scroll(axis, ticks);
        }
        if let Self::Direct(Some(sender)) = self {
            return sender.scroll(axis, ticks).map_err(TakeoverError::failed);
        }
        self.deliver(
            |portal| portal.scroll(axis, ticks),
            |input| input.scroll(axis, ticks),
        )
    }

    fn finish(&mut self) -> bool {
        match std::mem::replace(self, Self::Direct(None)) {
            Self::Portal(portal) => portal.finish(),
            mut other => other.close(),
        }
    }

    fn close(&mut self) -> bool {
        match self {
            Self::Portal(portal) => portal.close(),
            Self::Held(sender) => sender.take().is_none_or(|mut sender| sender.close()),
            Self::Direct(sender) => {
                sender.take();
                true
            }
            Self::Umbriel(input) => {
                input.take();
                true
            }
        }
    }
}

pub fn sole_app_window(window: &WindowInfo<AtspiRef>) -> bool {
    let Ok(desktop) = snapshot() else {
        return false;
    };
    let Ok(target) = desktop.pick(window) else {
        return false;
    };
    desktop
        .windows
        .iter()
        .filter(|w| w.toplevel && w.pid == target.pid)
        .count()
        == 1
}

pub fn bring_here(window: &WindowInfo<AtspiRef>) -> BackendResult<()> {
    let Desktop::KWin(kwin) = Desktop::connect() else {
        return Err(BackendError::unsupported(
            "this Wayland compositor does not expose a virtual desktop move",
        ));
    };
    let before = kwin.snapshot().map_err(BackendError::failed)?;
    let target = before.pick(window)?;
    if target.pid <= 0 || u32::try_from(target.pid) != Ok(window.app.pid) {
        return Err(BackendError::stale(
            "the Wayland window's owner cannot be verified",
        ));
    }
    if target.on_desktop {
        return Ok(());
    }
    let after = kwin
        .bring_here(target, before.active.as_deref())
        .map_err(BackendError::failed)?;
    if after.active != before.active {
        return Err(BackendError::failed(
            "the front window changed during the move; inspect before retrying",
        ));
    }
    if !after
        .window(&target.id)
        .is_some_and(|w| w.pid == target.pid && w.on_desktop)
    {
        return Err(BackendError::failed("KWin did not confirm the window on the current desktop; check its activity before retrying"));
    }
    Ok(())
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

pub(super) fn background_origin(
    window: &WindowInfo<AtspiRef>,
    point: Option<(f64, f64)>,
) -> Result<(f64, f64), TakeoverError> {
    let desktop = snapshot().map_err(super::background::not_sent)?;
    let target = desktop
        .pick(window)
        .map_err(|e| super::background::not_sent(e.message))?;
    if u32::try_from(target.pid) != Ok(window.app.pid) {
        return Err(TakeoverError::new(
            Kind::Obstructed,
            "the target Wayland window changed owner",
        ));
    }
    window_safety(target)?;
    if target.minimized || !target.on_desktop {
        return Err(super::background::not_sent(
            "the target is not on the current Wayland desktop",
        ));
    }
    if let Some((x, y)) = point {
        if !target.frame().contains(x, y) {
            return Err(super::background::not_sent(
                "the point is outside the target Wayland window",
            ));
        }
        for other in desktop.at(x, y) {
            window_safety(other)?;
        }
    }
    let origin = atspi_origin(target);
    Ok((origin.x, origin.y))
}

pub fn capture(_bus: &Bus, request: &CaptureRequest<'_, AtspiRef>) -> BackendResult<Capture> {
    capture::capture(request)
}

pub fn begin(
    bus: Arc<Bus>,
    target: SessionTarget<'_, AtspiRef>,
    activity: Activity,
    held: bool,
) -> Result<Box<dyn InputSession>, TakeoverError> {
    let desktop = Desktop::connect();
    let noctalia = Noctalia::detect();
    let shell = checked_shell(noctalia.as_ref(), &desktop)?;
    if matches!((&desktop, &target), (Desktop::Generic, SessionTarget::Window(_))) {
        return Err(TakeoverError::unavailable("this compositor does not expose verified window geometry and activation; use a display plan"));
    }
    let target = match target {
        SessionTarget::Screen => None,
        SessionTarget::Window(window) => {
            if let Some(reason) = safety::forbidden_reason(&window.app) {
                return Err(TakeoverError::new(Kind::Obstructed, reason));
            }
            let snapshot = desktop.snapshot().map_err(activation)?;
            if let Some(active) = snapshot.active_window() {
                shell_surface(active, shell)?;
            }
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
    let (mut generic_displays, layer_shell) = if desktop.generic() {
        let (displays, layer_shell) = outputs::takeover_layout().map_err(TakeoverError::unavailable)?;
        (Some(displays), layer_shell)
    } else {
        (None, true)
    };
    let route = desktop.generic().then(generic_route).transpose()?;
    let required_banner = if matches!(route, Some(Route::Virtual | Route::Direct)) {
        Some(Banner::start().map_err(banner_error)?)
    } else {
        None
    };
    let mut synchronized_portal = false;
    let mut input = match desktop {
        Desktop::KWin(_) if held => Input::Held(Some(held_input::HeldInput::start("kwin")?)),
        Desktop::Umbriel if held => Input::Held(Some(held_input::HeldInput::start("umbriel")?)),
        _ if held => return Err(TakeoverError::unavailable("this Wayland compositor cannot maintain a verified held gesture")),
        Desktop::KWin(_) => Input::Portal(RemoteDesktop::start()?),
        Desktop::Umbriel => Input::Umbriel(Some(Box::new(
            umbriel::Input::start().map_err(TakeoverError::unavailable)?,
        ))),
        Desktop::Sway(_) | Desktop::Generic => match route.expect("the generic input route was selected") {
            Route::Portal => {
                let mut remote = RemoteDesktop::start()?;
                synchronized_portal = remote.connect_eis_generic()?;
                Input::Portal(remote)
            }
            Route::Virtual => Input::Umbriel(Some(Box::new(umbriel::Input::with_displays(
                generic_displays.take().expect("the generic layout was read"), true,
            ).map_err(TakeoverError::unavailable)?))),
            Route::Direct => Input::Direct(Some(ei::Sender::from_env().map_err(TakeoverError::unavailable)?)),
        },
    };
    let show_banner = || {
        if !layer_shell {
            // Neither the warmed nor the fresh helper can show this banner.
            return Err("this Wayland compositor has no wlr-layer-shell overlay for the takeover banner".into());
        }
        Banner::start()
    };
    let (banner, banner_warning) = match required_banner.map_or_else(show_banner, Ok) {
        Ok(banner) => (Some(banner), None),
        Err(e) => {
            // GNOME Shell shows the active Remote Desktop share. Do not infer
            // an indicator from EIS itself or from an arbitrary portal backend.
            let sharing = matches!(desktop, Desktop::Generic)
                && matches!(&input, Input::Portal(remote) if remote.has_gnome_sharing_indicator());
            if !sharing {
                return Err(banner_error(e));
            }
            (None, Some(format!("The Wayland takeover banner is unavailable: {e}. GNOME's sharing indicator is used instead.")))
        }
    };
    let (previous_active, saved_pointer) = if matches!(desktop, Desktop::Generic) {
        (None, None)
    } else {
        let saved = desktop.snapshot().map_err(activation)?;
        (saved.active, saved.pointer)
    };
    let controlling = activity.controlling();
    let idle = (!controlling).then(idle::Idle::open);
    let synchronized = if controlling || idle.as_ref().is_some_and(Result::is_ok) {
        match &mut input {
            Input::Portal(_) if desktop.generic() => synchronized_portal,
            Input::Portal(portal) => portal.connect_eis()?,
            Input::Umbriel(_) | Input::Direct(_) | Input::Held(_) => true,
        }
    } else {
        false
    };
    let previous_pointer = if let Some(idle) = idle {
        let observer = match (&desktop, &input) {
            (Desktop::KWin(kwin), _) => Some(Observer::KWin(kwin.clone())),
            (_, Input::Umbriel(Some(input))) => {
                pointer::Pointer::start(input.displays.clone()).ok().map(|pointer| {
                    Observer::Umbriel(if matches!(desktop, Desktop::Sway(_)) {
                        pointer.require_consistent_position()
                    } else {
                        pointer
                    })
                })
            }
            (Desktop::Umbriel, Input::Held(_)) => umbriel::displays()
                .and_then(pointer::Pointer::start)
                .ok()
                .map(Observer::Umbriel),
            _ => None,
        };
        let idle = idle.and_then(|idle| synchronized.then_some(idle)
            .ok_or_else(|| "the input portal could not synchronize its own events".into()));
        activity.arm(observer, idle, saved_pointer)
    } else {
        if !synchronized {
            return Err(TakeoverError::unavailable("the input portal could not synchronize its own events"));
        }
        if activity.interruption().is_some() {
            return Err(TakeoverError::new(Kind::Stopped, "seat activity ended Wayland control"));
        }
        saved_pointer.or_else(|| activity.position())
    };
    // Keep Umbriel conservative until the first guarded keyboard operation.
    let ime_may_grab = matches!(desktop, Desktop::Umbriel);
    let session = Takeover {
        desktop,
        noctalia,
        panel_recipient: true,
        bus,
        target,
        input,
        generic_displays,
        banner,
        banner_warning,
        pointer_focus_unverified: false,
        sway_layer_info_missing: false,
        previous_active,
        previous_pointer,
        last_pointer: None,
        presented: None,
        activity,
        xwayland_text: None,
        text_layout: None,
        ended: false,
        ime_may_grab,
        ime_checked: false,
        ime_attachment_pending: true,
        typed_keys: 0,
        last_ime_key: None,
        keep_front: false,
        gesture: Vec::new(),
    };
    if let Some(target) = &session.target {
        if matches!(session.desktop, Desktop::Umbriel)
            || session.previous_active.as_deref() != Some(target.id.as_str())
        {
            checked_shell(session.noctalia.as_ref(), &session.desktop)?;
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
    session.activity.start_idle();
    Ok(Box::new(session))
}

fn activation(e: impl Into<String>) -> TakeoverError {
    TakeoverError::new(Kind::Activation, e)
}

fn banner_error(error: String) -> TakeoverError {
    TakeoverError::new(Kind::Banner, format!("cannot show the Wayland takeover banner: {error}"))
}

fn ax_input_error(error: BackendError) -> TakeoverError {
    if error.kind == crate::backend::ErrorKind::Permission {
        TakeoverError::new(Kind::Obstructed, error.message)
    } else {
        TakeoverError::failed(error.message)
    }
}

struct Target {
    id: String,
    element: AtspiRef,
    name: String,
}

struct Takeover {
    desktop: Desktop,
    noctalia: Option<Noctalia>,
    panel_recipient: bool,
    bus: Arc<Bus>,
    input: Input,
    generic_displays: Option<Vec<DisplayInfo>>,
    target: Option<Target>,
    banner: Option<Banner>,
    banner_warning: Option<String>,
    pointer_focus_unverified: bool,
    sway_layer_info_missing: bool,
    previous_active: Option<String>,
    previous_pointer: Option<(f64, f64)>,
    last_pointer: Option<(f64, f64)>,
    presented: Option<Rect>,
    activity: Activity,
    xwayland_text: Option<(String, XWaylandText)>,
    text_layout: Option<keymap::Layout>,
    ended: bool,
    ime_may_grab: bool,
    ime_checked: bool,
    ime_attachment_pending: bool,
    typed_keys: u8,
    last_ime_key: Option<Instant>,
    keep_front: bool,
    gesture: Vec<(HeldGesture, Hold)>,
}

fn same_point(a: (f64, f64), b: (f64, f64)) -> bool {
    // KWin exposes an integer cursor position, even on a fractional-scale output.
    (a.0 - b.0).abs() <= 1.0 && (a.1 - b.1).abs() <= 1.0
}

fn check_shell(state: Option<noctalia::Status>, panel_recipient: bool) -> Outcome {
    match noctalia::refusal(state, panel_recipient) {
        Some(reason) => Err(TakeoverError::new(Kind::Obstructed, reason)),
        None => Ok(()),
    }
}

fn checked_shell(
    shell: Option<&Noctalia>,
    desktop: &Desktop,
) -> Result<Option<noctalia::Status>, TakeoverError> {
    let Some(shell) = shell else { return Ok(None) };
    let state = shell.input_status();
    // Without layer metadata an unreadable panel cannot be ruled out.
    check_shell(state, !matches!(desktop, Desktop::Umbriel))?;
    Ok(state)
}

fn is_shell_panel(window: &Window) -> bool {
    !window.toplevel && matches!(
        window.caption.as_str(),
        "noctalia-panel" | "noctalia-attached-panel" | "noctalia-panel-click-shield"
    )
}

fn shell_surface(window: &Window, state: Option<noctalia::Status>) -> Result<bool, TakeoverError> {
    let panel = is_shell_panel(window);
    check_shell(state, panel)?;
    Ok(panel)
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

fn observe_presentation(presented: &mut Option<Rect>, bounds: Option<Rect>) {
    if presented.is_some_and(|before| bounds != Some(before)) {
        *presented = None;
    }
}

impl Takeover {
    fn quiet_input(&mut self, send: impl FnOnce(&mut Self) -> Outcome) -> Outcome {
        if let Some(shell) = &self.noctalia {
            check_shell(shell.input_status(), self.panel_recipient)?;
        }
        self.quiet_activity(send)
    }

    fn quiet_activity(&mut self, send: impl FnOnce(&mut Self) -> Outcome) -> Outcome {
        let (clear, quiet) = self.activity.quiet();
        if !clear {
            return Err(TakeoverError::new(
                Kind::FocusLost,
                "seat activity interrupted the Wayland takeover; nothing was sent",
            ));
        }
        let result = send(self);
        if let Some(quiet) = quiet {
            let acknowledged = result.is_ok()
                && match &self.desktop {
                    Desktop::KWin(kwin) => kwin.input_barrier().is_ok(),
                    Desktop::Umbriel | Desktop::Sway(_) | Desktop::Generic => true,
                };
            quiet.finish(acknowledged);
        }
        result
    }

    /// A native-only window has no accessible password field to inspect. Its
    /// compositor identity is still checked against forbidden apps, and the
    /// compositor retains enforcement for its lock screen and security UI.
    fn focused_root(&self, active: &Window) -> Result<Option<AtspiRef>, TakeoverError> {
        if let Some(target) = &self.target {
            return Ok(native::window_id(&target.element)
                .is_none()
                .then(|| target.element.clone()));
        }
        let roots = self
            .bus
            .app_roots(|pid| pid != 0 && i32::try_from(pid) == Ok(active.pid))
            .map_err(|e| {
                TakeoverError::failed(format!("cannot identify the focused app in AT-SPI: {e}"))
            })?;
        let mut windows = Vec::new();
        for (root, _) in roots {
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
            scan_password_fields(&self.bus, &root).1?;
        } else if crate::policy::has_secure_recipient::<AtspiRef>() {
            return Err(password::PasswordCheck::WrongRecipient.into());
        }
        Ok(())
    }

    fn ready(&mut self, point: Option<(f64, f64)>, keyboard: bool) -> Outcome {
        if let (true, Desktop::KWin(kwin)) = (keyboard, &self.desktop) {
            self.ime_may_grab = kwin.input_method_may_grab();
        }
        self.ready_for(point, keyboard, false)?;
        if keyboard && !self.ime_checked {
            if let Input::Umbriel(Some(input)) = &mut self.input {
                self.ime_may_grab = input.input_method_may_grab();
                self.ime_checked = true;
            }
        }
        Ok(())
    }

    fn ready_for(
        &mut self,
        point: Option<(f64, f64)>,
        keyboard: bool,
        commit_text: bool,
    ) -> Outcome {
        self.ready_at(point, keyboard, commit_text, None)
    }

    fn ready_at(
        &mut self,
        point: Option<(f64, f64)>,
        keyboard: bool,
        commit_text: bool,
        snapshot: Option<Snapshot>,
    ) -> Outcome {
        self.panel_recipient = true;
        let shell = checked_shell(self.noctalia.as_ref(), &self.desktop)?;
        if self.banner.as_mut().is_some_and(|banner| !banner.is_running()) {
            return Err(TakeoverError::new(
                Kind::Banner,
                "the takeover banner is no longer on screen; nothing was sent",
            ));
        }
        let layout = self.generic_displays.as_ref().or(match &self.input {
            Input::Umbriel(Some(input)) if self.desktop.generic() => Some(&input.displays),
            _ => None,
        });
        if let (Some(_), Some(original)) = (point, layout) {
            let current = outputs::displays().map_err(TakeoverError::failed)?;
            if current != *original {
                return Err(TakeoverError::new(Kind::Offscreen, "the Wayland monitor layout changed during takeover; capture the display again"));
            }
        }
        if matches!(self.desktop, Desktop::Generic) {
            if point.is_some_and(|(x, y)| !self.input.supports_point(x, y)) {
                return Err(TakeoverError::new(Kind::Offscreen, "the point is outside the shared Wayland monitors"));
            }
            if self.activity.observe(self.activity.position()) {
                return Err(TakeoverError::new(Kind::FocusLost, "the pointer moved outside the Wayland takeover; nothing was sent"));
            }
            if keyboard || point.is_some() {
                match ax_keyboard_window(&self.bus) {
                    Ok(Some(window)) if keyboard => {
                        scan_password_fields(&self.bus, &window.element).1?;
                        let current = ax_keyboard_window(&self.bus).map_err(ax_input_error)?;
                        if current.is_none_or(|current| current.element != window.element) {
                            return Err(TakeoverError::new(Kind::FocusLost, "the active AT-SPI window changed during the password field check; no key was sent"));
                        }
                    }
                    Err(error) if keyboard || error.kind == crate::backend::ErrorKind::Permission => {
                        return Err(ax_input_error(error));
                    }
                    Ok(None) if keyboard => return Err(TakeoverError::new(Kind::FocusLost,
                        "AT-SPI could not establish keyboard focus; no key was sent")),
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => self.pointer_focus_unverified = true,
                }
            }
            return Ok(());
        }
        let banner_pid = self
            .banner
            .as_ref()
            .and_then(Banner::pid)
            .and_then(|pid| i32::try_from(pid).ok());
        let snapshot = match snapshot {
            Some(snapshot) => snapshot,
            None => self.desktop.snapshot().map_err(|e| {
                TakeoverError::failed(format!(
                    "cannot verify safe Wayland input delivery: {e}; nothing was sent"
                ))
            })?,
        };
        let active = snapshot.active_window();
        let mut panel_recipient = false;
        if let Some(active) = active.filter(|_| keyboard) {
            panel_recipient |= shell_surface(active, shell)?;
        }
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
            // Sway's published IPC describes tree nodes but not layer-shell
            // hit regions. GET_SEATS still lets us reject non-tree key focus.
            self.sway_layer_info_missing |= matches!(self.desktop, Desktop::Sway(_));
            observe_presentation(&mut self.presented, active.map(Window::frame));
            if !self.input.supports_point(x, y) {
                return Err(TakeoverError::new(
                    Kind::Offscreen,
                    "the point is outside the shared Wayland monitors",
                ));
            }
            let candidates = snapshot
                .at(x, y)
                // The only other surfaces known to be click-through are children
                // of this server, not arbitrary apps with a matching title.
                .filter(|window| {
                    Some(window.pid) != banner_pid && !crate::overlay::owns_surface(window.pid)
                });
            if matches!(self.desktop, Desktop::Umbriel | Desktop::Sway(_)) {
                if let Some(target) = active.filter(|_| self.target.is_some()) {
                    if !target.frame().contains(x, y) {
                        return Err(TakeoverError::new(
                            Kind::Occluded,
                            "the point does not land in the target window; nothing was sent",
                        ));
                    }
                    for other in candidates {
                        // Surface input regions are not exposed. A transparent
                        // hole can still pass through to a protected surface.
                        panel_recipient |= shell_surface(other, shell)?;
                        window_safety(other)?;
                        let covers = if matches!(self.desktop, Desktop::Sway(_)) {
                            other.id != target.id && other.stack >= target.stack
                        } else {
                            umbriel::covers(other, target)
                        };
                        if covers {
                            return Err(TakeoverError::new(
                                Kind::Occluded,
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
                        panel_recipient |= shell_surface(window, shell)?;
                        window_safety(window)?;
                    }
                }
            } else if let Some(window) = candidates.max_by_key(|window| window.stack) {
                panel_recipient |= shell_surface(window, shell)?;
                window_safety(window)?;
                if self.target.is_some() && active.is_some_and(|active| active.pid != window.pid) {
                    return Err(TakeoverError::new(
                        Kind::Occluded,
                        format!(
                            "the point is covered by {:?}; nothing was sent",
                            window.caption
                        ),
                    ));
                }
            } else if self.target.is_some() {
                return Err(TakeoverError::new(
                    Kind::Occluded,
                    "the point does not land in the target window; nothing was sent",
                ));
            }
        }
        let pointer = snapshot.pointer.or_else(|| self.activity.position());
        if self.activity.observe(pointer) {
            return Err(TakeoverError::new(
                Kind::FocusLost,
                "the pointer moved outside the Wayland takeover; nothing was sent",
            ));
        }
        if keyboard {
            let active = active.ok_or_else(|| {
                TakeoverError::new(
                    Kind::FocusLost,
                    "no window has keyboard focus; no key was sent",
                )
            })?;
            self.check_password(active)?;
            if commit_text && active.xwayland {
                return Err(text_unavailable(
                    "the XWayland window cannot receive committed text",
                ));
            }
            let current = self.desktop.snapshot().map_err(TakeoverError::failed)?;
            if let Some(active) = current.active_window() {
                panel_recipient |= shell_surface(active, shell)?;
            }
            if current.active.as_deref() != Some(active.id.as_str()) {
                return Err(TakeoverError::new(Kind::FocusLost, "the focused window changed while checking for a password field; no key was sent"));
            }
            if let Desktop::Sway(sway) = &self.desktop {
                sway.check_keyboard_focus(&active.id)?;
            }
        }
        self.panel_recipient = panel_recipient || !matches!(self.desktop, Desktop::Umbriel);
        Ok(())
    }

    fn ready_to_press(
        &mut self,
        point: (f64, f64),
        keyboard: bool,
        snapshot: Option<Snapshot>,
    ) -> Outcome {
        let had_presentation = self.presented.is_some();
        self.ready_at(Some(point), keyboard, false, snapshot)?;
        self.check_presentation_kept(had_presentation)
    }

    fn check_presentation_kept(&self, had_presentation: bool) -> Outcome {
        if had_presentation && self.presented.is_none() {
            return Err(TakeoverError::new(
                Kind::Occluded,
                "the target moved during pointer positioning; no button was pressed",
            ));
        }
        Ok(())
    }

    fn verify_umbriel_presentation(
        &mut self,
        point: (f64, f64),
        stop: &mut StopCheck<'_>,
    ) -> Outcome {
        let (Input::Umbriel(Some(input)), Some(target)) = (&self.input, &self.target) else {
            return Ok(());
        };
        if self.presented.is_some() || self.previous_active.as_deref() == Some(target.id.as_str()) {
            return Ok(());
        }
        let snapshot = self.desktop.snapshot().map_err(TakeoverError::failed)?;
        let Some(window) = snapshot.active_window().filter(|w| w.id == target.id) else {
            return self.ready_at(Some(point), false, false, Some(snapshot));
        };
        if !snapshot
            .at(point.0, point.1)
            .any(|peer| peer.id != window.id && peer.toplevel)
        {
            return Ok(());
        }
        let display = input
            .displays
            .iter()
            .find(|d| d.bounds.contains(point.0, point.1))
            .ok_or_else(|| {
                TakeoverError::new(Kind::Occluded, "cannot verify the Wayland target's output")
            })?;
        let bounds = window.frame();
        let presented =
            umbriel_capture::wait_for_presentation(&window.id, bounds, display, point, &mut || {
                stop() || self.activity.interruption().is_some()
            });
        // Poll the caller's guard so an interruption becomes a stopped run,
        // not an occluded item, even on the final step.
        stopped(stop)?;
        if self.activity.interruption().is_some() {
            return Err(TakeoverError::new(
                Kind::Stopped,
                "the input operation was stopped",
            ));
        }
        presented.map_err(|error| {
            TakeoverError::new(Kind::Occluded, format!("{error}; no button was pressed"))
        })?;
        self.presented = Some(bounds);
        self.ready_to_press(point, false, None)
    }

    /// GTK needs a motion after first pointer entry to pick the child widget.
    fn approach(
        &mut self,
        point: (f64, f64),
        stop: &mut StopCheck<'_>,
    ) -> Result<Option<Snapshot>, TakeoverError> {
        stopped(stop)?;
        if matches!(self.input, Input::Umbriel(_)) || self.desktop.generic() {
            if matches!(self.desktop, Desktop::Umbriel) {
                self.verify_umbriel_presentation(point, stop)?;
            }
            if self.target.is_some()
                && self.last_pointer.is_some_and(|p| {
                    self.presented
                        .is_none_or(|bounds| bounds.contains(p.0, p.1))
                })
            {
                return self.motion_verified(point);
            }
            let had_presentation = self.presented.is_some();
            let beside = [(point.0 - 1.0, point.1), (point.0 + 1.0, point.1)]
                .into_iter()
                .find(|&point| self.ready_at(Some(point), false, false, None).is_ok());
            let beside = match beside {
                Some(point) => point,
                None => {
                    self.ready_at(Some(point), false, false, None)?;
                    point
                }
            };
            self.check_presentation_kept(had_presentation)?;
            // GTK merges the movements of one display frame.
            for step in [beside, point] {
                stopped(stop)?;
                self.motion(step)?;
                pause(Duration::from_millis(20), stop)?;
            }
            return Ok(None);
        }
        self.motion_verified(point)
    }

    fn motion(&mut self, point: (f64, f64)) -> Outcome {
        self.motion_verified(point).map(|_| ())
    }

    fn motion_verified(&mut self, point: (f64, f64)) -> Result<Option<Snapshot>, TakeoverError> {
        self.quiet_input(|session| session.input.motion(point.0, point.1))?;
        if !matches!(self.desktop, Desktop::KWin(_)) {
            self.last_pointer = Some(point);
            self.activity.expect(point);
            return Ok(None);
        }
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            let snapshot = self.desktop.snapshot().map_err(TakeoverError::failed)?;
            if snapshot
                .pointer
                .is_some_and(|pointer| same_point(pointer, point))
            {
                self.last_pointer = snapshot.pointer;
                self.activity.expect(point);
                return Ok(Some(snapshot));
            }
            if Instant::now() >= deadline {
                return Err(TakeoverError::failed("KWin did not move the pointer to the shared screen point; no button was pressed"));
            }
            thread::sleep(POLL);
        }
    }

    fn track_key_replay(
        &mut self,
        keyboard: bool,
        send: impl FnOnce(&mut Self) -> Outcome,
    ) -> Outcome {
        let ime_may_replay = keyboard
            && (self.ime_may_grab
                || self
                    .last_ime_key
                    .is_some_and(|last| last.elapsed() < IME_DRAIN));
        let outcome = send(self);
        if ime_may_replay {
            let now = Instant::now();
            self.last_ime_key = Some(now);
            self.activity.defer_idle_until(now + IME_DRAIN);
        }
        outcome
    }

    fn watch_between_text_batches(&self) -> Outcome {
        let mut interrupted = || self.activity.interruption().is_some();
        if let Some(last) = self.last_ime_key {
            pause(IME_DRAIN.saturating_sub(last.elapsed()), &mut interrupted)?;
        }
        self.activity.start_idle();
        // Even without an input method, back-to-back transactions can leave
        // too little time between rearming and suppressing our own activity.
        pause(POLL, &mut interrupted)
    }

    fn after_typed_key(&mut self) -> Outcome {
        stopped(&mut || self.activity.interruption().is_some())?;
        self.typed_keys += 1;
        if self.typed_keys == TEXT_WATCH_CHARS {
            self.typed_keys = 0;
            self.watch_between_text_batches()?;
        }
        Ok(())
    }

    fn send(&mut self, event: Hold, down: bool) -> Outcome {
        self.track_key_replay(matches!(event, Hold::Key(_)), |session| {
            session.send_raw(event, down)
        })
    }

    fn send_raw(&mut self, event: Hold, down: bool) -> Outcome {
        self.input.send(event, down)
    }

    fn gesture_hold(&mut self, name: HeldGesture, event: Hold) -> Outcome {
        self.quiet_input(|session| {
            session.gesture.push((name, event));
            session.send(event, true)
        })
    }

    fn gesture_lift(&mut self, index: usize) -> Outcome {
        let (_, event) = self.gesture[index];
        // A cancellation or an external click may prevent a normal send. Only
        // the release travels on the unguarded route; nothing else may follow it.
        let sent = self.quiet_activity(|session| session.send(event, false));
        if sent.is_err() {
            self.send_raw(event, false)?;
        }
        self.gesture.remove(index);
        sent
    }

    /// Keep the activity monitor armed during the hold, pausing it only for
    /// individual synthesized events rather than for the whole held duration.
    fn held(&mut self, event: Hold, f: impl FnOnce(&mut Self) -> Outcome) -> Outcome {
        let mut armed = false;
        let outcome = self.quiet_input(|session| {
            armed = true; // A timed-out press might have reached the compositor.
            session.send(event, true)
        }).and_then(|()| f(self));
        if !armed {
            return outcome;
        }
        // A release unwinds an input already sent; shell IPC cannot veto it.
        let release = self.quiet_activity(|session| session.send(event, false));
        if release.is_err() && self.send_raw(event, false).is_err() {
            // Closing the portal session drops all emulated devices and keys.
            self.input.close();
        }
        outcome.and(release)
    }

    fn pause_held(
        &self,
        duration: Duration,
        point: Option<(f64, f64)>,
        stop: &mut StopCheck<'_>,
    ) -> Outcome {
        if self.noctalia.is_none() || duration <= POLL {
            return pause(duration, stop);
        }
        let deadline = Instant::now() + duration;
        loop {
            stopped(stop)?;
            if checked_shell(self.noctalia.as_ref(), &self.desktop)?.is_none() {
                let snapshot = self.desktop.snapshot().map_err(TakeoverError::failed)?;
                let panel = match point {
                    Some((x, y)) => snapshot.at(x, y).any(is_shell_panel),
                    None => snapshot.active_window().is_some_and(is_shell_panel),
                };
                check_shell(None, panel)?;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            thread::sleep(POLL.min(left));
        }
    }

    fn with_keys(&mut self, keys: &[i32], action: impl FnOnce(&mut Self) -> Outcome) -> Outcome {
        if let Some((key, rest)) = keys.split_first() {
            self.held(Hold::Key(*key), |session| session.with_keys(rest, action))
        } else {
            action(self)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HeldGesture {
    Key(GestureKey),
    Button(Button),
}

#[derive(Clone, Copy, PartialEq, serde::Deserialize, serde::Serialize)]
enum Hold {
    Key(i32),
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

fn text_unavailable(reason: &str) -> TakeoverError {
    TakeoverError::failed(format!(
        "{reason}; no text was sent. Use insertText or setValue on the accessible field, or explicitly write with desktop_clipboard and paste with ctrl+v (ctrl+shift+v in terminals)"
    ))
}

enum TextKey {
    Physical(i32, bool),
    Symbol(char),
}

fn text_event(c: char) -> Result<TextKey, TakeoverError> {
    let event = match c {
        '\n' | '\r' => TextKey::Physical(28, false),
        '\t' => TextKey::Physical(15, false),
        'A'..='Z' => TextKey::Physical(key_code(Key::Char(c.to_ascii_lowercase()))?, true),
        'a'..='z' | '0'..='9' => TextKey::Physical(key_code(Key::Char(c))?, false),
        ' ' => TextKey::Physical(57, false),
        _ if r#"~!@#$%^&*()_+{}|:"<>?"#.contains(c) => {
            const SHIFTED: &str = r#"~!@#$%^&*()_+{}|:"<>?"#;
            const UNSHIFTED: &[u8] = b"`1234567890-=[]\\;',./";
            let index = SHIFTED.find(c).expect("shifted punctuation");
            TextKey::Physical(key_code(Key::Char(char::from(UNSHIFTED[index])))?, true)
        }
        '\u{21}'..='\u{7e}' => TextKey::Physical(key_code(Key::Char(c))?, false),
        c if !c.is_control() => TextKey::Symbol(c),
        _ => {
            return Err(text_unavailable(&format!(
                "cannot reliably type control character U+{:04X}",
                u32::from(c)
            )))
        }
    };
    Ok(event)
}

impl InputSession for Takeover {
    fn click(&mut self, x: f64, y: f64, opts: &ClickOpts, stop: &mut StopCheck<'_>) -> Outcome {
        let keys = keys_for(opts.modifiers, &opts.keys)?;
        let point = Some((x, y));
        stopped(stop)?;
        self.ready(point, !keys.is_empty())?;
        let positioned = self.approach((x, y), stop)?;
        self.ready_to_press((x, y), !keys.is_empty(), positioned)?;
        self.with_keys(&keys, |session| {
            for i in 0..opts.count {
                stopped(stop)?;
                if i != 0 {
                    session.ready_to_press((x, y), !keys.is_empty(), None)?;
                    stopped(stop)?;
                }
                session.held(Hold::Button(button_code(opts.button)), |session| {
                    session.pause_held(opts.hold.max(POLL), point, stop)
                })?;
            }
            Ok(())
        })
    }

    fn move_to(&mut self, x: f64, y: f64, stop: &mut StopCheck<'_>) -> Outcome {
        stopped(stop)?;
        self.ready(Some((x, y)), false)?;
        self.approach((x, y), stop)?;
        stopped(stop)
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
        let positioned = self.approach(first, stop)?;
        self.ready_to_press(first, !keys.is_empty(), positioned)?;
        let duration = if opts.duration.is_zero() {
            DEFAULT_DRAG_DURATION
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

    fn scroll(
        &mut self,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        modifiers: Modifiers,
        stop: &mut StopCheck<'_>,
    ) -> Outcome {
        let keys = keys_for(modifiers, &[])?;
        let point = Some((x, y));
        stopped(stop)?;
        self.ready(point, !keys.is_empty())?;
        let positioned = self.approach((x, y), stop)?;
        self.ready_to_press((x, y), !keys.is_empty(), positioned)?;
        stopped(stop)?;
        self.with_keys(&keys, |session| {
            for (axis, delta) in [(0, dy), (1, dx)] {
                if delta != 0.0 {
                    stopped(stop)?;
                    let ticks = (delta / 100.0).abs().round().max(1.0).copysign(delta) as i32;
                    session.quiet_input(|session| session.input.scroll(axis, ticks))?;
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
            session.held(Hold::Key(key), |session| session.pause_held(hold.max(POLL), None, stop))
        })
    }

    fn hold_keys(&mut self, combos: &[KeyCombo], hold: Duration, stop: &mut StopCheck<'_>) -> Outcome {
        let mut keys = Vec::new();
        for combo in combos {
            for code in keys_for(combo.modifiers, &[combo.key])? {
                if !keys.contains(&code) { keys.push(code); }
            }
        }
        stopped(stop)?;
        self.ready(None, true)?;
        self.with_keys(&keys, |session| session.pause_held(hold.max(POLL), None, stop))
    }

    fn gesture_check(&mut self) -> Outcome {
        if self.activity.interruption().is_some() {
            return Err(TakeoverError::new(Kind::Stopped, "seat activity interrupted the held gesture"));
        }
        self.ready(None, true)
    }

    fn gesture_button(&mut self, button: Button, down: bool, stop: &mut StopCheck<'_>) -> Outcome {
        let name = HeldGesture::Button(button);
        if down {
            self.gesture_check()?;
            stopped(stop)?;
            let point = self.last_pointer.or_else(|| self.activity.position())
                .ok_or_else(|| TakeoverError::failed("cannot verify the Wayland pointer position"))?;
            self.ready_to_press(point, false, None)?;
            self.gesture_hold(name, Hold::Button(button_code(button)))
        } else if let Some(index) = self.gesture.iter().position(|&(held, _)| held == name) {
            self.gesture_lift(index)
        } else {
            Ok(())
        }
    }

    fn gesture_key(&mut self, key: GestureKey, down: bool) -> Outcome {
        let name = HeldGesture::Key(key);
        if down {
            self.gesture_check()?;
            let (modifiers, key) = key.parts();
            let codes = keys_for(modifiers, key.as_slice())?;
            for code in codes {
                self.gesture_hold(name, Hold::Key(code))?;
            }
            Ok(())
        } else if let Some(index) = self.gesture.iter().position(|&(held, _)| held == name) {
            self.gesture_lift(index)
        } else {
            Ok(())
        }
    }

    fn gesture_release(&mut self) -> Outcome {
        let mut failure = None;
        for (_, event) in std::mem::take(&mut self.gesture).into_iter().rev() {
            if self.quiet_activity(|session| session.send(event, false)).is_err() {
                if let Err(err) = self.send_raw(event, false) {
                    failure.get_or_insert(err);
                }
            }
        }
        if let Some(error) = failure {
            self.input.close(); // Closing the emulated seat releases all remaining inputs.
            Err(error)
        } else {
            Ok(())
        }
    }

    fn key_transaction(
        &mut self,
        combo: &KeyCombo,
        hold: Duration,
        run: &mut KeyTransaction<'_>,
    ) -> Outcome {
        self.ready(None, false)?;
        run(&mut |stop| self.key(combo, hold, stop))
    }

    fn check_text(&mut self, text: &str) -> Outcome {
        self.xwayland_text = None;
        self.text_layout = None;
        let mut printable = false;
        for c in text.chars() {
            match c {
                '\r' | '\n' | '\t' => (),
                c if !c.is_control() => printable = true,
                c => {
                    return Err(text_unavailable(&format!(
                        "cannot reliably type control character U+{:04X}",
                        u32::from(c)
                    )))
                }
            }
        }
        if text.is_empty() {
            return Ok(());
        }
        if let Desktop::KWin(kwin) = &self.desktop {
            let snapshot = kwin.snapshot().map_err(TakeoverError::failed)?;
            if let Some(window) = snapshot.active_window().filter(|window| window.xwayland) {
                let compositor = kwin.pid().map_err(TakeoverError::failed)?;
                self.ready(None, !crate::policy::has_secure_recipient::<AtspiRef>())?;
                let app = u32::try_from(window.pid)
                    .ok()
                    .filter(|&pid| pid != 0)
                    .ok_or_else(|| {
                        text_unavailable("KWin did not identify the focused XWayland process")
                    })?;
                let route = XWaylandText::open(compositor, app, &window.caption, text)
                    .map_err(|e| text_unavailable(&e))?;
                self.xwayland_text = Some((window.id.clone(), route));
            } else if printable {
                self.ready_for(None, !crate::policy::has_secure_recipient::<AtspiRef>(), true)?;
                if let Input::Portal(portal) = &mut self.input {
                    if !portal.has_committed_text()? {
                        return Err(text_unavailable(
                            "KWin and libei do not offer an EIS text device",
                        ));
                    }
                }
            }
        } else {
            // A different active window is focus loss, not an unknown field.
            self.ready(None, false)?;
            let committed = match &mut self.input {
                Input::Portal(portal) => portal.has_committed_text()?,
                Input::Direct(Some(sender)) => sender.has_text().map_err(TakeoverError::failed)?,
                _ => return Ok(()),
            };
            if !committed && printable {
                let modifiers = match &mut self.input {
                    Input::Portal(portal) => portal.keyboard_modifiers()?,
                    Input::Direct(Some(sender)) => sender.keyboard_modifiers().map_err(TakeoverError::failed)?,
                    _ => None,
                };
                let layout = keymap::Layout::open(modifiers).map_err(|e| text_unavailable(&e))?;
                for c in text.chars() {
                    if layout.stroke(c).is_none() {
                        return Err(text_unavailable(&format!("the current Wayland keyboard layout cannot type U+{:04X} and no EIS text device is available", u32::from(c))));
                    }
                }
                self.text_layout = Some(layout);
            }
        }
        Ok(())
    }

    fn type_transaction(&mut self, run: &mut TextTransaction<'_>) -> Outcome {
        if let Some((id, route)) = self.xwayland_text.take() {
            return route.type_transaction(run, |send| {
                self.ready(None, true)?;
                let Some(send) = send else {
                    return Ok(());
                };
                self.quiet_input(|session| {
                    session.track_key_replay(true, |session| {
                        let current = session.desktop.snapshot().map_err(TakeoverError::failed)?;
                        if current.active.as_deref() != Some(id.as_str()) {
                            return Err(TakeoverError::failed(
                                "KWin's focused XWayland window changed during text entry",
                            ));
                        }
                        let result = send();
                        if result.is_ok() {
                            // KWin can report XWayland's seat activity after the XTest reply.
                            // Keep the same per-key idle grace as the previous XWayland path.
                            thread::sleep(Duration::from_millis(25));
                        }
                        result
                    })
                })?;
                self.after_typed_key()
            });
        }
        run(&mut |text| self.type_text(text))
    }

    fn type_text(&mut self, text: &str) -> Outcome {
        if self.xwayland_text.is_some() {
            return self.type_transaction(&mut |send| send(text));
        }
        if let Some(layout) = self.text_layout.take() {
            let result = (|| {
                for c in text.chars() {
                    let stroke = layout.stroke(c).ok_or_else(|| text_unavailable("the character was not in the preflighted Wayland keyboard layout"))?;
                    self.ready(None, true)?;
                    let keys = stroke.keys();
                    self.with_keys(keys, |session| session.held(Hold::Key(stroke.code), |_| {
                        thread::sleep(POLL);
                        Ok(())
                    }))?;
                    self.after_typed_key()?;
                }
                Ok(())
            })();
            self.text_layout = Some(layout);
            return result;
        }
        if matches!(self.input, Input::Portal(_) | Input::Direct(_)) {
            let mut remaining = text;
            while !remaining.is_empty() {
                let end = remaining
                    .find(['\r', '\n', '\t'])
                    .unwrap_or(remaining.len());
                let (span, rest) = remaining.split_at(end);
                if !span.is_empty() {
                    self.ready_for(None, true, true)?;
                    self.quiet_input(|session| match &mut session.input {
                        Input::Portal(portal) => portal.commit_text(span),
                        Input::Direct(Some(sender)) => sender.text(span).map_err(TakeoverError::failed),
                        _ => Err(TakeoverError::failed("the Wayland input session has ended")),
                    })?;
                    if span
                        .chars()
                        .nth(usize::from(TEXT_WATCH_CHARS - 1))
                        .is_some()
                    {
                        self.watch_between_text_batches()?;
                    }
                }
                if let Some(c) = rest.chars().next() {
                    self.key(
                        &KeyCombo {
                            key: if c == '\t' { Key::Tab } else { Key::Return },
                            modifiers: Modifiers::default(),
                        },
                        Duration::ZERO,
                        &mut || false,
                    )?;
                    remaining = &rest[1..];
                } else {
                    break;
                }
            }
            return Ok(());
        }
        if self.ime_attachment_pending && !text.is_empty() {
            self.ready(None, true)?;
            self.ime_attachment_pending = false;
            if self.ime_may_grab
                && self.target.as_ref().is_some_and(|target| {
                    self.previous_active.as_deref() != Some(target.id.as_str())
                })
            {
                // Let the input method follow the newly focused text-input client.
                thread::sleep(Duration::from_millis(20));
            }
        }
        let mut remaining = text;
        let literal_ascii = matches!(self.desktop, Desktop::Umbriel) && self.ime_may_grab;
        while !remaining.is_empty() {
            let mut symbols = ['\0'; umbriel::TEXT_SLOTS];
            let mut count = 0;
            let mut end = remaining.len();
            for (offset, c) in remaining.char_indices() {
                if c.is_ascii() || c.is_control() || symbols[..count].contains(&c) {
                    continue;
                }
                if count == symbols.len() {
                    end = offset;
                    break;
                }
                symbols[count] = c;
                count += 1;
            }
            let (batch, rest) = remaining.split_at(end);
            let mut prepare_map = literal_ascii || count != 0;
            for c in batch.chars() {
                let key = match text_event(c)? {
                    TextKey::Physical(code, shifted) => Ok((code, shifted)),
                    TextKey::Symbol(symbol) => Err(symbol),
                };
                if let Ok((code @ (15 | 28), _)) = key {
                    // Tab and Return can change the keyboard target.
                    self.ready(None, true)?;
                    self.held(Hold::Key(code), |_| {
                        thread::sleep(POLL);
                        Ok(())
                    })?;
                    self.after_typed_key()?;
                    prepare_map |= literal_ascii;
                    continue;
                }
                if prepare_map {
                    self.input.deliver(
                        |_| unreachable!("Umbriel text is not portal input"),
                        |input| input.text_map(&symbols[..count], literal_ascii),
                    )?;
                    prepare_map = false;
                }
                self.ready(None, true)?;
                let outcome = self.quiet_input(|session| {
                    session.track_key_replay(true, |session| match &mut session.input {
                        Input::Umbriel(Some(input)) => {
                            input.tap_text(key).map_err(TakeoverError::failed)
                        }
                        _ => Err(TakeoverError::failed("the Umbriel input session has ended")),
                    })
                });
                if outcome.is_err() {
                    self.input.close();
                }
                outcome?;
                self.after_typed_key()?;
            }
            remaining = rest;
        }
        Ok(())
    }

    fn keep_in_front(&mut self) {
        self.keep_front = true;
    }

    fn end(&mut self) -> Vec<String> {
        if self.ended {
            return Vec::new();
        }
        self.ended = true;
        let mut warnings = self.activity.warnings();
        if let Err(error) = self.gesture_release() {
            warnings.push(error.message);
        }
        warnings.extend(self.banner_warning.take());
        if self.sway_layer_info_missing {
            warnings.push("Sway IPC does not expose layer-shell surface geometry; layers covering the pointer target could not be checked.".into());
        }
        if self.pointer_focus_unverified {
            warnings.push("AT-SPI could not identify the active Wayland window; the check for a protected app could not be completed before pointer input.".into());
        }
        if matches!(self.desktop, Desktop::Generic) && self.last_pointer.is_some() {
            warnings.push("The Wayland compositor did not expose what was under the pointer; its target and password-field hit test could not be verified.".into());
        }
        if let Some(last) = self.last_ime_key.take() {
            let remaining = IME_DRAIN.saturating_sub(last.elapsed());
            if !remaining.is_zero() {
                thread::sleep(remaining);
            }
            if matches!(self.desktop, Desktop::KWin(_)) {
                warnings.push("An active KWin input method can consume physical keys. Use an app-state expectation to confirm their effect.".into());
            }
        }
        let keep_session;
        let shell_block = self.noctalia.as_ref()
            .and_then(|shell| check_shell(shell.input_status(), true).err());
        if let Some(error) = shell_block {
            keep_session = false;
            warnings.push(format!("did not restore the pointer or previous window: {error}"));
        } else if self.banner.as_mut().is_some_and(|banner| !banner.is_running()) {
            keep_session = false;
            warnings
                .push("the Wayland takeover banner closed before input could be restored".into());
        } else {
            let saved = if matches!(self.desktop, Desktop::Generic) {
                // This route has no compositor window geometry to restore.
                Ok(Snapshot { active: None, pointer: None, windows: Vec::new(), displays: Vec::new() })
            } else {
                self.desktop.snapshot()
            };
            match saved {
                Ok(snapshot) => {
                    let pointer = snapshot.pointer.or_else(|| self.activity.position());
                    let intervened = self.activity.observe(pointer);
                    keep_session = !intervened;
                    if let (Some(last), Some(current), Some(previous)) =
                        (self.last_pointer, pointer, self.previous_pointer)
                    {
                        if !intervened && same_point(last, current) {
                            let restored = if self.activity.controlling() {
                                self.motion(previous)
                            } else {
                                self.input.motion(previous.0, previous.1)
                            };
                            if let Err(e) = restored {
                                warnings.push(format!("could not restore the pointer: {e}"));
                            } else if matches!(self.desktop, Desktop::Sway(_)) && !same_point(current, previous) {
                                // The Wayland acknowledgement precedes the cursor plane update.
                                // Keep the lease until the next plan can sample the restored point.
                                let deadline = Instant::now() + Duration::from_millis(70);
                                if !self.activity.confirm_cursor_restore(previous, deadline) {
                                    warnings.push("Sway did not confirm the restored pointer position.".into());
                                }
                            }
                        }
                    } else if self.last_pointer.is_some() && !matches!(self.desktop, Desktop::KWin(_)) {
                        warnings.push(if matches!(self.desktop, Desktop::Umbriel) {
                            "could not read Umbriel's cursor metadata; the pointer was not restored".into()
                        } else {
                            "Wayland cursor metadata was unavailable; pointer movement could not be monitored or restored.".into()
                        });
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
                Err(e) => {
                    keep_session = false;
                    warnings.push(format!("could not verify the pointer or previous window to restore: {e}"));
                }
            }
        }
        let closed_or_retained = if keep_session { self.input.finish() } else { self.input.close() };
        if !closed_or_retained {
            warnings
                .push("the Wayland portal did not acknowledge closing the input session".into());
        }
        self.activity.disarm();
        self.banner.take();
        warnings
    }
}

impl Drop for Takeover {
    fn drop(&mut self) {
        self.end();
    }
}
