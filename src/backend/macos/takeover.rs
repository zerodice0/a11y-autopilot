//! Takeover on macOS: real keyboard and pointer input in a target app.
//!
//! A takeover starts with the banner (a child process, see `crate::banner`),
//! then notes which app is in front and where the pointer is, and brings the
//! target app to the front with its window raised and made the key window. When
//! the app reports a different key window, the takeover does not start: keys
//! would go there. A screen takeover leaves the front app alone and checks the
//! real destination before dispatching input. Both end by closing the banner and giving the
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
use objc2_app_kit::NSPopUpMenuWindowLevel;

use super::apps;
use super::ax::{self, scalar, text, AxElement, AxError, Scalar};
use super::background::{banner_visible, current_window, pointer_window_at};
use super::input::{frontmost_pid, register_process};
use super::synth::{self, CgPoint, Route, Synth};
use crate::backend::takeover::{
    Button, ClickOpts, DragOpts, GestureKey, InputSession, SessionTarget, StopCheck, TakeoverError,
    TakeoverErrorKind as Kind,
};
use crate::banner::Banner;
use crate::keys::{KeyCombo, Modifiers};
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
const POINTER_WINDOW_WAIT: Duration = Duration::from_millis(500);
const POINTER_WINDOW_POLL: Duration = Duration::from_millis(5);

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

pub(super) fn secure_input_error() -> TakeoverError {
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
        thread::sleep(Duration::from_millis(2));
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
pub(super) fn bring_to_front(pid: u32) -> Result<(), String> {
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
pub(super) enum KeyWindow {
    /// The target window.
    Target,
    /// Another window of the app.
    Other,
    /// The app exposes AXFocusedWindow but currently has no value for it.
    Missing,
    /// The app has no accessibility attribute for it.
    Unreported,
    /// The app did not answer (AXError code).
    Unanswered(AxError),
}

/// Whether two window elements are the same window. Elements are equal when the
/// app hands out the same one; the window server's number for the window settles
/// an app that hands out a new element for every read.
pub(super) fn same_window(a: &AxElement, b: &AxElement) -> bool {
    a == b || matches!((a.window_number(), b.window_number()), (Some(x), Some(y)) if x == y)
}

/// Which window the app reports as its key window.
///
/// This is `AXFocusedWindow` of the app. The `AXFocused` of the window itself is
/// no use: AppKit leaves it false for every window, the key window included
/// (observed on macOS 27 while `NSWindow.isKeyWindow` was true).
pub(super) fn key_window(app: &AxElement, target: &AxElement) -> KeyWindow {
    match app.element_attribute_exact("AXFocusedWindow") {
        Ok(Some(focused)) if same_window(&focused, target) => KeyWindow::Target,
        Ok(Some(_)) => KeyWindow::Other,
        Ok(None) => KeyWindow::Missing,
        Err(ax::AX_ERROR_ATTRIBUTE_UNSUPPORTED | ax::AX_ERROR_NOT_IMPLEMENTED) => {
            KeyWindow::Unreported
        }
        Err(code) => KeyWindow::Unanswered(code),
    }
}

/// Makes the window the front window of its app, and the app's main window.
pub(super) fn raise_window(window: &AxElement) {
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
        if matches!(reading, KeyWindow::Other | KeyWindow::Missing)
            && raised.elapsed() >= raise_every
        {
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

struct TargetWindow {
    pid: u32,
    number: Option<u32>,
    name: String,
    app: AxElement,
    window: AxElement,
}

struct Guard {
    target: Option<TargetWindow>,
    banner: Option<Banner>,
    /// Where the last pointer event left the pointer.
    last_cursor: Option<CgPoint>,
    notes: Vec<String>,
}

pub struct MacTakeover {
    guard: Guard,
    previous_front: Option<PreviousApp>,
    previous_cursor: Option<CgPoint>,
    synth: Synth,
    ended: bool,
}

/// Starts a banner-backed takeover of a window or the current screen.
pub fn begin(target: SessionTarget<'_, AxElement>) -> Result<MacTakeover, TakeoverError> {
    support()?;
    if synth::secure_input_blocked() {
        return Err(secure_input_error());
    }
    let mut synth = Synth::new().map_err(TakeoverError::failed)?;
    let front = frontmost_pid().ok_or_else(|| {
        TakeoverError::failed("the frontmost app cannot be determined; nothing was sent")
    })?;
    let target = match target {
        SessionTarget::Window(window) => {
            synth.remote = super::remote_screen::RemoteScreen::for_app(&window.app);
            if safety::forbidden_reason(&window.app).is_some() {
                return Err(obstructed(&window.app.name, "is the target"));
            }
            synth.remote.check(&window.element)?;
            let app = AxElement::application(window.app.pid);
            app.set_timeout(0.25);
            Some(TargetWindow {
                pid: window.app.pid,
                number: window.element.window_number(),
                name: window.app.name.clone(),
                app,
                window: window.element.clone(),
            })
        }
        SessionTarget::Screen => {
            check_app(front, "is in front")?;
            let app = AxElement::application(front);
            app.set_timeout(0.25);
            check_focused_element(&app)?;
            None
        }
    };
    let previous_front = target
        .as_ref()
        .filter(|target| target.pid != front)
        .map(|_| PreviousApp {
            pid: front,
            name: app_name(front),
        });
    let banner = Banner::start().map_err(|m| TakeoverError::new(Kind::Banner, m))?;
    let mut takeover = MacTakeover {
        guard: Guard {
            target,
            banner: Some(banner),
            last_cursor: None,
            notes: Vec::new(),
        },
        previous_front,
        previous_cursor: synth::cursor_position(),
        synth,
        ended: false,
    };
    if let Some(target) = &takeover.guard.target {
        target.bring_to_front(&mut takeover.guard.notes)?;
    }
    let deadline = Instant::now() + POINTER_WINDOW_WAIT;
    while !takeover.guard.visible_banner() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(hidden_banner());
        }
        thread::sleep(left.min(POINTER_WINDOW_POLL));
    }
    Ok(takeover)
}

impl TargetWindow {
    /// Brings the target app to the front with the target window raised and key.
    /// Without a key window the first click only activates the window and the keys
    /// go to another window, so this fails, and nothing is sent, unless the app
    /// makes the window its key window.
    fn bring_to_front(&self, notes: &mut Vec<String>) -> Result<(), TakeoverError> {
        if frontmost_pid() == Some(self.pid)
            && key_window(&self.app, &self.window) == KeyWindow::Target
            && self.front_window()
        {
            return Ok(());
        }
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
        bring_to_front(self.pid).map_err(|m| TakeoverError::new(Kind::Activation, m))?;
        if key_window(&self.app, &self.window) == KeyWindow::Target && self.front_window() {
            return Ok(());
        }
        raise_window(&self.window);
        let reading = wait_for_key_window(
            KEY_WINDOW_WAIT,
            KEY_WINDOW_RAISE_EVERY,
            || key_window(&self.app, &self.window),
            || raise_window(&self.window),
        );
        match reading {
            KeyWindow::Target => {}
            KeyWindow::Unreported | KeyWindow::Missing if self.front_window() => notes.push(format!(
                "{} does not report a key window; the target is the foremost window of the app",
                self.name
            )),
            KeyWindow::Unreported | KeyWindow::Missing => {
                return Err(TakeoverError::new(Kind::Activation, format!(
                    "{} did not report a key window and the target is not its foremost window; nothing was sent",
                    self.name
                )));
            }
            KeyWindow::Other => {
                return Err(TakeoverError::new(
                    Kind::Activation,
                    format!(
                        "the window of {} did not become the key window (the app names another window as its key window); nothing was sent",
                        self.name
                    ),
                ))
            }
            KeyWindow::Unanswered(code) => {
                return Err(TakeoverError::new(
                    Kind::Activation,
                    format!(
                        "{} did not say which window is its key window (AXError {code}); nothing was sent",
                        self.name
                    ),
                ))
            }
        }
        // AX can report a key window before WindowServer has reordered it.
        // Skip the grace period only after WindowServer also sees it in front.
        let deadline = Instant::now() + Duration::from_millis(30);
        while !self.front_window() && Instant::now() < deadline {
            thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(5)),
            );
        }
        Ok(())
    }

    fn front_window(&self) -> bool {
        self.number.is_some_and(|number| {
            super::background::onscreen_windows().is_some_and(|windows| {
                windows
                    .iter()
                    .find(|window| window.pid == self.pid && window.layer == 0)
                    .is_some_and(|window| window.number == number)
            })
        })
    }
}

fn obstructed(app: &str, context: &str) -> TakeoverError {
    TakeoverError::new(
        Kind::Obstructed,
        format!(
            "{app} {context} ({}); nothing was sent",
            safety::FORBIDDEN_REASON
        ),
    )
}

fn check_app(pid: u32, context: &str) -> Result<(), TakeoverError> {
    if let Some(app) = apps::app_info(pid, String::new()) {
        if safety::forbidden_reason(&app).is_some() {
            return Err(obstructed(&app.name, context));
        }
    }
    Ok(())
}

pub(super) fn check_focused_element(app: &AxElement) -> Result<(), TakeoverError> {
    let focused = app
        .element_attribute("AXFocusedUIElement")
        .map_err(|code| {
            TakeoverError::failed(format!(
            "cannot tell which element has the keyboard focus (AXError {code}); nothing was sent"
        ))
        })?;
    focused.as_ref().map_or(Ok(()), check_focus)
}

pub(super) fn check_focus(focused: &AxElement) -> Result<(), TakeoverError> {
    let subrole = focused.attribute("AXSubrole").map_err(|code| {
        TakeoverError::failed(format!(
            "cannot read the focused element (AXError {code}); nothing was sent"
        ))
    })?;
    if text(&subrole).as_deref() == Some("AXSecureTextField")
        && crate::policy::secure_recipient(focused) != Some(true)
    {
        return Err(TakeoverError::new(
            Kind::SecureField,
            "the focused element is a password field; nothing was sent",
        ));
    }
    Ok(())
}

pub(super) fn check_secure_recipient(app: &AxElement) -> Result<(), TakeoverError> {
    if !crate::policy::has_secure_recipient::<AxElement>() {
        return Ok(());
    }
    let focused = app.element_attribute("AXFocusedUIElement").ok().flatten();
    if focused.as_ref().is_some_and(|el| {
        crate::policy::secure_recipient(el) == Some(true)
            && super::value::is_secure(el).is_ok_and(|secure| secure)
    }) {
        return Ok(());
    }
    Err(TakeoverError::new(
        Kind::SecureField,
        "the explicit password field does not have keyboard focus; nothing was sent",
    ))
}

pub(super) fn on_screen(displays: &[synth::CgRect], at: CgPoint) -> Result<(), TakeoverError> {
    if !synth::on_a_display(displays, at.x, at.y) {
        Err(TakeoverError::new(
            Kind::Offscreen,
            format!(
                "the point ({:.0}, {:.0}) is not on any screen; nothing was sent",
                at.x, at.y,
            ),
        ))
    } else {
        Ok(())
    }
}

enum PointerHit {
    Target,
    Covered(u32),
    Empty,
}

fn ax_hit(at: CgPoint) -> Option<AxElement> {
    register_process();
    super::screen_ax_hit(at.x, at.y, 0.2).ok().flatten()
}

fn own_popup(mut hit: AxElement, pid: u32) -> bool {
    for _ in 0..12 {
        if hit.pid() != Some(pid) {
            return false;
        }
        let role = text(&hit.attribute("AXRole").ok().flatten());
        if matches!(
            role.as_deref(),
            Some("AXMenu" | "AXMenuItem" | "AXPopover" | "AXSheet")
        ) {
            return true;
        }
        let Some(parent) = hit.element_attribute("AXParent").ok().flatten() else {
            return false;
        };
        hit = parent;
    }
    false
}

impl TargetWindow {
    fn pointer_hit(&self, at: CgPoint) -> Result<PointerHit, TakeoverError> {
        let Some((number, pid)) = pointer_window_at(at)? else {
            return Ok(PointerHit::Empty);
        };
        if pid == self.pid
            && (Some(number) == self.number
                || current_window(number).is_some_and(|w| w.layer == NSPopUpMenuWindowLevel as i32)
                || ax_hit(at).is_some_and(|hit| own_popup(hit, pid)))
        {
            Ok(PointerHit::Target)
        } else {
            Ok(PointerHit::Covered(pid))
        }
    }

    fn require_pointer_hit(&self, at: CgPoint, hit: PointerHit) -> Result<(), TakeoverError> {
        let message = match hit {
            PointerHit::Target => return Ok(()),
            PointerHit::Covered(pid) => {
                check_app(pid, "has a window under the pointer")?;
                let cover = app_name(pid);
                format!(
                    "{cover} covers the target window of {} at ({:.0}, {:.0}); no input was sent to that window",
                    self.name, at.x, at.y
                )
            }
            PointerHit::Empty => format!(
                "the target window of {} is not at ({:.0}, {:.0}); no pointer input was sent there",
                self.name, at.x, at.y
            ),
        };
        Err(TakeoverError::new(Kind::Occluded, message))
    }
}

fn hidden_banner() -> TakeoverError {
    TakeoverError::new(
        Kind::Banner,
        "the takeover banner is not visible on every screen; nothing is sent without it",
    )
}

impl Guard {
    fn visible_banner(&mut self) -> bool {
        self.banner
            .as_mut()
            .is_some_and(|banner| banner.is_running() && banner.pid().is_some_and(banner_visible))
    }

    fn ready(&mut self, expected_front: Option<u32>, keyboard: bool) -> Result<u32, TakeoverError> {
        if !self.visible_banner() {
            return Err(hidden_banner());
        }
        if synth::secure_input_blocked() {
            return Err(secure_input_error());
        }
        let front = frontmost_pid().ok_or_else(|| {
            TakeoverError::failed("the frontmost app cannot be determined; nothing was sent")
        })?;
        let keyboard_app = super::background::keyboard_pid().unwrap_or(front);
        if let Some(target) = &self.target {
            if front != target.pid {
                return Err(TakeoverError::new(
                    Kind::FocusLost,
                    format!(
                        "{} is in front, not {}; nothing was sent",
                        app_name(front),
                        target.name
                    ),
                ));
            }
            if keyboard {
                let target_focused = match key_window(&target.app, &target.window) {
                    KeyWindow::Target => true,
                    KeyWindow::Unreported | KeyWindow::Missing => target.front_window(),
                    KeyWindow::Other | KeyWindow::Unanswered(_) => false,
                };
                if keyboard_app != front || !target_focused {
                    return Err(TakeoverError::new(
                        Kind::FocusLost,
                        "another window took the keyboard focus; nothing was sent",
                    ));
                }
                check_focused_element(&target.app)?;
                check_secure_recipient(&target.app)?;
            }
        } else {
            if expected_front.is_some_and(|pid| keyboard_app != pid) {
                return Err(TakeoverError::new(
                    Kind::FocusLost,
                    "the frontmost app changed during keyboard input",
                ));
            }
            check_app(front, "is in front")?;
            check_app(keyboard_app, "has keyboard focus")?;
            let app = AxElement::application(keyboard_app);
            app.set_timeout(0.25);
            check_focused_element(&app)?;
        }
        Ok(keyboard_app)
    }

    fn wait_for_pointer_window(
        &self,
        at: CgPoint,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        let Some(target) = &self.target else {
            return Ok(());
        };
        let deadline = Instant::now() + POINTER_WINDOW_WAIT;
        loop {
            synth::check_stop(stop)?;
            let hit = target.pointer_hit(at)?;
            let left = deadline.saturating_duration_since(Instant::now());
            if matches!(hit, PointerHit::Target) || left.is_zero() {
                return target.require_pointer_hit(at, hit);
            }
            thread::sleep(left.min(POINTER_WINDOW_POLL));
        }
    }

    fn pointer(&mut self, at: CgPoint, warn: bool) -> Result<(), TakeoverError> {
        let hit = ax_hit(at).and_then(|hit| hit.pid());
        if let Some(pid) = hit {
            check_app(pid, "is under the pointer")?;
            if warn {
                if let Some(target) = &self.target {
                    if pid != target.pid && self.notes.len() < MAX_NOTES {
                        self.notes.push(format!(
                            "the element at ({:.0}, {:.0}) belongs to {}, not {}",
                            at.x,
                            at.y,
                            app_name(pid),
                            target.name
                        ));
                    }
                }
            }
        } else {
            // Self-drawn apps can have no AX hit. Do not treat lack of AX
            // coverage as proof the pointer is clear of a protected window.
            let windows = super::background::onscreen_windows().ok_or_else(|| {
                TakeoverError::failed(
                    "cannot determine what is under the pointer; nothing was sent",
                )
            })?;
            for window in windows.into_iter().filter(|w| w.rect.contains(at.x, at.y)) {
                check_app(window.pid, "has a window under the pointer")?;
            }
        }
        Ok(())
    }

    fn before(
        &mut self,
        at: Option<CgPoint>,
        displays: &[synth::CgRect],
        front: Option<u32>,
        require_target: bool,
    ) -> Result<(), TakeoverError> {
        self.ready(front, at.is_none())?;
        if let Some(at) = at {
            on_screen(displays, at)?;
            self.pointer(at, !require_target && self.last_cursor != Some(at))?;
            if let Some(target) = self.target.as_ref().filter(|_| require_target) {
                target.require_pointer_hit(at, target.pointer_hit(at)?)?;
            }
            self.last_cursor = Some(at);
        }
        Ok(())
    }
}

impl InputSession for MacTakeover {
    fn click(
        &mut self,
        x: f64,
        y: f64,
        opts: &ClickOpts,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        let at = CgPoint { x, y };
        let displays = synth::display_bounds();
        on_screen(&displays, at)?;
        let front = self.guard.ready(None, !opts.keys.is_empty())?;
        self.guard.wait_for_pointer_window(at, stop)?;
        if !opts.keys.is_empty() {
            self.guard.pointer(at, false)?;
        }
        self.synth.click(
            Route::Hid,
            at,
            opts,
            self.guard.target.is_some(),
            stop,
            &mut |at| {
                self.guard
                    .before(at, &displays, at.is_none().then_some(front), true)
            },
        )
    }

    fn move_to(&mut self, x: f64, y: f64, stop: &mut StopCheck<'_>) -> Result<(), TakeoverError> {
        let at = CgPoint { x, y };
        let displays = synth::display_bounds();
        on_screen(&displays, at)?;
        self.guard.wait_for_pointer_window(at, stop)?;
        self.guard.before(Some(at), &displays, None, true)?;
        self.synth.move_to(Route::Hid, at)
    }

    fn drag(
        &mut self,
        path: &[(f64, f64)],
        opts: &DragOpts,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        let displays = synth::display_bounds();
        let front = self.guard.ready(None, !opts.keys.is_empty())?;
        let first = path.first().map(|&(x, y)| CgPoint { x, y });
        if let Some(first) = first {
            on_screen(&displays, first)?;
            self.guard.wait_for_pointer_window(first, stop)?;
        }
        for &(x, y) in path {
            let at = CgPoint { x, y };
            on_screen(&displays, at)?;
            self.guard.pointer(at, false)?;
        }
        self.synth.drag(Route::Hid, path, opts, stop, &mut |at| {
            self.guard
                .before(at, &displays, at.is_none().then_some(front), at == first)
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
    ) -> Result<(), TakeoverError> {
        let displays = synth::display_bounds();
        let at = CgPoint { x, y };
        on_screen(&displays, at)?;
        self.guard.wait_for_pointer_window(at, stop)?;
        self.synth
            .scroll(Route::Hid, at, (dx, dy), modifiers, stop, &mut |at| {
                self.guard.before(at, &displays, None, true)
            })
    }

    fn key(
        &mut self,
        combo: &KeyCombo,
        hold: Duration,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        let front = self.guard.ready(None, true)?;
        self.synth.press(Route::Hid, combo, hold, stop, &mut |at| {
            self.guard.before(at, &[], Some(front), false)
        })
    }

    fn hold_keys(
        &mut self,
        combos: &[KeyCombo],
        hold: Duration,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        let front = self.guard.ready(None, true)?;
        self.synth.press_many(Route::Hid, combos, hold, stop, &mut |at| {
            self.guard.before(at, &[], Some(front), false)
        })
    }

    fn gesture_check(&mut self) -> Result<(), TakeoverError> {
        self.guard.ready(None, true)?;
        if let (Some(expected), Some(now)) = (self.guard.last_cursor.or(self.previous_cursor), synth::cursor_position()) {
            if (expected.x - now.x).abs() > CURSOR_TOLERANCE || (expected.y - now.y).abs() > CURSOR_TOLERANCE {
                return Err(TakeoverError::new(Kind::Stopped, "the user moved the pointer"));
            }
        }
        Ok(())
    }

    fn gesture_move(&mut self, x: f64, y: f64, stop: &mut StopCheck<'_>) -> Result<(), TakeoverError> {
        let at = CgPoint { x, y };
        let displays = synth::display_bounds();
        on_screen(&displays, at)?;
        self.guard.wait_for_pointer_window(at, stop)?;
        self.guard.before(Some(at), &displays, None, true)?;
        self.synth.gesture_move(at, stop)
    }

    fn gesture_button(&mut self, button: Button, down: bool, stop: &mut StopCheck<'_>) -> Result<(), TakeoverError> {
        synth::check_stop(stop)?;
        let displays = synth::display_bounds();
        self.synth.gesture_button(button, down, synth::cursor_position(), &mut |at| {
            self.guard.before(at, &displays, None, true)
        })
    }

    fn gesture_key(&mut self, key: GestureKey, down: bool) -> Result<(), TakeoverError> {
        self.synth.gesture_key(key, down, &mut |at| self.guard.before(at, &[], None, true))
    }

    fn gesture_release(&mut self) -> Result<(), TakeoverError> {
        self.synth.gesture_release();
        Ok(())
    }

    fn type_text(&mut self, text: &str) -> Result<(), TakeoverError> {
        let front = self.guard.ready(None, true)?;
        self.synth.type_text(Route::Hid, text, &mut |at| {
            self.guard.before(at, &[], Some(front), false)
        })
    }

    fn keep_in_front(&mut self) {
        self.previous_front = None;
    }

    fn end(&mut self) -> Vec<String> {
        if self.ended {
            return Vec::new();
        }
        self.ended = true;
        self.synth.gesture_release();
        let mut problems = std::mem::take(&mut self.guard.notes);
        if let Some(mut banner) = self.guard.banner.take() {
            banner.stop();
        }
        // The app that was in front comes back only if the target app is still in
        // front: otherwise the user (or the app) has moved on, and that is theirs.
        if let Some(previous) = self.previous_front.take() {
            if frontmost_pid() == self.guard.target.as_ref().map(|target| target.pid) {
                if let Err(e) = bring_to_front(previous.pid) {
                    problems.push(format!(
                        "could not put {} back in front: {e}",
                        previous.name
                    ));
                }
            }
        }
        // The pointer goes back only if it is where the last click left it.
        if let (Some(before), Some(left)) = (self.previous_cursor, self.guard.last_cursor) {
            let untouched = synth::cursor_position()
                .map(|now| {
                    (now.x - left.x).abs() <= CURSOR_TOLERANCE
                        && (now.y - left.y).abs() <= CURSOR_TOLERANCE
                })
                .unwrap_or(false);
            if untouched {
                if let Err(code) = synth::restore_cursor(before) {
                    problems.push(format!(
                        "Quartz could not restore the pointer (error {code})"
                    ));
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
        // No interval: one late wakeup must not use up the limit before a raise.
        let reading = wait_for_key_window(
            SHORT,
            Duration::ZERO,
            scripted(vec![KeyWindow::Other]),
            || raised.set(raised.get() + 1),
        );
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
