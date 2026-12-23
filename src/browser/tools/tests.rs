//! The tools through the whole relay: a real hub on a real socket, with a model
//! of a page standing in for the extension.

use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use super::*;
use crate::browser::fake::{page, serve_extension, FakePage};
use crate::browser::hub::Hub;
use crate::browser::protocol::PROTOCOL_VERSION;

struct Stack {
    browser: Browser,
    page: Arc<Mutex<FakePage>>,
    hub: Arc<Hub>,
    socket: PathBuf,
}

impl Drop for Stack {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.socket.parent().unwrap());
    }
}

fn stack(name: &str, page: FakePage) -> Stack {
    let dir = std::env::temp_dir().join(format!("a11y-t-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("relay.sock");

    let (hub_end, extension_end) = UnixStream::pair().unwrap();
    let hub = Hub::new(hub_end);
    let page = Arc::new(Mutex::new(page));
    serve_extension(&hub, extension_end, &page);

    let listener = UnixListener::bind(&socket).unwrap();
    let serving = Arc::clone(&hub);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let hub = Arc::clone(&serving);
            thread::spawn(move || hub.serve_client(stream));
        }
    });
    let mut browser = Browser::new(Client::new(&socket));
    browser.lock_wait = Duration::from_millis(150);
    browser.cfg.default_settle = Duration::from_millis(200);
    browser.cfg.poll_interval = Duration::from_millis(5);
    Stack {
        browser,
        page,
        hub,
        socket,
    }
}

impl Stack {
    fn call(&self, name: &str, args: Value) -> ToolOutput {
        self.browser
            .call(name, &args, &CancelToken::new())
            .expect("a browser tool")
    }

    fn page(&self) -> std::sync::MutexGuard<'_, FakePage> {
        self.page.lock().unwrap()
    }

    /// Waits until the page has seen `count` requests starting with `prefix`.
    fn wait_for_log(&self, prefix: &str, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.page().count(prefix) < count {
            assert!(
                Instant::now() < deadline,
                "no {prefix} in {:?}",
                self.page().log
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn structured(out: &ToolOutput) -> Value {
    out.structured.clone().expect("a structured result")
}

fn text(out: &ToolOutput) -> String {
    match &out.content[0] {
        Content::Text(t) => t.clone(),
        Content::Image { .. } => panic!("expected text"),
    }
}

fn error_code(out: &ToolOutput) -> String {
    assert!(out.is_error, "{}", text(out));
    structured(out)["error"].as_str().unwrap().to_string()
}

fn tab(id: i64, title: &str, url: &str) -> TabInfo {
    TabInfo {
        tab: id,
        window: 1,
        title: title.into(),
        url: url.into(),
        active: false,
    }
}

fn other(id: i64, title: &str, url: &str) -> Value {
    tab(id, title, url).to_json()
}

#[test]
fn three_browser_tools_are_defined_with_object_schemas() {
    let defs = definitions();
    let names: Vec<&str> = defs.iter().map(|d| d["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["browser_tabs", "browser_observe", "browser_run"]);
    for d in &defs {
        assert_eq!(d["inputSchema"]["type"], "object");
        assert!(d["description"].as_str().unwrap().len() > 100);
    }
    assert_eq!(defs[2]["inputSchema"]["required"], json!(["tab", "items"]));
}

#[test]
fn a_tab_is_found_by_id_by_an_id_in_text_or_by_part_of_its_title_or_url() {
    let tabs = vec![
        tab(11, "Docs · Search", "https://docs.example/"),
        tab(12, "내부 웹앱", "http://tool.internal/app"),
        tab(13, "Docs · Guide", "https://docs.example/guide"),
    ];
    let id = |spec: TabRef| resolve_tab(&tabs, &spec).map(|t| t.tab);
    assert_eq!(id(TabRef::Id(12)).unwrap(), 12);
    assert_eq!(id(TabRef::Text("13".into())).unwrap(), 13);
    assert_eq!(id(TabRef::Text("웹앱".into())).unwrap(), 12);
    assert_eq!(id(TabRef::Text("TOOL.internal".into())).unwrap(), 12);

    let e = id(TabRef::Text("docs".into())).unwrap_err();
    assert_eq!(e.code, "ambiguous_tab");
    assert!(
        e.message.contains("11 \"Docs · Search\"") && e.message.contains("13 \"Docs · Guide\""),
        "{}",
        e.message
    );
    assert!(e.message.contains("nothing was done"), "{}", e.message);
    assert_eq!(id(TabRef::Id(99)).unwrap_err().code, "no_tab");
    assert_eq!(
        id(TabRef::Text("nothing like it".into())).unwrap_err().code,
        "no_tab"
    );
}

#[test]
fn a_password_manager_tab_is_never_a_candidate_and_never_chosen() {
    let tabs = vec![
        tab(1, "Vault", "https://vault.bitwarden.com/"),
        tab(2, "Vault notes", "https://notes.example/vault"),
    ];
    // Text that matches a forbidden tab and an ordinary one picks the ordinary one.
    assert_eq!(
        resolve_tab(&tabs, &TabRef::Text("vault".into()))
            .unwrap()
            .tab,
        2
    );
    // Naming the forbidden tab is refused by id and by the text that only it matches.
    for spec in [
        TabRef::Id(1),
        TabRef::Text("1".into()),
        TabRef::Text("bitwarden".into()),
    ] {
        let e = resolve_tab(&tabs, &spec).unwrap_err();
        assert_eq!(e.code, "forbidden_tab", "{spec:?}");
        assert!(e.message.contains("password managers"), "{}", e.message);
    }
}

#[test]
fn chrome_pages_are_refused_as_restricted() {
    let tabs = vec![tab(3, "Extensions", "chrome://extensions/")];
    let e = operable_tab(&tabs, &TabRef::Id(3)).unwrap_err();
    assert_eq!(e.code, "restricted_tab");
    assert!(e.message.contains("chrome://extensions/"), "{}", e.message);
}

#[test]
fn tabs_are_listed_filtered_and_password_managers_are_hidden() {
    let mut p = page();
    p.other_tabs = vec![
        other(6, "Docs", "https://docs.example/"),
        other(7, "Vault", "https://my.1password.com/"),
    ];
    let stack = stack("tabs", p);
    let all = structured(&stack.call("browser_tabs", json!({})));
    let ids: Vec<i64> = all["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["tab"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, [5, 6]);
    assert_eq!(all["hiddenTabs"], 1);
    assert_eq!(all["tabs"][0]["title"], "Media tester");
    assert_eq!(all["tabs"][0]["active"], true);
    assert!(all["tabs"][1].get("window").is_some());

    let some = structured(&stack.call("browser_tabs", json!({"query": "DOCS"})));
    assert_eq!(some["tabs"].as_array().unwrap().len(), 1);
    assert_eq!(some["tabs"][0]["tab"], 6);
    let wrong = stack.call("browser_tabs", json!({"query": 3}));
    assert_eq!(error_code(&wrong), "invalid_arguments");
}

#[test]
fn without_an_extension_the_tools_say_how_to_set_it_up() {
    let dir = std::env::temp_dir().join(format!("a11y-t-{}-none", std::process::id()));
    let browser = Browser::new(Client::new(dir.join("relay.sock")));
    for (tool, args) in [
        ("browser_tabs", json!({})),
        ("browser_observe", json!({"tab": 1})),
        ("browser_run", json!({"tab": 1, "items": []})),
    ] {
        let out = browser.call(tool, &args, &CancelToken::new()).unwrap();
        assert_eq!(error_code(&out), "browser_unavailable", "{tool}");
        let message = structured(&out)["message"].as_str().unwrap().to_string();
        assert!(message.contains("Load unpacked"), "{message}");
    }
    assert!(browser
        .call("desktop_windows", &json!({}), &CancelToken::new())
        .is_none());
}

#[test]
fn an_extension_that_has_left_makes_the_tools_unavailable() {
    let stack = stack("gone", page());
    stack.hub.extension_closed();
    let out = stack.call("browser_tabs", json!({}));
    assert_eq!(error_code(&out), "browser_unavailable");
    assert!(structured(&out)["message"]
        .as_str()
        .unwrap()
        .contains("not connected"));
}

#[test]
fn observe_prints_the_tree_with_refs_and_never_a_password() {
    let stack = stack("observe", page());
    let out = stack.call("browser_observe", json!({"tab": "Media"}));
    assert!(!out.is_error, "{}", text(&out));
    let tree = text(&out);
    assert!(
        tree.starts_with("tab 5 \"Media tester\" · url http://127.0.0.1:8765/ · "),
        "{tree}"
    );
    assert!(
        tree.contains("- button \"이미지·영상 열기\" [ref=b"),
        "{tree}"
    );
    assert!(tree.contains("- button \"제거 결과\" [ref=b"), "{tree}");
    assert!(
        tree.contains("- spinbutton \"재생 시각(초)\" [ref=b"),
        "{tree}"
    );
    assert!(tree.contains("securetextfield \"비밀번호\""), "{tree}");
    assert!(!tree.contains('•'), "{tree}");
    // The debugger is let go once the tree is read.
    stack.wait_for_log("release", 1);

    let limited = text(&stack.call("browser_observe", json!({"tab": 5, "maxDepth": 0})));
    assert!(limited.contains("more children not shown"), "{limited}");
    let wrong = stack.call("browser_observe", json!({"tab": 5, "maxDepth": -1}));
    assert_eq!(error_code(&wrong), "invalid_arguments");
}

#[test]
fn observe_diff_reports_what_changed_since_the_last_observation() {
    let stack = stack("diff", page());
    let first = text(&stack.call("browser_observe", json!({"tab": 5, "diff": true})));
    assert!(
        first.contains("no previous observation, full tree"),
        "{first}"
    );
    let same = text(&stack.call("browser_observe", json!({"tab": 5, "diff": true})));
    assert!(same.contains("no changes"), "{same}");

    stack.page().named("제거 결과").pressed = Some(crate::browser::ax::Tri::On);
    let changed = text(&stack.call("browser_observe", json!({"tab": 5, "diff": true})));
    assert!(changed.contains("(+0 -0 ~1,"), "{changed}");
    assert!(
        changed.contains("~ button \"제거 결과\"") && changed.contains("(pressed)"),
        "{changed}"
    );
}

#[test]
fn observe_and_run_refuse_what_cannot_or_must_not_be_operated() {
    let mut p = page();
    p.other_tabs = vec![
        other(6, "Extensions", "chrome://extensions/"),
        other(7, "Vault", "https://vault.bitwarden.com/"),
        other(8, "Media copy", "http://127.0.0.1:8765/copy"),
    ];
    let stack = stack("refuse", p);
    for tool in ["browser_observe", "browser_run"] {
        let args = |tab: Value| {
            if tool == "browser_run" {
                json!({"tab": tab, "items": [{"steps": [{"op": "activate"}]}]})
            } else {
                json!({"tab": tab})
            }
        };
        assert_eq!(
            error_code(&stack.call(tool, args(json!(6)))),
            "restricted_tab",
            "{tool}"
        );
        assert_eq!(
            error_code(&stack.call(tool, args(json!(7)))),
            "forbidden_tab",
            "{tool}"
        );
        assert_eq!(
            error_code(&stack.call(tool, args(json!("Media")))),
            "ambiguous_tab",
            "{tool}"
        );
        assert_eq!(
            error_code(&stack.call(tool, args(json!(99)))),
            "no_tab",
            "{tool}"
        );
    }
    let page = stack.page();
    assert_eq!(page.count("attach"), 0, "no debugger was ever attached");
}

#[test]
fn a_plan_runs_through_the_relay_and_gives_the_tab_back() {
    let stack = stack("run", page());
    let file = std::env::temp_dir().join(format!("a11y-t-{}-clip.mp4", std::process::id()));
    std::fs::write(&file, b"video").unwrap();
    let out = stack.call(
        "browser_run",
        json!({"tab": "Media tester", "items": [{
            "id": "workflow",
            "steps": [
                {"op": "setFiles", "target": {"role": "button", "name": "이미지·영상 열기"}, "files": [file.display().to_string()]},
                {"op": "click", "target": {"role": "button", "name": "제거 결과"}},
                {"op": "fill", "target": {"role": "spinbutton", "name": "재생 시각(초)"}, "value": 12},
            ],
            "expect": {"target": {"role": "spinbutton", "name": "재생 시각(초)"}, "equals": "12"}
        }]}),
    );
    let _ = std::fs::remove_file(&file);
    assert!(!out.is_error, "{}", text(&out));
    let report = structured(&out);
    assert_eq!(report["tab"], 5);
    assert_eq!(
        (report["done"].clone(), report["total"].clone()),
        (json!(1), json!(1))
    );
    assert_eq!(report["failures"], json!([]));

    stack.wait_for_log("release", 1);
    {
        let mut page = stack.page();
        assert_eq!(page.log.first().map(String::as_str), Some("attach"));
        assert_eq!(
            page.named("제거 결과").pressed,
            Some(crate::browser::ax::Tri::On)
        );
        assert_eq!(page.named("재생 시각(초)").value.as_deref(), Some("12"));
    }
    // The tab can be taken again at once.
    let again = stack.call(
        "browser_run",
        json!({"tab": 5, "items": [{"steps": [{"op": "activate"}]}]}),
    );
    assert!(!again.is_error, "{}", text(&again));
}

#[test]
fn refs_from_observe_work_in_a_later_run() {
    let stack = stack("refs", page());
    let tree = text(&stack.call("browser_observe", json!({"tab": 5})));
    let line = tree.lines().find(|l| l.contains("\"제거 결과\"")).unwrap();
    let reference = line
        .split("[ref=")
        .nth(1)
        .unwrap()
        .split(']')
        .next()
        .unwrap()
        .to_string();
    let out = stack.call(
        "browser_run",
        json!({"tab": 5, "items": [{"id": "r", "steps": [{"op": "click", "target": reference}],
            "expect": {"target": reference, "state": "pressed"}}]}),
    );
    assert_eq!(structured(&out)["done"], 1, "{}", text(&out));
    assert_eq!(
        stack.page().count("snapshot"),
        1,
        "refs need no new read of the page"
    );
}

#[test]
fn a_plan_with_no_items_attaches_nothing() {
    let stack = stack("empty", page());
    let out = stack.call("browser_run", json!({"tab": 5, "items": []}));
    assert!(!out.is_error);
    assert_eq!(structured(&out)["total"], 0);
    assert_eq!(stack.page().count("attach"), 0);
}

#[test]
fn a_busy_tab_fails_the_call_without_touching_the_page() {
    let stack = stack("busy", page());
    // Someone else is working in the tab.
    let mut holder = Client::new(&stack.socket)
        .connect(&CancelToken::new())
        .unwrap();
    holder
        .call("lock", json!({"tab": 5}), Duration::from_secs(5))
        .unwrap();
    let out = stack.call(
        "browser_run",
        json!({"tab": 5, "items": [{"steps": [{"op": "activate"}]}]}),
    );
    assert_eq!(error_code(&out), "tab_busy");
    assert_eq!(stack.page().acts, 0);

    // Observing needs the tab too.
    assert_eq!(
        error_code(&stack.call("browser_observe", json!({"tab": 5}))),
        "tab_busy"
    );

    // When the other run is done, the tab is free.
    drop(holder);
    let out = stack.call(
        "browser_run",
        json!({"tab": 5, "items": [{"steps": [{"op": "activate"}]}]}),
    );
    assert!(!out.is_error, "{}", text(&out));
}

#[test]
fn cancelling_a_running_plan_stops_it_promptly_and_frees_the_tab() {
    let stack = Arc::new(stack("cancel", page()));
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        trigger.cancel();
    });
    let started = Instant::now();
    let out = stack
        .browser
        .call(
            "browser_run",
            &json!({"tab": 5, "items": [{"id": "long", "steps": [{"op": "wait", "ms": 30000}]}]}),
            &cancel,
        )
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(out.is_error);
    assert_eq!(structured(&out)["stopped"]["reason"], "cancelled");
    stack.wait_for_log("release", 1);
}

#[test]
fn the_user_cancelling_the_debugging_bar_stops_the_run() {
    let mut p = page();
    p.detach_after_acts = Some((1, "canceled_by_user".into()));
    let stack = stack("abort", p);
    let out = stack.call(
        "browser_run",
        json!({"tab": 5, "items": [
            {"id": "a", "steps": [{"op": "click", "target": {"role": "button", "name": "원본"}}]},
            {"id": "b", "steps": [{"op": "click", "target": {"role": "button", "name": "원본"}}]},
        ]}),
    );
    assert!(out.is_error, "a halted run is an error result");
    let report = structured(&out);
    assert_eq!(report["stopped"]["reason"], "user_abort");
    assert_eq!(report["stopped"]["item"], "b");
    assert_eq!(report["done"], 1);
    assert_eq!(report["notRun"], 1);
}

#[test]
fn bad_arguments_are_reported_before_anything_is_contacted() {
    let browser = Browser::new(Client::new("/nonexistent/relay.sock"));
    for (tool, args, needle) in [
        ("browser_run", json!({"items": []}), "tab: required"),
        ("browser_run", json!({"tab": 1}), "items"),
        (
            "browser_run",
            json!({"tab": 1, "items": [{"steps": [{"op": "click"}]}]}),
            "target is required",
        ),
        ("browser_observe", json!({}), "tab: required"),
    ] {
        let out = browser.call(tool, &args, &CancelToken::new()).unwrap();
        assert_eq!(error_code(&out), "invalid_arguments", "{tool}");
        assert!(
            structured(&out)["message"]
                .as_str()
                .unwrap()
                .contains(needle),
            "{tool}: {}",
            text(&out)
        );
    }
}

#[test]
fn relay_errors_become_tool_errors_with_their_codes() {
    let code = |e: RelayError| tool_error(e).code;
    assert_eq!(
        code(RelayError::Unavailable("x".into())),
        "browser_unavailable"
    );
    assert_eq!(code(RelayError::Timeout("x".into())), "relay_timeout");
    assert_eq!(
        code(RelayError::Disconnected("x".into())),
        "extension_disconnected"
    );
    assert_eq!(
        code(RelayError::Remote(
            crate::browser::protocol::RemoteError::new("restricted_tab", "x")
        )),
        "restricted_tab"
    );
    let unknown = tool_error(RelayError::Remote(
        crate::browser::protocol::RemoteError::new("weird", "details"),
    ));
    assert_eq!(unknown.code, "relay_error");
    assert!(unknown.message.contains("weird: details"));
    assert_eq!(PROTOCOL_VERSION, 1, "the tests above assume protocol 1");
}
