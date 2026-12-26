use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::args::{invalid, Args};
use super::{Content, ToolOutput};
use crate::backend::Backend;
use crate::cancel::CancelToken;
use crate::engine::held::{ControlCommand, GestureCommand, Held};
use crate::engine::plan::{parse_gesture_steps, WindowRef};
use crate::engine::{Engine, GestureScreenshot, RunReport, ToolError};
use crate::plans::{self, Draft};

type Result = std::result::Result<ToolOutput, ToolError>;

pub(crate) fn call_session<B: Backend>(
    engine: &Arc<Engine<B>>,
    name: &str,
    value: &Value,
    cancel: &CancelToken,
) -> Option<ToolOutput> {
    let result = match name {
        "desktop_run" => plans::prepare(engine, value).and_then(|(args, draft)| {
            Held::run(engine, args, cancel).map(|report| run_output(report, draft))
        }),
        "desktop_gesture" => gesture(engine, value, cancel),
        "desktop_control" => control(engine, value, cancel),
        _ => return super::desktop::call(engine, name, value, cancel),
    };
    Some(result.unwrap_or_else(|err| ToolOutput::error(&err)))
}

pub(super) fn run_output(mut report: RunReport, draft: Option<Draft>) -> ToolOutput {
    let mut value = report.to_json();
    if let Some(draft) = draft {
        draft.finish(&report, &mut value);
    }
    image_output(value, std::mem::take(&mut report.screenshots), report.stopped.is_some())
}

fn gesture<B: Backend>(engine: &Arc<Engine<B>>, value: &Value, cancel: &CancelToken) -> Result {
    let args = Args::parse(value, "arguments")?;
    let id = || args.nonempty("gesture")?.map(str::to_owned).ok_or_else(|| invalid("gesture: required"));
    let steps = || args.get("steps").map(|steps| parse_gesture_steps(steps, "steps"))
        .transpose().map(Option::unwrap_or_default).map_err(invalid);
    let screenshot = || args.boolean("screenshot").map(Option::unwrap_or_default);
    let command = match args.text("action")? {
        Some("start") => {
            args.only(&["action", "window", "app", "steps", "screenshot", "idleMs", "takeover", "showCursor"])?;
            if args.boolean("takeover")? == Some(false) {
                return Err(invalid("start takes over the desktop; takeover cannot be false"));
            }
            let window = match (args.nonempty("window")?, args.nonempty("app")?) {
                (Some(id), None) => WindowRef::Id(id.to_owned()),
                (None, Some(app)) => WindowRef::App(app.to_owned()),
                _ => return Err(invalid("start needs exactly one of window or app")),
            };
            let (steps, screenshot) = (steps()?, screenshot()?);
            if steps.is_empty() && !screenshot {
                return Err(invalid("start needs steps or screenshot: true"));
            }
            let idle = Duration::from_millis(args.uint("idleMs", 1, 60_000)?.unwrap_or(10_000));
            let show_cursor = args.boolean("showCursor")?.unwrap_or(false);
            GestureCommand::Start { window, steps, screenshot, idle, show_cursor }
        }
        Some("advance") => {
            args.only(&["action", "gesture", "steps", "screenshot"])?;
            let (steps, screenshot) = (steps()?, screenshot()?);
            if steps.is_empty() && !screenshot {
                return Err(invalid("advance needs steps or screenshot: true"));
            }
            GestureCommand::Advance { id: id()?, steps, screenshot }
        }
        Some("finish") => {
            args.only(&["action", "gesture"])?;
            GestureCommand::Finish { id: id()? }
        }
        _ => return Err(invalid("action: expected start, advance or finish")),
    };
    let reply = Held::gesture(engine, command, cancel)?;
    let mut value = json!({"gesture": reply.id, "active": reply.active});
    if !reply.warnings.is_empty() {
        value["warnings"] = json!(reply.warnings);
    }
    Ok(image_output(value, reply.screenshots, false))
}

fn control<B: Backend>(engine: &Arc<Engine<B>>, value: &Value, cancel: &CancelToken) -> Result {
    let args = Args::parse(value, "arguments")?;
    let command = match args.text("action")? {
        Some("acquire") => {
            args.only(&["action", "reason", "durationMs"])?;
            let reason = args.nonempty("reason")?.unwrap_or("Desktop input control").to_owned();
            let duration = Duration::from_millis(args.uint("durationMs", 1, 600_000)?.unwrap_or(60_000));
            ControlCommand::Acquire { reason, duration }
        }
        Some("release") => { args.only(&["action"])?; ControlCommand::Release }
        Some("state") => { args.only(&["action"])?; ControlCommand::State }
        _ => return Err(invalid("action: expected acquire, release or state")),
    };
    Held::control(engine, command, cancel).map(|value| ToolOutput::json(value, false))
}

fn image_output(mut value: Value, shots: Vec<GestureScreenshot>, is_error: bool) -> ToolOutput {
    if shots.is_empty() {
        return ToolOutput::json(value, is_error);
    }
    value["screenshots"] = Value::Array(shots.iter().map(|capture| {
        let shot = &capture.shot;
        let mut info = json!({"frame":shot.frame, "width":shot.width, "height":shot.height, "target":shot.target});
        if let Some(name) = &capture.name { info["as"] = json!(name); }
        if let Some(note) = &shot.note { info["note"] = json!(note); }
        info
    }).collect());
    if let [capture] = shots.as_slice() { value["frame"] = json!(capture.shot.frame); }
    let mut result = ToolOutput::json(value, is_error);
    result.content.extend(shots.into_iter().map(|capture| Content::Image { data: capture.shot.png, mime: "image/png" }));
    result
}
