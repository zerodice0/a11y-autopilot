//! Takeover on macOS: real keyboard and pointer input in a target app.
//!
//! A takeover starts with the banner (a child process, see `crate::banner`),
//! then notes which app is in front and where the pointer is, and brings the
//! target app to the front with its window raised and made the key window. When
//! the app does not make the window its key window, the takeover does not start
//! (`activation_failed`): the first click would only activate the window and the
//! keys would go to another window. It ends by closing the banner and giving the
//! user back the app that was in front and the pointer position, except where
//! the user has moved on themselves meanwhile.
//!
//! Every input first checks the conditions that make synthetic input unsafe
//! (see [`MacTakeover::ready`]) and sends nothing when one of them fails.

use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;

use super::apps;
use super::ax::{self, scalar, text, AxElement, AxError, Scalar};
use super::input::{frontmost_pid, register_process};
use super::synth::{self, CgPoint, Synth};
use crate::backend::takeover::{Takeover, TakeoverError, TakeoverErrorKind as Kind};
use crate::backend::WindowInfo;
use crate::banner::Banner;
use crate::keys::KeyCombo;
use crate::safety;

/// How long the app's own accessibility request to come to the front may take.
/// An app needs 0.3 to 0.5 seconds for it, and longer while the machine is busy;
/// asking LaunchServices as well (see [`open_bundle`]) is for an app that ignores
/// the request, not for one that is slow.
const AX_FRONT_WAIT: Duration = Duration::from_millis(1500);
/// How long to wait after asking LaunchServices to bring an app to the front.
const OPEN_FRONT_WAIT: Duration = Duration::from_millis(2000);
/// Most notes kept for the end of a takeover.
const MAX_NOTES: usize = 5;
/// How long the target window gets to become the key window of an app that has
/// come to the front.
const KEY_WINDOW_WAIT: Duration = Duration::from_millis(1000);
/// How often the window is raised again while it is not the key window.
const KEY_WINDOW_RAISE_EVERY: Duration = Duration::from_millis(250);
/// How often the app is asked which window is its key window.
const KEY_WINDOW_POLL: Duration = Duration::from_millis(25);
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

/// What the app says about which of its windows is the key window (the one that
/// gets the keys and whose controls react to the first click).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyWindow {
    /// The target window.
    Target,
    /// Another window of the app, or none.
    Other,
    /// The app has no accessibility attribute for it.
    Unreported,
    /// The app did not answer (AXError code).
    Unanswered(AxError),
}

/// Whether two window elements are the same window. Elements are equal when the
/// app hands out the same one; the window server's number for the window settles
/// an app that hands out a new element for every read.
fn same_window(a: &AxElement, b: &AxElement) -> bool {
    a == b || matches!((a.window_number(), b.window_number()), (Some(x), Some(y)) if x == y)
}

/// Which window the app reports as its key window.
///
/// This is `AXFocusedWindow` of the app. The `AXFocused` of the window itself is
/// no use: AppKit leaves it false for every window, the key window included
/// (observed on macOS 27 while `NSWindow.isKeyWindow` was true).
fn key_window(app: &AxElement, target: &AxElement) -> KeyWindow {
    match app.element_attribute_exact("AXFocusedWindow") {
        Ok(Some(focused)) if same_window(&focused, target) => KeyWindow::Target,
        Ok(Some(_)) => KeyWindow::Other,
        // The app has the attribute and no focused window to name: none is key.
        Ok(None) => KeyWindow::Other,
        Err(ax::AX_ERROR_ATTRIBUTE_UNSUPPORTED | ax::AX_ERROR_NOT_IMPLEMENTED) => {
            KeyWindow::Unreported
        }
        Err(code) => KeyWindow::Unanswered(code),
    }
}

/// Makes the window the front window of its app, and the app's main window.
fn raise_window(window: &AxElement) {
    let yes = CFBoolean::true_value().as_CFType();
    let _ = window.set_attribute("AXMain", &yes);
    let _ = window.perform("AXRaise");
}

/// Waits until `read` reports the target window as the key window, raising it
/// again every `raise_every` while the app names another window, or none. Returns
/// the last reading: `Target` when the window became the key window, `Unreported`
/// at once (an app without the attribute cannot be waited for), anything else when
/// `limit` ran out.
fn wait_for_key_window(
    limit: Duration,
    raise_every: Duration,
    mut read: impl FnMut() -> KeyWindow,
    mut raise: impl FnMut(),
) -> KeyWindow {
    let deadline = Instant::now() + limit;
    let mut raised = Instant::now();
    loop {
        let reading = read();
        if matches!(reading, KeyWindow::Target | KeyWindow::Unreported)
            || Instant::now() >= deadline
        {
            return reading;
        }
        if reading == KeyWindow::Other && raised.elapsed() >= raise_every {
            raise();
            raised = Instant::now();
        }
        thread::sleep(KEY_WINDOW_POLL);
    }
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
    /// Brings the target app to the front with the target window raised and key.
    /// Without a key window the first click only activates the window and the keys
    /// go to another window, so this fails, and nothing is sent, unless the app
    /// makes the window its key window.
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
        // The window becomes the app's main window first, so that the app makes it
        // the key window when it comes to the front, and again afterwards, for an
        // app whose last key window was another one.
        raise_window(&self.window);
        bring_to_front(self.target_pid).map_err(|m| TakeoverError::new(Kind::Activation, m))?;
        raise_window(&self.window);
        let reading = wait_for_key_window(
            KEY_WINDOW_WAIT,
            KEY_WINDOW_RAISE_EVERY,
            || key_window(&self.app, &self.window),
            || raise_window(&self.window),
        );
        match reading {
            KeyWindow::Target => {}
            KeyWindow::Unreported => self.notes.push(format!(
                "{} does not report which of its windows is the key window, so it was not checked that the window takes the first click and the keys",
                self.target_name
            )),
            KeyWindow::Other => {
                return Err(TakeoverError::new(
                    Kind::Activation,
                    format!(
                        "the window of {} did not become the key window (the app names another window as its key window, or none); nothing was sent",
                        self.target_name
                    ),
                ))
            }
            KeyWindow::Unanswered(code) => {
                return Err(TakeoverError::new(
                    Kind::Activation,
                    format!(
                        "{} did not say which window is its key window (AXError {code}); nothing was sent",
                        self.target_name
                    ),
                ))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// A reader that gives these readings in turn and then repeats the last one.
    fn scripted(readings: Vec<KeyWindow>) -> impl FnMut() -> KeyWindow {
        let mut next = 0;
        move || {
            let reading = readings[next.min(readings.len() - 1)];
            next += 1;
            reading
        }
    }

    const RAISE_EVERY: Duration = Duration::from_millis(5);
    const LONG: Duration = Duration::from_secs(10);
    const SHORT: Duration = Duration::from_millis(60);

    #[test]
    fn a_window_that_is_key_at_once_is_not_raised_again() {
        let raised = Cell::new(0);
        let reading =
            wait_for_key_window(LONG, RAISE_EVERY, scripted(vec![KeyWindow::Target]), || {
                raised.set(raised.get() + 1)
            });
        assert_eq!(reading, KeyWindow::Target);
        assert_eq!(raised.get(), 0);
    }

    #[test]
    fn another_key_window_is_waited_out_and_the_target_is_raised_meanwhile() {
        let raised = Cell::new(0);
        let reading = wait_for_key_window(
            LONG,
            RAISE_EVERY,
            scripted(vec![
                KeyWindow::Other,
                KeyWindow::Other,
                KeyWindow::Unanswered(ax::AX_ERROR_CANNOT_COMPLETE),
                KeyWindow::Target,
            ]),
            || raised.set(raised.get() + 1),
        );
        assert_eq!(reading, KeyWindow::Target);
        assert!(raised.get() >= 1, "the window was not raised");
    }

    #[test]
    fn a_window_that_does_not_become_key_is_reported_as_it_was_last_seen() {
        let raised = Cell::new(0);
        let reading =
            wait_for_key_window(SHORT, RAISE_EVERY, scripted(vec![KeyWindow::Other]), || {
                raised.set(raised.get() + 1)
            });
        assert_eq!(reading, KeyWindow::Other);
        assert!(raised.get() >= 1, "the window was not raised");
    }

    #[test]
    fn an_app_that_does_not_answer_is_waited_for_but_not_pressed() {
        let busy = KeyWindow::Unanswered(ax::AX_ERROR_CANNOT_COMPLETE);
        let raised = Cell::new(0);
        let reading = wait_for_key_window(SHORT, RAISE_EVERY, scripted(vec![busy]), || {
            raised.set(raised.get() + 1)
        });
        assert_eq!(reading, busy);
        assert_eq!(raised.get(), 0);
    }

    #[test]
    fn an_app_without_the_attribute_is_not_waited_for() {
        let reads = Cell::new(0);
        let mut read = scripted(vec![KeyWindow::Unreported, KeyWindow::Target]);
        let reading = wait_for_key_window(
            LONG,
            RAISE_EVERY,
            || {
                reads.set(reads.get() + 1);
                read()
            },
            || {},
        );
        assert_eq!(reading, KeyWindow::Unreported);
        assert_eq!(reads.get(), 1);
    }
}
