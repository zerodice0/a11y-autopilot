//! Takeover on X11: real keyboard and pointer input through XTest.
//!
//! The banner (a child process, see `crate::banner`) comes first. Then the
//! takeover notes which window is active and where the pointer is, and activates
//! the target's window (`_NET_ACTIVE_WINDOW`). It ends by closing the banner and
//! giving the user back the active window and the pointer position, except where
//! the user has moved on themselves meanwhile.
//!
//! A screen takeover does not activate a window. In both kinds of session,
//! pointer input checks the window it would reach and keyboard input checks
//! for passwords in the window with keyboard focus.

mod capture;
mod guard;
mod input;
mod windows;

use std::fmt::Display;

use super::atspi::{AtspiRef, Bus};
use super::password::{scan_password_fields, PasswordScan};
use crate::backend::takeover::TakeoverError;

pub use capture::capture;
pub use guard::{input_guard, input_watch_support};
pub use input::begin;
pub use windows::{displays, native_frame, native_windows, window_states};

fn x<T, E: Display>(result: Result<T, E>, what: &str) -> Result<T, String> {
    result.map_err(|e| format!("{what}: {e}"))
}

/// Whether synthetic input can work with this X server.
pub fn support() -> Result<(), TakeoverError> {
    windows::Xserver::connect()
        .and_then(|server| server.check_xtest())
        .map_err(TakeoverError::unavailable)
}
