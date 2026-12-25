//! Platform backend abstraction.
//!
//! A backend knows how to enumerate applications and windows, read elements,
//! and send accessibility actions. It can also take over the pointer and the
//! keyboard (see [`takeover`]) for what accessibility cannot reach. It never
//! decides policy: forbidden apps, identity checks, retries and plan semantics
//! live in the engine.

use std::fmt::{self, Debug};
use std::hash::Hash;
use std::ops::Range;
use std::time::{Duration, Instant};

use crate::image::Pixels;
use std::io::Write;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod clipboard_process;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use clipboard_process::CLIPBOARD_PROVIDER;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod takeover;
pub mod x11_logic;

#[cfg(test)]
pub mod fake;

#[derive(Clone, Copy, Default)]
pub enum TextUnit {
    #[default]
    Scalars,
    Utf16,
}

impl TextUnit {
    pub fn of(self, text: &str) -> usize {
        match self {
            Self::Scalars => text.chars().count(),
            Self::Utf16 => text.encode_utf16().count(),
        }
    }
}

pub use takeover::{
    Button, ClickOpts, DragOpts, InputSession, Rect, SessionTarget, StopCheck, TakeoverError,
    TakeoverErrorKind,
};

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

/// Which changes of an element an app that is followed (see
/// [`Backend::follow`]) reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reports {
    #[default]
    All,
    /// Its list of children can change without a report.
    NotChildren,
    /// Nothing reliable, about itself or the elements below it.
    Nothing,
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
    /// True when the backend's live state report says the control is hidden.
    pub hidden: bool,
    /// The native role may be a popup trigger below another control.
    pub popup_trigger: bool,
    pub reports: Reports,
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
    /// A refusal before delivery with a fixed message safe even for secret input.
    pub(crate) preflight: Option<&'static str>,
}

impl BackendError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            preflight: None,
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn unsupported_preflight(hint: &'static str) -> Self {
        Self {
            kind: ErrorKind::Unsupported,
            message: hint.into(),
            preflight: Some(hint),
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

/// One element of a [`Tree`].
#[derive(Clone, Debug)]
pub struct TreeNode<E> {
    pub element: E,
    pub info: NodeInfo,
    pub depth: usize,
    /// Indices into [`Tree::nodes`], in document order.
    pub children: Vec<usize>,
    /// Children that exist but were not collected (node limit or depth limit).
    pub hidden_children: usize,
}

/// A window's elements, `nodes[0]` being the root.
#[derive(Clone, Debug)]
pub struct Tree<E> {
    pub nodes: Vec<TreeNode<E>>,
    /// The node limit or the time budget stopped the walk before every node was visited.
    pub truncated: bool,
    /// The caller asked to stop (cancellation) before the walk finished.
    pub stopped: bool,
}

/// A point in the stream of changes an app reports. Later points compare greater.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position(pub u64);

/// Something an app reported about one of its elements. It says what to read
/// again, never the new content.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Change<E> {
    /// The role or the name may be different.
    Identity(E),
    /// The list of children may be different.
    Children(E),
}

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

/// A monitor.
#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    /// Stable for as long as the monitor stays connected, e.g. `1` or `DP-1`.
    pub id: String,
    pub name: String,
    /// In screen points (see [`Rect`]).
    pub bounds: Rect,
    /// Pixels per screen point.
    pub scale: f64,
    pub primary: bool,
}

/// Where a window is and what it is doing.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WindowState {
    /// In screen points; `None` when the desktop does not tell.
    pub frame: Option<Rect>,
    /// The window has the keyboard focus of the desktop.
    pub focused: bool,
    pub minimized: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum CaptureTarget<'a, E> {
    Window(&'a WindowInfo<E>),
    Display(&'a DisplayInfo),
}

#[derive(Clone, Copy, Debug)]
pub struct CaptureRequest<'a, E> {
    pub target: CaptureTarget<'a, E>,
    /// Only this part of the target, in screen points.
    pub region: Option<Rect>,
    /// The caller scales the image down to fit this size. A backend may capture
    /// at a lower resolution as long as the result is not smaller than that.
    pub max_size: (u32, u32),
}

#[derive(Clone, Debug)]
pub struct Capture {
    pub pixels: Pixels,
    /// The part of the screen the image shows, in screen points. `None` when the
    /// desktop does not tell: the image can be looked at but not clicked on.
    pub area: Option<Rect>,
    /// An optional remark, e.g. that the image shows the whole screen because the
    /// window could not be captured alone.
    pub note: Option<String>,
}

/// One sample and the full window geometry at the time of capture.
pub type CaptureSample = (Capture, Option<Rect>);
pub type CaptureStream<'a> = Box<dyn FnMut() -> BackendResult<CaptureSample> + 'a>;

pub(crate) const AUDIO_RATE: u32 = 48_000;
pub(crate) const AUDIO_FRAME_BYTES: usize = 4; // stereo signed 16-bit little-endian PCM

pub(crate) fn allow_system_audio() -> BackendResult<()> {
    if std::env::var("A11Y_AUTOPILOT_ALLOW_AUDIO").as_deref() == Ok("1") {
        Ok(())
    } else {
        Err(BackendError::new(
            ErrorKind::Permission,
            "system audio recording is off; set A11Y_AUTOPILOT_ALLOW_AUDIO=1 in the MCP server's environment and restart it",
        ))
    }
}

/// Where `insertText` puts the text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InsertAt {
    #[default]
    End,
    /// Replaces the selection, or goes in at the caret.
    Selection,
}

/// An application that can be started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledApp {
    /// Bundle id (macOS) or desktop entry id without `.desktop` (Linux).
    pub id: String,
    pub name: String,
    pub path: String,
    /// Further names it answers to.
    pub aliases: Vec<String>,
    pub pid: Option<u32>,
}

/// What opening an app or item led to.
#[derive(Clone, Debug, Default)]
pub struct Opened {
    /// The app that opened, when the desktop tells.
    pub app: Option<AppInfo>,
    /// Something the caller should know about the start, e.g. that an app which
    /// runs already could not be told to publish its accessible content.
    pub notice: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenRequest {
    App {
        app: InstalledApp,
        /// Bring it to the front. Otherwise it opens behind the user's app where
        /// the platform allows that.
        activate: bool,
    },
    /// A file, a folder (absolute path) or a URL.
    Item {
        item: String,
        /// `None`: the default application.
        with: Option<InstalledApp>,
        /// Show the file selected in the file manager instead of opening it.
        reveal: bool,
        activate: bool,
    },
}

pub struct MenuCommand {
    pub path: Vec<String>,
    pub enabled: bool,
    pub checked: Option<bool>,
    pub submenu: bool,
}

/// What this desktop session allows. `Err` says why not and what to do about it.
#[derive(Clone, Debug)]
pub struct Capabilities {
    /// `macos`, `linux-wayland`, `linux-x11` or `linux-headless`.
    pub platform: &'static str,
    pub capture: Result<(), String>,
    pub takeover: Result<(), String>,
    pub background: Result<(), String>,
    pub clipboard: Result<(), String>,
    /// Keys and clicks of the user stop a run.
    pub user_input_watch: Result<(), String>,
    pub screen_locked: Option<bool>,
    /// macOS secure event input is on (takeovers do not start).
    pub secure_input: Option<bool>,
}

/// Why a run must stop right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interruption {
    /// The user typed or clicked in the target app.
    UserIntervened,
    /// The user cancelled control (any external input on Wayland, Esc twice elsewhere).
    UserAbort,
}

/// Watches for human input while a plan runs. Created per run, dropped at the end.
pub trait InputGuard: Send {
    fn set_held(&mut self, _held: bool) {}

    fn can_watch_held(&self) -> bool {
        self.warnings().is_empty()
    }

    /// Called between steps; returns the reason to stop, if any.
    fn poll(&mut self) -> Option<Interruption>;
    /// Conditions that weaken the guard (e.g. missing permission).
    fn warnings(&self) -> Vec<String>;
}

/// A read-only seat probe; `warning` records when the platform can observe
/// inactivity but cannot establish that every key and button is released.
pub struct IdleCheck {
    pub idle: Box<dyn FnMut() -> Result<bool, String>>,
    pub warning: Option<&'static str>,
}

impl IdleCheck {
    pub fn new(idle: impl FnMut() -> Result<bool, String> + 'static) -> Self {
        Self { idle: Box::new(idle), warning: None }
    }
}

pub enum SecureWrite<'a> {
    Replace(&'a str),
    Insert(&'a str, InsertAt),
}

/// Guard for platforms without a way to observe global input.
pub struct NoGuard;

impl InputGuard for NoGuard {
    fn can_watch_held(&self) -> bool {
        false
    }

    fn poll(&mut self) -> Option<Interruption> {
        None
    }
    fn warnings(&self) -> Vec<String> {
        Vec::new()
    }
}

/// The element and owning window returned by system-wide hit testing.
pub type ScreenHit<E> = (WindowInfo<E>, E);

#[derive(Debug, Clone, Copy)]
pub struct PasteStatus {
    pub requested: bool,
    pub restored: bool,
}

pub trait PasteClipboard {
    /// Install only if the source observed while taking the snapshot is still current.
    fn install(&mut self, pid: u32) -> BackendResult<()>;

    /// Disregard reads before the keystroke, e.g. clipboard history prefetches.
    fn arm(&mut self) -> BackendResult<()> {
        Ok(())
    }

    /// After possible delivery, never expose the prior offer to a late paste.
    /// Cancellation stops the caller's wait, not the provider's cleanup.
    fn finish(
        self: Box<Self>,
        maybe_delivered: bool,
        stop: &mut dyn FnMut() -> bool,
    ) -> BackendResult<PasteStatus>;
}

/// Window list events are wakeups only; they never replace a live scan.
pub trait WindowWatch {
    /// False means the subscription could not wait (for example, it disconnected).
    fn wait(&mut self, deadline: Instant, cancelled: &mut dyn FnMut() -> bool) -> bool;
}

pub(crate) fn wait_for_window_change<E>(
    watch: &mut Option<Box<dyn WindowWatch>>,
    deadline: Instant,
    mut check: impl FnMut() -> Result<(), E>,
) -> Result<(), E> {
    let mut status = Ok(());
    let mut cancelled = || {
        if status.is_ok() {
            status = check();
        }
        status.is_err()
    };
    if !watch.as_mut().is_some_and(|watch| watch.wait(deadline, &mut cancelled)) {
        *watch = None;
        while !cancelled() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(Duration::from_millis(20)));
        }
    }
    status.and_then(|()| check())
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

    /// Subscribe before reading the window list or starting a launch.
    fn watch_windows(&self) -> Option<Box<dyn WindowWatch>> {
        None
    }

    /// [`Self::windows`] of several apps; results keep the order.
    fn windows_many(&self, apps: &[AppInfo]) -> Vec<BackendResult<Vec<WindowInfo<Self::Element>>>> {
        apps.iter().map(|app| self.windows(app)).collect()
    }

    /// The apps of [`Self::apps`] that can be listed at a fraction of its cost,
    /// where that differs. Their [`Self::windows`] are the ones known without
    /// the expensive part, so an app without any has to be looked up again in
    /// the complete list.
    fn quick_apps(&self, _query: &str) -> Option<BackendResult<Vec<AppInfo>>> {
        None
    }

    /// Called before the windows of an app the caller asked for are read, and
    /// before a window's tree is read, so that an app which publishes its tree
    /// only on request can be asked for it. Never called while the windows of
    /// all apps are merely listed. Cheap when the app was prepared before; may
    /// wait a moment the first time.
    fn prepare_app(&self, _app: &AppInfo) {}

    /// Reads one element. Secure fields must come back with `secure = true` and
    /// no value, and their value must not even be requested from the toolkit.
    fn read(&self, el: &Self::Element, opts: ReadOpts) -> BackendResult<NodeInfo>;

    /// Returns up to `limit` children (`limit == 0` only counts them).
    fn children(&self, el: &Self::Element, limit: usize) -> BackendResult<Children<Self::Element>>;

    /// How many elements are worth asking about in one `read_many` or
    /// `children_many` call. Between two batches the engine checks cancellation
    /// and its time limit, so 1 (the default) keeps those checks per element.
    const BATCH: usize = 1;

    /// Upper bound for platforms with a large live IPC tree.
    const WALK_BUDGET: std::time::Duration = std::time::Duration::MAX;

    fn read_many_before(
        &self,
        reads: &[(Self::Element, ReadOpts)],
        _deadline: std::time::Instant,
    ) -> Vec<BackendResult<NodeInfo>> {
        self.read_many(reads)
    }

    fn children_many_before(
        &self,
        els: &[Self::Element],
        limit: usize,
        _deadline: std::time::Instant,
    ) -> Vec<BackendResult<Children<Self::Element>>> {
        self.children_many(els, limit)
    }

    /// Reads several elements, each with its own options; results keep the order.
    fn read_many(&self, reads: &[(Self::Element, ReadOpts)]) -> Vec<BackendResult<NodeInfo>> {
        reads
            .iter()
            .map(|(el, opts)| self.read(el, *opts))
            .collect()
    }

    /// `children` of several elements; results keep the order.
    fn children_many(
        &self,
        els: &[Self::Element],
        limit: usize,
    ) -> Vec<BackendResult<Children<Self::Element>>> {
        els.iter().map(|el| self.children(el, limit)).collect()
    }

    /// Reads the live tree below `root` in bulk. The result must be exactly what
    /// a breadth-first walk of `read`/`children` with the same limits would
    /// collect (nodes in that order, `children`, `hidden_children` and
    /// `truncated` included). `None` when the backend cannot promise that; the
    /// caller then walks the tree itself.
    fn bulk_tree(
        &self,
        root: &Self::Element,
        max_depth: usize,
        max_nodes: usize,
        opts: ReadOpts,
    ) -> Option<Tree<Self::Element>> {
        let _ = (root, max_depth, max_nodes, opts);
        None
    }

    fn bulk_tree_before(
        &self,
        root: &Self::Element,
        max_depth: usize,
        max_nodes: usize,
        opts: ReadOpts,
        _deadline: std::time::Instant,
    ) -> Option<Tree<Self::Element>> {
        self.bulk_tree(root, max_depth, max_nodes, opts)
    }

    /// Starts or continues following changes from the app that owns `window`
    /// and returns the current position. `None` unless the app reliably reports
    /// removals and most identity changes, subject to [`NodeInfo::reports`].
    /// Additions can go unreported, so callers compare live child counts before
    /// reusing a tree. A kept tree is only for finding candidates to verify
    /// live; it must never supply observation output.
    fn follow(&self, window: &Self::Element) -> Option<Position> {
        let _ = window;
        None
    }

    /// Whether changes of `el`, found below `window`, are among those `changes`
    /// returns for `window` (another process may own a part of a window).
    fn covers(&self, window: &Self::Element, el: &Self::Element) -> bool {
        let _ = (window, el);
        true
    }

    /// Changes reported after `since` by the app that owns `window` (in any of
    /// its windows, without duplicates), and the position they lead to. This
    /// never waits, yet it includes everything the app reported before it sent
    /// the last answer this backend has returned: once an element has been read,
    /// no earlier change is missing. `None` when `since` is no longer covered;
    /// the caller must read the tree again.
    fn changes(
        &self,
        window: &Self::Element,
        since: Position,
    ) -> Option<(Vec<Change<Self::Element>>, Position)> {
        let _ = (window, since);
        None
    }

    /// Cursor for wakeups only, not proof that unreported changes did not happen.
    fn event_cursor(&self, _window: &Self::Element) -> Option<u64> {
        None
    }

    /// Wait up to `limit` for an event after `cursor`. Returns false only if the
    /// backend could not wait; callers must still reread the relevant state.
    fn wait_for_event(
        &self,
        _window: &Self::Element,
        _cursor: u64,
        _limit: std::time::Duration,
    ) -> bool {
        false
    }

    fn perform(&self, el: &Self::Element, action: ActionKind<'_>) -> BackendResult<()>;

    fn perform_with_menu(
        &self,
        el: &Self::Element,
        action: ActionKind<'_>,
        _expects_menu: bool,
    ) -> BackendResult<()> {
        self.perform(el, action)
    }
    /// Sends an action using the live identity read immediately before delivery.
    fn perform_verified(
        &self,
        el: &Self::Element,
        action: ActionKind<'_>,
        expects_menu: bool,
        _info: &NodeInfo,
    ) -> BackendResult<()> {
        self.perform_with_menu(el, action, expects_menu)
    }

    /// Selects a combo-box option without opening a popup, when supported.
    fn press_choice(&self, el: &Self::Element, path: &[String]) -> BackendResult<bool> {
        let _ = (el, path);
        Ok(false)
    }

    fn activate_menu_item(&self, el: &Self::Element) -> BackendResult<()> {
        self.perform(el, ActionKind::Press)
    }

    fn set_value(&self, el: &Self::Element, value: &ValueArg) -> BackendResult<()>;

    /// Secure writes never read the text. Return the expected length if known.
    fn write_secure(&self, _el: &Self::Element, _write: SecureWrite<'_>) -> BackendResult<Option<usize>> {
        Err(BackendError::unsupported("this backend cannot edit a password field without reading it"))
    }

    fn secure_length(&self, _el: &Self::Element) -> Option<usize> {
        None
    }

    fn set_value_verified(
        &self,
        el: &Self::Element,
        value: &ValueArg,
        _info: &NodeInfo,
    ) -> BackendResult<()> {
        self.set_value(el, value)
    }

    /// Inserts text into an editable text element without the keyboard.
    fn insert_text(&self, el: &Self::Element, text: &str, at: InsertAt) -> BackendResult<()>;

    fn focus(&self, el: &Self::Element) -> BackendResult<()>;

    /// Count the characters without reading the contents. Only a verified,
    /// focused, nonsecure multiline editor can return a length.
    fn focused_text_length(&self, _el: &Self::Element) -> BackendResult<Option<usize>> {
        Ok(None)
    }

    /// Native units used in `focused_text_length`.
    fn text_unit(&self, _el: &Self::Element) -> TextUnit {
        TextUnit::Scalars
    }

    /// The whole text of a text element, without the length limit of [`Backend::read`].
    fn full_text(&self, el: &Self::Element) -> BackendResult<String> {
        let _ = el;
        Err(BackendError::unsupported(
            "reading the whole text is not supported",
        ))
    }

    /// Selects `range` (byte offsets into `text`, which is what `full_text`
    /// returned just now); an empty range places the caret.
    fn select_range(
        &self,
        el: &Self::Element,
        text: &str,
        range: Range<usize>,
    ) -> BackendResult<()> {
        let _ = (el, text, range);
        Err(BackendError::unsupported("selecting text is not supported"))
    }

    fn parent(&self, el: &Self::Element) -> BackendResult<Option<Self::Element>> {
        let _ = el;
        Ok(None)
    }

    /// Everything the toolkit tells about an element beyond [`NodeInfo`], as
    /// display text (description, help, placeholder, URL, row index, ranges...).
    /// Never the value of a secure field.
    fn attributes(&self, el: &Self::Element) -> BackendResult<Vec<(String, String)>> {
        let _ = el;
        Ok(Vec::new())
    }

    /// The deepest element of `window` at a point of the screen.
    fn element_at(
        &self,
        window: &WindowInfo<Self::Element>,
        x: f64,
        y: f64,
    ) -> BackendResult<Option<Self::Element>> {
        let _ = (window, x, y);
        Err(BackendError::unsupported(
            "finding an element by position is not supported",
        ))
    }

    /// The accessible element and its owning window at a visible desktop point.
    fn screen_element_at(
        &self,
        _x: f64,
        _y: f64,
    ) -> BackendResult<Option<ScreenHit<Self::Element>>> {
        Err(BackendError::unsupported("system-wide position lookup is not supported"))
    }

    /// A password field that could receive a click at a visible desktop point.
    fn secure_screen_element_at(&self, _x: f64, _y: f64) -> BackendResult<Option<Self::Element>> {
        Ok(None)
    }

    /// The element of `window` that has the keyboard focus.
    fn focused_element(
        &self,
        window: &WindowInfo<Self::Element>,
    ) -> BackendResult<Option<Self::Element>> {
        let _ = window;
        Err(BackendError::unsupported(
            "finding the focused element is not supported",
        ))
    }

    /// The window was registered without an accessibility provider.
    fn no_keyboard_accessibility(&self, _window: &WindowInfo<Self::Element>) -> bool {
        false
    }

    /// The focused window when input is addressed to the screen, not a window.
    fn keyboard_window(&self) -> BackendResult<Option<WindowInfo<Self::Element>>> {
        for app in self.apps()? {
            if crate::safety::forbidden_reason(&app).is_some() {
                continue;
            }
            let windows = self.windows(&app)?;
            let refs = windows.iter().collect::<Vec<_>>();
            let index = self
                .window_states(&refs)
                .iter()
                .position(|state| state.focused);
            if let Some(index) = index {
                return Ok(windows.into_iter().nth(index));
            }
        }
        Ok(None)
    }

    /// The menu bar the window's commands are in. Its descendants are read with
    /// `children` and `read`; no menu is opened for that.
    fn menu_bar(&self, window: &WindowInfo<Self::Element>) -> BackendResult<Option<Self::Element>> {
        let _ = window;
        Ok(None)
    }

    /// Runs a menu read or command under the target window's local focus.
    fn with_menu_window<T>(
        &self,
        _window: &WindowInfo<Self::Element>,
        work: impl FnOnce() -> BackendResult<T>,
    ) -> BackendResult<T> {
        work()
    }

    fn menu_shortcut(&self, _item: &Self::Element) -> Option<String> {
        None
    }
    /// Native application menu export when there is no accessible menubar.
    fn exported_menu(
        &self,
        window: &WindowInfo<Self::Element>,
        path: &[String],
        invoke: bool,
    ) -> BackendResult<Option<Vec<MenuCommand>>> {
        let _ = (window, path, invoke);
        Ok(None)
    }

    /// Menus the window's app shows right now (context menus, pop-ups).
    fn open_menus(&self, window: &WindowInfo<Self::Element>) -> BackendResult<Vec<Self::Element>> {
        let _ = window;
        Ok(Vec::new())
    }

    fn displays(&self) -> BackendResult<Vec<DisplayInfo>> {
        Err(BackendError::unsupported(
            "listing displays is not supported",
        ))
    }

    fn window_minimized(&self, _window: &WindowInfo<Self::Element>) -> bool {
        false
    }

    /// Position, focus and minimized state of windows; results keep the order.
    fn window_states(&self, windows: &[&WindowInfo<Self::Element>]) -> Vec<WindowState> {
        vec![WindowState::default(); windows.len()]
    }

    fn bring_here(&self, window: &WindowInfo<Self::Element>) -> BackendResult<()> {
        let _ = window;
        Err(BackendError::unsupported(
            "moving a window to the current desktop is not supported on this platform",
        ))
    }

    fn capture(&self, request: &CaptureRequest<'_, Self::Element>) -> BackendResult<Capture>;

    fn capture_stream<'a>(
        &'a self,
        _request: CaptureRequest<'a, Self::Element>,
        _cancelled: &'a dyn Fn() -> bool,
    ) -> BackendResult<CaptureStream<'a>> {
        Err(BackendError::unsupported(
            "frame recording is not supported",
        ))
    }

    fn frames_support(&self) -> Result<(), String> {
        Err("frame recording is not supported".into())
    }

    fn audio_support(&self) -> BackendResult<()> {
        Err(BackendError::unsupported(
            "system audio recording is not supported",
        ))
    }

    /// Writes exactly `frames` of stereo signed 16-bit PCM at `AUDIO_RATE`.
    fn record_audio(
        &self,
        _frames: u32,
        _output: &mut dyn Write,
        _cancelled: &dyn Fn() -> bool,
    ) -> BackendResult<()> {
        self.audio_support()
    }

    fn installed_apps(&self) -> BackendResult<Vec<InstalledApp>> {
        Err(BackendError::unsupported(
            "listing installed apps is not supported",
        ))
    }

    /// Resolve an explicit application bundle path without an installed-app scan.
    /// Backends whose app paths are inventory identities can leave this unset.
    fn installed_app_at_path(&self, _path: &str) -> BackendResult<Option<InstalledApp>> {
        Ok(None)
    }

    /// Starts an app or opens an item; does not wait for a window. Returns the
    /// app that opened it where the platform tells.
    fn open(&self, request: &OpenRequest) -> BackendResult<Opened> {
        let _ = request;
        Err(BackendError::unsupported("opening apps is not supported"))
    }

    /// Snapshots the clipboard without altering it; rejects protected offers.
    fn prepare_paste(
        &self,
        _text: Option<&str>,
        _html: Option<&str>,
    ) -> BackendResult<Box<dyn PasteClipboard>> {
        Err(BackendError::unsupported("temporary paste is not supported"))
    }

    /// The clipboard's text; `None` when it holds no text.
    fn clipboard_read(&self) -> BackendResult<Option<String>> {
        Err(BackendError::unsupported("the clipboard is not supported"))
    }

    fn clipboard_write(&self, text: &str) -> BackendResult<()> {
        let _ = text;
        Err(BackendError::unsupported("the clipboard is not supported"))
    }

    fn display_asleep(&self) -> Option<bool> {
        None
    }

    fn operation_state_notes(&self) -> Vec<&'static str> {
        Vec::new()
    }
    fn clipboard_read_html(&self) -> BackendResult<Option<String>> {
        Err(BackendError::unsupported(
            "HTML clipboard reads are not supported on this platform",
        ))
    }

    fn clipboard_write_rich(&self, text: &str, html: &str) -> BackendResult<()> {
        let _ = (text, html);
        Err(BackendError::unsupported(
            "HTML clipboard writes are not supported on this platform",
        ))
    }

    fn operation_power_hold(&self) -> Option<Box<dyn Send>> {
        None
    }

    fn capabilities(&self) -> Capabilities;

    /// Starts watching for human input while a plan runs against `app`, or
    /// against the whole screen (`None`: input anywhere is an intervention).
    fn input_guard(&self, app: Option<&AppInfo>) -> Box<dyn InputGuard>;

    /// A concurrent read-only plan must not replace or poll an input session's
    /// watcher, or treat that session's own events as user intervention.
    fn read_input_guard(&self, app: Option<&AppInfo>) -> Box<dyn InputGuard> {
        self.input_guard(app)
    }

    fn control_banner(&self) -> Result<Option<crate::banner::Banner>, TakeoverError> {
        crate::banner::Banner::start()
            .map(Some)
            .map_err(|err| TakeoverError::new(takeover::TakeoverErrorKind::Banner, err))
    }

    fn control_guard(&self) -> Result<Box<dyn InputGuard>, TakeoverError> {
        let guard = self.input_guard(None);
        if !guard.can_watch_held() {
            return Err(TakeoverError::unavailable("cannot monitor Escape during control"));
        }
        Ok(guard)
    }

    /// Whether synthetic keyboard and pointer input can be sent in this desktop
    /// session. Checked before a plan with takeover steps runs, so that nothing
    /// is done when it cannot work.
    fn takeover_support(&self) -> Result<(), TakeoverError> {
        Err(TakeoverError::unavailable(
            "this backend cannot send synthetic input",
        ))
    }

    fn idle_check(&self, _quiet: Duration) -> Result<IdleCheck, String> {
        Err("this backend cannot observe both user activity and held input".into())
    }

    /// The element's frame on the screen, or `None` when it has none. `window` is
    /// the window the element was found in.
    fn frame(
        &self,
        window: &WindowInfo<Self::Element>,
        el: &Self::Element,
    ) -> BackendResult<Option<Rect>> {
        let _ = (window, el);
        Ok(None)
    }

    /// Finds a reachable point for a click aimed at an accessible element.
    fn click_point(
        &self,
        window: &WindowInfo<Self::Element>,
        element: &Self::Element,
    ) -> BackendResult<Option<(f64, f64)>> {
        Ok(self
            .frame(window, element)?
            .filter(Rect::is_usable)
            .map(|r| r.center()))
    }

    /// Takes over the pointer and keyboard (see [`takeover`]). Nothing is sent
    /// and nothing stays changed when it fails.
    fn begin_takeover(
        &self,
        target: SessionTarget<'_, Self::Element>,
    ) -> Result<Box<dyn InputSession>, TakeoverError> {
        let _ = target;
        Err(TakeoverError::unavailable(
            "this backend cannot send synthetic input",
        ))
    }

    /// Starts a window takeover able to release retained input after server death.
    fn begin_gesture(
        &self,
        window: &WindowInfo<Self::Element>,
    ) -> Result<Box<dyn InputSession>, TakeoverError> {
        self.begin_takeover(SessionTarget::Window(window))
    }

    /// Selects the recipient of the next background key or type without
    /// changing desktop focus. `false` keeps the backend's normal focus path.
    fn background_target(
        &self,
        _window: &WindowInfo<Self::Element>,
        _element: Option<&Self::Element>,
    ) -> Result<bool, TakeoverError> {
        Ok(false)
    }

    /// Starts sending input to `window` in the background (see [`takeover`]).
    fn begin_background(
        &self,
        window: &WindowInfo<Self::Element>,
    ) -> Result<Box<dyn InputSession>, TakeoverError> {
        let _ = window;
        Err(TakeoverError::new(
            TakeoverErrorKind::BackgroundUnavailable,
            "this desktop has no way to send input to a window in the background; nothing was sent",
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
