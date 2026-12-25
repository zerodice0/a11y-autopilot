//! Routes a Linux MCP server's private windows without exposing the host seat.

mod process;
mod rpc;

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::backend::Backend;
use crate::cancel::CancelToken;
use crate::engine::{Engine, ToolError};
use crate::tools::{self, ToolOutput};

pub use process::{guard_session, supervise};
pub(crate) use rpc::Desktop;

pub const GUARDIAN: &str = "private-desktop-guardian";
pub const SUPERVISOR: &str = "private-desktop-supervisor";
pub const WORKER: &str = "private-desktop-worker";

#[doc(hidden)]
pub fn enter_worker(generation: u64) {
    crate::engine::handles::enter_private(generation);
}

pub(crate) use crate::engine::handles::is_private as in_worker;

fn failure(code: &'static str, message: impl Into<String>) -> Value {
    ToolOutput::error(&ToolError::new(code, message)).to_json()
}

fn id(s: &str) -> Option<(u64, &str)> {
    let s = s.trim().strip_prefix('p')?;
    let end = s.bytes().position(|b| !b.is_ascii_digit())?;
    let (session, inner) = s.split_at(end);
    inner_id(inner)?;
    Some((session.parse().ok()?, inner))
}

fn inner_id(s: &str) -> Option<&str> {
    let (kind, digits) = s.as_bytes().split_first()?;
    (matches!(kind, b'w' | b'e' | b'f')
        && !digits.is_empty()
        && digits.iter().all(u8::is_ascii_digit))
    .then_some(s)
}

fn cancelled() -> Value {
    failure("cancelled", "the request was cancelled")
}

fn remote(
    desktop: &Desktop,
    generation: u64,
    name: &str,
    args: &Value,
    cancel: &CancelToken,
) -> Value {
    let mut args = args.clone();
    if name == "desktop_clipboard" {
        let selector = args.as_object_mut().unwrap().remove("private");
        if selector.is_some_and(|v| !v.is_null() && !v.is_boolean()) {
            return failure("invalid_arguments", "private: expected a boolean");
        }
    }
    if name == "desktop_run" {
        // A private seat can take over its own virtual pointer. Preserve the
        // guarded input path and its banner, which is visible only on that seat.
        if let Some(items) = args.get_mut("items").and_then(Value::as_array_mut) {
            for item in items {
                take_over_steps(item.get_mut("steps"));
            }
        }
    }
    desktop.call(generation, name, args, cancel)
}

/// Sends background steps through takeover, inside flow bodies as well.
fn take_over_steps(steps: Option<&mut Value>) {
    for step in steps.and_then(Value::as_array_mut).into_iter().flatten() {
        if step["background"] == true
            && step
                .get("takeover")
                .is_none_or(|v| v.is_null() || v.is_boolean())
        {
            step["background"] = json!(false);
            step["takeover"] = json!(true);
        }
        for body in ["then", "else", "steps"] {
            take_over_steps(step.get_mut(body));
        }
    }
}

fn windows<B: Backend>(
    desktop: &Desktop,
    engine: &Engine<B>,
    args: &Value,
    cancel: &CancelToken,
) -> Value {
    let (wait, now) = match tools::private_windows_args(args) {
        Ok(parsed) => parsed,
        Err(e) => return ToolOutput::error(&e).to_json(),
    };
    let deadline = Instant::now() + wait;
    loop {
        if cancel.is_cancelled() {
            return cancelled();
        }
        let mut local = tools::call(engine, "desktop_windows", &now, cancel)
            .unwrap()
            .to_json();
        let private = desktop
            .generation()
            .map(|generation| remote(desktop, generation, "desktop_windows", &now, cancel));
        if let Some(mut private) = private {
            if local["isError"] == true {
                return if private["isError"] == true {
                    local
                } else {
                    private
                };
            }
            let data = &mut local["structuredContent"];
            let child = &mut private["structuredContent"];
            if private_error(child) {
                add_warning(
                    data,
                    format!(
                        "Private desktop: {}",
                        child["message"].as_str().unwrap_or("window scan failed")
                    ),
                );
            } else {
                if let Some(rows) = child["windows"].as_array_mut() {
                    data["windows"].as_array_mut().unwrap().append(rows);
                }
                if let Some(hidden) = child["hiddenApps"].as_u64() {
                    data["hiddenApps"] = json!(data["hiddenApps"].as_u64().unwrap_or(0) + hidden);
                }
                if let Some(warnings) = child["warnings"].as_array() {
                    for warning in warnings.iter().filter_map(Value::as_str) {
                        add_warning(data, format!("Private desktop: {warning}"));
                    }
                }
            }
            local["content"][0]["text"] = json!(data.to_string());
        }
        if local["isError"] == true
            || local["structuredContent"]["windows"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
            || Instant::now() >= deadline
        {
            return local;
        }
        std::thread::sleep(
            Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

fn private_error(data: &Value) -> bool {
    data.get("error").is_some()
}

fn add_warning(data: &mut Value, warning: String) {
    if let Some(warnings) = data["warnings"].as_array_mut() {
        warnings.push(json!(warning));
    } else {
        data["warnings"] = json!([warning]);
    }
}

pub(crate) fn route<B: Backend>(
    desktop: &Desktop,
    engine: &Arc<Engine<B>>,
    name: &str,
    args: &Value,
    cancel: &CancelToken,
) -> Option<Value> {
    if in_worker() {
        return None;
    }
    if name == "desktop_open" && args["private"] == true {
        if let Err(e) = tools::validate_private_open(args) {
            return Some(ToolOutput::error(&e).to_json());
        }
        let mut args = args.clone();
        args.as_object_mut().unwrap().remove("private");
        let result = desktop.open(args, cancel);
        if result["structuredContent"]["windows"]
            .as_array()
            .is_some_and(Vec::is_empty)
        {
            return Some(failure("private_window_missing", "no window appeared on the private desktop; the app may need more time or have reused an existing process outside this session"));
        }
        return Some(result);
    }
    if name == "desktop_windows" && desktop.generation().is_some() {
        return Some(windows(desktop, engine, args, cancel));
    }
    if !matches!(
        name,
        "desktop_observe"
            | "desktop_find"
            | "desktop_inspect"
            | "desktop_menu"
            | "desktop_run"
            | "desktop_screenshot"
            | "desktop_record"
            | "desktop_annotate"
            | "desktop_clipboard"
    ) {
        return None;
    }
    if name == "desktop_clipboard" && args["private"] == true {
        if args.get("window").is_some_and(|v| !v.is_null()) {
            return Some(failure(
                "invalid_arguments",
                "give window or private: true, not both",
            ));
        }
        return Some(desktop.generation().map_or_else(
            || {
                failure(
                    "private_session_unavailable",
                    "no private desktop is running; open a private app first",
                )
            },
            |generation| remote(desktop, generation, name, args, cancel),
        ));
    }
    let target = if name == "desktop_inspect" {
        "ref"
    } else {
        "window"
    };
    if let Some((generation, _)) = args[target].as_str().and_then(id) {
        return Some(remote(desktop, generation, name, args, cancel));
    }
    if name != "desktop_clipboard" {
        if let (Some(app), Some(generation)) = (args["app"].as_str(), desktop.generation()) {
            let local = tools::call_session(engine, name, args, cancel).unwrap();
            let error = local.structured.as_ref().and_then(|v| v["error"].as_str());
            // Some tools parse refs and frames before looking for the app. A
            // host validation error still permits fallback if no host app
            // window exists; a host match or ambiguity never does.
            if error == Some("no_window")
                || (error == Some("invalid_arguments")
                    && args["window"].is_null()
                    && args["display"].is_null()
                    && engine
                        .resolve_app_window(app)
                        .is_err_and(|e| e.code == "no_window"))
            {
                return Some(remote(desktop, generation, name, args, cancel));
            }
            return Some(local.to_json());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_steps_inside_flow_bodies_take_over_the_private_seat() {
        let mut steps = json!([{"op": "if", "then": [{"op": "repeat", "steps": [
            {"op": "click", "background": true},
            {"op": "click", "background": true, "takeover": "yes"}
        ]}], "else": [{"op": "key", "background": true}]}]);
        take_over_steps(Some(&mut steps));
        let body = &steps[0]["then"][0]["steps"];
        assert_eq!(body[0]["takeover"], true);
        assert_eq!(body[1]["takeover"], "yes", "invalid arguments must stay invalid");
        assert_eq!(steps[0]["else"][0]["takeover"], true);
    }
}
