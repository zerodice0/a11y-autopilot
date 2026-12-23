//! macOS backend: Accessibility (AX) API.
//!
//! Every operation is an AX call (attribute read or write, action). Those
//! never post keyboard or mouse events, so the target app never needs to be in
//! front and the user's focus is left alone. The one exception is a takeover
//! (`takeover.rs`), which a plan asks for explicitly: it posts real input, with
//! a banner on screen for as long as it lasts.

mod apps;
mod ax;
mod background;
pub mod banner;
mod capture;
mod clipboard;
mod input;
mod launch;
mod synth;
mod takeover;
mod wake;

use std::collections::{HashSet, VecDeque};
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use core_foundation::base::{CFType, TCFType};
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;

use ax::{backend_error, scalar, text, AxElement, Scalar};

use crate::backend::{
    ActionKind, AppInfo, Backend, BackendError, BackendResult, Capabilities, Capture,
    CaptureRequest, Check, Children, DisplayInfo, ErrorKind, InputGuard, InputSession, InsertAt,
    InstalledApp, NodeInfo, OpenRequest, Opened, ReadOpts, Rect, SessionTarget, States,
    TakeoverError, ValueArg, ValueRead, WindowInfo, WindowState,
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

fn number_to_cf(n: f64) -> CFType {
    if n.fract() == 0.0 && n.abs() < 9.0e15 {
        CFNumber::from(n as i64).as_CFType()
    } else {
        CFNumber::from(n).as_CFType()
    }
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
    if attrs
        .iter()
        .any(|a| text(a).as_deref() == Some("AXSecureTextField"))
    {
        return Err(BackendError::unsupported(
            "secure text fields cannot be read or written",
        ));
    }
    Ok(())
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

fn open_menu(el: &AxElement) -> bool {
    matches!(el.frame(), Ok(Some((_, _, width, height))) if width > 0.0 && height > 0.0)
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

impl Backend for MacBackend {
    type Element = AxElement;

    fn apps(&self) -> BackendResult<Vec<AppInfo>> {
        require_trust()?;
        Ok(apps::running_apps())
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

    /// Every answer is a message to another process, and some apps are slow to
    /// answer or never do.
    fn windows_many(&self, apps: &[AppInfo]) -> Vec<BackendResult<Vec<WindowInfo<AxElement>>>> {
        const WORKERS: usize = 8;
        if apps.len() < 2 {
            return apps.iter().map(|app| self.windows(app)).collect();
        }
        let next = AtomicUsize::new(0);
        let work = || {
            let mut done = Vec::new();
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(app) = apps.get(i) else {
                    return done;
                };
                done.push((i, self.windows(app)));
            }
        };
        let mut results: Vec<_> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..WORKERS.min(apps.len()))
                .map(|_| scope.spawn(work))
                .collect();
            workers
                .into_iter()
                .flat_map(|worker| worker.join().expect("window listing panicked"))
                .collect()
        });
        results.sort_unstable_by_key(|(i, _)| *i);
        results.into_iter().map(|(_, windows)| windows).collect()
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
        let v = el
            .attributes(&IDENTITY_ATTRIBUTES)
            .map_err(|e| backend_error(e, "reading an element"))?;
        let raw_role = text(&v[0]).unwrap_or_default();
        let subrole = text(&v[1]);
        let role = normalize_ax_role(&raw_role, subrole.as_deref());
        let secure = role == "securetextfield";
        let name = non_empty(text(&v[2]))
            .or_else(|| non_empty(text(&v[3])))
            .or_else(|| {
                control_with_linked_title(&role)
                    .then(|| linked_title(el))
                    .flatten()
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
                    Some(Scalar::Number(n)) if wants_text => {
                        value = Some(if n.fract() == 0.0 {
                            format!("{}", n as i64)
                        } else {
                            n.to_string()
                        });
                    }
                    Some(Scalar::Bool(b)) if wants_text => value = Some(b.to_string()),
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

    fn perform(&self, el: &AxElement, action: ActionKind<'_>) -> BackendResult<()> {
        let name = match action {
            ActionKind::Press => {
                // Some elements accept `AXPress` without listing it and do nothing
                // (web content in Chrome): only a listed action counts.
                let available = el
                    .action_names()
                    .map_err(|e| backend_error(e, "reading actions"))?;
                if !available.iter().any(|a| a == "AXPress") {
                    return Err(BackendError::unsupported(format!(
                        "AXPress is not supported by this element; available: {}",
                        if available.is_empty() {
                            "none".to_string()
                        } else {
                            available
                                .iter()
                                .map(|a| display_action(a))
                                .collect::<Vec<_>>()
                                .join(", ")
                        }
                    )));
                }
                "AXPress".to_string()
            }
            ActionKind::Named(wanted) => {
                let available = el
                    .action_names()
                    .map_err(|e| backend_error(e, "reading actions"))?;
                let want = display_action(wanted.trim());
                available
                    .iter()
                    .find(|a| a.eq_ignore_ascii_case(wanted.trim()) || display_action(a) == want)
                    .cloned()
                    .ok_or_else(|| {
                        BackendError::unsupported(format!(
                            "no action '{wanted}'; available: {}",
                            available
                                .iter()
                                .map(|a| display_action(a))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ))
                    })?
            }
        };
        el.perform(&name).map_err(|code| {
            let mut e = backend_error(code, &format!("performing {name}"));
            if e.kind == ErrorKind::Unsupported {
                if let Ok(available) = el.action_names() {
                    e.message = format!(
                        "{name} is not supported by this element; available: {}",
                        available
                            .iter()
                            .map(|a| display_action(a))
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
            }
            e
        })
    }

    fn set_value(&self, el: &AxElement, value: &ValueArg) -> BackendResult<()> {
        require_nonsecure(el)?;
        let cf = match value {
            ValueArg::Text(s) => CFString::new(s).as_CFType(),
            ValueArg::Number(n) => number_to_cf(*n),
            ValueArg::Bool(b) => CFNumber::from(i32::from(*b)).as_CFType(),
        };
        el.set_attribute("AXValue", &cf)
            .map_err(|e| backend_error(e, "setting the value"))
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
        set_range(el, start, length)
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
        allowed_element(window, hit)
    }

    fn focused_element(&self, window: &WindowInfo<AxElement>) -> BackendResult<Option<AxElement>> {
        let focused = application(&window.app)
            .element_attribute("AXFocusedUIElement")
            .map_err(|e| backend_error(e, "reading the focused element"))?;
        allowed_element(window, focused)
    }

    fn menu_bar(&self, window: &WindowInfo<AxElement>) -> BackendResult<Option<AxElement>> {
        application(&window.app)
            .element_attribute("AXMenuBar")
            .map_err(|e| backend_error(e, "reading the menu bar"))
    }

    fn open_menus(&self, window: &WindowInfo<AxElement>) -> BackendResult<Vec<AxElement>> {
        let app = application(&window.app);
        let focused = app.element_attribute("AXFocusedUIElement").ok().flatten();
        let mut queue = VecDeque::from([(app, 0), (window.element.clone(), 0)]);
        queue.extend(focused.into_iter().map(|focused| (focused, 0)));
        let mut result = Vec::new();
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

    fn window_states(&self, windows: &[&WindowInfo<AxElement>]) -> Vec<WindowState> {
        let focused = if windows.is_empty() {
            None
        } else {
            AxElement::system_wide()
                .element_attribute("AXFocusedApplication")
                .ok()
                .flatten()
                .and_then(|app| app.element_attribute("AXFocusedWindow").ok().flatten())
                .and_then(|window| Some((window.pid()?, window.window_number(), window)))
        };
        windows
            .iter()
            .map(|window| {
                let attrs = window
                    .element
                    .attributes(&["AXPosition", "AXSize", "AXMinimized"])
                    .ok();
                WindowState {
                    frame: attrs
                        .as_deref()
                        .and_then(ax::frame_from_attributes)
                        .map(|(x, y, width, height)| Rect::new(x, y, width, height)),
                    focused: focused.as_ref().is_some_and(|(pid, number, el)| {
                        *pid == window.app.pid
                            && (&window.element == el
                                || number
                                    .is_some_and(|id| window.element.window_number() == Some(id)))
                    }),
                    minimized: attrs.as_ref().is_some_and(|v| flag(&v[2]) == Some(true)),
                }
            })
            .collect()
    }

    fn capture(&self, request: &CaptureRequest<'_, AxElement>) -> BackendResult<Capture> {
        capture::capture(request)
    }

    fn installed_apps(&self) -> BackendResult<Vec<InstalledApp>> {
        launch::installed_apps()
    }

    fn open(&self, request: &OpenRequest) -> BackendResult<Opened> {
        Ok(Opened {
            app: launch::open(request)?,
            notice: None,
        })
    }

    fn clipboard_read(&self) -> BackendResult<Option<String>> {
        clipboard::read()
    }

    fn clipboard_write(&self, text: &str) -> BackendResult<()> {
        clipboard::write(text)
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
