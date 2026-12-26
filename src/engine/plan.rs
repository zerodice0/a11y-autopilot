//! Path-aware JSON parsing for `desktop_run`.

use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value};

use super::find::WindowFilter;
use super::frames::parse_frame;
use super::refs::{format_ref, parse_ref};
use crate::backend::{Button, ClickOpts, DragOpts, InsertAt, ValueArg};
use crate::keys::{Key, KeyCombo, Modifiers};

mod flow;
mod gesture;

use std::collections::BTreeMap;

pub(crate) use flow::{interpolate, parse_find, validate_vars, MAX_STEPS};
pub use flow::{Assignment, FlowOp, Keys, Predicate, Repeat, Source, Template};
pub use gesture::{parse_gesture_steps, GestureMove, GestureStep};

pub const MAX_WAIT_MS: u64 = 60_000;
pub const MAX_TYPE_CHARS: usize = 10_000;
const MAX_HOLD_MS: u64 = 100_000;
const OPS: &str = "activate, bringHere, click, drag, focus, forEach, gesture, if, insertText, key, menu, move, paste, perform, press, read, repeat, scroll, selectText, set, setValue, type, wait, window";
const STATES: &str =
    "checked, unchecked, selected, unselected, enabled, disabled, focused, unfocused, exists, gone";

type Obj = Map<String, Value>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Ref(u32),
    Var(String),
    Query {
        role: Option<String>,
        name: Option<String>,
        contains: Option<String>,
        value: Option<String>,
        nth: Option<usize>,
    },
}

impl Target {
    pub fn describe(&self) -> String {
        match self {
            Self::Ref(n) => format_ref(*n),
            Self::Var(name) => format!("element from variable {name:?}"),
            Self::Query {
                role,
                name,
                contains,
                value,
                nth,
            } => {
                let mut parts = Vec::new();
                if let Some(r) = role {
                    parts.push(r.clone());
                }
                if let Some(n) = name {
                    parts.push(format!("{n:?}"));
                }
                if let Some(c) = contains {
                    parts.push(format!("name containing {c:?}"));
                }
                // Do not echo the value: a selector can contain a secret.
                if value.is_some() {
                    parts.push("with the requested value".into());
                }
                if let Some(n) = nth {
                    parts.push(format!("(nth {n})"));
                }
                parts.join(" ")
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateCheck {
    Checked,
    Unchecked,
    Selected,
    Unselected,
    Enabled,
    Disabled,
    Focused,
    Unfocused,
}

impl StateCheck {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "checked" => Self::Checked,
            "unchecked" => Self::Unchecked,
            "selected" => Self::Selected,
            "unselected" => Self::Unselected,
            "enabled" => Self::Enabled,
            "disabled" => Self::Disabled,
            "focused" => Self::Focused,
            "unfocused" => Self::Unfocused,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Checked => "checked",
            Self::Unchecked => "unchecked",
            Self::Selected => "selected",
            Self::Unselected => "unselected",
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
            Self::Focused => "focused",
            Self::Unfocused => "unfocused",
        }
    }
}

#[derive(Debug, Clone)]
pub enum Condition {
    Equals(String),
    Pattern(Regex),
    State(StateCheck),
    Present(bool),
}

#[derive(Debug, Clone)]
pub enum Expect {
    Element {
        target: Target,
        condition: Condition,
    },
    Window {
        filter: WindowFilter,
        exists: bool,
    },
}

impl Expect {
    pub fn describe_expected(&self) -> String {
        match self {
            Self::Element { condition, .. } => match condition {
                Condition::Equals(s) => s.clone(),
                Condition::Pattern(re) => format!("/{}/", re.as_str()),
                Condition::State(s) => s.name().to_string(),
                Condition::Present(exists) => presence(*exists).into(),
            },
            Self::Window { exists, .. } => presence(*exists).into(),
        }
    }
}

fn presence(exists: bool) -> &'static str {
    if exists {
        "exists"
    } else {
        "gone"
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Delivery {
    pub background: bool,
    pub takeover: bool,
}

#[derive(Debug, Clone)]
pub struct Pixel {
    pub x: f64,
    pub y: f64,
    pub frame: Option<u32>,
}

#[derive(Debug, Clone)]
pub enum Point {
    Pixel(Pixel),
    Element(Target),
}

impl Point {
    fn needs_window(&self) -> bool {
        matches!(self, Self::Element(_))
    }
}

#[derive(Debug, Clone)]
pub enum TextMatch {
    Text {
        text: String,
        prefix: Option<String>,
        suffix: Option<String>,
    },
    Chars {
        start: usize,
        end: usize,
    },
    All,
}

#[derive(Debug, Clone, Copy)]
pub enum Place {
    Select,
    Before,
    After,
}

#[derive(Debug, Clone)]
pub enum Op {
    Press,
    Perform(String),
    SetValue(ValueArg),
    InsertText {
        text: String,
        at: InsertAt,
    },
    Focus,
    Sleep(u64),
    Until {
        expect: Expect,
        timeout_ms: Option<u64>,
    },
    Click {
        point: Point,
        opts: ClickOpts,
    },
    Move(Point),
    Gesture(Vec<GestureStep>),
    Drag {
        path: Vec<Point>,
        opts: DragOpts,
    },
    Scroll {
        point: Point,
        dx: f64,
        dy: f64,
        modifiers: Modifiers,
    },
    Key {
        keys: Keys,
        hold: Duration,
    },
    Flow(Box<FlowOp>),
    Type(String),
    Paste {
        content: String,
        format: PasteFormat,
    },
    Activate,
    BringHere,
    SelectText {
        selection: TextMatch,
        place: Place,
    },
    Menu(Vec<String>),
    Window {
        filter: WindowFilter,
        timeout_ms: Option<u64>,
    },
    Read(Option<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteFormat {
    Text,
    Html,
    Markdown,
}

#[derive(Debug, Clone)]
pub struct Step {
    pub op: Op,
    pub target: Option<Target>,
    pub delivery: Delivery,
    pub menu: Option<Vec<String>>,
    pub optional: bool,
    pub template: Option<Box<Template>>,
}

impl Step {
    pub fn op_name(&self) -> &'static str {
        match &self.op {
            Op::Press => "press",
            Op::Perform(_) => "perform",
            Op::SetValue(_) => "setValue",
            Op::InsertText { .. } => "insertText",
            Op::Focus => "focus",
            Op::Sleep(_) | Op::Until { .. } => "wait",
            Op::Click { .. } => "click",
            Op::Move(_) => "move",
            Op::Gesture(_) => "gesture",
            Op::Drag { .. } => "drag",
            Op::Scroll { .. } => "scroll",
            Op::Key { .. } => "key",
            Op::Type(_) => "type",
            Op::Paste { .. } => "paste",
            Op::Activate => "activate",
            Op::BringHere => "bringHere",
            Op::SelectText { .. } => "selectText",
            Op::Menu(_) => "menu",
            Op::Window { .. } => "window",
            Op::Read(_) => "read",
            Op::Flow(flow) => flow.name(),
        }
    }

    pub(super) fn any(&self, check: &impl Fn(&Step) -> bool) -> bool {
        check(self)
            || matches!(&self.op, Op::Flow(flow) if flow.children().any(|child| child.any(check)))
    }

    fn needs_window(&self) -> bool {
        self.target.is_some()
            || self.menu.is_some()
            || match &self.op {
                Op::Click { point, .. } | Op::Move(point) | Op::Scroll { point, .. } => {
                    point.needs_window()
                }
                Op::Drag { path, .. } => path.iter().any(Point::needs_window),
                Op::Gesture(_) => true,
                Op::Until { expect, .. } => matches!(expect, Expect::Element { .. }),
                Op::Key { .. } | Op::Type(_) | Op::Paste { .. } | Op::Sleep(_) | Op::Window { .. } => false,
                Op::Flow(flow) if matches!(flow.as_ref(), FlowOp::Set { source: Assignment::Literal(_), .. }) => false,
                _ => true,
            }
    }
}

#[derive(Debug, Clone)]
pub struct Item {
    /// Echoed back in failures. Defaults to the item's index.
    pub id: Value,
    pub steps: Vec<Step>,
    pub expect: Option<Expect>,
    pub expect_template: Option<Box<Template>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowRef {
    Id(String),
    App(String),
    Display(String),
}

#[derive(Debug, Clone, Copy)]
pub enum RunObserve {
    Full,
    Diff,
}

#[derive(Debug, Clone)]
pub struct RunArgs {
    pub window: WindowRef,
    /// Variables that have a value before the first step.
    pub vars: BTreeMap<String, Value>,
    pub items: Vec<Item>,
    pub settle_ms: Option<u64>,
    pub stop_on_mismatch: bool,
    pub show_cursor: bool,
    pub observe: Option<RunObserve>,
    pub unordered: bool,
    pub(crate) idle: crate::policy::IdleWait,
}

impl RunArgs {
    pub(super) fn validate_unordered(&self) -> Result<(), String> {
        if !self.unordered {
            return Ok(());
        }
        if matches!(self.window, WindowRef::Display(_)) {
            return Err("unordered: requires a window or app".into());
        }
        let mut steps = 0;
        for (i, item) in self.items.iter().enumerate() {
            if item.expect_template.is_some()
                || matches!(&item.expect, Some(Expect::Element { target: Target::Var(_), .. }))
            {
                return Err(format!("items[{i}].expect: unordered does not allow variables"));
            }
            steps += item.steps.len();
            if steps > MAX_STEPS {
                return Err(format!("unordered: at most {MAX_STEPS} steps"));
            }
            for (j, step) in item.steps.iter().enumerate() {
                if !matches!(step.op, Op::Press | Op::SetValue(_))
                    || step.menu.is_some()
                    || step.delivery.background
                    || step.delivery.takeover
                    || step.optional
                    || step.template.is_some()
                    || matches!(step.target, Some(Target::Var(_)))
                {
                    return Err(format!("items[{i}].steps[{j}]: unordered permits only accessibility press and setValue without menu or synthetic input"));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn reads_only(&self) -> bool {
        self.items.iter().flat_map(|i| &i.steps).all(|step| {
            !step.any(&|step| !matches!(step.op,
                Op::Read(_) | Op::Sleep(_) | Op::Until { .. } | Op::Window { .. } | Op::Flow(_)))
        })
    }

    /// Whether a mandatory step requires takeover, rather than permitting it as a fallback.
    pub fn uses_takeover(&self) -> bool {
        fn required(step: &Step) -> bool {
            !step.optional && (
                (step.delivery.takeover && !step.delivery.background && !matches!(step.op, Op::BringHere))
                || matches!(&step.op, Op::Flow(flow) if flow.children().any(required))
            )
        }
        self.items.iter().flat_map(|i| &i.steps).any(required)
    }
}

fn object<'a>(v: &'a Value, path: &str) -> Result<&'a Obj, String> {
    v.as_object()
        .ok_or_else(|| format!("{path}: expected an object"))
}

fn text<'a>(v: &'a Value, path: &str) -> Result<&'a str, String> {
    v.as_str()
        .ok_or_else(|| format!("{path}: expected a string"))
}

fn nonempty<'a>(v: &'a Value, path: &str) -> Result<&'a str, String> {
    let s = text(v, path)?;
    if s.trim().is_empty() {
        return Err(format!("{path}: must not be empty"));
    }
    Ok(s)
}

fn field<'a>(obj: &'a Obj, key: &str, path: &str) -> Result<&'a Value, String> {
    obj.get(key)
        .ok_or_else(|| format!("{path}.{key}: required"))
}

fn optional<T>(
    obj: &Obj,
    key: &str,
    f: impl FnOnce(&Value) -> Result<T, String>,
) -> Result<Option<T>, String> {
    obj.get(key).filter(|v| !v.is_null()).map(f).transpose()
}

fn optional_string(obj: &Obj, key: &str, path: &str) -> Result<Option<String>, String> {
    optional(obj, key, |v| {
        text(v, &format!("{path}.{key}")).map(str::to_owned)
    })
}

fn integer(v: &Value, path: &str) -> Result<u64, String> {
    v.as_u64()
        .or_else(|| {
            v.as_f64()
                .filter(|f| *f >= 0.0 && *f < u64::MAX as f64 && f.fract() == 0.0)
                .map(|f| f as u64)
        })
        .ok_or_else(|| format!("{path}: expected a non-negative integer"))
}

fn index(v: &Value, path: &str) -> Result<usize, String> {
    usize::try_from(integer(v, path)?).map_err(|_| format!("{path}: integer is too large"))
}

fn ms(v: &Value, path: &str, max: u64) -> Result<u64, String> {
    let n = integer(v, path)?;
    if n > max {
        return Err(format!("{path}: at most {max} ms"));
    }
    Ok(n)
}

fn bool_field(obj: &Obj, key: &str, path: &str) -> Result<bool, String> {
    optional(obj, key, |v| {
        v.as_bool()
            .ok_or_else(|| format!("{path}.{key}: expected a boolean"))
    })
    .map(|v| v.unwrap_or(false))
}

fn reference(v: &Value, path: &str) -> Result<Target, String> {
    let s = text(v, path)?;
    parse_ref(s)
        .map(Target::Ref)
        .ok_or_else(|| format!("{path}: {s:?} is not an element ref for this desktop"))
}

fn parse_target_fields(o: &Obj, path: &str, flat: bool) -> Result<Option<Target>, String> {
    let role = optional_string(o, "role", path)?;
    let name = optional_string(o, "name", path)?;
    let contains = optional_string(o, "contains", path)?;
    let value = if flat {
        None
    } else {
        optional_string(o, "value", path)?
    };
    let nth = optional(o, "nth", |v| index(v, &format!("{path}.nth")))?;
    let query =
        role.is_some() || name.is_some() || contains.is_some() || value.is_some() || nth.is_some();
    if !flat {
        if let Some(v) = o.get("var") {
            if query || o.contains_key("ref") || o.len() != 1 {
                return Err(format!("{path}.var: use var alone"));
            }
            return nonempty(v, &format!("{path}.var")).map(|s| Some(Target::Var(s.into())));
        }
    }
    if let Some(r) = o.get("ref").filter(|v| !v.is_null()) {
        if query {
            return Err(format!(
                "{path}.ref: use either ref or role/name/contains/value/nth, not both"
            ));
        }
        return reference(r, &format!("{path}.ref")).map(Some);
    }
    Ok(query.then_some(Target::Query {
        role,
        name,
        contains,
        value,
        nth,
    }))
}

/// The explicit target also supports value; a flat value is reserved for the action/condition.
fn parse_target(obj: &Obj, path: &str) -> Result<Option<Target>, String> {
    let Some(v) = obj.get("target").filter(|v| !v.is_null()) else {
        return parse_target_fields(obj, path, true);
    };
    let p = format!("{path}.target");
    if parse_target_fields(obj, path, true)?.is_some() {
        return Err(format!(
            "{p}: do not combine target with flat element fields"
        ));
    }
    match v {
        Value::String(_) => reference(v, &p).map(Some),
        Value::Object(o) => parse_target_fields(o, &p, false)?
            .map(Some)
            .ok_or_else(|| format!("{p}: expected ref, var, role, name, contains, value or nth")),
        _ => Err(format!("{p}: expected a ref string or an object")),
    }
}

fn required_target(target: Option<Target>, path: &str) -> Result<Target, String> {
    target.ok_or_else(|| {
        format!("{path}.target: a target is required (ref, role, name, contains, value or nth)")
    })
}

fn window_filter(obj: &Obj, path: &str) -> Result<WindowFilter, String> {
    let get = |key| {
        optional(obj, key, |v| {
            nonempty(v, &format!("{path}.{key}")).map(str::to_owned)
        })
    };
    let title = get("title")?;
    let source = obj.get("titlePattern").filter(|v| !v.is_null())
        .map(|v| text(v, &format!("{path}.titlePattern"))).transpose()?;
    let title_pattern = WindowFilter::parse_title_pattern(title.as_deref(), source)
        .map_err(|e| format!("{path}.titlePattern: {e}"))?;
    let filter = WindowFilter { title, title_pattern, app: get("app")? };
    if filter.title.is_none() && filter.title_pattern.is_none() && filter.app.is_none() {
        return Err(format!("{path}: give at least one of title, titlePattern or app"));
    }
    Ok(filter)
}

pub fn parse_expect(v: &Value, path: &str) -> Result<Expect, String> {
    let obj = object(v, path)?;
    let target = parse_target(obj, path)?;
    let state = obj.get("state");
    let equals = obj.get("equals").or_else(|| obj.get("value"));
    let pattern = obj.get("pattern");
    let state_name = |v| text(v, &format!("{path}.state")).map(|s| s.trim().to_ascii_lowercase());
    if let Some(w) = obj.get("window") {
        if target.is_some() || equals.is_some() || pattern.is_some() {
            return Err(format!("{path}.window: a window condition takes only state, not a target, equals, value, or pattern"));
        }
        let p = format!("{path}.window");
        let filter = window_filter(object(w, &p)?, &p)?;
        let exists = match state_name(field(obj, "state", path)?)?.as_str() {
            "exists" => true,
            "gone" => false,
            _ => {
                return Err(format!(
                    "{path}.state: window conditions use exists or gone"
                ))
            }
        };
        return Ok(Expect::Window { filter, exists });
    }
    let target = required_target(target, path)?;
    if [equals, pattern, state].iter().flatten().count() != 1
        || (obj.contains_key("equals") && obj.contains_key("value"))
    {
        return Err(format!(
            "{path}: give exactly one of equals (or value), pattern, state"
        ));
    }
    let condition = if let Some(e) = equals {
        let s = match e {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => {
                return Err(format!(
                    "{path}.{}: expected a string, number or boolean",
                    if obj.contains_key("equals") {
                        "equals"
                    } else {
                        "value"
                    }
                ))
            }
        };
        Condition::Equals(s)
    } else if let Some(p) = pattern {
        let key = format!("{path}.pattern");
        Condition::Pattern(
            Regex::new(text(p, &key)?)
                .map_err(|e| format!("{key}: invalid regular expression: {e}"))?,
        )
    } else {
        let s = state_name(state.expect("one condition"))?;
        match s.as_str() {
            "exists" => Condition::Present(true),
            "gone" => Condition::Present(false),
            _ => Condition::State(
                StateCheck::parse(&s)
                    .ok_or_else(|| format!("{path}.state: {s:?} is not one of {STATES}"))?,
            ),
        }
    };
    Ok(Expect::Element { target, condition })
}

fn finite(v: &Value, path: &str) -> Result<f64, String> {
    v.as_f64()
        .filter(|n| n.is_finite())
        .ok_or_else(|| format!("{path}: expected a finite number"))
}

fn pixel(o: &Obj, p: &str) -> Result<Pixel, String> {
    let read = |k| finite(field(o, k, p)?, &format!("{p}.{k}"));
    let frame = optional(o, "frame", |v| {
        let path = format!("{p}.frame");
        parse_frame(text(v, &path)?)
            .ok_or_else(|| format!("{path}: expected a frame id for this desktop"))
    })?;
    Ok(Pixel {
        x: read("x")?,
        y: read("y")?,
        frame,
    })
}

fn drag_point(v: &Value, p: &str) -> Result<Point, String> {
    let o = object(v, p)?;
    let target = parse_target_fields(o, p, false)?;
    if ["x", "y", "frame"].iter().any(|k| o.contains_key(*k)) {
        if target.is_some() {
            return Err(format!(
                "{p}: use a pixel point or an element target, not both"
            ));
        }
        return pixel(o, p).map(Point::Pixel);
    }
    required_target(target, p).map(Point::Element)
}

fn point(o: &Obj, target: Option<Target>, p: &str) -> Result<Point, String> {
    if let Some(v) = o.get("at") {
        let key = format!("{p}.at");
        if target.is_some() {
            return Err(format!("{key}: give target or at, not both"));
        }
        return pixel(object(v, &key)?, &key).map(Point::Pixel);
    }
    target
        .map(Point::Element)
        .ok_or_else(|| format!("{p}: a target is required when at is not given"))
}

fn key_list<T>(
    o: &Obj,
    key: &str,
    p: &str,
    mut f: impl FnMut(&str, &str) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    string_list(o, key, p, |s, path| f(s, path)).map(Option::unwrap_or_default)
}

fn string_list<T>(
    o: &Obj,
    key: &str,
    p: &str,
    mut f: impl FnMut(&str, &str) -> Result<T, String>,
) -> Result<Option<Vec<T>>, String> {
    optional(o, key, |v| {
        let path = format!("{p}.{key}");
        v.as_array()
            .ok_or_else(|| format!("{path}: expected an array"))?
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let index = format!("{path}[{i}]");
                f(nonempty(v, &index)?, &index)
            })
            .collect()
    })
}

fn menu_path(o: &Obj, key: &str, p: &str) -> Result<Option<Vec<String>>, String> {
    let path = string_list(o, key, p, |s, _| Ok(s.to_owned()))?;
    if path.as_ref().is_some_and(Vec::is_empty) {
        return Err(format!("{p}.{key}: give at least one menu label"));
    }
    Ok(path)
}

fn modifiers(o: &Obj, p: &str) -> Result<Modifiers, String> {
    let mut mods = Modifiers::default();
    let _: Option<Vec<()>> = string_list(o, "modifiers", p, |s, path| {
        // A known dummy key lets the same modifier vocabulary serve both inputs.
        if s.contains('+') {
            return Err(format!("{path}: expected a single modifier"));
        }
        let m = KeyCombo::parse(&format!("{s}+a"))
            .map_err(|e| format!("{path}: {e}"))?
            .modifiers;
        mods.shift |= m.shift;
        mods.ctrl |= m.ctrl;
        mods.alt |= m.alt;
        mods.meta |= m.meta;
        Ok(())
    })?;
    Ok(mods)
}

fn held_keys(o: &Obj, p: &str) -> Result<Vec<Key>, String> {
    key_list(o, "keys", p, |s, path| {
        let combo = KeyCombo::parse(s).map_err(|e| format!("{path}: {e}"))?;
        if !combo.modifiers.is_empty() {
            return Err(format!(
                "{path}: use a plain key here and put modifiers in modifiers"
            ));
        }
        Ok(combo.key)
    })
}

fn button(o: &Obj, p: &str) -> Result<Button, String> {
    Ok(
        optional(o, "button", |v| match text(v, &format!("{p}.button"))? {
            "left" => Ok(Button::Left),
            "right" => Ok(Button::Right),
            "middle" => Ok(Button::Middle),
            _ => Err(format!("{p}.button: expected left, right or middle")),
        })?
        .unwrap_or_default(),
    )
}

fn duration(o: &Obj, key: &str, p: &str, max: u64) -> Result<Duration, String> {
    Ok(Duration::from_millis(
        optional(o, key, |v| ms(v, &format!("{p}.{key}"), max))?.unwrap_or(0),
    ))
}

fn drag_path(o: &Obj, p: &str) -> Result<Vec<Point>, String> {
    if let Some(v) = o.get("path") {
        if o.contains_key("from") || o.contains_key("to") {
            return Err(format!("{p}.path: give path or from and to, not both"));
        }
        let points = v.as_array().filter(|a| a.len() >= 2).ok_or_else(|| {
            format!("{p}.path: expected an array of at least two points or targets")
        })?;
        return points
            .iter()
            .enumerate()
            .map(|(i, v)| drag_point(v, &format!("{p}.path[{i}]")))
            .collect();
    }
    Ok(vec![
        drag_point(field(o, "from", p)?, &format!("{p}.from"))?,
        drag_point(field(o, "to", p)?, &format!("{p}.to"))?,
    ])
}

fn text_match(o: &Obj, p: &str) -> Result<TextMatch, String> {
    let query = o.get("text");
    let all = o.get("all");
    let range = o.contains_key("start") || o.contains_key("end");
    if usize::from(query.is_some()) + usize::from(all.is_some()) + usize::from(range) != 1 {
        return Err(format!(
            "{p}: give exactly one of text, start and end, or all: true"
        ));
    }
    if let Some(v) = query {
        let text = text(v, &format!("{p}.text"))?;
        if text.is_empty() {
            return Err(format!("{p}.text: must not be empty"));
        }
        return Ok(TextMatch::Text {
            text: text.into(),
            prefix: optional_string(o, "prefix", p)?,
            suffix: optional_string(o, "suffix", p)?,
        });
    }
    for key in ["prefix", "suffix"] {
        if o.contains_key(key) {
            return Err(format!("{p}.{key}: only allowed with text"));
        }
    }
    if range {
        let start = index(field(o, "start", p)?, &format!("{p}.start"))?;
        let end = index(field(o, "end", p)?, &format!("{p}.end"))?;
        if end < start {
            return Err(format!("{p}.end: must not precede start"));
        }
        return Ok(TextMatch::Chars { start, end });
    }
    if all != Some(&Value::Bool(true)) {
        return Err(format!("{p}.all: expected true"));
    }
    Ok(TextMatch::All)
}

pub(super) fn parse_step(v: &Value, p: &str, automatic_delivery: bool) -> Result<Step, String> {
    let o = object(v, p)?;
    let name = o
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{p}.op: required ({OPS})"))?;
    let lower = name.to_ascii_lowercase();
    if lower == "gesture" {
        if let Some(field) = o.keys().find(|field| !matches!(field.as_str(), "op" | "steps" | "takeover" | "optional")) {
            return Err(format!("{p}.{field}: not allowed on gesture"));
        }
    } else if o.contains_key("steps") {
        return Err(format!("{p}.steps: only gesture takes nested steps"));
    }
    let delivery = Delivery {
        background: bool_field(o, "background", p)?,
        takeover: bool_field(o, "takeover", p)?,
    };
    let menu = menu_path(o, "menu", p)?;
    if menu.is_some() && !matches!(lower.as_str(), "click" | "press" | "perform") {
        return Err(format!("{p}.menu: only allowed on click, press or perform"));
    }
    let needs_delivery = matches!(
        lower.as_str(),
        "click" | "move" | "drag" | "scroll" | "key" | "type" | "paste"
    );
    if needs_delivery && !automatic_delivery && delivery == Delivery::default() {
        return Err(format!(
            "{p}.takeover: {name} needs \"background\": true, \"takeover\": true, or both"
        ));
    }
    if !needs_delivery && !(menu.is_some() && matches!(lower.as_str(), "press" | "perform")) {
        if delivery.background {
            return Err(format!("{p}.background: not allowed on {name}"));
        }
        if matches!(lower.as_str(), "activate" | "bringhere" | "gesture") {
            if !(delivery.takeover || automatic_delivery && lower == "activate") {
                return Err(format!("{p}.takeover: {name} needs \"takeover\": true"));
            }
        } else if delivery.takeover {
            return Err(format!("{p}.takeover: not allowed on {name}"));
        }
    }
    let mut target = parse_target(o, p)?;
    let get_text = |key| text(field(o, key, p)?, &format!("{p}.{key}"));
    let timeout = || {
        optional(o, "timeoutMs", |v| {
            ms(v, &format!("{p}.timeoutMs"), MAX_WAIT_MS)
        })
    };
    let hold = || duration(o, "holdMs", p, MAX_HOLD_MS);
    if o.contains_key("at") && !matches!(lower.as_str(), "click" | "move" | "scroll" | "inserttext")
    {
        return Err(format!(
            "{p}.at: not allowed on {name}; drag uses from and to or path"
        ));
    }
    let op = match lower.as_str() {
        "click" => {
            let count = optional(o, "count", |v| integer(v, &format!("{p}.count")))?.unwrap_or(1);
            if !(1..=3).contains(&count) {
                return Err(format!("{p}.count: expected 1 to 3"));
            }
            let hold = hold()?;
            if count > 1 && !hold.is_zero() {
                return Err(format!("{p}.holdMs: cannot hold a multi-click"));
            }
            Op::Click {
                point: point(o, target.take(), p)?,
                opts: ClickOpts {
                    button: button(o, p)?,
                    count: count as u8,
                    modifiers: modifiers(o, p)?,
                    keys: held_keys(o, p)?,
                    hold,
                    opens_menu: menu.is_some(),
                },
            }
        }
        "move" => Op::Move(point(o, target.take(), p)?),
        "gesture" => {
            let steps = parse_gesture_steps(field(o, "steps", p)?, &format!("{p}.steps"))?;
            if steps.is_empty() {
                return Err(format!("{p}.steps: an inline gesture needs at least one step"));
            }
            Op::Gesture(steps)
        }
        "drag" => Op::Drag {
            path: drag_path(o, p)?,
            opts: DragOpts {
                button: button(o, p)?,
                modifiers: modifiers(o, p)?,
                keys: held_keys(o, p)?,
                duration: duration(o, "durationMs", p, MAX_WAIT_MS)?,
            },
        },
        "scroll" => {
            let delta =
                |k| optional(o, k, |v| finite(v, &format!("{p}.{k}"))).map(|n| n.unwrap_or(0.0));
            let (dx, dy) = (delta("dx")?, delta("dy")?);
            if dx == 0.0 && dy == 0.0 {
                return Err(format!(
                    "{p}.dx/dy: at least one scroll delta must be nonzero"
                ));
            }
            Op::Scroll {
                point: point(o, target.take(), p)?,
                dx,
                dy,
                modifiers: modifiers(o, p)?,
            }
        }
        "key" => Op::Key {
            keys: flow::keys(o, p)?,
            hold: hold()?,
        },
        "set" => Op::Flow(Box::new(flow::assignment(o, p, target.as_ref())?)),
        "paste" => {
            let content = get_text("content")?;
            if content.is_empty() || content.chars().count() > MAX_TYPE_CHARS {
                return Err(format!("{p}.content: expected 1 to {MAX_TYPE_CHARS} characters"));
            }
            let format = match get_text("format")? {
                "text" => PasteFormat::Text,
                "html" => PasteFormat::Html,
                "markdown" => PasteFormat::Markdown,
                _ => return Err(format!("{p}.format: expected text, html or markdown")),
            };
            Op::Paste { content: content.into(), format }
        }
        "type" => {
            let s = get_text("text")?;
            if s.is_empty() {
                return Err(format!("{p}.text: must not be empty"));
            }
            if s.chars().count() > MAX_TYPE_CHARS {
                return Err(format!(
                    "{p}.text: at most {MAX_TYPE_CHARS} characters per type step"
                ));
            }
            if let Some(c) = s
                .chars()
                .find(|c| c.is_control() && !matches!(c, '\n' | '\t'))
            {
                return Err(format!("{p}.text: control character U+{:04X} cannot be typed (only newline and tab can)", c as u32));
            }
            Op::Type(s.into())
        }
        "activate" => Op::Activate,
        "bringhere" => Op::BringHere,
        "press" => Op::Press,
        "perform" => Op::Perform(nonempty(field(o, "action", p)?, &format!("{p}.action"))?.into()),
        "focus" => Op::Focus,
        "setvalue" => Op::SetValue(match field(o, "value", p)? {
            Value::String(s) => ValueArg::Text(s.clone()),
            Value::Number(n) => ValueArg::Number(
                n.as_f64()
                    .ok_or_else(|| format!("{p}.value: expected a finite number"))?,
            ),
            Value::Bool(b) => ValueArg::Bool(*b),
            _ => return Err(format!("{p}.value: expected a string, number or boolean")),
        }),
        "inserttext" => Op::InsertText {
            text: get_text("text")?.into(),
            at: optional(o, "at", |v| match text(v, &format!("{p}.at"))? {
                "end" => Ok(InsertAt::End),
                "selection" => Ok(InsertAt::Selection),
                _ => Err(format!("{p}.at: expected end or selection")),
            })?
            .unwrap_or(InsertAt::End),
        },
        "selecttext" => Op::SelectText {
            selection: text_match(o, p)?,
            place: optional(o, "place", |v| match text(v, &format!("{p}.place"))? {
                "select" => Ok(Place::Select),
                "before" => Ok(Place::Before),
                "after" => Ok(Place::After),
                _ => Err(format!("{p}.place: expected select, before or after")),
            })?
            .unwrap_or(Place::Select),
        },
        "menu" => Op::Menu(
            menu_path(o, "path", p)?.ok_or_else(|| format!("{p}.path: a menu path is required"))?,
        ),
        "read" => Op::Read(optional(o, "as", |v| {
            nonempty(v, &format!("{p}.as")).map(str::to_owned)
        })?),
        "window" => Op::Window {
            filter: window_filter(o, p)?,
            timeout_ms: timeout()?,
        },
        "wait" => {
            if let Some(until) = o.get("until") {
                let timeout_ms = if o.contains_key("timeoutMs") {
                    timeout()?
                } else {
                    optional(o, "ms", |v| ms(v, &format!("{p}.ms"), MAX_WAIT_MS))?
                };
                Op::Until {
                    expect: parse_expect(until, &format!("{p}.until"))?,
                    timeout_ms,
                }
            } else {
                Op::Sleep(ms(field(o, "ms", p)?, &format!("{p}.ms"), MAX_WAIT_MS)?)
            }
        }
        _ => return Err(format!("{p}.op: unknown op {name:?} (expected {OPS})")),
    };
    match op {
        Op::Press
        | Op::Perform(_)
        | Op::Focus
        | Op::SetValue(_)
        | Op::InsertText { .. }
        | Op::SelectText { .. }
        | Op::Read(_) => {
            target = Some(required_target(target, p)?);
        }
        Op::Key { .. } | Op::Type(_) | Op::Paste { .. } | Op::Flow(_) => {}
        _ if target.is_some() => {
            return Err(format!("{p}.target: {name} does not take a target here"))
        }
        _ => {}
    }
    Ok(Step {
        op,
        target,
        delivery,
        menu,
        optional: bool_field(o, "optional", p)?,
        template: None,
    })
}

fn parse_item(v: &Value, index: usize, parser: &mut flow::Parser) -> Result<Item, String> {
    let p = format!("items[{index}]");
    let o = object(v, &p)?;
    let id = match o.get("id") {
        None | Some(Value::Null) => Value::from(index as u64),
        Some(v @ (Value::String(_) | Value::Number(_))) => v.clone(),
        _ => return Err(format!("{p}.id: expected a string or number")),
    };
    let steps = optional(o, "steps", |v| parser.steps(v, &format!("{p}.steps"), 0))?
        .unwrap_or_default();
    let (expect, expect_template) =
        optional(o, "expect", |v| parser.predicate(v, &format!("{p}.expect")))?
            .map_or((None, None), |p| (Some(p.expect), p.template));
    Ok(Item { id, steps, expect, expect_template })
}

pub fn parse_run_args(v: &Value) -> Result<RunArgs, String> {
    parse_run_args_for(v, crate::policy::Policy::server().takeover)
}

pub(crate) fn parse_run_args_for(v: &Value, takeover: crate::policy::Takeover) -> Result<RunArgs, String> {
    let o = object(v, "arguments")?;
    let automatic_delivery = takeover != crate::policy::Takeover::Explicit;
    let get = |key| optional(o, key, |v| nonempty(v, key).map(str::to_owned));
    let window = match (get("window")?, get("app")?, get("display")?) {
        (Some(w), None, None) => WindowRef::Id(w),
        (None, Some(a), None) => WindowRef::App(a),
        (None, None, Some(d)) => WindowRef::Display(d),
        _ => return Err("window/app/display: give exactly one of window (e.g. w1), app, or display (a display id or active)".into()),
    };
    let vars = optional(o, "vars", |v| flow::variables(v, "vars"))?.unwrap_or_default();
    let mut parser = flow::Parser::new(
        matches!(window, WindowRef::Display(_)), automatic_delivery, vars.keys().cloned().collect(),
    );
    let items = o
        .get("items")
        .and_then(Value::as_array)
        .ok_or("items: required array")?
        .iter()
        .enumerate()
        .map(|(i, v)| parse_item(v, i, &mut parser))
        .collect::<Result<_, _>>()?;
    let settle_ms = optional(o, "settleMs", |v| ms(v, "settleMs", MAX_WAIT_MS))?;
    let stop_on_mismatch = optional(o, "stopOnMismatch", |v| {
        v.as_bool()
            .ok_or("stopOnMismatch: expected a boolean".to_owned())
    })?
    .unwrap_or(false);
    let show_cursor = optional(o, "showCursor", |v| {
        v.as_bool()
            .ok_or("showCursor: expected a boolean".to_owned())
    })?
    .unwrap_or(false);
    let observe = optional(o, "observe", |v| match v {
        Value::Bool(true) => Ok(RunObserve::Full),
        Value::String(mode) if mode == "diff" => Ok(RunObserve::Diff),
        _ => Err("observe: expected true or \"diff\"".to_owned()),
    })?;
    let unordered = optional(o, "unordered", |v| {
        v.as_bool()
            .ok_or_else(|| "unordered: expected a boolean".to_owned())
    })?
    .unwrap_or(false);
    let idle = crate::policy::IdleWait {
        quiet: duration(o, "waitForIdleMs", "arguments", MAX_WAIT_MS)?,
        timeout: Duration::from_millis(
            optional(o, "idleTimeoutMs", |v| ms(v, "idleTimeoutMs", MAX_WAIT_MS))?
                .unwrap_or(30_000),
        ),
    };
    Ok(RunArgs {
        window,
        vars,
        items,
        settle_ms,
        stop_on_mismatch,
        show_cursor,
        observe,
        unordered,
        idle,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_existing_and_extended_target_spellings() {
        let args = parse_run_args(&json!({"window": "w1", "items": [{"steps": [
            {"op": "press", "target": {"role": "button", "name": "7"}},
            {"op": "press", "target": "e12"},
            {"op": "press", "target": {"ref": "e3"}},
            {"op": "press", "ref": "e4"},
            {"op": "press", "role": "AXButton", "name": "8"},
            {"op": "key", "key": "return", "target": {"contains": "Title", "value": "a", "nth": 1}, "background": true}
        ], "expect": {"target": {"role": "statictext", "name": "x"}, "equals": "56"}}]})).unwrap();
        let steps = &args.items[0].steps;
        assert_eq!(steps[1].target, Some(Target::Ref(12)));
        assert_eq!(steps[2].target, Some(Target::Ref(3)));
        assert_eq!(steps[3].target, Some(Target::Ref(4)));
        assert!(
            matches!(&steps[5].target, Some(Target::Query { contains: Some(c), value: Some(v), nth: Some(1), .. }) if c == "Title" && v == "a")
        );
        assert!(
            matches!(&args.items[0].expect, Some(Expect::Element { condition: Condition::Equals(s), .. }) if s == "56")
        );
        assert!(!args.uses_takeover());
    }

    #[test]
    fn errors_name_the_bad_field_and_disambiguate_delivery() {
        for (step, path) in [
            (json!({"op": "jump"}), "op"),
            (json!({"op": "press"}), "target"),
            (json!({"op": "click", "target": "e1"}), "takeover"),
            (json!({"op": "activate", "background": true}), "background"),
            (
                json!({"op": "type", "text": "x", "background": "true"}),
                "background",
            ),
            (
                json!({"op": "focus", "target": "e1", "takeover": true}),
                "takeover",
            ),
            (
                json!({"op": "key", "key": "hyper+a", "takeover": true}),
                "key",
            ),
            (
                json!({"op": "click", "target": "e1", "holdMs": 5, "count": 2, "takeover": true}),
                "holdMs",
            ),
            (
                json!({"op": "drag", "path": [{"x": 1, "y": 2}, {"x": 3, "frame": "f2"}], "takeover": true}),
                "path[1].y",
            ),
            (
                json!({"op": "scroll", "at": {"x": 1, "y": 2}, "dx": 0, "takeover": true}),
                "dx",
            ),
            (
                json!({"op": "selectText", "target": "e1", "start": 4, "end": 3}),
                "end",
            ),
            (
                json!({"op": "wait", "until": {"target": "e1", "state": "glowing"}}),
                "until.state",
            ),
            (
                json!({"op": "wait", "until": {"target": "e1", "pattern": "("}}),
                "until.pattern",
            ),
            (json!({"op": "wait", "ms": 999999}), "ms"),
            (
                json!({"op": "press", "target": {"ref": "e1", "name": "x"}}),
                "target.ref",
            ),
            (
                json!({"op": "type", "text": "a\u{1b}b", "takeover": true}),
                "text",
            ),
        ] {
            let err =
                parse_run_args(&json!({"window": "w1", "items": [{"steps": [step]}]})).unwrap_err();
            assert!(err.contains(&format!("items[0].steps[0].{path}")), "{err}");
            if step["op"] == "click" && step.get("holdMs").is_none() {
                assert!(
                    err.contains("\"background\": true") && err.contains("\"takeover\": true"),
                    "{err}"
                );
            }
        }
    }

    #[test]
    fn delivery_is_rejected_before_running_and_typed_text_has_the_original_limit() {
        let parse = |s| parse_run_args(&json!({"window": "w1", "items": [{"steps": [s]}]}));
        for step in [
            json!({"op": "click", "target": "e1"}),
            json!({"op": "key", "key": "return", "takeover": false}),
            json!({"op": "type", "text": "x", "takeover": null}),
        ] {
            assert!(parse(step)
                .unwrap_err()
                .contains("\"background\": true, \"takeover\": true"));
        }
        for invalid in [
            json!({"window": "w1", "app": "Editor", "items": []}),
            json!({"window": "w1", "display": "active", "items": []}),
            json!({"items": []}),
            json!({"app": " ", "items": []}),
            json!({"app": 5, "items": []}),
        ] {
            assert!(parse_run_args(&invalid).is_err(), "{invalid}");
        }
        let text = "猫".repeat(MAX_TYPE_CHARS);
        assert!(parse(json!({"op": "type", "text": text, "background": true})).is_ok());
        assert!(
            parse(json!({"op": "type", "text": text + "a", "background": true}))
                .unwrap_err()
                .contains("at most")
        );
        assert!(parse(json!({"op": "type", "text": "猫\tb\n", "takeover": true})).is_ok());
        assert!(parse(json!({"op": "type", "text": "", "takeover": true})).is_err());
    }

    #[test]
    fn display_only_allows_screen_steps_until_a_window_can_be_selected() {
        let invalid = json!({"display": "active", "items": [{"steps": [{"op": "move", "target": "e1", "takeover": true}]}]});
        assert!(parse_run_args(&invalid)
            .unwrap_err()
            .contains("items[0].steps[0]"));
        let valid = json!({"display": "active", "items": [{"steps": [
            {"op": "wait", "until": {"window": {"app": "Editor"}, "state": "exists"}},
            {"op": "move", "at": {"x": 0, "y": 2}, "takeover": true},
            {"op": "window", "app": "Editor"},
            {"op": "press", "target": "e1"}
        ]}]});
        assert!(parse_run_args(&valid).is_ok());
    }
}
