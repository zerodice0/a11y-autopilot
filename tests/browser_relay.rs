//! Process level tests of the browser relay.
//!
//! The real binary runs twice: as the native messaging host that Chrome starts,
//! and as the MCP server of an agent. The test plays Chrome and the extension: it
//! speaks native messaging frames to the host and answers its requests from a
//! small model of a page. Nothing here needs a browser or a desktop session.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use a11y_autopilot::browser::frame::{read_json, write_json, MAX_NATIVE_FRAME};
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_a11y-autopilot");
const ORIGIN: &str = "chrome-extension://djdflgmklcdpbbdgelhnkmjdncnpkfcb/";

/// A temporary directory with a short path (socket paths are limited to about 100 bytes).
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let path = std::env::temp_dir().join(format!("a11y-it-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Dir(path)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("relay.sock")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// The model of a page the fake extension answers from.
#[derive(Default)]
struct Page {
    pressed: bool,
    value: String,
    /// One entry per request the extension handled.
    log: Vec<String>,
}

impl Page {
    fn node(&self, backend: i64) -> Option<Value> {
        match backend {
            10 => Some(json!({"backend": 10, "role": "rootwebarea", "name": "Media tester"})),
            11 => Some(json!({
                "backend": 11, "role": "button", "name": "제거 결과",
                "pressed": if self.pressed { "true" } else { "false" }
            })),
            12 => Some(json!({
                "backend": 12, "role": "spinbutton", "name": "재생 시각(초)", "value": self.value
            })),
            13 => Some(
                json!({"backend": 13, "role": "textbox", "name": "비밀번호", "secure": true, "value": "•••"}),
            ),
            _ => None,
        }
    }

    fn handle(&mut self, method: &str, params: &Value) -> Result<Value, (&'static str, String)> {
        self.log.push(match params.get("backend") {
            Some(b) => format!("{method}:{}:{b}", params["op"].as_str().unwrap_or("")),
            None => method.to_string(),
        });
        match method {
            "tabs" => Ok(json!({"tabs": [
                {"tab": 7, "window": 1, "title": "Media tester", "url": "http://127.0.0.1/", "active": true},
                {"tab": 8, "window": 1, "title": "Vault", "url": "https://vault.bitwarden.com/", "active": false},
            ]})),
            "attach" | "release" => Ok(json!({})),
            "snapshot" => Ok(
                json!({"url": "http://127.0.0.1/", "title": "Media tester", "nodes": [
                    {"backend": 10, "role": "RootWebArea", "name": "Media tester"},
                    {"parent": 0, "backend": 11, "role": "button", "name": "제거 결과", "pressed": if self.pressed { "true" } else { "false" }},
                    {"parent": 0, "backend": 12, "role": "spinbutton", "name": "재생 시각(초)", "value": self.value},
                    {"parent": 0, "backend": 13, "role": "textbox", "name": "비밀번호", "secure": true, "value": "•••"},
                ]}),
            ),
            "read" => {
                let backend = params["backend"].as_i64().unwrap_or(-1);
                self.node(backend)
                    .map(|n| json!({ "node": n }))
                    .ok_or(("stale_node", format!("no node {backend}")))
            }
            "act" => {
                match params["op"].as_str().unwrap_or("") {
                    "click" => self.pressed = !self.pressed,
                    "fill" => self.value = params["value"].as_str().unwrap_or("").to_string(),
                    _ => {}
                }
                Ok(json!({}))
            }
            other => Err(("unknown_method", other.to_string())),
        }
    }
}

/// Chrome, as far as the host can tell: it owns the host's pipes, and an
/// extension that answers from a [`Page`].
struct FakeChrome {
    child: Child,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    page: Arc<Mutex<Page>>,
}

impl FakeChrome {
    fn start(socket: &Path, origin: &str) -> FakeChrome {
        let mut child = Command::new(BIN)
            .arg(origin)
            .env("A11Y_AUTOPILOT_RELAY_SOCKET", socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the host");
        let stdin = Arc::new(Mutex::new(child.stdin.take()));
        let mut stdout = child.stdout.take().unwrap();
        let page = Arc::new(Mutex::new(Page::default()));

        let send = {
            let stdin = Arc::clone(&stdin);
            move |message: Value| {
                if let Some(pipe) = stdin.lock().unwrap().as_mut() {
                    let _ = write_json(pipe, &message, MAX_NATIVE_FRAME);
                }
            }
        };
        send(json!({"event": "hello", "protocol": 1, "version": "test", "browser": "Chrome/test"}));
        let answering = Arc::clone(&page);
        thread::spawn(move || {
            while let Ok(Some(request)) = read_json(&mut stdout, MAX_NATIVE_FRAME) {
                let result = answering
                    .lock()
                    .unwrap()
                    .handle(request["method"].as_str().unwrap_or(""), &request["params"]);
                send(match result {
                    Ok(result) => json!({"id": request["id"], "result": result}),
                    Err((code, message)) => {
                        json!({"id": request["id"], "error": {"code": code, "message": message}})
                    }
                });
            }
        });
        FakeChrome { child, stdin, page }
    }

    /// Chrome closing its end of the pipes.
    fn close(&mut self) {
        self.stdin.lock().unwrap().take();
    }

    fn log(&self) -> Vec<String> {
        self.page.lock().unwrap().log.clone()
    }

    fn wait_exit(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "the host did not exit");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for FakeChrome {
    fn drop(&mut self) {
        self.close();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The MCP server of an agent, driven over stdio.
struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    replies: Receiver<Value>,
    next_id: i64,
}

impl Mcp {
    fn start(dir: &Dir) -> Mcp {
        let mut child = Command::new(BIN)
            .env("A11Y_AUTOPILOT_RELAY_SOCKET", dir.socket())
            .env("A11Y_AUTOPILOT_LOCK_FILE", dir.0.join("input.lock"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the server");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, replies) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(value) = serde_json::from_str(&line) {
                    if tx.send(value).is_err() {
                        break;
                    }
                }
            }
        });
        let mut mcp = Mcp {
            child,
            stdin,
            replies,
            next_id: 0,
        };
        mcp.request(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}),
        );
        mcp
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
        loop {
            let reply = self
                .replies
                .recv_timeout(Duration::from_secs(30))
                .expect("a reply of the server");
            if reply["id"] == json!(id) {
                return reply["result"].clone();
            }
        }
    }

    /// The result of a tool call: its structured content, or the text of a tree.
    fn call(&mut self, tool: &str, arguments: Value) -> (Value, bool) {
        let result = self.request("tools/call", json!({"name": tool, "arguments": arguments}));
        let is_error = result["isError"] == json!(true);
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string();
        (
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
            is_error,
        )
    }

    fn finish(mut self) {
        self.stdin.take();
        let _ = self.child.wait();
    }
}

#[test]
fn a_plan_travels_from_the_mcp_server_through_the_host_to_the_extension_and_back() {
    let dir = Dir::new("trip");
    let chrome = FakeChrome::start(&dir.socket(), ORIGIN);
    wait_until("the relay socket", || dir.socket().exists());
    let mut mcp = Mcp::start(&dir);

    let (tabs, is_error) = mcp.call("browser_tabs", json!({}));
    assert!(!is_error, "{tabs}");
    assert_eq!(
        tabs["tabs"].as_array().unwrap().len(),
        1,
        "the password manager tab is hidden: {tabs}"
    );
    assert_eq!(tabs["tabs"][0]["title"], "Media tester");
    assert_eq!(tabs["hiddenTabs"], 1);

    let (tree, is_error) = mcp.call("browser_observe", json!({"tab": 7}));
    assert!(!is_error, "{tree}");
    let tree = tree.as_str().unwrap();
    assert!(tree.contains("- button \"제거 결과\" [ref=b"), "{tree}");
    assert!(tree.contains("- securetextfield \"비밀번호\""), "{tree}");
    assert!(
        !tree.contains('•'),
        "no password text reaches the agent: {tree}"
    );

    let (report, is_error) = mcp.call(
        "browser_run",
        json!({"tab": "Media", "items": [{
            "id": "workflow",
            "steps": [
                {"op": "click", "target": {"role": "button", "name": "제거 결과"}},
                {"op": "fill", "target": {"role": "spinbutton", "name": "재생 시각(초)"}, "value": 12},
            ],
            "expect": {"target": {"role": "spinbutton", "name": "재생 시각(초)"}, "equals": "12"}
        }]}),
    );
    assert!(!is_error, "{report}");
    assert_eq!(
        (report["done"].clone(), report["total"].clone()),
        (json!(1), json!(1)),
        "{report}"
    );
    assert_eq!(report["failures"], json!([]));

    let (refused, is_error) = mcp.call(
        "browser_run",
        json!({"tab": 8, "items": [{"steps": [{"op": "activate"}]}]}),
    );
    assert!(is_error, "{refused}");
    assert_eq!(refused["error"], "forbidden_tab", "{refused}");

    {
        let page = chrome.page.lock().unwrap();
        assert!(page.pressed, "the click reached the page");
        assert_eq!(page.value, "12", "the text reached the page");
    }
    mcp.finish();
    // The tab was given back: the host told the extension to let go of it.
    wait_until("the extension to be told to release the tab", || {
        chrome.log().iter().filter(|l| *l == "release").count() >= 2
    });
}

#[test]
fn without_a_host_the_tools_say_how_to_set_the_relay_up() {
    let dir = Dir::new("nohost");
    let mut mcp = Mcp::start(&dir);
    let (error, is_error) = mcp.call("browser_tabs", json!({}));
    assert!(is_error);
    assert_eq!(error["error"], "browser_unavailable");
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains("a11y-autopilot install") && message.contains("Load unpacked"),
        "{message}"
    );
    mcp.finish();
}

#[test]
fn the_host_serves_the_fixed_extension_only() {
    let dir = Dir::new("origin");
    let mut chrome = FakeChrome::start(
        &dir.socket(),
        "chrome-extension://abcdefghijklmnopabcdefghijklmnop/",
    );
    let status = chrome.wait_exit();
    assert!(!status.success());
    assert!(!dir.socket().exists(), "a refused host opens no socket");
}

#[test]
fn the_host_ends_and_removes_its_socket_when_chrome_closes_the_pipe() {
    let dir = Dir::new("close");
    let mut chrome = FakeChrome::start(&dir.socket(), ORIGIN);
    wait_until("the relay socket", || dir.socket().exists());
    chrome.close();
    assert!(chrome.wait_exit().success());
    assert!(!dir.socket().exists(), "the socket file goes with the host");

    // A stale socket (a host killed without a word) does not keep the next one out.
    let mut second = FakeChrome::start(&dir.socket(), ORIGIN);
    wait_until("the relay socket", || dir.socket().exists());
    let _ = second.child.kill();
    let _ = second.child.wait();
    let mut third = FakeChrome::start(&dir.socket(), ORIGIN);
    let mut mcp = Mcp::start(&dir);
    wait_until("the third host to serve", || {
        !mcp.call("browser_tabs", json!({})).1
    });
    mcp.finish();
    third.close();
    third.wait_exit();
}

#[test]
fn a_second_host_waits_for_the_first_and_takes_over_when_it_ends() {
    let dir = Dir::new("standby");
    let mut first = FakeChrome::start(&dir.socket(), ORIGIN);
    wait_until("the relay socket", || dir.socket().exists());
    let mut second = FakeChrome::start(&dir.socket(), ORIGIN);
    thread::sleep(Duration::from_millis(700));

    let mut mcp = Mcp::start(&dir);
    assert!(!mcp.call("browser_tabs", json!({})).1);
    assert!(
        first.log().contains(&"tabs".to_string()),
        "the first host serves"
    );
    assert!(
        second.log().is_empty(),
        "the second host does not interfere: {:?}",
        second.log()
    );
    mcp.finish();

    first.close();
    first.wait_exit();
    let mut mcp = Mcp::start(&dir);
    wait_until("the second host to take over", || {
        !mcp.call("browser_tabs", json!({})).1
    });
    assert!(second.log().contains(&"tabs".to_string()));
    mcp.finish();
    second.close();
    second.wait_exit();
}

#[cfg(target_os = "macos")]
#[test]
fn install_writes_the_host_manifest_for_the_fixed_extension_and_uninstall_removes_it() {
    let dir = Dir::new("install");
    let hosts = dir.0.join("NativeMessagingHosts");
    let run = |command: &str| {
        Command::new(BIN)
            .arg(command)
            .env("A11Y_AUTOPILOT_NATIVE_HOSTS_DIR", &hosts)
            .env("A11Y_AUTOPILOT_RELAY_SOCKET", dir.socket())
            .output()
            .expect("run the command")
    };
    let manifest_path = hosts.join("io.github.zerodice0.a11y_autopilot.json");

    let status = run("status");
    let text = String::from_utf8_lossy(&status.stdout).to_string();
    assert!(
        text.contains("host manifest") && text.contains("missing"),
        "{text}"
    );
    assert!(text.contains("not connected"), "{text}");

    let install = run("install");
    let text = String::from_utf8_lossy(&install.stdout).to_string();
    assert!(
        text.contains("created") && text.contains("djdflgmklcdpbbdgelhnkmjdncnpkfcb"),
        "{text}"
    );
    assert!(text.contains("Load unpacked"), "{text}");
    let manifest: Value = serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    assert_eq!(manifest["name"], "io.github.zerodice0.a11y_autopilot");
    assert_eq!(manifest["path"], BIN);
    assert_eq!(manifest["allowed_origins"], json!([ORIGIN]));

    let again = String::from_utf8_lossy(&run("install").stdout).to_string();
    assert!(again.contains("already up to date"), "{again}");
    let status = String::from_utf8_lossy(&run("status").stdout).to_string();
    assert!(status.contains("up to date"), "{status}");

    let removed = String::from_utf8_lossy(&run("uninstall").stdout).to_string();
    assert!(removed.contains("removed"), "{removed}");
    assert!(!manifest_path.exists());
}
