use std::borrow::Cow;
use std::collections::HashSet;

use super::*;

pub(super) const MAX_NESTING: usize = 8;
pub(crate) const MAX_STEPS: usize = 10_000;
const MAX_REPEAT: u64 = 1_000;

#[derive(Debug, Clone)]
pub enum Keys {
    Chord(KeyCombo),
    Simultaneous(Vec<KeyCombo>),
}

pub(super) fn keys(o: &Obj, p: &str) -> Result<Keys, String> {
    match (o.get("key"), o.get("keys")) {
        (Some(v), None) => KeyCombo::parse(text(v, &format!("{p}.key"))?)
            .map(Keys::Chord)
            .map_err(|e| format!("{p}.key: {e}")),
        (None, Some(v)) if v.as_array().is_some_and(|a| !a.is_empty()) => {
            let mut seen = Vec::new();
            key_list(o, "keys", p, |s, path| {
                let combo = KeyCombo::parse(s).map_err(|e| format!("{path}: {e}"))?;
                if seen.contains(&combo.key) {
                    return Err(format!("{path}: a key may only be held once"));
                }
                seen.push(combo.key);
                Ok(combo)
            })
            .map(Keys::Simultaneous)
        }
        (None, Some(_)) => Err(format!("{p}.keys: expected a nonempty array")),
        (None, None) => Err(format!("{p}.key: required (give key or keys)")),
        (Some(_), Some(_)) => Err(format!("{p}.key: give key or keys, not both")),
    }
}

#[derive(Debug, Clone)]
pub enum FlowOp {
    If {
        when: Predicate,
        timeout_ms: u64,
        yes: Vec<Step>,
        no: Vec<Step>,
    },
    Repeat {
        mode: Repeat,
        steps: Vec<Step>,
    },
    ForEach {
        source: Source,
        name: String,
        steps: Vec<Step>,
    },
    Set {
        name: String,
        source: Assignment,
    },
}

#[derive(Debug, Clone)]
pub enum Repeat {
    Times(u64),
    Until(Predicate, u64),
    Whilst(Predicate, u64),
}

#[derive(Debug, Clone)]
pub enum Source {
    List(Vec<Value>),
    Find {
        target: Target,
        limit: usize,
        template: Option<Box<Template>>,
        read_value: bool,
    },
}

#[derive(Debug, Clone)]
pub enum Assignment {
    Literal(Value),
    Element(Option<Regex>),
}

#[derive(Debug, Clone)]
pub struct Predicate {
    pub expect: Expect,
    pub template: Option<Box<Template>>,
}

impl FlowOp {
    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::If { .. } => "if",
            Self::Repeat { .. } => "repeat",
            Self::ForEach { .. } => "forEach",
            Self::Set { .. } => "set",
        }
    }

    fn mentions_field(&self, name: &str, field: &str) -> bool {
        let template = match self {
            Self::If { when, .. } => when.template.as_deref(),
            Self::Repeat { mode: Repeat::Until(cond, _) | Repeat::Whilst(cond, _), .. } =>
                cond.template.as_deref(),
            Self::ForEach { source: Source::Find { template, .. }, .. } => template.as_deref(),
            _ => None,
        };
        template.is_some_and(|template| template.mentions_field(name, field))
    }

    pub(super) fn children(&self) -> impl Iterator<Item = &Step> {
        let (first, second): (&[Step], &[Step]) = match self {
            Self::If { yes, no, .. } => (yes, no),
            Self::Repeat { steps, .. } | Self::ForEach { steps, .. } => (steps, &[]),
            Self::Set { .. } => (&[], &[]),
        };
        first.iter().chain(second)
    }
}

#[derive(Debug, Clone)]
pub struct Template {
    input: Value,
    slots: Vec<Slot>,
}

#[derive(Debug, Clone)]
struct Slot {
    pointer: String,
    parts: Vec<Part>,
    regex: bool,
}

#[derive(Debug, Clone)]
enum Part {
    Text(String),
    Var(String, Option<String>),
}

fn identifier(s: &str) -> bool {
    let mut bytes = s.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn variable(s: &str) -> Option<(&str, Option<&str>)> {
    let (name, field) = s.split_once('.').map_or((s, None), |(n, f)| (n, Some(f)));
    (identifier(name) && field.is_none_or(identifier)).then_some((name, field))
}

fn template_parts(s: &str, regex: bool) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut from = 0;
    let mut literal = 0;
    while let Some(offset) = s[from..].find("${") {
        let i = from + offset;
        from = i + 2;
        if i > literal && s.as_bytes()[i - 1] == b'$' {
            parts.push(Part::Text(s[literal..i - 1].into()));
            let end = s[from..].find('}').map(|n| from + n + 1);
            let end = end.filter(|&end| variable(&s[from..end - 1]).is_some()).unwrap_or(from);
            let escaped = &s[i..end];
            parts.push(Part::Text(if regex { regex::escape(escaped) } else { escaped.into() }));
            literal = end;
            from = end;
        } else if let Some((j, (name, field))) = s[from..].find('}').and_then(|j| {
            variable(&s[from..from + j]).map(|key| (j, key))
        }) {
            parts.push(Part::Text(s[literal..i].into()));
            parts.push(Part::Var(name.into(), field.map(str::to_owned)));
            literal = from + j + 1;
            from = literal;
        }
    }
    if !parts.is_empty() {
        parts.push(Part::Text(s[literal..].into()));
    }
    parts
}

fn render_parts<'a>(
    parts: &[Part],
    regex: bool,
    lookup: &mut impl FnMut(&str, Option<&str>) -> Option<Cow<'a, str>>,
) -> Result<String, String> {
    let mut expanded = String::new();
    for part in parts {
        match part {
            Part::Text(s) => expanded.push_str(s),
            Part::Var(name, field) => {
                let item = lookup(name, field.as_deref()).ok_or_else(|| {
                    field.as_ref().map_or_else(|| name.clone(), |f| format!("{name}.{f}"))
                })?;
                if regex {
                    expanded.push_str(&regex::escape(&item));
                } else {
                    expanded.push_str(&item);
                }
            }
        }
    }
    Ok(expanded)
}

/// Expand a static variable template, borrowing text that has no template.
pub(crate) fn interpolate<'a>(
    text: &'a str,
    vars: &Obj,
    regex: bool,
) -> Result<Cow<'a, str>, String> {
    let parts = template_parts(text, regex);
    if parts.is_empty() {
        return Ok(Cow::Borrowed(text));
    }
    render_parts(&parts, regex, &mut |name, field| {
        let value = vars.get(name)?;
        match field.map_or(Some(value), |field| value.get(field))? {
            Value::String(s) => Some(Cow::Borrowed(s)),
            Value::Number(n) => Some(Cow::Owned(n.to_string())),
            Value::Bool(b) => Some(Cow::Borrowed(if *b { "true" } else { "false" })),
            Value::Null => Some(Cow::Borrowed("null")),
            _ => None,
        }
    })
    .map(Cow::Owned)
}

impl Template {
    fn mentions_field(&self, name: &str, field: &str) -> bool {
        self.slots.iter().flat_map(|slot| &slot.parts).any(|part| {
            matches!(part, Part::Var(n, Some(f)) if n == name && f == field)
        })
    }

    pub(crate) fn render<'a>(
        &self,
        mut lookup: impl FnMut(&str, Option<&str>) -> Option<Cow<'a, str>>,
    ) -> Result<Value, String> {
        let mut value = self.input.clone();
        for slot in &self.slots {
            let expanded = render_parts(&slot.parts, slot.regex, &mut lookup)?;
            *value.pointer_mut(&slot.pointer).expect("template slot") = Value::String(expanded);
        }
        Ok(value)
    }
}

struct Slots<'a> {
    values: Vec<Slot>,
    names: &'a HashSet<String>,
    path: &'a str,
}

impl Slots<'_> {
    fn text(&mut self, v: &Value, pointer: &str, regex: bool) -> Result<(), String> {
        let Some(s) = v.as_str().filter(|s| s.contains("${")) else {
            return Ok(());
        };
        let parts = template_parts(s, regex);
        for part in &parts {
            if let Part::Var(name, _) = part {
                self.known(name, pointer)?;
            }
        }
        if !parts.is_empty() {
            self.values.push(Slot { pointer: pointer.into(), parts, regex });
        }
        Ok(())
    }

    fn known(&self, name: &str, pointer: &str) -> Result<(), String> {
        if !self.names.contains(name) {
            return Err(format!("{}{}: unknown variable {name:?}", self.path, pointer.replace('/', ".")));
        }
        Ok(())
    }

    fn fields(&mut self, v: &Value, at: &str, keys: &[&str]) -> Result<(), String> {
        for &key in keys {
            if let Some(field) = v.get(key).filter(|v| v.as_str().is_some_and(|s| s.contains("${"))) {
                self.text(field, &format!("{at}/{key}"), matches!(key, "pattern" | "titlePattern"))?;
            }
        }
        Ok(())
    }

    fn target(&mut self, v: &Value, at: &str) -> Result<(), String> {
        if let Some(name) = v.get("var").and_then(Value::as_str) {
            self.known(name, &format!("{at}/var"))?;
        }
        self.fields(v, at, &["name", "contains", "value"])
    }

    fn selector(&mut self, v: &Value, at: &str) -> Result<(), String> {
        self.fields(v, at, &["name", "contains"])?;
        if let Some(target) = v.get("target") {
            self.target(target, &format!("{at}/target"))?;
        }
        Ok(())
    }

    fn expect(&mut self, v: &Value, at: &str) -> Result<(), String> {
        self.selector(v, at)?;
        self.fields(v, at, &["equals", "value", "pattern"])?;
        if let Some(window) = v.get("window") {
            self.fields(window, &format!("{at}/window"), &["title", "titlePattern"])?;
        }
        Ok(())
    }

    fn step(&mut self, v: &Value, op: &str) -> Result<(), String> {
        self.selector(v, "")?;
        match op {
            "type" | "inserttext" | "selecttext" => self.fields(v, "", &["text"]),
            "setvalue" => self.fields(v, "", &["value"]),
            "set" => self.fields(v, "", &["value", "pattern"]),
            "key" => self.fields(v, "", &["key"]),
            "gesture" => {
                if let Some(steps) = v.get("steps").and_then(Value::as_array) {
                    for (i, step) in steps.iter().enumerate() {
                        let at = format!("/steps/{i}");
                        self.fields(step, &at, &["key", "as"])?;
                        self.selector(step, &at)?;
                    }
                }
                Ok(())
            }
            "paste" => self.fields(v, "", &["content"]),
            "window" => self.fields(v, "", &["title", "titlePattern"]),
            "wait" => v.get("until").map_or(Ok(()), |cond| self.expect(cond, "/until")),
            "menu" => {
                if let Some(path) = v.get("path").and_then(Value::as_array) {
                    for (i, part) in path.iter().enumerate().filter(|(_, v)| v.as_str().is_some_and(|s| s.contains("${"))) {
                        self.text(part, &format!("/path/{i}"), false)?;
                    }
                }
                Ok(())
            }
            "drag" => {
                if let Some(path) = v.get("path").and_then(Value::as_array) {
                    for (i, point) in path.iter().enumerate().filter(|(_, v)| v.is_object()) {
                        self.target(point, &format!("/path/{i}"))?;
                    }
                } else {
                    for key in ["from", "to"] {
                        if let Some(point) = v.get(key) {
                            self.target(point, &format!("/{key}"))?;
                        }
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

fn with_template<T>(
    input: &Value,
    path: &str,
    names: &HashSet<String>,
    collect: impl FnOnce(&mut Slots<'_>) -> Result<(), String>,
    parse: impl FnOnce(&Value, &str) -> Result<T, String>,
) -> Result<(T, Option<Box<Template>>), String> {
    let mut slots = Slots { values: Vec::new(), names, path };
    collect(&mut slots)?;
    if slots.values.is_empty() {
        return parse(input, path).map(|parsed| (parsed, None));
    }
    let template = Box::new(Template { input: input.clone(), slots: slots.values });
    let mut sample = template.render(|_, _| Some(Cow::Borrowed("a"))).expect("sample defines all variables");
    for slot in &template.slots {
        if slot.parts.iter().any(|part| matches!(part, Part::Var(..))) {
            // A variable may supply only the modifier part of a key chord, or
            // a regex literal in a context that rejects a dummy substitution.
            let placeholder = if slot.pointer.ends_with("/key") { Some("a") }
                else if slot.regex { Some("()") }
                else { None };
            if let Some(s) = placeholder {
                *sample.pointer_mut(&slot.pointer).expect("template slot") = Value::String(s.into());
            }
        }
    }
    parse(&sample, path).map(|parsed| (parsed, Some(template)))
}

pub(super) struct Parser {
    display: bool,
    automatic_delivery: bool,
    maybe_window: bool,
    names: HashSet<String>,
}

impl Parser {
    pub(super) fn new(display: bool, automatic_delivery: bool, names: HashSet<String>) -> Self {
        Self { display, automatic_delivery, maybe_window: !display, names }
    }

    pub(super) fn predicate(&self, v: &Value, p: &str) -> Result<Predicate, String> {
        let (expect, template) = with_template(v, p, &self.names, |s| s.expect(v, ""), parse_expect)?;
        if !self.maybe_window && matches!(expect, Expect::Element { .. }) {
            return Err(format!("{p}: an element needs a window; use a window step first"));
        }
        Ok(Predicate { expect, template })
    }

    pub(super) fn steps(&mut self, v: &Value, p: &str, depth: usize) -> Result<Vec<Step>, String> {
        let steps = v.as_array().ok_or_else(|| format!("{p}: expected an array"))?;
        if depth > MAX_NESTING && !steps.is_empty() {
            return Err(format!("{p}: nesting exceeds {MAX_NESTING} levels"));
        }
        steps.iter().enumerate().map(|(i, v)| self.step(v, &format!("{p}[{i}]"), depth)).collect()
    }

    fn step(&mut self, v: &Value, p: &str, depth: usize) -> Result<Step, String> {
        let o = object(v, p)?;
        let op = o.get("op").and_then(Value::as_str).ok_or_else(|| format!("{p}.op: required ({OPS})"))?.to_ascii_lowercase();
        if matches!(op.as_str(), "if" | "repeat" | "foreach") {
            let op = self.flow(o, p, depth, &op)?;
            return Ok(Step {
                op: Op::Flow(Box::new(op)), target: None, menu: None,
                delivery: Delivery::default(), optional: bool_field(o, "optional", p)?, template: None,
            });
        }
        let (mut step, template) = with_template(v, p, &self.names, |s| s.step(v, &op),
            |v, p| parse_step(v, p, self.automatic_delivery))?;
        step.template = template;
        if self.display && step.delivery.background {
            return Err(format!("{p}.background: not allowed in a display plan"));
        }
        if !self.maybe_window && step.needs_window() {
            return Err(format!("{p}: {} needs a window; use a window step first", step.op_name()));
        }
        self.maybe_window |= matches!(step.op, Op::Window { .. });
        if let Op::Read(Some(name)) = &step.op {
            self.names.insert(name.clone());
        }
        if let Op::Flow(flow) = &step.op {
            if let FlowOp::Set { name, .. } = flow.as_ref() {
                self.names.insert(name.clone());
            }
        }
        Ok(step)
    }

    fn flow(&mut self, o: &Obj, p: &str, depth: usize, op: &str) -> Result<FlowOp, String> {
        let allowed: &[&str] = match op {
            "if" => &["when", "then", "else", "timeoutMs"],
            "repeat" => &["steps", "times", "until", "whilst", "maxTimes"],
            _ => &["in", "as", "steps"],
        };
        reject_extra(o, p, allowed)?;
        let body = |this: &mut Self, key| this.steps(field(o, key, p)?, &format!("{p}.{key}"), depth + 1);
        let predicate = |this: &Self, key| this.predicate(field(o, key, p)?, &format!("{p}.{key}"));
        match op {
            "if" => {
                let when = predicate(self, "when")?;
                let timeout_ms = optional(o, "timeoutMs", |v| ms(v, &format!("{p}.timeoutMs"), MAX_WAIT_MS))?.unwrap_or(0);
                let (yes, no) = if o.contains_key("else") {
                    let before = self.names.clone();
                    let maybe_window = self.maybe_window;
                    let yes = body(self, "then")?;
                    let then_names = std::mem::replace(&mut self.names, before);
                    let then_window = std::mem::replace(&mut self.maybe_window, maybe_window);
                    let no = body(self, "else")?;
                    self.names.extend(then_names);
                    self.maybe_window |= then_window;
                    (yes, no)
                } else {
                    (body(self, "then")?, Vec::new())
                };
                Ok(FlowOp::If { when, timeout_ms, yes, no })
            }
            "repeat" => {
                if ["times", "until", "whilst"].iter().filter(|&&k| o.contains_key(k)).count() != 1 {
                    return Err(format!("{p}: give exactly one of times, until or whilst"));
                }
                let limit = |v: &Value, key| bounded(v, &format!("{p}.{key}"), MAX_REPEAT);
                let (steps, mode) = if let Some(v) = o.get("times") {
                    if o.contains_key("maxTimes") {
                        return Err(format!("{p}.maxTimes: only allowed with until or whilst"));
                    }
                    (body(self, "steps")?, Repeat::Times(limit(v, "times")?))
                } else {
                    let max = optional(o, "maxTimes", |v| limit(v, "maxTimes"))?.unwrap_or(100);
                    if o.contains_key("whilst") {
                        let cond = predicate(self, "whilst")?;
                        (body(self, "steps")?, Repeat::Whilst(cond, max))
                    } else {
                        let steps = body(self, "steps")?;
                        (steps, Repeat::Until(predicate(self, "until")?, max))
                    }
                };
                nonempty_body(&steps, p)?;
                Ok(FlowOp::Repeat { mode, steps })
            }
            _ => {
                let name = binding(o, p)?;
                let mut source = match field(o, "in", p)? {
                    Value::Array(values) if values.iter().all(flat_value) => Source::List(values.clone()),
                    Value::Array(_) => return Err(format!("{p}.in: expected scalars or flat objects")),
                    Value::Object(source) => {
                        if !self.maybe_window {
                            return Err(format!("{p}.in.find: finding elements needs a window"));
                        }
                        let at = format!("{p}.in");
                        if source.keys().any(|k| !matches!(k.as_str(), "find" | "limit")) {
                            return Err(format!("{at}: expected find and optional limit"));
                        }
                        let find = field(source, "find", &at)?;
                        let (target, template) = with_template(find, &format!("{at}.find"), &self.names, |s| s.fields(find, "", &["name", "contains", "value"]), parse_find)?;
                        let limit = optional(source, "limit", |v| bounded(v, &format!("{at}.limit"), MAX_STEPS as u64))?.unwrap_or(MAX_STEPS as u64) as usize;
                        Source::Find { target, limit, template, read_value: false }
                    }
                    _ => return Err(format!("{p}.in: expected a list or a find object")),
                };
                let new = self.names.insert(name.clone());
                let steps = body(self, "steps")?;
                if new {
                    self.names.remove(&name);
                }
                nonempty_body(&steps, p)?;
                if let Source::Find { read_value, .. } = &mut source {
                    *read_value = steps.iter().any(|step| step.any(&|step| {
                        step.template.as_ref().is_some_and(|t| t.mentions_field(&name, "value"))
                            || matches!(&step.op, Op::Flow(flow) if flow.mentions_field(&name, "value"))
                    }));
                }
                Ok(FlowOp::ForEach { source, name, steps })
            }
        }
    }
}

fn nonempty_body(steps: &[Step], p: &str) -> Result<(), String> {
    if steps.is_empty() { Err(format!("{p}.steps: expected at least one step")) } else { Ok(()) }
}

fn bounded(v: &Value, p: &str, max: u64) -> Result<u64, String> {
    let n = integer(v, p)?;
    if !(1..=max).contains(&n) { Err(format!("{p}: expected 1 to {max}")) } else { Ok(n) }
}

fn reject_extra(o: &Obj, p: &str, fields: &[&str]) -> Result<(), String> {
    if let Some(key) = o.keys().find(|k| !matches!(k.as_str(), "op" | "optional") && !fields.contains(&k.as_str())) {
        return Err(format!("{p}.{key}: not allowed on this step"));
    }
    Ok(())
}

fn binding(o: &Obj, p: &str) -> Result<String, String> {
    let name = text(field(o, "as", p)?, &format!("{p}.as"))?;
    if !identifier(name) {
        return Err(format!("{p}.as: expected a variable name (letters, digits or underscore; not starting with a digit)"));
    }
    Ok(name.into())
}

pub(crate) fn validate_vars<'a>(v: &'a Value, p: &str) -> Result<&'a Obj, String> {
    let vars = object(v, p)?;
    for (name, value) in vars {
        if !identifier(name) {
            return Err(format!("{p}.{name}: expected a variable name (letters, digits or underscore; not starting with a digit)"));
        }
        if !flat_value(value) {
            return Err(format!("{p}.{name}: expected a scalar or a flat object"));
        }
    }
    Ok(vars)
}

pub(super) fn variables(v: &Value, p: &str) -> Result<BTreeMap<String, Value>, String> {
    Ok(validate_vars(v, p)?.iter().map(|(name, value)| (name.clone(), value.clone())).collect())
}

fn flat_value(v: &Value) -> bool {
    let scalar = |v: &Value| !v.is_array() && !v.is_object();
    scalar(v) || v.as_object().is_some_and(|o| o.values().all(scalar))
}

pub(crate) fn parse_find(v: &Value, p: &str) -> Result<Target, String> {
    let obj = object(v, p)?;
    if obj.keys().any(|k| !matches!(k.as_str(), "role" | "name" | "contains" | "value")) {
        return Err(format!("{p}: expected role, name, contains or value"));
    }
    Ok(parse_target_fields(obj, p, false)?.unwrap_or(Target::Query {
        role: None, name: None, contains: None, value: None, nth: None,
    }))
}

pub(super) fn assignment(o: &Obj, p: &str, target: Option<&Target>) -> Result<FlowOp, String> {
    reject_extra(o, p, &["as", "value", "pattern", "target", "ref", "role", "name", "contains", "nth"])?;
    let name = binding(o, p)?;
    let source = match (o.get("value"), target) {
        (Some(value), None) if !o.contains_key("pattern") && flat_value(value) => Assignment::Literal(value.clone()),
        (None, Some(_)) => {
            let re = optional(o, "pattern", |v| {
                let path = format!("{p}.pattern");
                let re = Regex::new(text(v, &path)?).map_err(|e| format!("{path}: invalid regular expression: {e}"))?;
                if re.captures_len() < 2 {
                    return Err(format!("{path}: expected a capturing group"));
                }
                Ok(re)
            })?;
            Assignment::Element(re)
        }
        _ => return Err(format!("{p}: give a scalar or flat object value, or a target with an optional pattern")),
    };
    Ok(FlowOp::Set { name, source })
}
