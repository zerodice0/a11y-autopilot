//! Linux backend: AT-SPI2 over D-Bus.
//!
//! Accessibility operations use the same bus on Wayland and X11. The two
//! sessions have separate implementations for capture, coordinates and input.

mod atspi;
pub mod banner;
mod clipboard;
mod desktop_apps;
mod native;
mod password;
pub mod permission_store;
pub mod portal;
#[cfg(test)]
mod test_peer;
mod wake;
mod wayland;
mod x11;

use std::collections::HashSet;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_lite::future::block_on;
use zbus::zvariant::Value;

use atspi::{backend_error, state, value_f64, value_i32, AtspiRef, Bus};

use crate::backend::x11_logic::{session_kind, SessionKind};
use crate::backend::{
    ActionKind, AppInfo, Backend, BackendError, BackendResult, Capabilities, Capture,
    CaptureRequest, Change, Check, Children, DisplayInfo, ErrorKind, InputGuard, InputSession,
    InsertAt, InstalledApp, NoGuard, NodeInfo, OpenRequest, Opened, Position, ReadOpts, Rect,
    Reports, SessionTarget, States, TakeoverError, Tree, ValueArg, ValueRead, WindowInfo,
    WindowState,
};
use crate::roles::role_carries_value;

/// The application id under which this server introduces itself to
/// xdg-desktop-portal. The portal keys its permissions by application id and
/// only accepts an id that has a desktop entry of the same name (see
/// `a11y-autopilot install`).
pub const APP_ID: &str = "io.github.zerodice0.A11yAutopilot";

/// Longest text read from a text element, in characters.
const MAX_TEXT_CHARS: i32 = 4096;
const NO_DISPLAY: &str =
    "no display is set (WAYLAND_DISPLAY or DISPLAY), so there is no desktop to work with";
/// How long to wait for the screenshot portal before giving up.
const SCREENSHOT_WAIT: Duration = Duration::from_secs(15);

pub struct LinuxBackend {
    bus: Mutex<Option<Arc<Bus>>>,
    /// One compositor listing shared by the `windows` calls following `apps`.
    native_windows: Mutex<Arc<[native::NativeWindow]>>,
}

impl LinuxBackend {
    pub fn new() -> Self {
        Self {
            bus: Mutex::new(None),
            native_windows: Mutex::new(Arc::from([])),
        }
    }

    /// The accessibility bus connection, made on first use so that the server
    /// can start (and list its tools) without a desktop session.
    fn bus(&self) -> BackendResult<Arc<Bus>> {
        let mut slot = self.bus.lock().unwrap();
        if let Some(bus) = slot.as_ref().filter(|bus| !bus.is_closed()) {
            return Ok(Arc::clone(bus));
        }
        let bus = Arc::new(Bus::connect()?);
        *slot = Some(Arc::clone(&bus));
        Ok(bus)
    }

    fn atspi_apps(&self) -> BackendResult<Vec<AppInfo>> {
        let bus = self.bus()?;
        let registry = AtspiRef::new(atspi::REGISTRY_BUS, atspi::ROOT_PATH);
        let roots = bus
            .children(&registry)
            .map_err(|e| backend_error(&e, "listing accessible applications"))?;
        let own = std::process::id();
        // Every application is asked at once; one that vanished is not listed.
        let probes = bus.app_probes(&roots);
        Ok(roots
            .into_iter()
            .zip(probes)
            .filter_map(|(root, (name, pid))| {
                let name = name.ok()?.unwrap_or_default();
                let pid = pid.ok().filter(|pid| *pid != own)?;
                let (process, aliases) = process_names(pid, &name);
                Some(AppInfo {
                    name: if name.is_empty() {
                        process.clone()
                    } else {
                        name
                    },
                    bundle_id: None,
                    process,
                    pid,
                    aliases,
                    handle: app_handle(&root),
                })
            })
            .collect())
    }
}

fn native_windows() -> BackendResult<Vec<native::NativeWindow>> {
    match session_kind() {
        SessionKind::Wayland => wayland::native_windows(),
        SessionKind::X11 => x11::native_windows(),
        SessionKind::Headless => Ok(Vec::new()),
    }
}

fn no_accessibility() -> BackendError {
    BackendError::unsupported(
        "this app exposes no accessibility elements; use a screenshot and at points instead",
    )
}

fn live_native<'a>(
    el: &AtspiRef,
    windows: &'a [native::NativeWindow],
) -> BackendResult<&'a native::NativeWindow> {
    let id = native::window_id(el).ok_or_else(no_accessibility)?;
    let window = windows
        .iter()
        .find(|window| window.id == id && window.pid.is_some_and(|pid| u64::from(pid) == el.epoch))
        .ok_or_else(|| {
            BackendError::stale(
                "the display server no longer reports this window; call desktop_windows again",
            )
        })?;
    let pid = window.pid.unwrap_or_default();
    let (process, aliases) = process_names(pid, window.app_id.as_deref().unwrap_or_default());
    let app = AppInfo {
        name: window.app_id.clone().unwrap_or_default(),
        bundle_id: window.app_id.clone(),
        process,
        pid,
        aliases,
        handle: String::new(),
    };
    if let Some(reason) = crate::safety::forbidden_reason(&app) {
        return Err(BackendError::new(ErrorKind::Permission, reason));
    }
    Ok(window)
}

fn native_info(el: &AtspiRef, windows: &[native::NativeWindow]) -> BackendResult<NodeInfo> {
    let window = live_native(el, windows)?;
    Ok(NodeInfo {
        role: "window".to_string(),
        name: (!window.title.is_empty()).then(|| window.title.clone()),
        states: States {
            focused: window.focused,
            ..States::default()
        },
        reports: Reports::Nothing,
        ..NodeInfo::default()
    })
}

impl Default for LinuxBackend {
    fn default() -> Self {
        Self::new()
    }
}

/// Ends the handle of an app listed by `quick_apps`: the display server was not
/// asked, so the windows it reported to an earlier call say nothing about it.
const QUICK: &str = " quick";

/// The accessibility bus generation, unique bus name and root path.
fn app_handle(app_ref: &AtspiRef) -> String {
    format!("{} {} {}", app_ref.epoch, app_ref.bus, app_ref.path)
}

fn parse_app_handle(handle: &str) -> Option<AtspiRef> {
    let handle = handle.strip_suffix(QUICK).unwrap_or(handle);
    let (epoch, target) = handle.split_once(' ')?;
    let (bus, path) = target.split_once(' ')?;
    let mut app = AtspiRef::new(bus, path);
    app.epoch = epoch.parse().ok()?;
    Some(app)
}

/// Process name and alternative names of a process, from `/proc`.
fn process_names(pid: u32, fallback: &str) -> (String, Vec<String>) {
    let base = |p: &str| p.rsplit('/').next().unwrap_or(p).to_string();
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_string());
    let cmdline: Vec<String> = std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|raw| {
            raw.split(|b| *b == 0)
                .filter(|a| !a.is_empty())
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect()
        })
        .unwrap_or_default();

    let process = exe
        .clone()
        .or_else(|| comm.clone())
        .unwrap_or_else(|| fallback.to_string());
    let mut aliases = Vec::new();
    aliases.extend(comm);
    if let Some(argv0) = cmdline.first() {
        aliases.push(base(argv0));
    }
    // An interpreter hosts the program: its script name identifies the app.
    let interpreter = ["python", "node", "ruby", "perl", "java", "bash", "sh"]
        .iter()
        .any(|i| process.starts_with(i));
    if interpreter {
        if let Some(script) = cmdline.iter().skip(1).find(|a| !a.starts_with('-')) {
            aliases.push(base(script));
        }
    }
    aliases.retain(|a| !a.is_empty() && *a != process);
    aliases.sort();
    aliases.dedup();
    (process, aliases)
}

async fn text_of(bus: &Bus, el: &AtspiRef) -> Option<String> {
    let count = value_i32(
        &bus.get_property_async(el, atspi::IFACE_TEXT, "CharacterCount")
            .await
            .ok()?,
    )?;
    if count <= 0 {
        return Some(String::new());
    }
    bus.text_async(el, 0, count.min(MAX_TEXT_CHARS)).await.ok()
}

async fn number_of(bus: &Bus, el: &AtspiRef) -> Option<String> {
    bus.get_property_async(el, atspi::IFACE_VALUE, "CurrentValue")
        .await
        .ok()
        .as_ref()
        .and_then(value_f64)
        .map(|n| {
            if n.fract() == 0.0 {
                format!("{}", n as i64)
            } else {
                n.to_string()
            }
        })
}

fn is_checkable(role_name: &str, states: &[u32]) -> bool {
    matches!(
        role_name,
        "check box"
            | "radio button"
            | "toggle button"
            | "check menu item"
            | "radio menu item"
            | "switch"
    ) || state::has(states, state::CHECKABLE)
}

/// The check state of a checkable element, `None` for any other.
fn check_state(role_name: &str, words: &[u32]) -> Option<Check> {
    is_checkable(role_name, words).then(|| {
        if state::has(words, state::INDETERMINATE) {
            Check::Mixed
        } else if state::has(words, state::CHECKED) {
            Check::On
        } else {
            Check::Off
        }
    })
}

fn node_info<N: AsRef<str> + Into<String>>(
    role: String,
    name: Option<N>,
    role_name: &str,
    words: &[u32],
) -> NodeInfo {
    NodeInfo {
        secure: role == "securetextfield",
        role,
        name: name
            .filter(|n| !n.as_ref().trim().is_empty())
            .map(Into::into),
        states: States {
            checked: check_state(role_name, words),
            selected: state::has(words, state::SELECTED),
            disabled: !state::has(words, state::ENABLED) && !state::has(words, state::SENSITIVE),
            focused: state::has(words, state::FOCUSED),
        },
        // atk-bridge withholds the events of these objects.
        reports: if state::has(words, state::TRANSIENT) {
            Reports::Nothing
        } else if state::has(words, state::MANAGES_DESCENDANTS) {
            Reports::NotChildren
        } else {
            Reports::All
        },
        ..NodeInfo::default()
    }
}

fn wants_value(info: &NodeInfo, value: ValueRead) -> bool {
    !info.secure
        && info.states.checked.is_none()
        && match value {
            ValueRead::Skip => false,
            ValueRead::IfLikely => role_carries_value(&info.role),
            ValueRead::Always => true,
        }
}

impl Backend for LinuxBackend {
    type Element = AtspiRef;
    const BATCH: usize = 64;

    fn apps(&self) -> BackendResult<Vec<AppInfo>> {
        let atspi = self.atspi_apps();
        let windows: Arc<[_]> = native_windows()
            .unwrap_or_default()
            .into_iter()
            .filter(|window| {
                window
                    .pid
                    .is_some_and(|pid| pid != 0 && pid != std::process::id())
            })
            .collect::<Vec<_>>()
            .into();
        *self.native_windows.lock().unwrap() = Arc::clone(&windows);
        let mut apps = match atspi {
            Ok(apps) => apps,
            Err(error) if windows.is_empty() => return Err(error),
            Err(_) => Vec::new(),
        };
        let mut known: HashSet<_> = apps.iter().map(|a| a.pid).collect();
        let mut desktop_names = None;
        for window in windows.iter() {
            let Some(pid) = window.pid.filter(|pid| known.insert(*pid)) else {
                continue;
            };
            let desktop = window.app_id.as_ref().and_then(|id| {
                desktop_names
                    .get_or_insert_with(|| {
                        desktop_apps::native_names(
                            windows.iter().filter_map(|w| w.app_id.as_deref()),
                        )
                    })
                    .get(id)
            });
            let (process, mut aliases) =
                process_names(pid, window.app_id.as_deref().unwrap_or_default());
            if process.is_empty() && desktop.is_none() {
                continue;
            }
            aliases.extend(window.app_id.iter().cloned());
            if let Some(desktop) = desktop {
                aliases.extend(desktop.aliases.iter().cloned());
            }
            apps.push(AppInfo {
                name: desktop.map_or_else(|| process.clone(), |desktop| desktop.name.clone()),
                bundle_id: desktop
                    .map(|desktop| desktop.id.clone())
                    .or_else(|| window.app_id.clone()),
                process,
                pid,
                aliases,
                handle: String::new(),
            });
        }
        Ok(apps)
    }

    fn quick_apps(&self) -> Option<BackendResult<Vec<AppInfo>>> {
        let mut apps = self.atspi_apps();
        for app in apps.iter_mut().flatten() {
            app.handle.push_str(QUICK);
        }
        Some(apps)
    }

    /// An app that has accessible windows is described by these alone. The two
    /// lists are never read at the same moment, so comparing them would bring
    /// back windows that were closed or renamed in between.
    fn windows(&self, app: &AppInfo) -> BackendResult<Vec<WindowInfo<AtspiRef>>> {
        let snapshot = Arc::clone(&self.native_windows.lock().unwrap());
        let native = snapshot
            .iter()
            .filter(|window| window.pid == Some(app.pid) && !app.handle.ends_with(QUICK));
        let atspi = if let Some(root) = parse_app_handle(&app.handle) {
            self.bus().and_then(|bus| {
                bus.top_levels(&root)
                    .map_err(|e| backend_error(&e, &format!("listing the windows of {}", app.name)))
            })
        } else {
            Ok(Vec::new())
        };
        let mut windows: Vec<_> = match atspi {
            Ok(windows) => windows,
            Err(error) if native.clone().next().is_none() => return Err(error),
            Err(_) => Vec::new(),
        }
        .into_iter()
        .map(|(element, title)| WindowInfo {
            element,
            app: app.clone(),
            title: title.unwrap_or_default(),
        })
        .collect();
        if windows.is_empty() {
            windows.extend(native.map(|window| {
                let mut element = native::element(&window.id);
                element.epoch = u64::from(app.pid);
                WindowInfo {
                    element,
                    app: app.clone(),
                    title: window.title.clone(),
                }
            }));
        }
        Ok(windows)
    }

    fn read(&self, el: &AtspiRef, opts: ReadOpts) -> BackendResult<NodeInfo> {
        if native::window_id(el).is_some() {
            return native_info(el, &native_windows()?);
        }
        block_on(self.bus()?.read_node_async(el, opts))
    }

    fn read_many(&self, reads: &[(AtspiRef, ReadOpts)]) -> Vec<BackendResult<NodeInfo>> {
        if reads.is_empty() {
            return Vec::new();
        }
        if reads.iter().any(|(el, _)| native::window_id(el).is_some()) {
            let windows = native_windows();
            return reads
                .iter()
                .map(|(el, opts)| {
                    if native::window_id(el).is_some() {
                        native_info(el, windows.as_deref().map_err(Clone::clone)?)
                    } else {
                        self.read(el, *opts)
                    }
                })
                .collect();
        }
        match self.bus() {
            Ok(bus) => bus.read_nodes(reads),
            Err(err) => vec![Err(err); reads.len()],
        }
    }

    fn children(&self, el: &AtspiRef, limit: usize) -> BackendResult<Children<AtspiRef>> {
        if native::window_id(el).is_some() {
            return Ok(Children {
                items: Vec::new(),
                total: 0,
            });
        }
        block_on(self.bus()?.limited_children_async(el, limit))
    }

    fn children_many(
        &self,
        els: &[AtspiRef],
        limit: usize,
    ) -> Vec<BackendResult<Children<AtspiRef>>> {
        if els.is_empty() {
            return Vec::new();
        }
        if els.iter().any(|el| native::window_id(el).is_some()) {
            return els.iter().map(|el| self.children(el, limit)).collect();
        }
        match self.bus() {
            Ok(bus) => bus.limited_children_many(els, limit),
            Err(err) => vec![Err(err); els.len()],
        }
    }

    fn perform(&self, el: &AtspiRef, action: ActionKind<'_>) -> BackendResult<()> {
        if native::window_id(el).is_some() {
            return Err(no_accessibility());
        }
        let bus = self.bus()?;
        let ctx = "performing an action";
        let index = match action {
            ActionKind::Press => {
                return if bus.press(el)? {
                    Ok(())
                } else {
                    Err(BackendError::unsupported(
                        "the element refused its activation action",
                    ))
                };
            }
            ActionKind::Named(wanted) => {
                let atspi::Actions { localized, names } =
                    block_on(bus.actions_async(el)).map_err(|e| backend_error(&e, ctx))?;
                let want = wanted.trim().to_lowercase();
                names
                    .iter()
                    .position(|n| *n == want)
                    .or_else(|| {
                        localized.iter().position(|(n, d, _)| {
                            n.to_lowercase() == want || d.to_lowercase() == want
                        })
                    })
                    .ok_or_else(|| {
                        BackendError::unsupported(format!(
                            "no action '{wanted}'; available: {}",
                            names.join(", ")
                        ))
                    })? as i32
            }
        };
        let done = bus
            .do_action(el, index)
            .map_err(|e| backend_error(&e, ctx))?;
        if done {
            Ok(())
        } else {
            Err(BackendError::new(
                ErrorKind::Unsupported,
                "the element has no such action or refused it".to_string(),
            ))
        }
    }

    fn set_value(&self, el: &AtspiRef, value: &ValueArg) -> BackendResult<()> {
        if native::window_id(el).is_some() {
            return Err(no_accessibility());
        }
        let bus = self.bus()?;
        let ctx = "setting the value";
        // A checkbox is flipped by its default action; no interface list is needed.
        if let ValueArg::Bool(want) = value {
            let (role_name, words) = bus
                .role_and_state(el)
                .map_err(|e| backend_error(&e, "reading an element"))?;
            let current = check_state(&role_name, &words)
                .ok_or_else(|| BackendError::unsupported("the element is not checkable"))?;
            return if (current == Check::On) == *want {
                Ok(())
            } else {
                self.perform(el, ActionKind::Press)
            };
        }
        let interfaces = bus.interfaces(el).map_err(|e| backend_error(&e, ctx))?;
        let has_interface = |suffix: &str| interfaces.iter().any(|i| i.ends_with(suffix));
        match value {
            ValueArg::Text(text) if has_interface("EditableText") => {
                let ok = bus
                    .set_text_contents(el, text)
                    .map_err(|e| backend_error(&e, ctx))?;
                if ok {
                    Ok(())
                } else {
                    Err(BackendError::failed(
                        "the element refused the new text (read-only?)",
                    ))
                }
            }
            ValueArg::Text(text) if has_interface("Value") => {
                let n: f64 = text.trim().parse().map_err(|_| {
                    BackendError::failed(format!("'{text}' is not a number for this element"))
                })?;
                bus.set_property(el, atspi::IFACE_VALUE, "CurrentValue", Value::from(n))
                    .map_err(|e| backend_error(&e, ctx))
            }
            ValueArg::Number(n) if has_interface("Value") => bus
                .set_property(el, atspi::IFACE_VALUE, "CurrentValue", Value::from(*n))
                .map_err(|e| backend_error(&e, ctx)),
            ValueArg::Number(n) if has_interface("EditableText") => {
                let text = if n.fract() == 0.0 {
                    format!("{}", *n as i64)
                } else {
                    n.to_string()
                };
                let ok = bus
                    .set_text_contents(el, &text)
                    .map_err(|e| backend_error(&e, ctx))?;
                if ok {
                    Ok(())
                } else {
                    Err(BackendError::failed(
                        "the element refused the new text (read-only?)",
                    ))
                }
            }
            _ => Err(BackendError::unsupported(
                "the element exposes neither an editable text nor a value interface for this value",
            )),
        }
    }

    fn insert_text(&self, el: &AtspiRef, text: &str, at: InsertAt) -> BackendResult<()> {
        if native::window_id(el).is_some() {
            return Err(no_accessibility());
        }
        self.bus()?.insert_at(el, text, at)
    }

    fn full_text(&self, el: &AtspiRef) -> BackendResult<String> {
        if native::window_id(el).is_some() {
            return Err(no_accessibility());
        }
        self.bus()?.full_text(el)
    }

    fn select_range(&self, el: &AtspiRef, text: &str, range: Range<usize>) -> BackendResult<()> {
        if native::window_id(el).is_some() {
            return Err(no_accessibility());
        }
        self.bus()?.select_text(el, text, range)
    }

    fn parent(&self, el: &AtspiRef) -> BackendResult<Option<AtspiRef>> {
        if native::window_id(el).is_some() {
            return Ok(None);
        }
        self.bus()?.parent(el)
    }

    fn attributes(&self, el: &AtspiRef) -> BackendResult<Vec<(String, String)>> {
        if native::window_id(el).is_some() {
            return Ok(vec![("processId".to_string(), el.epoch.to_string())]);
        }
        self.bus()?.attributes(el)
    }

    fn element_at(
        &self,
        window: &WindowInfo<AtspiRef>,
        x: f64,
        y: f64,
    ) -> BackendResult<Option<AtspiRef>> {
        if native::window_id(&window.element).is_some() {
            return Err(no_accessibility());
        }
        let bus = self.bus()?;
        let (x, y, coords) = match session_kind() {
            SessionKind::Wayland => {
                let (origin_x, origin_y) = wayland::window_atspi_origin(window)?;
                (x - origin_x, y - origin_y, 1)
            }
            SessionKind::X11 => (x, y, 0),
            SessionKind::Headless => return Err(BackendError::unsupported(NO_DISPLAY)),
        };
        if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&x)
            || !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&y)
        {
            return Ok(None);
        }
        bus.hit_test(&window.element, x.floor() as i32, y.floor() as i32, coords)
    }

    fn focused_element(&self, window: &WindowInfo<AtspiRef>) -> BackendResult<Option<AtspiRef>> {
        if native::window_id(&window.element).is_some() {
            return Err(no_accessibility());
        }
        self.bus()?.focused_below(&window.element)
    }

    fn menu_bar(&self, window: &WindowInfo<AtspiRef>) -> BackendResult<Option<AtspiRef>> {
        if native::window_id(&window.element).is_some() {
            return Err(no_accessibility());
        }
        self.bus()?.menu_bar(&window.element)
    }

    fn open_menus(&self, window: &WindowInfo<AtspiRef>) -> BackendResult<Vec<AtspiRef>> {
        if native::window_id(&window.element).is_some() {
            return Err(no_accessibility());
        }
        let root = parse_app_handle(&window.app.handle)
            .ok_or_else(|| BackendError::failed("the application has no accessibility handle"))?;
        self.bus()?.open_menus(&root)
    }

    fn focus(&self, el: &AtspiRef) -> BackendResult<()> {
        if native::window_id(el).is_some() {
            return Err(no_accessibility());
        }
        let bus = self.bus()?;
        let ok = bus
            .grab_focus(el)
            .map_err(|e| backend_error(&e, "focusing the element"))?;
        if ok {
            Ok(())
        } else {
            Err(BackendError::failed("the element did not take the focus"))
        }
    }

    fn capture(&self, request: &CaptureRequest<'_, AtspiRef>) -> BackendResult<Capture> {
        let bus = self.bus()?;
        match session_kind() {
            SessionKind::Wayland => wayland::capture(&bus, request),
            SessionKind::X11 => x11::capture(&bus, request),
            SessionKind::Headless => Err(BackendError::unsupported(NO_DISPLAY)),
        }
    }

    fn displays(&self) -> BackendResult<Vec<DisplayInfo>> {
        match session_kind() {
            SessionKind::Wayland => wayland::displays(),
            SessionKind::X11 => x11::displays(),
            SessionKind::Headless => Err(BackendError::unsupported(NO_DISPLAY)),
        }
    }

    fn window_states(&self, windows: &[&WindowInfo<AtspiRef>]) -> Vec<WindowState> {
        let unknown = || vec![WindowState::default(); windows.len()];
        let Ok(bus) = self.bus() else {
            return unknown();
        };
        match session_kind() {
            SessionKind::Wayland => wayland::window_states(&bus, windows),
            SessionKind::X11 => x11::window_states(&bus, windows),
            SessionKind::Headless => unknown(),
        }
    }

    fn installed_apps(&self) -> BackendResult<Vec<InstalledApp>> {
        desktop_apps::installed_apps(&self.apps().unwrap_or_default())
    }

    fn open(&self, request: &OpenRequest) -> BackendResult<Opened> {
        desktop_apps::open(request)
    }

    fn clipboard_read(&self) -> BackendResult<Option<String>> {
        clipboard::read()
    }

    fn clipboard_write(&self, text: &str) -> BackendResult<()> {
        clipboard::write(text)
    }

    fn capabilities(&self) -> Capabilities {
        let kind = session_kind();
        Capabilities {
            platform: match kind {
                SessionKind::Wayland => "linux-wayland",
                SessionKind::X11 => "linux-x11",
                SessionKind::Headless => "linux-headless",
            },
            capture: match kind {
                SessionKind::Headless => Err(NO_DISPLAY.to_string()),
                _ => Ok(()),
            },
            takeover: self.takeover_support().map_err(|e| e.message),
            background: Err(
                "Linux desktops have no way to send input to a window in the background"
                    .to_string(),
            ),
            clipboard: clipboard::support(),
            user_input_watch: match kind {
                SessionKind::X11 => x11::input_watch_support(),
                _ => Err("Wayland does not let applications watch the user's input".to_string()),
            },
            screen_locked: desktop_apps::screen_locked(),
            secure_input: None,
        }
    }

    fn bulk_tree(
        &self,
        root: &AtspiRef,
        max_depth: usize,
        max_nodes: usize,
        opts: ReadOpts,
    ) -> Option<Tree<AtspiRef>> {
        if native::window_id(root).is_some() {
            return None;
        }
        self.bus().ok()?.bulk_tree(root, max_depth, max_nodes, opts)
    }

    fn follow(&self, window: &AtspiRef) -> Option<Position> {
        if native::window_id(window).is_some() {
            return None;
        }
        self.bus().ok()?.follow(window)
    }

    fn covers(&self, window: &AtspiRef, el: &AtspiRef) -> bool {
        if native::window_id(window).is_some() {
            return window == el;
        }
        window.epoch == el.epoch && window.bus == el.bus
    }

    fn changes(
        &self,
        window: &AtspiRef,
        since: Position,
    ) -> Option<(Vec<Change<AtspiRef>>, Position)> {
        if native::window_id(window).is_some() {
            return None;
        }
        self.bus().ok()?.changes(window, since)
    }

    fn input_guard(&self, app: Option<&AppInfo>) -> Box<dyn InputGuard> {
        match session_kind() {
            SessionKind::Wayland => wayland::input_guard(app),
            SessionKind::X11 => x11::input_guard(app),
            SessionKind::Headless => Box::new(NoGuard),
        }
    }

    fn takeover_support(&self) -> Result<(), TakeoverError> {
        match session_kind() {
            SessionKind::Wayland => wayland::support(),
            SessionKind::X11 => x11::support(),
            SessionKind::Headless => Err(TakeoverError::unavailable(NO_DISPLAY)),
        }
    }

    fn frame(&self, window: &WindowInfo<AtspiRef>, el: &AtspiRef) -> BackendResult<Option<Rect>> {
        if let (SessionKind::X11, Some(id)) = (session_kind(), native::window_id(el)) {
            if el != &window.element {
                return Err(no_accessibility());
            }
            return x11::native_frame(id);
        }
        let bus = self.bus()?;
        if session_kind() == SessionKind::Wayland {
            return wayland::frame(&bus, window, el);
        }
        match bus.extents(el) {
            Ok((x, y, width, height)) => Ok(Some(Rect::new(
                f64::from(x),
                f64::from(y),
                f64::from(width),
                f64::from(height),
            ))
            .filter(Rect::is_usable)),
            Err(e) => {
                let error = backend_error(&e, "reading the frame");
                // An element without the Component interface has no frame.
                if error.kind == ErrorKind::Unsupported {
                    Ok(None)
                } else {
                    Err(error)
                }
            }
        }
    }

    fn begin_takeover(
        &self,
        target: SessionTarget<'_, AtspiRef>,
    ) -> Result<Box<dyn InputSession>, TakeoverError> {
        self.takeover_support()?;
        let bus = self.bus().map_err(|e| TakeoverError::failed(e.message))?;
        match session_kind() {
            SessionKind::Wayland => wayland::begin(bus, target),
            _ => Ok(Box::new(x11::begin(bus, target)?)),
        }
    }
}
