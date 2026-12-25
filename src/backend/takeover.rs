//! Takeover: sending real keyboard and pointer events.
//!
//! Accessibility actions are the default way to operate an app. Some controls
//! cannot be reached that way (web content without an `AXPress`, custom drawn
//! views, shortcuts, file dialogs), so a plan may ask for synthetic input with
//! `click`, `key` and `type` steps. Synthetic input takes over the user's
//! pointer and keyboard, which is why it is a session with a beginning and an
//! end:
//!
//! * [`Backend::begin_takeover`](super::Backend::begin_takeover) shows a banner
//!   on every screen, remembers the frontmost app and the pointer position,
//!   brings the target app and window to the front and returns a [`InputSession`].
//! * The [`InputSession`] methods send input. Each of them first re-checks that
//!   nothing makes it unsafe (see [`TakeoverErrorKind`]) and sends nothing when
//!   a check fails.
//! * [`InputSession::end`] closes the banner and gives the user back the app in
//!   front and the pointer position.
//!
//! A *background* session ([`Backend::begin_background`](super::Backend::begin_background))
//! has the same methods. It delivers events to the target app only: the user's
//! pointer does not move, their app stays in front and no banner is shown. What
//! has no such route fails with [`TakeoverErrorKind::BackgroundUnavailable`]
//! before anything is sent.
//!
//! The engine owns the session: it begins it at the first step that needs it
//! and ends it when the run ends, however the run ends.

use std::time::Duration;

use crate::keys::{Key, KeyCombo, Modifiers};

/// A rectangle in screen points: global coordinates with the origin at the top
/// left of the primary display, y growing downwards.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn center(&self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x && px < self.x + self.width && py >= self.y && py < self.y + self.height
    }

    /// A rectangle with a visible area.
    pub fn is_usable(&self) -> bool {
        self.width.is_finite() && self.height.is_finite() && self.width > 0.0 && self.height > 0.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TakeoverErrorKind {
    /// This session cannot send synthetic input at all (Wayland, no display,
    /// no permission).
    Unavailable,
    /// The banner that tells the user about the takeover could not be shown or
    /// went away. Nothing is sent without it.
    Banner,
    /// The target app could not be brought to the front.
    Activation,
    /// The system reports secure input: somebody is typing a password, and the
    /// user's Esc Esc could not be noticed.
    SecureInput,
    /// The focused element is a password field.
    SecureField,
    /// Another app is in front of the target app.
    FocusLost,
    /// A password manager or a system security prompt is where the click would land.
    Obstructed,
    /// The requested pointer target is covered or not visible at the point.
    Occluded,
    /// The point to click is not on any screen.
    Offscreen,
    /// This input has no background route; nothing was sent, so it can be sent
    /// again in a takeover.
    BackgroundUnavailable,
    /// The [`StopCheck`] asked to stop. Held keys and buttons were released.
    Stopped,
    /// The platform call failed.
    Failed,
}

impl TakeoverErrorKind {
    /// The failure `reason` reported for the step.
    pub fn reason(self) -> &'static str {
        match self {
            TakeoverErrorKind::Unavailable => "takeover_unavailable",
            TakeoverErrorKind::Banner => "banner_failed",
            TakeoverErrorKind::Activation => "activation_failed",
            TakeoverErrorKind::SecureInput => "secure_input",
            TakeoverErrorKind::SecureField => "secure_field",
            TakeoverErrorKind::FocusLost => "focus_lost",
            TakeoverErrorKind::Obstructed => "obstructed",
            TakeoverErrorKind::Occluded => "occluded",
            TakeoverErrorKind::Offscreen => "offscreen",
            TakeoverErrorKind::BackgroundUnavailable => "background_unavailable",
            TakeoverErrorKind::Stopped => "stopped",
            TakeoverErrorKind::Failed => "input_failed",
        }
    }
}

#[derive(Clone, Debug)]
pub struct TakeoverError {
    pub kind: TakeoverErrorKind,
    pub message: String,
}

impl TakeoverError {
    pub fn new(kind: TakeoverErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(TakeoverErrorKind::Unavailable, message)
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(TakeoverErrorKind::Failed, message)
    }
}

impl std::fmt::Display for TakeoverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TakeoverError {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Button {
    #[default]
    Left,
    Right,
    Middle,
}

/// How to click. `ClickOpts::default()` is one plain left click.
#[derive(Clone, Debug, PartialEq)]
pub struct ClickOpts {
    pub button: Button,
    /// 1 to 3; 2 is a double click.
    pub count: u8,
    pub modifiers: Modifiers,
    /// Further keys held down during the click (e.g. space).
    pub keys: Vec<Key>,
    /// How long the button stays down; zero for an ordinary click. Not combined
    /// with `count` above 1.
    pub hold: Duration,
    /// The caller expects this click to open a menu and picks an item from it.
    /// A menu may take the keyboard of the desktop while it is open, so a
    /// background session refuses a click that would open one without this
    /// ([`TakeoverErrorKind::BackgroundUnavailable`], nothing is sent).
    pub opens_menu: bool,
}

impl Default for ClickOpts {
    fn default() -> Self {
        Self {
            button: Button::Left,
            count: 1,
            modifiers: Modifiers::default(),
            keys: Vec::new(),
            hold: Duration::ZERO,
            opens_menu: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DragOpts {
    pub button: Button,
    pub modifiers: Modifiers,
    /// Further keys held down during the drag (e.g. space).
    pub keys: Vec<Key>,
    /// Time the movement takes in all; zero lets the backend choose.
    pub duration: Duration,
}

/// Called at least every 50 ms while input is held down or paced. `true` means:
/// release everything that is held and return [`TakeoverErrorKind::Stopped`].
pub type StopCheck<'a> = dyn FnMut() -> bool + 'a;

pub type KeySender<'a> = dyn FnMut(&mut StopCheck<'_>) -> Result<(), TakeoverError> + 'a;
pub type KeyTransaction<'a> = dyn FnMut(&mut KeySender<'_>) -> Result<(), TakeoverError> + 'a;

pub type TextSender<'a> = dyn FnMut(&str) -> Result<(), TakeoverError> + 'a;
pub type TextTransaction<'a> = dyn FnMut(&mut TextSender<'_>) -> Result<(), TakeoverError> + 'a;

/// Where a takeover works.
#[derive(Clone, Copy, Debug)]
pub enum SessionTarget<'a, E> {
    /// Brings the window to the front first and puts the previous one back at the end.
    Window(&'a super::WindowInfo<E>),
    /// Leaves the windows as they are: the pointer goes to screen points and the
    /// keys to whatever has the keyboard focus. The checks for forbidden apps and
    /// password fields apply to the window under the point or with the focus.
    Screen,
}

/// One physical key or modifier held by a gesture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GestureKey {
    Key(Key),
    Modifier(Modifiers),
}

impl GestureKey {
    pub fn parse(value: &str) -> Result<Self, String> {
        Modifiers::parse_one(value).map(Self::Modifier).or_else(|_| {
            let combo = KeyCombo::parse(value)?;
            if combo.modifiers.is_empty() {
                Ok(Self::Key(combo.key))
            } else {
                Err("hold each key or modifier in its own gesture step".into())
            }
        })
    }

    pub fn parts(self) -> (Modifiers, Option<Key>) {
        match self {
            Self::Key(key) => (Modifiers::default(), Some(key)),
            Self::Modifier(modifiers) => (modifiers, None),
        }
    }
}

/// Synthetic input for one target. Dropping the session ends it.
/// Points are screen points (see [`Rect`]).
///
/// Each delivery checks that the recipient is safe. Ordinary operations release
/// their input before returning; gesture operations keep it only until
/// `gesture_release`, `end`, or session drop.
pub trait InputSession: Send {
    fn click(
        &mut self,
        x: f64,
        y: f64,
        opts: &ClickOpts,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError>;

    /// Moves the pointer without pressing anything (hover).
    fn move_to(&mut self, x: f64, y: f64, stop: &mut StopCheck<'_>) -> Result<(), TakeoverError>;

    /// Presses the button at the first point, moves through the others and
    /// releases it at the last one. `path` has at least two points.
    fn drag(
        &mut self,
        path: &[(f64, f64)],
        opts: &DragOpts,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError>;

    /// Turns the wheel over a point. Positive `dy` scrolls down, positive `dx`
    /// right, in pixels; a wheel notch counts as 100 pixels, at least one notch
    /// is sent for a delta that is not zero.
    fn scroll(
        &mut self,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        modifiers: Modifiers,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError>;

    /// Presses a key combination: all its keys down, `hold` long, then up.
    fn key(
        &mut self,
        combo: &KeyCombo,
        hold: Duration,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError>;

    /// Holds all chords together, releasing in reverse order on every exit.
    fn hold_keys(
        &mut self,
        _keys: &[KeyCombo],
        _hold: Duration,
        _stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        Err(TakeoverError::new(
            TakeoverErrorKind::BackgroundUnavailable,
            "simultaneous keys are unavailable on this delivery route; nothing was sent",
        ))
    }

    /// Uses the same focus confirmation boundary as a single chord.
    fn hold_keys_transaction(
        &mut self,
        keys: &[KeyCombo],
        hold: Duration,
        run: &mut KeyTransaction<'_>,
    ) -> Result<(), TakeoverError> {
        run(&mut |stop| self.hold_keys(keys, hold, stop))
    }

    /// Checks that a held gesture may continue without sending any input.
    fn gesture_check(&mut self) -> Result<(), TakeoverError> {
        Err(TakeoverError::unavailable("this route cannot maintain held gestures"))
    }

    fn gesture_move(
        &mut self,
        x: f64,
        y: f64,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        self.move_to(x, y, stop)
    }

    fn gesture_button(
        &mut self,
        _button: Button,
        _down: bool,
        _stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        Err(TakeoverError::unavailable("this route cannot hold buttons"))
    }

    fn gesture_key(&mut self, _key: GestureKey, _down: bool) -> Result<(), TakeoverError> {
        Err(TakeoverError::unavailable("this route cannot hold keys"))
    }

    /// Releases held inputs even when the target or its focus is no longer safe.
    fn gesture_release(&mut self) -> Result<(), TakeoverError> {
        Ok(())
    }

    /// Defers sending a key until the plan checks the prepared delivery's focus.
    fn key_transaction(
        &mut self,
        combo: &KeyCombo,
        hold: Duration,
        run: &mut KeyTransaction<'_>,
    ) -> Result<(), TakeoverError> {
        run(&mut |stop| self.key(combo, hold, stop))
    }

    /// Refuses text the route cannot type completely. Called with a step's whole
    /// text before its first piece is typed, so that nothing arrives in part.
    fn check_text(&mut self, _text: &str) -> Result<(), TakeoverError> {
        Ok(())
    }

    /// Types `text` as keyboard events. Any Unicode text is accepted unless
    /// [`check_text`](Self::check_text) refuses it.
    fn type_text(&mut self, text: &str) -> Result<(), TakeoverError>;

    /// Keeps delivery prepared while the engine checks focus between pieces
    /// of a single type step. A piece is sent only when the callback requests it.
    fn type_transaction(&mut self, run: &mut TextTransaction<'_>) -> Result<(), TakeoverError> {
        run(&mut |piece| self.type_text(piece))
    }

    /// Leaves the target in front when the session ends instead of putting the
    /// previous app back (the `activate` step).
    fn keep_in_front(&mut self) {}

    /// Closes the banner and puts back the app that was in front and the
    /// pointer, where the user did not move them meanwhile. Safe to call more
    /// than once. Returns what could not be undone.
    fn end(&mut self) -> Vec<String>;
}

/// The text of the banner. The banner is the same on every platform.
pub const BANNER_TEXT: &str =
    "a11y-autopilot이 마우스와 키보드를 사용 중입니다 · Esc 두 번으로 중단";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_geometry() {
        let r = Rect::new(10.0, 20.0, 100.0, 40.0);
        assert_eq!(r.center(), (60.0, 40.0));
        assert!(r.contains(10.0, 20.0));
        assert!(r.contains(109.9, 59.9));
        assert!(!r.contains(110.0, 40.0), "the far edge is outside");
        assert!(!r.contains(9.9, 40.0));
        assert!(r.is_usable());
        assert!(!Rect::new(0.0, 0.0, 0.0, 10.0).is_usable());
        assert!(!Rect::new(0.0, 0.0, f64::NAN, 10.0).is_usable());
    }
}
