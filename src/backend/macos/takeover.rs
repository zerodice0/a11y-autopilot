//! Takeover on macOS: real keyboard and pointer input in a target app.
//!
//! A takeover starts with the banner (a child process, see `crate::banner`),
//! then notes which app is in front and where the pointer is, and brings the
//! target app to the front with its window raised. It ends by closing the banner
//! and giving the user back the app that was in front and the pointer position,
//! except where the user has moved on themselves meanwhile.
//!
//! Every input first checks the conditions that make synthetic input unsafe
//! (see [`MacTakeover::ready`]) and sends nothing when one of them fails.

use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;

use super::apps;
use super::ax::{self, scalar, text, AxElement, Scalar};
use super::input::{frontmost_pid, register_process};
use super::synth::{self, CgPoint, Synth};
use crate::backend::takeover::{Takeover, TakeoverError, TakeoverErrorKind as Kind};
use crate::backend::WindowInfo;
use crate::banner::Banner;
use crate::keys::KeyCombo;
use crate::safety;

/// How long the app's own accessibility request to come to the front may take.
const AX_FRONT_WAIT: Duration = Duration::from_millis(400);
/// How long to wait after asking LaunchServices to bring an app to the front.
const OPEN_FRONT_WAIT: Duration = Duration::from_millis(2000);
/// Most notes kept for the end of a takeover.
const MAX_NOTES: usize = 5;
/// How long the target window gets to become the key window of an app that has
/// just come to the front, and how long after a second attempt.
const KEY_WINDOW_SHORT_WAIT: Duration = Duration::from_millis(300);
const KEY_WINDOW_WAIT: Duration = Duration::from_millis(700);
/// How far the pointer may be from where the takeover left it and still be
/// taken for untouched, in points.
const CURSOR_TOLERANCE: f64 = 3.0;

/// Whether synthetic input can work for this process at all.
pub fn support() -> Result<(), TakeoverError> {
    if !ax::is_process_trusted() {
        return Err(TakeoverError::unavailable(
            "Accessibility access is not granted to the app that launched this server (System Settings > Privacy & Security > Accessibility); it is needed to send keyboard and pointer input",
        ));
    }
    if !synth::post_access_granted() {
        return Err(TakeoverError::unavailable(
            "this process is not allowed to post keyboard and pointer events (System Settings > Privacy & Security > Accessibility)",
        ));
    }
    Ok(())
}

fn app_name(pid: u32) -> String {
    apps::app_info(pid, String::new())
        .map(|a| a.name)
        .unwrap_or_else(|| format!("the app with pid {pid}"))
}

fn secure_input_error() -> TakeoverError {
    TakeoverError::new(
        Kind::SecureInput,
        "macOS secure input is on (a password is being typed somewhere, or an app has Secure Keyboard Entry switched on), so a double Esc could not stop this run; nothing was sent",
    )
}

fn wait_until_frontmost(pid: u32, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if frontmost_pid() == Some(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Asks LaunchServices to bring the app to the front, as a click on its Dock icon
/// does (what `open` does). Returns whether the app has a bundle to open.
fn open_bundle(pid: u32) -> bool {
    let Some(bundle) = apps::bundle_path(pid) else {
        return false;
    };
    let _ = Command::new("/usr/bin/open")
        .arg(&bundle)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    true
}

/// Brings an app to the front: by its own accessibility request first, then
/// through LaunchServices.
fn bring_to_front(pid: u32) -> Result<(), String> {
    if frontmost_pid() == Some(pid) {
        return Ok(());
    }
    let app = AxElement::application(pid);
    app.set_timeout(2.0);
    let yes = CFBoolean::true_value().as_CFType();
    if app.set_attribute("AXFrontmost", &yes).is_ok() && wait_until_frontmost(pid, AX_FRONT_WAIT) {
        return Ok(());
    }
    if open_bundle(pid) && wait_until_frontmost(pid, OPEN_FRONT_WAIT) {
        return Ok(());
    }
    Err(format!("{} did not come to the front", app_name(pid)))
}

/// The app that was in front before the takeover.
struct PreviousApp {
    pid: u32,
    name: String,
}

pub struct MacTakeover {
    target_pid: u32,
    target_name: String,
    app: AxElement,
    window: AxElement,
    banner: Option<Banner>,
    previous_front: Option<PreviousApp>,
    previous_cursor: Option<CgPoint>,
    /// Where the last click left the pointer; `None` while the pointer is untouched.
    last_cursor: Option<CgPoint>,
    synth: Synth,
    /// Things that went less well than hoped, reported when the takeover ends.
    notes: Vec<String>,
    ended: bool,
}

/// Starts a takeover in the app of `window`. Nothing stays changed when it fails.
pub fn begin(window: &WindowInfo<AxElement>) -> Result<MacTakeover, TakeoverError> {
    support()?;
    if synth::secure_input_enabled() {
        return Err(secure_input_error());
    }
    let synth = Synth::new().map_err(TakeoverError::failed)?;
    let target_pid = window.app.pid;
    let Some(front) = frontmost_pid() else {
        return Err(TakeoverError::failed(
            "the frontmost app cannot be determined, so it could not be put back afterwards; nothing was sent",
        ));
    };
    let banner = Banner::start().map_err(|m| TakeoverError::new(Kind::Banner, m))?;

    let app = AxElement::application(target_pid);
    app.set_timeout(2.0);
    let mut takeover = MacTakeover {
        target_pid,
        target_name: window.app.name.clone(),
        app,
        window: window.element.clone(),
        banner: Some(banner),
        previous_front: (front != target_pid).then(|| PreviousApp {
            pid: front,
            name: app_name(front),
        }),
        previous_cursor: synth::cursor_position(),
        last_cursor: None,
        synth,
        notes: Vec::new(),
        ended: false,
    };
    // On failure `takeover` is dropped here, which closes the banner again.
    takeover.bring_target_to_front()?;
    Ok(takeover)
}

impl MacTakeover {
    /// Whether the target window is the key window (the one that gets the keys and
    /// whose controls react to the first click). `None` when the app does not say.
    fn window_is_key(&self) -> Option<bool> {
        let values = self.window.attributes(&["AXFocused"]).ok()?;
        match values[0].as_ref().and_then(scalar) {
            Some(Scalar::Bool(b)) => Some(b),
            Some(Scalar::Number(n)) => Some(n != 0.0),
            _ => None,
        }
    }

    fn wait_until_key_window(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            match self.window_is_key() {
                // An app that does not report it cannot be waited for.
                Some(false) => {}
                _ => return true,
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Makes the target window the front window of its app.
    fn raise_window(&self) {
        let yes = CFBoolean::true_value().as_CFType();
        let _ = self.window.set_attribute("AXMain", &yes);
        let _ = self.window.perform("AXRaise");
    }

    /// Brings the target app to the front with the target window raised and key.
    /// Without a key window the first click only activates the window.
    fn bring_target_to_front(&mut self) -> Result<(), TakeoverError> {
        // A minimized window has to come back before it can be raised.
        if let Ok(Some(cf)) = self.window.attribute("AXMinimized") {
            let minimized = match scalar(&cf) {
                Some(Scalar::Bool(b)) => b,
                Some(Scalar::Number(n)) => n != 0.0,
                _ => false,
            };
            if minimized {
                let no = CFBoolean::false_value().as_CFType();
                let _ = self.window.set_attribute("AXMinimized", &no);
            }
        }
        // The window becomes the app's main window first, so that the app has it
        // to make key when it comes to the front.
        self.raise_window();
        bring_to_front(self.target_pid).map_err(|m| TakeoverError::new(Kind::Activation, m))?;
        self.raise_window();
        if !self.wait_until_key_window(KEY_WINDOW_SHORT_WAIT) {
            // In front, but the window is not the key window yet. Opening the app
            // through LaunchServices, as a click on its Dock icon does, makes its
            // main window key.
            if open_bundle(self.target_pid) {
                self.raise_window();
            }
            if !self.wait_until_key_window(KEY_WINDOW_WAIT) {
                self.notes.push(format!(
                    "the window of {} did not become the key window, so its first click may only have activated it",
                    self.target_name
                ));
            }
        }
        // Let the window server finish reordering before the first event.
        thread::sleep(Duration::from_millis(30));
        Ok(())
    }

    /// The checks every input makes first. Fails, and sends nothing, when
    ///
    /// * the banner is gone (the user would not know their pointer is in use),
    /// * secure input is on (the user's Esc Esc could not be seen),
    /// * another app is in front (the keys would go there), or
    /// * for the keyboard: the focused element is a password field.
    fn ready(&mut self, keyboard: bool) -> Result<(), TakeoverError> {
        let banner_up = self.banner.as_mut().is_some_and(Banner::is_running);
        if !banner_up {
            return Err(TakeoverError::new(
                Kind::Banner,
                "the takeover banner is not on screen any more; nothing is sent without it",
            ));
        }
        if synth::secure_input_enabled() {
            return Err(secure_input_error());
        }
        match frontmost_pid() {
            Some(pid) if pid == self.target_pid => {}
            Some(other) => {
                return Err(TakeoverError::new(
                    Kind::FocusLost,
                    format!(
                        "{} is in front, not {}; nothing was sent",
                        app_name(other),
                        self.target_name
                    ),
                ))
            }
            None => {
                return Err(TakeoverError::failed(
                    "the frontmost app cannot be determined; nothing was sent",
                ))
            }
        }
        if keyboard {
            self.check_focused_element()?;
        }
        Ok(())
    }

    fn check_focused_element(&self) -> Result<(), TakeoverError> {
        let focused = match self.app.element_attribute("AXFocusedUIElement") {
            Ok(Some(element)) => element,
            // Nothing is focused: there is no password field to type into.
            Ok(None) => return Ok(()),
            Err(code) => {
                return Err(TakeoverError::failed(format!(
                    "cannot tell which element has the keyboard focus (AXError {code}); nothing was sent"
                )))
            }
        };
        match focused.attributes(&["AXSubrole"]) {
            Ok(v) if text(&v[0]).as_deref() == Some("AXSecureTextField") => {
                Err(TakeoverError::new(
                    Kind::SecureField,
                    "the focused element is a password field; nothing was sent",
                ))
            }
            Ok(_) => Ok(()),
            Err(code) => Err(TakeoverError::failed(format!(
                "cannot read the focused element (AXError {code}); nothing was sent"
            ))),
        }
    }

    /// A click must not land on a password manager or a system security prompt.
    /// Where another app's window covers the point the click goes there, which
    /// is reported with the run's warnings.
    fn check_click_target(&mut self, x: f64, y: f64) -> Result<(), TakeoverError> {
        register_process();
        let system = AxElement::system_wide();
        system.set_timeout(0.5);
        let Ok(Some(hit)) = system.element_at(x, y) else {
            return Ok(());
        };
        let Some(pid) = hit.pid().filter(|&pid| pid != self.target_pid) else {
            return Ok(());
        };
        let name = match apps::app_info(pid, String::new()) {
            Some(app) if safety::forbidden_reason(&app).is_some() => {
                return Err(TakeoverError::new(
                    Kind::Obstructed,
                    format!(
                        "{} is where the click would land ({}); nothing was sent",
                        app.name,
                        safety::FORBIDDEN_REASON
                    ),
                ))
            }
            Some(app) => app.name,
            None => format!("the app with pid {pid}"),
        };
        if self.notes.len() < MAX_NOTES {
            self.notes.push(format!(
                "the element at ({x:.0}, {y:.0}) belongs to {name}, not {}: the click went there",
                self.target_name
            ));
        }
        Ok(())
    }
}

impl Takeover for MacTakeover {
    fn click(&mut self, x: f64, y: f64) -> Result<(), TakeoverError> {
        if !synth::on_a_display(&synth::display_bounds(), x, y) {
            return Err(TakeoverError::new(
                Kind::Offscreen,
                format!("the point ({x:.0}, {y:.0}) is not on any screen; nothing was sent"),
            ));
        }
        self.ready(false)?;
        self.check_click_target(x, y)?;
        let at = CgPoint { x, y };
        self.synth.click(at).map_err(TakeoverError::failed)?;
        self.last_cursor = Some(at);
        Ok(())
    }

    fn key(&mut self, combo: &KeyCombo) -> Result<(), TakeoverError> {
        self.ready(true)?;
        self.synth.press(combo).map_err(TakeoverError::failed)
    }

    fn type_text(&mut self, text: &str) -> Result<(), TakeoverError> {
        self.ready(true)?;
        self.synth.type_text(text).map_err(TakeoverError::failed)
    }

    fn end(&mut self) -> Vec<String> {
        if self.ended {
            return Vec::new();
        }
        self.ended = true;
        let mut problems = std::mem::take(&mut self.notes);
        if let Some(mut banner) = self.banner.take() {
            banner.stop();
        }
        // The app that was in front comes back only if the target app is still in
        // front: otherwise the user (or the app) has moved on, and that is theirs.
        if let Some(previous) = self.previous_front.take() {
            if frontmost_pid() == Some(self.target_pid) {
                if let Err(e) = bring_to_front(previous.pid) {
                    problems.push(format!(
                        "could not put {} back in front: {e}",
                        previous.name
                    ));
                }
            }
        }
        // The pointer goes back only if it is where the last click left it.
        if let (Some(before), Some(left)) = (self.previous_cursor, self.last_cursor) {
            let untouched = synth::cursor_position()
                .map(|now| {
                    (now.x - left.x).abs() <= CURSOR_TOLERANCE
                        && (now.y - left.y).abs() <= CURSOR_TOLERANCE
                })
                .unwrap_or(false);
            if untouched {
                if let Err(e) = self.synth.move_to(before) {
                    problems.push(format!("could not move the pointer back: {e}"));
                }
            }
        }
        problems
    }
}

impl Drop for MacTakeover {
    fn drop(&mut self) {
        self.end();
    }
}
