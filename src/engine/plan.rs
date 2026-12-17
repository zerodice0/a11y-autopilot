//! Plan model for `desktop_run` and its JSON parser.
//!
//! The parser is hand written so that every mistake in a plan produces an
//! error message that names the offending path (`items[2].steps[0].op`), which
//! lets the calling model correct the plan on its own.

use regex::Regex;
use serde_json::{Map, Value};

use super::refs::parse_ref;
use crate::backend::ValueArg;
use crate::keys::KeyCombo;

/// Upper bound for a single `wait`, to keep the input lock from being held forever.
pub const MAX_WAIT_MS: u64 = 60_000;

/// Upper bound for the text of a single `type` step, to keep the user's keyboard
/// from being taken over for minutes.
pub const MAX_TYPE_CHARS: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Ref(u32),
    Query {
        role: Option<String>,
        name: Option<String>,
    },
}

impl Target {
    pub fn describe(&self) -> String {
        match self {
            Target::Ref(n) => format!("e{n}"),
            Target::Query { role, name } => match (role, name) {
                (Some(r), Some(n)) => format!("{r} {n:?}"),
                (Some(r), None) => r.clone(),
                (None, Some(n)) => format!("{n:?}"),
                (None, None) => "<empty target>".to_string(),
            },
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
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_lowercase().as_str() {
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

    pub fn name(self) -> &'static str {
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
    /// The element's value must equal this text exactly.
    Equals(String),
    /// The element's value must match this regular expression (unanchored).
    Pattern(Regex),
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
            Condition::State(s) => s.name().to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Op {
    Press,
    Perform(String),
    SetValue(ValueArg),
    InsertText(String),
    Focus,
    Sleep(u64),
    Until {
        expect: Expect,
        timeout_ms: Option<u64>,
    },
    /// Takeover: left click in the middle of the target's frame.
    Click,
    /// Takeover: press a key combination.
    Key(KeyCombo),
    /// Takeover: type text with keyboard events.
    Type(String),
}

impl Op {
    /// Whether the step sends real pointer or keyboard events (takeover).
    pub fn needs_takeover(&self) -> bool {
        matches!(self, Op::Click | Op::Key(_) | Op::Type(_))
    }
}

#[derive(Debug, Clone)]
pub struct Step {
    pub op: Op,
    /// `None` for `wait` steps.
    pub target: Option<Target>,
}

impl Step {
    pub fn op_name(&self) -> &'static str {
        match self.op {
            Op::Press => "press",
            Op::Perform(_) => "perform",
            Op::SetValue(_) => "setValue",
            Op::InsertText(_) => "insertText",
            Op::Focus => "focus",
            Op::Sleep(_) | Op::Until { .. } => "wait",
            Op::Click => "click",
            Op::Key(_) => "key",
            Op::Type(_) => "type",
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

/// How `desktop_run` names its window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowRef {
    /// A window id returned by `desktop_windows`.
    Id(String),
    /// An app name, bundle id or process name; must match exactly one window.
    App(String),
}

#[derive(Debug, Clone)]
pub struct RunArgs {
    pub window: WindowRef,
    pub items: Vec<Item>,
    pub settle_ms: Option<u64>,
    pub stop_on_mismatch: bool,
}

impl RunArgs {
    /// Whether any step sends real pointer or keyboard events.
    pub fn uses_takeover(&self) -> bool {
        self.items
            .iter()
            .any(|item| item.steps.iter().any(|s| s.op.needs_takeover()))
    }
}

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
    let role = o.get("role");
    let name = o.get("name");
    if reference.is_some() && (role.is_some() || name.is_some()) {
        return Err(format!("{path}: use either ref or role/name, not both"));
    }
    if let Some(r) = reference {
        let s = r
            .as_str()
            .ok_or_else(|| format!("{path}.ref: expected a string like \"e12\""))?;
        let n =
            parse_ref(s).ok_or_else(|| format!("{path}.ref: '{s}' is not a reference like e12"))?;
        return Ok(Some(Target::Ref(n)));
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
/// object with `ref` or `role`/`name`), or the same fields directly on `obj`.
fn parse_target(obj: &Map<String, Value>, path: &str) -> Result<Option<Target>, String> {
    match obj.get("target") {
        None | Some(Value::Null) => parse_target_fields(obj, path),
        Some(Value::String(s)) => parse_ref(s).map(|n| Some(Target::Ref(n))).ok_or_else(|| {
            format!(
                "{path}.target: '{s}' is not a reference like e12; use {{role, name}} for a query"
            )
        }),
        Some(Value::Object(o)) => parse_target_fields(o, &format!("{path}.target")),
        Some(_) => Err(format!("{path}.target: expected a ref string or an object")),
    }
}

fn require_target(obj: &Map<String, Value>, path: &str) -> Result<Target, String> {
    parse_target(obj, path)?
        .ok_or_else(|| format!("{path}: a target is required (target: {{ref}} or {{role, name}})"))
}

fn scalar_text(v: &Value, path: &str) -> Result<String, String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        _ => Err(format!("{path}: expected a string, number or boolean")),
    }
}

pub fn parse_expect(v: &Value, path: &str) -> Result<Expect, String> {
    let obj = v
        .as_object()
        .ok_or_else(|| format!("{path}: expected an object"))?;
    let target = require_target(obj, path)?;
    let equals = obj.get("equals").or_else(|| obj.get("value"));
    let pattern = obj.get("pattern");
    let state = obj.get("state");
    let given = [equals.is_some(), pattern.is_some(), state.is_some()]
        .iter()
        .filter(|b| **b)
        .count();
    if given != 1 {
        return Err(format!(
            "{path}: give exactly one of equals (or value), pattern, state"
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
    } else {
        let s = state
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{path}.state: expected a string"))?;
        Condition::State(StateCheck::parse(s).ok_or_else(|| {
            format!("{path}.state: '{s}' is not one of checked, unchecked, selected, unselected, enabled, disabled, focused, unfocused")
        })?)
    };
    Ok(Expect { target, cond })
}

/// The step may send real pointer and keyboard events only when it says so.
fn require_takeover(obj: &Map<String, Value>, path: &str, op: &str) -> Result<(), String> {
    match obj.get("takeover") {
        Some(Value::Bool(true)) => Ok(()),
        None | Some(Value::Null) | Some(Value::Bool(false)) => Err(format!(
            "{path}.takeover: {op} sends real mouse/keyboard events and takes over the user's pointer and keyboard; set \"takeover\": true to allow it (use press, setValue, insertText or focus when accessibility can do the job)"
        )),
        Some(_) => Err(format!("{path}.takeover: expected a boolean")),
    }
}

/// Steps that work through accessibility have no use for `takeover: true`.
fn reject_takeover(obj: &Map<String, Value>, path: &str, op: &str) -> Result<(), String> {
    match obj.get("takeover") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(()),
        Some(Value::Bool(true)) => Err(format!(
            "{path}.takeover: only click, key and type take over the pointer and keyboard; {op} works through accessibility"
        )),
        Some(_) => Err(format!("{path}.takeover: expected a boolean")),
    }
}

/// `key` and `type` go to whatever has the keyboard focus; a target would only
/// suggest that they act on it.
fn reject_target(obj: &Map<String, Value>, path: &str, op: &str) -> Result<(), String> {
    let has_target = parse_target(obj, path)?.is_some();
    if has_target {
        return Err(format!(
            "{path}: {op} goes to whatever has the keyboard focus and takes no target; use a focus or click step on the element first"
        ));
    }
    Ok(())
}

fn parse_step(v: &Value, path: &str) -> Result<Step, String> {
    let obj = v
        .as_object()
        .ok_or_else(|| format!("{path}: expected an object"))?;
    let op = obj.get("op").and_then(Value::as_str).ok_or_else(|| {
        format!(
            "{path}.op: required (press, perform, setValue, insertText, focus, wait, click, key, type)"
        )
    })?;
    let op_lower = op.to_lowercase();
    if !matches!(op_lower.as_str(), "click" | "key" | "type") {
        reject_takeover(obj, path, op)?;
    }
    match op_lower.as_str() {
        "click" => {
            require_takeover(obj, path, "click")?;
            Ok(Step {
                op: Op::Click,
                target: Some(require_target(obj, path)?),
            })
        }
        "key" => {
            require_takeover(obj, path, "key")?;
            reject_target(obj, path, "key")?;
            let text = obj
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{path}.key: required string such as \"return\" or \"cmd+shift+g\""))?;
            let combo =
                KeyCombo::parse(text).map_err(|e| format!("{path}.key: {e}"))?;
            Ok(Step {
                op: Op::Key(combo),
                target: None,
            })
        }
        "type" => {
            require_takeover(obj, path, "type")?;
            reject_target(obj, path, "type")?;
            let text = obj
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{path}.text: required string"))?;
            if text.is_empty() {
                return Err(format!("{path}.text: must not be empty"));
            }
            if text.chars().count() > MAX_TYPE_CHARS {
                return Err(format!(
                    "{path}.text: at most {MAX_TYPE_CHARS} characters per type step"
                ));
            }
            if let Some(c) = text
                .chars()
                .find(|c| c.is_control() && !matches!(c, '\n' | '\t'))
            {
                return Err(format!(
                    "{path}.text: control character U+{:04X} cannot be typed (only newline and tab can)",
                    c as u32
                ));
            }
            Ok(Step {
                op: Op::Type(text.to_string()),
                target: None,
            })
        }
        "press" => Ok(Step {
            op: Op::Press,
            target: Some(require_target(obj, path)?),
        }),
        "focus" => Ok(Step {
            op: Op::Focus,
            target: Some(require_target(obj, path)?),
        }),
        "perform" => {
            let action = obj
                .get("action")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{path}.action: required string (e.g. \"showmenu\")"))?;
            Ok(Step {
                op: Op::Perform(action.to_string()),
                target: Some(require_target(obj, path)?),
            })
        }
        "setvalue" => {
            let value = match obj.get("value") {
                Some(Value::String(s)) => ValueArg::Text(s.clone()),
                Some(Value::Number(n)) => ValueArg::Number(n.as_f64().unwrap_or(0.0)),
                Some(Value::Bool(b)) => ValueArg::Bool(*b),
                _ => return Err(format!("{path}.value: required string, number or boolean")),
            };
            Ok(Step {
                op: Op::SetValue(value),
                target: Some(require_target(obj, path)?),
            })
        }
        "inserttext" => {
            let text = obj
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{path}.text: required string"))?;
            Ok(Step {
                op: Op::InsertText(text.to_string()),
                target: Some(require_target(obj, path)?),
            })
        }
        "wait" => {
            if let Some(until) = obj.get("until") {
                let expect = parse_expect(until, &format!("{path}.until"))?;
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
        other => Err(format!(
            "{path}.op: unknown op '{other}' (expected press, perform, setValue, insertText, focus, wait, click, key, type)"
        )),
    }
}

fn parse_item(v: &Value, index: usize) -> Result<Item, String> {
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
            .map(|(i, s)| parse_step(s, &format!("{path}.steps[{i}]")))
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err(format!("{path}.steps: expected an array")),
    };
    let expect = match obj.get("expect") {
        None | Some(Value::Null) => None,
        Some(e) => Some(parse_expect(e, &format!("{path}.expect"))?),
    };
    Ok(Item { id, steps, expect })
}

pub fn parse_run_args(v: &Value) -> Result<RunArgs, String> {
    let obj = v.as_object().ok_or("arguments must be an object")?;
    let optional_str = |key: &str| -> Result<Option<String>, String> {
        match obj.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.clone())),
            Some(Value::String(_)) => Err(format!("{key}: must not be empty")),
            Some(_) => Err(format!("{key}: expected a string")),
        }
    };
    let window = match (optional_str("window")?, optional_str("app")?) {
        (Some(w), None) => WindowRef::Id(w),
        (None, Some(a)) => WindowRef::App(a),
        (Some(_), Some(_)) => {
            return Err("give either window (an id from desktop_windows) or app, not both".into())
        }
        (None, None) => {
            return Err(
                "window or app: exactly one is required (a window id from desktop_windows, e.g. \"w1\", or an app name)"
                    .into(),
            )
        }
    };
    let items = obj
        .get("items")
        .and_then(Value::as_array)
        .ok_or("items: required array")?
        .iter()
        .enumerate()
        .map(|(i, it)| parse_item(it, i))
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
        window,
        items,
        settle_ms,
        stop_on_mismatch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_all_target_spellings() {
        let args = parse_run_args(&json!({
            "window": "w1",
            "items": [{
                "id": "a",
                "steps": [
                    {"op": "press", "target": {"role": "button", "name": "7"}},
                    {"op": "press", "target": "e12"},
                    {"op": "press", "target": {"ref": "e3"}},
                    {"op": "press", "ref": "e4"},
                    {"op": "press", "role": "AXButton", "name": "8"},
                ],
                "expect": {"target": {"role": "statictext", "name": "x"}, "equals": "56"}
            }]
        }))
        .unwrap();
        let steps = &args.items[0].steps;
        assert_eq!(
            steps[0].target,
            Some(Target::Query {
                role: Some("button".into()),
                name: Some("7".into())
            })
        );
        assert_eq!(steps[1].target, Some(Target::Ref(12)));
        assert_eq!(steps[2].target, Some(Target::Ref(3)));
        assert_eq!(steps[3].target, Some(Target::Ref(4)));
        assert!(matches!(steps[4].target, Some(Target::Query { .. })));
        assert!(
            matches!(&args.items[0].expect.as_ref().unwrap().cond, Condition::Equals(s) if s == "56")
        );
    }

    #[test]
    fn window_is_named_by_exactly_one_of_id_or_app() {
        let by_id = parse_run_args(&json!({"window": "w1", "items": []})).unwrap();
        assert_eq!(by_id.window, WindowRef::Id("w1".into()));
        let by_app = parse_run_args(&json!({"app": "Calculator", "items": []})).unwrap();
        assert_eq!(by_app.window, WindowRef::App("Calculator".into()));
        for bad in [
            json!({"window": "w1", "app": "Calculator", "items": []}),
            json!({"items": []}),
            json!({"app": "", "items": []}),
            json!({"app": 3, "items": []}),
        ] {
            assert!(parse_run_args(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn errors_name_the_offending_path() {
        let e = parse_run_args(
            &json!({"window": "w1", "items": [{"steps": [{"op": "jump", "target": "e1"}]}]}),
        )
        .unwrap_err();
        assert!(e.contains("items[0].steps[0].op"), "{e}");
        let e = parse_run_args(&json!({"window": "w1", "items": [{"steps": [{"op": "press"}]}]}))
            .unwrap_err();
        assert!(e.contains("target is required"), "{e}");
        let e = parse_run_args(&json!({"window": "w1", "items": [{"expect": {"target": "e1"}}]}))
            .unwrap_err();
        assert!(e.contains("exactly one"), "{e}");
        let e = parse_run_args(
            &json!({"window": "w1", "items": [{"expect": {"target": "e1", "state": "glowing"}}]}),
        )
        .unwrap_err();
        assert!(e.contains("glowing"), "{e}");
        let e = parse_run_args(
            &json!({"window": "w1", "items": [{"expect": {"target": "e1", "pattern": "("}}]}),
        )
        .unwrap_err();
        assert!(e.contains("regular expression"), "{e}");
    }

    #[test]
    fn wait_forms_and_limits() {
        let args = parse_run_args(&json!({"window": "w1", "items": [{"steps": [
            {"op": "wait", "ms": 50},
            {"op": "wait", "until": {"target": "e1", "state": "checked"}, "timeoutMs": 200},
        ]}]}))
        .unwrap();
        assert!(matches!(args.items[0].steps[0].op, Op::Sleep(50)));
        assert!(matches!(
            args.items[0].steps[1].op,
            Op::Until {
                timeout_ms: Some(200),
                ..
            }
        ));
        assert!(parse_run_args(
            &json!({"window": "w1", "items": [{"steps": [{"op": "wait", "ms": 999999}]}]})
        )
        .is_err());
        assert!(
            parse_run_args(&json!({"window": "w1", "items": [{"steps": [{"op": "wait"}]}]}))
                .is_err()
        );
    }

    #[test]
    fn item_id_defaults_to_its_index() {
        let args = parse_run_args(&json!({"window": "w1", "items": [{}, {"id": 7}]})).unwrap();
        assert_eq!(args.items[0].id, json!(0));
        assert_eq!(args.items[1].id, json!(7));
    }

    #[test]
    fn ref_and_query_cannot_be_mixed() {
        let e = parse_run_args(&json!({"window": "w1", "items": [{"steps": [
            {"op": "press", "target": {"ref": "e1", "name": "x"}}
        ]}]}))
        .unwrap_err();
        assert!(e.contains("either ref or role/name"), "{e}");
    }

    fn one_step(step: Value) -> Result<RunArgs, String> {
        parse_run_args(&json!({"window": "w1", "items": [{"steps": [step]}]}))
    }

    #[test]
    fn synthetic_steps_are_refused_without_takeover_true() {
        for step in [
            json!({"op": "click", "target": {"role": "button", "name": "OK"}}),
            json!({"op": "key", "key": "return"}),
            json!({"op": "type", "text": "hi"}),
        ] {
            for takeover in [None, Some(json!(false)), Some(Value::Null)] {
                let mut step = step.clone();
                if let Some(t) = takeover {
                    step["takeover"] = t;
                }
                let e = one_step(step.clone()).unwrap_err();
                assert!(e.contains("items[0].steps[0].takeover"), "{step}: {e}");
                assert!(e.contains("\"takeover\": true"), "{e}");
            }
            let mut step = step;
            step["takeover"] = json!("true");
            let e = one_step(step).unwrap_err();
            assert!(e.contains("expected a boolean"), "{e}");
        }
    }

    #[test]
    fn synthetic_steps_parse_with_takeover_true() {
        let args = parse_run_args(&json!({"window": "w1", "items": [{"steps": [
            {"op": "click", "target": {"role": "button", "name": "OK"}, "takeover": true},
            {"op": "click", "ref": "e7", "takeover": true},
            {"op": "key", "key": "cmd+shift+g", "takeover": true},
            {"op": "type", "text": "한글 abc\n", "takeover": true},
        ]}]}))
        .unwrap();
        let steps = &args.items[0].steps;
        assert!(matches!(steps[0].op, Op::Click));
        assert_eq!(
            steps[0].target,
            Some(Target::Query {
                role: Some("button".into()),
                name: Some("OK".into())
            })
        );
        assert_eq!(steps[1].target, Some(Target::Ref(7)));
        assert!(matches!(&steps[2].op, Op::Key(c) if c.to_string() == "cmd+shift+g"));
        assert!(steps[2].target.is_none());
        assert!(matches!(&steps[3].op, Op::Type(t) if t == "한글 abc\n"));
        assert_eq!(
            steps.iter().map(Step::op_name).collect::<Vec<_>>(),
            ["click", "click", "key", "type"]
        );
        assert!(args.uses_takeover());
    }

    #[test]
    fn takeover_is_only_for_synthetic_steps() {
        for step in [
            json!({"op": "press", "target": "e1", "takeover": true}),
            json!({"op": "wait", "ms": 5, "takeover": true}),
            json!({"op": "focus", "target": "e1", "takeover": true}),
        ] {
            let e = one_step(step.clone()).unwrap_err();
            assert!(e.contains("only click, key and type"), "{step}: {e}");
        }
        // false is the same as absent.
        let args = one_step(json!({"op": "press", "target": "e1", "takeover": false})).unwrap();
        assert!(!args.uses_takeover());
        let args = parse_run_args(&json!({"window": "w1", "items": [{"steps": [
            {"op": "press", "target": "e1"}, {"op": "wait", "ms": 1}]}]}))
        .unwrap();
        assert!(!args.uses_takeover());
    }

    #[test]
    fn key_and_type_take_no_target_and_need_their_text() {
        for step in [
            json!({"op": "key", "key": "return", "target": "e1", "takeover": true}),
            json!({"op": "type", "text": "x", "role": "textfield", "takeover": true}),
        ] {
            let e = one_step(step.clone()).unwrap_err();
            assert!(e.contains("takes no target"), "{step}: {e}");
        }
        let e = one_step(json!({"op": "key", "takeover": true})).unwrap_err();
        assert!(e.contains("items[0].steps[0].key"), "{e}");
        let e = one_step(json!({"op": "key", "key": "hyper+a", "takeover": true})).unwrap_err();
        assert!(
            e.contains("items[0].steps[0].key") && e.contains("not a modifier"),
            "{e}"
        );
        let e = one_step(json!({"op": "type", "takeover": true})).unwrap_err();
        assert!(e.contains("items[0].steps[0].text"), "{e}");
        let e = one_step(json!({"op": "click", "takeover": true})).unwrap_err();
        assert!(e.contains("target is required"), "{e}");
    }

    #[test]
    fn typed_text_is_bounded_and_printable() {
        let e = one_step(json!({"op": "type", "text": "", "takeover": true})).unwrap_err();
        assert!(e.contains("must not be empty"), "{e}");
        let long = "a".repeat(MAX_TYPE_CHARS + 1);
        let e = one_step(json!({"op": "type", "text": long, "takeover": true})).unwrap_err();
        assert!(e.contains("at most"), "{e}");
        let exact = "a".repeat(MAX_TYPE_CHARS);
        assert!(one_step(json!({"op": "type", "text": exact, "takeover": true})).is_ok());
        let e = one_step(json!({"op": "type", "text": "a\u{1b}b", "takeover": true})).unwrap_err();
        assert!(e.contains("U+001B"), "{e}");
        assert!(one_step(json!({"op": "type", "text": "a\tb\nc", "takeover": true})).is_ok());
    }
}
