use super::*;
use crate::backend::takeover::GestureKey;

#[derive(Debug, Clone)]
pub enum GestureStep {
    Down(Point, Button),
    Move(GestureMove, Duration),
    Key(GestureKey, bool),
    Button(Button, bool),
    Scroll(Point, f64, f64, Option<f64>),
    Wait(Duration),
    Screenshot(Option<String>),
    Up,
}

#[derive(Debug, Clone)]
pub enum GestureMove {
    Absolute(Point),
    Relative(f64, f64),
}

pub fn parse_gesture_steps(value: &Value, path: &str) -> Result<Vec<GestureStep>, String> {
    let steps = value
        .as_array()
        .filter(|steps| steps.len() <= 128)
        .ok_or_else(|| format!("{path}: expected an array of at most 128 gesture steps"))?;
    steps
        .iter()
        .enumerate()
        .map(|(i, v)| parse(v, &format!("{path}[{i}]")))
        .collect()
}

fn parse(value: &Value, path: &str) -> Result<GestureStep, String> {
    use GestureStep::*;
    let o = object(value, path)?;
    let op = text(field(o, "op", path)?, &format!("{path}.op"))?;
    let fields: &[&str] = match op {
        "down" => &["at", "target", "button"],
        "move" => &["at", "target", "dx", "dy", "durationMs"],
        "keyDown" | "keyUp" => &["key"],
        "buttonDown" | "buttonUp" => &["button"],
        "scroll" => &["at", "target", "dx", "dy", "pages"],
        "wait" => &["ms"],
        "screenshot" => &["as"],
        "up" => &[],
        _ => return Err(format!("{path}.op: unknown gesture op {op:?}")),
    };
    if let Some(key) = o.keys().find(|key| *key != "op" && !fields.contains(&key.as_str())) {
        return Err(format!("{path}.{key}: not allowed on gesture {op}"));
    }
    let at = || point(o, parse_target(o, path)?, path);
    let number = |name| optional(o, name, |v| finite(v, &format!("{path}.{name}")));
    let required_number = |name| finite(field(o, name, path)?, &format!("{path}.{name}"));
    Ok(match op {
        "down" => Down(at()?, button(o, path)?),
        "move" => {
            let position = if o.contains_key("dx") || o.contains_key("dy") {
                if o.contains_key("at") || o.contains_key("target") {
                    return Err(format!("{path}: use at, target, or dx and dy"));
                }
                GestureMove::Relative(required_number("dx")?, required_number("dy")?)
            } else {
                GestureMove::Absolute(at()?)
            };
            Move(position, duration(o, "durationMs", path, MAX_WAIT_MS)?)
        }
        "keyDown" | "keyUp" => Key(
            GestureKey::parse(text(field(o, "key", path)?, &format!("{path}.key"))?)
                .map_err(|err| format!("{path}.key: {err}"))?,
            op == "keyDown",
        ),
        "buttonDown" | "buttonUp" => {
            field(o, "button", path)?;
            Button(button(o, path)?, op == "buttonDown")
        }
        "scroll" => {
            let dx = number("dx")?;
            let dy = number("dy")?;
            let pages = number("pages")?;
            if pages.is_some() && (dx.is_some() || dy.is_some())
                || pages.unwrap_or_default() == 0.0 && dx.unwrap_or_default() == 0.0 && dy.unwrap_or_default() == 0.0
            {
                return Err(format!("{path}: give nonzero dx/dy or pages"));
            }
            Scroll(at()?, dx.unwrap_or_default(), dy.unwrap_or_default(), pages)
        }
        "wait" => Wait(Duration::from_millis(ms(field(o, "ms", path)?, &format!("{path}.ms"), MAX_WAIT_MS)?)),
        "screenshot" => Screenshot(optional(o, "as", |v| nonempty(v, &format!("{path}.as")).map(str::to_owned))?),
        "up" => Up,
        _ => unreachable!(),
    })
}
