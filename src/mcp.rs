//! MCP over stdio: newline delimited JSON-RPC 2.0.
//!
//! Requests are read on the calling thread; every `tools/call` runs on its own
//! worker thread so that a `notifications/cancelled` message can reach a run
//! that is still in progress. A cancelled request gets no response, as the
//! protocol asks.

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::backend::Backend;
use crate::cancel::CancelToken;
use crate::engine::Engine;
use crate::tools::{self, ToolOutput};

pub const SERVER_NAME: &str = "a11y-autopilot";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Protocol revisions this server speaks, newest first. The tools surface used
/// here (initialize, ping, tools/list, tools/call, cancellation) is the same in all.
const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// How long end of input lets running tool calls finish on their own before
/// they are cancelled, and how long the cancelled ones get to stop.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
const SHUTDOWN_CANCEL_WAIT: Duration = Duration::from_secs(2);

const INSTRUCTIONS: &str = "Operate desktop apps through accessibility first. Use app only with an app name, not a window title. If you only know the title or the app has multiple windows, use desktop_windows and pass the window id. \
Use desktop_observe for the tree, desktop_find for particular controls, and desktop_run to batch actions and verify their results. \
When a control is not exposed, use desktop_screenshot and pass pixels of its frame to desktop_run. Real pointer and keyboard input always requires an explicit delivery mode. \
When a task will be repeated, pass saveAs to desktop_run with the changing values in vars; next time pass only plan and vars, without observing first. desktop_info lists saved plans. \
Use desktop_record to sample changes over time, or to record system playback if enabled by the server operator. \
Password managers, system security prompts and secure field values are off limits.";

struct Shared<W> {
    out: Mutex<W>,
    inflight: Mutex<HashMap<String, CancelToken>>,
    idle: Condvar,
    #[cfg(target_os = "linux")]
    private: crate::private::Desktop,
}

impl<W: Write> Shared<W> {
    /// Waits until no tool call is running, at most `limit`.
    fn wait_idle(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        let mut inflight = self.inflight.lock().unwrap();
        while !inflight.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            inflight = self.idle.wait_timeout(inflight, deadline - now).unwrap().0;
        }
    }

    fn send(&self, message: &Value) {
        let mut line = message.to_string().into_bytes();
        line.push(b'\n');
        self.send_line(&line);
    }

    /// Writes one complete reply line (with its newline) in one piece, so that
    /// replies from concurrent calls never interleave on stdout.
    fn send_line(&self, line: &[u8]) {
        let mut out = self.out.lock().unwrap();
        if out.write_all(line).and_then(|_| out.flush()).is_err() {
            eprintln!("{SERVER_NAME}: client closed the output stream");
        }
    }

    /// Answers a tool call. The reply is serialized outside the lock straight
    /// into one buffer, so a large image is encoded once and not copied through
    /// intermediate strings and JSON values.
    fn respond_output(&self, id: &Value, output: &ToolOutput) {
        let mut line = Vec::with_capacity(output.size_hint() + 48);
        line.extend_from_slice(br#"{"id":"#);
        serde_json::to_writer(&mut line, id).expect("writing an id to a Vec cannot fail");
        line.extend_from_slice(br#","jsonrpc":"2.0","result":"#);
        output.write_json(&mut line);
        line.extend_from_slice(b"}\n");
        self.send_line(&line);
    }

    fn respond(&self, id: Value, result: Value) {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    fn fail(&self, id: Value, code: i64, message: impl Into<String>) {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } }));
    }
}

fn initialize_result(params: Option<&Value>) -> Value {
    let requested = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let version = SUPPORTED_VERSIONS
        .iter()
        .find(|v| **v == requested)
        .unwrap_or(&SUPPORTED_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": SERVER_NAME, "title": "Desktop accessibility", "version": SERVER_VERSION },
        "instructions": format!("{INSTRUCTIONS} {}", crate::browser::tools::INSTRUCTIONS),
    })
}

/// Serves MCP until `input` ends, then cancels what is still running.
pub fn serve<B, R, W>(engine: Arc<Engine<B>>, input: R, output: W) -> io::Result<()>
where
    B: Backend,
    R: BufRead,
    W: Write + Send + 'static,
{
    let shared = Arc::new(Shared {
        out: Mutex::new(output),
        inflight: Mutex::new(HashMap::new()),
        idle: Condvar::new(),
        #[cfg(target_os = "linux")]
        private: crate::private::Desktop::default(),
    });

    let mut read_error = None;
    for line in input.lines() {
        let line = match line {
            Ok(line) => line,
            Err(err) => {
                read_error = Some(err);
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(&line) {
            Ok(message) => handle(&engine, &shared, message),
            Err(e) => shared.fail(Value::Null, -32700, format!("Parse error: {e}")),
        }
    }

    // End of input: let running calls answer (a piped script still gets its
    // replies), then stop stragglers.
    if read_error.is_none() {
        shared.wait_idle(SHUTDOWN_GRACE);
    }
    for token in shared.inflight.lock().unwrap().values() {
        token.cancel();
    }
    shared.wait_idle(SHUTDOWN_CANCEL_WAIT);
    engine.held.shutdown();
    read_error.map_or(Ok(()), Err)
}

fn handle<B, W>(engine: &Arc<Engine<B>>, shared: &Arc<Shared<W>>, message: Value)
where
    B: Backend,
    W: Write + Send + 'static,
{
    if !message.is_object() {
        shared.fail(
            Value::Null,
            -32600,
            "Invalid Request: expected a JSON object",
        );
        return;
    }
    let method = message.get("method").and_then(Value::as_str);
    let id = message.get("id").cloned().filter(|v| !v.is_null());
    let params = message.get("params");
    match (method, id) {
        (Some("initialize"), Some(id)) => shared.respond(id, initialize_result(params)),
        (Some("ping"), Some(id)) => shared.respond(id, json!({})),
        (Some("tools/list"), Some(id)) => {
            shared.respond(id, json!({ "tools": tools::definitions() }))
        }
        (Some("tools/call"), Some(id)) => spawn_tool_call(engine, shared, id, params),
        (Some("notifications/cancelled"), None) => {
            let target = params
                .and_then(|p| p.get("requestId"))
                .map(Value::to_string);
            if let Some(key) = target {
                if let Some(token) = shared.inflight.lock().unwrap().get(&key) {
                    token.cancel();
                }
            }
        }
        (Some(other), Some(id)) => shared.fail(id, -32601, format!("Method not found: {other}")),
        // Other notifications and responses to requests we never send.
        _ => {}
    }
}

fn spawn_tool_call<B, W>(
    engine: &Arc<Engine<B>>,
    shared: &Arc<Shared<W>>,
    id: Value,
    params: Option<&Value>,
) where
    B: Backend,
    W: Write + Send + 'static,
{
    let Some(name) = params
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        shared.fail(id, -32602, "Invalid params: name is required");
        return;
    };
    let arguments = params
        .and_then(|p| p.get("arguments"))
        .cloned()
        .filter(|a| !a.is_null())
        .unwrap_or_else(|| json!({}));
    let key = id.to_string();
    let token = CancelToken::new();
    shared
        .inflight
        .lock()
        .unwrap()
        .insert(key.clone(), token.clone());

    let engine = Arc::clone(engine);
    let worker_shared = Arc::clone(shared);
    let spawned = thread::Builder::new().name(format!("tool-{name}")).spawn({
        let id = id.clone();
        let key = key.clone();
        move || {
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                #[cfg(target_os = "linux")]
                if let Some(result) = crate::private::route(
                    &worker_shared.private,
                    &engine,
                    &name,
                    &arguments,
                    &token,
                ) {
                    return (None, Some(result));
                }
                (tools::call_session(&engine, &name, &arguments, &token), None)
            }));
            // A cancelled request gets no response. The request stays registered
            // until its response is written, so that end of input waits for it.
            if !token.is_cancelled() {
                match outcome {
                    Ok((_, Some(result))) => worker_shared.respond(id, result),
                    Ok((Some(output), None)) => worker_shared.respond_output(&id, &output),
                    Ok((None, None)) => {
                        worker_shared.fail(id, -32602, format!("Unknown tool: {name}"))
                    }
                    Err(_) => worker_shared.respond_output(
                        &id,
                        &ToolOutput::error(&crate::engine::ToolError::new(
                            "internal_error",
                            format!("{name} panicked; see the server's stderr"),
                        )),
                    ),
                }
            }
            worker_shared.inflight.lock().unwrap().remove(&key);
            worker_shared.idle.notify_all();
        }
    });
    if let Err(e) = spawned {
        shared.inflight.lock().unwrap().remove(&key);
        shared.fail(
            id,
            -32603,
            format!("Internal error: cannot start worker: {e}"),
        );
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, Read};
    use std::sync::mpsc;

    use super::*;
    use crate::backend::fake::FakeBackend;
    use crate::engine::EngineConfig;

    /// Reader fed from a channel, so a test can send requests over time.
    struct ChannelReader {
        rx: mpsc::Receiver<Vec<u8>>,
        buf: Vec<u8>,
        pos: usize,
    }

    impl Read for ChannelReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.pos >= self.buf.len() {
                match self.rx.recv() {
                    Ok(chunk) => {
                        self.buf = chunk;
                        self.pos = 0;
                    }
                    Err(_) => return Ok(0),
                }
            }
            let n = out.len().min(self.buf.len() - self.pos);
            out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[derive(Clone, Default)]
    struct SharedOut(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedOut {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl SharedOut {
        fn messages(&self) -> Vec<Value> {
            String::from_utf8(self.0.lock().unwrap().clone())
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }

        fn wait_for(&self, count: usize) -> Vec<Value> {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let m = self.messages();
                if m.len() >= count || Instant::now() > deadline {
                    return m;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    struct Session {
        tx: mpsc::Sender<Vec<u8>>,
        out: SharedOut,
        server: thread::JoinHandle<io::Result<()>>,
    }

    impl Session {
        fn start(fake: FakeBackend, name: &str) -> Self {
            let cfg = EngineConfig {
                lock_path: std::env::temp_dir()
                    .join(format!("dax-mcp-test-{}-{name}", std::process::id()))
                    .join("input.lock"),
                default_settle: Duration::from_millis(50),
                ..EngineConfig::default()
            };
            let engine = Arc::new(Engine::new(fake, cfg));
            let (tx, rx) = mpsc::channel();
            let out = SharedOut::default();
            let reader = BufReader::new(ChannelReader {
                rx,
                buf: Vec::new(),
                pos: 0,
            });
            let server = {
                let out = out.clone();
                thread::spawn(move || serve(engine, reader, out))
            };
            Session { tx, out, server }
        }

        fn send(&self, v: Value) {
            self.tx.send(format!("{v}\n").into_bytes()).unwrap();
        }

        fn finish(self) -> Vec<Value> {
            drop(self.tx);
            self.server.join().unwrap().unwrap();
            self.out.messages()
        }
    }

    fn fake_with_calculator() -> FakeBackend {
        let fake = FakeBackend::new();
        let win = fake.add_app_window(
            "Calculator",
            Some("com.apple.calculator"),
            "Calculator",
            "Calculator",
        );
        fake.with(|s| {
            s.add_button(win, "plus");
        });
        fake
    }

    fn by_id(messages: &[Value], id: i64) -> Option<&Value> {
        messages.iter().find(|m| m["id"] == json!(id))
    }

    #[test]
    fn handshake_lists_tools_and_answers_ping() {
        let s = Session::start(FakeBackend::new(), "handshake");
        s.send(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}}));
        s.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        s.send(json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}));
        s.send(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}));
        s.send(json!({"jsonrpc": "2.0", "id": 4, "method": "resources/list"}));
        let m = s.finish();
        assert_eq!(
            by_id(&m, 1).unwrap()["result"]["protocolVersion"],
            "2025-06-18"
        );
        assert_eq!(
            by_id(&m, 1).unwrap()["result"]["serverInfo"]["name"],
            SERVER_NAME
        );
        assert_eq!(by_id(&m, 2).unwrap()["result"], json!({}));
        assert_eq!(by_id(&m, 3).unwrap()["result"]["tools"], crate::tools::definitions());
        assert_eq!(by_id(&m, 4).unwrap()["error"]["code"], -32601);
        assert_eq!(m.len(), 4, "the initialized notification gets no reply");
    }

    #[test]
    fn unknown_protocol_versions_fall_back_to_the_newest() {
        let v = initialize_result(Some(&json!({"protocolVersion": "1999-01-01"})));
        assert_eq!(v["protocolVersion"], SUPPORTED_VERSIONS[0]);
    }

    #[test]
    fn tool_calls_return_structured_results_and_errors() {
        let s = Session::start(fake_with_calculator(), "calls");
        s.send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "desktop_windows", "arguments": {}}}));
        let first = s.out.wait_for(1);
        let window_id = first[0]["result"]["structuredContent"]["windows"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        s.send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "desktop_observe", "arguments": {"window": window_id}}}));
        s.send(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "desktop_observe", "arguments": {}}}));
        s.send(json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "nope", "arguments": {}}}));
        s.send(json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "desktop_run", "arguments": {"window": window_id, "items": [{"steps": [{"op": "jump"}]}]}}}));
        s.send(json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "desktop_screenshot", "arguments": {"window": window_id}}}));
        let m = s.finish();

        let windows = by_id(&m, 1).unwrap();
        assert_eq!(windows["result"]["isError"], false);
        assert_eq!(
            windows["result"]["structuredContent"]["windows"][0]["app"],
            "Calculator"
        );
        let text: Value =
            serde_json::from_str(windows["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(text["windows"][0]["appId"], "com.apple.calculator");

        let tree = by_id(&m, 2).unwrap()["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(tree.contains("- button \"plus\""), "{tree}");

        let missing = by_id(&m, 3).unwrap();
        assert_eq!(missing["result"]["isError"], true);
        assert_eq!(
            missing["result"]["structuredContent"]["error"],
            "invalid_arguments"
        );

        assert_eq!(by_id(&m, 4).unwrap()["error"]["code"], -32602);

        let bad_plan = by_id(&m, 5).unwrap();
        assert_eq!(bad_plan["result"]["isError"], true);
        assert!(bad_plan["result"]["structuredContent"]["message"]
            .as_str()
            .unwrap()
            .contains("items[0].steps[0].op"));

        let shot = by_id(&m, 6).unwrap();
        assert_eq!(shot["result"]["content"][0]["type"], "image");
        assert_eq!(shot["result"]["content"][0]["mimeType"], "image/png");
        assert_eq!(shot["result"]["isError"], false);
        // PNG signature and IHDR with width and height 2.
        assert!(shot["result"]["content"][0]["data"]
            .as_str()
            .unwrap()
            .starts_with("iVBORw0KGgoAAAANSUhEUgAAAAIAAAAC"));
        assert_eq!(
            shot["result"]["content"][1]["text"],
            format!("frame f1 · 2x2 px · window {window_id} \"Calculator\"")
        );
    }

    #[test]
    fn a_reply_is_one_line_and_keeps_the_request_id() {
        let s = Session::start(fake_with_calculator(), "oneline");
        s.send(json!({"jsonrpc": "2.0", "id": "req-\"1\"", "method": "tools/call", "params": {"name": "desktop_windows", "arguments": {}}}));
        s.send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "desktop_observe", "arguments": {}}}));
        s.send(json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}));
        drop(s.tx);
        s.server.join().unwrap().unwrap();
        let raw = String::from_utf8(s.out.0.lock().unwrap().clone()).unwrap();
        assert!(raw.ends_with('\n'));
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 3, "{raw}");
        let ids: Vec<Value> = lines
            .iter()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["id"].clone())
            .collect();
        for expected in [json!("req-\"1\""), json!(2), json!(3)] {
            assert!(ids.contains(&expected), "{ids:?}");
        }
        for line in lines {
            let reply: Value = serde_json::from_str(line).unwrap();
            assert_eq!(reply["jsonrpc"], "2.0");
        }
    }

    #[test]
    fn a_plan_runs_through_the_protocol() {
        let s = Session::start(fake_with_calculator(), "plan");
        s.send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "desktop_windows", "arguments": {"app": "calculator"}}}));
        let first = s.out.wait_for(1);
        let w = first[0]["result"]["structuredContent"]["windows"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        s.send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "desktop_run", "arguments": {
            "window": w, "items": [{"id": "a", "steps": [{"op": "press", "target": {"role": "button", "name": "plus"}}]}]}}}));
        let m = s.finish();
        let run = &by_id(&m, 2).unwrap()["result"];
        assert_eq!(run["isError"], false);
        assert_eq!(run["structuredContent"]["done"], 1);
        assert_eq!(run["structuredContent"]["total"], 1);
    }

    #[test]
    fn cancelling_a_running_request_stops_it_without_a_response() {
        let s = Session::start(fake_with_calculator(), "cancel");
        s.send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "desktop_windows", "arguments": {}}}));
        let first = s.out.wait_for(1);
        let w = first[0]["result"]["structuredContent"]["windows"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();

        s.send(json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "desktop_run", "arguments": {
            "window": w, "items": [{"id": "long", "steps": [{"op": "wait", "ms": 30000}]}]}}}));
        thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        s.send(json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 7, "reason": "user"}}));
        s.send(json!({"jsonrpc": "2.0", "id": 8, "method": "ping"}));
        let m = s.finish();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the wait must end promptly"
        );
        assert!(by_id(&m, 8).is_some());
        assert!(
            by_id(&m, 7).is_none(),
            "a cancelled request gets no response: {m:?}"
        );
    }

    /// A writer that takes its time, to widen the gap between "the call is done" and "the reply is out".
    struct SlowOut(SharedOut);

    impl Write for SlowOut {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            thread::sleep(Duration::from_millis(150));
            self.0.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn end_of_input_waits_until_the_reply_has_been_written() {
        let cfg = EngineConfig {
            lock_path: std::env::temp_dir()
                .join(format!("dax-mcp-test-{}-eof", std::process::id()))
                .join("input.lock"),
            ..EngineConfig::default()
        };
        let engine = Arc::new(Engine::new(fake_with_calculator(), cfg));
        let out = SharedOut::default();
        let input = format!(
            "{}\n",
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "desktop_windows", "arguments": {}}})
        );
        serve(
            engine,
            BufReader::new(input.as_bytes()),
            SlowOut(out.clone()),
        )
        .unwrap();
        let m = out.messages();
        assert_eq!(
            m.len(),
            1,
            "the reply must be out before serve returns: {m:?}"
        );
        assert_eq!(m[0]["id"], 1);
    }

    #[test]
    fn malformed_input_is_reported_and_the_server_keeps_going() {
        let s = Session::start(FakeBackend::new(), "malformed");
        s.tx.send(b"{not json\n".to_vec()).unwrap();
        s.tx.send(b"[1,2]\n".to_vec()).unwrap();
        s.send(json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}));
        let m = s.finish();
        assert_eq!(m[0]["error"]["code"], -32700);
        assert_eq!(m[1]["error"]["code"], -32600);
        assert_eq!(by_id(&m, 1).unwrap()["result"], json!({}));
    }
}
