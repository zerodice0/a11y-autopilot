//! Plan execution (`desktop_run`).
//!
//! The whole plan runs inside the server: resolving targets, verifying their
//! identity, sending the action and waiting for the expected state never leave
//! this process, so a step costs one or two accessibility round trips instead
//! of a model turn.

use std::collections::HashSet;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::plan::{Condition, Expect, Item, Op, RunArgs, StateCheck, Step, Target, WindowRef};
use super::refs::format_ref;
use super::tracked::{Tracked, MAX_ROUNDS};
use super::tree::redacted;
use super::{Engine, ToolError};
use crate::backend::{
    ActionKind, Backend, BackendError, Check, ErrorKind, InputGuard, Interruption, NodeInfo,
    ReadOpts, Rect, States, Takeover, TakeoverError, Tree, ValueRead, WindowInfo,
};
use crate::cancel::CancelToken;
use crate::lock::LockError;
use crate::roles::normalize_role;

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
}

#[derive(Debug, Clone)]
pub struct Failure {
    pub id: Value,
    /// Index of the failing step; `None` when the item's `expect` failed.
    pub step: Option<usize>,
    pub op: Option<String>,
    pub reason: String,
    pub expected: Option<String>,
    pub actual: Option<String>,
    pub detail: Option<String>,
}

impl Failure {
    fn to_json(&self) -> Value {
        let mut v = json!({ "id": self.id, "reason": self.reason });
        let obj = v.as_object_mut().expect("object");
        if let Some(s) = self.step {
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

#[derive(Debug, Clone)]
pub struct RunReport {
    /// Id of the window the plan ran in (e.g. `w1`).
    pub window: String,
    /// Items whose steps ran and whose expectation held.
    pub done: usize,
    pub total: usize,
    /// Only the items that did not pass.
    pub failures: Vec<Failure>,
    pub ms: u64,
    pub stopped: Option<Stopped>,
    pub warnings: Vec<String>,
}

impl RunReport {
    fn new(window: String, total: usize) -> Self {
        Self {
            window,
            done: 0,
            total,
            failures: Vec::new(),
            ms: 0,
            stopped: None,
            warnings: Vec::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        let failures: Vec<Value> = self.failures.iter().map(Failure::to_json).collect();
        let mut v = json!({
            "window": self.window,
            "done": self.done,
            "total": self.total,
            "failures": failures,
            "ms": self.ms,
        });
        let obj = v.as_object_mut().expect("object");
        let not_run = self.total.saturating_sub(self.done + self.failures.len());
        if not_run > 0 {
            obj.insert("notRun".into(), json!(not_run));
        }
        if let Some(s) = &self.stopped {
            let mut st = json!({ "reason": s.reason.as_str() });
            if let Some(item) = &s.item {
                st["item"] = item.clone();
            }
            if let Some(step) = s.step {
                st["step"] = json!(step);
            }
            obj.insert("stopped".into(), st);
        }
        if !self.warnings.is_empty() {
            obj.insert("warnings".into(), json!(self.warnings));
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
}

/// Non-local exit of a step: the item failed, or the whole run must stop.
#[derive(Debug)]
enum Flow {
    Fail(StepFailure),
    Stop(StopReason),
}

fn fail(reason: &'static str, detail: impl Into<String>) -> Flow {
    Flow::Fail(StepFailure {
        reason,
        detail: Some(detail.into()),
        expected: None,
        actual: None,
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
            "{label}: {}; nothing was sent. If only a real mouse click works on it, use a click step with \"takeover\": true",
            e.message
        ),
    )
}

fn takeover_flow(e: TakeoverError, label: &str) -> Flow {
    fail(e.kind.reason(), format!("{label}: {}", e.message))
}

/// Characters typed between two checks for user input or cancellation.
pub(super) const TYPE_CHUNK_CHARS: usize = 16;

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
    label: String,
}

impl Query<'_> {
    fn matches(&self, info: &NodeInfo) -> bool {
        self.role.is_none_or(|r| info.role == r)
            && self.name.is_none_or(|nm| info.name.as_deref() == Some(nm))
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

/// The takeover of the pointer and keyboard of one run.
enum TakeoverSlot {
    /// No step has needed it yet.
    NotStarted,
    Active(Box<dyn Takeover>),
    /// Starting it failed. The run does not try again: every later step that
    /// needs it fails the same way at once.
    Failed(TakeoverError),
}

impl TakeoverSlot {
    /// Ends the takeover if there is one (closes the banner, puts back the app in
    /// front and the pointer) and returns what could not be undone.
    fn finish(&mut self) -> Vec<String> {
        match std::mem::replace(self, TakeoverSlot::NotStarted) {
            TakeoverSlot::Active(mut session) => session.end(),
            _ => Vec::new(),
        }
    }
}

struct RunCtx<'a, E> {
    window_id: u32,
    window: E,
    /// The window and its app, to start a takeover in.
    info: WindowInfo<E>,
    tracked: Option<Tracked<E>>,
    live: Option<Tree<E>>,
    read_live: bool,
    cancel: &'a CancelToken,
    guard: Box<dyn InputGuard>,
    settle: Duration,
    /// Index of the step being executed (`None` while checking `expect`).
    step: Option<usize>,
    takeover: TakeoverSlot,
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
        let started = Instant::now();
        let (window_id, win) = match &args.window {
            WindowRef::Id(id) => self.resolve_window(id)?,
            WindowRef::App(app) => self.resolve_app_window(app)?,
        };
        let mut report = RunReport::new(format!("w{window_id}"), args.items.len());
        if args.items.is_empty() {
            report.ms = started.elapsed().as_millis() as u64;
            return Ok(report);
        }
        // Refuse a plan that needs synthetic input before anything of it runs.
        if args.uses_takeover() {
            self.backend
                .takeover_support()
                .map_err(|e| ToolError::new(e.kind.reason(), e.message))?;
        }

        let lock = match self
            .lock
            .acquire(self.cfg.lock_timeout, || cancel.is_cancelled())
        {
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
                });
                report.ms = started.elapsed().as_millis() as u64;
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

        let guard = self.backend.input_guard(&win.app);
        report.warnings = guard.warnings();
        let settle = args
            .settle_ms
            .map(Duration::from_millis)
            .unwrap_or(self.cfg.default_settle);
        let mut ctx = RunCtx {
            window_id,
            window: win.element.clone(),
            info: win,
            tracked: None,
            live: None,
            read_live: false,
            cancel,
            guard,
            settle,
            step: None,
            takeover: TakeoverSlot::NotStarted,
        };

        for item in &args.items {
            ctx.step = None;
            match self.run_item(&mut ctx, item) {
                Ok(()) => report.done += 1,
                Err(Flow::Fail(f)) => {
                    let op = ctx
                        .step
                        .and_then(|i| item.steps.get(i))
                        .map(|s: &Step| s.op_name().to_string());
                    report.failures.push(Failure {
                        id: item.id.clone(),
                        step: ctx.step,
                        op,
                        reason: f.reason.to_string(),
                        expected: f.expected,
                        actual: f.actual,
                        detail: f.detail,
                    });
                    if args.stop_on_mismatch {
                        break;
                    }
                }
                Err(Flow::Stop(reason)) => {
                    report.stopped = Some(Stopped {
                        reason,
                        item: Some(item.id.clone()),
                        step: ctx.step,
                    });
                    break;
                }
            }
        }
        if let Some(tree) = ctx.tracked {
            self.put_tracked(window_id, tree);
        }
        // However the run ended, the user gets the banner, the app in front and
        // the pointer back while the input lock is still held.
        report.warnings.extend(ctx.takeover.finish());
        drop(lock);
        report.ms = started.elapsed().as_millis() as u64;
        Ok(report)
    }

    /// The takeover of this run, started by the first step that needs it. A
    /// takeover that could not start is not retried.
    fn takeover_session<'c>(
        &self,
        ctx: &'c mut RunCtx<'_, B::Element>,
    ) -> Result<&'c mut dyn Takeover, Flow> {
        if matches!(ctx.takeover, TakeoverSlot::NotStarted) {
            ctx.takeover = match self.backend.begin_takeover(&ctx.info) {
                Ok(session) => TakeoverSlot::Active(session),
                Err(e) => TakeoverSlot::Failed(e),
            };
        }
        match &mut ctx.takeover {
            TakeoverSlot::Active(session) => Ok(session.as_mut()),
            TakeoverSlot::Failed(e) => Err(takeover_flow(e.clone(), "takeover")),
            TakeoverSlot::NotStarted => unreachable!("started above"),
        }
    }

    fn check_stop(&self, ctx: &mut RunCtx<'_, B::Element>) -> Result<(), Flow> {
        if ctx.cancel.is_cancelled() {
            return Err(Flow::Stop(StopReason::Cancelled));
        }
        match ctx.guard.poll() {
            Some(Interruption::UserIntervened) => Err(Flow::Stop(StopReason::UserIntervened)),
            Some(Interruption::UserAbort) => Err(Flow::Stop(StopReason::UserAbort)),
            None => Ok(()),
        }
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
            self.check_stop(ctx)?;
            self.run_step(ctx, step)?;
        }
        ctx.step = None;
        if let Some(expect) = &item.expect {
            self.check_stop(ctx)?;
            let settle = ctx.settle;
            self.wait_expect(ctx, expect, settle, "expect_mismatch")?;
        }
        Ok(())
    }

    fn run_step(&self, ctx: &mut RunCtx<'_, B::Element>, step: &Step) -> Result<(), Flow> {
        match &step.op {
            Op::Sleep(ms) => self.sleep_checked(ctx, Duration::from_millis(*ms)),
            Op::Until { expect, timeout_ms } => {
                let timeout = timeout_ms.map(Duration::from_millis).unwrap_or(ctx.settle);
                self.wait_expect(ctx, expect, timeout, "wait_timeout")
            }
            Op::Key(combo) => {
                let session = self.takeover_session(ctx)?;
                session
                    .key(combo)
                    .map_err(|e| takeover_flow(e, &format!("key {combo}")))
            }
            Op::Type(text) => {
                // Typed in short pieces so that a double Esc, user input and a
                // cancel stop it between two of them.
                let chars: Vec<char> = text.chars().collect();
                for (i, piece) in chars.chunks(TYPE_CHUNK_CHARS).enumerate() {
                    if i > 0 {
                        self.check_stop(ctx)?;
                    }
                    let piece: String = piece.iter().collect();
                    self.takeover_session(ctx)?
                        .type_text(&piece)
                        .map_err(|e| takeover_flow(e, "type"))?;
                }
                Ok(())
            }
            op => {
                let target = step
                    .target
                    .as_ref()
                    .ok_or_else(|| fail("invalid_step", "step has no target"))?;
                let (resolved, info) = self.resolve_verified(ctx, target, ReadOpts::IDENTITY)?;
                if info.states.disabled {
                    return Err(fail(
                        "disabled",
                        format!("{} is disabled; nothing was sent", resolved.label),
                    ));
                }
                // Resolving can be slow; a cancel that arrived meanwhile must
                // not be followed by one more input.
                if ctx.cancel.is_cancelled() {
                    return Err(Flow::Stop(StopReason::Cancelled));
                }
                match op {
                    Op::Press => self
                        .backend
                        .perform(&resolved.element, ActionKind::Press)
                        .map_err(|e| press_flow(e, &resolved.label)),
                    Op::Perform(action) => self
                        .backend
                        .perform(&resolved.element, ActionKind::Named(action))
                        .map_err(|e| backend_flow(e, &resolved.label)),
                    Op::Focus => self
                        .backend
                        .focus(&resolved.element)
                        .map_err(|e| backend_flow(e, &resolved.label)),
                    Op::SetValue(value) => {
                        if info.secure {
                            return Err(fail(
                                "secure_field",
                                format!(
                                    "{} is a password field; it is never written",
                                    resolved.label
                                ),
                            ));
                        }
                        self.backend
                            .set_value(&resolved.element, value)
                            .map_err(|e| backend_flow(e, &resolved.label))
                    }
                    Op::InsertText(text) => {
                        if info.secure {
                            return Err(fail(
                                "secure_field",
                                format!(
                                    "{} is a password field; it is never written",
                                    resolved.label
                                ),
                            ));
                        }
                        self.backend
                            .insert_text(&resolved.element, text)
                            .map_err(|e| backend_flow(e, &resolved.label))
                    }
                    Op::Click => {
                        // Begin first: bringing the app and window to the front
                        // can move the element.
                        self.takeover_session(ctx)?;
                        let frame = self
                            .backend
                            .frame(&resolved.element)
                            .map_err(|e| backend_flow(e, &resolved.label))?
                            .filter(Rect::is_usable);
                        let Some(frame) = frame else {
                            return Err(fail(
                                "offscreen",
                                format!(
                                    "{} has no frame on the screen (it is not shown); nothing was sent",
                                    resolved.label
                                ),
                            ));
                        };
                        let (x, y) = frame.center();
                        self.takeover_session(ctx)?
                            .click(x, y)
                            .map_err(|e| takeover_flow(e, &resolved.label))
                    }
                    Op::Sleep(_) | Op::Until { .. } | Op::Key(_) | Op::Type(_) => {
                        unreachable!("handled above")
                    }
                }
            }
        }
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
            let last = match self.eval_expect(ctx, expect) {
                Ok(Eval::Match) => return Ok(()),
                Ok(Eval::Mismatch(actual)) => StepFailure {
                    reason: timeout_reason,
                    detail: None,
                    expected: Some(expect.describe_expected()),
                    actual: Some(actual),
                },
                Err(Flow::Fail(f)) if is_transient(f.reason) => f,
                Err(other) => return Err(other),
            };
            if Instant::now() >= deadline {
                return Err(Flow::Fail(last));
            }
            thread::sleep(self.cfg.poll_interval);
        }
    }

    fn eval_expect(&self, ctx: &mut RunCtx<'_, B::Element>, expect: &Expect) -> Result<Eval, Flow> {
        let wants_value = matches!(expect.cond, Condition::Equals(_) | Condition::Pattern(_));
        let opts = ReadOpts {
            value: if wants_value {
                ValueRead::Always
            } else {
                ValueRead::Skip
            },
            actions: false,
            checked: matches!(
                expect.cond,
                Condition::State(StateCheck::Checked | StateCheck::Unchecked)
            ),
        };
        let (resolved, info) = self.resolve_verified(ctx, &expect.target, opts)?;
        if wants_value && info.secure {
            return Err(fail(
                "secure_field",
                format!(
                    "{} is a password field; its value is never read",
                    resolved.label
                ),
            ));
        }
        let matched = match &expect.cond {
            Condition::Equals(want) => info.value.as_deref().unwrap_or("") == want,
            Condition::Pattern(re) => re.is_match(info.value.as_deref().unwrap_or("")),
            Condition::State(check) => state_holds(*check, &info.states),
        };
        if matched {
            return Ok(Eval::Match);
        }
        let actual = match &expect.cond {
            Condition::State(_) => state_summary(&info.states),
            _ => info.value.clone().unwrap_or_default(),
        };
        Ok(Eval::Mismatch(actual))
    }

    /// No cached identity is enough to send input or evaluate an expectation.
    fn resolve_verified(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        target: &Target,
        opts: ReadOpts,
    ) -> Result<(Resolved<B::Element>, NodeInfo), Flow> {
        match target {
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
                if entry.window != ctx.window_id {
                    return Err(fail(
                        "wrong_window",
                        format!(
                            "{label} belongs to window w{}, not w{}",
                            entry.window, ctx.window_id
                        ),
                    ));
                }
                let resolved = Resolved {
                    element: entry.element,
                    role: entry.role,
                    name: entry.name,
                    label,
                };
                let info = verify_read(&resolved, self.read_node(&resolved.element, opts))?;
                Ok((resolved, info))
            }
            Target::Query { role, name } => {
                let role = role.as_deref().map(normalize_role);
                let query = Query {
                    role: role.as_deref(),
                    name: name.as_deref(),
                    label: target.describe(),
                };
                self.resolve_query(ctx, &query, opts)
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
            if let Some(mut tree) = self.take_tracked(ctx.window_id) {
                let deadline = Instant::now() + self.cfg.walk_budget;
                let checked = tree.sync(&self.backend, &ctx.window).is_some()
                    && tree
                        .check_structure(&self.backend, &|| {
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
        tree.sync(&self.backend, &ctx.window).ok_or_else(invalid)?;
        if !tree.children.is_empty() {
            let deadline = Instant::now() + self.cfg.walk_budget;
            tree.apply_children(self, self.cfg.snapshot_max_nodes, &|| {
                ctx.cancel.is_cancelled() || Instant::now() >= deadline
            })
            .ok_or_else(invalid)?;
            self.intern_tree(ctx.window_id, &tree.tree);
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
                        self.intern_node(ctx.window_id, &r.element, &info);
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
                        self.intern_node(ctx.window_id, &el, &info);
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
        let changed = tree.sync(&self.backend, &ctx.window).ok_or_else(invalid)?;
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
        if count == 0 {
            return fail(
                "not_found",
                format!("no element matches {label}; run desktop_observe to see what is there"),
            );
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
                "{count} elements match {label}: {}; use a ref or a more specific name",
                shown.join(", ")
            ),
        )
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
        let position = self.backend.follow(&ctx.window);
        let collected = self
            .collect_tree(
                &ctx.window,
                usize::MAX,
                self.cfg.snapshot_max_nodes,
                ReadOpts::IDENTITY,
                &|| ctx.cancel.is_cancelled(),
            )
            .map_err(|e| backend_flow(e, "window"))?;
        if collected.tree.stopped || ctx.cancel.is_cancelled() {
            return Err(Flow::Stop(StopReason::Cancelled));
        }
        self.intern_tree(ctx.window_id, &collected.tree);
        ctx.read_live = true;
        ctx.tracked = None;
        ctx.live = None;
        if let Some(position) =
            position.filter(|_| collected.tree.nodes.len() < self.cfg.snapshot_max_nodes)
        {
            match Tracked::new(&self.backend, collected, position) {
                Ok(tree) => ctx.tracked = Some(tree),
                Err(tree) => ctx.live = Some(tree),
            }
        } else {
            ctx.live = Some(collected.tree);
        }
        Ok(())
    }
}

fn unique_match<E>(tree: &Tree<E>, query: &Query<'_>) -> Option<usize> {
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

fn verify_read<E>(
    r: &Resolved<E>,
    result: Result<NodeInfo, BackendError>,
) -> Result<NodeInfo, Flow> {
    match result {
        Ok(info) if info.role == r.role && info.name == r.name => Ok(info),
        Ok(info) => Err(fail(
            "stale_ref",
            format!(
                "{} was {} but now reads as {}; nothing was sent",
                r.label,
                describe_identity(&r.role, r.name.as_deref()),
                describe_identity(&info.role, info.name.as_deref())
            ),
        )),
        Err(e) if e.kind == ErrorKind::Stale => Err(fail(
            "stale_ref",
            format!("{} no longer exists; nothing was sent", r.label),
        )),
        Err(e) => Err(backend_flow(e, &r.label)),
    }
}
