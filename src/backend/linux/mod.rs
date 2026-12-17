//! Linux backend: AT-SPI2 over D-Bus.
//!
//! Wayland and X11 are handled the same way because only the accessibility bus
//! is used. Every operation is an action, value or text call on an accessible
//! object. Wayland offers no way to watch global input, so `input_guard` is a
//! no-op there and a running plan is stopped by cancelling the MCP request.
//!
//! The exception is a takeover (`x11.rs`), which a plan asks for explicitly: it
//! sends real keyboard and pointer input through XTest, with a banner on screen
//! for as long as it lasts. That works on X11 only; a Wayland session refuses it.

mod atspi;
pub mod banner;
pub mod permission_store;
pub mod portal;
#[cfg(test)]
mod test_peer;
mod x11;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use zbus::zvariant::Value;

use atspi::{backend_error, state, value_f64, value_i32, value_string, AtspiRef, Bus};

use crate::backend::{
    ActionKind, AppInfo, Backend, BackendError, BackendResult, Check, Children, ErrorKind,
    InputGuard, NoGuard, NodeInfo, ReadOpts, Rect, Screenshot, States, Takeover, TakeoverError,
    ValueArg, ValueRead, WindowInfo,
};
use crate::roles::{normalize_atspi_role, role_carries_value};

/// The application id under which this server introduces itself to
/// xdg-desktop-portal. The portal keys its permissions by application id and
/// only accepts an id that has a desktop entry of the same name (see
/// `a11y-autopilot install`).
pub const APP_ID: &str = "io.github.zerodice0.A11yAutopilot";

/// Longest text read from a text element, in characters.
const MAX_TEXT_CHARS: i32 = 4096;
/// How long to wait for the screenshot portal before giving up.
const SCREENSHOT_WAIT: Duration = Duration::from_secs(15);

pub struct LinuxBackend {
    bus: Mutex<Option<Arc<Bus>>>,
}

impl LinuxBackend {
    pub fn new() -> Self {
        Self {
            bus: Mutex::new(None),
        }
    }

    /// The accessibility bus connection, made on first use so that the server
    /// can start (and list its tools) without a desktop session.
    fn bus(&self) -> BackendResult<Arc<Bus>> {
        let mut slot = self.bus.lock().unwrap();
        if let Some(bus) = slot.as_ref() {
            return Ok(Arc::clone(bus));
        }
        let bus = Arc::new(Bus::connect()?);
        *slot = Some(Arc::clone(&bus));
        Ok(bus)
    }
}

impl Default for LinuxBackend {
    fn default() -> Self {
        Self::new()
    }
}

/// `bus path` as stored in `AppInfo::handle`.
fn app_handle(app_ref: &AtspiRef) -> String {
    format!("{} {}", app_ref.bus, app_ref.path)
}

fn parse_app_handle(handle: &str) -> Option<AtspiRef> {
    let (bus, path) = handle.split_once(' ')?;
    Some(AtspiRef::new(bus, path))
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

fn text_of(bus: &Bus, el: &AtspiRef) -> Option<String> {
    let count = value_i32(
        &bus.get_property(el, atspi::IFACE_TEXT, "CharacterCount")
            .ok()?,
    )?;
    if count <= 0 {
        return Some(String::new());
    }
    bus.text(el, 0, count.min(MAX_TEXT_CHARS)).ok()
}

/// Lower-case, non-localized names of an element's actions, by index.
fn action_names(bus: &Bus, el: &AtspiRef) -> Vec<String> {
    let localized = bus.actions(el).unwrap_or_default();
    (0..localized.len())
        .map(|i| {
            bus.action_name(el, i as i32)
                .ok()
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| localized[i].0.clone())
                .to_lowercase()
        })
        .collect()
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

impl Backend for LinuxBackend {
    type Element = AtspiRef;

    fn apps(&self) -> BackendResult<Vec<AppInfo>> {
        let bus = self.bus()?;
        let registry = AtspiRef::new(atspi::REGISTRY_BUS, atspi::ROOT_PATH);
        let roots = bus
            .children(&registry)
            .map_err(|e| backend_error(&e, "listing accessible applications"))?;
        let own = std::process::id();
        let mut apps = Vec::new();
        for root in roots {
            // Applications that vanished or do not answer are simply not listed.
            let Ok(props) = bus.get_all(&root, atspi::IFACE_ACCESSIBLE) else {
                continue;
            };
            let Ok(pid) = bus.process_id(&root.bus) else {
                continue;
            };
            if pid == own {
                continue;
            }
            let name = props.get("Name").and_then(value_string).unwrap_or_default();
            let (process, aliases) = process_names(pid, &name);
            apps.push(AppInfo {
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
            });
        }
        Ok(apps)
    }

    fn windows(&self, app: &AppInfo) -> BackendResult<Vec<WindowInfo<AtspiRef>>> {
        let bus = self.bus()?;
        let root = parse_app_handle(&app.handle)
            .ok_or_else(|| BackendError::failed("the application has no accessibility handle"))?;
        let children = bus
            .children(&root)
            .map_err(|e| backend_error(&e, &format!("listing the windows of {}", app.name)))?;
        Ok(children
            .into_iter()
            .filter_map(|element| {
                let props = bus.get_all(&element, atspi::IFACE_ACCESSIBLE).ok()?;
                let title = props.get("Name").and_then(value_string).unwrap_or_default();
                Some(WindowInfo {
                    element,
                    app: app.clone(),
                    title,
                })
            })
            .collect())
    }

    fn read(&self, el: &AtspiRef, opts: ReadOpts) -> BackendResult<NodeInfo> {
        let bus = self.bus()?;
        let ctx = "reading an element";
        let props = bus
            .get_all(el, atspi::IFACE_ACCESSIBLE)
            .map_err(|e| backend_error(&e, ctx))?;
        let role_name = bus.role_name(el).map_err(|e| backend_error(&e, ctx))?;
        let words = bus.state_words(el).map_err(|e| backend_error(&e, ctx))?;
        let interfaces = bus.interfaces(el).map_err(|e| backend_error(&e, ctx))?;
        let has_interface = |suffix: &str| interfaces.iter().any(|i| i.ends_with(suffix));

        let role = normalize_atspi_role(&role_name, state::has(&words, state::MULTI_LINE));
        let secure = role == "securetextfield";
        let name = props
            .get("Name")
            .and_then(value_string)
            .filter(|n| !n.trim().is_empty());

        let checked = is_checkable(&role_name, &words).then(|| {
            if state::has(&words, state::INDETERMINATE) {
                Check::Mixed
            } else if state::has(&words, state::CHECKED) {
                Check::On
            } else {
                Check::Off
            }
        });
        let states = States {
            checked,
            selected: state::has(&words, state::SELECTED),
            disabled: !state::has(&words, state::ENABLED) && !state::has(&words, state::SENSITIVE),
            focused: state::has(&words, state::FOCUSED),
        };

        // The value of a secure field is never requested from the toolkit.
        let wants_value = match opts.value {
            ValueRead::Skip => false,
            ValueRead::IfLikely => role_carries_value(&role),
            ValueRead::Always => true,
        };
        let mut value = None;
        if wants_value && !secure && checked.is_none() {
            if has_interface("Text") {
                value = text_of(&bus, el);
            } else if has_interface("Value") {
                value = bus
                    .get_property(el, atspi::IFACE_VALUE, "CurrentValue")
                    .ok()
                    .as_ref()
                    .and_then(value_f64)
                    .map(|n| {
                        if n.fract() == 0.0 {
                            format!("{}", n as i64)
                        } else {
                            n.to_string()
                        }
                    });
            }
        }

        let actions = if opts.actions && has_interface("Action") {
            action_names(&bus, el)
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
        })
    }

    fn children(&self, el: &AtspiRef, limit: usize) -> BackendResult<Children<AtspiRef>> {
        let bus = self.bus()?;
        if limit == 0 {
            let count = bus
                .get_property(el, atspi::IFACE_ACCESSIBLE, "ChildCount")
                .map_err(|e| backend_error(&e, "counting children"))?;
            return Ok(Children {
                items: Vec::new(),
                total: value_i32(&count).unwrap_or(0).max(0) as usize,
            });
        }
        let all = bus
            .children(el)
            .map_err(|e| backend_error(&e, "listing children"))?;
        let total = all.len();
        Ok(Children {
            items: all.into_iter().take(limit).collect(),
            total,
        })
    }

    fn perform(&self, el: &AtspiRef, action: ActionKind<'_>) -> BackendResult<()> {
        let bus = self.bus()?;
        let ctx = "performing an action";
        let index = match action {
            ActionKind::Press => {
                // The default action is action 0. Some elements accept it without
                // having any action and do nothing (web content): only an element
                // that lists one counts.
                let listed = match bus.actions(el) {
                    Ok(list) => list,
                    Err(e) => {
                        let error = backend_error(&e, ctx);
                        if error.kind != ErrorKind::Unsupported {
                            return Err(error);
                        }
                        Vec::new()
                    }
                };
                if listed.is_empty() {
                    return Err(BackendError::unsupported(
                        "the element has no default action (action 0); available: none",
                    ));
                }
                0
            }
            ActionKind::Named(wanted) => {
                let localized = bus.actions(el).map_err(|e| backend_error(&e, ctx))?;
                let names = action_names(&bus, el);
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
        let bus = self.bus()?;
        let ctx = "setting the value";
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
            ValueArg::Bool(want) => {
                // Checkable elements flip through their default action.
                let current = self
                    .read(
                        el,
                        ReadOpts {
                            value: ValueRead::Skip,
                            actions: false,
                            checked: true,
                        },
                    )?
                    .states
                    .checked
                    .ok_or_else(|| BackendError::unsupported("the element is not checkable"))?;
                if (current == Check::On) == *want {
                    Ok(())
                } else {
                    self.perform(el, ActionKind::Press)
                }
            }
            _ => Err(BackendError::unsupported(
                "the element exposes neither an editable text nor a value interface for this value",
            )),
        }
    }

    fn insert_text(&self, el: &AtspiRef, text: &str) -> BackendResult<()> {
        let bus = self.bus()?;
        let ctx = "inserting text";
        // Toolkits disagree about where the caret is after a programmatic change
        // (GTK reports 0), so text is always appended at the end.
        let position = bus
            .get_property(el, atspi::IFACE_TEXT, "CharacterCount")
            .ok()
            .as_ref()
            .and_then(value_i32)
            .unwrap_or(0);
        let ok = bus
            .insert_text(el, position, text)
            .map_err(|e| backend_error(&e, ctx))?;
        if ok {
            Ok(())
        } else {
            Err(BackendError::failed(
                "the element refused the text (read-only?)",
            ))
        }
    }

    fn focus(&self, el: &AtspiRef) -> BackendResult<()> {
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

    fn screenshot(&self, window: &WindowInfo<AtspiRef>) -> BackendResult<Screenshot> {
        let full = portal::capture_screen(SCREENSHOT_WAIT)?;
        // Only X11 reports real screen coordinates; on Wayland the toolkit does
        // not know where its window is, so cropping would pick the wrong area.
        let on_x11 =
            std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_some();
        if on_x11 {
            if let Ok(bus) = self.bus() {
                if let Ok((x, y, w, h)) = bus.extents(&window.element) {
                    if w > 0 && h > 0 {
                        if let Ok(png) = portal::crop_png(&full, x, y, w, h) {
                            return Ok(Screenshot { png, note: None });
                        }
                    }
                }
            }
        }
        Ok(Screenshot {
            png: full,
            note: Some(
                "Full-screen screenshot: the window cannot be cropped on this session (Wayland does not tell \
                 applications where their windows are)."
                    .to_string(),
            ),
        })
    }

    fn input_guard(&self, _app: &AppInfo) -> Box<dyn InputGuard> {
        Box::new(NoGuard)
    }

    fn takeover_support(&self) -> Result<(), TakeoverError> {
        x11::support()
    }

    fn frame(&self, el: &AtspiRef) -> BackendResult<Option<Rect>> {
        let bus = self.bus()?;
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
        window: &WindowInfo<AtspiRef>,
    ) -> Result<Box<dyn Takeover>, TakeoverError> {
        let bus = self.bus().map_err(|e| TakeoverError::failed(e.message))?;
        Ok(Box::new(x11::begin(bus, window)?))
    }
}
