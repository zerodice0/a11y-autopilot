//! macOS backend: Accessibility (AX) API.
//!
//! Every operation is an AX call (attribute read or write, action). Those
//! never post keyboard or mouse events, so the target app never needs to be in
//! front and the user's focus is left alone. The one exception is a takeover
//! (`takeover.rs`), which a plan asks for explicitly: it posts real input, with
//! a banner on screen for as long as it lasts.

mod action_safety;
mod apps;
mod audio;
mod ax;
mod background;
pub mod banner;
mod capture;
mod clipboard;
pub use clipboard::run_clipboard_provider;
mod input;
mod launch;
mod power;
#[doc(hidden)]
pub mod release_guard;
mod remote_screen;
mod spaces;
mod stream;
mod synth;
pub(crate) use synth::default_drag_duration as cursor_drag_duration;
mod takeover;
mod value;
mod wake;

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use core_foundation::array::CFArray;
use core_foundation::base::{CFType, TCFType};
use core_foundation::string::CFString;

use ax::{backend_error, events, scalar, text, AxElement, Scalar};

use crate::backend::{
    ActionKind, AppInfo, Backend, BackendError, BackendResult, Capabilities, Capture,
    CaptureRequest, Check, Children, DisplayInfo, ErrorKind, InputGuard, InputSession, InsertAt,
    InstalledApp, NodeInfo, OpenRequest, Opened, ReadOpts, Rect, ScreenHit, SecureWrite, SessionTarget, States,
    TakeoverError, TextUnit, ValueArg, ValueRead, WindowInfo, WindowState,
};
use crate::roles::{normalize_ax_role, role_carries_value, role_is_checkable};

/// Longest a single AX call may block on an unresponsive app.
const AX_TIMEOUT_SECONDS: f32 = 3.0;
/// Most windows listed per app.
const MAX_WINDOWS_PER_APP: usize = 256;

/// Attributes read for every element in one round trip. The value is read
/// separately, after the subrole shows the element is not a secure field.
const IDENTITY_ATTRIBUTES: [&str; 7] = [
    "AXRole",
    "AXSubrole",
    "AXTitle",
    "AXDescription",
    "AXEnabled",
    "AXFocused",
    "AXSelected",
];

thread_local! {
    static IDENTITY_KEYS: CFArray<CFString> = ax::attribute_keys(&IDENTITY_ATTRIBUTES);
}

/// A privacy permission that macOS grants to the app that launched this process.
pub struct Permission {
    /// Its name under System Settings > Privacy & Security.
    pub name: &'static str,
    /// What stops working without it.
    pub needed_for: &'static str,
    pub granted: bool,
}

/// The permissions this process inherited from the app that launched it. Only
/// checks them; no permission prompt is shown.
pub fn permissions() -> [Permission; 3] {
    [
        Permission {
            name: "Accessibility",
            needed_for: "finding windows and observing or operating controls",
            granted: ax::is_process_trusted(),
        },
        Permission {
            name: "Screen & System Audio Recording",
            needed_for: "screenshots, including those attached to desktop_observe",
            granted: capture::screen_recording_granted(),
        },
        Permission {
            name: "Input Monitoring",
            needed_for: "noticing keys and clicks of the user while a plan runs (without it plans run unguarded and report a warning)",
            granted: input::input_monitoring_granted(),
        },
    ]
}

pub struct MacBackend;

impl MacBackend {
    pub fn new() -> Self {
        // Applies to every AX call of this process; the default is much longer.
        AxElement::system_wide().set_timeout(AX_TIMEOUT_SECONDS);
        MacBackend
    }
}

fn action_name<'a>(action: ActionKind<'_>, available: &'a [String]) -> BackendResult<&'a str> {
    match action {
        ActionKind::Press => {
            // Some elements accept an unlisted AXPress but do nothing.
            if !available.iter().any(|name| name == "AXPress") {
                return Err(BackendError::unsupported(format!(
                    "AXPress is not supported by this element; available: {}",
                    display_actions(available)
                )));
            }
            Ok("AXPress")
        }
        ActionKind::Named(wanted) => {
            let wanted = wanted.trim();
            let normalized = display_action(wanted);
            available
                .iter()
                .find(|name| {
                    name.eq_ignore_ascii_case(wanted) || display_action(name) == normalized
                })
                .map(String::as_str)
                .ok_or_else(|| {
                    BackendError::unsupported(format!(
                        "no action '{wanted}'; available: {}",
                        display_actions(available)
                    ))
                })
        }
    }
}

fn perform_action(el: &AxElement, name: &str) -> BackendResult<()> {
    el.perform(name).map_err(|code| {
        let mut e = backend_error(code, &format!("performing {name}"));
        if e.kind == ErrorKind::Unsupported {
            if let Ok(available) = el.action_names() {
                e.message = format!(
                    "{name} is not supported by this element; available: {}",
                    display_actions(&available)
                );
            }
        }
        e
    })
}

fn display_actions(actions: &[String]) -> String {
    if actions.is_empty() {
        "none".to_owned()
    } else {
        actions
            .iter()
            .map(|name| display_action(name))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl Default for MacBackend {
    fn default() -> Self {
        Self::new()
    }
}

fn require_trust() -> BackendResult<()> {
    if ax::is_process_trusted() {
        Ok(())
    } else {
        Err(backend_error(ax::AX_ERROR_API_DISABLED, "accessibility"))
    }
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.filter(|s| !s.trim().is_empty())
}

fn flag(v: &Option<CFType>) -> Option<bool> {
    match v.as_ref().and_then(scalar) {
        Some(Scalar::Bool(b)) => Some(b),
        Some(Scalar::Number(n)) => Some(n != 0.0),
        _ => None,
    }
}

/// `AXPress` -> `press`; custom actions (`Name:Move left\nTarget:...`) -> `move left`.
fn display_action(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("Name:") {
        return rest.lines().next().unwrap_or("").trim().to_lowercase();
    }
    raw.strip_prefix("AX").unwrap_or(raw).to_lowercase()
}

fn control_with_linked_title(role: &str) -> bool {
    matches!(
        role,
        "button"
            | "checkbox"
            | "radiobutton"
            | "switch"
            | "togglebutton"
            | "textfield"
            | "textarea"
            | "securetextfield"
            | "combobox"
            | "popupbutton"
            | "menubutton"
            | "slider"
            | "scrollbar"
            | "incrementor"
            | "stepper"
            | "tab"
            | "colorwell"
    )
}

/// AppKit gives the buttons of a window's title bar no title or description.
fn title_button_name(subrole: &str) -> Option<&'static str> {
    Some(match subrole {
        "AXCloseButton" => "close",
        "AXMinimizeButton" => "minimize",
        "AXZoomButton" => "zoom",
        "AXFullScreenButton" => "full screen",
        _ => return None,
    })
}

fn linked_title(el: &AxElement) -> Option<String> {
    let label = el.element_attribute("AXTitleUIElement").ok()??;
    if label.pid() != el.pid() {
        return None;
    }
    let attrs = label
        .attributes(&["AXRole", "AXSubrole", "AXTitle", "AXDescription"])
        .ok()?;
    if text(&attrs[1]).as_deref() == Some("AXSecureTextField") {
        return None;
    }
    non_empty(text(&attrs[2]))
        .or_else(|| non_empty(text(&attrs[3])))
        .or_else(|| {
            // AppKit can expose a static label through the title link as AXUnknown.
            matches!(
                text(&attrs[0]).as_deref(),
                Some("AXStaticText" | "AXHeading" | "AXUnknown")
            )
            .then(|| non_empty(text(&label.attribute("AXValue").ok().flatten())))
            .flatten()
        })
}

fn require_nonsecure(el: &AxElement) -> BackendResult<()> {
    let attrs = el
        .attributes(&["AXRole", "AXSubrole"])
        .map_err(|e| backend_error(e, "checking whether the field is secure"))?;
    verified_nonsecure_role(el, &attrs[0], &attrs[1]).map(|_| ())
}

fn verified_nonsecure_role(
    el: &AxElement,
    role: &Option<CFType>,
    subrole: &Option<CFType>,
) -> BackendResult<String> {
    let role = if let Some(role) = text(role) {
        role
    } else {
        let value = el
            .attribute("AXRole")
            .map_err(|e| backend_error(e, "checking whether the field is secure"))?;
        text(&value)
            .ok_or_else(|| BackendError::unsupported("the element's role cannot be verified"))?
    };
    if role == "AXSecureTextField" || text(subrole).as_deref() == Some("AXSecureTextField") {
        return Err(BackendError::unsupported(
            "secure text fields cannot be read or written",
        ));
    }
    Ok(role)
}

fn utf16_range(text: &str, range: Range<usize>) -> Option<(isize, isize)> {
    let length = text.get(range.clone())?.encode_utf16().count();
    let start = text[..range.start].encode_utf16().count();
    Some((isize::try_from(start).ok()?, isize::try_from(length).ok()?))
}

fn set_range(el: &AxElement, start: isize, length: isize) -> BackendResult<()> {
    let value = ax::range_value(start, length)
        .ok_or_else(|| BackendError::failed("cannot create a text selection range"))?;
    el.set_attribute("AXSelectedTextRange", &value)
        .map_err(|e| backend_error(e, "selecting the text range"))
}

fn application(app: &AppInfo) -> AxElement {
    let element = AxElement::application(app.pid);
    element.set_timeout(AX_TIMEOUT_SECONDS);
    element
}

fn same_window(a: &AxElement, b: &AxElement) -> bool {
    a == b
        || (a.pid() == b.pid()
            && a.window_number()
                .is_some_and(|id| b.window_number() == Some(id)))
}

/// AX is a different hit test from mouse delivery: a click-through NSPanel can
/// still be returned by the system-wide AX query. Skip only our own panels,
/// then ask the app receiving input, not another global AX query.
fn screen_ax_hit(x: f64, y: f64, timeout: f32) -> BackendResult<Option<AxElement>> {
    let system = AxElement::system_wide();
    system.set_timeout(timeout);
    let hit = system.element_at(x, y);
    let owned = |pid: u32| crate::overlay::owns_surface(pid as i32);
    let obscured = match hit.as_ref().ok().and_then(|el| el.as_ref()).and_then(AxElement::pid) {
        Some(pid) => owned(pid),
        None => crate::overlay::has_surfaces() && background::onscreen_windows().is_none_or(|windows| {
            windows.iter().any(|w| owned(w.pid) && w.rect.contains(x, y))
        }),
    };
    if !obscured {
        return hit.map_err(|e| backend_error(e, "finding an element at the point"));
    }
    let unverified = || BackendError::failed("cannot verify the element under the annotation panel");
    let (number, pid) = background::pointer_window_at(synth::CgPoint { x, y })
        .map_err(|e| BackendError::failed(e.message))?
        .ok_or_else(unverified)?;
    let app = apps::app_info(pid, String::new()).ok_or_else(unverified)?;
    if let Some(reason) = crate::safety::forbidden_reason(&app) {
        return Err(BackendError::new(ErrorKind::Permission, reason));
    }
    let ax = application(&app);
    ax.set_timeout(timeout);
    let hit = ax.element_at(x, y)
        .map_err(|e| backend_error(e, "finding the element under the annotation panel"))?
        .filter(|el| el.pid() == Some(pid))
        .ok_or_else(unverified)?;
    let window_id = hit.element_attribute("AXWindow").ok().flatten()
        .as_ref().and_then(AxElement::window_number)
        .or_else(|| hit.window_number());
    if window_id != Some(number) {
        return Err(unverified());
    }
    Ok(Some(hit))
}

fn contains_element(window: &WindowInfo<AxElement>, el: &AxElement) -> bool {
    if el.pid() != Some(window.app.pid) {
        return false;
    }
    if let Ok(Some(owner)) = el.element_attribute("AXWindow") {
        if same_window(&owner, &window.element) {
            return true;
        }
    }
    let mut current = Some(el.clone());
    for _ in 0..64 {
        let Some(node) = current else { break };
        if node == window.element {
            return true;
        }
        current = node.element_attribute("AXParent").ok().flatten();
    }
    false
}

fn new_frame(el: &AxElement, seen: &mut Vec<(f64, f64, f64, f64)>) -> bool {
    match el.frame() {
        Ok(Some(frame)) if seen.contains(&frame) => false,
        Ok(Some(frame)) => {
            seen.push(frame);
            true
        }
        _ => true,
    }
}

fn forbidden_process(pid: u32) -> bool {
    apps::app_info(pid, String::new())
        .is_some_and(|app| crate::safety::forbidden_reason(&app).is_some())
}

/// Removes the elements that belong to apps the safety policy forbids. The menu
/// bar's windows contain the menus and status items of every running app.
fn drop_forbidden(parent: Option<u32>, children: &mut Vec<AxElement>) {
    let mut known = Vec::new();
    children.retain(|child| {
        let Some(pid) = child.pid().filter(|pid| Some(*pid) != parent) else {
            return true;
        };
        match known.iter().find(|(known, _)| *known == pid) {
            Some((_, forbidden)) => !forbidden,
            None => {
                let forbidden = forbidden_process(pid);
                known.push((pid, forbidden));
                !forbidden
            }
        }
    });
}

/// The element, unless it is outside the window or belongs to a forbidden app.
fn allowed_element(
    window: &WindowInfo<AxElement>,
    el: Option<AxElement>,
) -> BackendResult<Option<AxElement>> {
    let Some(el) = el.filter(|el| contains_element(window, el)) else {
        return Ok(None);
    };
    match el.pid() {
        Some(pid) if pid != window.app.pid && forbidden_process(pid) => Err(BackendError::new(
            ErrorKind::Permission,
            crate::safety::FORBIDDEN_REASON,
        )),
        _ => Ok(Some(el)),
    }
}

fn checked_window_element(
    window: &WindowInfo<AxElement>,
    element: Option<AxElement>,
) -> BackendResult<Option<AxElement>> {
    let present = element.is_some();
    match allowed_element(window, element)? {
        None if present => Err(BackendError::failed(
            "cannot verify the element belongs to the target window",
        )),
        hit => Ok(hit),
    }
}

fn open_menu(el: &AxElement) -> bool {
    matches!(el.frame(), Ok(Some((_, _, width, height))) if width > 0.0 && height > 0.0)
}

fn tracked_menus(pid: u32) -> Vec<AxElement> {
    let Some(windows) = background::onscreen_windows() else {
        return Vec::new();
    };
    let mut system = None;
    let mut menus = Vec::new();
    // AppKit's tracking loop can expose a context menu at its onscreen
    // location without linking it to the application or window AX tree.
    for window in windows
        .into_iter()
        .filter(|window| {
            window.pid == pid && window.layer == objc2_app_kit::NSPopUpMenuWindowLevel as i32
        })
        .take(8)
    {
        let rect = window.rect;
        let mut item = system
            .get_or_insert_with(AxElement::system_wide)
            .element_at(rect.x + rect.width / 2.0, rect.y + rect.height / 2.0)
            .ok()
            .flatten();
        for _ in 0..8 {
            let Some(el) = item.filter(|el| el.pid() == Some(pid)) else {
                break;
            };
            let role = text(&el.attribute("AXRole").ok().flatten());
            if role.as_deref() == Some("AXMenu") {
                if open_menu(&el) && !menus.contains(&el) {
                    menus.push(el);
                }
                break;
            }
            item = el.element_attribute("AXParent").ok().flatten();
        }
    }
    menus
}

fn woken_content_ready(window: AxElement, wait_for_web_area: bool, deadline: Instant) -> bool {
    let mut queue = VecDeque::from([(window, 0)]);
    for _ in 0..64 {
        if Instant::now() >= deadline {
            break;
        }
        let Some((el, depth)) = queue.pop_front() else {
            break;
        };
        let role = text(&el.attribute("AXRole").ok().flatten());
        if role.as_deref() == Some("AXWebArea") || (!wait_for_web_area && depth > 0) {
            if el.element_list("AXChildren", 0).is_ok_and(|(_, n)| n > 0) {
                return true;
            }
        } else if depth < 8
            && !matches!(
                role.as_deref(),
                Some("AXToolbar" | "AXButton" | "AXMenuBar" | "AXScrollBar")
            )
        {
            if let Ok((children, _)) = el.element_list("AXChildren", 16) {
                queue.extend(children.into_iter().map(|child| (child, depth + 1)));
            }
        }
    }
    false
}

/// Use a bounded number of AX clients and preserve caller order. AX replies
/// can overlap even when one application's handler runs on its main thread.
fn ordered_queries<I: Sync, O: Send>(
    input: &[I],
    workers: usize,
    query: impl Fn(&I) -> O + Sync,
) -> Vec<O> {
    let workers = workers.min(input.len());
    if workers < 2 {
        return input.iter().map(query).collect();
    }
    let next = AtomicUsize::new(0);
    // Use dynamically claimed indices: one app can be much slower than its
    // neighbors. Keep the index with its result, not an AX result lock.
    let work = || {
        let mut done = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = input.get(i) else {
                return done;
            };
            done.push((i, query(item)));
        }
    };
    let mut results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (1..workers).map(|_| scope.spawn(work)).collect();
        let mut results = work();
        for handle in handles {
            results.extend(handle.join().expect("AX query panicked"));
        }
        results
    });
    results.sort_unstable_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, item)| item).collect()
}

impl Backend for MacBackend {
    type Element = AxElement;

    const BATCH: usize = 64;

    fn read_many(&self, reads: &[(AxElement, ReadOpts)]) -> Vec<BackendResult<NodeInfo>> {
        ordered_queries(reads, reads.len() / 12, |(el, opts)| self.read(el, *opts))
    }

    fn children_many(
        &self,
        elements: &[AxElement],
        limit: usize,
    ) -> Vec<BackendResult<Children<AxElement>>> {
        ordered_queries(elements, elements.len() / 12, |el| self.children(el, limit))
    }

    fn apps(&self) -> BackendResult<Vec<AppInfo>> {
        require_trust()?;
        Ok(apps::running_apps())
    }

    fn quick_apps(&self, query: &str) -> Option<BackendResult<Vec<AppInfo>>> {
        if !query.contains('.') {
            return None;
        }
        if let Err(error) = require_trust() {
            return Some(Err(error));
        }
        // Keep the global stacking order if more than one instance matches.
        let apps = apps::apps_with_bundle_id(query);
        (apps.len() == 1).then_some(Ok(apps))
    }

    fn prepare_app(&self, app: &AppInfo) {
        if !ax::is_process_trusted()
            || crate::safety::forbidden_reason(app).is_some()
            || !wake::wake_app(app.pid)
        {
            return;
        }
        let application = application(app);
        application.set_timeout(0.15);
        let wait_for_web_area = wake::waits_for_web_area(app.pid);
        // Chromium and Electron debounce their first accessibility enable by 2 seconds.
        let deadline = Instant::now() + Duration::from_millis(2500);
        while Instant::now() < deadline
            && !application
                .element_list("AXWindows", 8)
                .is_ok_and(|(windows, _)| {
                    windows
                        .into_iter()
                        .any(|window| woken_content_ready(window, wait_for_web_area, deadline))
                })
        {
            std::thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(60)),
            );
        }
        application.set_timeout(AX_TIMEOUT_SECONDS);
    }

    /// Every answer is a message to another process. Use a wider but bounded
    /// scan so slow apps don't hold up unrelated window queries.
    fn windows_many(&self, apps: &[AppInfo]) -> Vec<BackendResult<Vec<WindowInfo<AxElement>>>> {
        ordered_queries(apps, 16, |app| self.windows(app))
    }

    fn windows(&self, app: &AppInfo) -> BackendResult<Vec<WindowInfo<AxElement>>> {
        require_trust()?;
        let application = application(app);
        let (mut windows, _) = application
            .element_list("AXWindows", MAX_WINDOWS_PER_APP)
            .map_err(|e| backend_error(e, &format!("listing the windows of {}", app.name)))?;
        if windows.is_empty() {
            // Some agent apps publish their dialog as their focused window or as
            // a direct child, but leave AXWindows empty.
            if let Some(focused) = application
                .element_attribute("AXFocusedWindow")
                .ok()
                .flatten()
            {
                windows.push(focused);
            } else if let Ok((children, _)) =
                application.element_list("AXChildren", MAX_WINDOWS_PER_APP)
            {
                windows.extend(children.into_iter().filter(|child| {
                    matches!(
                        text(&child.attribute("AXRole").ok().flatten()).as_deref(),
                        Some("AXWindow" | "AXDialog" | "AXSheet")
                    )
                }));
            }
        }
        // The menu bar has a window with the same content for every Space.
        let menu_bar = app.bundle_id.as_deref() == Some("com.apple.MenuBarAgent");
        let mut frames = Vec::new();
        Ok(windows
            .into_iter()
            .filter(|element| element.pid() == Some(app.pid))
            .filter(|element| !menu_bar || new_frame(element, &mut frames))
            .map(|element| {
                let title = text(&element.attribute("AXTitle").ok().flatten()).unwrap_or_default();
                WindowInfo {
                    element,
                    app: app.clone(),
                    title,
                }
            })
            .collect())
    }

    fn read(&self, el: &AxElement, opts: ReadOpts) -> BackendResult<NodeInfo> {
        let v = IDENTITY_KEYS
            .with(|keys| el.attributes_prepared(keys))
            .map_err(|e| backend_error(e, "reading an element"))?;
        let raw_role = match text(&v[0]) {
            Some(role) => role,
            None => text(
                &el.attribute("AXRole")
                    .map_err(|e| backend_error(e, "reading the element's role"))?,
            )
            .unwrap_or_default(),
        };
        let subrole = text(&v[1]);
        let role = normalize_ax_role(&raw_role, subrole.as_deref());
        let secure = role == "securetextfield";
        let name = non_empty(text(&v[2]))
            .or_else(|| non_empty(text(&v[3])))
            .or_else(|| {
                control_with_linked_title(&role)
                    .then(|| linked_title(el))
                    .flatten()
            })
            .or_else(|| {
                subrole
                    .as_deref()
                    .and_then(title_button_name)
                    .map(str::to_owned)
            });
        let mut states = States {
            checked: None,
            selected: flag(&v[6]).unwrap_or(false),
            disabled: flag(&v[4]) == Some(false),
            focused: flag(&v[5]).unwrap_or(false),
        };

        // The value is only read once the element is known not to be secure.
        let checkable = role_is_checkable(&role);
        let wants_text = match opts.value {
            ValueRead::Skip => false,
            ValueRead::IfLikely => role_carries_value(&role),
            ValueRead::Always => true,
        };
        let mut value = None;
        if !secure && (wants_text || (opts.checked && checkable)) {
            if let Some(cf) = el
                .attribute("AXValue")
                .map_err(|e| backend_error(e, "reading a value"))?
            {
                match scalar(&cf) {
                    Some(Scalar::Number(n)) if checkable => {
                        states.checked = Some(match n as i64 {
                            0 => Check::Off,
                            1 => Check::On,
                            _ => Check::Mixed,
                        });
                    }
                    Some(Scalar::Bool(b)) if checkable => {
                        states.checked = Some(if b { Check::On } else { Check::Off });
                    }
                    Some(Scalar::Text(s)) if wants_text => value = Some(s),
                    _ if wants_text => value = value::display(&cf),
                    _ => {}
                }
            }
        }

        if opts.checked && role == "menuitem" {
            let mark = el
                .attribute("AXMenuItemMarkChar")
                .map_err(|e| backend_error(e, "reading the menu item mark"))?;
            states.checked = text(&mark).map(|mark| match mark.trim() {
                "" => Check::Off,
                "-" | "–" | "−" => Check::Mixed,
                _ => Check::On,
            });
        }

        let actions = if opts.actions {
            el.action_names()
                .map_err(|e| backend_error(e, "reading actions"))?
                .iter()
                .map(|a| display_action(a))
                .collect()
        } else {
            Vec::new()
        };
        if !opts.actions {
            events::did_read(el);
        }
        Ok(NodeInfo {
            role,
            name,
            value,
            states,
            actions,
            secure,
            ..NodeInfo::default()
        })
    }

    fn children(&self, el: &AxElement, limit: usize) -> BackendResult<Children<AxElement>> {
        let (mut items, mut total) = el
            .element_list("AXChildren", limit)
            .map_err(|e| backend_error(e, "listing children"))?;
        let listed = items.len();
        drop_forbidden(el.pid(), &mut items);
        total -= listed - items.len();
        Ok(Children { items, total })
    }

    fn event_cursor(&self, window: &AxElement) -> Option<u64> {
        Some(events::cursor(window))
    }

    fn wait_for_event(&self, window: &AxElement, cursor: u64, limit: Duration) -> bool {
        events::wait(window, cursor, limit)
    }

    fn perform(&self, el: &AxElement, action: ActionKind<'_>) -> BackendResult<()> {
        let available = el
            .action_names()
            .map_err(|e| backend_error(e, "reading actions"))?;
        let name = action_name(action, &available)?;
        action_safety::preflight(el, name, &available)?;
        perform_action(el, name)
    }

    fn perform_with_menu(
        &self,
        el: &AxElement,
        action: ActionKind<'_>,
        expects_menu: bool,
    ) -> BackendResult<()> {
        if expects_menu {
            return self.perform(el, action);
        }
        let available = el
            .action_names()
            .map_err(|e| backend_error(e, "reading actions"))?;
        let name = action_name(action, &available)?;
        if name == "AXPress" {
            let attrs = action_safety::attributes(el)?;
            let role = verified_nonsecure_role(el, &attrs[0], &attrs[1])?;
            if !matches!(role.as_str(), "AXPopUpButton" | "AXMenuButton") {
                action_safety::preflight_prepared(el, name, &available, &attrs, &role)?;
                return perform_action(el, name);
            }
        } else if name != "AXShowMenu" {
            action_safety::preflight(el, name, &available)?;
            return perform_action(el, name);
        }
        let element = el
            .element_attribute("AXWindow")
            .map_err(|e| backend_error(e, "finding the popup window"))?
            .ok_or_else(|| {
                BackendError::unsupported(
                    "the menu opener has no exact window; provide a menu path",
                )
            })?;
        let pid = element
            .pid()
            .ok_or_else(|| BackendError::unsupported("the menu owner is unknown"))?;
        let app = apps::app_info(pid, String::new())
            .ok_or_else(|| BackendError::new(ErrorKind::Stale, "the menu owner closed"))?;
        let window = WindowInfo {
            element,
            app,
            title: String::new(),
        };
        background::in_key_window(&window, true, || {
            self.perform(el, action)?;
            let deadline = Instant::now() + Duration::from_millis(180);
            loop {
                let menus = self.open_menus(&window)?;
                if !menus.is_empty() {
                    let items = background::menu_titles(&menus);
                    return Err(BackendError::failed(format!(
                        "the action opened a menu; cancellation will be attempted; pass menu: [...] to choose from: {items}"
                    )));
                }
                if Instant::now() >= deadline {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(12));
            }
        })
    }

    fn set_value(&self, el: &AxElement, value: &ValueArg) -> BackendResult<()> {
        value::set(el, value)
    }

    fn write_secure(&self, el: &AxElement, write: SecureWrite<'_>) -> BackendResult<Option<usize>> {
        value::write_secure(el, write)
    }

    fn secure_length(&self, el: &AxElement) -> Option<usize> {
        value::secure_length(el)
    }

    fn insert_text(&self, el: &AxElement, text_to_insert: &str, at: InsertAt) -> BackendResult<()> {
        require_nonsecure(el)?;
        let insert = CFString::new(text_to_insert).as_CFType();
        if at == InsertAt::Selection {
            return el
                .set_attribute("AXSelectedText", &insert)
                .map_err(|e| backend_error(e, "replacing the selected text"));
        }
        // Preferred: put the caret at the end and replace the (empty) selection,
        // which keeps formatting and undo history of rich text views intact.
        let length = match el.attribute("AXNumberOfCharacters") {
            Ok(Some(cf)) => match scalar(&cf) {
                Some(Scalar::Number(n)) => Some(n as isize),
                _ => None,
            },
            _ => None,
        };
        let at_end = length
            .and_then(|n| ax::range_value(n, 0))
            .is_some_and(|range| el.set_attribute("AXSelectedTextRange", &range).is_ok());
        if at_end && el.set_attribute("AXSelectedText", &insert).is_ok() {
            return Ok(());
        }
        // The element does not take selection edits: append through its value.
        let current = match el.attribute("AXValue") {
            Ok(v) => text(&v).unwrap_or_default(),
            Err(e) => return Err(backend_error(e, "reading the value to append to")),
        };
        let combined = CFString::new(&format!("{current}{text_to_insert}")).as_CFType();
        el.set_attribute("AXValue", &combined)
            .map_err(|e| backend_error(e, "inserting text"))
    }

    fn focus(&self, el: &AxElement) -> BackendResult<()> {
        let yes = core_foundation::boolean::CFBoolean::true_value().as_CFType();
        el.set_attribute("AXFocused", &yes)
            .map_err(|e| backend_error(e, "focusing the element"))
    }

    fn focused_text_length(&self, el: &AxElement) -> BackendResult<Option<usize>> {
        let attrs = el
            .attributes(&["AXRole", "AXSubrole", "AXFocused", "AXNumberOfCharacters"])
            .map_err(|e| backend_error(e, "reading the focused editor length"))?;
        if flag(&attrs[2]) != Some(true)
            || verified_nonsecure_role(el, &attrs[0], &attrs[1])? != "AXTextArea"
        {
            return Ok(None);
        }
        Ok(match attrs[3].as_ref().and_then(scalar) {
            Some(Scalar::Number(n)) if n >= 0.0 && n.fract() == 0.0 => Some(n as usize),
            _ => None,
        })
    }

    fn text_unit(&self, _el: &AxElement) -> TextUnit {
        TextUnit::Utf16
    }

    fn full_text(&self, el: &AxElement) -> BackendResult<String> {
        require_nonsecure(el)?;
        let value = el
            .attribute("AXValue")
            .map_err(|e| backend_error(e, "reading full text"))?;
        text(&value).ok_or_else(|| {
            BackendError::unsupported("this element does not expose its text through AXValue")
        })
    }

    fn select_range(&self, el: &AxElement, text: &str, range: Range<usize>) -> BackendResult<()> {
        require_nonsecure(el)?;
        let (start, length) = utf16_range(text, range).ok_or_else(|| {
            BackendError::failed("the selection range does not fall on text boundaries")
        })?;
        set_range(el, start, length)?;
        let actual = el
            .attribute("AXSelectedTextRange")
            .map_err(|e| backend_error(e, "reading selection after the write"))?;
        if actual.as_ref().and_then(ax::value_range) != Some((start, length)) {
            return Err(BackendError::failed(
                "the selection was sent but did not read back",
            ));
        }
        Ok(())
    }

    fn parent(&self, el: &AxElement) -> BackendResult<Option<AxElement>> {
        el.element_attribute("AXParent")
            .map_err(|e| backend_error(e, "reading the parent"))
    }

    fn attributes(&self, el: &AxElement) -> BackendResult<Vec<(String, String)>> {
        let secure = self.read(el, ReadOpts::IDENTITY)?.secure;
        let names = el
            .attribute_names()
            .map_err(|e| backend_error(e, "listing attributes"))?;
        let keys: Vec<_> = names
            .iter()
            .map(String::as_str)
            .filter(|key| {
                if secure {
                    return matches!(
                        *key,
                        "AXDescription"
                            | "AXHelp"
                            | "AXPlaceholderValue"
                            | "AXIdentifier"
                            | "AXRoleDescription"
                            | "AXSubrole"
                    );
                }
                !matches!(
                    *key,
                    "AXValue"
                        | "AXRole"
                        | "AXTitle"
                        | "AXEnabled"
                        | "AXFocused"
                        | "AXSelected"
                        | "AXChildren"
                        | "AXChildrenInNavigationOrder"
                        | "AXParent"
                        | "AXWindow"
                        | "AXTopLevelUIElement"
                        | "AXRows"
                        | "AXColumns"
                        | "AXVisibleRows"
                        | "AXVisibleColumns"
                        | "AXVisibleChildren"
                        | "AXSelectedRows"
                        | "AXSelectedColumns"
                        | "AXSelectedChildren"
                        | "AXContents"
                        | "AXLinkedUIElements"
                        | "AXTitleUIElement"
                )
            })
            .collect();
        let values = el
            .attributes(&keys)
            .map_err(|e| backend_error(e, "reading attributes"))?;
        Ok(keys
            .into_iter()
            .zip(values)
            .filter_map(|(key, value)| {
                Some((key.to_string(), ax::attribute_text(value.as_ref()?)?))
            })
            .collect())
    }

    fn element_at(
        &self,
        window: &WindowInfo<AxElement>,
        x: f64,
        y: f64,
    ) -> BackendResult<Option<AxElement>> {
        let Some(bounds) = self.frame(window, &window.element)? else {
            return Ok(None);
        };
        if !bounds.contains(x, y) {
            return Ok(None);
        }
        let hit = application(&window.app)
            .element_at(x, y)
            .map_err(|e| backend_error(e, "finding an element at the point"))?;
        checked_window_element(window, hit)
    }

    fn screen_element_at(
        &self,
        x: f64,
        y: f64,
    ) -> BackendResult<Option<ScreenHit<AxElement>>> {
        let Some(hit) = screen_ax_hit(x, y, AX_TIMEOUT_SECONDS)?
        else {
            return Ok(None);
        };
        let app = hit.pid().and_then(|pid| apps::app_info(pid, String::new()))
            .ok_or_else(|| BackendError::failed("cannot identify the app under the pointer"))?;
        if let Some(reason) = crate::safety::forbidden_reason(&app) {
            return Err(BackendError::new(ErrorKind::Permission, reason));
        }
        let window = self.windows(&app)?.into_iter().find(|window| contains_element(window, &hit));
        Ok(window.map(|window| (window, hit)))
    }

    fn secure_screen_element_at(&self, x: f64, y: f64) -> BackendResult<Option<AxElement>> {
        let hit = screen_ax_hit(x, y, AX_TIMEOUT_SECONDS)?;
        let Some(hit) = hit else { return Ok(None) };
        let app = hit
            .pid()
            .and_then(|pid| apps::app_info(pid, String::new()))
            .ok_or_else(|| BackendError::failed("cannot identify the app under the pointer"))?;
        if crate::safety::forbidden_reason(&app).is_some() {
            return Err(BackendError::new(
                ErrorKind::Permission,
                crate::safety::FORBIDDEN_REASON,
            ));
        }
        Ok(self.read(&hit, ReadOpts::IDENTITY)?.secure.then_some(hit))
    }

    fn focused_element(&self, window: &WindowInfo<AxElement>) -> BackendResult<Option<AxElement>> {
        let focused = application(&window.app)
            .element_attribute("AXFocusedUIElement")
            .map_err(|e| backend_error(e, "reading the focused element"))?;
        checked_window_element(window, focused)
    }

    fn keyboard_window(&self) -> BackendResult<Option<WindowInfo<AxElement>>> {
        let pid = background::keyboard_pid()
            .or_else(input::frontmost_pid)
            .ok_or_else(|| BackendError::failed("cannot identify the app with keyboard focus"))?;
        let app = apps::app_info(pid, String::new())
            .ok_or_else(|| BackendError::failed("cannot identify the app with keyboard focus"))?;
        if crate::safety::forbidden_reason(&app).is_some() {
            return Err(BackendError::new(
                ErrorKind::Permission,
                crate::safety::FORBIDDEN_REASON,
            ));
        }
        let window = application(&app)
            .element_attribute("AXFocusedWindow")
            .map_err(|e| backend_error(e, "reading the focused window"))?;
        Ok(window.map(|element| WindowInfo {
            title: text(&element.attribute("AXTitle").ok().flatten()).unwrap_or_default(),
            element,
            app,
        }))
    }

    fn menu_bar(&self, window: &WindowInfo<AxElement>) -> BackendResult<Option<AxElement>> {
        application(&window.app)
            .element_attribute("AXMenuBar")
            .map_err(|e| backend_error(e, "reading the menu bar"))
    }

    fn with_menu_window<T>(
        &self,
        window: &WindowInfo<AxElement>,
        work: impl FnOnce() -> BackendResult<T>,
    ) -> BackendResult<T> {
        if flag(
            &window
                .element
                .attribute("AXMinimized")
                .map_err(|e| backend_error(e, "reading window state"))?,
        ) == Some(true)
        {
            return Err(BackendError::unsupported(
                "menus of minimized windows cannot be read or operated; restore the exact window first",
            ));
        }
        let pid = window.app.pid;
        if background::native_front_pid() == Some(pid)
            && background::keyboard_pid().is_none_or(|owner| owner == pid)
            && remote_screen::RemoteScreen::for_app(&window.app)
                == remote_screen::RemoteScreen::None
            && window
                .element
                .window_number()
                .is_some_and(apps::window_on_screen)
        {
            let app = application(&window.app);
            let roots = app
                .attributes(&["AXFocusedWindow", "AXFocusedUIElement"])
                .ok();
            let key = roots
                .as_ref()
                .and_then(|v| v[0].as_ref())
                .and_then(AxElement::from_cf);
            if key
                .as_ref()
                .is_some_and(|key| same_window(key, &window.element))
            {
                if synth::secure_input_blocked() {
                    return Err(BackendError::failed(takeover::secure_input_error().message));
                }
                let focus = roots
                    .as_ref()
                    .and_then(|v| v[1].as_ref())
                    .and_then(AxElement::from_cf);
                if let Some(focus) = focus {
                    takeover::check_focus(&focus)
                } else {
                    // The batch API collapses unset attributes and AX errors.
                    takeover::check_focused_element(&app)
                }
                .map_err(|e| BackendError::failed(e.message))?;
                if background::native_front_pid() == Some(pid)
                    && background::keyboard_pid().is_none_or(|owner| owner == pid)
                {
                    return work();
                }
            }
        }
        background::in_key_window(window, false, work)
    }

    fn menu_shortcut(&self, item: &AxElement) -> Option<String> {
        let fields = item
            .attributes(&[
                "AXMenuItemCmdChar",
                "AXMenuItemCmdModifiers",
                "AXMenuItemCmdGlyph",
            ])
            .ok()?;
        let key =
            non_empty(text(&fields[0])).or_else(|| match fields[2].as_ref().and_then(scalar) {
                Some(Scalar::Number(n)) => Some(
                    match n as u32 {
                        0x02 => "Tab",
                        0x03 => "⇤",
                        0x04 => "⏎",
                        0x05 => "⌥⏎",
                        0x07 => "⌤",
                        0x09 => "␣",
                        0x0a => "⌦",
                        0x0b => "Esc",
                        0x17 => "⌫",
                        0x1b => "←",
                        0x1c => "→",
                        0x1d => "↑",
                        0x1e => "↓",
                        _ => return None,
                    }
                    .into(),
                ),
                _ => None,
            })?;
        let mods = match fields[1].as_ref().and_then(scalar) {
            Some(Scalar::Number(n)) => n as u32,
            _ => 0,
        };
        let mut shortcut = String::new();
        for (bit, name) in [(4, "⌃"), (2, "⌥"), (1, "⇧"), (8, "⌘")] {
            if (mods & bit != 0) != (bit == 8) {
                shortcut.push_str(name);
            }
        }
        shortcut.push_str(&key.to_uppercase());
        Some(shortcut)
    }

    fn open_menus(&self, window: &WindowInfo<AxElement>) -> BackendResult<Vec<AxElement>> {
        let app = application(&window.app);
        let focused = app.element_attribute("AXFocusedUIElement").ok().flatten();
        let mut queue = VecDeque::from([(app, 0), (window.element.clone(), 0)]);
        queue.extend(focused.into_iter().map(|focused| (focused, 0)));
        let mut result = tracked_menus(window.app.pid);
        let mut seen = HashSet::new();
        for _ in 0..256 {
            let Some((el, depth)) = queue.pop_front() else {
                break;
            };
            if el.pid() != Some(window.app.pid) || !seen.insert(el.clone()) {
                continue;
            }
            let role = text(&el.attribute("AXRole").ok().flatten());
            match role.as_deref() {
                Some("AXMenu") if open_menu(&el) => {
                    if !result.contains(&el) {
                        result.push(el);
                    }
                    continue;
                }
                Some("AXMenu" | "AXMenuBar" | "AXMenuBarItem") => continue,
                _ => {}
            }
            if depth == 0
                || matches!(
                    role.as_deref(),
                    Some("AXPopUpButton" | "AXMenuButton" | "AXButton")
                )
            {
                if let Some(menu) = el.element_attribute("AXShownMenuUIElement").ok().flatten() {
                    if menu.pid() == Some(window.app.pid) && !result.contains(&menu) {
                        result.push(menu);
                    }
                }
            }
            if depth < 8
                && (depth == 0
                    || matches!(
                        role.as_deref(),
                        Some(
                            "AXGroup"
                                | "AXScrollArea"
                                | "AXSheet"
                                | "AXPopover"
                                | "AXPopUpButton"
                                | "AXMenuButton"
                                | "AXButton"
                                | "AXSplitGroup"
                                | "AXTabGroup"
                        )
                    ))
            {
                if let Ok((children, _)) = el.element_list("AXChildren", 128) {
                    queue.extend(
                        children
                            .into_iter()
                            .filter(|child| child != &window.element)
                            .map(|child| (child, depth + 1)),
                    );
                }
            }
        }
        Ok(result)
    }

    fn displays(&self) -> BackendResult<Vec<DisplayInfo>> {
        capture::displays()
    }

    fn window_minimized(&self, window: &WindowInfo<AxElement>) -> bool {
        window
            .element
            .attribute("AXMinimized")
            .is_ok_and(|value| flag(&value) == Some(true))
    }

    fn window_states(&self, windows: &[&WindowInfo<AxElement>]) -> Vec<WindowState> {
        // A filtered listing or screenshot of a background window does not
        // need to ask the unrelated front app for its key window.
        let server_frames: HashMap<_, _> = (windows.len() > 1)
            .then(background::onscreen_windows)
            .flatten()
            .into_iter()
            .flatten()
            .filter(|window| window.layer == 0 && window.rect.is_usable())
            .map(|window| ((window.pid, window.number), window.rect))
            .collect();
        let focused = (!windows.is_empty())
            .then(input::frontmost_pid)
            .flatten()
            .filter(|pid| windows.iter().any(|window| window.app.pid == *pid))
            .and_then(|pid| {
                AxElement::application(pid)
                    .element_attribute("AXFocusedWindow")
                    .ok()
                    .flatten()
            })
            .and_then(|window| Some((window.pid()?, window.window_number(), window)));
        ordered_queries(windows, 8, |window| {
            let pid = window.app.pid;
            let same_app = focused.as_ref().filter(|(p, _, _)| *p == pid);
            let number = (!server_frames.is_empty() || same_app.is_some())
                .then(|| window.element.window_number())
                .flatten();
            let focused = same_app.is_some_and(|(_, id, el)| {
                &window.element == el || number.is_some_and(|number| *id == Some(number))
            });
            if let Some(frame) = number.and_then(|id| server_frames.get(&(pid, id)).copied()) {
                return WindowState {
                    frame: Some(frame),
                    focused,
                    minimized: false,
                };
            }
            let attrs = window
                .element
                .attributes(&["AXPosition", "AXSize", "AXMinimized"])
                .ok();
            WindowState {
                frame: attrs
                    .as_deref()
                    .and_then(ax::frame_from_attributes)
                    .map(|(x, y, width, height)| Rect::new(x, y, width, height)),
                focused,
                minimized: attrs.as_ref().is_some_and(|v| flag(&v[2]) == Some(true)),
            }
        })
    }

    fn bring_here(&self, window: &WindowInfo<AxElement>) -> BackendResult<()> {
        spaces::bring_here(window)
    }

    fn capture(&self, request: &CaptureRequest<'_, AxElement>) -> BackendResult<Capture> {
        capture::capture(request)
    }

    fn capture_stream<'a>(
        &'a self,
        request: CaptureRequest<'a, AxElement>,
        cancelled: &'a dyn Fn() -> bool,
    ) -> BackendResult<crate::backend::CaptureStream<'a>> {
        stream::open(request, cancelled)
    }

    fn frames_support(&self) -> Result<(), String> {
        capture::support()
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

    fn installed_apps(&self) -> BackendResult<Vec<InstalledApp>> {
        launch::installed_apps()
    }

    fn installed_app_at_path(&self, path: &str) -> BackendResult<Option<InstalledApp>> {
        Ok(launch::installed_app_at_path(path))
    }

    fn open(&self, request: &OpenRequest) -> BackendResult<Opened> {
        Ok(Opened {
            app: launch::open(request)?,
            notice: None,
        })
    }

    fn prepare_paste(&self, text: Option<&str>, html: Option<&str>) -> BackendResult<Box<dyn crate::backend::PasteClipboard>> {
        clipboard::prepare(text, html)
    }

    fn clipboard_read(&self) -> BackendResult<Option<String>> {
        clipboard::read()
    }

    fn clipboard_write(&self, text: &str) -> BackendResult<()> {
        clipboard::write(text)
    }

    fn clipboard_read_html(&self) -> BackendResult<Option<String>> {
        clipboard::read_html()
    }

    fn clipboard_write_rich(&self, text: &str, html: &str) -> BackendResult<()> {
        clipboard::write_rich(text, html)
    }

    fn display_asleep(&self) -> Option<bool> {
        power::display_asleep()
    }

    fn operation_state_notes(&self) -> Vec<&'static str> {
        let mut notes = Vec::new();
        if capture::screen_locked() == Some(true) {
            notes.push("screen locked");
        }
        if power::display_asleep() == Some(true) {
            notes.push("display asleep");
        }
        let used_secure_input = synth::take_secure_input_notice();
        if synth::secure_input_enabled() {
            notes.push("secure input active");
        }
        if used_secure_input || (crate::policy::Policy::server().allow_secure_input && synth::secure_input_enabled()) {
            notes.push("macOS Secure Event Input hides the user's Esc key; pressing Esc twice might not stop the run.");
        }
        notes
    }

    fn operation_power_hold(&self) -> Option<Box<dyn Send>> {
        power::DisplayHold::acquire().map(|hold| Box::new(hold) as Box<dyn Send>)
    }

    fn capabilities(&self) -> Capabilities {
        let watch = if input::input_monitoring_granted() {
            Ok(())
        } else {
            Err("Input Monitoring is not granted to the app that launched this server (System Settings > Privacy & Security)".into())
        };
        Capabilities {
            platform: "macos",
            capture: capture::support(),
            takeover: self.takeover_support().map_err(|e| e.message),
            background: background::support().map_err(|e| e.message),
            clipboard: Ok(()),
            user_input_watch: watch,
            screen_locked: capture::screen_locked(),
            secure_input: Some(synth::secure_input_enabled()),
        }
    }

    fn input_guard(&self, app: Option<&AppInfo>) -> Box<dyn InputGuard> {
        input::guard_for(app.map(|a| a.pid))
    }

    fn idle_check(&self, quiet: Duration) -> Result<crate::backend::IdleCheck, String> {
        input::idle_check(quiet)
    }

    fn takeover_support(&self) -> Result<(), TakeoverError> {
        takeover::support()
    }

    fn frame(
        &self,
        _window: &WindowInfo<AxElement>,
        el: &AxElement,
    ) -> BackendResult<Option<Rect>> {
        let frame = el
            .frame()
            .map_err(|e| backend_error(e, "reading the frame"))?;
        Ok(frame.map(|(x, y, width, height)| Rect::new(x, y, width, height)))
    }

    fn begin_takeover(
        &self,
        target: SessionTarget<'_, AxElement>,
    ) -> Result<Box<dyn InputSession>, TakeoverError> {
        Ok(Box::new(takeover::begin(target)?))
    }

    fn begin_background(
        &self,
        window: &WindowInfo<AxElement>,
    ) -> Result<Box<dyn InputSession>, TakeoverError> {
        background::begin(window)
    }
}

#[cfg(test)]
mod tests {
    use super::utf16_range;

    #[test]
    fn text_selection_converts_byte_offsets_to_utf16_units() {
        let s = "한🍎é";
        assert_eq!(utf16_range(s, 3..7), Some((1, 2)));
        assert_eq!(utf16_range(s, 7..7), Some((3, 0)));
        assert_eq!(utf16_range(s, 4..7), None);
    }
}
