//! Plan execution (`browser_run`).
//!
//! The whole plan runs inside the server: resolving targets, verifying their
//! identity, sending the action and waiting for the expected state happen here,
//! so a step costs one or two requests to the extension instead of a model turn.
//! The extension only does what it is told to one node of one tab; everything
//! about what a plan means lives in this file.

use std::path::Path;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::ax::{
    describe_identity, format_ref, state_summary, Node, RefTable, Snapshot, States, Tri,
    SECURE_ROLE,
};
use super::client::{Relay, RelayError, RelayEvent};
use super::policy;
use super::plan::{Condition, Expect, Item, Op, RunArgs, SelectBy, StateCheck, Step, Target};
use super::protocol::{RemoteError, TabInfo};
use crate::cancel::CancelToken;
use crate::engine::ToolError;

#[derive(Clone, Debug)]
pub struct RunConfig {
    /// Default time an `expect` may take to become true.
    pub default_settle: Duration,
    /// Pause between polls while waiting for a condition.
    pub poll_interval: Duration,
    /// Most nodes the extension reads when it looks for a `{role, name}` target.
    pub snapshot_max_nodes: usize,
    /// Longest one request to the extension may take.
    pub call_timeout: Duration,
    /// After a run: how long the page must stay the same to count as settled.
    pub page_quiet: Duration,
    /// After a run: how long a page that keeps changing is waited for.
    pub page_limit: Duration,
    /// Longest one read of the page may take when the read only accompanies
    /// another answer.
    pub page_timeout: Duration,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            default_settle: Duration::from_millis(1000),
            poll_interval: Duration::from_millis(50),
            snapshot_max_nodes: 10_000,
            call_timeout: Duration::from_secs(30),
            page_quiet: Duration::from_millis(120),
            page_limit: Duration::from_secs(1),
            page_timeout: Duration::from_secs(10),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The client cancelled the request.
    Cancelled,
    /// The user pressed Cancel on Chrome's "debugging" bar.
    UserAbort,
    /// The tab was closed.
    TabClosed,
    /// Chrome took the debugger off the tab for another reason (DevTools, a crash).
    Detached,
    /// The browser extension went away.
    ExtensionDisconnected,
    /// The tab moved to a page the browser tools refuse.
    ForbiddenTab,
}

impl StopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            StopReason::Cancelled => "cancelled",
            StopReason::UserAbort => "user_abort",
            StopReason::TabClosed => "tab_closed",
            StopReason::Detached => "debugger_detached",
            StopReason::ExtensionDisconnected => "extension_disconnected",
            StopReason::ForbiddenTab => "forbidden_tab",
        }
    }

    /// The reason Chrome gives when it detaches a debugger.
    pub(super) fn from_detach(reason: &str) -> Self {
        match reason {
            "canceled_by_user" => StopReason::UserAbort,
            "target_closed" => StopReason::TabClosed,
            _ => StopReason::Detached,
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
    /// Id of the tab the plan ran in.
    pub tab: i64,
    /// Items whose steps ran and whose expectation held.
    pub done: usize,
    pub total: usize,
    /// Only the items that did not pass.
    pub failures: Vec<Failure>,
    pub ms: u64,
    pub stopped: Option<Stopped>,
}

impl RunReport {
    pub fn new(tab: i64, total: usize) -> Self {
        Self {
            tab,
            done: 0,
            total,
            failures: Vec::new(),
            ms: 0,
            stopped: None,
        }
    }

    pub fn to_json(&self) -> Value {
        let failures: Vec<Value> = self.failures.iter().map(Failure::to_json).collect();
        let mut v = json!({
            "tab": self.tab,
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

/// Failures that may clear up while a condition is being polled.
fn is_transient(reason: &str) -> bool {
    matches!(
        reason,
        "stale_ref" | "not_found" | "app_busy" | "backend_error"
    )
}

/// A target as resolved: the node to talk to, and what it was when it was read.
struct Resolved {
    backend: i64,
    /// Identity recorded when the target was read; verified before acting.
    /// `None` for selectors, which name an element rather than remember one.
    identity: Option<(String, Option<String>)>,
    /// The node itself, when the lookup that found it already read it.
    node: Option<Node>,
    label: String,
}

impl Resolved {
    fn params(&self) -> Value {
        let mut params = json!({ "backend": self.backend });
        if let Some((role, name)) = &self.identity {
            params["identity"] = json!({ "role": role, "name": name });
        }
        params
    }
}

enum Eval {
    Match,
    Mismatch(String),
}

struct Ctx<'a, R: Relay> {
    relay: &'a mut R,
    refs: &'a Mutex<RefTable>,
    cfg: &'a RunConfig,
    cancel: &'a CancelToken,
    tab: i64,
    /// The page's nodes, read when a `{role, name}` target is first resolved.
    snapshot: Option<Snapshot>,
    settle: Duration,
    /// Index of the step being executed (`None` while checking `expect`).
    step: Option<usize>,
}

/// Executes a plan in a tab the caller has locked and attached to. The report
/// lists only the items that failed.
pub fn run<R: Relay>(
    relay: &mut R,
    refs: &Mutex<RefTable>,
    tab: i64,
    args: &RunArgs,
    cancel: &CancelToken,
    cfg: &RunConfig,
) -> RunReport {
    let started = Instant::now();
    let mut report = RunReport::new(tab, args.items.len());
    let mut ctx = Ctx {
        relay,
        refs,
        cfg,
        cancel,
        tab,
        snapshot: None,
        settle: args
            .settle_ms
            .map(Duration::from_millis)
            .unwrap_or(cfg.default_settle),
        step: None,
    };
    for item in &args.items {
        ctx.step = None;
        match ctx.run_item(item) {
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
    if args.close && report.stopped.is_none() {
        if let Err(Flow::Stop(reason)) = ctx.check_stop() {
            report.stopped = Some(Stopped { reason, item: None, step: None });
        }
    }
    report.ms = started.elapsed().as_millis() as u64;
    report
}

/// The node a target names in a tab the caller has locked and attached to, as the
/// parameters that address it: `backend`, and `identity` when there is one to check.
pub fn find_target<R: Relay>(
    relay: &mut R,
    refs: &Mutex<RefTable>,
    tab: i64,
    target: &Target,
    cancel: &CancelToken,
    cfg: &RunConfig,
) -> Result<Value, ToolError> {
    let mut ctx = Ctx {
        relay,
        refs,
        cfg,
        cancel,
        tab,
        snapshot: None,
        settle: cfg.default_settle,
        step: None,
    };
    match ctx.resolve(target, false) {
        Ok(found) => Ok(found.params()),
        Err(Flow::Fail(f)) => Err(ToolError::new(f.reason, f.detail.unwrap_or_default())),
        Err(Flow::Stop(reason)) => Err(ToolError::new(reason.as_str(), "the tab was lost while looking for the target")),
    }
}

/// Reads the whole page of a tab the caller has locked and attached to.
pub fn read_page<R: Relay>(
    relay: &mut R,
    tab: i64,
    max_nodes: usize,
    timeout: Duration,
) -> Result<Snapshot, RelayError> {
    let answer = relay.call("snapshot", json!({ "tab": tab, "maxNodes": max_nodes }), timeout)?;
    Snapshot::from_json(&answer)
        .map_err(|e| RelayError::Protocol(format!("unreadable snapshot: {e}")))
}

/// Reads the page once two reads in a row agree, so that what an action set off
/// is in it. A page that keeps changing, or that is still empty, is returned as
/// it is at `page_limit`, with `true`. The error says why there is no page.
pub fn settled_page<R: Relay>(
    relay: &mut R,
    tab: i64,
    cancel: &CancelToken,
    cfg: &RunConfig,
) -> Result<(Snapshot, bool), String> {
    let deadline = Instant::now() + cfg.page_limit;
    let mut last: Option<Snapshot> = None;
    loop {
        let read = read_page(relay, tab, cfg.snapshot_max_nodes, cfg.page_timeout);
        let problem = match read.map_err(|e| flow_of(e, "the page")) {
            Ok(page) => {
                policy::check_page(&page.url)?;
                if page.nodes.len() > 1 && last.as_ref() == Some(&page) {
                    return Ok((page, false));
                }
                last = Some(page);
                None
            }
            Err(Flow::Stop(reason)) => return Err(reason.as_str().to_string()),
            // A page cannot be read while the tab moves to another one.
            Err(Flow::Fail(f)) => {
                last = None;
                f.detail
            }
        };
        if Instant::now() >= deadline {
            return last.map(|page| (page, true)).ok_or(problem.unwrap_or_default());
        }
        if cancel.is_cancelled() {
            return Err(StopReason::Cancelled.as_str().to_string());
        }
        thread::sleep(cfg.page_quiet);
    }
}

fn state_holds(check: StateCheck, s: &States) -> bool {
    match check {
        StateCheck::Checked => s.checked == Some(Tri::On),
        StateCheck::Unchecked => s.checked == Some(Tri::Off),
        StateCheck::Mixed => s.checked == Some(Tri::Mixed),
        StateCheck::Selected => s.selected,
        StateCheck::Unselected => !s.selected,
        StateCheck::Pressed => s.pressed == Some(Tri::On),
        StateCheck::Unpressed => s.pressed == Some(Tri::Off),
        StateCheck::Expanded => s.expanded == Some(true),
        StateCheck::Collapsed => s.expanded == Some(false),
        StateCheck::Enabled => !s.disabled,
        StateCheck::Disabled => s.disabled,
        StateCheck::Focused => s.focused,
        StateCheck::Unfocused => !s.focused,
        StateCheck::Exists => true,
        StateCheck::Gone => false,
    }
}

impl<R: Relay> Ctx<'_, R> {
    fn run_item(&mut self, item: &Item) -> Result<(), Flow> {
        for (i, step) in item.steps.iter().enumerate() {
            self.step = Some(i);
            self.check_stop()?;
            self.run_step(step)?;
        }
        self.step = None;
        if let Some(expect) = &item.expect {
            self.check_stop()?;
            let settle = self.settle;
            self.wait_expect(expect, settle, "expect_mismatch")?;
        }
        Ok(())
    }

    fn check_stop(&mut self) -> Result<(), Flow> {
        if self.cancel.is_cancelled() {
            return Err(Flow::Stop(StopReason::Cancelled));
        }
        while let Some(event) = self.relay.poll_event() {
            let RelayEvent::Detached { tab, reason } = event;
            if tab == self.tab {
                return Err(Flow::Stop(StopReason::from_detach(&reason)));
            }
        }
        Ok(())
    }

    /// Pauses in short slices so cancellation and a detached debugger are noticed.
    fn sleep_checked(&mut self, total: Duration) -> Result<(), Flow> {
        let end = Instant::now() + total;
        loop {
            self.check_stop()?;
            let now = Instant::now();
            if now >= end {
                return Ok(());
            }
            thread::sleep((end - now).min(Duration::from_millis(20)));
        }
    }

    /// One request to the extension about this tab. An action (or a timer, or the
    /// user) may have taken the tab to a page that is off limits: nothing is sent
    /// to such a page, and nothing read from it is used.
    fn call(&mut self, method: &str, mut params: Value, label: &str) -> Result<Value, Flow> {
        self.check_stop()?;
        let acts = method == "act";
        if acts {
            self.check_page()?;
        }
        params["tab"] = json!(self.tab);
        let answer = self.relay.call(method, params, self.cfg.call_timeout);
        if !acts {
            self.check_page()?;
        }
        answer.map_err(|e| flow_of(e, label))
    }

    /// Stops the run when the tab shows a page the browser tools refuse.
    fn check_page(&mut self) -> Result<(), Flow> {
        let answer = self
            .relay
            .call("tabs", json!({}), self.cfg.call_timeout)
            .map_err(|e| flow_of(e, "the tab"))?;
        let tabs = answer.get("tabs").and_then(Value::as_array);
        let tab = tabs
            .into_iter()
            .flatten()
            .filter_map(TabInfo::from_json)
            .find(|t| t.tab == self.tab)
            .ok_or(Flow::Stop(StopReason::TabClosed))?;
        match policy::forbidden_reason(&tab.url) {
            Some(_) => Err(Flow::Stop(StopReason::ForbiddenTab)),
            None => Ok(()),
        }
    }

    fn run_step(&mut self, step: &Step) -> Result<(), Flow> {
        match &step.op {
            Op::Sleep(ms) => self.sleep_checked(Duration::from_millis(*ms)),
            Op::Until { expect, timeout_ms } => {
                let timeout = timeout_ms.map(Duration::from_millis).unwrap_or(self.settle);
                self.wait_expect(expect, timeout, "wait_timeout")
            }
            Op::Activate => self
                .call("act", json!({ "op": "activate" }), "the tab")
                .map(drop),
            Op::Click => self.act_on(required(step)?, "click", json!({})),
            Op::Fill(value) => self.act_on(required(step)?, "fill", json!({ "value": value })),
            Op::Select(by) => {
                let extra = match by {
                    SelectBy::Value(v) => json!({ "value": v }),
                    SelectBy::Label(l) => json!({ "label": l }),
                    SelectBy::Index(i) => json!({ "index": i }),
                };
                self.act_on(required(step)?, "select", extra)
            }
            Op::SetFiles(files) => {
                for file in files {
                    check_file(file)?;
                }
                let paths: Vec<String> = files.iter().map(|f| f.display().to_string()).collect();
                self.act_on(required(step)?, "setFiles", json!({ "files": paths }))
            }
            Op::Type(text) => self.act_maybe_on(step, "type", json!({ "text": text })),
            Op::Key(key) => self.act_maybe_on(step, "key", json!({ "key": key })),
        }
    }

    /// `type` and `key` go to the target, or to whatever has the focus.
    fn act_maybe_on(&mut self, step: &Step, op: &str, extra: Value) -> Result<(), Flow> {
        match &step.target {
            Some(target) => self.act_on(target, op, extra),
            None => {
                let mut params = extra;
                params["op"] = json!(op);
                self.call("act", params, "the focused element").map(drop)
            }
        }
    }

    /// Sends an operation to the node a target names. A `{role, name}` target
    /// that went stale (the page redrew) is looked up again once.
    fn act_on(&mut self, target: &Target, op: &str, extra: Value) -> Result<(), Flow> {
        let attempts = if matches!(target, Target::Query { .. }) {
            2
        } else {
            1
        };
        let mut last = None;
        for attempt in 0..attempts {
            let resolved = self.resolve(target, attempt > 0)?;
            if matches!(op, "fill" | "type")
                && resolved
                    .identity
                    .as_ref()
                    .is_some_and(|(role, _)| role == SECURE_ROLE)
            {
                return Err(fail(
                    "secure_field",
                    format!(
                        "{} is a password field; it is never written",
                        resolved.label
                    ),
                ));
            }
            let mut params = resolved.params();
            let fields = params.as_object_mut().expect("object");
            fields.extend(extra.as_object().expect("object").clone());
            fields.insert("op".into(), json!(op));
            match self.call("act", params, &resolved.label) {
                Ok(_) => return Ok(()),
                Err(Flow::Fail(f)) if f.reason == "stale_ref" => {
                    last = Some(Flow::Fail(f));
                }
                Err(other) => return Err(other),
            }
        }
        Err(last.expect("at least one attempt"))
    }

    /// Polls `expect` until it holds or `timeout` passes. `timeout_reason` names
    /// the failure when the last observation was a plain mismatch.
    fn wait_expect(
        &mut self,
        expect: &Expect,
        timeout: Duration,
        timeout_reason: &'static str,
    ) -> Result<(), Flow> {
        let deadline = Instant::now() + timeout;
        loop {
            self.check_stop()?;
            let last = match self.eval_expect(expect) {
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

    fn eval_expect(&mut self, expect: &Expect) -> Result<Eval, Flow> {
        let cond = &expect.cond;
        if matches!(cond, Condition::State(StateCheck::Gone)) {
            return self.eval_gone(&expect.target);
        }
        let (resolved, node) = match self.read_target(&expect.target) {
            Ok(found) => found,
            // Not being there is an answer to `exists`.
            Err(Flow::Fail(f))
                if f.reason == "not_found"
                    && matches!(cond, Condition::State(StateCheck::Exists)) =>
            {
                return Ok(Eval::Mismatch("absent".to_string()));
            }
            Err(e) => return Err(e),
        };
        let wants_text = !matches!(cond, Condition::State(_));
        if wants_text && node.secure {
            return Err(fail(
                "secure_field",
                format!(
                    "{} is a password field; its value is never read",
                    resolved.label
                ),
            ));
        }
        let matched = match cond {
            Condition::Equals(want) => node.text() == want,
            Condition::Pattern(re) => re.is_match(node.text()),
            Condition::Contains(part) => node.text().contains(part.as_str()),
            Condition::State(check) => state_holds(*check, &node.states),
        };
        if matched {
            return Ok(Eval::Match);
        }
        Ok(Eval::Mismatch(match cond {
            Condition::State(_) => state_summary(&node.states),
            _ => node.text().to_string(),
        }))
    }

    /// `gone` needs fresh evidence: a lookup that does not trust what was read before.
    fn eval_gone(&mut self, target: &Target) -> Result<Eval, Flow> {
        match target {
            Target::Query { .. } | Target::Selector(_) => match self.resolve(target, true) {
                Err(Flow::Fail(f)) if f.reason == "not_found" => Ok(Eval::Match),
                Ok(resolved) => Ok(Eval::Mismatch(format!("present: {}", resolved.label))),
                Err(e) => Err(e),
            },
            Target::Ref(_) => match self.read_target(target) {
                Err(Flow::Fail(f)) if matches!(f.reason, "stale_ref" | "not_found") => {
                    Ok(Eval::Match)
                }
                Ok((resolved, _)) => Ok(Eval::Mismatch(format!("present: {}", resolved.label))),
                Err(e) => Err(e),
            },
        }
    }

    /// Resolves a target and reads the node it stands for, checking that it
    /// still has the role and name it was read with. `{role, name}` targets get
    /// one retry against a fresh read of the page, because they name what to
    /// find, not a node.
    fn read_target(&mut self, target: &Target) -> Result<(Resolved, Node), Flow> {
        let attempts = if matches!(target, Target::Query { .. }) {
            2
        } else {
            1
        };
        let mut last = None;
        for attempt in 0..attempts {
            let resolved = self.resolve(target, attempt > 0)?;
            match self.read_resolved(&resolved) {
                Ok(node) => return Ok((resolved, node)),
                Err(flow) => last = Some(flow),
            }
        }
        Err(last.expect("at least one attempt"))
    }

    fn read_resolved(&mut self, resolved: &Resolved) -> Result<Node, Flow> {
        if let Some(node) = &resolved.node {
            return Ok(node.clone());
        }
        let answer = self.call(
            "read",
            json!({ "backend": resolved.backend }),
            &resolved.label,
        )?;
        let node = answer
            .get("node")
            .and_then(Node::from_json)
            .ok_or_else(|| {
                fail(
                    "backend_error",
                    "the extension answered read without a node",
                )
            })?;
        if let Some((role, name)) = &resolved.identity {
            if &node.role != role || &node.name != name {
                return Err(fail(
                    "stale_ref",
                    format!(
                        "{} was {} but now reads as {}; nothing was sent",
                        resolved.label,
                        describe_identity(role, name.as_deref()),
                        node.describe()
                    ),
                ));
            }
        }
        Ok(node)
    }

    fn resolve(&mut self, target: &Target, force_refresh: bool) -> Result<Resolved, Flow> {
        match target {
            Target::Ref(n) => {
                let label = format_ref(*n);
                let entry = self.refs.lock().unwrap().get(*n).cloned();
                let Some(entry) = entry else {
                    return Err(fail(
                        "unknown_ref",
                        format!(
                            "{label} is not known; run browser_observe to get current references"
                        ),
                    ));
                };
                if entry.tab != self.tab {
                    return Err(fail(
                        "wrong_tab",
                        format!("{label} belongs to tab {}, not tab {}", entry.tab, self.tab),
                    ));
                }
                Ok(Resolved {
                    backend: entry.backend,
                    identity: Some((entry.role, entry.name)),
                    node: None,
                    label,
                })
            }
            Target::Selector(selector) => self.resolve_selector(selector, target.describe()),
            Target::Query { role, name } => self.resolve_query(
                role.as_deref(),
                name.as_deref(),
                target.describe(),
                force_refresh,
            ),
        }
    }

    fn resolve_selector(&mut self, selector: &str, label: String) -> Result<Resolved, Flow> {
        let answer = self.call("query", json!({ "selector": selector, "limit": 6 }), &label)?;
        let count = answer.get("count").and_then(Value::as_u64).unwrap_or(0);
        let matches: Vec<Node> = answer
            .get("matches")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Node::from_json).collect())
            .unwrap_or_default();
        match (count, matches.into_iter().next()) {
            (0, _) => Err(fail(
                "not_found",
                format!("no element matches {label}; run browser_observe to see what is there"),
            )),
            (1, Some(node)) => Ok(Resolved {
                backend: node.backend.ok_or_else(|| {
                    fail(
                        "backend_error",
                        "the extension answered query without a node id",
                    )
                })?,
                identity: None,
                node: Some(node),
                label,
            }),
            _ => Err(fail(
                "ambiguous",
                format!("{count} elements match {label}; use a more specific selector"),
            )),
        }
    }

    fn resolve_query(
        &mut self,
        role: Option<&str>,
        name: Option<&str>,
        label: String,
        force_refresh: bool,
    ) -> Result<Resolved, Flow> {
        let mut rebuilt = false;
        if force_refresh || self.snapshot.is_none() {
            self.snapshot = Some(self.build_snapshot()?);
            rebuilt = true;
        }
        loop {
            let snapshot = self.snapshot.as_ref().expect("snapshot");
            let found = snapshot.find(role, name);
            match found.len() {
                1 => {
                    let node = &snapshot.nodes[found[0]];
                    return Ok(Resolved {
                        backend: node.backend.expect("find only returns nodes with an id"),
                        identity: Some((node.role.clone(), node.name.clone())),
                        node: None,
                        label,
                    });
                }
                0 if !rebuilt => {
                    self.snapshot = Some(self.build_snapshot()?);
                    rebuilt = true;
                }
                0 => {
                    let mut detail = format!(
                        "no element matches {label}; run browser_observe to see what is there"
                    );
                    if snapshot.cut {
                        detail.push_str(" (the page has more nodes than could be read)");
                    }
                    return Err(fail("not_found", detail));
                }
                n => {
                    let refs = self.refs.lock().unwrap();
                    let shown: Vec<String> = found
                        .iter()
                        .take(6)
                        .map(|&i| {
                            let node = &snapshot.nodes[i];
                            let id = node.backend.and_then(|b| {
                                refs.lookup(self.tab, b, &node.role, node.name.as_deref())
                            });
                            match id {
                                Some(id) => format!("{} {}", format_ref(id), node.describe()),
                                None => node.describe(),
                            }
                        })
                        .collect();
                    return Err(fail(
                        "ambiguous",
                        format!(
                            "{n} elements match {label}: {}; use a ref or a more specific name",
                            shown.join(", ")
                        ),
                    ));
                }
            }
        }
    }

    /// Reads the whole page once and registers references for what it finds.
    fn build_snapshot(&mut self) -> Result<Snapshot, Flow> {
        let answer = self.call(
            "snapshot",
            json!({ "maxNodes": self.cfg.snapshot_max_nodes }),
            "the page",
        )?;
        let snapshot = Snapshot::from_json(&answer)
            .map_err(|e| fail("backend_error", format!("unreadable snapshot: {e}")))?;
        let mut refs = self.refs.lock().unwrap();
        for node in &snapshot.nodes {
            if let Some(backend) = node.backend {
                refs.intern(self.tab, backend, &node.role, node.name.as_deref());
            }
        }
        Ok(snapshot)
    }
}

fn required(step: &Step) -> Result<&Target, Flow> {
    step.target
        .as_ref()
        .ok_or_else(|| fail("invalid_step", "step has no target"))
}

fn check_file(path: &Path) -> Result<(), Flow> {
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() => Ok(()),
        Ok(_) => Err(fail(
            "file_not_found",
            format!("{} is not a file; nothing was sent", path.display()),
        )),
        Err(e) => Err(fail(
            "file_not_found",
            format!("cannot read {}: {e}; nothing was sent", path.display()),
        )),
    }
}

/// What a failed request means for the plan.
fn flow_of(e: RelayError, label: &str) -> Flow {
    match e {
        RelayError::Cancelled => Flow::Stop(StopReason::Cancelled),
        RelayError::Disconnected(_) | RelayError::Unavailable(_) => {
            Flow::Stop(StopReason::ExtensionDisconnected)
        }
        RelayError::Timeout(m) => fail("app_busy", format!("{label}: {m}")),
        RelayError::Protocol(m) => fail("backend_error", format!("{label}: {m}")),
        RelayError::Remote(r) => remote_flow(r, label),
    }
}

/// Error codes of the extension that are failure reasons as they are.
const PASS_THROUGH: &[&str] = &[
    "not_visible",
    "obscured",
    "action_unsupported",
    "option_not_found",
    "chooser_timeout",
    "invalid_selector",
];

fn remote_flow(e: RemoteError, label: &str) -> Flow {
    let detail_text = |key: &str| {
        e.detail
            .as_ref()
            .and_then(|d| d.get(key))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    if let Some(reason) = PASS_THROUGH.iter().find(|r| **r == e.code) {
        return fail(reason, format!("{label}: {}", e.message));
    }
    match e.code.as_str() {
        "stale_ref" => {
            let now = detail_text("role")
                .map(|role| describe_identity(&role, detail_text("name").as_deref()));
            fail(
                "stale_ref",
                match now {
                    Some(now) => format!("{label} now reads as {now}; nothing was sent"),
                    None => format!("{label} changed since it was read; nothing was sent"),
                },
            )
        }
        "stale_node" => fail(
            "stale_ref",
            format!("{label} no longer exists; nothing was sent"),
        ),
        "debugger_detached" | "not_attached" => Flow::Stop(StopReason::from_detach(
            &detail_text("reason").unwrap_or_default(),
        )),
        "no_such_tab" | "tab_closed" => Flow::Stop(StopReason::TabClosed),
        "extension_disconnected" => Flow::Stop(StopReason::ExtensionDisconnected),
        "disabled" => fail("disabled", format!("{label} is disabled; nothing was sent")),
        "secure_field" => fail(
            "secure_field",
            format!("{label} is a password field; it is never written"),
        ),
        _ => fail("backend_error", format!("{label}: {}", e.message)),
    }
}

#[cfg(test)]
mod tests;
