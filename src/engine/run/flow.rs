use std::borrow::Cow;

use super::*;
use crate::engine::plan::{
    Assignment, FlowOp, Predicate, Repeat, Source, Template, MAX_STEPS, parse_expect, parse_find,
    parse_step,
};

enum Binding<E> {
    Literal(Value),
    Read,
    Element {
        window: u32,
        target: Resolved<E>,
        value: Option<String>,
    },
}

#[derive(Clone, Copy, Debug)]
enum PathPart {
    Index(usize),
    Branch(&'static str),
}

#[derive(Debug, Clone)]
pub(super) struct Skipped {
    id: Value,
    step: Value,
    reason: &'static str,
}

impl Skipped {
    pub(super) fn to_json(&self) -> Value {
        json!({ "id": self.id, "step": self.step, "reason": self.reason })
    }
}

pub(super) struct PlanFlow<E> {
    bindings: BTreeMap<String, Binding<E>>,
    path: Vec<PathPart>,
    count: usize,
    input_steps: usize,
    nested_op: Option<&'static str>,
    pub(super) skipped: Vec<Skipped>,
}

impl<E> Default for PlanFlow<E> {
    fn default() -> Self {
        Self { bindings: BTreeMap::new(), path: Vec::new(), count: 0, input_steps: 0, nested_op: None, skipped: Vec::new() }
    }
}

impl<E> PlanFlow<E> {
    pub(super) fn bind_values(&mut self, values: &BTreeMap<String, Value>) {
        self.bindings.extend(values.iter().map(|(name, value)| (name.clone(), Binding::Literal(value.clone()))));
    }

    pub(super) fn bind_read(&mut self, name: String) {
        self.bindings.insert(name, Binding::Read);
    }

    fn location(&self, root: usize) -> Value {
        if self.path.is_empty() {
            return json!(root);
        }
        let mut path = Vec::with_capacity(self.path.len() + 1);
        path.push(json!(root));
        path.extend(self.path.iter().map(|part| match part {
            PathPart::Index(index) => json!(index),
            PathPart::Branch(name) => json!(name),
        }));
        Value::Array(path)
    }

    pub(super) fn clear_location(&mut self) {
        self.path.clear();
        self.nested_op = None;
    }

    pub(super) fn locate_failure(&self, report: &mut RunReport, root: Option<usize>) {
        if let Some(root) = root.filter(|_| !self.path.is_empty()) {
            let path = self.location(root);
            if let Some(stopped) = &mut report.stopped {
                stopped.step_path = Some(path);
            } else if let Some(failure) = report.failures.last_mut() {
                failure.step_path = Some(path);
                failure.op = self.nested_op.map(str::to_owned);
            }
        }
    }

    fn lookup<'a>(
        &'a self,
        reads: &'a BTreeMap<String, String>,
        name: &str,
        field: Option<&str>,
    ) -> Option<Cow<'a, str>> {
        match self.bindings.get(name)? {
            Binding::Literal(value) => match field.map_or(Some(value), |field| value.get(field))? {
                Value::String(s) => Some(Cow::Borrowed(s)),
                Value::Number(n) => Some(Cow::Owned(n.to_string())),
                Value::Bool(b) => Some(Cow::Borrowed(if *b { "true" } else { "false" })),
                Value::Null => Some(Cow::Borrowed("null")),
                _ => None,
            },
            Binding::Read if field.is_none() => reads.get(name).map(|s| Cow::Borrowed(s.as_str())),
            Binding::Read => None,
            Binding::Element { target, value, .. } => {
                let text = match field? {
                    "name" => target.name.as_deref(),
                    "role" => Some(target.role.as_str()),
                    "value" => value.as_deref(),
                    _ => None,
                }?;
                Some(Cow::Borrowed(text))
            }
        }
    }
}

fn unknown_variable(name: &str) -> Flow {
    unsent("unknown_variable", format!("variable {name:?} has no value here"))
}

impl<E> RunCtx<'_, E> {
    fn expand(&self, template: &Template) -> Result<Value, Flow> {
        template.render(|name, field| self.flow.lookup(&self.reads, name, field))
            .map_err(|name| unknown_variable(&name))
    }

    pub(super) fn materialize_expect<'a>(
        &self,
        expect: &'a Expect,
        template: Option<&Template>,
    ) -> Result<Cow<'a, Expect>, Flow> {
        match template {
            None => Ok(Cow::Borrowed(expect)),
            Some(template) => {
                let value = self.expand(template)?;
                parse_expect(&value, "condition").map(Cow::Owned).map_err(template_error)
            }
        }
    }
}

fn template_error(detail: String) -> Flow {
    unsent("invalid_variable_value", detail)
}

fn may_skip(failure: &StepFailure) -> bool {
    failure.delivery == InputDelivery::NotSent
        && !failure.reason.starts_with("secure_")
        && failure.reason != "forbidden_app"
}

impl<B: Backend> Engine<B> {
    pub(super) fn run_planned_step(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        step: &Step,
        id: &Value,
    ) -> Result<(), Flow> {
        self.check_stop(ctx)?;
        if ctx.flow.count == MAX_STEPS {
            return Err(fail("step_limit", format!("plan exceeded {MAX_STEPS} executed steps")));
        }
        ctx.flow.count += 1;
        let depth = ctx.flow.path.len();
        let op = ctx.flow.nested_op;
        let input_before = ctx.flow.input_steps;
        let result = (|| {
            let effective;
            let step = if let Some(template) = &step.template {
                let value = ctx.expand(template)?;
                effective = parse_step(&value, "step", true).map_err(template_error)?;
                &effective
            } else {
                step
            };
            match &step.op {
                Op::Flow(flow) => self.run_flow(ctx, flow, step.target.as_ref(), id),
                _ => {
                    let result = self.run_step(ctx, step, id);
                    if !matches!(step.op, Op::Sleep(_) | Op::Until { .. } | Op::Window { .. } | Op::Read(_))
                        && !matches!(&result, Err(Flow::Fail(f)) if f.delivery == InputDelivery::NotSent)
                    {
                        // A backend failure can still follow partial delivery.
                        ctx.last_input = Some(Instant::now());
                        ctx.flow.input_steps += 1;
                    }
                    result
                }
            }
        })();
        let result = if ctx.flow.input_steps != input_before {
            result.map_err(Flow::maybe_sent)
        } else {
            result
        };
        match result {
            Err(Flow::Fail(f)) if step.optional && !ctx.lost_lease && may_skip(&f) => {
                self.check_stop(ctx)?;
                ctx.flow.skipped.push(Skipped {
                    id: id.clone(),
                    step: ctx.flow.location(ctx.step.expect("a step is running")),
                    reason: f.reason,
                });
            }
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        ctx.flow.path.truncate(depth);
        ctx.flow.nested_op = op;
        Ok(())
    }

    fn run_nested_steps(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        steps: &[Step],
        branch: &'static str,
        iteration: Option<usize>,
        id: &Value,
    ) -> Result<(), Flow> {
        if steps.is_empty() {
            return Ok(());
        }
        let depth = ctx.flow.path.len();
        let op = ctx.flow.nested_op;
        ctx.flow.path.push(PathPart::Branch(branch));
        if let Some(i) = iteration {
            ctx.flow.path.push(PathPart::Index(i));
        }
        for (i, step) in steps.iter().enumerate() {
            ctx.flow.path.push(PathPart::Index(i));
            ctx.flow.nested_op = Some(step.op_name());
            self.run_planned_step(ctx, step, id)?;
            ctx.flow.path.pop();
        }
        ctx.flow.path.truncate(depth);
        ctx.flow.nested_op = op;
        Ok(())
    }

    fn run_flow(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        flow: &FlowOp,
        target: Option<&Target>,
        id: &Value,
    ) -> Result<(), Flow> {
        match flow {
            FlowOp::If { when, timeout_ms, yes, no } => {
                if self.predicate_holds(ctx, when, Duration::from_millis(*timeout_ms))? {
                    self.run_nested_steps(ctx, yes, "then", None, id)
                } else {
                    self.run_nested_steps(ctx, no, "else", None, id)
                }
            }
            FlowOp::Repeat { mode, steps } => {
                let n = match mode {
                    Repeat::Times(n) | Repeat::Until(_, n) | Repeat::Whilst(_, n) => *n,
                };
                for i in 0..n {
                    self.check_stop(ctx)?;
                    if let Repeat::Whilst(cond, _) = mode {
                        if !self.predicate_holds(ctx, cond, Duration::ZERO)? {
                            return Ok(());
                        }
                    }
                    self.run_nested_steps(ctx, steps, "steps", Some(i as usize), id)?;
                    if let Repeat::Until(cond, _) = mode {
                        if self.predicate_holds(ctx, cond, Duration::ZERO)? {
                            return Ok(());
                        }
                    }
                }
                if matches!(mode, Repeat::Times(_)) {
                    return Ok(());
                }
                if let Repeat::Whilst(cond, _) = mode {
                    if !self.predicate_holds(ctx, cond, Duration::ZERO)? {
                        return Ok(());
                    }
                }
                // The loop's own condition sends nothing. The enclosing step
                // promotes this to MaybeSent if a nested action ran.
                Err(unsent("repeat_limit", format!("repeat condition did not finish after {n} iterations")))
            }
            FlowOp::ForEach { source, name, steps } => {
                let run = |ctx: &mut RunCtx<'_, B::Element>, entries: &mut dyn Iterator<Item = Binding<B::Element>>| {
                    let previous = ctx.flow.bindings.remove(name);
                    let result = (|| {
                        for (i, entry) in entries.enumerate() {
                            self.check_stop(ctx)?;
                            ctx.flow.bindings.insert(name.clone(), entry);
                            self.run_nested_steps(ctx, steps, "steps", Some(i), id)?;
                        }
                        Ok(())
                    })();
                    if let Some(previous) = previous {
                        ctx.flow.bindings.insert(name.clone(), previous);
                    } else {
                        ctx.flow.bindings.remove(name);
                    }
                    result
                };
                match source {
                    Source::List(list) => run(ctx, &mut list.iter().cloned().map(Binding::Literal)),
                    Source::Find { .. } => {
                        // Snapshot before the first action. Never re-run the query by index
                        // after an action has removed or reordered any of the matches.
                        let entries = self.find_bindings(ctx, source)?;
                        run(ctx, &mut entries.into_iter())
                    }
                }
            }
            FlowOp::Set { name, source } => {
                let value = match source {
                    Assignment::Literal(value) => value.clone(),
                    Assignment::Element(pattern) => {
                        let target = target.expect("element assignment needs a target");
                        let (resolved, info) = self.resolve_verified(ctx, target, VALUE_OPTS)?;
                        check_not_secure(&resolved, &info)?;
                        let text = info.value.unwrap_or_default();
                        Value::String(match pattern {
                            None => text,
                            Some(re) => re.captures(&text).and_then(|c| c.get(1))
                                .map(|m| m.as_str().to_owned())
                                .ok_or_else(|| unsent("no_capture", "pattern did not capture a value"))?,
                        })
                    }
                };
                ctx.flow.bindings.insert(name.clone(), Binding::Literal(value));
                Ok(())
            }
        }
    }

    fn predicate_holds(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        predicate: &Predicate,
        timeout: Duration,
    ) -> Result<bool, Flow> {
        self.check_stop(ctx)?;
        let expect = ctx.materialize_expect(&predicate.expect, predicate.template.as_deref())?;
        let deadline = Instant::now() + timeout;
        loop {
            let matched = match self.eval_condition(ctx, &expect, true) {
                Ok(Eval::Match) => true,
                Ok(Eval::Mismatch(_)) => false,
                Err(Flow::Fail(f)) if f.reason == "not_found" || (f.reason == "stale_ref" && matches!(
                    expect.as_ref(), Expect::Element { target: Target::Ref(_) | Target::Var(_), .. }
                )) => false,
                Err(error) => return Err(error),
            };
            self.check_stop(ctx)?;
            if matched {
                return Ok(true);
            }
            let wait = deadline.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                return Ok(false);
            }
            self.sleep_checked(ctx, wait.min(self.cfg.poll_interval))?;
        }
    }

    fn find_bindings(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        source: &Source,
    ) -> Result<Vec<Binding<B::Element>>, Flow> {
        let Source::Find { target, limit, template, read_value } = source else {
            unreachable!("not a find source")
        };
        let expanded;
        let target = if let Some(template) = template {
            expanded = parse_find(&ctx.expand(template)?, "in.find").map_err(template_error)?;
            &expanded
        } else {
            target
        };
        let Target::Query { role, name, contains, value, .. } = target else { unreachable!("find uses selector fields") };
        let role = role.as_deref().map(normalize_role);
        let query = Query {
            role: role.as_deref(), name: name.as_deref(), contains_lower: contains.as_ref().map(|s| s.to_lowercase()),
            value: value.as_deref(), nth: None, label: target.describe(),
        };
        let (window, win) = ctx.current.window()?;
        let opts = if value.is_some() { VALUE_OPTS } else { ReadOpts::IDENTITY };
        let collected = self.collect_tree(&win.element, usize::MAX, self.cfg.snapshot_max_nodes,
            opts, &|| ctx.cancel.is_cancelled())
            .map_err(|e| backend_flow(e, "window"))?;
        if collected.tree.stopped {
            return Err(Flow::Stop(StopReason::Cancelled));
        }
        self.check_stop(ctx)?;
        if collected.tree.truncated {
            return Err(fail("tree_truncated", "could not read the complete window for forEach"));
        }
        if !collected.reliable {
            return Err(fail("backend_error", "the window changed or could not be read completely"));
        }
        let tree = collected.tree;
        let mut entries = Vec::new();
        let mut todo = vec![0];
        while let Some(i) = todo.pop() {
            let Some(node) = tree.nodes.get(i) else { break };
            if query.matches(&node.info) {
                let target = Resolved {
                    element: node.element.clone(), role: node.info.role.clone(), name: node.info.name.clone(),
                    label: describe_identity(&node.info.role, node.info.name.as_deref()),
                };
                let value = if !read_value || node.info.secure {
                    None
                } else if value.is_some() {
                    node.info.value.clone()
                } else {
                    let info = verify_read(&target, self.read_node(&target.element, VALUE_OPTS))?;
                    (!info.secure).then_some(info.value).flatten()
                };
                entries.push(Binding::Element { window, target, value });
                if entries.len() == *limit {
                    break;
                }
            }
            todo.extend(node.children.iter().rev().copied());
        }
        Ok(entries)
    }

    pub(super) fn resolve_binding(
        &self,
        ctx: &RunCtx<'_, B::Element>,
        window_id: u32,
        name: &str,
        opts: ReadOpts,
    ) -> Result<(Resolved<B::Element>, NodeInfo), Flow> {
        let Some(Binding::Element { window, target, .. }) = ctx.flow.bindings.get(name) else {
            return Err(unknown_variable(name));
        };
        if *window != window_id {
            return Err(fail("wrong_window", format!("element variable {name:?} belongs to another window")));
        }
        let info = verify_read(target, self.read_node(&target.element, opts))?;
        Ok((Resolved {
            element: target.element.clone(), role: target.role.clone(), name: target.name.clone(), label: target.label.clone(),
        }, info))
    }
}
