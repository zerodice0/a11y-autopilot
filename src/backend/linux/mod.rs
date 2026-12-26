//! Linux backend: AT-SPI2 over D-Bus.
//!
//! Accessibility operations use the same bus on Wayland and X11. The two
//! sessions have separate implementations for capture, coordinates and input.

mod atspi;
mod audio;
mod background;
pub mod banner;
mod clipboard;
pub use clipboard::run_clipboard_provider;
mod desktop_apps;
mod exported_menu;
mod native;
mod noctalia;
mod password;
pub mod permission_store;
pub mod portal;
pub mod session_env;
mod stream;
#[cfg(test)]
mod test_peer;
mod wake;
mod wayland;
pub(crate) use wayland::confirm_overlay_exit;
mod x11;

pub(crate) fn cursor_drag_duration(_points: &[(f64, f64)], foreground: bool) -> std::time::Duration {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        wayland::DEFAULT_DRAG_DURATION
    } else if foreground {
        x11::DEFAULT_DRAG_DURATION
    } else {
        x11::background::DEFAULT_DRAG_DURATION
    }
}

pub(crate) use x11::release_guard_event;
#[doc(hidden)]
pub use wayland::{run_held_input_worker, HELD_INPUT_WORKER};
#[doc(hidden)]
pub use x11::background::{run_child as run_x11_background_guard, SUBCOMMAND as X11_BACKGROUND_GUARD};
#[doc(hidden)]
pub use x11::keymap::{run_child as run_x11_keymap_guard, SUBCOMMAND as X11_KEYMAP_GUARD};

use std::collections::HashSet;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_lite::future::block_on;

use atspi::{backend_error, state, value_f64, value_i32, AtspiRef, Bus};
pub(crate) use atspi::check_accessibility_bus;
pub(crate) use desktop_apps::shares_java_launch_group;

use crate::backend::x11_logic::{session_kind, SessionKind};
use crate::backend::{
    ActionKind, AppInfo, Backend, BackendError, BackendResult, Capabilities, Capture,
    CaptureRequest, Change, Check, Children, DisplayInfo, ErrorKind, InputGuard, InputSession,
    InsertAt, InstalledApp, NoGuard, NodeInfo, OpenRequest, Opened, Position, ReadOpts, Rect,
    Reports, ScreenHit, SecureWrite, SessionTarget, States, TakeoverError, TextUnit, Tree, ValueArg, ValueRead, WindowInfo,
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
    "no display is set (WAYLAND_DISPLAY or DISPLAY) and none was found when the server started, so there is no desktop to work with; if one is running now, restart the server";
/// How long to wait for the screenshot portal before giving up.
const SCREENSHOT_WAIT: Duration = Duration::from_secs(15);

pub struct LinuxBackend {
    bus: Mutex<Option<Arc<Bus>>>,
    background_target: Arc<Mutex<Option<AtspiRef>>>,
    wayland_activity: wayland::Activity,
    /// One compositor listing shared by the `windows` calls following `apps`.
    native_windows: Mutex<Arc<[native::NativeWindow]>>,
}

impl LinuxBackend {
    pub fn new() -> Self {
        Self {
            bus: Mutex::new(None),
            background_target: Arc::default(),
            wayland_activity: wayland::Activity::default(),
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
                Some(accessible_app(&root, pid, name))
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
    let app = native_app(window, window.pid.unwrap_or_default());
    if let Some(reason) = crate::safety::forbidden_reason(&app) {
        return Err(BackendError::new(ErrorKind::Permission, reason));
    }
    Ok(window)
}

fn native_app(window: &native::NativeWindow, pid: u32) -> AppInfo {
    let (process, aliases) = process_names(pid, window.app_id.as_deref().unwrap_or_default());
    AppInfo {
        name: window.app_id.clone().unwrap_or_default(),
        bundle_id: window.app_id.clone(),
        process,
        pid,
        aliases,
        handle: String::new(),
    }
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

fn accessible_app(root: &AtspiRef, pid: u32, name: String) -> AppInfo {
    let (process, aliases) = process_names(pid, &name);
    AppInfo {
        name: if name.is_empty() {
            process.clone()
        } else {
            name
        },
        bundle_id: None,
        process,
        pid,
        aliases,
        handle: app_handle(root),
    }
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
        .filter(|n| n.is_finite())
        .map(|n| n.to_string())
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
        hidden: !state::has(words, state::VISIBLE) && !state::has(words, state::SHOWING),
        popup_trigger: atspi::popup_trigger(role_name),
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

/// Prefer AT-SPI when it answered, rather than merging windows captured at
/// different times. A hung app can still contribute its compositor windows.
fn merge_window_list(
    app: &AppInfo,
    snapshot: &[native::NativeWindow],
    atspi: BackendResult<Vec<(AtspiRef, Option<String>)>>,
) -> BackendResult<Vec<WindowInfo<AtspiRef>>> {
    let native = snapshot
        .iter()
        .filter(|window| window.pid == Some(app.pid) && !app.handle.ends_with(QUICK));
    let accessible = match atspi {
        Ok(rows) => rows,
        Err(error) if native.clone().next().is_none() => return Err(error),
        Err(_) => Vec::new(),
    };
    if accessible.is_empty() {
        Ok(native
            .map(|window| {
                let mut element = native::element(&window.id);
                element.epoch = u64::from(app.pid);
                WindowInfo {
                    element,
                    app: app.clone(),
                    title: window.title.clone(),
                }
            })
            .collect())
    } else {
        Ok(accessible
            .into_iter()
            .map(|(element, title)| WindowInfo {
                element,
                app: app.clone(),
                title: title.unwrap_or_default(),
            })
            .collect())
    }
}

impl Backend for LinuxBackend {
    type Element = AtspiRef;
    const BATCH: usize = 128;
    const WALK_BUDGET: Duration = Duration::from_secs(6);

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

    fn quick_apps(&self, _query: &str) -> Option<BackendResult<Vec<AppInfo>>> {
        let mut apps = self.atspi_apps();
        for app in apps.iter_mut().flatten() {
            app.handle.push_str(QUICK);
        }
        Some(apps)
    }

    fn watch_windows(&self) -> Option<Box<dyn crate::backend::WindowWatch>> {
        match session_kind() {
            SessionKind::Wayland => wayland::watch_windows(),
            SessionKind::X11 => x11::watch_windows(),
            SessionKind::Headless => None,
        }
    }

    fn windows(&self, app: &AppInfo) -> BackendResult<Vec<WindowInfo<AtspiRef>>> {
        let snapshot = Arc::clone(&self.native_windows.lock().unwrap());
        let atspi = if let Some(root) = parse_app_handle(&app.handle) {
            self.bus().and_then(|bus| {
                bus.top_levels(&root)
                    .map_err(|e| backend_error(&e, &format!("listing the windows of {}", app.name)))
            })
        } else {
            Ok(Vec::new())
        };
        merge_window_list(app, &snapshot, atspi)
    }

    fn windows_many(&self, apps: &[AppInfo]) -> Vec<BackendResult<Vec<WindowInfo<AtspiRef>>>> {
        if apps.len() <= 1 {
            return apps.iter().map(|app| self.windows(app)).collect();
        }
        let snapshot = Arc::clone(&self.native_windows.lock().unwrap());
        let roots: Vec<_> = apps
            .iter()
            .map(|app| parse_app_handle(&app.handle))
            .collect();
        if roots.iter().all(Option::is_none) {
            return apps
                .iter()
                .map(|app| merge_window_list(app, &snapshot, Ok(Vec::new())))
                .collect();
        }
        let rows = self.bus().map(|bus| bus.top_levels_many(&roots));
        match rows {
            Ok(rows) => apps
                .iter()
                .zip(rows)
                .map(|(app, row)| {
                    merge_window_list(
                        app,
                        &snapshot,
                        row.map_err(|e| {
                            backend_error(&e, &format!("listing the windows of {}", app.name))
                        }),
                    )
                })
                .collect(),
            Err(error) => apps
                .iter()
                .zip(roots)
                .map(|(app, root)| {
                    merge_window_list(
                        app,
                        &snapshot,
                        if root.is_some() {
                            Err(error.clone())
                        } else {
                            Ok(Vec::new())
                        },
                    )
                })
                .collect(),
        }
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

    fn read_many_before(
        &self,
        reads: &[(AtspiRef, ReadOpts)],
        deadline: Instant,
    ) -> Vec<BackendResult<NodeInfo>> {
        if reads.is_empty() || reads.iter().any(|(el, _)| native::window_id(el).is_some()) {
            return self.read_many(reads);
        }
        match self.bus() {
            Ok(bus) => bus.read_nodes_before(reads, deadline),
            Err(error) => vec![Err(error); reads.len()],
        }
    }

    fn children_many_before(
        &self,
        els: &[AtspiRef],
        limit: usize,
        deadline: Instant,
    ) -> Vec<BackendResult<Children<AtspiRef>>> {
        if els.is_empty() || els.iter().any(|el| native::window_id(el).is_some()) {
            return self.children_many(els, limit);
        }
        match self.bus() {
            Ok(bus) => bus.children_before(els, limit, deadline),
            Err(error) => vec![Err(error); els.len()],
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
                let want = wanted.trim().to_lowercase();
                let show_menu = |s: &str| matches!(s, "showmenu" | "show menu" | "show_menu");
                let select = || {
                    if bus.select_child(el)? {
                        Ok(())
                    } else {
                        Err(BackendError::unsupported(
                            "the parent refused to select this child",
                        ))
                    }
                };
                let atspi::Actions { localized, names } = match block_on(bus.actions_async(el)) {
                    Ok(actions) => actions,
                    Err(e) => {
                        let error = backend_error(&e, ctx);
                        return if want == "select" && error.kind == ErrorKind::Unsupported {
                            select()
                        } else {
                            Err(error)
                        };
                    }
                };
                let index = names
                    .iter()
                    .position(|n| *n == want)
                    .or_else(|| {
                        show_menu(&want)
                            .then(|| names.iter().position(|n| show_menu(n)))
                            .flatten()
                    })
                    .or_else(|| {
                        localized.iter().position(|(n, d, _)| {
                            n.to_lowercase() == want || d.to_lowercase() == want
                        })
                    });
                let index = match index {
                    Some(index) => index,
                    None if want == "select" => return select(),
                    None => {
                        return Err(BackendError::unsupported(format!(
                            "no action '{wanted}'; available: {}",
                            names.join(", ")
                        )))
                    }
                };
                if matches!(
                    names.get(index).map(String::as_str),
                    Some(
                        "press"
                            | "click"
                            | "open"
                            | "show menu"
                            | "showmenu"
                            | "show_menu"
                            | "toggle"
                            | "activate"
                            | "dodefault"
                    )
                ) {
                    bus.guard_popup_action(el)?;
                }
                index as i32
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

    fn perform_verified(
        &self,
        el: &AtspiRef,
        action: ActionKind<'_>,
        expects_menu: bool,
        info: &NodeInfo,
    ) -> BackendResult<()> {
        if !matches!(action, ActionKind::Press) || expects_menu {
            return self.perform_with_menu(el, action, expects_menu);
        }
        if native::window_id(el).is_some() {
            return Err(no_accessibility());
        }
        if self.bus()?.press_verified(el, info)? {
            Ok(())
        } else {
            Err(BackendError::unsupported(
                "the element refused its activation action",
            ))
        }
    }

    fn set_value(&self, el: &AtspiRef, value: &ValueArg) -> BackendResult<()> {
        if native::window_id(el).is_some() {
            return Err(no_accessibility());
        }
        self.bus()?.set_control_value(el, value)
    }

    fn write_secure(&self, el: &AtspiRef, write: SecureWrite<'_>) -> BackendResult<Option<usize>> {
        self.bus()?.write_secure(el, write)
    }

    fn secure_length(&self, el: &AtspiRef) -> Option<usize> {
        self.bus().ok()?.secure_length(el)
    }

    fn set_value_verified(
        &self,
        el: &AtspiRef,
        value: &ValueArg,
        info: &NodeInfo,
    ) -> BackendResult<()> {
        if native::window_id(el).is_some() {
            return Err(no_accessibility());
        }
        self.bus()?.set_control_value_verified(el, value, info)
    }

    fn press_choice(&self, el: &AtspiRef, path: &[String]) -> BackendResult<bool> {
        if native::window_id(el).is_some() {
            return Err(no_accessibility());
        }
        self.bus()?.press_choice(el, path)
    }

    fn activate_menu_item(&self, el: &AtspiRef) -> BackendResult<()> {
        self.bus()?.activate_menu_item(el)
    }

    fn insert_text(&self, el: &AtspiRef, text: &str, at: InsertAt) -> BackendResult<()> {
        if native::window_id(el).is_some() {
            return Err(no_accessibility());
        }
        self.bus()?.insert_at(el, text, at)
    }

    fn focused_text_length(&self, el: &AtspiRef) -> BackendResult<Option<usize>> {
        if native::window_id(el).is_some() {
            return Ok(None);
        }
        self.bus()?.focused_text_length(el)
    }

    fn text_unit(&self, el: &AtspiRef) -> TextUnit {
        if self.bus().is_ok_and(|bus| bus.qt_text(el)) {
            TextUnit::Utf16
        } else {
            TextUnit::Scalars
        }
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

    fn screen_element_at(
        &self,
        x: f64,
        y: f64,
    ) -> BackendResult<Option<ScreenHit<AtspiRef>>> {
        let owners = match session_kind() {
            SessionKind::Wayland => wayland::screen_window_owners(x, y)?,
            SessionKind::X11 => x11::screen_window_owner(x, y)?.into_iter().collect(),
            SessionKind::Headless => return Err(BackendError::unsupported(NO_DISPLAY)),
        };
        let [(pid, caption)] = owners.as_slice() else {
            return if owners.is_empty() {
                Ok(None)
            } else {
                Err(BackendError::unsupported("the compositor does not identify the topmost window at this point"))
            };
        };
        let context = "identifying the accessible window at the point";
        let bus = self.bus()?;
        let roots = bus.app_roots(|p| p == *pid).map_err(|e| backend_error(&e, context))?;
        let mut matching = None;
        let mut only = None;
        let mut count = 0;
        for (root, pid) in roots {
            let name = bus.name(&root).map_err(|e| backend_error(&e, context))?;
            let app = accessible_app(&root, pid, name.unwrap_or_default());
            if let Some(reason) = crate::safety::forbidden_reason(&app) {
                return Err(BackendError::new(ErrorKind::Permission, reason));
            }
            for (element, title) in bus.top_levels(&root).map_err(|e| backend_error(&e, context))? {
                count += 1;
                let window = WindowInfo { app: app.clone(), element, title: title.unwrap_or_default() };
                if window.title == *caption {
                    if matching.replace(window).is_some() {
                        return Ok(None);
                    }
                } else if count == 1 {
                    only = Some(window);
                }
            }
        }
        let Some(window) = matching.or_else(|| only.filter(|_| count == 1)) else {
            return Ok(None);
        };
        Ok(self.element_at(&window, x, y)?.map(|element| (window, element)))
    }

    fn secure_screen_element_at(&self, x: f64, y: f64) -> BackendResult<Option<AtspiRef>> {
        let owners: Vec<_> = match session_kind() {
            SessionKind::Wayland => wayland::screen_window_owners(x, y)?,
            SessionKind::X11 => x11::screen_window_owner(x, y)?.into_iter().collect(),
            SessionKind::Headless => return Ok(None),
        };
        if owners.is_empty() {
            return Ok(None);
        }
        let bus = self.bus()?;
        let roots = bus
            .app_roots(|pid| owners.iter().any(|owner| owner.0 == pid))
            .map_err(|e| backend_error(&e, "identifying accessible windows at the pointer"))?;
        for (root, pid) in roots {
            let name = bus
                .name(&root)
                .map_err(|e| backend_error(&e, "identifying the app at the pointer"))?;
            let app = accessible_app(&root, pid, name.unwrap_or_default());
            if let Some(reason) = crate::safety::forbidden_reason(&app) {
                return Err(BackendError::new(ErrorKind::Permission, reason));
            }
            let rows = bus
                .top_levels(&root)
                .map_err(|e| backend_error(&e, "listing windows at the pointer"))?;
            let single = rows.len() == 1;
            for (element, title) in rows {
                let title = title.unwrap_or_default();
                if !single
                    && !owners
                        .iter()
                        .any(|owner| owner.0 == app.pid && owner.1 == title)
                {
                    continue;
                }
                let window = WindowInfo {
                    element,
                    title,
                    app: app.clone(),
                };
                if let Some(hit) = self.element_at(&window, x, y)? {
                    let (role, _) = bus
                        .role_and_state(&hit)
                        .map_err(|e| backend_error(&e, "checking the element at the pointer"))?;
                    if role == "password text" {
                        return Ok(Some(hit));
                    }
                }
            }
        }
        Ok(None)
    }

    fn focused_element(&self, window: &WindowInfo<AtspiRef>) -> BackendResult<Option<AtspiRef>> {
        if native::window_id(&window.element).is_some() {
            return Err(no_accessibility());
        }
        self.bus()?.focused_below(&window.element)
    }

    fn no_keyboard_accessibility(&self, window: &WindowInfo<AtspiRef>) -> bool {
        native::window_id(&window.element).is_some()
    }

    fn keyboard_window(&self) -> BackendResult<Option<WindowInfo<AtspiRef>>> {
        let native = match native_windows() {
            Err(_) if session_kind() == SessionKind::Wayland && wayland::ax_only_focus() => {
                return wayland::ax_keyboard_window(self.bus()?.as_ref());
            }
            result => result?,
        };
        let mut focused = native.iter().filter(|win| win.focused && !win.minimized);
        let Some(window) = focused.next().filter(|_| focused.next().is_none()) else {
            return Ok(None);
        };
        let Some(pid) = window.pid.filter(|pid| *pid != 0) else {
            return Ok(None);
        };

        let mut app = native_app(window, pid);
        if let Some(reason) = crate::safety::forbidden_reason(&app) {
            return Err(BackendError::new(ErrorKind::Permission, reason));
        }

        let context = "identifying the active window in AT-SPI";
        let bus = self.bus()?;
        let roots = bus
            .app_roots(|owner| owner == pid)
            .map_err(|e| backend_error(&e, context))?;
        if roots.is_empty() {
            let mut element = native::element(&window.id);
            element.epoch = u64::from(pid);
            return Ok(Some(WindowInfo {
                element,
                app,
                title: window.title.clone(),
            }));
        }

        if native
            .iter()
            .any(|win| win.id != window.id && win.pid == Some(pid) && win.title == window.title)
        {
            return Ok(None);
        }

        let mut chosen = None;
        let mut only = None;
        let mut count = 0;
        for (root, _) in roots {
            let rows = bus
                .top_levels(&root)
                .map_err(|e| backend_error(&e, context))?;
            for (element, title) in rows {
                count += 1;
                if title.as_deref().unwrap_or_default() == window.title {
                    if chosen.is_some() {
                        return Ok(None);
                    }
                    chosen = Some((root.clone(), element, title));
                } else if count == 1 {
                    only = Some((root.clone(), element, title));
                }
            }
        }
        if chosen.is_none()
            && count == 1
            && native.iter().filter(|win| win.pid == Some(pid)).count() == 1
        {
            chosen = only;
        }
        let Some((root, element, title)) = chosen else {
            return Ok(None);
        };
        if let Some(name) = bus.name(&root).map_err(|e| backend_error(&e, context))? {
            app.aliases.push(name);
        }
        app.handle = app_handle(&root);
        if let Some(reason) = crate::safety::forbidden_reason(&app) {
            return Err(BackendError::new(ErrorKind::Permission, reason));
        }
        Ok(Some(WindowInfo {
            element,
            app,
            title: title.unwrap_or_default(),
        }))
    }

    fn menu_bar(&self, window: &WindowInfo<AtspiRef>) -> BackendResult<Option<AtspiRef>> {
        if native::window_id(&window.element).is_some() {
            return Ok(None);
        }
        self.bus()?.menu_bar(&window.element)
    }

    fn exported_menu(
        &self,
        window: &WindowInfo<AtspiRef>,
        path: &[String],
        invoke: bool,
    ) -> BackendResult<Option<Vec<crate::backend::MenuCommand>>> {
        exported_menu::access(self.bus().ok().as_deref(), window, path, invoke)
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

    fn capture_stream<'a>(
        &'a self,
        request: CaptureRequest<'a, AtspiRef>,
        cancelled: &'a dyn Fn() -> bool,
    ) -> BackendResult<crate::backend::CaptureStream<'a>> {
        stream::open(self, request, cancelled)
    }

    fn frames_support(&self) -> Result<(), String> {
        stream::support()
    }

    fn audio_support(&self) -> BackendResult<()> {
        audio::support()
    }

    fn record_audio(
        &self,
        frames: u32,
        output: &mut dyn std::io::Write,
        cancelled: &dyn Fn() -> bool,
    ) -> BackendResult<()> {
        audio::record(frames, output, cancelled)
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

    fn bring_here(&self, window: &WindowInfo<AtspiRef>) -> BackendResult<()> {
        match session_kind() {
            SessionKind::Wayland => wayland::bring_here(window),
            SessionKind::X11 => x11::bring_here(self.bus()?.as_ref(), window),
            SessionKind::Headless => Err(BackendError::unsupported(NO_DISPLAY)),
        }
    }

    fn installed_apps(&self) -> BackendResult<Vec<InstalledApp>> {
        desktop_apps::installed_apps(&self.apps().unwrap_or_default())
    }

    fn open(&self, request: &OpenRequest) -> BackendResult<Opened> {
        desktop_apps::open(request)
    }

    fn prepare_paste(&self, text: Option<&str>, html: Option<&str>) -> BackendResult<Box<dyn crate::backend::PasteClipboard>> {
        clipboard::prepare(text, html)
    }

    fn clipboard_read(&self) -> BackendResult<Option<String>> {
        clipboard::read(false)
    }

    fn clipboard_write(&self, text: &str) -> BackendResult<()> {
        clipboard::write(text, None)
    }

    fn clipboard_read_html(&self) -> BackendResult<Option<String>> {
        clipboard::read(true)
    }

    fn clipboard_write_rich(&self, text: &str, html: &str) -> BackendResult<()> {
        clipboard::write(text, Some(html))
    }

    fn operation_power_hold(&self) -> Option<Box<dyn Send>> {
        Some(desktop_apps::hold_idle())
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
            background: background::support(kind, || self.bus()),
            clipboard: clipboard::support(),
            user_input_watch: match kind {
                SessionKind::X11 => x11::input_watch_support(),
                SessionKind::Wayland => wayland::input_watch_support(),
                SessionKind::Headless => Err(NO_DISPLAY.to_string()),
            },
            screen_locked: desktop_apps::screen_locked(),
            secure_input: None,
        }
    }

    fn bulk_tree_before(
        &self,
        root: &AtspiRef,
        max_depth: usize,
        max_nodes: usize,
        opts: ReadOpts,
        deadline: Instant,
    ) -> Option<Tree<AtspiRef>> {
        if native::window_id(root).is_some() {
            return None;
        }
        self.bus()
            .ok()?
            .bulk_tree(root, max_depth, max_nodes, opts, deadline)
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

    fn event_cursor(&self, window: &AtspiRef) -> Option<u64> {
        self.bus().ok()?.event_cursor(window)
    }

    fn wait_for_event(&self, window: &AtspiRef, cursor: u64, limit: std::time::Duration) -> bool {
        self.bus()
            .is_ok_and(|bus| bus.wait_for_event(window, cursor, limit))
    }

    fn input_guard(&self, app: Option<&AppInfo>) -> Box<dyn InputGuard> {
        match session_kind() {
            SessionKind::Wayland => Box::new(self.wayland_activity.clone()),
            SessionKind::X11 => x11::input_guard(app),
            SessionKind::Headless => Box::new(NoGuard),
        }
    }

    fn read_input_guard(&self, app: Option<&AppInfo>) -> Box<dyn InputGuard> {
        match session_kind() {
            SessionKind::X11 => x11::read_input_guard(app),
            SessionKind::Wayland | SessionKind::Headless => Box::new(NoGuard),
        }
    }

    fn control_guard(&self) -> Result<Box<dyn InputGuard>, TakeoverError> {
        match session_kind() {
            SessionKind::Wayland => wayland::control_guard(&self.wayland_activity),
            SessionKind::Headless => Err(TakeoverError::unavailable(NO_DISPLAY)),
            SessionKind::X11 => {
                let guard = x11::control_guard();
                if !guard.can_watch_held() {
                    return Err(TakeoverError::unavailable("cannot monitor physical Escape on this X11 desktop"));
                }
                Ok(guard)
            }
        }
    }

    fn idle_check(&self, quiet: Duration) -> Result<crate::backend::IdleCheck, String> {
        match session_kind() {
            SessionKind::X11 => x11::idle_check(quiet),
            SessionKind::Wayland => wayland::idle_check(quiet),
            _ => Err(NO_DISPLAY.into()),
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

    fn background_target(
        &self,
        _window: &WindowInfo<AtspiRef>,
        element: Option<&AtspiRef>,
    ) -> Result<bool, TakeoverError> {
        *self.background_target.lock().unwrap() = element.cloned();
        Ok(true)
    }

    fn begin_background(
        &self,
        window: &WindowInfo<AtspiRef>,
    ) -> Result<Box<dyn InputSession>, TakeoverError> {
        background::begin(window, || self.bus(), Arc::clone(&self.background_target))
    }

    fn click_point(
        &self,
        window: &WindowInfo<AtspiRef>,
        el: &AtspiRef,
    ) -> BackendResult<Option<(f64, f64)>> {
        if native::window_id(el).is_some() {
            return Ok(self
                .frame(window, el)?
                .filter(Rect::is_usable)
                .map(|r| r.center()));
        }
        let bus = self.bus()?;
        let (_, words) = bus.enabled(el)?;
        bus.guard_popup_action(el)?;
        if !bus.contains_element(&window.element, el) {
            return Err(BackendError::stale(
                "the element no longer belongs to this window",
            ));
        }
        let origin = match session_kind() {
            SessionKind::Wayland => Some(wayland::window_atspi_origin(window)?),
            SessionKind::X11 => None,
            SessionKind::Headless => return Err(BackendError::unsupported(NO_DISPLAY)),
        };
        let extents = |target| {
            let result = if origin.is_some() {
                bus.window_extents(target)
            } else {
                bus.extents(target)
            };
            result.ok().and_then(|(x, y, w, h)| {
                (x != i32::MIN && y != i32::MIN && w > 0 && h > 0)
                    .then(|| Rect::new(x.into(), y.into(), w.into(), h.into()))
            })
        };
        let (ox, oy) = origin.unwrap_or_default();
        let coord = u32::from(origin.is_some());
        let displays = self.displays()?;
        let viewports = bus.viewports(&window.element, el);
        let reachable = || -> BackendResult<Option<(f64, f64)>> {
            let (Some(area), Some(root)) = (extents(el), extents(&window.element)) else {
                return Ok(None);
            };
            let intersect = |a: Rect, b: Rect| {
                let (x, y) = (a.x.max(b.x), a.y.max(b.y));
                Rect::new(
                    x,
                    y,
                    (a.x + a.width).min(b.x + b.width) - x,
                    (a.y + a.height).min(b.y + b.height) - y,
                )
            };
            let area = viewports
                .iter()
                .filter_map(extents)
                .fold(intersect(area, root), intersect);
            for display in &displays {
                let bounds = display.bounds;
                let visible = intersect(
                    area,
                    Rect::new(bounds.x - ox, bounds.y - oy, bounds.width, bounds.height),
                );
                if !visible.is_usable() {
                    continue;
                }
                let points = [
                    (0.5, 0.5),
                    (0.15, 0.5),
                    (0.85, 0.5),
                    (0.5, 0.15),
                    (0.5, 0.85),
                    (0.15, 0.15),
                    (0.85, 0.15),
                    (0.15, 0.85),
                    (0.85, 0.85),
                ];
                for (fx, fy) in points {
                    let x = (visible.x + fx * visible.width).floor();
                    let y = (visible.y + fy * visible.height).floor();
                    if bus
                        .hit_test(&window.element, x as i32, y as i32, coord)?
                        .is_some_and(|hit| bus.contains_element(el, &hit))
                    {
                        return Ok(Some((x + ox, y + oy)));
                    }
                }
            }
            Ok(None)
        };
        let showing = state::has(&words, state::SHOWING);
        if showing {
            if let Some(point) = reachable()? {
                return Ok(Some(point));
            }
        }
        // A toolkit may report SHOWING for an offscreen item, but a covering
        // sibling is not a reason to scroll. Require an offscreen hint.
        let offscreen = !showing
            || extents(el).is_none_or(|area| {
                let (x, y) = area.center();
                extents(&window.element).is_none_or(|root| !root.contains(x, y))
                    || viewports
                        .iter()
                        .filter_map(extents)
                        .any(|clip| !clip.contains(x, y))
            });
        if !offscreen {
            return Ok(None);
        }
        if !bus.scroll_to(el).map_err(|e| {
            BackendError::new(
                e.kind,
                format!(
                    "{}; nothing was clicked, but the view may have moved",
                    e.message,
                ),
            )
        })? {
            return Err(BackendError::failed(
                "the toolkit did not scroll the control into view; nothing was clicked",
            ));
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(250);
        loop {
            if let Some(point) = reachable()? {
                return Ok(Some(point));
            }
            if std::time::Instant::now() >= deadline {
                return Err(BackendError::failed(
                    "the view may have scrolled, but no point hit the same control; inspect it again before clicking",
                ));
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn begin_takeover(
        &self,
        target: SessionTarget<'_, AtspiRef>,
    ) -> Result<Box<dyn InputSession>, TakeoverError> {
        self.takeover_support()?;
        let bus = self.bus().map_err(|e| TakeoverError::failed(e.message))?;
        match session_kind() {
            SessionKind::Wayland => wayland::begin(bus, target, self.wayland_activity.clone(), false),
            _ => Ok(Box::new(x11::begin(bus, target)?)),
        }
    }

    fn begin_gesture(&self, window: &WindowInfo<AtspiRef>) -> Result<Box<dyn InputSession>, TakeoverError> {
        if session_kind() != SessionKind::Wayland {
            return self.begin_takeover(SessionTarget::Window(window));
        }
        self.takeover_support()?;
        let bus = self.bus().map_err(|e| TakeoverError::failed(e.message))?;
        wayland::begin(bus, SessionTarget::Window(window), self.wayland_activity.clone(), true)
    }
}
