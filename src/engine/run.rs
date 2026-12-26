//! Plan execution (`desktop_run`).
//!
//! The whole plan runs inside the server: resolving targets, verifying their
//! identity, sending the action and waiting for the expected state never leave
//! this process, so a step costs one or two accessibility round trips instead
//! of a model turn.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::find::WindowFilter;
use super::frames::FrameTarget;
use super::plan::{
    Condition, Delivery, Expect, Item, Keys, Op, Pixel, Place, Point, RunArgs, RunObserve,
    StateCheck, Step, Target, TextMatch, WindowRef,
};
use super::refs::{format_ref, format_window_id};
use super::tracked::{Tracked, MAX_ROUNDS};
use super::tree::redacted;
use super::{Engine, ObserveOptions, ToolError};
use crate::backend::takeover::TextSender;
use crate::backend::{
    ActionKind, AppInfo, Backend, BackendError, Check, ErrorKind, InputGuard, InputSession, Interruption,
    NodeInfo, ReadOpts, Rect, SecureWrite, SessionTarget, States, StopCheck, TakeoverError, TakeoverErrorKind,
    Tree, ValueRead, WindowInfo,
};
use crate::cancel::CancelToken;
use crate::keys::{Key, KeyCombo, Modifiers};
use crate::lock::{LockError, LockGuard};
use crate::policy::{self, IdleWait, Takeover};
use crate::roles::normalize_role;
use crate::safety;

mod flow;
mod focus;
mod paste;
mod unordered;

use flow::{PlanFlow, Skipped};
use focus::{FocusRisk, PendingFocus};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The client cancelled the request.
    Cancelled,
    /// The user typed or clicked in the target app.
    UserIntervened,
    /// The user pressed Esc twice.
    UserAbort,
    /// Another process held the input lock for the whole wait.
    InputBusy,
}

impl StopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            StopReason::Cancelled => "cancelled",
            StopReason::UserIntervened => "user_intervened",
            StopReason::UserAbort => "user_abort",
            StopReason::InputBusy => "input_busy",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Stopped {
    pub reason: StopReason,
    /// The item that was running when the run stopped.
    pub item: Option<Value>,
    pub step: Option<usize>,
    step_path: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct Failure {
    pub id: Value,
    /// Index of the failing step; `None` when the item's `expect` failed.
    pub step: Option<usize>,
    step_path: Option<Value>,
    pub op: Option<String>,
    pub reason: String,
    pub expected: Option<String>,
    pub actual: Option<String>,
    pub detail: Option<String>,
}

impl Failure {
    fn from_step(item: &Item, step: Option<usize>, failure: StepFailure) -> Self {
        Self {
            id: item.id.clone(),
            step,
            step_path: None,
            op: step
                .and_then(|i| item.steps.get(i))
                .map(|step| step.op_name().to_owned()),
            reason: failure.reason.to_owned(),
            expected: failure.expected,
            actual: failure.actual,
            detail: failure.detail,
        }
    }

    fn to_json(&self) -> Value {
        let mut v = json!({ "id": self.id, "reason": self.reason });
        let obj = v.as_object_mut().expect("object");
        if let Some(path) = &self.step_path {
            obj.insert("step".into(), path.clone());
        } else if let Some(s) = self.step {
            obj.insert("step".into(), json!(s));
        }
        if let Some(o) = &self.op {
            obj.insert("op".into(), json!(o));
        }
        if let Some(e) = &self.expected {
            obj.insert("expected".into(), json!(e));
        }
        if let Some(a) = &self.actual {
            obj.insert("actual".into(), json!(a));
        }
        if let Some(d) = &self.detail {
            obj.insert("detail".into(), json!(d));
        }
        v
    }
}

mod gesture;
pub(crate) use gesture::{ActiveGesture, GestureScreenshot};

#[derive(Debug, Clone)]
pub struct RunReport {
    pub(crate) screenshots: Vec<gesture::GestureScreenshot>,
    /// The window the plan ended in, or a display when it never entered a window.
    pub window: Option<String>,
    pub display: Option<String>,
    pub reads: BTreeMap<String, String>,
    /// Items whose steps ran and whose expectation held.
    pub done: usize,
    pub total: usize,
    /// Only the items that did not pass.
    pub failures: Vec<Failure>,
    skipped: Vec<Skipped>,
    pub ms: u64,
    pub stopped: Option<Stopped>,
    pub warnings: Vec<String>,
    /// The optional observation never changes the success of the plan itself.
    pub observation: Option<Result<String, ToolError>>,
}

impl RunReport {
    fn new<E>(target: &Current<E>, total: usize) -> Self {
        Self {
            window: target.window_id().map(format_window_id),
            display: match target {
                Current::Display(id) => Some(id.clone()),
                Current::Window(..) => None,
            },
            reads: BTreeMap::new(),
            done: 0,
            total,
            failures: Vec::new(),
            skipped: Vec::new(),
            ms: 0,
            stopped: None,
            warnings: Vec::new(),
            observation: None,
            screenshots: Vec::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        let failures: Vec<Value> = self.failures.iter().map(Failure::to_json).collect();
        let mut v = json!({
            "done": self.done,
            "total": self.total,
            "failures": failures,
            "ms": self.ms,
        });
        let obj = v.as_object_mut().expect("object");
        if let Some(window) = &self.window {
            obj.insert("window".into(), json!(window));
        } else if let Some(display) = &self.display {
            obj.insert("display".into(), json!(display));
        }
        if !self.reads.is_empty() {
            obj.insert("reads".into(), json!(self.reads));
        }
        let not_run = self.total.saturating_sub(self.done + self.failures.len());
        if not_run > 0 {
            obj.insert("notRun".into(), json!(not_run));
        }
        if let Some(s) = &self.stopped {
            let mut st = json!({ "reason": s.reason.as_str() });
            if let Some(item) = &s.item {
                st["item"] = item.clone();
            }
            if let Some(path) = &s.step_path {
                st["step"] = path.clone();
            } else if let Some(step) = s.step {
                st["step"] = json!(step);
            }
            obj.insert("stopped".into(), st);
        }
        if !self.skipped.is_empty() {
            obj.insert("skipped".into(), Value::Array(self.skipped.iter().map(Skipped::to_json).collect()));
        }
        if !self.warnings.is_empty() {
            obj.insert("warnings".into(), json!(self.warnings));
        }
        match &self.observation {
            Some(Ok(tree)) => {
                obj.insert("observation".into(), json!(tree));
            }
            Some(Err(err)) => {
                obj.insert("observationError".into(), err.to_json());
            }
            None => {}
        }
        v
    }
}

/// Why one step or expectation did not hold.
#[derive(Debug)]
struct StepFailure {
    reason: &'static str,
    detail: Option<String>,
    expected: Option<String>,
    actual: Option<String>,
    delivery: InputDelivery,
}

/// Non-local exit of a step: the item failed, or the whole run must stop.
#[derive(Debug)]
enum Flow {
    Fail(StepFailure),
    Stop(StopReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputDelivery {
    NotSent,
    MaybeSent,
}

impl Flow {
    fn delivery(mut self, delivery: InputDelivery) -> Self {
        if let Self::Fail(failure) = &mut self {
            failure.delivery = delivery;
        }
        self
    }

    fn not_sent(self) -> Self {
        self.delivery(InputDelivery::NotSent)
    }

    fn maybe_sent(self) -> Self {
        self.delivery(InputDelivery::MaybeSent)
    }
}

fn unsent(reason: &'static str, detail: impl Into<String>) -> Flow {
    fail(reason, detail).not_sent()
}

fn fail(reason: &'static str, detail: impl Into<String>) -> Flow {
    Flow::Fail(StepFailure {
        reason,
        detail: Some(detail.into()),
        expected: None,
        actual: None,
        delivery: InputDelivery::MaybeSent,
    })
}

fn backend_flow(e: BackendError, label: &str) -> Flow {
    let reason = match e.kind {
        ErrorKind::Stale => "stale_ref",
        ErrorKind::Unsupported => "action_unsupported",
        ErrorKind::Permission => "permission_denied",
        ErrorKind::Busy => "app_busy",
        ErrorKind::Failed => "backend_error",
    };
    fail(reason, format!("{label}: {}", e.message))
}

/// `press` found nothing to press: say what the element can do instead, and
/// that a real click is the way when accessibility has no action for it.
fn press_flow(e: BackendError, label: &str) -> Flow {
    if e.kind != ErrorKind::Unsupported {
        return backend_flow(e, label);
    }
    fail(
        "action_unsupported",
        format!(
            "{label}: {}; nothing was sent. If only a real mouse click works on it, use a click step with \"background\": true or \"takeover\": true",
            e.message
        ),
    )
}

fn takeover_flow(e: &TakeoverError, label: &str) -> Flow {
    let failure = fail(e.kind.reason(), format!("{label}: {}", e.message));
    if e.kind == TakeoverErrorKind::BackgroundUnavailable {
        // This backend error explicitly guarantees no delivery.
        failure.not_sent()
    } else {
        failure
    }
}

fn can_retry_background(failure: &StepFailure) -> bool {
    failure.delivery == InputDelivery::NotSent
        && failure.reason == TakeoverErrorKind::BackgroundUnavailable.reason()
}

fn tool_flow(e: ToolError) -> Flow {
    fail(e.code, e.message)
}

fn poll_stop(cancel: &CancelToken, guard: &mut dyn InputGuard) -> Option<StopReason> {
    if cancel.is_cancelled() {
        return Some(StopReason::Cancelled);
    }
    guard.poll().map(|interruption| match interruption {
        Interruption::UserIntervened => StopReason::UserIntervened,
        Interruption::UserAbort => StopReason::UserAbort,
    })
}

fn guarded<T>(
    cancel: &CancelToken,
    guard: &mut dyn InputGuard,
    action: impl FnOnce(&mut StopCheck<'_>) -> Result<T, TakeoverError>,
) -> Result<T, Flow> {
    let mut reason = None;
    let result = action(&mut || {
        reason = reason.or_else(|| poll_stop(cancel, guard));
        reason.is_some()
    });
    result.map_err(|e| {
        if e.kind == TakeoverErrorKind::Stopped {
            if let Some(reason) = reason {
                return Flow::Stop(reason);
            }
        }
        takeover_flow(&e, "input")
    })
}

/// Characters typed between two checks for user input or cancellation.
pub(super) const TYPE_CHUNK_CHARS: usize = 16;

const INPUT_DECLINED: &str = "keyboard input was declined by the plan";

enum KeyboardRecipient<'a, E> {
    Focused,
    Direct,
    SecureFocus(&'a E),
}

fn record_input_decline(declined: &mut Option<Flow>, flow: Flow) -> TakeoverError {
    let kind = if matches!(flow, Flow::Stop(_)) {
        TakeoverErrorKind::Stopped
    } else {
        TakeoverErrorKind::Failed
    };
    *declined = Some(flow);
    TakeoverError::new(kind, INPUT_DECLINED)
}

fn keyboard_result<E>(
    ctx: &mut RunCtx<'_, E>,
    result: Result<(), TakeoverError>,
    declined: Option<Flow>,
) -> Result<(), Flow> {
    if let Some(flow) = declined {
        if let Some(e) = result.err().filter(|e| e.message != INPUT_DECLINED) {
            ctx.warnings.push(e.message);
            return Err(flow.maybe_sent());
        }
        return Err(flow);
    }
    result.map_err(|e| takeover_flow(&e, "input"))
}

/// Failures that may clear up while a condition is being polled.
fn is_transient(reason: &str) -> bool {
    matches!(
        reason,
        "stale_ref" | "not_found" | "app_busy" | "backend_error"
    )
}

struct Query<'a> {
    role: Option<&'a str>,
    name: Option<&'a str>,
    contains_lower: Option<String>,
    value: Option<&'a str>,
    nth: Option<usize>,
    label: String,
}

impl Query<'_> {
    fn matches(&self, info: &NodeInfo) -> bool {
        self.role.is_none_or(|r| info.role == r)
            && self.name.is_none_or(|nm| info.name.as_deref() == Some(nm))
            && self.contains_lower.as_ref().is_none_or(|part| {
                info.name
                    .as_ref()
                    .is_some_and(|name| name.to_lowercase().contains(part))
            })
            && self
                .value
                .is_none_or(|value| !info.secure && info.value.as_deref() == Some(value))
    }
}

enum Lookup {
    /// A live read revealed a change. Try the updated tree again.
    Retry,
    /// Query was not unique on a tree inherited from a previous call.
    Refresh,
    /// The tree could not be kept current. A live attempt can still decide.
    Invalid(Option<Flow>),
    Fail(Flow),
}

struct Resolved<E> {
    element: E,
    /// Identity recorded when the target was read; verified before acting.
    role: String,
    name: Option<String>,
    label: String,
}

/// One input delivery route of the current window or display.
enum SessionSlot {
    /// No step has needed it yet.
    NotStarted,
    Active(Box<dyn InputSession>),
    /// Starting it failed. The route is not retried until the target changes.
    Failed(TakeoverError),
}

impl SessionSlot {
    fn finish(&mut self) -> Vec<String> {
        match std::mem::replace(self, Self::NotStarted) {
            Self::Active(mut session) => session.end(),
            _ => Vec::new(),
        }
    }

    fn start(
        &mut self,
        start: impl FnOnce() -> Result<Box<dyn InputSession>, TakeoverError>,
    ) -> Result<(), Flow> {
        if matches!(self, Self::NotStarted) {
            *self = match start() {
                Ok(session) => Self::Active(session),
                Err(error) => Self::Failed(error),
            };
        }
        match self {
            Self::Active(_) => Ok(()),
            Self::Failed(e) => Err(match e.kind {
                TakeoverErrorKind::Unavailable => takeover_flow(e, "start input session").not_sent(),
                _ => takeover_flow(e, "start input session"),
            }),
            Self::NotStarted => unreachable!("session was started"),
        }
    }

    fn active(&mut self) -> &mut dyn InputSession {
        match self {
            Self::Active(session) => session.as_mut(),
            _ => unreachable!("session must be started first"),
        }
    }
}

#[derive(Clone, Copy)]
enum Route {
    Background,
    Takeover,
}

enum PreparedPoint<'a, E> {
    Element(Resolved<E>, bool),
    Pixel(&'a Pixel),
}

enum PreparedInput<'a, E> {
    None,
    Point(PreparedPoint<'a, E>),
    Path(Vec<PreparedPoint<'a, E>>),
    Focus(Resolved<E>, bool),
}

#[derive(Clone)]
enum Current<E> {
    Window(u32, WindowInfo<E>),
    Display(String),
}

impl<E> Current<E> {
    fn window(&self) -> Result<(u32, &WindowInfo<E>), Flow> {
        match self {
            Self::Window(id, info) => Ok((*id, info)),
            Self::Display(_) => Err(fail(
                "no_window",
                "use a window step before acting on a window or element",
            )),
        }
    }

    fn window_id(&self) -> Option<u32> {
        match self {
            Self::Window(id, _) => Some(*id),
            Self::Display(_) => None,
        }
    }
}

struct RunLease {
    _releases: Option<crate::release_guard::Guard>,
    _lock: LockGuard,
}

impl RunLease {
    fn new(lock: LockGuard, recover_input: bool) -> Self {
        Self {
            _releases: recover_input.then(|| crate::release_guard::install(lock.raw_fd())),
            _lock: lock,
        }
    }
}

struct RunCtx<'a, E> {
    current: Current<E>,
    tracked: Option<Tracked<E>>,
    live: Option<Arc<Tree<E>>>,
    read_live: bool,
    last_input: Option<Instant>,
    show_cursor: bool,
    cancel: &'a CancelToken,
    guard: Box<dyn InputGuard>,
    reads_only: bool,
    settle: Duration,
    /// Index of the step being executed (`None` while checking `expect`).
    step: Option<usize>,
    takeover: SessionSlot,
    background: SessionSlot,
    pending_focus: Option<PendingFocus<E>>,
    window_focus: BTreeMap<u32, PendingFocus<E>>,
    watch_focus: bool,
    used_fallback: bool,
    reads: BTreeMap<String, String>,
    flow: PlanFlow<E>,
    warnings: Vec<String>,
    screenshots: Vec<gesture::GestureScreenshot>,
    idle: IdleWait,
    lease: Option<RunLease>,
    shared_lease: bool,
    recover_input: bool,
    lost_lease: bool,
}

impl<'a, E> RunCtx<'a, E> {
    fn new(
        current: Current<E>,
        cancel: &'a CancelToken,
        guard: Box<dyn InputGuard>,
        reads_only: bool,
        settle: Duration,
    ) -> Self {
        let warnings = guard.warnings();
        Self {
            current,
            tracked: None,
            live: None,
            read_live: false,
            last_input: None,
            show_cursor: false,
            cancel,
            guard,
            reads_only,
            settle,
            step: None,
            takeover: SessionSlot::NotStarted,
            background: SessionSlot::NotStarted,
            pending_focus: None,
            window_focus: BTreeMap::new(),
            watch_focus: false,
            used_fallback: false,
            reads: BTreeMap::new(),
            flow: PlanFlow::default(),
            warnings,
            screenshots: Vec::new(),
            idle: IdleWait::default(),
            lease: None,
            shared_lease: false,
            recover_input: false,
            lost_lease: false,
        }
    }
    fn input_slot(&mut self, route: Route) -> &mut SessionSlot {
        match route {
            Route::Background => &mut self.background,
            Route::Takeover => &mut self.takeover,
        }
    }

    fn with_input<T>(
        &mut self,
        route: Route,
        action: impl FnOnce(&mut dyn InputSession, &mut StopCheck<'_>) -> Result<T, TakeoverError>,
    ) -> Result<T, Flow> {
        let slot = match route {
            Route::Background => &mut self.background,
            Route::Takeover => &mut self.takeover,
        };
        guarded(self.cancel, self.guard.as_mut(), |stop| {
            action(slot.active(), stop)
        })
    }

    fn warn(&mut self, warning: &str) {
        if !self.warnings.iter().any(|existing| existing == warning) {
            self.warnings.push(warning.into());
        }
    }

    fn end_sessions(&mut self) {
        for warning in self.background.finish().into_iter().chain(self.takeover.finish()) {
            if !self.warnings.contains(&warning) {
                self.warnings.push(warning);
            }
        }
    }
}

enum Eval {
    Match,
    Mismatch(String),
}

fn describe_identity(role: &str, name: Option<&str>) -> String {
    match name {
        Some(n) => format!("{role} {n:?}"),
        None => role.to_string(),
    }
}

fn state_summary(s: &States) -> String {
    let mut parts: Vec<&str> = Vec::new();
    match s.checked {
        Some(Check::On) => parts.push("checked"),
        Some(Check::Off) => parts.push("unchecked"),
        Some(Check::Mixed) => parts.push("mixed"),
        None => {}
    }
    if s.selected {
        parts.push("selected");
    }
    parts.push(if s.disabled { "disabled" } else { "enabled" });
    if s.focused {
        parts.push("focused");
    }
    parts.join(", ")
}

fn state_holds(check: StateCheck, s: &States) -> bool {
    match check {
        StateCheck::Checked => s.checked == Some(Check::On),
        StateCheck::Unchecked => s.checked == Some(Check::Off),
        StateCheck::Selected => s.selected,
        StateCheck::Unselected => !s.selected,
        StateCheck::Enabled => !s.disabled,
        StateCheck::Disabled => s.disabled,
        StateCheck::Focused => s.focused,
        StateCheck::Unfocused => !s.focused,
    }
}

impl<B: Backend> Engine<B> {
    /// Executes a plan against a window. The returned report lists only the
    /// items that failed.
    pub fn run(&self, args: &RunArgs, cancel: &CancelToken) -> Result<RunReport, ToolError> {
        self.run_with_lock(args, cancel, None)
    }

    pub(crate) fn run_with_lock(
        &self,
        args: &RunArgs,
        cancel: &CancelToken,
        lease: Option<&crate::lock::LockGuard>,
    ) -> Result<RunReport, ToolError> {
        args.validate_unordered()
            .map_err(|e| ToolError::new("invalid_arguments", e))?;
        let started = Instant::now();
        let current = match &args.window {
            WindowRef::Id(id) => {
                let (id, info) = self.resolve_window(id)?;
                Current::Window(id, info)
            }
            WindowRef::App(app) => {
                let (id, info) = self.resolve_app_window(app)?;
                Current::Window(id, info)
            }
            WindowRef::Display(id) => Current::Display(self.run_display(id)?),
        };
        let mut report = RunReport::new(&current, args.items.len());
        if args.items.is_empty() {
            self.finish_run_report(&mut report, args.observe, started, cancel);
            return Ok(report);
        }
        // Refuse a plan that needs synthetic input before anything of it runs.
        if self.takeover_policy() == Takeover::Explicit && args.uses_takeover() {
            self.backend
                .takeover_support()
                .map_err(|e| ToolError::new(e.kind.reason(), e.message))?;
        }

        let reads_only = args.reads_only();
        let lock = match if lease.is_some() || reads_only {
            Ok(None)
        } else {
            self.lock.acquire(self.cfg.lock_timeout, || cancel.is_cancelled()).map(Some)
        } {
            Ok(l) => l,
            Err(e @ (LockError::Busy | LockError::Cancelled)) => {
                let reason = if matches!(e, LockError::Busy) {
                    StopReason::InputBusy
                } else {
                    StopReason::Cancelled
                };
                report.stopped = Some(Stopped {
                    reason,
                    item: None,
                    step: None,
                    step_path: None,
                });
                self.finish_run_report(&mut report, args.observe, started, cancel);
                return Ok(report);
            }
            Err(LockError::Io(e)) => {
                return Err(ToolError::new(
                    "lock_error",
                    format!(
                        "cannot use the input lock {}: {e}",
                        self.lock.path().display()
                    ),
                ))
            }
        };

        #[cfg(target_os = "linux")]
        let x11 = crate::backend::x11_logic::session_kind() == crate::backend::x11_logic::SessionKind::X11;
        #[cfg(not(target_os = "linux"))]
        let x11 = false;
        let recover_input = !reads_only && (cfg!(target_os = "macos") || x11
            || args.items.iter().flat_map(|item| &item.steps)
                .any(|step| step.any(&|step| matches!(step.op, Op::Gesture(_)))));
        let shared_releases = lease.filter(|_| recover_input)
            .map(|lock| crate::release_guard::install(lock.raw_fd()));
        let _power_hold = self.backend.operation_power_hold();
        let app = current.window().ok().map(|(_, window)| &window.app);
        if let Some(app) = app {
            self.backend.prepare_app(app);
        }
        let guard = self.plan_input_guard(app, reads_only);
        let settle = args
            .settle_ms
            .map(Duration::from_millis)
            .unwrap_or(self.cfg.default_settle);
        let mut ctx = RunCtx::new(current, cancel, guard, reads_only, settle);
        ctx.flow.bind_values(&args.vars);
        ctx.show_cursor = self.overlay.cursor_requested(args.show_cursor);
        ctx.watch_focus = args.items.iter().flat_map(|item| &item.steps).any(|step| step.any(&|step| {
            match &step.op {
                Op::Key { .. } | Op::Type(_) | Op::Paste { .. } => true,
                Op::Gesture(steps) => steps.iter().any(|step| matches!(step, crate::engine::plan::GestureStep::Key(..))),
                Op::Click { opts, .. } => !opts.keys.is_empty() || !opts.modifiers.is_empty(),
                Op::Drag { opts, .. } => !opts.keys.is_empty() || !opts.modifiers.is_empty(),
                Op::Scroll { modifiers, .. } => !modifiers.is_empty(),
                _ => false,
            }
        }));
        ctx.idle = args.idle;
        ctx.lease = lock.map(|lock| RunLease::new(lock, recover_input));
        ctx.shared_lease = lease.is_some();
        ctx.recover_input = recover_input;

        if args.unordered && args.items.len() > 1 {
            let window = ctx.current.window().ok().map(|(_, w)| w.clone());
            self.run_unordered(args, ctx, &mut report);
            drop(shared_releases);
            *self.pending_read.lock().unwrap() = Some(super::settle::Pending {
                since: Instant::now(), window,
            });
            self.finish_run_report(&mut report, args.observe, started, cancel);
            return Ok(report);
        }
        for item in &args.items {
            ctx.step = None;
            ctx.flow.clear_location();
            let result = self.run_item(&mut ctx, item);
            let limit = matches!(&result, Err(Flow::Fail(f)) if f.reason == "step_limit");
            if record_item(&mut report, item, ctx.step, result) {
                ctx.flow.locate_failure(&mut report, ctx.step);
                if limit || args.stop_on_mismatch || report.stopped.is_some() || ctx.lost_lease {
                    break;
                }
            }
        }
        // Restore the desktop before releasing the input lock.
        ctx.end_sessions();
        if let Some(since) = ctx.last_input {
            *self.pending_read.lock().unwrap() = Some(super::settle::Pending {
                since, window: ctx.current.window().ok().map(|(_, w)| w.clone()),
            });
        }
        if let (Some(id), Some(tree)) = (ctx.current.window_id(), ctx.tracked.take()) {
            self.put_tracked(id, tree);
        }
        if let Some(id) = ctx.current.window_id() {
            report.window = Some(format_window_id(id));
            report.display = None;
        }
        report.reads = std::mem::take(&mut ctx.reads);
        report.skipped = std::mem::take(&mut ctx.flow.skipped);
        report.warnings = std::mem::take(&mut ctx.warnings);
        report.screenshots = std::mem::take(&mut ctx.screenshots);
        drop(ctx);
        drop(shared_releases);
        self.finish_run_report(&mut report, args.observe, started, cancel);
        Ok(report)
    }

    fn finish_run_report(
        &self,
        report: &mut RunReport,
        mode: Option<RunObserve>,
        started: Instant,
        cancel: &CancelToken,
    ) {
        report.warnings.extend(
            self.backend
                .operation_state_notes()
                .into_iter()
                .map(str::to_owned),
        );
        if let Some(mode) = mode.filter(|_| !cancel.is_cancelled()) {
            report.observation = Some((|| {
                let window = report.window.as_deref().ok_or_else(|| {
                    ToolError::new("no_window", "the plan ended on a display, not a window")
                })?;
                let (id, info) = self.resolve_window(window)?;
                let opts = ObserveOptions {
                    diff: matches!(mode, RunObserve::Diff),
                    ..ObserveOptions::default()
                };
                self.observe_window(id, &info, &opts, &|| cancel.is_cancelled())
            })());
        }
        #[cfg(not(test))]
        if !cancel.is_cancelled() {
            crate::banner::Banner::prewarm();
        }
        report.ms = started.elapsed().as_millis() as u64;
    }

    fn plan_input_guard(&self, app: Option<&AppInfo>, reads_only: bool) -> Box<dyn InputGuard> {
        if reads_only {
            self.backend.read_input_guard(app)
        } else {
            self.backend.input_guard(app)
        }
    }

    fn begin_session(&self, ctx: &mut RunCtx<'_, B::Element>, route: Route) -> Result<(), Flow> {
        match route {
            Route::Background => {
                let (_, win) = ctx.current.window()?;
                ctx.background.start(|| self.backend.begin_background(win))
            }
            Route::Takeover => {
                self.check_takeover_allowed()?;
                let target = match &ctx.current {
                    Current::Window(_, win) => SessionTarget::Window(win),
                    Current::Display(_) => SessionTarget::Screen,
                };
                ctx.takeover.start(|| self.backend.begin_takeover(target))
            }
        }
    }

    fn check_takeover_allowed(&self) -> Result<(), Flow> {
        if self.takeover_policy() == Takeover::Refuse {
            return Err(unsent("takeover_refused", policy::TAKEOVER_REFUSAL));
        }
        Ok(())
    }

    fn wait_for_idle(&self, ctx: &mut RunCtx<'_, B::Element>) -> Result<(), Flow> {
        use crate::backend::NoGuard;
        let unavailable = |detail| fail("user_activity_unavailable", detail);
        let timeout = || fail("user_active", "the user did not release input and remain idle before the timeout; no takeover began");
        let deadline = Instant::now() + ctx.idle.timeout;
        ctx.end_sessions();
        ctx.guard = Box::new(NoGuard);
        drop(ctx.lease.take());
        ctx.lost_lease = true;
        let mut probe = self.backend.idle_check(ctx.idle.quiet).map_err(unavailable)?;
        if let Some(warning) = probe.warning {
            ctx.warn(warning);
        }
        let idle = &mut probe.idle;
        loop {
            if ctx.cancel.is_cancelled() {
                return Err(Flow::Stop(StopReason::Cancelled));
            }
            if idle().map_err(unavailable)? {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let lock = if ctx.shared_lease {
                    None
                } else {
                    match self.lock.acquire(remaining.min(self.cfg.lock_timeout), || ctx.cancel.is_cancelled()) {
                        Ok(lock) => Some(lock),
                        Err(LockError::Busy) if Instant::now() >= deadline => break Err(timeout()),
                        Err(LockError::Busy) => return Err(Flow::Stop(StopReason::InputBusy)),
                        Err(LockError::Cancelled) => return Err(Flow::Stop(StopReason::Cancelled)),
                        Err(LockError::Io(e)) => return Err(fail("lock_error", e.to_string())),
                    }
                };
                if idle().map_err(unavailable)? {
                    let app = ctx.current.window().ok().map(|(_, w)| &w.app);
                    let guard = self.backend.input_guard(app);
                    if ctx.cancel.is_cancelled() {
                        return Err(Flow::Stop(StopReason::Cancelled));
                    }
                    if idle().map_err(unavailable)? && Instant::now() <= deadline {
                        ctx.lease = lock.map(|lock| RunLease::new(lock, ctx.recover_input));
                        ctx.lost_lease = false;
                        ctx.guard = guard;
                        ctx.warnings.extend(ctx.guard.warnings());
                        return self.check_stop(ctx);
                    }
                }
                drop(lock);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(timeout());
            }
            thread::sleep(left.min(self.cfg.poll_interval));
        }
    }

    fn prepare_takeover(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        preserve_focus: bool,
    ) -> Result<(), Flow> {
        self.check_takeover_allowed()?;
        if !matches!(ctx.takeover, SessionSlot::NotStarted) || ctx.idle.quiet.is_zero() {
            return Ok(());
        }
        let focus_lost = || unsent("focus_lost", "keyboard focus changed or could not be verified around the idle wait; no input was sent");
        let before = if preserve_focus {
            Some(self.idle_focus(ctx).ok_or_else(focus_lost)?)
        } else {
            None
        };
        self.wait_for_idle(ctx)?;
        if let Current::Window(id, previous) = &ctx.current {
            let window = self.backend.windows(&previous.app)
                .map_err(|e| backend_flow(e, "refreshing the target window").not_sent())?
                .into_iter().find(|w| w.element == previous.element && w.app.pid == previous.app.pid)
                .ok_or_else(|| unsent("window_gone", "the target window changed during the idle wait"))?;
            if safety::forbidden_reason(&window.app).is_some() {
                return Err(unsent("forbidden_app", safety::FORBIDDEN_REASON));
            }
            ctx.current = Current::Window(*id, window);
        }
        // Cached candidates may have been removed or recycled during the wait.
        ctx.tracked = None;
        ctx.live = None;
        ctx.read_live = false;
        if before.is_some_and(|before| self.idle_focus(ctx) != Some(before)) {
            return Err(focus_lost());
        }
        self.check_stop(ctx)
    }

    fn effective_delivery(&self, ctx: &RunCtx<'_, B::Element>, delivery: Delivery) -> Delivery {
        let takeover = Delivery { background: false, takeover: true };
        let fallback = Delivery { background: true, takeover: true };
        match self.takeover_policy() {
            Takeover::Explicit => delivery,
            Takeover::Refuse if delivery == Delivery::default() => Delivery { background: true, takeover: false },
            Takeover::Refuse => delivery,
            _ if matches!(ctx.current, Current::Display(_)) => takeover,
            Takeover::Always => takeover,
            Takeover::Foreground => {
                let is_focused = ctx.current.window().is_ok_and(|(_, window)| {
                    self.backend.window_states(&[window]).first().is_some_and(|state| state.focused)
                });
                if is_focused { takeover } else { fallback }
            }
            Takeover::Fallback if delivery == Delivery::default() => fallback,
            Takeover::Fallback => delivery,
        }
    }

    fn check_stop(&self, ctx: &mut RunCtx<'_, B::Element>) -> Result<(), Flow> {
        poll_stop(ctx.cancel, ctx.guard.as_mut()).map_or(Ok(()), |r| Err(Flow::Stop(r)))
    }

    /// Pauses in short slices so cancellation and user input are noticed.
    fn sleep_checked(&self, ctx: &mut RunCtx<'_, B::Element>, total: Duration) -> Result<(), Flow> {
        let end = Instant::now() + total;
        loop {
            self.check_stop(ctx)?;
            let now = Instant::now();
            if now >= end {
                return Ok(());
            }
            thread::sleep((end - now).min(Duration::from_millis(20)));
        }
    }

    fn run_item(&self, ctx: &mut RunCtx<'_, B::Element>, item: &Item) -> Result<(), Flow> {
        for (i, step) in item.steps.iter().enumerate() {
            ctx.step = Some(i);
            self.run_planned_step(ctx, step, &item.id)?;
        }
        ctx.step = None;
        if let Some(expect) = &item.expect {
            self.check_stop(ctx)?;
            let settle = ctx.settle;
            let expect = ctx.materialize_expect(expect, item.expect_template.as_deref())?;
            self.wait_expect(ctx, &expect, settle, "expect_mismatch")?;
        }
        Ok(())
    }

    fn run_step(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        step: &Step,
        item_id: &Value,
    ) -> Result<(), Flow> {
        match &step.op {
            Op::Gesture(steps) => self.inline_gesture(ctx, steps),
            Op::Sleep(ms) => self.sleep_checked(ctx, Duration::from_millis(*ms)),
            Op::Until { expect, timeout_ms } => {
                let timeout = timeout_ms.map(Duration::from_millis).unwrap_or(ctx.settle);
                self.wait_expect(ctx, expect, timeout, "wait_timeout")
            }
            Op::Window { filter, timeout_ms } => {
                let timeout = timeout_ms.map(Duration::from_millis).unwrap_or(ctx.settle);
                self.switch_window(ctx, filter, timeout)
            }
            Op::Activate => {
                ctx.current.window()?;
                self.prepare_takeover(ctx, false)?;
                self.begin_session(ctx, Route::Takeover)?;
                ctx.takeover.active().keep_in_front();
                if ctx.pending_focus.is_none() {
                    self.focus_window_changed(ctx);
                }
                Ok(())
            }
            Op::BringHere => {
                self.check_takeover_allowed()?;
                self.check_stop(ctx)?;
                ctx.end_sessions();
                let (id, win) = ctx.current.window()?;
                self.frames
                    .lock()
                    .unwrap()
                    .invalidate(&FrameTarget::Window(id));
                self.backend
                    .bring_here(win)
                    .map_err(|e| backend_flow(e, "moving the window"))
            }
            Op::Menu(path) => {
                let (_, win) = ctx.current.window()?;
                let win = win.clone();
                self.backend
                    .with_menu_window(&win, || {
                        if let Some(root) = self.backend.menu_bar(&win)? {
                            return Ok(self.press_menu_item(ctx, &[root], path));
                        }
                        if let Err(stop) = self.check_stop(ctx) {
                            return Ok(Err(stop));
                        }
                        let pending = self.before_focus_change(ctx, FocusRisk::Possible);
                        let menu = self.backend.exported_menu(&win, path, true);
                        if !matches!(
                            &menu,
                            Ok(None)
                                | Err(BackendError {
                                    kind: ErrorKind::Unsupported,
                                    ..
                                })
                        ) {
                            self.focus_changed(ctx, pending);
                        }
                        Ok(menu?.map(|_| ()).ok_or_else(|| {
                            fail(
                                "no_menu",
                                "this window has no accessible or exported menu bar",
                            )
                        }))
                    })
                    .map_err(|e| backend_flow(e, "menu bar"))?
            }
            Op::Paste { content, format } => self.paste_step(ctx, step, content, *format),
            Op::Click { .. }
            | Op::Move(_)
            | Op::Drag { .. }
            | Op::Scroll { .. }
            | Op::Key { .. }
            | Op::Type(_) => {
                if matches!(ctx.current, Current::Display(_))
                    || (step.delivery.takeover && !step.delivery.background)
                {
                    self.check_takeover_allowed()?;
                }
                let delivery = self.effective_delivery(ctx, step.delivery);
                let preserve_focus = step.target.is_none()
                    && matches!(step.op, Op::Key { .. } | Op::Type(_));
                let mut password_target = None;
                self.deliver(ctx, delivery, preserve_focus, |ctx, route| {
                    let input = self.prepare_input(ctx, step).map_err(Flow::not_sent)?;
                    if password_target.as_ref().is_some_and(|previous| {
                        !matches!(&input, PreparedInput::Focus(target, true) if &target.element == previous)
                    }) {
                        return Err(unsent("secure_field", "the explicit password target changed; no key was sent"));
                    }
                    let before = step.menu.as_ref()
                        .map(|_| self.open_menus(ctx))
                        .transpose().map_err(Flow::not_sent)?;
                    self.check_stop(ctx)?;
                    if let PreparedInput::Focus(resolved, true) = &input {
                        if matches!(&step.op, Op::Type(text) if text.contains(['\r', '\n', '\t'])) {
                            return Err(unsent("invalid_step", "type cannot send focus-changing control characters to an explicit password field; use key for a separate action"));
                        }
                        let element = &resolved.element;
                        let before = self.backend.secure_length(element);
                        let result = policy::with_secure_recipient(element, || {
                            self.begin_session(ctx, route)?;
                            self.synthetic_step(ctx, step, &input, route)
                        });
                        if matches!(route, Route::Background) && delivery.takeover
                            && matches!(&result, Err(Flow::Fail(f)) if can_retry_background(f))
                        {
                            password_target = Some(element.clone());
                        }
                        result.map_err(protect_secure_error)?;
                        let expected = match &step.op {
                            Op::Type(text) => before.and_then(|n| n.checked_add(self.backend.text_unit(element).of(text))),
                            _ => None,
                        };
                        self.confirm_secure_length(ctx, element, before, expected, matches!(step.op, Op::Key { .. }))?;
                    } else {
                        self.begin_session(ctx, route)?;
                        self.synthetic_step(ctx, step, &input, route)?;
                    }
                    if let Some((path, before)) = step.menu.as_ref().zip(before) {
                        self.finish_menu(ctx, path, &before, Some(route), Delivery::default())
                            .map_err(Flow::maybe_sent)?;
                    }
                    Ok(())
                })
            }
            op => {
                let target = step
                    .target
                    .as_ref()
                    .ok_or_else(|| fail("invalid_step", "step has no target"))?;
                let (resolved, info) = self.resolve_verified(ctx, target, ReadOpts::IDENTITY)
                    .map_err(Flow::not_sent)?;
                if !matches!(op, Op::Read(_)) {
                    if ctx
                        .current
                        .window()
                        .is_ok_and(|(_, win)| self.backend.window_minimized(win))
                    {
                        return Err(fail("window_unavailable", "minimized window references can be inspected, not acted on; restore and observe the exact window"));
                    }
                    check_enabled(&resolved, &info)?;
                }
                if ctx.cancel.is_cancelled() {
                    return Err(Flow::Stop(StopReason::Cancelled));
                }
                match op {
                    Op::Press | Op::Perform(_) => {
                        if matches!(op, Op::Perform(action)
                            if action.eq_ignore_ascii_case("raise") || action.eq_ignore_ascii_case("axraise"))
                        {
                            self.check_takeover_allowed()?;
                        }
                        check_not_secure(&resolved, &info)?;
                        let pending = self.before_focus_change(ctx, FocusRisk::Possible);
                        if let (Op::Press, Some(path)) = (op, step.menu.as_deref()) {
                            match self.backend.press_choice(&resolved.element, path) {
                                Ok(false) => {}
                                result => {
                                    if !result
                                        .as_ref()
                                        .is_err_and(|e| e.kind == ErrorKind::Unsupported)
                                    {
                                        self.focus_changed(ctx, pending);
                                    }
                                    return result
                                        .map(|_| ())
                                        .map_err(|e| backend_flow(e, &resolved.label));
                                }
                            }
                        }
                        let before = step
                            .menu
                            .as_ref()
                            .map(|_| self.open_menus(ctx))
                            .transpose()?;
                        let action = match op {
                            Op::Perform(action) => ActionKind::Named(action),
                            _ => ActionKind::Press,
                        };
                        self.check_stop(ctx)?;
                        let result = self.backend.perform_verified(
                            &resolved.element,
                            action,
                            step.menu.is_some(),
                            &info,
                        );
                        if !result
                            .as_ref()
                            .is_err_and(|e| e.kind == ErrorKind::Unsupported)
                        {
                            self.focus_changed(ctx, pending);
                        }
                        result.map_err(|e| match action {
                            ActionKind::Press => press_flow(e, &resolved.label),
                            ActionKind::Named(_) => backend_flow(e, &resolved.label),
                        })?;
                        if ctx.show_cursor && !info.secure && matches!(action, ActionKind::Press) {
                            if let Ok((_, win)) = ctx.current.window() {
                                self.overlay.press(win, &resolved.element);
                            }
                        }
                        if let Some((path, before)) = step.menu.as_ref().zip(before) {
                            self.finish_menu(ctx, path, &before, None, step.delivery)
                                .map_err(Flow::maybe_sent)?;
                        }
                        Ok(())
                    }
                    Op::Focus => {
                        let risk = if info.secure {
                            FocusRisk::Secure(resolved.element.clone())
                        } else {
                            FocusRisk::Explicit(resolved.element.clone())
                        };
                        let pending = self.before_focus_change(ctx, risk);
                        let result = self.backend.focus(&resolved.element);
                        if !result
                            .as_ref()
                            .is_err_and(|e| e.kind == ErrorKind::Unsupported)
                        {
                            self.focus_changed(ctx, pending);
                        }
                        result.map_err(|e| backend_flow(e, &resolved.label))
                    }
                    Op::SetValue(value) => {
                        if info.secure && self.policy.allow_secure_input {
                            let crate::backend::ValueArg::Text(text) = value else {
                                return Err(fail("invalid_step", "password fields require a string value"));
                            };
                            return self.secure_write(ctx, &resolved.element, SecureWrite::Replace(text));
                        }
                        check_not_secure(&resolved, &info)?;
                        self.check_stop(ctx)?;
                        self.backend
                            .set_value_verified(&resolved.element, value, &info)
                            .map_err(|e| backend_flow(e, &resolved.label))
                    }
                    Op::InsertText { text, at } => {
                        if info.secure && self.policy.allow_secure_input {
                            return self.secure_write(ctx, &resolved.element, SecureWrite::Insert(text, *at));
                        }
                        check_not_secure(&resolved, &info)?;
                        self.backend
                            .insert_text(&resolved.element, text, *at)
                            .map_err(|e| backend_flow(e, &resolved.label))
                    }
                    Op::SelectText { selection, place } => {
                        check_not_secure(&resolved, &info)?;
                        let text = self
                            .backend
                            .full_text(&resolved.element)
                            .map_err(|e| backend_flow(e, &resolved.label))?;
                        let range = selection_range(&text, selection, *place)
                            .map_err(|(reason, detail)| fail(reason, detail))?;
                        if ctx.cancel.is_cancelled() {
                            return Err(Flow::Stop(StopReason::Cancelled));
                        }
                        self.backend
                            .select_range(&resolved.element, &text, range)
                            .map_err(|e| backend_flow(e, &resolved.label))
                    }
                    Op::Read(alias) => {
                        self.check_readable(&resolved, &info)?;
                        let info =
                            verify_read(&resolved, self.read_node(&resolved.element, VALUE_OPTS))?;
                        self.check_readable(&resolved, &info)?;
                        let key = match alias {
                            Some(key) => key.clone(),
                            None => read_key(
                                &ctx.reads,
                                item_id,
                                ctx.step.expect("read runs in a step"),
                            ),
                        };
                        if alias.is_some() {
                            ctx.flow.bind_read(key.clone());
                        }
                        ctx.reads.insert(key, info.value.unwrap_or_default());
                        Ok(())
                    }
                    _ => unreachable!("other ops were handled above"),
                }
            }
        }
    }

    fn check_readable(&self, resolved: &Resolved<B::Element>, info: &NodeInfo) -> Result<(), Flow> {
        if self.policy.allow_secure_input && info.secure {
            return Err(fail("secure_field", "a password field's value is never read"));
        }
        check_not_secure(resolved, info)
    }

    fn secure_write(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        element: &B::Element,
        write: SecureWrite<'_>,
    ) -> Result<(), Flow> {
        self.check_stop(ctx)?;
        let expected = self.backend.write_secure(element, write).map_err(|error| {
            if let Some(hint) = error.preflight {
                unsent("secure_field", hint)
            } else {
                protect_secure_error(backend_flow(error, "password field"))
            }
        })?;
        self.confirm_secure_length(ctx, element, None, expected, false)
    }

    fn confirm_secure_length(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        element: &B::Element,
        before: Option<usize>,
        expected: Option<usize>,
        changed: bool,
    ) -> Result<(), Flow> {
        if expected.is_some() || (changed && before.is_some()) {
            let deadline = Instant::now() + Duration::from_millis(100);
            loop {
                self.check_stop(ctx)?;
                if self.backend.secure_length(element).is_some_and(|length| {
                    expected == Some(length) || (changed && before != Some(length))
                }) {
                    return Ok(());
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                self.sleep_checked(ctx, self.cfg.poll_interval.min(deadline - now))?;
            }
        }
        ctx.warn(policy::SECURE_UNCONFIRMED);
        Ok(())
    }

    fn switch_window(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        filter: &WindowFilter,
        timeout: Duration,
    ) -> Result<(), Flow> {
        let deadline = Instant::now() + timeout;
        let mut watch = (!timeout.is_zero()).then(|| self.backend.watch_windows()).flatten();
        loop {
            let mut windows = self.find_windows(filter).map_err(tool_flow)?;
            if windows.len() == 1 {
                let (id, win) = windows.pop().expect("one window");
                if safety::forbidden_reason(&win.app).is_some() {
                    return Err(fail(
                        "forbidden_app",
                        format!("{}: {}", win.app.name, safety::FORBIDDEN_REASON),
                    ));
                }
                self.check_stop(ctx)?;
                if ctx.current.window_id() != Some(id) {
                    self.rebind_focus(ctx, id, &win);
                    ctx.end_sessions();
                    if let (Some(old), Some(tree)) = (ctx.current.window_id(), ctx.tracked.take()) {
                        self.put_tracked(old, tree);
                    }
                    self.backend.prepare_app(&win.app);
                    ctx.guard = self.plan_input_guard(Some(&win.app), ctx.reads_only);
                    ctx.warnings.extend(ctx.guard.warnings());
                    ctx.current = Current::Window(id, win);
                    ctx.live = None;
                    ctx.read_live = false;
                }
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                if windows.is_empty() {
                    return Err(unsent(
                        "no_window",
                        "no window matches; check app and title with desktop_windows",
                    ));
                }
                let candidates = windows
                    .iter()
                    .take(6)
                    .map(|(id, w)| {
                        format!("{} {:?} {:?}", format_window_id(*id), w.app.name, w.title)
                    })
                    .collect::<Vec<_>>();
                return Err(unsent(
                    "ambiguous_window",
                    format!(
                        "{} windows match: {}; narrow app or title",
                        windows.len(),
                        candidates.join(", ")
                    ),
                ));
            }
            crate::backend::wait_for_window_change(
                &mut watch, deadline.min(now + self.cfg.poll_interval), || self.check_stop(ctx),
            )?;
        }
    }

    /// Replay input only if the background route guaranteed it sent nothing.
    fn deliver(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        delivery: Delivery,
        preserve_focus: bool,
        mut action: impl FnMut(&mut RunCtx<'_, B::Element>, Route) -> Result<(), Flow>,
    ) -> Result<(), Flow> {
        if delivery.background {
            match action(ctx, Route::Background) {
                Err(Flow::Fail(f)) if can_retry_background(&f) => {
                    if self.takeover_policy() == Takeover::Refuse {
                        return Err(unsent("takeover_refused", policy::TAKEOVER_REFUSAL));
                    }
                    if !delivery.takeover {
                        return Err(Flow::Fail(f));
                    }
                }
                result => return result,
            }
        }
        self.check_stop(ctx)?;
        self.prepare_takeover(ctx, preserve_focus)?;
        action(ctx, Route::Takeover)?;
        if delivery.background && !ctx.used_fallback {
            ctx.warnings.push("Background input was unavailable; used takeover instead.".into());
            ctx.used_fallback = true;
        }
        Ok(())
    }

    fn prepare_input<'a>(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        step: &'a Step,
    ) -> Result<PreparedInput<'a, B::Element>, Flow> {
        let mut prepare_point = |point: &'a Point| match point {
            Point::Pixel(pixel) => Ok(PreparedPoint::Pixel(pixel)),
            Point::Element(target) => {
                let (resolved, info) = self.resolve_verified(ctx, target, ReadOpts::IDENTITY)?;
                check_enabled(&resolved, &info)?;
                Ok(PreparedPoint::Element(resolved, info.secure))
            }
        };
        match &step.op {
            Op::Click { point, .. } | Op::Move(point) | Op::Scroll { point, .. } => {
                prepare_point(point).map(PreparedInput::Point)
            }
            Op::Drag { path, .. } => path
                .iter()
                .map(prepare_point)
                .collect::<Result<_, _>>()
                .map(PreparedInput::Path),
            Op::Key { .. } | Op::Type(_) | Op::Paste { .. } => {
                if let Some(target) = &step.target {
                    let (resolved, info) =
                        self.resolve_verified(ctx, target, ReadOpts::IDENTITY)?;
                    if !self.policy.allow_secure_input {
                        check_not_secure(&resolved, &info)?;
                    }
                    check_enabled(&resolved, &info)?;
                    Ok(PreparedInput::Focus(resolved, info.secure))
                } else {
                    Ok(PreparedInput::None)
                }
            }
            _ => unreachable!("not a synthetic step"),
        }
    }

    fn synthetic_step(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        step: &Step,
        input: &PreparedInput<'_, B::Element>,
        route: Route,
    ) -> Result<(), Flow> {
        let mut frame = None;
        match (&step.op, input) {
            (Op::Click { opts, .. }, PreparedInput::Point(point)) => {
                // The takeover helper may scroll an element into view. A
                // background refusal must precede any such side effect.
                let (x, y) = if let (Route::Takeover, PreparedPoint::Element(resolved, _)) =
                    (route, point)
                {
                    let (_, win) = ctx.current.window()?;
                    let point = self
                        .backend
                        .click_point(win, &resolved.element)
                        .map_err(|e| backend_flow(e, &resolved.label))?
                        .ok_or_else(|| {
                            fail(
                                "offscreen",
                                format!(
                                    "{} has no reachable click point; nothing was clicked",
                                    resolved.label
                                ),
                            )
                        })?;
                    let info = verify_read(
                        resolved,
                        self.read_node(&resolved.element, ReadOpts::IDENTITY),
                    )?;
                    check_enabled(resolved, &info)?;
                    point
                } else {
                    self.resolve_point(ctx, point, &mut frame)?
                };
                let held = !opts.keys.is_empty() || !opts.modifiers.is_empty();
                let plain = opts.button == crate::backend::Button::Left
                    && opts.count == 1
                    && opts.hold.is_zero()
                    && !opts.opens_menu
                    && !held;
                let risk = self.pointer_focus_risk(ctx, point, x, y, plain);
                if held {
                    self.check_pointer_keys(ctx, &risk)?;
                }
                let pending = self.before_focus_change(ctx, risk);
                self.check_stop(ctx)?;
                let result = self.overlay.click_action(ctx.show_cursor, (x, y), opts, || {
                    ctx.with_input(route, |s, stop| s.click(x, y, opts, stop))
                });
                self.pointer_focus_changed(ctx, pending, &result, opts.count == 1 && !held);
                result
            }
            (Op::Move(_), PreparedInput::Point(point)) => {
                let (x, y) = self.resolve_point(ctx, point, &mut frame)?;
                self.check_cancel(ctx)?;
                self.overlay.point_action(ctx.show_cursor, (x, y), || {
                    ctx.with_input(route, |s, stop| s.move_to(x, y, stop))
                })
            }
            (Op::Drag { opts, .. }, PreparedInput::Path(path)) => {
                let points = path
                    .iter()
                    .map(|point| self.resolve_point(ctx, point, &mut frame))
                    .collect::<Result<Vec<_>, _>>()?;
                let risk = self.pointer_focus_risk(ctx, &path[0], points[0].0, points[0].1, false);
                if !opts.keys.is_empty() || !opts.modifiers.is_empty() {
                    self.check_pointer_keys(ctx, &risk)?;
                }
                let pending = self.before_focus_change(ctx, risk);
                self.check_cancel(ctx)?;
                let result = self.overlay.drag_action(
                    ctx.show_cursor, &points, opts.duration, matches!(route, Route::Takeover),
                    || ctx.with_input(route, |s, stop| s.drag(&points, opts, stop)),
                );
                self.pointer_focus_changed(ctx, pending, &result, false);
                result
            }
            (
                Op::Scroll {
                    dx, dy, modifiers, ..
                },
                PreparedInput::Point(point),
            ) => {
                let (x, y) = self.resolve_point(ctx, point, &mut frame)?;
                let pending = if modifiers.is_empty() {
                    None
                } else {
                    let risk = self.pointer_focus_risk(ctx, point, x, y, false);
                    self.check_pointer_keys(ctx, &risk)?;
                    self.before_focus_change(ctx, risk)
                };
                self.check_cancel(ctx)?;
                let result = self.overlay.point_action(ctx.show_cursor, (x, y), || {
                    ctx.with_input(route, |s, stop| s.scroll(x, y, *dx, *dy, *modifiers, stop))
                });
                if !modifiers.is_empty() {
                    self.pointer_focus_changed(ctx, pending, &result, false);
                }
                result
            }
            (Op::Key { keys, hold }, input) => self.key_step(ctx, route, keys, *hold, input),
            (Op::Type(text), input) => self.type_step(ctx, route, text, input),
            _ => unreachable!("not a synthetic step"),
        }
    }

    fn key_step(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        route: Route,
        keys: &Keys,
        hold: Duration,
        input: &PreparedInput<'_, B::Element>,
    ) -> Result<(), Flow> {
        self.check_stop(ctx)?;
        let mut session = std::mem::replace(ctx.input_slot(route), SessionSlot::NotStarted);
        let mut declined = None;
        let mut pending = None;
        let mut run = |send: &mut crate::backend::takeover::KeySender<'_>| {
            let direct = self.bind_background_recipient(ctx, input, route)
                .map_err(|flow| record_input_decline(&mut declined, flow))?;
            let recipient = self.focus_for_input(ctx, input, direct)
                .map_err(|flow| record_input_decline(&mut declined, flow))?;
            self.confirm_recipient(ctx, &recipient)
                .map_err(|flow| record_input_decline(&mut declined, flow))?;
            let shifts_focus = match keys {
                Keys::Simultaneous(_) => true,
                Keys::Chord(combo) => !combo.modifiers.is_empty()
                    || !matches!(
                        combo.key,
                        Key::Char(_)
                            | Key::Backspace
                            | Key::ForwardDelete
                            | Key::Left
                            | Key::Right
                            | Key::Up
                            | Key::Down
                            | Key::Home
                            | Key::End
                            | Key::PageUp
                            | Key::PageDown
                    ),
            };
            let next = match &recipient {
                KeyboardRecipient::SecureFocus(element) => {
                    Some(Some(PendingFocus::after_secure_input((*element).clone(), shifts_focus)))
                }
                KeyboardRecipient::Focused if shifts_focus => {
                    Some(self.before_focus_change(ctx, FocusRisk::Possible))
                }
                _ => None,
            };
            self.check_stop(ctx)
                .map_err(|flow| record_input_decline(&mut declined, flow))?;
            pending = next;
            let mut reason = None;
            let result = send(&mut || {
                reason = reason.or_else(|| poll_stop(ctx.cancel, ctx.guard.as_mut()));
                reason.is_some()
            });
            if let Some(reason) = reason.or_else(|| poll_stop(ctx.cancel, ctx.guard.as_mut())) {
                return Err(record_input_decline(&mut declined, Flow::Stop(reason)));
            }
            result
        };
        let result = match keys {
            Keys::Chord(combo) => session.active().key_transaction(combo, hold, &mut run),
            Keys::Simultaneous(keys) => session.active().hold_keys_transaction(keys, hold, &mut run),
        };
        *ctx.input_slot(route) = session;
        let result = keyboard_result(ctx, result, declined);
        if let Some(pending) = pending {
            self.pointer_focus_changed(ctx, pending, &result, false);
        }
        result
    }

    fn type_step(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        route: Route,
        text: &str,
        input: &PreparedInput<'_, B::Element>,
    ) -> Result<(), Flow> {
        self.check_stop(ctx)?;
        if text.is_empty() {
            return Ok(());
        }
        let direct = self.bind_background_recipient(ctx, input, route)?;
        ctx.with_input(route, |s, _| s.check_text(text)).map_err(Flow::not_sent)?;
        // Keep one process-local key window prepared while checking live focus
        // before focusing the target and before each permitted piece.
        let mut session = std::mem::replace(ctx.input_slot(route), SessionSlot::NotStarted);
        let mut declined = None;
        let result = session.active().type_transaction(&mut |send| {
            let recipient = self.focus_for_input(ctx, input, direct)
                .map_err(|flow| record_input_decline(&mut declined, flow))?;
            let mut attempted = false;
            let result = self.type_pieces(ctx, text, &recipient, &mut |piece| {
                attempted = true;
                send(piece)
            }, &mut declined);
            if let (true, KeyboardRecipient::SecureFocus(element)) = (attempted, recipient) {
                self.focus_changed(ctx, Some(PendingFocus::after_secure_input(element.clone(), false)));
            }
            result
        });
        *ctx.input_slot(route) = session;
        keyboard_result(ctx, result, declined)
    }

    fn type_pieces(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        mut remaining: &str,
        recipient: &KeyboardRecipient<'_, B::Element>,
        send: &mut TextSender<'_>,
        declined: &mut Option<Flow>,
    ) -> Result<(), TakeoverError> {
        let mut sent = false;
        let direct = matches!(recipient, KeyboardRecipient::Direct);
        let has_return = !direct && remaining.contains(['\r', '\n']);
        let mut editor = None;
        let mut decline = |flow: Flow, sent| {
            record_input_decline(declined, if sent { flow.maybe_sent() } else { flow })
        };
        let control = |c| matches!(c, '\t' | '\r' | '\n');
        while !remaining.is_empty() {
            let end = remaining
                .char_indices()
                .nth(TYPE_CHUNK_CHARS)
                .map_or(remaining.len(), |(i, _)| i);
            let end = if direct {
                end
            } else {
                remaining[..end].find(control).map_or(end, |i| i.max(1))
            };
            let (piece, rest) = remaining.split_at(end);
            self.confirm_recipient(ctx, recipient).map_err(|flow| decline(flow, sent))?;
            if !sent && has_return {
                editor = self.typed_editor(ctx);
            }
            let shifts_focus = !direct && piece.starts_with(control);
            let pending = if shifts_focus {
                // The earlier pieces must all have landed before Return can be
                // distinguished from any of them arriving late.
                let tracked = if matches!(piece, "\r" | "\n") {
                    match &editor {
                        Some(editor)
                            if self
                                .wait_for_typed_length(ctx, editor)
                                .map_err(|flow| decline(flow, sent))? =>
                        {
                            Some(editor.before_return())
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                if tracked.is_none() {
                    editor = None;
                }
                tracked.or_else(|| self.before_focus_change(ctx, FocusRisk::Possible))
            } else {
                None
            };
            self.check_stop(ctx).map_err(|flow| decline(flow, sent))?;
            let result = send(piece);
            if shifts_focus
                && !matches!(&result, Err(e) if e.kind == TakeoverErrorKind::BackgroundUnavailable)
            {
                self.focus_changed(ctx, pending);
            }
            if let Some(reason) = poll_stop(ctx.cancel, ctx.guard.as_mut()) {
                return Err(decline(Flow::Stop(reason), sent));
            }
            if let Err(e) = result {
                return Err(
                    if sent && e.kind == TakeoverErrorKind::BackgroundUnavailable {
                        TakeoverError::failed("background delivery became unavailable after typing began; the step was not replayed")
                    } else {
                        e
                    },
                );
            }
            if let Some(tracked) = &mut editor {
                if !tracked.advance(piece) {
                    editor = None;
                } else if shifts_focus {
                    // Only the same live editor at exactly the expected count
                    // can confirm a Return. Any mismatch keeps the normal guard.
                    if self
                        .wait_for_typed_length(ctx, tracked)
                        .map_err(|flow| decline(flow, true))?
                    {
                        self.focus_changed(ctx, None);
                    } else {
                        editor = None;
                    }
                }
            }
            remaining = rest;
            sent = true;
        }
        Ok(())
    }

    fn check_cancel(&self, ctx: &RunCtx<'_, B::Element>) -> Result<(), Flow> {
        if ctx.cancel.is_cancelled() {
            return Err(Flow::Stop(StopReason::Cancelled));
        }
        Ok(())
    }

    fn resolve_point(
        &self,
        ctx: &RunCtx<'_, B::Element>,
        point: &PreparedPoint<'_, B::Element>,
        frame: &mut Option<(FrameTarget, Option<Rect>)>,
    ) -> Result<(f64, f64), Flow> {
        match point {
            PreparedPoint::Element(resolved, _) => {
                let (_, win) = ctx.current.window()?;
                self.backend
                    .frame(win, &resolved.element)
                    .map_err(|e| backend_flow(e, &resolved.label))?
                    .filter(Rect::is_usable)
                    .map(|frame| frame.center())
                    .ok_or_else(|| {
                        fail(
                            "offscreen",
                            format!(
                                "{} has no frame on the screen; nothing was sent",
                                resolved.label
                            ),
                        )
                    })
            }
            PreparedPoint::Pixel(pixel) => {
                let (target, window) = frame.get_or_insert_with(|| match &ctx.current {
                    Current::Window(id, win) => {
                        let state = self.backend.window_states(&[win]);
                        (
                            FrameTarget::Window(*id),
                            state.first().and_then(|s| s.frame),
                        )
                    }
                    Current::Display(id) => (FrameTarget::Display(id.clone()), None),
                });
                self.resolve_input_point(target, *window, super::capture::FramePoint {
                    x: pixel.x, y: pixel.y, frame: pixel.frame,
                }).map_err(tool_flow)
            }
        }
    }

    fn confirm_recipient(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        recipient: &KeyboardRecipient<'_, B::Element>,
    ) -> Result<(), Flow> {
        match recipient {
            KeyboardRecipient::Focused => self.confirm_focus(ctx),
            KeyboardRecipient::Direct => Ok(()),
            KeyboardRecipient::SecureFocus(element) => self.confirm_secure_focus(ctx, element),
        }
    }

    fn bind_background_recipient(
        &self,
        ctx: &RunCtx<'_, B::Element>,
        input: &PreparedInput<'_, B::Element>,
        route: Route,
    ) -> Result<bool, Flow> {
        if !matches!(route, Route::Background) {
            return Ok(false);
        }
        let (_, win) = ctx.current.window()?;
        let target = match input {
            PreparedInput::Focus(resolved, _) => Some(&resolved.element),
            _ => None,
        };
        self.backend.background_target(win, target)
            .map(|bound| bound && target.is_some())
            .map_err(|e| takeover_flow(&e, "input").not_sent())
    }

    fn focus_for_input<'a>(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        input: &'a PreparedInput<'_, B::Element>,
        direct: bool,
    ) -> Result<KeyboardRecipient<'a, B::Element>, Flow> {
        let PreparedInput::Focus(resolved, secure) = input else {
            return Ok(KeyboardRecipient::Focused);
        };
        let recipient = if *secure {
            KeyboardRecipient::SecureFocus(&resolved.element)
        } else {
            KeyboardRecipient::Focused
        };
        let info = verify_read(
            resolved,
            self.read_node(&resolved.element, ReadOpts::IDENTITY),
        )?;
        if !*secure || !info.secure {
            check_not_secure(resolved, &info)?;
            if *secure {
                return Err(fail("stale_ref", "the explicit password field is no longer secure; no key was sent"));
            }
        }
        check_enabled(resolved, &info)?;
        if direct {
            return Ok(KeyboardRecipient::Direct);
        }
        if info.states.focused {
            return Ok(recipient);
        }
        self.check_cancel(ctx)?;
        let focus_error = |e: BackendError| {
            fail(
                "focus_failed",
                format!("{}: {}; nothing was sent", resolved.label, e.message),
            )
        };
        self.confirm_before_target_focus(ctx)?;
        let pending = self.before_focus_change(ctx, FocusRisk::Explicit(resolved.element.clone()));
        self.check_stop(ctx)?;
        let result = self.backend.focus(&resolved.element);
        if !result
            .as_ref()
            .is_err_and(|e| e.kind == ErrorKind::Unsupported)
        {
            self.focus_changed(ctx, pending);
        }
        result.map_err(focus_error)?;
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            self.check_stop(ctx)?;
            let info = verify_read(
                resolved,
                self.read_node(&resolved.element, ReadOpts::IDENTITY),
            )
            .map_err(|_| {
                fail(
                    "focus_failed",
                    format!(
                        "{} could not be verified after focusing; nothing was sent",
                        resolved.label
                    ),
                )
            })?;
            if !*secure {
                check_not_secure(resolved, &info)?;
            } else if !info.secure {
                return Err(fail("stale_ref", "the explicit password field is no longer secure; no key was sent"));
            }
            if info.states.focused {
                check_enabled(resolved, &info)?;
                return Ok(recipient);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(fail(
                    "focus_failed",
                    format!(
                        "{} did not report keyboard focus; nothing was sent",
                        resolved.label
                    ),
                ));
            }
            thread::sleep(self.cfg.poll_interval.min(deadline - now));
        }
    }

    fn open_menus(&self, ctx: &RunCtx<'_, B::Element>) -> Result<Vec<B::Element>, Flow> {
        let (_, win) = ctx.current.window()?;
        self.backend
            .open_menus(win)
            .map_err(|e| backend_flow(e, "open menus"))
    }

    fn press_menu_item(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        roots: &[B::Element],
        path: &[String],
    ) -> Result<(), Flow> {
        let item = self
            .find_menu_item(roots, path)
            .map_err(|(reason, detail)| fail(reason, detail))?;
        self.check_stop(ctx)?;
        let pending = self.before_focus_change(ctx, FocusRisk::Possible);
        let result = self.backend.activate_menu_item(&item);
        if !result
            .as_ref()
            .is_err_and(|e| e.kind == ErrorKind::Unsupported)
        {
            self.focus_changed(ctx, pending);
        }
        result.map_err(|e| press_flow(e, "menu item"))
    }

    fn finish_menu(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        path: &[String],
        before: &[B::Element],
        route: Option<Route>,
        cleanup_delivery: Delivery,
    ) -> Result<(), Flow> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut roots = Vec::new();
        let result = loop {
            if let Err(stop) = self.check_stop(ctx) {
                break Err(stop);
            }
            roots = match self.open_menus(ctx) {
                Ok(roots) => roots,
                Err(e) => break Err(e),
            };
            let fresh: Vec<_> = roots
                .iter()
                .filter(|el| !before.contains(el))
                .cloned()
                .collect();
            if !fresh.is_empty() {
                roots = fresh;
                break self.press_menu_item(ctx, &roots, path);
            }
            if Instant::now() >= deadline {
                // Some toolkits reuse the same menu object for several popups.
                // Only accept an existing root if it now holds the requested item.
                if !roots.is_empty() {
                    if let Ok(item) = self.find_menu_item(&roots, path) {
                        break self.check_stop(ctx).and_then(|()| {
                            self.backend
                                .activate_menu_item(&item)
                                .map_err(|e| press_flow(e, "menu item"))
                        });
                    }
                }
                roots.clear();
                break Err(fail(
                    "no_menu",
                    "the action did not open an accessible menu within 2 seconds",
                ));
            }
            thread::sleep(self.cfg.poll_interval);
        };
        if matches!(result, Err(Flow::Fail(_))) && !roots.is_empty() {
            let closed = roots.iter().any(|menu| {
                self.read_node(
                    menu,
                    ReadOpts {
                        actions: true,
                        ..ReadOpts::IDENTITY
                    },
                )
                .is_ok_and(|info| {
                    info.actions
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case("cancel"))
                }) && self
                    .backend
                    .perform(menu, ActionKind::Named("cancel"))
                    .is_ok()
            });
            if !closed {
                let escape = KeyCombo {
                    key: Key::Escape,
                    modifiers: Modifiers::default(),
                };
                let send = |ctx: &mut RunCtx<'_, B::Element>, route| {
                    self.check_stop(ctx)?;
                    if !self.open_menus(ctx)?.iter().any(|menu| roots.contains(menu)) {
                        return Ok(());
                    }
                    self.begin_session(ctx, route)?;
                    if !self.open_menus(ctx)?.iter().any(|menu| roots.contains(menu)) {
                        return Ok(());
                    }
                    ctx.with_input(route, |s, stop| s.key(&escape, Duration::ZERO, stop))
                };
                let cleanup = match route {
                    Some(route) => send(ctx, route),
                    None if cleanup_delivery != Delivery::default() => {
                        self.deliver(ctx, cleanup_delivery, false, send)
                    }
                    None => Err(fail(
                        "menu_cleanup",
                        "no cancel action or authorized keyboard delivery",
                    )),
                };
                if let Err(error) = cleanup {
                    if matches!(error, Flow::Stop(_)) || ctx.lost_lease {
                        return Err(error);
                    }
                    if let Flow::Fail(f) = error {
                        ctx.warnings.push(format!(
                            "Could not close the opened menu: {}.",
                            f.detail.unwrap_or_else(|| f.reason.into())
                        ));
                    }
                }
            }
        }
        result
    }

    /// Polls `expect` until it holds or `timeout` passes. `timeout_reason` names
    /// the failure when the last observation was a plain mismatch.
    fn wait_expect(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        expect: &Expect,
        timeout: Duration,
        timeout_reason: &'static str,
    ) -> Result<(), Flow> {
        let deadline = Instant::now() + timeout;
        loop {
            self.check_stop(ctx)?;
            // Take the cursor before the read so a change during it can wake us.
            let cursor = match (&ctx.current, expect) {
                (Current::Window(_, win), Expect::Element { .. }) => self
                    .backend
                    .event_cursor(&win.element)
                    .map(|cursor| (win.element.clone(), cursor)),
                _ => None,
            };
            let last = match self.eval_expect(ctx, expect) {
                Ok(Eval::Match) => return Ok(()),
                Ok(Eval::Mismatch(actual)) => StepFailure {
                    reason: timeout_reason,
                    detail: None,
                    expected: Some(expect.describe_expected()),
                    actual: Some(actual),
                    delivery: InputDelivery::NotSent,
                },
                Err(Flow::Fail(f)) if is_transient(f.reason) => f,
                Err(other) => return Err(other),
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Flow::Fail(last).not_sent());
            }
            let wait = remaining.min(self.cfg.poll_interval);
            // GTK and other apps can omit events; still poll at the existing
            // cadence when no event arrives, including to check cancellation.
            if !cursor
                .is_some_and(|(window, cursor)| self.backend.wait_for_event(&window, cursor, wait))
            {
                thread::sleep(wait);
            }
        }
    }

    fn eval_expect(&self, ctx: &mut RunCtx<'_, B::Element>, expect: &Expect) -> Result<Eval, Flow> {
        self.eval_condition(ctx, expect, false)
    }

    fn eval_condition(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        expect: &Expect,
        complete: bool,
    ) -> Result<Eval, Flow> {
        let (target, condition) = match expect {
            Expect::Window { filter, exists } => {
                let windows = self.find_windows(filter).map_err(tool_flow)?;
                return Ok(present(!windows.is_empty(), *exists));
            }
            Expect::Element { target, condition } => (target, condition),
        };
        if let Condition::Present(exists) = condition {
            // Verifying a candidate live suffices for presence. A cached miss
            // however is not evidence of absence.
            return match self.resolve_target(ctx, target, ReadOpts::IDENTITY, complete || !*exists) {
                Ok(_) => Ok(present(true, *exists)),
                Err(Flow::Fail(f))
                    if f.reason == "not_found"
                        || (matches!(target, Target::Ref(_) | Target::Var(_)) && f.reason == "stale_ref") =>
                {
                    if *exists {
                        Err(Flow::Fail(f))
                    } else {
                        Ok(Eval::Match)
                    }
                }
                Err(other) => Err(other),
            };
        }
        let wants_value = matches!(condition, Condition::Equals(_) | Condition::Pattern(_));
        let opts = ReadOpts {
            value: if wants_value {
                ValueRead::Always
            } else {
                ValueRead::Skip
            },
            actions: false,
            checked: matches!(
                condition,
                Condition::State(StateCheck::Checked | StateCheck::Unchecked)
            ),
        };
        let (resolved, info) = if self.policy.allow_secure_input && wants_value {
            let (resolved, info) = self.resolve_target(ctx, target, ReadOpts::IDENTITY, complete)?;
            self.check_readable(&resolved, &info)?;
            let info = verify_read(&resolved, self.read_node(&resolved.element, opts))?;
            (resolved, info)
        } else {
            self.resolve_target(ctx, target, opts, complete)?
        };
        if wants_value {
            self.check_readable(&resolved, &info)?;
        }
        let value = info.value.as_deref().unwrap_or("");
        let matched = match condition {
            Condition::Equals(want) => value == want,
            Condition::Pattern(re) => re.is_match(value),
            Condition::State(check) => state_holds(*check, &info.states),
            Condition::Present(_) => unreachable!("handled above"),
        };
        if matched {
            return Ok(Eval::Match);
        }
        Ok(Eval::Mismatch(match condition {
            Condition::State(_) => state_summary(&info.states),
            _ => info.value.unwrap_or_default(),
        }))
    }

    fn resolve_live_query(
        &self,
        ctx: &RunCtx<'_, B::Element>,
        query: &Query<'_>,
        opts: ReadOpts,
    ) -> Result<(Resolved<B::Element>, NodeInfo), Flow> {
        let (id, win) = ctx.current.window()?;
        let opts_for_match = if query.value.is_some() {
            VALUE_OPTS
        } else {
            ReadOpts::IDENTITY
        };
        let collected = self
            .collect_tree(
                &win.element,
                usize::MAX,
                self.cfg.snapshot_max_nodes,
                opts_for_match,
                &|| ctx.cancel.is_cancelled(),
            )
            .map_err(|e| backend_flow(e, "window"))?;
        if collected.tree.stopped || ctx.cancel.is_cancelled() {
            return Err(Flow::Stop(StopReason::Cancelled));
        }
        if collected.tree.truncated {
            return Err(fail(
                "tree_truncated",
                "could not read the complete window; use a known reference",
            ));
        }
        if !collected.reliable {
            return Err(fail("backend_error", "the window changed or could not be read completely; try again or use a known reference"));
        }
        self.intern_tree(id, &collected.tree);
        let resolved = self.find_query(&collected.tree, query)?;
        let read_opts = if query.value.is_some() {
            ReadOpts {
                value: ValueRead::Always,
                ..opts
            }
        } else {
            opts
        };
        let info = verify_read(&resolved, self.read_node(&resolved.element, read_opts))?;
        if !query.matches(&info) {
            return Err(changed_during_lookup(query));
        }
        Ok((resolved, info))
    }

    /// No cached identity is enough to send input or evaluate an expectation.
    fn resolve_verified(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        target: &Target,
        opts: ReadOpts,
    ) -> Result<(Resolved<B::Element>, NodeInfo), Flow> {
        self.resolve_target(ctx, target, opts, false)
    }

    fn resolve_target(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        target: &Target,
        opts: ReadOpts,
        live: bool,
    ) -> Result<(Resolved<B::Element>, NodeInfo), Flow> {
        let (window_id, _) = ctx.current.window()?;
        match target {
            Target::Var(name) => self.resolve_binding(ctx, window_id, name, opts),
            Target::Ref(id) => {
                let entry = self.refs.lock().unwrap().get(*id).cloned();
                let label = format_ref(*id);
                let Some(entry) = entry else {
                    return Err(fail(
                        "unknown_ref",
                        format!(
                            "{label} is not known; run desktop_observe to get current references"
                        ),
                    ));
                };
                if entry.window != window_id {
                    return Err(fail(
                        "wrong_window",
                        format!(
                            "{label} belongs to window {}, not {}",
                            format_window_id(entry.window),
                            format_window_id(window_id)
                        ),
                    ));
                }
                let resolved = Resolved {
                    element: entry.element,
                    role: entry.role,
                    name: entry.name,
                    label,
                };
                let read = self.read_node(&resolved.element, opts);
                if cfg!(target_os = "macos") {
                    if let Ok(info) = &read {
                        if info.role != resolved.role || info.name != resolved.name {
                            let new = self.refs.lock().unwrap().intern(
                                &resolved.element,
                                &info.role,
                                info.name.as_deref(),
                                window_id,
                            );
                            return Err(fail("stale_ref", format!(
                                "{} now reads as {}; its new reference is {}; verify it before acting; nothing was sent",
                                resolved.label, describe_identity(&info.role, info.name.as_deref()), format_ref(new)
                            )));
                        }
                    } else if (entry.unique_in_full_window || entry.row.is_some())
                        && read.as_ref().is_err_and(|e| e.kind == ErrorKind::Stale)
                    {
                        if let Some((replacement, basis)) =
                            self.replacement_ref(ctx, window_id, &resolved, entry.row.as_ref())
                        {
                            return Err(fail("stale_ref", format!(
                                "{} was removed; {} is the only currently observed control with {basis}. Verify it before acting; nothing was sent",
                                resolved.label, replacement
                            )));
                        }
                    }
                }
                let info = verify_read(&resolved, read)?;
                Ok((resolved, info))
            }
            Target::Query {
                role,
                name,
                contains,
                value,
                nth,
            } => {
                let role = role.as_deref().map(normalize_role);
                let query = Query {
                    role: role.as_deref(),
                    name: name.as_deref(),
                    contains_lower: contains.as_ref().map(|s| s.to_lowercase()),
                    value: value.as_deref(),
                    nth: *nth,
                    label: target.describe(),
                };
                // Values can change without an identity notification. Indexes
                // depend on order even when the set of matches is unchanged.
                if live || value.is_some() || nth.is_some() {
                    self.resolve_live_query(ctx, &query, opts)
                } else {
                    self.resolve_query(ctx, &query, opts)
                }
            }
        }
    }

    fn resolve_query(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        query: &Query<'_>,
        opts: ReadOpts,
    ) -> Result<(Resolved<B::Element>, NodeInfo), Flow> {
        let mut built_here = false;
        if ctx.tracked.is_none() && ctx.live.is_none() {
            let (id, win) = ctx.current.window()?;
            if let Some(mut tree) = self.take_tracked(id) {
                let deadline = Instant::now() + self.cfg.walk_budget;
                let checked = tree.sync(self.backend(), &win.element).is_some()
                    && tree
                        .check_structure(self.backend(), &|| {
                            ctx.cancel.is_cancelled() || Instant::now() >= deadline
                        })
                        .is_some();
                if checked {
                    ctx.tracked = Some(tree);
                }
            }
            if ctx.tracked.is_none() {
                self.build_snapshot(ctx)?;
                built_here = true;
            }
        }

        if let Some(mut tree) = ctx.tracked.take() {
            let mut reusable = true;
            for _ in 0..MAX_ROUNDS {
                match self.tracked_lookup(ctx, &mut tree, query, opts) {
                    Ok(result) => {
                        ctx.tracked = Some(tree);
                        return Ok(result);
                    }
                    Err(Lookup::Fail(flow)) => {
                        ctx.tracked = Some(tree);
                        return Err(flow);
                    }
                    Err(Lookup::Retry) => {}
                    Err(Lookup::Refresh) => break,
                    Err(Lookup::Invalid(_)) => {
                        reusable = false;
                        break;
                    }
                }
            }
            if reusable {
                ctx.tracked = Some(tree);
            }
        } else if let Some(tree) = &ctx.live {
            match self.find_query(tree, query) {
                Ok(resolved) => {
                    if let Ok(info) =
                        verify_read(&resolved, self.read_node(&resolved.element, opts))
                    {
                        return Ok((resolved, info));
                    }
                }
                Err(flow) if built_here || !is_not_found(&flow) => return Err(flow),
                Err(_) => {}
            }
        }

        // A cached miss or a failed verification gets one fresh walk. If the
        // fresh read itself races with an announced change, do not send input.
        self.build_snapshot(ctx)?;
        if let Some(mut tree) = ctx.tracked.take() {
            let result = self.tracked_lookup(ctx, &mut tree, query, opts);
            match result {
                Err(Lookup::Invalid(flow)) => {
                    return Err(flow.unwrap_or_else(|| changed_during_lookup(query)));
                }
                result => {
                    ctx.tracked = Some(tree);
                    return result.map_err(|e| match e {
                        Lookup::Fail(flow) => flow,
                        _ => changed_during_lookup(query),
                    });
                }
            }
        }
        let tree = ctx.live.as_ref().expect("snapshot was built");
        let resolved = self.find_query(tree, query)?;
        let info = verify_read(&resolved, self.read_node(&resolved.element, opts))?;
        Ok((resolved, info))
    }

    fn tracked_lookup(
        &self,
        ctx: &RunCtx<'_, B::Element>,
        tree: &mut Tracked<B::Element>,
        query: &Query<'_>,
        opts: ReadOpts,
    ) -> Result<(Resolved<B::Element>, NodeInfo), Lookup> {
        let invalid = || Lookup::Invalid(None);
        if ctx.cancel.is_cancelled() {
            return Err(Lookup::Fail(Flow::Stop(StopReason::Cancelled)));
        }
        let (window_id, win) = ctx.current.window().map_err(Lookup::Fail)?;
        tree.sync(self.backend(), &win.element)
            .ok_or_else(invalid)?;
        if !tree.children.is_empty() {
            let deadline = Instant::now() + self.cfg.walk_budget;
            tree.apply_children(self, self.cfg.snapshot_max_nodes, &|| {
                ctx.cancel.is_cancelled() || Instant::now() >= deadline
            })
            .ok_or_else(invalid)?;
            self.intern_tree(window_id, &tree.tree);
        }
        if ctx.cancel.is_cancelled() {
            return Err(Lookup::Fail(Flow::Stop(StopReason::Cancelled)));
        }

        let candidate = unique_match(&tree.tree, query);
        let resolved = candidate.map(|i| resolve_node(&tree.tree, i, query));
        let target_read = resolved.as_ref().map(|r| (r.element.clone(), opts));
        let announced = resolved
            .as_ref()
            .is_some_and(|r| tree.identity.contains(&r.element));
        let mut pending = Vec::new();
        if !tree.identity.is_empty() {
            pending.extend(
                std::mem::take(&mut tree.identity)
                    .into_iter()
                    .filter_map(|el| {
                        let i = tree.index(&el)?;
                        (Some(i) != candidate).then_some((i, el))
                    }),
            );
            pending.sort_unstable_by_key(|(i, _)| *i);
        }
        let results = if pending.is_empty() {
            target_read.as_ref().map_or_else(Vec::new, |read| {
                self.backend.read_many(std::slice::from_ref(read))
            })
        } else {
            let reads: Vec<_> = target_read
                .into_iter()
                .chain(
                    pending
                        .iter()
                        .map(|(_, el)| (el.clone(), ReadOpts::IDENTITY)),
                )
                .collect();
            self.backend.read_many(&reads)
        };
        if results.len() != usize::from(candidate.is_some()) + pending.len() {
            return Err(invalid());
        }
        let mut results = results.into_iter();
        let mut verified = None;
        let mut failure = None;
        let mut retry = false;
        let mut stale = HashSet::new();
        if let Some(i) = candidate {
            let r = resolved.as_ref().expect("unique candidate");
            let result = results.next().expect("one result per read").map(redacted);
            match result {
                Ok(info) if announced => {
                    let unchanged = info.role == r.role && info.name == r.name;
                    if !unchanged {
                        self.intern_node(window_id, &r.element, &info);
                    }
                    tree.update_identity(i, &info).ok_or_else(invalid)?;
                    if unchanged {
                        verified = Some(info);
                    } else {
                        retry = true;
                    }
                }
                result => {
                    if result.as_ref().is_err_and(|e| e.kind == ErrorKind::Stale) {
                        stale.insert(i);
                    }
                    match verify_read(r, result) {
                        Ok(info) => {
                            if info.reports != tree.tree.nodes[i].info.reports {
                                tree.update_identity(i, &info).ok_or_else(invalid)?;
                            }
                            verified = Some(info);
                        }
                        Err(flow) => failure = Some(flow),
                    }
                }
            }
        }
        for ((i, el), result) in pending.into_iter().zip(results) {
            match result {
                Ok(info) => {
                    let before = &tree.tree.nodes[i].info;
                    let changed = before.role != info.role || before.name != info.name;
                    retry |= changed && (query.matches(before) || query.matches(&info));
                    if changed {
                        self.intern_node(window_id, &el, &info);
                    }
                    tree.update_identity(i, &info).ok_or_else(invalid)?;
                }
                Err(e) if e.kind == ErrorKind::Stale => {
                    stale.insert(i);
                    retry = true;
                }
                Err(_) => return Err(invalid()),
            }
        }
        tree.remove_stale(&stale).ok_or_else(invalid)?;
        let changed = tree
            .sync(self.backend(), &win.element)
            .ok_or_else(invalid)?;
        if ctx.cancel.is_cancelled() {
            return Err(Lookup::Fail(Flow::Stop(StopReason::Cancelled)));
        }
        if let Some(flow) = failure {
            return Err(Lookup::Invalid(Some(flow)));
        }
        if retry || changed || !tree.children.is_empty() {
            return Err(Lookup::Retry);
        }
        if let Some((r, info)) = resolved.zip(verified) {
            return Ok((r, info));
        }
        if !ctx.read_live {
            return Err(Lookup::Refresh);
        }
        Err(Lookup::Fail(self.query_failure(&tree.tree, query)))
    }

    fn find_query(
        &self,
        tree: &Tree<B::Element>,
        query: &Query<'_>,
    ) -> Result<Resolved<B::Element>, Flow> {
        unique_match(tree, query)
            .map(|i| resolve_node(tree, i, query))
            .ok_or_else(|| self.query_failure(tree, query))
    }

    fn query_failure(&self, tree: &Tree<B::Element>, query: &Query<'_>) -> Flow {
        let label = &query.label;
        let matches = || tree.nodes.iter().filter(|n| query.matches(&n.info));
        let count = matches().count();
        if count == 0 || query.nth.is_some() {
            let detail = if count == 0 {
                format!("no element matches {label}; run desktop_observe to see what is there")
            } else {
                format!("no element matches {label}: only {count} candidates before nth")
            };
            return unsent("not_found", detail);
        }
        let refs = self.refs.lock().unwrap();
        let shown: Vec<_> = matches()
            .take(6)
            .map(|n| {
                let role = &n.info.role;
                let name = n.info.name.as_deref();
                let identity = describe_identity(role, name);
                match refs.lookup(&n.element, role, name) {
                    Some(id) => format!("{} {identity}", format_ref(id)),
                    None => identity,
                }
            })
            .collect();
        fail(
            "ambiguous",
            format!(
                "{count} elements match {label}: {}; use a ref, nth, or a more specific query",
                shown.join(", ")
            ),
        )
    }

    fn replacement_ref(
        &self,
        ctx: &RunCtx<'_, B::Element>,
        wid: u32,
        old: &Resolved<B::Element>,
        row: Option<&super::refs::RowRef>,
    ) -> Option<(String, &'static str)> {
        let (_, window) = ctx.current.window().ok()?;
        let opts = if row.is_some() {
            super::tree::OBSERVE_READ
        } else {
            ReadOpts::IDENTITY
        };
        let collected = self
            .collect_tree(
                &window.element,
                usize::MAX,
                self.cfg.snapshot_max_nodes,
                opts,
                &|| ctx.cancel.is_cancelled(),
            )
            .ok()?;
        let tree = collected.tree;
        if !collected.reliable
            || tree.stopped
            || tree.truncated
            || tree.nodes.iter().any(|node| node.hidden_children != 0)
        {
            return None;
        }
        let (replacement, basis) = if let Some(row) = row {
            let mut matches = super::refs::row_signatures(&tree)
                .filter(|(_, signature)| *signature == row.signature);
            let (indexes, _) = matches.next()?;
            if matches.next().is_some() {
                return None;
            }
            (
                &tree.nodes[*indexes.get(row.offset)?],
                "that position in a matching row",
            )
        } else {
            let mut matches = tree
                .nodes
                .iter()
                .filter(|node| node.info.role == old.role && node.info.name == old.name);
            let item = matches.next()?;
            if matches.next().is_some() {
                return None;
            }
            (item, "that role and label")
        };
        if replacement.element == old.element {
            return None;
        }
        let reference = self.refs.lock().unwrap().intern(
            &replacement.element,
            &replacement.info.role,
            replacement.info.name.as_deref(),
            wid,
        );
        Some((format_ref(reference), basis))
    }

    fn intern_node(&self, window: u32, el: &B::Element, info: &NodeInfo) {
        self.refs
            .lock()
            .unwrap()
            .intern(el, &info.role, info.name.as_deref(), window);
    }

    fn intern_tree(&self, window: u32, tree: &Tree<B::Element>) {
        let mut refs = self.refs.lock().unwrap();
        for node in &tree.nodes {
            refs.intern(
                &node.element,
                &node.info.role,
                node.info.name.as_deref(),
                window,
            );
        }
    }

    fn build_snapshot(&self, ctx: &mut RunCtx<'_, B::Element>) -> Result<(), Flow> {
        if ctx.cancel.is_cancelled() {
            return Err(Flow::Stop(StopReason::Cancelled));
        }
        let (window_id, win) = ctx.current.window()?;
        let position = self.backend.follow(&win.element);
        let collected = self
            .collect_tree(
                &win.element,
                usize::MAX,
                self.cfg.snapshot_max_nodes,
                ReadOpts::IDENTITY,
                &|| ctx.cancel.is_cancelled(),
            )
            .map_err(|e| backend_flow(e, "window"))?;
        if collected.tree.stopped || ctx.cancel.is_cancelled() {
            return Err(Flow::Stop(StopReason::Cancelled));
        }
        self.intern_tree(window_id, &collected.tree);
        ctx.read_live = true;
        ctx.tracked = None;
        ctx.live = None;
        if let Some(position) =
            position.filter(|_| collected.tree.nodes.len() < self.cfg.snapshot_max_nodes)
        {
            match Tracked::new(self.backend(), collected, position) {
                Ok(tree) => ctx.tracked = Some(tree),
                Err(tree) => ctx.live = Some(Arc::new(tree)),
            }
        } else {
            ctx.live = Some(Arc::new(collected.tree));
        }
        Ok(())
    }
}

/// Returns whether this item failed or stopped. On concurrent runs keep the
/// first stopped outcome in report order, with its original item and step.
fn record_item(
    report: &mut RunReport,
    item: &Item,
    step: Option<usize>,
    result: Result<(), Flow>,
) -> bool {
    match result {
        Ok(()) => {
            report.done += 1;
            false
        }
        Err(Flow::Fail(failure)) => {
            report
                .failures
                .push(Failure::from_step(item, step, failure));
            true
        }
        Err(Flow::Stop(reason)) => {
            report.stopped.get_or_insert_with(|| Stopped {
                reason,
                item: Some(item.id.clone()),
                step,
                step_path: None,
            });
            true
        }
    }
}

fn unique_match<E>(tree: &Tree<E>, query: &Query<'_>) -> Option<usize> {
    if let Some(mut nth) = query.nth {
        let mut stack = vec![0];
        while let Some(i) = stack.pop() {
            let node = tree.nodes.get(i)?;
            if query.matches(&node.info) {
                if nth == 0 {
                    return Some(i);
                }
                nth -= 1;
            }
            stack.extend(node.children.iter().rev().copied());
        }
        return None;
    }
    let mut hits = tree
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| query.matches(&n.info));
    let first = hits.next()?.0;
    hits.next().is_none().then_some(first)
}

fn resolve_node<E: Clone>(tree: &Tree<E>, i: usize, query: &Query<'_>) -> Resolved<E> {
    let n = &tree.nodes[i];
    Resolved {
        element: n.element.clone(),
        role: n.info.role.clone(),
        name: n.info.name.clone(),
        label: query.label.clone(),
    }
}

fn is_not_found(flow: &Flow) -> bool {
    matches!(flow, Flow::Fail(f) if f.reason == "not_found")
}

fn changed_during_lookup(query: &Query<'_>) -> Flow {
    fail(
        "stale_ref",
        format!(
            "{} changed while it was being checked; nothing was sent",
            query.label
        ),
    )
}

const VALUE_OPTS: ReadOpts = ReadOpts {
    value: ValueRead::Always,
    ..ReadOpts::IDENTITY
};

fn read_key(reads: &BTreeMap<String, String>, id: &Value, step: usize) -> String {
    let id = id
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| id.to_string());
    if !reads.contains_key(&id) {
        return id;
    }
    let base = format!("{id}.{step}");
    if !reads.contains_key(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}.{n}"))
        .find(|key| !reads.contains_key(key))
        .expect("a finite map cannot occupy every key")
}

fn present(found: bool, expected: bool) -> Eval {
    if found == expected {
        Eval::Match
    } else {
        Eval::Mismatch(if found { "exists" } else { "gone" }.into())
    }
}

fn check_enabled<E>(resolved: &Resolved<E>, info: &NodeInfo) -> Result<(), Flow> {
    if info.states.disabled {
        return Err(unsent(
            "disabled",
            format!("{} is disabled; nothing was sent", resolved.label),
        ));
    }
    Ok(())
}

fn protect_secure_error(mut flow: Flow) -> Flow {
    if let Flow::Fail(failure) = &mut flow {
        if !matches!(failure.reason, "takeover_refused" | "user_active" | "user_activity_unavailable" | "lock_error") {
            failure.detail = Some("password-field input could not be completed; no field content was read".into());
        }
        failure.actual = None;
        failure.expected = None;
    }
    flow
}

fn check_not_secure<E>(resolved: &Resolved<E>, info: &NodeInfo) -> Result<(), Flow> {
    if info.secure {
        return Err(fail(
            "secure_field",
            format!(
                "{} is a password field; its value is never read or written",
                resolved.label
            ),
        ));
    }
    Ok(())
}

/// Locates a range in the exact text returned by the backend. Character
/// offsets are Unicode scalar indices, which may differ from both UTF-8 bytes
/// and the platform's native character indices.
fn selection_range(
    text: &str,
    selection: &TextMatch,
    place: Place,
) -> Result<Range<usize>, (&'static str, &'static str)> {
    let range = match selection {
        TextMatch::All => 0..text.len(),
        TextMatch::Chars { start, end } => {
            let out_of_range = (
                "invalid_range",
                "start and end must be ordered character offsets within the field's text",
            );
            if start > end {
                return Err(out_of_range);
            }
            let mut indices = text
                .char_indices()
                .map(|(i, _)| i)
                .chain(std::iter::once(text.len()));
            let start_byte = indices.nth(*start).ok_or(out_of_range)?;
            let end_byte = if start == end {
                start_byte
            } else {
                indices.nth(end - start - 1).ok_or(out_of_range)?
            };
            start_byte..end_byte
        }
        TextMatch::Text {
            text: needle,
            prefix,
            suffix,
        } => {
            let mut offset = 0;
            let mut found = None;
            while let Some(delta) = text[offset..].find(needle) {
                let start = offset + delta;
                let end = start + needle.len();
                if prefix.as_ref().is_none_or(|p| text[..start].ends_with(p))
                    && suffix.as_ref().is_none_or(|s| text[end..].starts_with(s))
                {
                    if found.is_some() {
                        return Err(("ambiguous", "more than one occurrence matches; give a prefix, suffix, or character range"));
                    }
                    found = Some(start..end);
                }
                // Advance by one character from the start, not the end: a
                // match can overlap another one.
                let Some(c) = text[start..].chars().next() else {
                    break;
                };
                offset = start + c.len_utf8();
            }
            found.ok_or((
                "not_found",
                "no occurrence matches the requested text and context",
            ))?
        }
    };
    Ok(match place {
        Place::Select => range,
        Place::Before => range.start..range.start,
        Place::After => range.end..range.end,
    })
}

fn verify_read<E>(
    r: &Resolved<E>,
    result: Result<NodeInfo, BackendError>,
) -> Result<NodeInfo, Flow> {
    match result {
        Ok(info) if info.role == r.role && info.name == r.name => Ok(info),
        Ok(info) => Err(unsent(
            "stale_ref",
            format!(
                "{} was {} but now reads as {}; nothing was sent",
                r.label,
                describe_identity(&r.role, r.name.as_deref()),
                describe_identity(&info.role, info.name.as_deref())
            ),
        )),
        Err(e) if e.kind == ErrorKind::Stale => Err(unsent(
            "stale_ref",
            format!("{} no longer exists; nothing was sent", r.label),
        )),
        Err(e) => Err(backend_flow(e, &r.label)),
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    fn needle(text: &str, prefix: Option<&str>, suffix: Option<&str>) -> TextMatch {
        TextMatch::Text {
            text: text.into(),
            prefix: prefix.map(str::to_owned),
            suffix: suffix.map(str::to_owned),
        }
    }

    #[test]
    fn selection_finds_overlaps_and_applies_adjacent_context() {
        let repeated = needle("aba", None, None);
        assert_eq!(
            selection_range("ababa", &repeated, Place::Select)
                .unwrap_err()
                .0,
            "ambiguous"
        );
        let second = needle("aba", Some("ab"), Some("猫"));
        assert_eq!(selection_range("ababa猫", &second, Place::Select), Ok(2..5));
        assert_eq!(selection_range("ababa猫", &second, Place::After), Ok(5..5));
        assert_eq!(selection_range("ababa猫", &second, Place::Before), Ok(2..2));
        assert_eq!(
            selection_range("aba猫aba", &second, Place::Select)
                .unwrap_err()
                .0,
            "not_found"
        );
        assert_eq!(
            selection_range(
                "猫한猫 | 猫한猫 | 猫한猫",
                &needle("한", None, None),
                Place::Select
            )
            .unwrap_err()
            .0,
            "ambiguous"
        );
    }

    #[test]
    fn character_positions_and_context_map_to_utf8_ranges() {
        let text = "Aé猫🙂z";
        let chars = TextMatch::Chars { start: 1, end: 4 };
        assert_eq!(selection_range(text, &chars, Place::Select), Ok(1..10));
        let matched = needle("猫🙂", Some("é"), Some("z"));
        assert_eq!(selection_range(text, &matched, Place::Select), Ok(3..10));
        assert_eq!(
            selection_range(text, &TextMatch::All, Place::Select),
            Ok(0..11)
        );
        let caret = TextMatch::Chars { start: 5, end: 5 };
        assert_eq!(selection_range(text, &caret, Place::Select), Ok(11..11));
        for wrong in [
            TextMatch::Chars { start: 4, end: 6 },
            TextMatch::Chars { start: 8, end: 9 },
            TextMatch::Chars { start: 4, end: 3 },
        ] {
            assert_eq!(
                selection_range(text, &wrong, Place::Select).unwrap_err().0,
                "invalid_range"
            );
        }
    }
}
