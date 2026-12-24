//! Process level tests: the real binary speaking MCP over stdio.
//!
//! The default tests need no desktop session: they only use requests that never
//! reach the accessibility backend. The `#[ignore]` test talks to the real
//! desktop and is run on purpose with `cargo test -- --ignored`.

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_a11y-autopilot");

/// Sends every request, closes stdin and returns the server's replies in order.
fn converse(requests: &[Value]) -> Vec<Value> {
    let lock_dir = std::env::temp_dir().join(format!("dax-stdio-test-{}", std::process::id()));
    let mut child = Command::new(BIN)
        .env("A11Y_AUTOPILOT_LOCK_FILE", lock_dir.join("input.lock"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start the server");
    {
        let stdin = child.stdin.as_mut().expect("stdin");
        for r in requests {
            writeln!(stdin, "{r}").expect("write request");
        }
    }
    drop(child.stdin.take());
    let output = child.wait_with_output().expect("server output");
    assert!(
        output.status.success(),
        "the server exits cleanly at end of input: {:?}",
        output.status
    );
    String::from_utf8(output.stdout)
        .expect("utf-8 output")
        .lines()
        .map(|l| {
            serde_json::from_str(l)
                .unwrap_or_else(|e| panic!("stdout must only carry JSON-RPC, got {l:?}: {e}"))
        })
        .collect()
}

fn reply(replies: &[Value], id: i64) -> &Value {
    replies
        .iter()
        .find(|m| m["id"] == json!(id))
        .unwrap_or_else(|| panic!("no reply with id {id} in {replies:?}"))
}

#[test]
fn the_binary_speaks_mcp_over_stdio() {
    let replies = converse(&[
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "desktop_observe", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "desktop_run",
               "arguments": {"window": "w1", "items": [{"steps": [{"op": "press"}]}]}}}),
        json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "no_such_tool", "arguments": {}}}),
    ]);

    let init = &reply(&replies, 1)["result"];
    assert_eq!(init["protocolVersion"], "2025-06-18");
    assert_eq!(init["serverInfo"]["name"], "a11y-autopilot");
    assert!(init["capabilities"]["tools"].is_object());

    assert_eq!(reply(&replies, 2)["result"], json!({}));

    let tools = reply(&replies, 3)["result"]["tools"]
        .as_array()
        .expect("tools");
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "desktop_info",
            "desktop_windows",
            "desktop_observe",
            "desktop_find",
            "desktop_inspect",
            "desktop_menu",
            "desktop_run",
            "desktop_screenshot",
            "desktop_record",
            "desktop_annotate",
            "desktop_apps",
            "desktop_open",
            "desktop_clipboard",
            "browser_tabs",
            "browser_observe",
            "browser_run"
        ]
    );

    // Invalid arguments are tool errors the model can read and correct.
    let missing = &reply(&replies, 4)["result"];
    assert_eq!(missing["isError"], true);
    assert_eq!(missing["structuredContent"]["error"], "invalid_arguments");
    let bad_plan = &reply(&replies, 5)["result"];
    assert_eq!(bad_plan["isError"], true);
    assert!(bad_plan["structuredContent"]["message"]
        .as_str()
        .unwrap()
        .contains("target is required"));

    assert_eq!(reply(&replies, 6)["error"]["code"], -32602);
}

/// A screenshot that cannot be taken answers with a readable tool error, never
/// with an image part and never through the desktop portal.
#[test]
fn screenshot_errors_are_tool_errors_without_an_image() {
    let call = |id: i64, arguments: Value| {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
               "params": {"name": "desktop_screenshot", "arguments": arguments}})
    };
    let replies = converse(&[
        call(1, json!({})),
        call(2, json!({"window": "nope"})),
        call(3, json!({"window": "w1"})),
    ]);
    for (id, code) in [
        (1, "invalid_arguments"),
        (2, "invalid_window"),
        (3, "unknown_window"),
    ] {
        let result = &reply(&replies, id)["result"];
        assert_eq!(result["isError"], true, "{result}");
        assert_eq!(result["structuredContent"]["error"], code, "{result}");
        let content = result["content"].as_array().expect("content");
        assert_eq!(content.len(), 1, "{result}");
        assert_eq!(content[0]["type"], "text", "{result}");
        let text: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, result["structuredContent"], "{result}");
    }
}

#[test]
fn version_and_help_do_not_start_the_server() {
    let version = Command::new(BIN)
        .arg("--version")
        .output()
        .expect("run --version");
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).starts_with("a11y-autopilot "));

    let help = Command::new(BIN)
        .arg("--help")
        .output()
        .expect("run --help");
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("MCP server"));

    let unknown = Command::new(BIN)
        .arg("--nope")
        .output()
        .expect("run --nope");
    assert_eq!(unknown.status.code(), Some(2));
}

/// Needs a desktop session with accessibility access (run with `--ignored`).
#[test]
#[ignore = "needs a desktop session"]
fn live_window_listing_reaches_the_real_backend() {
    let replies = converse(&[
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "desktop_windows", "arguments": {}}}),
    ]);
    let result = &reply(&replies, 2)["result"];
    assert_eq!(result["isError"], false, "{result}");
    assert!(
        result["structuredContent"]["windows"].is_array(),
        "{result}"
    );
}
