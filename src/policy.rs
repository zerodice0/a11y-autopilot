//! Server-owner input settings and per-step secure recipient authorization.

use std::any::Any;
use std::cell::RefCell;
use std::sync::LazyLock;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Takeover {
    #[default]
    Explicit,
    Refuse,
    Fallback,
    Foreground,
    Always,
}

impl Takeover {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Refuse => "refuse",
            Self::Fallback => "fallback",
            Self::Foreground => "foreground",
            Self::Always => "always",
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Policy {
    pub allow_secure_input: bool,
    pub takeover: Takeover,
}

impl Policy {
    pub(crate) fn server() -> Self {
        static POLICY: LazyLock<Policy> = LazyLock::new(|| Policy {
            allow_secure_input: std::env::var_os("A11Y_AUTOPILOT_ALLOW_SECURE_INPUT")
                .is_some_and(|value| value == "1"),
            takeover: match std::env::var("A11Y_AUTOPILOT_TAKEOVER").as_deref() {
                Ok("refuse") => Takeover::Refuse,
                Ok("fallback") => Takeover::Fallback,
                Ok("foreground") => Takeover::Foreground,
                Ok("always") => Takeover::Always,
                _ => Takeover::Explicit,
            },
        });
        *POLICY
    }
}

pub(crate) const TAKEOVER_REFUSAL: &str =
    "the server owner's takeover policy forbids this action; nothing was sent";
pub(crate) const SECURE_UNCONFIRMED: &str =
    "Input was sent to the explicit password field, but a length-only check could not confirm the edit.";

// Native input sessions are type-erased. Give their synchronous final recipient
// checks the exact typed handle authorized by the engine, never a blanket opt-out.
thread_local! {
    static RECIPIENT: RefCell<Option<Box<dyn Any>>> = const { RefCell::new(None) };
}

pub(crate) fn with_secure_recipient<E: Clone + 'static, T>(element: &E, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Box<dyn Any>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            RECIPIENT.replace(self.0.take());
        }
    }
    let _restore = Restore(RECIPIENT.replace(Some(Box::new(element.clone()))));
    run()
}

pub(crate) fn secure_recipient<E: PartialEq + 'static>(element: &E) -> Option<bool> {
    RECIPIENT.with_borrow(|recipient| {
        recipient.as_ref()?.downcast_ref::<E>().map(|expected| expected == element)
    })
}

pub(crate) fn has_secure_recipient<E: 'static>() -> bool {
    RECIPIENT.with_borrow(|recipient| recipient.as_ref().is_some_and(|el| el.is::<E>()))
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct IdleWait {
    pub quiet: Duration,
    pub timeout: Duration,
}
