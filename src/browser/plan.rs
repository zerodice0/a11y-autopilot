//! Plan model for `browser_run` and its JSON parser.
//!
//! The shape follows `desktop_run`: items with steps and an `expect`. As there,
//! the parser is hand written so that every mistake in a plan produces an error
//! message that names the offending path (`items[2].steps[0].op`).

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{Map, Value};

use crate::engine::plan::{interpolate, validate_vars};

use super::ax::parse_ref;

/// Upper bound for a single `wait`.
pub const MAX_WAIT_MS: u64 = 60_000;

/// How `browser_run` and `browser_observe` name their tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabRef {
    /// A tab id from `browser_tabs`.
    Id(i64),
    /// Part of the title or the URL; must match exactly one tab.
    Text(String),
}

/// Where `browser_run` works.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunTab {
    Open(TabRef),
    /// A new tab for this URL, which is taken as it is, without `${name}`.
    New(String),
    Reuse(TabRef, String),
}

fn parse_run_tab(args: &Value) -> Result<RunTab, String> {
    let given = |key: &str| args.get(key).filter(|v| !v.is_null());
    match given("url") {
        None => parse_tab(args).map(RunTab::Open).map_err(|m| match given("tab") {
            None => format!("{m}, or url to open a page in a new tab"),
            Some(_) => m,
        }),
        // The tab a saved plan runs in is found by its page, without the query of the URL.
        Some(_) if given("saveAs").is_some() => Err(
            "saveAs: not allowed together with url; open the page first, then save a run in its tab".to_string(),
        ),
        Some(Value::String(url)) => {
            let url = url.trim().to_string();
            match given("tab") {
                Some(_) => parse_tab(args).map(|tab| RunTab::Reuse(tab, url)),
                None => Ok(RunTab::New(url)),
            }
        }
        Some(_) => Err("url: expected a string".to_string()),
    }
}

/// Reads the `tab` argument: an integer, or a string that is a tab id or text
/// to look for in titles and URLs.
pub fn parse_tab(args: &Value) -> Result<TabRef, String> {
    match args.get("tab") {
        Some(Value::Number(n)) => n
            .as_i64()
            .map(TabRef::Id)
            .ok_or_else(|| "tab: expected an integer tab id or a string".to_string()),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(TabRef::Text(s.clone())),
        Some(Value::String(_)) => Err("tab: must not be empty".to_string()),
        Some(_) => Err("tab: expected an integer tab id or a string".to_string()),
        None => Err(
            "tab: required (a tab id from browser_tabs, or part of the tab's title or URL)"
                .to_string(),
        ),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Ref(u32),
    Query {
        role: Option<String>,
        name: Option<String>,
    },
    /// A CSS selector; must match exactly one element.
    Selector(String),
}

impl Target {
    pub fn describe(&self) -> String {
        match self {
            Target::Ref(n) => super::ax::format_ref(*n),
            Target::Query { role, name } => match (role, name) {
                (Some(r), Some(n)) => format!("{r} {n:?}"),
                (Some(r), None) => r.clone(),
                (None, Some(n)) => format!("{n:?}"),
                (None, None) => "<empty target>".to_string(),
            },
            Target::Selector(s) => format!("selector {s:?}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateCheck {
    Checked,
    Unchecked,
    Mixed,
    Selected,
    Unselected,
    Pressed,
    Unpressed,
    Expanded,
    Collapsed,
    Enabled,
    Disabled,
    Focused,
    Unfocused,
    /// The element is on the page.
    Exists,
    /// No element matches any more.
    Gone,
}

const STATE_NAMES: &str = "checked, unchecked, mixed, selected, unselected, pressed, unpressed, expanded, collapsed, enabled, disabled, focused, unfocused, exists, gone";

impl StateCheck {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_lowercase().as_str() {
            "checked" => Self::Checked,
            "unchecked" => Self::Unchecked,
            "mixed" => Self::Mixed,
            "selected" => Self::Selected,
            "unselected" => Self::Unselected,
            "pressed" => Self::Pressed,
            "unpressed" => Self::Unpressed,
            "expanded" => Self::Expanded,
            "collapsed" => Self::Collapsed,
            "enabled" => Self::Enabled,
            "disabled" => Self::Disabled,
            "focused" => Self::Focused,
            "unfocused" => Self::Unfocused,
            "exists" => Self::Exists,
            "gone" => Self::Gone,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Checked => "checked",
            Self::Unchecked => "unchecked",
            Self::Mixed => "mixed",
            Self::Selected => "selected",
            Self::Unselected => "unselected",
            Self::Pressed => "pressed",
            Self::Unpressed => "unpressed",
            Self::Expanded => "expanded",
            Self::Collapsed => "collapsed",
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
            Self::Focused => "focused",
            Self::Unfocused => "unfocused",
            Self::Exists => "exists",
            Self::Gone => "gone",
        }
    }
}

#[derive(Debug, Clone)]
pub enum Condition {
    /// The element's text must equal this exactly.
    Equals(String),
    /// The element's text must match this regular expression (unanchored).
    Pattern(Regex),
    /// The element's text must contain this.
    Contains(String),
    State(StateCheck),
}

#[derive(Debug, Clone)]
pub struct Expect {
    pub target: Target,
    pub cond: Condition,
}

impl Expect {
    /// Text for the `expected` field of a failure.
    pub fn describe_expected(&self) -> String {
        match &self.cond {
            Condition::Equals(s) => s.clone(),
            Condition::Pattern(re) => format!("/{}/", re.as_str()),
            Condition::Contains(s) => format!("contains {s:?}"),
            Condition::State(s) => s.name().to_string(),
        }
    }
}

/// How `select` picks its option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectBy {
    /// The option's value, or failing that its visible label.
    Value(String),
    /// The option's visible label.
    Label(String),
    /// Position in the list, from 0.
    Index(u32),
}

#[derive(Debug, Clone)]
pub enum Op {
    /// Bring the tab to the front.
    Activate,
    Click,
    Fill(String),
    Type(String),
    Key(String),
    Select(SelectBy),
    SetFiles(Vec<PathBuf>),
    Sleep(u64),
    Until {
        expect: Expect,
        timeout_ms: Option<u64>,
    },
}

#[derive(Debug, Clone)]
pub struct Step {
    pub op: Op,
    /// `None` for `wait` and `activate`, and for `type` and `key` that go to
    /// whatever has the focus.
    pub target: Option<Target>,
}

impl Step {
    pub fn op_name(&self) -> &'static str {
        match self.op {
            Op::Activate => "activate",
            Op::Click => "click",
            Op::Fill(_) => "fill",
            Op::Type(_) => "type",
            Op::Key(_) => "key",
            Op::Select(_) => "select",
            Op::SetFiles(_) => "setFiles",
            Op::Sleep(_) | Op::Until { .. } => "wait",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Item {
    /// Echoed back in failures. Defaults to the item's index.
    pub id: Value,
    pub steps: Vec<Step>,
    pub expect: Option<Expect>,
}

#[derive(Debug, Clone)]
pub struct RunArgs {
    pub tab: RunTab,
    pub close: bool,
    pub items: Vec<Item>,
    pub settle_ms: Option<u64>,
    pub stop_on_mismatch: bool,
}

const OPS: &str = "activate, click, fill, type, key, select, setFiles, wait";

fn as_ms(v: &Value, path: &str) -> Result<u64, String> {
    let n = v
        .as_u64()
        .or_else(|| {
            v.as_f64()
                .filter(|f| *f >= 0.0 && f.fract() == 0.0)
                .map(|f| f as u64)
        })
        .ok_or_else(|| format!("{path}: expected a non-negative integer number of milliseconds"))?;
    if n > MAX_WAIT_MS {
        return Err(format!("{path}: at most {MAX_WAIT_MS} ms"));
    }
    Ok(n)
}

fn parse_target_fields(o: &Map<String, Value>, path: &str) -> Result<Option<Target>, String> {
    let reference = o.get("ref");
    let selector = o.get("selector");
    let role = o.get("role");
    let name = o.get("name");
    let kinds = [
        reference.is_some(),
        selector.is_some(),
        role.is_some() || name.is_some(),
    ];
    if kinds.iter().filter(|k| **k).count() > 1 {
        return Err(format!(
            "{path}: use one of ref, selector or role/name, not several"
        ));
    }
    if let Some(r) = reference {
        let s = r
            .as_str()
            .ok_or_else(|| format!("{path}.ref: expected a string like \"b12\""))?;
        let n =
            parse_ref(s).ok_or_else(|| format!("{path}.ref: '{s}' is not a reference like b12"))?;
        return Ok(Some(Target::Ref(n)));
    }
    if let Some(s) = selector {
        let s = s
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| format!("{path}.selector: expected a non-empty CSS selector"))?;
        return Ok(Some(Target::Selector(s.to_string())));
    }
    let text = |v: Option<&Value>, key: &str| -> Result<Option<String>, String> {
        match v {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(format!("{path}.{key}: expected a string")),
        }
    };
    let role = text(role, "role")?;
    let name = text(name, "name")?;
    if role.is_none() && name.is_none() {
        return Ok(None);
    }
    Ok(Some(Target::Query { role, name }))
}

/// Reads the target of a step or expectation: `target` (a ref string or an
/// object with `ref`, `selector` or `role`/`name`), or the same fields directly
/// on `obj`.
pub fn parse_target(obj: &Map<String, Value>, path: &str) -> Result<Option<Target>, String> {
    match obj.get("target") {
        None | Some(Value::Null) => parse_target_fields(obj, path),
        Some(Value::String(s)) => parse_ref(s).map(|n| Some(Target::Ref(n))).ok_or_else(|| {
            format!(
                "{path}.target: '{s}' is not a reference like b12; use {{role, name}} or {{selector}} for a query"
            )
        }),
        Some(Value::Object(o)) => parse_target_fields(o, &format!("{path}.target")),
        Some(_) => Err(format!("{path}.target: expected a ref string or an object")),
    }
}

fn require_target(obj: &Map<String, Value>, path: &str) -> Result<Target, String> {
    parse_target(obj, path)?.ok_or_else(|| {
        format!("{path}: a target is required (target: {{ref}}, {{role, name}} or {{selector}})")
    })
}

fn scalar_text(v: &Value, path: &str) -> Result<String, String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        _ => Err(format!("{path}: expected a string, number or boolean")),
    }
}

/// Expands only data fields, not operations, refs or the choice of a tab.
fn materialize<'a>(
    v: &'a Value,
    vars: &Map<String, Value>,
    path: &str,
    fields: &[&str],
) -> Result<Cow<'a, Value>, String> {
    let expand = |v: &Value, key: &str| -> Result<Option<Value>, String> {
        let Some(text) = v.as_str() else { return Ok(None) };
        match interpolate(text, vars, key == "pattern")
            .map_err(|name| format!("{path}.{key}: variable {name:?} has no value here"))?
        {
            Cow::Borrowed(_) => Ok(None),
            Cow::Owned(text) => Ok(Some(Value::String(text))),
        }
    };
    let mut out = Cow::Borrowed(v);
    for &key in fields {
        let Some(field) = v.get(key) else { continue };
        if let Some(text) = expand(field, key)? {
            out.to_mut()[key] = text;
        } else if let Some(files) = field.as_array().filter(|_| key == "files") {
            for (i, file) in files.iter().enumerate() {
                if let Some(text) = expand(file, key)? {
                    out.to_mut()[key][i] = text;
                }
            }
        }
    }
    if let Some(target) = v.get("target") {
        for key in ["name", "selector"] {
            if let Some(field) = target.get(key) {
                if let Some(text) = expand(field, key)? {
                    out.to_mut()["target"][key] = text;
                }
            }
        }
    }
    Ok(out)
}

fn parse_expect(v: &Value, path: &str, vars: &Map<String, Value>) -> Result<Expect, String> {
    let v = materialize(v, vars, path, &["name", "selector", "equals", "value", "contains", "text", "pattern"])?;
    let obj = v
        .as_object()
        .ok_or_else(|| format!("{path}: expected an object"))?;
    let target = require_target(obj, path)?;
    let equals = obj.get("equals").or_else(|| obj.get("value"));
    let pattern = obj.get("pattern");
    let contains = obj.get("contains").or_else(|| obj.get("text"));
    let state = obj.get("state");
    let given = [
        equals.is_some(),
        pattern.is_some(),
        contains.is_some(),
        state.is_some(),
    ]
    .iter()
    .filter(|b| **b)
    .count();
    if given != 1 {
        return Err(format!(
            "{path}: give exactly one of equals (or value), pattern, contains (or text), state"
        ));
    }
    let cond = if let Some(e) = equals {
        Condition::Equals(scalar_text(e, &format!("{path}.equals"))?)
    } else if let Some(p) = pattern {
        let s = p
            .as_str()
            .ok_or_else(|| format!("{path}.pattern: expected a string"))?;
        Condition::Pattern(
            Regex::new(s)
                .map_err(|e| format!("{path}.pattern: invalid regular expression: {e}"))?,
        )
    } else if let Some(c) = contains {
        Condition::Contains(scalar_text(c, &format!("{path}.contains"))?)
    } else {
        let s = state
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{path}.state: expected a string"))?;
        Condition::State(
            StateCheck::parse(s)
                .ok_or_else(|| format!("{path}.state: '{s}' is not one of {STATE_NAMES}"))?,
        )
    };
    Ok(Expect { target, cond })
}

/// Turns `~` or `~/dir/file` into a path below `home`; other paths must be absolute.
pub fn expand_path(path: &str, home: Option<&Path>) -> Result<PathBuf, String> {
    let rest = if path == "~" {
        Some("")
    } else {
        path.strip_prefix("~/")
    };
    if let Some(rest) = rest {
        let home = home
            .ok_or("the path starts with ~ but the home directory is not known (HOME is unset)")?;
        return Ok(if rest.is_empty() {
            home.to_path_buf()
        } else {
            home.join(rest)
        });
    }
    if path.starts_with('~') {
        return Err("only ~ and ~/... are expanded, not another user's home".to_string());
    }
    let p = PathBuf::from(path);
    if p.is_absolute() {
        Ok(p)
    } else {
        Err(
            "a relative path is ambiguous; use an absolute path or one that starts with ~/"
                .to_string(),
        )
    }
}

const MODIFIERS: &[&str] = &[
    "control", "ctrl", "shift", "alt", "option", "meta", "command", "cmd",
];

/// Key names besides single characters, compared without regard to case. The
/// extension knows the same names.
pub const NAMED_KEYS: &[&str] = &[
    "Enter",
    "Tab",
    "Escape",
    "Esc",
    "Backspace",
    "Delete",
    "Del",
    "Space",
    "ArrowUp",
    "ArrowDown",
    "ArrowLeft",
    "ArrowRight",
    "Up",
    "Down",
    "Left",
    "Right",
    "Home",
    "End",
    "PageUp",
    "PageDown",
    "Insert",
    "F1",
    "F2",
    "F3",
    "F4",
    "F5",
    "F6",
    "F7",
    "F8",
    "F9",
    "F10",
    "F11",
    "F12",
];

/// The key names as they are told to callers.
const KEY_HELP: &str = "Enter, Tab, Escape, Backspace, Delete, Space, ArrowUp, ArrowDown, ArrowLeft, ArrowRight, Home, End, PageUp, PageDown, Insert, F1 to F12";

/// Checks a key such as `Enter`, `a` or `Control+Shift+a`.
fn validate_key(spec: &str) -> Result<(), String> {
    let mut rest = spec;
    while let Some((head, tail)) = rest.split_once('+') {
        if !MODIFIERS.contains(&head.to_lowercase().as_str()) {
            break;
        }
        rest = tail;
    }
    if rest.chars().count() == 1 || NAMED_KEYS.iter().any(|k| k.eq_ignore_ascii_case(rest)) {
        return Ok(());
    }
    Err(format!(
        "'{spec}' is not a key: use a single character or one of {KEY_HELP} (with optional Control+, Shift+, Alt+ or Meta+ in front)"
    ))
}

fn parse_step(v: &Value, path: &str, home: Option<&Path>, vars: &Map<String, Value>) -> Result<Step, String> {
    let op = v
        .as_object()
        .ok_or_else(|| format!("{path}: expected an object"))?
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{path}.op: required ({OPS})"))?
        .to_ascii_lowercase();
    let fields: &[&str] = match op.as_str() {
        "click" => &["name", "selector"],
        "fill" => &["name", "selector", "value"],
        "type" => &["name", "selector", "text"],
        "key" => &["name", "selector", "key"],
        "select" => &["name", "selector", "value", "label"],
        "setfiles" => &["name", "selector", "files"],
        _ => &[],
    };
    let v = if fields.is_empty() { Cow::Borrowed(v) } else { materialize(v, vars, path, fields)? };
    let obj = v.as_object().expect("parsed step object");
    match op.as_str() {
        "activate" => Ok(Step {
            op: Op::Activate,
            target: None,
        }),
        "click" => Ok(Step {
            op: Op::Click,
            target: Some(require_target(obj, path)?),
        }),
        "fill" => {
            let value = match obj.get("value") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => return Err(format!("{path}.value: required string or number")),
            };
            Ok(Step {
                op: Op::Fill(value),
                target: Some(require_target(obj, path)?),
            })
        }
        "type" => {
            let text = obj
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{path}.text: required string"))?;
            Ok(Step {
                op: Op::Type(text.to_string()),
                target: parse_target(obj, path)?,
            })
        }
        "key" => {
            let key = obj
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{path}.key: required string (e.g. \"Enter\")"))?;
            validate_key(key).map_err(|e| format!("{path}.key: {e}"))?;
            Ok(Step {
                op: Op::Key(key.to_string()),
                target: parse_target(obj, path)?,
            })
        }
        "select" => {
            let given = [
                obj.get("value").is_some(),
                obj.get("label").is_some(),
                obj.get("index").is_some(),
            ];
            if given.iter().filter(|g| **g).count() != 1 {
                return Err(format!(
                    "{path}: select needs exactly one of value, label, index"
                ));
            }
            let by = if let Some(v) = obj.get("value") {
                SelectBy::Value(scalar_text(v, &format!("{path}.value"))?)
            } else if let Some(l) = obj.get("label") {
                SelectBy::Label(scalar_text(l, &format!("{path}.label"))?)
            } else {
                let n = obj
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| format!("{path}.index: expected a non-negative integer"))?;
                SelectBy::Index(n)
            };
            Ok(Step {
                op: Op::Select(by),
                target: Some(require_target(obj, path)?),
            })
        }
        "setfiles" => {
            let raw: Vec<&str> = match obj.get("files") {
                Some(Value::String(s)) => vec![s.as_str()],
                Some(Value::Array(a)) => a
                    .iter()
                    .enumerate()
                    .map(|(i, f)| {
                        f.as_str()
                            .ok_or_else(|| format!("{path}.files[{i}]: expected a string path"))
                    })
                    .collect::<Result<_, _>>()?,
                _ => {
                    return Err(format!(
                        "{path}.files: required (a path or an array of paths)"
                    ))
                }
            };
            if raw.is_empty() {
                return Err(format!("{path}.files: at least one path"));
            }
            let files = raw
                .iter()
                .enumerate()
                .map(|(i, f)| expand_path(f, home).map_err(|e| format!("{path}.files[{i}]: {e}")))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Step {
                op: Op::SetFiles(files),
                target: Some(require_target(obj, path)?),
            })
        }
        "wait" => {
            if let Some(until) = obj.get("until") {
                let expect = parse_expect(until, &format!("{path}.until"), vars)?;
                let timeout = obj
                    .get("timeoutMs")
                    .or_else(|| obj.get("ms"))
                    .map(|t| as_ms(t, &format!("{path}.timeoutMs")))
                    .transpose()?;
                return Ok(Step {
                    op: Op::Until {
                        expect,
                        timeout_ms: timeout,
                    },
                    target: None,
                });
            }
            let ms = obj
                .get("ms")
                .ok_or_else(|| format!("{path}: wait needs ms (a pause) or until (a condition)"))?;
            Ok(Step {
                op: Op::Sleep(as_ms(ms, &format!("{path}.ms"))?),
                target: None,
            })
        }
        other => Err(format!("{path}.op: unknown op '{other}' (expected {OPS})")),
    }
}

fn parse_item(v: &Value, index: usize, home: Option<&Path>, vars: &Map<String, Value>) -> Result<Item, String> {
    let path = format!("items[{index}]");
    let obj = v
        .as_object()
        .ok_or_else(|| format!("{path}: expected an object"))?;
    let id = match obj.get("id") {
        None | Some(Value::Null) => Value::from(index as u64),
        Some(v @ (Value::String(_) | Value::Number(_))) => v.clone(),
        Some(_) => return Err(format!("{path}.id: expected a string or number")),
    };
    let steps = match obj.get("steps") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a
            .iter()
            .enumerate()
            .map(|(i, s)| parse_step(s, &format!("{path}.steps[{i}]"), home, vars))
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err(format!("{path}.steps: expected an array")),
    };
    let expect = match obj.get("expect") {
        None | Some(Value::Null) => None,
        Some(e) => Some(parse_expect(e, &format!("{path}.expect"), vars)?),
    };
    Ok(Item { id, steps, expect })
}

/// Parses the arguments of `browser_run`. `home` expands `~` in file paths.
pub fn parse_run_args(v: &Value, home: Option<&Path>) -> Result<RunArgs, String> {
    let obj = v.as_object().ok_or("arguments must be an object")?;
    let tab = parse_run_tab(v)?;
    let close = match obj.get("close") {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::Bool(true)) if obj.get("saveAs").is_some_and(|v| !v.is_null()) => {
            return Err("close: not allowed together with saveAs".to_string());
        }
        Some(Value::Bool(true)) => true,
        Some(_) => return Err("close: expected a boolean".to_string()),
    };
    let empty = Map::new();
    let vars = match obj.get("vars") {
        None | Some(Value::Null) => &empty,
        Some(vars) => validate_vars(vars, "vars")?,
    };
    let items = obj
        .get("items")
        .and_then(Value::as_array)
        .ok_or("items: required array")?
        .iter()
        .enumerate()
        .map(|(i, it)| parse_item(it, i, home, vars))
        .collect::<Result<Vec<_>, _>>()?;
    let settle_ms = match obj.get("settleMs") {
        None | Some(Value::Null) => None,
        Some(v) => Some(as_ms(v, "settleMs")?),
    };
    let stop_on_mismatch = match obj.get("stopOnMismatch") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("stopOnMismatch: expected a boolean".to_string()),
    };
    Ok(RunArgs {
        tab,
        close,
        items,
        settle_ms,
        stop_on_mismatch,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse(v: Value) -> Result<RunArgs, String> {
        parse_run_args(&v, Some(Path::new("/home/me")))
    }

    #[test]
    fn the_tab_is_an_id_or_text() {
        assert_eq!(parse_tab(&json!({"tab": 12})), Ok(TabRef::Id(12)));
        assert_eq!(
            parse_tab(&json!({"tab": "내부 웹앱"})),
            Ok(TabRef::Text("내부 웹앱".into()))
        );
        for bad in [
            json!({}),
            json!({"tab": ""}),
            json!({"tab": 1.5}),
            json!({"tab": true}),
        ] {
            assert!(parse_tab(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parses_the_whole_vocabulary() {
        let args = parse(json!({
            "tab": "app",
            "settleMs": 500,
            "stopOnMismatch": true,
            "items": [{
                "id": "demo",
                "steps": [
                    {"op": "activate"},
                    {"op": "setFiles", "target": {"role": "button", "name": "이미지·영상 열기"}, "files": ["~/Downloads/a.mp4"]},
                    {"op": "click", "target": {"role": "button", "name": "제거 결과"}},
                    {"op": "fill", "target": {"role": "spinbutton", "name": "재생 시각(초)"}, "value": 12},
                    {"op": "type", "target": "b3", "text": "hi"},
                    {"op": "type", "text": "no target"},
                    {"op": "key", "key": "Control+Shift+a"},
                    {"op": "select", "target": {"selector": "#res"}, "label": "1080p"},
                    {"op": "click", "ref": "b4"},
                    {"op": "wait", "ms": 50},
                    {"op": "wait", "until": {"target": "b1", "state": "gone"}, "timeoutMs": 200},
                ],
                "expect": {"target": {"role": "spinbutton", "name": "재생 시각(초)"}, "equals": 12}
            }]
        }))
        .unwrap();
        assert_eq!(args.tab, RunTab::Open(TabRef::Text("app".into())));
        assert_eq!(args.settle_ms, Some(500));
        assert!(args.stop_on_mismatch);
        let steps = &args.items[0].steps;
        assert_eq!(steps.len(), 11);
        assert!(matches!(steps[0].op, Op::Activate) && steps[0].target.is_none());
        let Op::SetFiles(files) = &steps[1].op else {
            panic!("setFiles");
        };
        assert_eq!(files, &[PathBuf::from("/home/me/Downloads/a.mp4")]);
        assert!(matches!(&steps[3].op, Op::Fill(v) if v == "12"));
        assert_eq!(steps[4].target, Some(Target::Ref(3)));
        assert_eq!(steps[5].target, None);
        assert!(matches!(&steps[6].op, Op::Key(k) if k == "Control+Shift+a"));
        assert!(matches!(&steps[7].op, Op::Select(SelectBy::Label(l)) if l == "1080p"));
        assert_eq!(steps[7].target, Some(Target::Selector("#res".into())));
        assert_eq!(steps[8].target, Some(Target::Ref(4)));
        assert!(matches!(steps[9].op, Op::Sleep(50)));
        assert!(matches!(
            steps[10].op,
            Op::Until {
                timeout_ms: Some(200),
                ..
            }
        ));
        let expect = args.items[0].expect.as_ref().unwrap();
        assert!(matches!(&expect.cond, Condition::Equals(s) if s == "12"));
    }

    #[test]
    fn errors_name_the_offending_path() {
        let e = parse(json!({"tab": 1, "items": [{"steps": [{"op": "navigate", "url": "x"}]}]}))
            .unwrap_err();
        assert!(
            e.contains("items[0].steps[0].op") && e.contains("navigate"),
            "{e}"
        );
        let e = parse(json!({"tab": 1, "items": [{"steps": [{"op": "click"}]}]})).unwrap_err();
        assert!(e.contains("target is required"), "{e}");
        let e = parse(json!({"tab": 1, "items": [{"steps": [{"op": "fill", "ref": "b1"}]}]}))
            .unwrap_err();
        assert!(e.contains("items[0].steps[0].value"), "{e}");
        let e = parse(json!({"tab": 1, "items": [{"expect": {"target": "b1"}}]})).unwrap_err();
        assert!(e.contains("exactly one"), "{e}");
        let e =
            parse(json!({"tab": 1, "items": [{"expect": {"target": "b1", "state": "glowing"}}]}))
                .unwrap_err();
        assert!(e.contains("glowing") && e.contains("pressed"), "{e}");
        let e = parse(json!({"tab": 1, "items": [{"expect": {"target": "b1", "pattern": "("}}]}))
            .unwrap_err();
        assert!(e.contains("regular expression"), "{e}");
        let e = parse(json!({"items": []})).unwrap_err();
        assert!(e.starts_with("tab: required"), "{e}");
        let e = parse(json!({"tab": 1})).unwrap_err();
        assert!(e.contains("items"), "{e}");
    }

    #[test]
    fn a_target_is_a_ref_a_selector_or_a_role_and_name_but_not_a_mix() {
        for (target, expected) in [
            (json!("b12"), Target::Ref(12)),
            (json!({"ref": "b3"}), Target::Ref(3)),
            (
                json!({"selector": "input[type=file]"}),
                Target::Selector("input[type=file]".into()),
            ),
            (
                json!({"role": "button", "name": "OK"}),
                Target::Query {
                    role: Some("button".into()),
                    name: Some("OK".into()),
                },
            ),
        ] {
            let args =
                parse(json!({"tab": 1, "items": [{"steps": [{"op": "click", "target": target}]}]}))
                    .unwrap();
            assert_eq!(args.items[0].steps[0].target, Some(expected));
        }
        for bad in [
            json!({"ref": "b1", "name": "x"}),
            json!({"selector": "a", "role": "button"}),
            json!({"ref": "e1"}),
            json!({"selector": " "}),
        ] {
            let e =
                parse(json!({"tab": 1, "items": [{"steps": [{"op": "click", "target": bad}]}]}))
                    .unwrap_err();
            assert!(e.contains("items[0].steps[0].target"), "{bad}: {e}");
        }
    }

    #[test]
    fn select_needs_exactly_one_way_to_choose() {
        let ok = parse(json!({"tab": 1, "items": [{"steps": [
            {"op": "select", "ref": "b1", "index": 2}
        ]}]}))
        .unwrap();
        assert!(matches!(
            &ok.items[0].steps[0].op,
            Op::Select(SelectBy::Index(2))
        ));
        for bad in [
            json!({"op": "select", "ref": "b1"}),
            json!({"op": "select", "ref": "b1", "value": "a", "label": "b"}),
        ] {
            assert!(parse(json!({"tab": 1, "items": [{"steps": [bad]}]})).is_err());
        }
    }

    #[test]
    fn file_paths_are_expanded_or_refused() {
        let home = Some(Path::new("/home/me"));
        assert_eq!(
            expand_path("~/a b.mp4", home),
            Ok(PathBuf::from("/home/me/a b.mp4"))
        );
        assert_eq!(expand_path("~", home), Ok(PathBuf::from("/home/me")));
        assert_eq!(expand_path("/tmp/x", home), Ok(PathBuf::from("/tmp/x")));
        assert!(expand_path("x.mp4", home).unwrap_err().contains("relative"));
        assert!(expand_path("~root/x", home)
            .unwrap_err()
            .contains("another user"));
        assert!(expand_path("~/x", None).unwrap_err().contains("HOME"));
        let e = parse(json!({"tab": 1, "items": [{"steps": [
            {"op": "setFiles", "ref": "b1", "files": ["/ok", "rel.txt"]}
        ]}]}))
        .unwrap_err();
        assert!(e.contains("steps[0].files[1]"), "{e}");
        assert!(parse(json!({"tab": 1, "items": [{"steps": [
            {"op": "setFiles", "ref": "b1", "files": []}
        ]}]}))
        .is_err());
    }

    #[test]
    fn keys_are_checked_before_anything_runs() {
        for ok in [
            "Enter",
            "a",
            "Control+a",
            "Shift+Tab",
            "Control++",
            "+",
            "ArrowDown",
            "F5",
            "한",
        ] {
            assert!(validate_key(ok).is_ok(), "{ok}");
        }
        for bad in ["", "Enterr", "Ctrl+", "Control+Enterr", "ab"] {
            assert!(validate_key(bad).is_err(), "{bad}");
        }
        let e = parse(json!({"tab": 1, "items": [{"steps": [{"op": "key", "key": "Return"}]}]}))
            .unwrap_err();
        assert!(
            e.contains("items[0].steps[0].key") && e.contains("Enter"),
            "{e}"
        );
    }

    #[test]
    fn wait_forms_and_limits() {
        assert!(
            parse(json!({"tab": 1, "items": [{"steps": [{"op": "wait", "ms": 999999}]}]})).is_err()
        );
        assert!(parse(json!({"tab": 1, "items": [{"steps": [{"op": "wait"}]}]})).is_err());
        assert!(parse(json!({"tab": 1, "settleMs": 70000, "items": []})).is_err());
    }

    #[test]
    fn item_id_defaults_to_its_index() {
        let args = parse(json!({"tab": 1, "items": [{}, {"id": 7}]})).unwrap();
        assert_eq!(args.items[0].id, json!(0));
        assert_eq!(args.items[1].id, json!(7));
    }

    #[test]
    fn the_conditions_of_an_expectation() {
        let cond = |e: Value| {
            parse_expect(&e, "expect", &Map::new())
                .map(|e| e.describe_expected())
                .unwrap_or_else(|e| e)
        };
        assert_eq!(cond(json!({"target": "b1", "equals": "x"})), "x");
        assert_eq!(cond(json!({"target": "b1", "value": 3})), "3");
        assert_eq!(cond(json!({"target": "b1", "pattern": "^a+$"})), "/^a+$/");
        assert_eq!(
            cond(json!({"target": "b1", "contains": "저장"})),
            "contains \"저장\""
        );
        assert_eq!(cond(json!({"target": "b1", "state": "Pressed"})), "pressed");
        assert!(
            cond(json!({"target": "b1", "equals": "x", "state": "gone"})).contains("exactly one")
        );
    }
}
