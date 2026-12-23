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
//!   brings the target app and window to the front and returns a [`Takeover`].
//! * The [`Takeover`] methods send input. Each of them first re-checks that
//!   nothing makes it unsafe (see [`TakeoverErrorKind`]) and sends nothing when
//!   a check fails.
//! * [`Takeover::end`] closes the banner and gives the user back the app in
//!   front and the pointer position.
//!
//! The engine owns the session: it begins it at the first step that needs it
//! and ends it when the run ends, however the run ends.

use crate::keys::KeyCombo;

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
    /// The point to click is not on any screen.
    Offscreen,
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
            TakeoverErrorKind::Offscreen => "offscreen",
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

/// One takeover of the pointer and keyboard, from the first synthetic step of a
/// run until the run ends. Dropping it ends it.
pub trait Takeover: Send {
    /// Left click at a point of the screen (see [`Rect`]).
    fn click(&mut self, x: f64, y: f64) -> Result<(), TakeoverError>;

    /// Presses a key combination (all its keys down, then up).
    fn key(&mut self, combo: &KeyCombo) -> Result<(), TakeoverError>;

    /// Types `text` as keyboard events. Any Unicode text is accepted.
    fn type_text(&mut self, text: &str) -> Result<(), TakeoverError>;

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
