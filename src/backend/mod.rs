//! Platform backend abstraction.
//!
//! A backend knows how to enumerate applications and windows, read elements,
//! and send accessibility actions. It can also take over the pointer and the
//! keyboard (see [`takeover`]) for what accessibility cannot reach. It never
//! decides policy: forbidden apps, identity checks, retries and plan semantics
//! live in the engine.

use std::fmt::{self, Debug};
use std::hash::Hash;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod takeover;
pub mod x11_logic;

#[cfg(test)]
pub mod fake;

pub use takeover::{Rect, Takeover, TakeoverError, TakeoverErrorKind};

#[cfg(target_os = "linux")]
pub type PlatformBackend = linux::LinuxBackend;
#[cfg(target_os = "macos")]
pub type PlatformBackend = macos::MacBackend;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("a11y-autopilot supports macOS and Linux only");

/// A running application that can own windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppInfo {
    /// Display name as the user sees it (localized on macOS).
    pub name: String,
    /// macOS bundle identifier when the process lives in an app bundle.
    pub bundle_id: Option<String>,
    /// Executable name of the process.
    pub process: String,
    pub pid: u32,
    /// Further names the app answers to (bundle name, non-localized name, ...).
    pub aliases: Vec<String>,
    /// Backend private data needed to find the app again (the AT-SPI bus name
    /// and root path on Linux); empty where the pid is enough.
    pub handle: String,
}

impl AppInfo {
    /// Stable identifier for display: bundle id when known, else process name.
    pub fn app_id(&self) -> &str {
        self.bundle_id.as_deref().unwrap_or(&self.process)
    }

    /// Whether `filter` selects this app. Exact (case-insensitive) matches on
    /// the name, bundle id, process name or an alias win; otherwise a
    /// case-insensitive substring match on the names is accepted.
    pub fn matches_exact(&self, filter: &str) -> bool {
        let f = filter.trim().to_lowercase();
        self.candidates().any(|c| c.to_lowercase() == f)
    }

    pub fn matches_partial(&self, filter: &str) -> bool {
        let f = filter.trim().to_lowercase();
        !f.is_empty() && self.candidates().any(|c| c.to_lowercase().contains(&f))
    }

    fn candidates(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.name.as_str())
            .chain(self.bundle_id.as_deref())
            .chain(std::iter::once(self.process.as_str()))
            .chain(self.aliases.iter().map(String::as_str))
            .filter(|s| !s.is_empty())
    }
}

/// A top-level window of an application.
#[derive(Clone, Debug)]
pub struct WindowInfo<E> {
    pub element: E,
    pub app: AppInfo,
    pub title: String,
}

/// On/off/mixed state of checkable elements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    Off,
    On,
    Mixed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct States {
    /// `None` when the element is not checkable.
    pub checked: Option<Check>,
    pub selected: bool,
    pub disabled: bool,
    pub focused: bool,
}

/// Everything the engine needs to know about one element.
#[derive(Clone, Debug, Default)]
pub struct NodeInfo {
    /// Normalized role (see [`crate::roles`]).
    pub role: String,
    pub name: Option<String>,
    /// `None` when not read, not available, or withheld (secure fields).
    pub value: Option<String>,
    pub states: States,
    /// Lower-case action names, e.g. `press`.
    pub actions: Vec<String>,
    /// Password-style field: its value is never read and it is never written.
    pub secure: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueRead {
    /// Do not read the value.
    Skip,
    /// Read it only for roles that usually carry one (saves a round trip).
    IfLikely,
    /// Always read it.
    Always,
}

#[derive(Clone, Copy, Debug)]
pub struct ReadOpts {
    pub value: ValueRead,
    pub actions: bool,
    /// Fill `states.checked` for checkable elements even when the value text is
    /// not requested (it can cost an extra read on some platforms).
    pub checked: bool,
}

impl ReadOpts {
    /// Role, name and cheap states only: enough to verify an element's identity.
    pub const IDENTITY: ReadOpts = ReadOpts {
        value: ValueRead::Skip,
        actions: false,
        checked: false,
    };
}

/// Up to `limit` children plus the total number of children.
#[derive(Clone, Debug)]
pub struct Children<E> {
    pub items: Vec<E>,
    pub total: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The element no longer exists.
    Stale,
    /// The element does not support the requested action, attribute or interface.
    Unsupported,
    /// The OS denied accessibility (or capture) access to this process.
    Permission,
    /// The target app did not answer in time.
    Busy,
    Failed,
}

#[derive(Clone, Debug)]
pub struct BackendError {
    pub kind: ErrorKind,
    pub message: String,
}

impl BackendError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
    pub fn stale(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Stale, message)
    }
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unsupported, message)
    }
    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Failed, message)
    }
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BackendError {}

pub type BackendResult<T> = Result<T, BackendError>;

/// Which accessibility action to send.
#[derive(Clone, Copy, Debug)]
pub enum ActionKind<'a> {
    /// The element's default action (`AXPress`, AT-SPI action 0).
    Press,
    /// An action by name (matched case-insensitively, `AX` prefix optional).
    Named(&'a str),
}

/// A value for `setValue`.
#[derive(Clone, Debug, PartialEq)]
pub enum ValueArg {
    Text(String),
    Number(f64),
    Bool(bool),
}

/// An encoded PNG plus an optional remark (e.g. the window crop was not possible).
#[derive(Clone, Debug)]
pub struct Screenshot {
    pub png: Vec<u8>,
    pub note: Option<String>,
}

/// Why a run must stop right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interruption {
    /// The user typed or clicked in the target app.
    UserIntervened,
    /// The user pressed Esc twice in quick succession.
    UserAbort,
}

/// Watches for human input while a plan runs. Created per run, dropped at the end.
pub trait InputGuard: Send {
    /// Called between steps; returns the reason to stop, if any.
    fn poll(&mut self) -> Option<Interruption>;
    /// Conditions that weaken the guard (e.g. missing permission).
    fn warnings(&self) -> Vec<String>;
}

/// Guard for platforms without a way to observe global input.
pub struct NoGuard;

impl InputGuard for NoGuard {
    fn poll(&mut self) -> Option<Interruption> {
        None
    }
    fn warnings(&self) -> Vec<String> {
        Vec::new()
    }
}

/// The platform specific half of the server.
pub trait Backend: Send + Sync + 'static {
    /// Handle to one accessibility element. Equality and hashing must identify
    /// the underlying UI element across separate reads.
    type Element: Clone + Eq + Hash + Debug + Send + Sync + 'static;

    /// Applications that may own windows.
    fn apps(&self) -> BackendResult<Vec<AppInfo>>;

    /// Top-level windows of one application.
    fn windows(&self, app: &AppInfo) -> BackendResult<Vec<WindowInfo<Self::Element>>>;

    /// Reads one element. Secure fields must come back with `secure = true` and
    /// no value, and their value must not even be requested from the toolkit.
    fn read(&self, el: &Self::Element, opts: ReadOpts) -> BackendResult<NodeInfo>;

    /// Returns up to `limit` children (`limit == 0` only counts them).
    fn children(&self, el: &Self::Element, limit: usize) -> BackendResult<Children<Self::Element>>;

    fn perform(&self, el: &Self::Element, action: ActionKind<'_>) -> BackendResult<()>;

    fn set_value(&self, el: &Self::Element, value: &ValueArg) -> BackendResult<()>;

    /// Appends text to the end of an editable text element.
    fn insert_text(&self, el: &Self::Element, text: &str) -> BackendResult<()>;

    fn focus(&self, el: &Self::Element) -> BackendResult<()>;

    fn screenshot(&self, window: &WindowInfo<Self::Element>) -> BackendResult<Screenshot>;

    /// Starts watching for human input while a plan runs against `app`.
    fn input_guard(&self, app: &AppInfo) -> Box<dyn InputGuard>;

    /// Whether synthetic keyboard and pointer input can be sent in this desktop
    /// session. Checked before a plan with `click`, `key` or `type` steps runs,
    /// so that nothing is done when it cannot work.
    fn takeover_support(&self) -> Result<(), TakeoverError> {
        Err(TakeoverError::unavailable(
            "this backend cannot send synthetic input",
        ))
    }

    /// The element's frame on the screen, or `None` when it has none.
    fn frame(&self, _el: &Self::Element) -> BackendResult<Option<Rect>> {
        Ok(None)
    }

    /// Takes over the pointer and keyboard to work in `window` (see
    /// [`takeover`]). Nothing is sent and nothing stays changed when it fails.
    fn begin_takeover(
        &self,
        _window: &WindowInfo<Self::Element>,
    ) -> Result<Box<dyn Takeover>, TakeoverError> {
        Err(TakeoverError::unavailable(
            "this backend cannot send synthetic input",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> AppInfo {
        AppInfo {
            name: "계산기".into(),
            bundle_id: Some("com.apple.calculator".into()),
            process: "Calculator".into(),
            pid: 1,
            aliases: vec!["Calculator".into()],
            handle: String::new(),
        }
    }

    #[test]
    fn app_filter_matches_localized_name_bundle_id_and_process() {
        let a = app();
        assert!(a.matches_exact("계산기"));
        assert!(a.matches_exact("com.apple.calculator"));
        assert!(a.matches_exact("calculator"));
        assert!(!a.matches_exact("calc"));
        assert!(a.matches_partial("calc"));
        assert!(!a.matches_partial(""));
    }
}
