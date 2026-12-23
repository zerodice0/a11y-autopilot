//! MCP tool definitions and their dispatch to the engine.

use serde_json::{json, Value};

use crate::backend::Backend;
use crate::cancel::CancelToken;
use crate::engine::plan::{parse_run_args, MAX_WAIT_MS};
use crate::engine::{Engine, ToolError};

pub enum Content {
    Text(String),
    /// Raw image bytes. They are Base64 encoded only when the reply is written,
    /// straight into the output buffer, so a large screenshot is never held a
    /// second time as a Base64 string.
    Image {
        data: Vec<u8>,
        mime: &'static str,
    },
}

/// Result of a tool call, before it is shaped into an MCP `CallToolResult`.
pub struct ToolOutput {
    pub content: Vec<Content>,
    pub structured: Option<Value>,
    pub is_error: bool,
}

impl ToolOutput {
    fn json(value: Value, is_error: bool) -> Self {
        Self {
            content: vec![Content::Text(value.to_string())],
            structured: Some(value),
            is_error,
        }
    }

    fn text(text: String) -> Self {
        Self {
            content: vec![Content::Text(text)],
            structured: None,
            is_error: false,
        }
    }

    pub fn error(e: &ToolError) -> Self {
        Self::json(e.to_json(), true)
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::error(&ToolError::new("invalid_arguments", message))
    }

    /// A size to start the reply buffer with, so that writing it rarely has to grow.
    pub fn size_hint(&self) -> usize {
        let text: usize = self
            .content
            .iter()
            .map(|c| match c {
                Content::Text(t) => t.len() + 32,
                Content::Image { data, mime } => data.len().div_ceil(3) * 4 + mime.len() + 48,
            })
            .sum();
        let structured = match (&self.structured, self.content.first()) {
            // `json` repeats the structured value as the first text.
            (Some(_), Some(Content::Text(t))) => t.len(),
            _ => 0,
        };
        text + structured + 64
    }

    /// Appends the same JSON as [`ToolOutput::to_json`] to `out`, without
    /// building a `Value` tree or copying the image bytes.
    pub fn write_json(&self, out: &mut Vec<u8>) {
        fn string(out: &mut Vec<u8>, s: &str) {
            serde_json::to_writer(out, s).expect("writing a string to a Vec cannot fail");
        }
        out.extend_from_slice(br#"{"content":["#);
        for (i, c) in self.content.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            match c {
                Content::Text(t) => {
                    out.extend_from_slice(br#"{"text":"#);
                    string(out, t);
                    out.extend_from_slice(br#","type":"text"}"#);
                }
                Content::Image { data, mime } => {
                    out.extend_from_slice(br#"{"data":""#);
                    base64_encode_into(data, out);
                    out.extend_from_slice(br#"","mimeType":"#);
                    string(out, mime);
                    out.extend_from_slice(br#","type":"image"}"#);
                }
            }
        }
        out.extend_from_slice(br#"],"isError":"#);
        out.extend_from_slice(if self.is_error { b"true" } else { b"false" });
        if let Some(s) = &self.structured {
            out.extend_from_slice(br#","structuredContent":"#);
            serde_json::to_writer(&mut *out, s).expect("writing a Value to a Vec cannot fail");
        }
        out.push(b'}');
    }

    /// The MCP `CallToolResult` object.
    pub fn to_json(&self) -> Value {
        let content: Vec<Value> = self
            .content
            .iter()
            .map(|c| match c {
                Content::Text(t) => json!({ "type": "text", "text": t }),
                Content::Image { data, mime } => {
                    json!({ "type": "image", "data": base64_encode(data), "mimeType": mime })
                }
            })
            .collect();
        let mut v = json!({ "content": content, "isError": self.is_error });
        if let Some(s) = &self.structured {
            v["structuredContent"] = s.clone();
        }
        v
    }
}

fn target_schema() -> Value {
    json!({
        "type": "object",
        "description": "Element to act on: {ref: \"e12\"} (a reference from desktop_observe) or {role, name} (exact name; a query that matches several elements is an error).",
        "properties": {
            "ref": { "type": "string", "description": "Reference such as e12." },
            "role": { "type": "string", "description": "Normalized role such as button, checkbox, textfield, statictext (platform names like AXButton or \"push button\" are accepted)." },
            "name": { "type": "string", "description": "Exact accessible name (title, or description on macOS)." }
        }
    })
}

fn expect_schema() -> Value {
    json!({
        "type": "object",
        "description": "Condition polled until it holds or settleMs passes. Give exactly one of equals, pattern, state.",
        "properties": {
            "target": target_schema(),
            "equals": { "type": ["string", "number", "boolean"], "description": "The element's value must equal this text exactly (alias: value)." },
            "pattern": { "type": "string", "description": "Regular expression the element's value must match (unanchored)." },
            "state": {
                "type": "string",
                "enum": ["checked", "unchecked", "selected", "unselected", "enabled", "disabled", "focused", "unfocused"]
            }
        },
        "required": ["target"]
    })
}

fn step_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "op": {
                "type": "string",
                "enum": ["press", "perform", "setValue", "insertText", "focus", "wait", "click", "key", "type"],
                "description": "press: default action; perform: named action; setValue: set a field, slider or checkbox value; insertText: append text to the end of an editable element; focus; wait: pause (ms) or wait for a condition (until). click, key and type send real mouse and keyboard events and need takeover: true; use them only when no accessibility step works. click: left click in the middle of the target's frame on screen. key: press a key combination (key). type: type text (text) into whatever has the keyboard focus, so focus or click the field first."
            },
            "takeover": { "type": "boolean", "description": "click, key, type: must be true. Allows this step to take over the user's pointer and keyboard (a banner is shown on every screen while the run lasts). Not for the other ops." },
            "key": { "type": "string", "description": "key: the key combination, modifiers and one key joined by +: return, escape, tab, space, backspace, forwarddelete, left/right/up/down, home, end, pageup, pagedown, f1-f20, a letter, a digit or one of ` - = [ ] \\ ; ' , . /, with cmd (command, super, meta), ctrl, alt (option) and shift in front, e.g. cmd+shift+g, ctrl+a. Letter keys are physical keys of the US layout on macOS." },
            "target": target_schema(),
            "action": { "type": "string", "description": "perform: action name, e.g. showmenu, increment (AX prefix optional)." },
            "value": { "type": ["string", "number", "boolean"], "description": "setValue: the new value." },
            "text": { "type": "string", "description": "insertText: the text to append. type: the text to type (any Unicode, newline and tab allowed)." },
            "ms": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS, "description": "wait: pause in milliseconds." },
            "until": expect_schema(),
            "timeoutMs": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS, "description": "wait with until: longest wait (default settleMs)." }
        },
        "required": ["op"]
    })
}

/// The `tools/list` result.
pub fn definitions() -> Value {
    let mut tools = desktop_definitions();
    tools
        .as_array_mut()
        .expect("an array")
        .extend(crate::browser::tools::definitions());
    tools
}

/// The definitions of the desktop tools.
fn desktop_definitions() -> Value {
    json!([
        {
            "name": "desktop_windows",
            "title": "List windows",
            "description": "List top-level windows of running apps as {id, app, appId, title, pid}. Use an id as `window` in the other tools. `app` selects apps by name, bundle id or process name (case-insensitive; an exact match wins, otherwise a substring match). Password managers and system security prompts are never listed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "app": { "type": "string", "description": "App name (e.g. \"Calculator\", \"계산기\"), bundle id (com.apple.calculator) or process name." }
                }
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        },
        {
            "name": "desktop_observe",
            "title": "Observe a window",
            "description": "Return a window's accessibility tree as text, one node per line: `- role \"name\" [ref=eN]: \"value\" (checked) (selected) (disabled) (focused) actions=press,...`. A ref stays the same while the element keeps its role and name. diff=true returns only lines added (+), removed (-) or changed (~) since the previous observe of this window. The tree is cut at 800 nodes and says so. Values of password fields are never returned.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window": { "type": "string", "description": "Window id from desktop_windows (e.g. w1)." },
                    "maxDepth": { "type": "integer", "minimum": 0, "description": "Deepest level to list (the window is level 0)." },
                    "diff": { "type": "boolean", "description": "Only report changes since the previous observe of this window." }
                },
                "required": ["window"]
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        },
        {
            "name": "desktop_run",
            "title": "Run a plan",
            "description": "Run a whole plan inside the server, without a model round trip per step. Name the window with `app` (an app name; no desktop_windows call needed, but it fails if the app has more than one window, then use `window`) or with `window` (an id from desktop_windows). `items` is a list of {id, steps, expect}. Steps run in order; an item's `expect` is polled until it holds or settleMs passes. Before every action the target's role and name are compared with what was read: a mismatch fails the item as stale_ref and nothing is sent; disabled elements are not pressed. Returns {window, done, total, failures:[{id, step, op, reason, expected, actual, detail}], ms}; only items that did not pass are listed. `stopped` appears when the run was halted: cancelled, user_intervened or user_abort (macOS: the user typed/clicked in the target app, or pressed Esc twice), input_busy (another process held the input lock for 5 s). Failure reasons: stale_ref, not_found, ambiguous, unknown_ref, wrong_window, disabled, secure_field, action_unsupported, expect_mismatch, wait_timeout, app_busy, backend_error. Steps click, key and type (each needs \"takeover\": true) send real mouse and keyboard events. Use them only when no accessibility step can do it: a press on an element without a press action fails as action_unsupported and nothing is sent. A run with such steps takes over the user's pointer and keyboard: a banner is shown on every screen, the target app is brought to the front, and when the run ends the app that was in front and the pointer position are put back. The user's own key press or click in the target app, or Esc twice, stops the run. Nothing is sent, and the step fails, when banner_failed (the banner cannot be shown), activation_failed (the app cannot be brought to the front, or its window does not become the key window), focus_lost (another app is in front), secure_input (macOS secure input is on, so Esc Esc could not stop the run), secure_field (a password field has the keyboard focus), obstructed (macOS: a password manager or system prompt is where the click would land), offscreen (the element has no frame on any screen) or input_failed. A plan with such steps is refused before anything runs (takeover_unavailable) where synthetic input cannot work: macOS and Linux X11 only, not Wayland. A click goes to the screen position, so another app's window over it receives it (on macOS the run warns).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window": { "type": "string", "description": "Window id from desktop_windows (e.g. w1). Give exactly one of window and app." },
                    "app": { "type": "string", "description": "App name, bundle id or process name (case-insensitive; an exact match wins over a partial one, same as desktop_windows). Runs in that app's window without calling desktop_windows first. Fails when the app has no window or more than one; the error lists the candidates, then call again with window. Give exactly one of window and app." },
                    "items": {
                        "type": "array",
                        "description": "Independent units of work; each reports pass or fail on its own.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": ["string", "integer"], "description": "Echoed in failures (default: the item's index)." },
                                "steps": { "type": "array", "items": step_schema() },
                                "expect": expect_schema()
                            }
                        }
                    },
                    "settleMs": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS, "description": "How long an expect may take to become true (default 1000)." },
                    "stopOnMismatch": { "type": "boolean", "description": "Stop at the first item that fails instead of continuing (default false)." }
                },
                "required": ["items"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": true }
        },
        {
            "name": "desktop_screenshot",
            "title": "Screenshot a window",
            "description": "PNG screenshot of a window. macOS captures that window alone, also when it is in the background. Linux uses the xdg-desktop-portal Screenshot API (non-interactive); it returns the whole screen on Wayland and reports why when the portal refuses.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window": { "type": "string", "description": "Window id from desktop_windows." }
                },
                "required": ["window"]
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        }
    ])
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len().div_ceil(3) * 4);
    base64_encode_into(bytes, &mut out);
    // The alphabet and the padding are ASCII.
    String::from_utf8(out).expect("Base64 is ASCII")
}

/// Appends the standard Base64 encoding (with padding) of `bytes` to `out`.
pub fn base64_encode_into(bytes: &[u8], out: &mut Vec<u8>) {
    out.reserve(bytes.len().div_ceil(3) * 4);
    let sextet = |n: u32, shift: u32| BASE64[(n >> shift) as usize & 63];
    let mut chunks = bytes.chunks_exact(3);
    for c in &mut chunks {
        let n = (u32::from(c[0]) << 16) | (u32::from(c[1]) << 8) | u32::from(c[2]);
        out.extend_from_slice(&[sextet(n, 18), sextet(n, 12), sextet(n, 6), sextet(n, 0)]);
    }
    match *chunks.remainder() {
        [a] => {
            let n = u32::from(a) << 16;
            out.extend_from_slice(&[sextet(n, 18), sextet(n, 12), b'=', b'=']);
        }
        [a, b] => {
            let n = (u32::from(a) << 16) | (u32::from(b) << 8);
            out.extend_from_slice(&[sextet(n, 18), sextet(n, 12), sextet(n, 6), b'=']);
        }
        _ => {}
    }
}

fn string_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, ToolOutput> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ToolOutput::invalid(format!("{key}: required string")))
}

/// Executes a tool. Returns `None` for an unknown tool name.
pub fn call<B: Backend>(
    engine: &Engine<B>,
    name: &str,
    args: &Value,
    cancel: &CancelToken,
) -> Option<ToolOutput> {
    Some(match name {
        "desktop_windows" => match args.get("app") {
            None | Some(Value::Null) => windows(engine, None),
            Some(Value::String(app)) => windows(engine, Some(app)),
            Some(_) => ToolOutput::invalid("app: expected a string"),
        },
        "desktop_observe" => observe(engine, args),
        "desktop_run" => run(engine, args, cancel),
        "desktop_screenshot" => screenshot(engine, args),
        "browser_tabs" | "browser_observe" | "browser_run" => {
            return crate::browser::tools::call(name, args, cancel)
        }
        _ => return None,
    })
}

fn windows<B: Backend>(engine: &Engine<B>, app: Option<&str>) -> ToolOutput {
    match engine.windows(app) {
        Ok(report) => ToolOutput::json(report.to_json(), false),
        Err(e) => ToolOutput::error(&e),
    }
}

fn observe<B: Backend>(engine: &Engine<B>, args: &Value) -> ToolOutput {
    let window = match string_arg(args, "window") {
        Ok(w) => w,
        Err(e) => return e,
    };
    let max_depth = match args.get("maxDepth") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_u64() {
            Some(n) => Some(n as usize),
            None => return ToolOutput::invalid("maxDepth: expected a non-negative integer"),
        },
    };
    let diff = match args.get("diff") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return ToolOutput::invalid("diff: expected a boolean"),
    };
    match engine.observe(window, max_depth, diff) {
        Ok(text) => ToolOutput::text(text),
        Err(e) => ToolOutput::error(&e),
    }
}

fn run<B: Backend>(engine: &Engine<B>, args: &Value, cancel: &CancelToken) -> ToolOutput {
    let plan = match parse_run_args(args) {
        Ok(p) => p,
        Err(message) => return ToolOutput::invalid(message),
    };
    match engine.run(&plan, cancel) {
        // A halted run did not do what was asked: flag it as an error result.
        Ok(report) => ToolOutput::json(report.to_json(), report.stopped.is_some()),
        Err(e) => ToolOutput::error(&e),
    }
}

fn screenshot<B: Backend>(engine: &Engine<B>, args: &Value) -> ToolOutput {
    let window = match string_arg(args, "window") {
        Ok(w) => w,
        Err(e) => return e,
    };
    match engine.screenshot(window) {
        Ok(shot) => {
            let mut content = vec![Content::Image {
                data: shot.png,
                mime: "image/png",
            }];
            if let Some(note) = shot.note {
                content.push(Content::Text(note));
            }
            ToolOutput {
                content,
                structured: None,
                is_error: false,
            }
        }
        Err(e) => ToolOutput::error(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_standard_alphabet_and_padding() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(&[0xff, 0xfe, 0xfd, 0xfc]), "//79/A==");
    }

    #[test]
    fn base64_appends_to_existing_output() {
        let mut out = b"x".to_vec();
        base64_encode_into(b"foobar", &mut out);
        base64_encode_into(b"f", &mut out);
        assert_eq!(out, b"xZm9vYmFyZg==");
    }

    #[test]
    fn the_written_reply_is_the_same_json_as_the_value_tree() {
        // Every length modulo 3, bytes that need all sextets, and text that needs escaping.
        for len in [0usize, 1, 2, 3, 4, 5, 300] {
            let png: Vec<u8> = (0..len).map(|i| (i * 37 + 250) as u8).collect();
            let outputs = [
                ToolOutput {
                    content: vec![
                        Content::Image {
                            data: png.clone(),
                            mime: "image/png",
                        },
                        Content::Text("note \"quoted\"\n\u{1}".to_string()),
                    ],
                    structured: None,
                    is_error: false,
                },
                ToolOutput::json(json!({"error": "stale", "message": "a\tb \u{e9}"}), true),
                ToolOutput::text("tree\nline".to_string()),
            ];
            for output in outputs {
                let mut written = Vec::with_capacity(output.size_hint());
                output.write_json(&mut written);
                assert!(!written.contains(&b'\n'), "one reply stays on one line");
                let parsed: Value = serde_json::from_slice(&written).unwrap();
                assert_eq!(parsed, output.to_json());
            }
        }
    }

    #[test]
    fn a_screenshot_reply_carries_the_png_as_one_base64_string() {
        let png = vec![0x89, b'P', b'N', b'G', 0, 255, 254];
        let output = ToolOutput {
            content: vec![Content::Image {
                data: png.clone(),
                mime: "image/png",
            }],
            structured: None,
            is_error: false,
        };
        let mut written = Vec::new();
        output.write_json(&mut written);
        let parsed: Value = serde_json::from_slice(&written).unwrap();
        assert_eq!(parsed["content"][0]["type"], "image");
        assert_eq!(parsed["content"][0]["mimeType"], "image/png");
        assert_eq!(parsed["content"][0]["data"], base64_encode(&png));
        assert_eq!(parsed["isError"], false);
        assert!(parsed.get("structuredContent").is_none());
    }

    #[test]
    fn the_desktop_and_browser_tools_are_defined_with_object_schemas() {
        let defs = definitions();
        let names: Vec<&str> = defs
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "desktop_windows",
                "desktop_observe",
                "desktop_run",
                "desktop_screenshot",
                "browser_tabs",
                "browser_observe",
                "browser_run"
            ]
        );
        for d in defs.as_array().unwrap() {
            assert_eq!(d["inputSchema"]["type"], "object");
            assert!(d["description"].as_str().unwrap().len() > 40);
        }
    }
}
