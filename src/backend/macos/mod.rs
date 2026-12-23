//! macOS backend: Accessibility (AX) API.
//!
//! Every operation is an AX call (attribute read or write, action). Those
//! never post keyboard or mouse events, so the target app never needs to be in
//! front and the user's focus is left alone. The one exception is a takeover
//! (`takeover.rs`), which a plan asks for explicitly: it posts real input, with
//! a banner on screen for as long as it lasts.

mod apps;
mod ax;
pub mod banner;
mod capture;
mod input;
mod synth;
mod takeover;

use core_foundation::base::{CFType, TCFType};
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;

use ax::{backend_error, scalar, text, AxElement, Scalar};

use crate::backend::{
    ActionKind, AppInfo, Backend, BackendError, BackendResult, Check, Children, ErrorKind,
    InputGuard, NodeInfo, ReadOpts, Rect, Screenshot, States, Takeover, TakeoverError, ValueArg,
    ValueRead, WindowInfo,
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
            needed_for: "every tool",
            granted: ax::is_process_trusted(),
        },
        Permission {
            name: "Screen & System Audio Recording",
            needed_for: "desktop_screenshot",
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

impl Backend for MacBackend {
    type Element = AxElement;

    fn apps(&self) -> BackendResult<Vec<AppInfo>> {
        require_trust()?;
        Ok(apps::running_apps())
    }

    fn windows(&self, app: &AppInfo) -> BackendResult<Vec<WindowInfo<AxElement>>> {
        require_trust()?;
        let application = AxElement::application(app.pid);
        application.set_timeout(AX_TIMEOUT_SECONDS);
        let (windows, _) = application
            .element_list("AXWindows", MAX_WINDOWS_PER_APP)
            .map_err(|e| backend_error(e, &format!("listing the windows of {}", app.name)))?;
        Ok(windows
            .into_iter()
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
        let secure = subrole.as_deref() == Some("AXSecureTextField");
        let name = non_empty(text(&v[2])).or_else(|| non_empty(text(&v[3])));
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
        let (items, total) = el
            .element_list("AXChildren", limit)
            .map_err(|e| backend_error(e, "listing children"))?;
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
        let cf = match value {
            ValueArg::Text(s) => CFString::new(s).as_CFType(),
            ValueArg::Number(n) => number_to_cf(*n),
            ValueArg::Bool(b) => CFNumber::from(i32::from(*b)).as_CFType(),
        };
        el.set_attribute("AXValue", &cf)
            .map_err(|e| backend_error(e, "setting the value"))
    }

    fn insert_text(&self, el: &AxElement, text_to_insert: &str) -> BackendResult<()> {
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
        if at_end {
            let cf = CFString::new(text_to_insert).as_CFType();
            if el.set_attribute("AXSelectedText", &cf).is_ok() {
                return Ok(());
            }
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

    fn screenshot(&self, window: &WindowInfo<AxElement>) -> BackendResult<Screenshot> {
        let number = window.element.window_number().ok_or_else(|| {
            BackendError::failed("cannot determine the window server id of this window")
        })?;
        Ok(Screenshot {
            png: capture::capture_window(number)?,
            note: None,
        })
    }

    fn input_guard(&self, app: &AppInfo) -> Box<dyn InputGuard> {
        input::guard_for(app.pid)
    }

    fn takeover_support(&self) -> Result<(), TakeoverError> {
        takeover::support()
    }

    fn frame(&self, el: &AxElement) -> BackendResult<Option<Rect>> {
        let frame = el
            .frame()
            .map_err(|e| backend_error(e, "reading the frame"))?;
        Ok(frame.map(|(x, y, width, height)| Rect::new(x, y, width, height)))
    }

    fn begin_takeover(
        &self,
        window: &WindowInfo<AxElement>,
    ) -> Result<Box<dyn Takeover>, TakeoverError> {
        Ok(Box::new(takeover::begin(window)?))
    }
}
