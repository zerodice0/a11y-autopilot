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
    browser.plans_dir = dir.join("plans");
    browser.policy = Policy::default();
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

/// The JSON of an answer, which is its first text whether or not a page follows.
fn structured(out: &ToolOutput) -> Value {
    let value = serde_json::from_str(&text(out)).expect("a JSON answer");
    assert!(out.structured.as_ref().is_none_or(|s| *s == value));
    value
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
        loading: false,
        own: None,
    }
}

fn other(id: i64, title: &str, url: &str) -> Value {
    tab(id, title, url).to_json()
}

#[test]
fn the_browser_tools_are_defined_with_object_schemas() {
    let defs = definitions();
    let names: Vec<&str> = defs.iter().map(|d| d["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["browser_tabs", "browser_observe", "browser_run", "browser_screenshot"]);
    for d in &defs {
        assert_eq!(d["inputSchema"]["type"], "object");
        assert!(d["description"].as_str().unwrap().len() > 100);
    }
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

    let some = structured(&stack.call("browser_tabs", json!({"query": "TESTER"})));
    assert_eq!(some["tabs"].as_array().unwrap().len(), 1);
    assert_eq!(some["tabs"][0]["tab"], 5);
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
fn observe_with_a_query_lists_what_contains_the_text_and_its_refs_work() {
    let stack = stack("query", page());
    let out = text(&stack.call("browser_observe", json!({"tab": 5, "query": " 제거 "})));
    assert!(out.contains("around 1 match for \"제거\""), "{out}");
    assert!(out.contains("- button \"원본\"") && !out.contains("spinbutton"), "{out}");
    let line = out.lines().find(|l| l.contains("\"제거 결과\"")).unwrap();
    let reference = line.split("[ref=").nth(1).unwrap().split(']').next().unwrap();
    let run = stack.call("browser_run", json!({"tab": 5, "items": [{"steps": [{"op": "click", "target": reference}]}]}));
    assert!(page_of(&run).contains("~ button \"제거 결과\""), "{}", page_of(&run));

    let none = text(&stack.call("browser_observe", json!({"tab": 5, "query": "없는 글자"})));
    assert!(none.contains("0 matches") && none.contains("try a shorter part"), "{none}");
    // A search is a read of the page: a later diff has it to compare with.
    let same = text(&stack.call("browser_observe", json!({"tab": 5, "diff": true})));
    assert!(same.contains("no changes"), "{same}");
    for wrong in [json!({"tab": 5, "query": ""}), json!({"tab": 5, "query": 7}), json!({"tab": 5, "query": "a", "diff": true})] {
        assert_eq!(error_code(&stack.call("browser_observe", wrong)), "invalid_arguments");
    }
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
    let page = stack.page();
    let act = page.log.iter().position(|l| l.starts_with("act:")).unwrap();
    let reads = page.log[..act].iter().filter(|l| *l == "snapshot").count();
    assert_eq!(reads, 1, "refs need no new read of the page: {:?}", page.log);
}

/// The text a call adds about the page.
fn page_of(out: &ToolOutput) -> String {
    let Some(Content::Text(page)) = out.content.get(1) else {
        panic!("no page in {}", text(out));
    };
    assert!(out.structured.is_none(), "a client would show the JSON alone or twice");
    page.clone()
}

fn click(name: &str) -> Value {
    json!({"tab": 5, "items": [{"steps": [{"op": "click", "target": {"role": "button", "name": name}}]}]})
}

#[test]
fn a_query_that_leaves_one_tab_also_lists_its_page() {
    let mut p = page();
    p.other_tabs = vec![
        other(6, "Media settings", "chrome://settings/"),
        other(7, "Vault", "https://vault.bitwarden.com/"),
    ];
    let stack = stack("tabs-page", p);
    let out = stack.call("browser_tabs", json!({"query": "tester"}));
    let page = page_of(&out);
    assert!(page.starts_with("tab 5 \"Media tester\" · url "), "{page}");
    assert!(page.contains("- button \"제거 결과\" [ref=b") && !page.contains('•'), "{page}");
    stack.wait_for_log("release", 1);

    // Several tabs, none, or no query: only the list.
    for args in [json!({"query": "media"}), json!({"query": "vault"}), json!({"query": " "}), json!({})] {
        let out = stack.call("browser_tabs", args.clone());
        assert_eq!(out.content.len(), 1, "{args}: {}", text(&out));
    }
    assert_eq!(stack.page().count("attach"), 1);

    // The list stands when the page cannot be read.
    let out = stack.call("browser_tabs", json!({"query": "settings"}));
    assert_eq!(structured(&out)["tabs"][0]["tab"], 6);
    assert!(!out.is_error && page_of(&out).starts_with("page not read: restricted_tab"), "{}", page_of(&out));
    let mut holder = Client::new(&stack.socket).connect(&CancelToken::new()).unwrap();
    holder.call("lock", json!({"tab": 5}), Duration::from_secs(5)).unwrap();
    let out = stack.call("browser_tabs", json!({"query": "tester"}));
    assert!(!out.is_error && page_of(&out).starts_with("page not read: tab_busy"), "{}", page_of(&out));
}

#[test]
fn a_run_reports_what_changed_on_the_page_whether_or_not_its_items_passed() {
    let stack = stack("run-page", page());
    // Nothing was observed before: the run compares with the page it started on.
    let out = stack.call("browser_run", click("제거 결과"));
    let page = page_of(&out);
    assert!(page.contains("(+0 -0 ~1,") && page.contains("~ button \"제거 결과\" [ref=b"), "{page}");
    // The next one compares with that, not with the first page.
    let out = stack.call("browser_run", json!({"tab": 5, "items": [
        {"steps": [{"op": "fill", "target": {"selector": "#t"}, "value": 7}]},
        {"steps": [{"op": "fill", "target": {"selector": "#pw"}, "value": "secret"}]},
    ]}));
    assert_eq!(structured(&out)["failures"][0]["reason"], "secure_field");
    let page = page_of(&out);
    assert!(page.contains("(+0 -0 ~1,") && page.contains(": \"7\""), "{page}");
    assert!(!page.contains("secret") && !page.contains('•'), "{page}");
    let same = text(&stack.call("browser_observe", json!({"tab": 5, "diff": true})));
    assert!(same.contains("no changes"), "{same}");
}

#[test]
fn a_run_that_leaves_the_page_lists_the_new_one_unless_it_is_off_limits() {
    let mut p = page();
    p.after_act = Some(|p| {
        p.url = "http://127.0.0.1:8765/done".into();
        p.redraw();
        p.named("원본").name = "처음으로".into();
    });
    let first = stack("run-moves", p);
    let page = page_of(&first.call("browser_run", click("제거 결과")));
    assert!(page.contains("url http://127.0.0.1:8765/done") && page.contains("the tab shows a new page"), "{page}");
    assert!(page.contains("- button \"처음으로\" [ref=b"), "{page}");

    let mut p = crate::browser::fake::page();
    p.after_act = Some(|p| {
        p.url = "https://vault.bitwarden.com/".into();
        p.named("원본").name = "은행 계정".into();
    });
    let second = stack("run-vault", p);
    let out = second.call("browser_run", click("제거 결과"));
    let page = page_of(&out);
    assert!(!out.is_error && page.contains("off limits"), "{page}");
    assert!(!page.contains("은행") && !page.contains("bitwarden"), "{page}");
    let refused = second.call("browser_observe", json!({"tab": 5}));
    assert_eq!(error_code(&refused), "forbidden_tab");
}

#[test]
fn a_run_stands_when_the_page_cannot_be_read_or_never_settles() {
    let mut p = page();
    p.after_act = Some(|p| p.snapshot_error = Some(crate::browser::protocol::RemoteError::new("cdp_error", "Frame is gone")));
    let mut broken = stack("run-unread", p);
    broken.browser.cfg.page_limit = Duration::from_millis(50);
    broken.browser.cfg.page_quiet = Duration::from_millis(5);
    let out = broken.call("browser_run", click("제거 결과"));
    assert_eq!(structured(&out)["done"], 1);
    let page = page_of(&out);
    assert!(!out.is_error && page.contains("page not read after the run") && page.contains("Frame is gone"), "{page}");
    // A tab that closes behind the last step is not worth waiting for.
    broken.page().snapshot_error = None;
    broken.page().after_act = Some(|p| p.snapshot_error = Some(crate::browser::protocol::RemoteError::new("no_such_tab", "gone")));
    let page = page_of(&broken.call("browser_run", click("원본")));
    assert!(page.contains("page not read after the run: tab_closed"), "{page}");

    let mut p = crate::browser::fake::page();
    p.on_snapshot = Some(|p| {
        let n = p.count("snapshot");
        p.named("재생 시각(초)").value = Some(n.to_string());
    });
    let mut restless = stack("run-restless", p);
    restless.browser.cfg.page_limit = Duration::from_millis(50);
    restless.browser.cfg.page_quiet = Duration::from_millis(5);
    let page = page_of(&restless.call("browser_run", click("제거 결과")));
    assert!(page.contains("~ button \"제거 결과\"") && page.contains("still be loading or changing"), "{page}");
}

#[test]
fn a_long_page_and_a_long_change_are_shortened_with_a_note() {
    fn rows(p: &mut FakePage, from: i64) {
        p.nodes.truncate(11);
        for i in from..from + 700 {
            p.nodes.push(crate::browser::fake::node(i, Some(0), "button", &format!("{i}번 주문을 취소하는 단추입니다"), ""));
        }
        p.nodes.push(crate::browser::fake::node(from + 700, Some(0), "status", &format!("{from} 끝"), ""));
    }
    let mut p = page();
    rows(&mut p, 1000);
    p.after_act = Some(|p| rows(p, 3000));
    let stack = stack("long", p);
    let page = page_of(&stack.call("browser_tabs", json!({"query": "tester"})));
    assert!(page.len() <= PAGE_MAX_BYTES, "{} bytes", page.len());
    assert!(page.contains("more children not shown") && page.contains("call browser_observe with query"), "{page}");
    let page = page_of(&stack.call("browser_run", click("제거 결과")));
    assert!(page.len() < CHANGES_MAX_BYTES + 500, "{} bytes", page.len());
    assert!(page.contains("(+701 -701 ~1,") && page.contains("+ status \"3000 끝\"") && page.contains("more such lines not shown"), "{page}");
}

#[test]
fn a_shell_replay_does_not_read_the_page() {
    let stack = stack("shell", page());
    let out = stack.browser.run(&click("원본"), &CancelToken::new(), false).unwrap();
    assert_eq!(out.content.len(), 1);
    assert_eq!(stack.page().count("snapshot"), 1, "only the lookup by name");
}

fn browser_run(stack: &Stack, args: Value) -> Value {
    structured(&stack.call("browser_run", args))
}

#[test]
fn a_saved_browser_plan_resolves_new_tab_and_element_ids_with_new_values() {
    let mut old = page();
    old.url.push_str("media?token=private#private-fragment");
    old.named("재생 시각(초)").name = "Seconds ${literal}".into();
    let first = stack("save", old);
    let tree = text(&first.call("browser_observe", json!({"tab": 5})));
    let reference = tree.lines().find(|l| l.contains("Seconds"))
        .unwrap().split_once("[ref=").unwrap().1.split_once(']').unwrap().0;
    let saved = browser_run(&first, json!({
        "tab": "token=private", "saveAs": "media", "vars": {"seconds": 12},
        "items": [{"steps": [
            {"op": "fill", "target": reference, "value": "${seconds}"},
            {"op": "wait", "until": {"ref": reference, "pattern": "^${seconds}$"}}
        ], "expect": {"target": {"ref": reference}, "equals": "${seconds}"}}]
    }));
    assert_eq!(saved["saved"], "media", "{saved}");
    assert_eq!(first.page().named("Seconds ${literal}").value.as_deref(), Some("12"));
    let json = std::fs::read_to_string(first.browser.plans_dir.join("media.json")).unwrap();
    assert!(!json.contains("private"), "{json}");
    let stored: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(stored["tab"], "http://127.0.0.1:8765/media");
    assert_eq!(stored["items"][0]["steps"][0]["target"], json!({
        "role": "spinbutton", "name": "Seconds $${literal}",
    }));

    let mut new = page();
    new.url.push_str("media?token=different#other");
    new.tab = 9;
    new.redraw();
    new.named("재생 시각(초)").name = "Seconds ${literal}".into();
    let mut later = stack("replay", new);
    later.browser.plans_dir.clone_from(&first.browser.plans_dir);
    let replay = browser_run(&later, json!({"plan": "media", "vars": {"seconds": "a["}}));
    assert_eq!(replay["tab"], 9, "{replay}");
    assert_eq!(replay["done"], 1, "{replay}");
    assert_eq!(later.page().named("Seconds ${literal}").value.as_deref(), Some("a["));
    let replay = browser_run(&later, json!({"plan": "media"}));
    assert_eq!(replay["done"], 1, "{replay}");
    assert_eq!(later.page().named("Seconds ${literal}").value.as_deref(), Some("12"));
}

#[test]
fn browser_replay_rejects_a_tab_override_and_still_checks_password_fields() {
    let stack = stack("replay-secure", page());
    let saved = browser_run(&stack, json!({
        "tab": 5, "saveAs": "field", "vars": {"field": "#t"},
        "items": [{"steps": [{"op": "fill", "target": {"selector": "${field}"}, "value": "12"}]}]
    }));
    assert_eq!(saved["saved"], "field", "{saved}");
    let override_tab = browser_run(&stack, json!({"plan": "field", "tab": 5}));
    assert_eq!(override_tab["error"], "invalid_arguments", "{override_tab}");
    let secure = browser_run(&stack, json!({"plan": "field", "vars": {"field": "#pw"}}));
    assert_eq!(secure["failures"][0]["reason"], "secure_field", "{secure}");
    assert_eq!(stack.page().named("비밀번호").value, None);
}

#[test]
fn a_ref_with_a_non_unique_name_works_once_but_is_not_saved() {
    let mut p = page();
    p.nodes.push(crate::browser::fake::node(30, Some(0), "button", "제거  결과", "duplicate"));
    let stack = stack("dup-ref", p);
    let tree = text(&stack.call("browser_observe", json!({"tab": 5})));
    let reference = tree.lines().find(|l| l.contains("\"제거 결과\""))
        .unwrap().split_once("[ref=").unwrap().1.split_once(']').unwrap().0;
    let result = browser_run(&stack, json!({"tab": 5, "saveAs": "ambiguous", "items": [
        {"steps": [{"op": "click", "target": reference}]}
    ]}));
    assert_eq!(result["done"], 1, "{result}");
    assert!(result["notSaved"].as_str().unwrap().contains("no unique role and name"), "{result}");
    assert_eq!(stack.page().acts, 1);
    assert!(!stack.browser.plans_dir.exists());
}

#[test]
fn an_item_failure_or_password_input_policy_prevents_saving() {
    let mut stack = stack("no-save", page());
    let item = json!({"steps": [{"op": "fill", "target": {"selector": "#t"}, "value": "12"}]});
    let failed = browser_run(&stack, json!({"tab": 5, "saveAs": "failed", "items": [
        item, {"steps": [{"op": "fill", "target": {"selector": "#pw"}, "value": "secret"}]}
    ]}));
    assert_eq!(failed["done"], 1, "{failed}");
    assert_eq!(failed["failures"][0]["reason"], "secure_field", "{failed}");
    assert!(failed["notSaved"].as_str().unwrap().contains("all pass"), "{failed}");
    stack.browser.policy.allow_secure_input = true;
    let refused = browser_run(&stack, json!({"tab": 5, "saveAs": "secure", "items": [item]}));
    assert_eq!(refused["done"], 1, "{refused}");
    assert!(refused["notSaved"].as_str().unwrap().contains("password"), "{refused}");
    assert!(!stack.browser.plans_dir.exists());
}

#[test]
fn an_unmatched_or_ambiguous_saved_page_does_not_attach_to_a_tab() {
    let stack = stack("page-match", page());
    let saved = browser_run(&stack, json!({"tab": 5, "saveAs": "match", "items": [
        {"steps": [{"op": "activate"}]}
    ]}));
    assert_eq!(saved["saved"], "match", "{saved}");
    {
        let mut p = stack.page();
        p.url.push_str("elsewhere?q=private");
        p.other_tabs = vec![other(6, "Prefix only", "http://127.0.0.1:8765/copy")];
    }
    let absent = browser_run(&stack, json!({"plan": "match"}));
    assert_eq!(absent["error"], "no_tab", "{absent}");
    let message = absent["message"].as_str().unwrap();
    assert!(message.contains("5 (http://127.0.0.1:8765/elsewhere)") && message.contains("6 ("), "{absent}");
    assert!(!message.contains("private"), "{absent}");
    stack.page().other_tabs = vec![
        other(6, "One", "http://127.0.0.1:8765/?q=private"),
        other(7, "Two", "http://127.0.0.1:8765/#private"),
    ];
    let multiple = browser_run(&stack, json!({"plan": "match"}));
    assert_eq!(multiple["error"], "ambiguous_tab", "{multiple}");
    let message = multiple["message"].as_str().unwrap();
    assert!(message.contains("6 (") && message.contains("7 (") && !message.contains("private"), "{multiple}");
    let p = stack.page();
    assert_eq!(p.count("attach"), 1);
    assert_eq!(p.acts, 1);
}

#[test]
fn a_saved_page_cannot_bypass_browser_tab_policy() {
    let mut p = page();
    p.other_tabs = vec![
        other(6, "Vault", "https://vault.bitwarden.com/"),
        other(7, "Store", "https://chromewebstore.google.com/detail/example"),
    ];
    let stack = stack("page-policy", p);
    std::fs::create_dir_all(&stack.browser.plans_dir).unwrap();
    for (url, expected) in [
        ("https://vault.bitwarden.com/", "forbidden_tab"),
        ("https://chromewebstore.google.com/detail/example", "restricted_tab"),
    ] {
        let contents = json!({"kind": "browser", "tab": url, "items": [
            {"steps": [{"op": "activate"}]}
        ]});
        std::fs::write(stack.browser.plans_dir.join("protected.json"), contents.to_string()).unwrap();
        let result = browser_run(&stack, json!({"plan": "protected"}));
        assert_eq!(result["error"], expected, "{result}");
    }
    let p = stack.page();
    assert_eq!(p.count("attach"), 0);
    assert_eq!(p.acts, 0);
}

#[test]
fn browser_replay_refuses_a_desktop_plan_before_contacting_the_relay() {
    let stack = stack("desktop-plan", page());
    std::fs::create_dir_all(&stack.browser.plans_dir).unwrap();
    std::fs::write(stack.browser.plans_dir.join("legacy.json"), r#"{"app":"Ledger","items":[]}"#).unwrap();
    stack.hub.extension_closed();
    let error = browser_run(&stack, json!({"plan": "legacy"}));
    assert_eq!(error["error"], "invalid_arguments", "{error}");
    assert!(error["message"].as_str().unwrap().contains("use desktop_run"), "{error}");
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
fn a_url_opens_a_new_tab_and_the_plan_runs_there() {
    let mut p = page();
    p.loading = 3;
    let stack = stack("open", p);
    let out = stack.call("browser_run", json!({"url": "https://a.example/book?q=${x}", "items": [
        {"id": 1, "steps": [{"op": "fill", "target": {"selector": "#t"}, "value": "$${name}"}]},
    ]}));
    let report = structured(&out);
    assert_eq!((&report["done"], &report["tab"]), (&json!(1), &json!(105)), "{report}");
    assert_eq!(report["url"], "https://a.example/book?q=${x}");
    assert!(report.get("loading").is_none(), "{report}");
    assert_eq!(stack.page().named("재생 시각(초)").value.as_deref(), Some("${name}"));
    // Nobody has seen this page yet: all of it is shown, not a difference.
    let shown = page_of(&out);
    assert!(shown.starts_with("tab 105 ") && shown.contains("- button \"원본\" [ref=b"), "{shown}");
    stack.wait_for_log("release", 1);
}

#[test]
fn an_empty_plan_only_opens_and_shows_the_page() {
    let mut p = page();
    p.loading = usize::MAX;
    let mut stack = stack("open-empty", p);
    stack.browser.load_wait = Duration::from_millis(20);
    let out = stack.call("browser_run", json!({"url": "https://a.example/", "items": []}));
    let report = structured(&out);
    assert_eq!((&report["total"], &report["tab"], &report["loading"]), (&json!(0), &json!(105), &json!(true)), "{report}");
    assert!(page_of(&out).contains("[ref=b") && !out.is_error);
    assert_eq!(stack.page().acts, 0);
}

#[test]
fn a_failed_plan_leaves_its_new_tab_open() {
    let stack = stack("open-fails", page());
    let out = stack.call("browser_run", json!({"url": "https://a.example/", "stopOnMismatch": true, "close": true, "items": [
        {"id": 1, "steps": [{"op": "click", "target": {"selector": "#none"}}]}, {"id": 2},
    ]}));
    let report = structured(&out);
    assert_eq!((&report["failures"][0]["reason"], &report["notRun"], &report["tab"]), (&json!("not_found"), &json!(1), &json!(105)));
    assert_eq!(report["closed"], false);
    let out = stack.call("browser_run", json!({"tab": 105, "items": [{"steps": [{"op": "click", "target": {"selector": "#m-orig"}}]}]}));
    assert_eq!(structured(&out)["done"], 1);
}

#[test]
fn an_owned_tab_can_be_reused_and_closed_after_reading_the_new_page() {
    let stack = stack("reuse-close", page());
    let opened = browser_run(&stack, json!({"url": "https://a.example/", "items": []}));
    let id = &opened["tab"];
    let out = stack.call("browser_run", json!({"tab": id, "url": "https://a.example/#next", "close": true, "items": [
        {"steps": [{"op": "click", "target": {"selector": "#m-removed"}}]},
    ]}));
    let report = structured(&out);
    assert_eq!(report["tab"], *id);
    assert_eq!(report["url"], "https://a.example/#next");
    assert_eq!(report["closed"], true);
    assert_eq!(report["done"], 1);
    assert!(page_of(&out).contains("- button \"제거 결과\"") && page_of(&out).contains("(pressed)"), "{}", page_of(&out));
    let page = stack.page();
    assert!(page.closed);
    assert_eq!(page.count("open:"), 1);
    assert_eq!(page.count("navigate:"), 1);
    let read = page.log.iter().rposition(|s| s == "snapshot").unwrap();
    let closed = page.log.iter().position(|s| s == "close").unwrap();
    assert!(read < closed, "{:?}", page.log);
}

#[test]
fn even_another_sessions_owned_tab_can_be_closed_without_reading_it() {
    let mut p = page();
    p.own = Some(true);
    let stack = stack("empty-close", p);
    let out = stack.call("browser_run", json!({"tab": 5, "close": true, "items": []}));
    assert_eq!(structured(&out)["closed"], true);
    assert_eq!(out.content.len(), 1);
    let p = stack.page();
    assert!(p.closed);
    assert_eq!(p.count("snapshot"), 0);
    assert_eq!(p.count("attach"), 0);
}

#[test]
fn closing_a_new_tab_keeps_the_page_in_the_result() {
    let stack = stack("new-close", page());
    let out = stack.call("browser_run", json!({"url": "https://a.example/", "close": true, "items": []}));
    assert_eq!(structured(&out)["closed"], true);
    assert!(page_of(&out).contains("[ref=b"));
    assert!(stack.page().closed);
}

#[test]
fn close_failure_keeps_a_successful_plan_and_its_page() {
    let mut p = page();
    p.own = Some(true);
    p.close_error = Some(crate::browser::protocol::RemoteError::new("unsaved_changes", "the page asks to stay"));
    let stack = stack("close-refused", p);
    let out = stack.call("browser_run", json!({"tab": 5, "close": true, "items": [
        {"steps": [{"op": "click", "target": {"selector": "#m-removed"}}]},
    ]}));
    let report = structured(&out);
    assert!(!out.is_error);
    assert_eq!(report["done"], 1);
    assert_eq!(report["closed"], false);
    assert_eq!(report["notClosed"], "unsaved_changes");
    assert!(page_of(&out).contains("(pressed)"));
    assert!(!stack.page().closed);
}

#[test]
fn a_stopped_run_never_closes_its_tab() {
    let mut p = page();
    p.own = Some(true);
    p.detach_after_acts = Some((1, "canceled_by_user".into()));
    let stack = stack("close-stopped", p);
    let out = stack.call("browser_run", json!({"tab": 5, "close": true, "items": [
        {"steps": [{"op": "click", "target": {"selector": "#m-removed"}}, {"op": "click", "target": {"selector": "#m-orig"}}]},
    ]}));
    let report = structured(&out);
    assert!(out.is_error);
    assert_eq!(report["stopped"]["reason"], "user_abort");
    assert_eq!(report["closed"], false);
    assert_eq!(stack.page().count("close"), 0);
}

#[test]
fn changing_a_user_tab_or_a_tab_with_unknown_ownership_sends_no_action() {
    for (name, own, code) in [
        ("user-tab", Some(false), "not_own_tab"),
        ("unknown-owner", None, "extension_outdated"),
    ] {
        let mut p = page();
        p.own = own;
        let stack = stack(name, p);
        for change in [json!({"url": "https://a.example/"}), json!({"close": true})] {
            let mut args = json!({"tab": 5, "items": [{"steps": [{"op": "click", "target": {"selector": "#m-orig"}}]}]});
            args.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
            assert_eq!(error_code(&stack.call("browser_run", args)), code);
        }
        if own.is_none() {
            let out = stack.call("browser_run", json!({"url": "https://a.example/", "close": true, "items": [{}]}));
            assert_eq!(error_code(&out), code);
        }
        assert!(stack.page().log.is_empty());
        assert_eq!(browser_run(&stack, json!({"tab": 5, "items": [{"steps": [{"op": "click", "target": {"selector": "#m-orig"}}]}]}))["done"], 1);
    }
}

#[test]
fn tab_lists_distinguish_this_session_from_other_sessions() {
    let mut p = page();
    let mut another = other(6, "Earlier", "https://earlier.example/");
    another["own"] = json!(true);
    p.other_tabs.push(another);
    let stack = stack("opened-by", p);
    let first = browser_run(&stack, json!({"url": "https://a.example/", "items": []}));
    assert!(first.get("openTabs").is_none());
    let next = browser_run(&stack, json!({"url": "https://b.example/", "items": []}));
    assert_eq!(next["openTabs"], json!([first["tab"]]));
    let tabs = structured(&stack.call("browser_tabs", json!({})));
    let row = |id| tabs["tabs"].as_array().unwrap().iter().find(|t| t["tab"] == id).unwrap();
    assert_eq!(row(json!(6))["openedBy"], "another session");
    assert_eq!(row(first["tab"].clone())["openedBy"], "this session");
    assert_eq!(row(next["tab"].clone())["openedBy"], "this session");
    assert!(row(json!(5)).get("openedBy").is_none());
}

#[test]
fn url_and_close_conflicts_are_refused_before_contacting_the_relay() {
    let stack = stack("tab-argument-conflicts", page());
    stack.hub.extension_closed();
    for (args, field) in [
        (json!({"tab": 5, "url": "https://a.example/", "saveAs": "one", "items": []}), "saveAs"),
        (json!({"tab": 5, "close": true, "saveAs": "one", "items": []}), "close"),
        (json!({"url": "https://a.example/", "plan": "one"}), "url"),
        (json!({"close": true, "plan": "one"}), "close"),
        (json!({"tab": 5, "close": 1, "items": []}), "close"),
    ] {
        let out = stack.call("browser_run", args);
        assert_eq!(error_code(&out), "invalid_arguments");
        assert!(text(&out).contains(field));
    }
    // Clients that fill in defaults send close: false along with anything.
    for args in [json!({"tab": 5, "close": false, "saveAs": "one", "items": [{}]}), json!({"close": false, "plan": "one"})] {
        assert_ne!(error_code(&stack.call("browser_run", args)), "invalid_arguments");
    }
}

#[test]
fn reusing_a_tab_checks_the_canonical_address_and_where_it_lands() {
    let mut p = page();
    p.own = Some(true);
    p.canonical = Some("https://vault.bitwarden.com/");
    let stack = stack("reuse-policy", p);
    let navigate = |url| stack.call("browser_run", json!({"tab": 5, "url": url, "items": [
        {"steps": [{"op": "click", "target": {"selector": "#m-orig"}}]}
    ]}));
    assert_eq!(error_code(&navigate("https://vault.bitwarden.com/")), "forbidden_tab");
    assert!(stack.page().log.is_empty());
    assert_eq!(error_code(&navigate("https://vault%2Ebitwarden.com/")), "forbidden_tab");
    {
        let mut p = stack.page();
        assert_eq!(p.count("navigate:"), 1);
        assert_eq!(p.url, "http://127.0.0.1:8765/");
        p.canonical = None;
        p.after_open = Some(|p| p.url = "https://vault.bitwarden.com/".into());
    }
    assert_eq!(error_code(&navigate("https://a.example/")), "forbidden_tab");
    let p = stack.page();
    assert_eq!(p.count("attach"), 0);
    assert_eq!(p.acts, 0);
}

#[test]
fn what_may_not_be_opened_is_refused_before_a_tab_opens() {
    let mut p = page();
    p.canonical = Some("https://vault.bitwarden.com/");
    let stack = stack("open-refused", p);
    let run = |url: &str| error_code(&stack.call("browser_run", json!({"url": url, "items": []})));
    assert_eq!(run("https://my.1password.com/"), "forbidden_tab");
    assert_eq!(stack.page().count("open"), 0);
    // Chrome reads this as an address that is off limits.
    assert_eq!(run("https://vault%2Ebitwarden.com/"), "forbidden_tab");
    assert_eq!(stack.page().tab, 5);
    stack.page().canonical = Some("https://me@a.example/");
    assert_eq!(run("https:///me@a.example/"), "invalid_arguments");
    assert_eq!(stack.page().tab, 5);
    stack.page().canonical = Some("https://a.example/");
    assert!(!stack.call("browser_run", json!({"url": "HTTPS://A.example", "items": []})).is_error);
    assert_eq!(stack.page().url, "https://a.example/");
}

#[test]
fn a_page_that_leads_off_limits_is_neither_read_nor_operated() {
    let mut p = page();
    p.after_open = Some(|p| p.url = "https://vault.bitwarden.com/".into());
    let stack = stack("open-redirect", p);
    let out = stack.call("browser_run", json!({"url": "https://a.example/", "items": [{"steps": [{"op": "click", "target": {"selector": "#m-orig"}}]}]}));
    assert_eq!(error_code(&out), "forbidden_tab");
    assert!(text(&out).contains("tab 105, which stays open"), "{}", text(&out));
    let p = stack.page();
    assert_eq!((p.count("attach"), p.acts), (0, 0));
}

#[test]
fn an_extension_from_before_a_method_says_to_reload_it() {
    let mut p = page();
    p.old = true;
    let stack = stack("old-extension", p);
    for (tool, args) in [
        ("browser_run", json!({"url": "https://a.example/", "items": []})),
        ("browser_screenshot", json!({"tab": 5})),
    ] {
        let out = stack.call(tool, args);
        assert_eq!(error_code(&out), "extension_outdated");
        assert!(text(&out).contains("chrome://extensions"));
    }
    let host = tool_error(RelayError::Remote(crate::browser::protocol::RemoteError::new("bad_request", "unknown method 'open'")));
    assert_eq!(host.code, "extension_outdated");
}

/// A picture whose pixels tell where they are, and do not compress to nothing.
fn picture(width: u32, height: u32) -> Vec<u8> {
    let rgba = (0..height).flat_map(|y| (0..width).flat_map(move |x| [x as u8, y as u8, (x * y * 31) as u8, 255])).collect();
    crate::image::Pixels::new(width, height, rgba).unwrap().to_png().unwrap()
}

fn image(out: &ToolOutput) -> crate::image::Pixels {
    let Content::Image { data, .. } = &out.content[0] else { panic!("expected an image") };
    crate::image::Pixels::from_png(data).unwrap()
}

#[test]
fn a_screenshot_arrives_in_parts_and_is_shrunk_to_the_limits() {
    let mut p = page();
    p.shot = (picture(200, 100), json!({"width": 200, "height": 100}));
    let stack = stack("shot", p);
    let out = stack.call("browser_screenshot", json!({"tab": 5}));
    assert!(matches!(&out.content[0], Content::Image { data, .. } if *data == stack.page().shot.0), "passed on as it is");
    assert!(stack.page().count("part") > 1);
    let line = |out: &ToolOutput| match &out.content[1] { Content::Text(t) => t.clone(), _ => panic!("expected text") };
    assert_eq!(line(&out), "tab 5 · url http://127.0.0.1:8765/ · 200x100 px");
    let out = stack.call("browser_screenshot", json!({"tab": 5, "maxWidth": 50}));
    assert_eq!((image(&out).width, image(&out).height), (50, 25));
    assert!(line(&out).contains("shrunk from 200x100"), "{}", line(&out));
    stack.call("browser_screenshot", json!({"tab": 5, "fullPage": true}));
    let asked = stack.page().log.iter().rfind(|l| l.starts_with("screenshot:")).unwrap().clone();
    assert!(asked.contains("\"fullPage\":true") && asked.contains("\"maxHeight\":2000"), "{asked}");
    stack.wait_for_log("release", 3);
}

#[test]
fn a_screenshot_of_an_element_is_cut_out_in_device_pixels_and_can_be_saved() {
    let mut p = page();
    p.shot = (picture(200, 100), json!({
        "width": 20, "height": 10, "pixelRatio": 2, "crop": {"x": 10, "y": 5, "width": 20, "height": 10}
    }));
    let stack = stack("shot-target", p);
    let tree = text(&stack.call("browser_observe", json!({"tab": 5})));
    let reference = tree.lines().find(|l| l.contains("\"제거 결과\"")).unwrap().split_once("[ref=").unwrap().1.split_once(']').unwrap().0;
    let path = stack.socket.with_file_name("button.png");
    let args = json!({"tab": 5, "target": {"ref": reference}, "saveTo": path});
    let out = stack.call("browser_screenshot", args.clone());
    let cut = image(&out);
    assert_eq!((cut.width, cut.height, &cut.rgba[..2]), (40, 20, &[20, 10][..]));
    assert_eq!(out.structured.as_ref().unwrap()["path"], json!(path));
    assert_eq!(crate::image::Pixels::from_png(&std::fs::read(&path).unwrap()).unwrap(), cut);
    let asked = stack.page().log.iter().rfind(|l| l.starts_with("screenshot:")).unwrap().clone();
    assert!(asked.contains("\"backend\":7") && asked.contains("\"role\":\"button\""), "{asked}");
    assert_eq!(error_code(&stack.call("browser_screenshot", args)), "file_exists");
    std::fs::remove_file(&path).unwrap();
    let out = stack.call("browser_screenshot", json!({"tab": 5, "saveTo": path, "image": false}));
    assert_eq!((out.content.len(), structured(&out)["width"].clone()), (1, json!(40)));
    let missing = stack.call("browser_screenshot", json!({"tab": 5, "target": {"selector": "#none"}}));
    assert_eq!(error_code(&missing), "not_found");
}

#[test]
fn no_picture_leaves_a_page_that_is_off_limits() {
    let mut p = page();
    p.other_tabs = vec![other(6, "Vault", "https://vault.bitwarden.com/")];
    p.shot = (picture(20, 10), json!({"urls": ["https://vault.bitwarden.com/", "http://127.0.0.1:8765/"]}));
    let stack = stack("shot-vault", p);
    assert_eq!(error_code(&stack.call("browser_screenshot", json!({"tab": 6}))), "forbidden_tab");
    assert_eq!(stack.page().count("attach"), 0);
    let path = stack.socket.with_file_name("vault.png");
    for urls in [["https://vault.bitwarden.com/", "http://a/"], ["http://a/", "https://vault.bitwarden.com/"]] {
        stack.page().shot.1["urls"] = json!(urls);
        let out = stack.call("browser_screenshot", json!({"tab": 5, "saveTo": path}));
        assert_eq!(error_code(&out), "forbidden_tab");
        assert!(!path.exists());
    }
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
    assert_eq!(out.content.len(), 1, "a halted run does not read on");
}

#[test]
fn bad_arguments_are_reported_before_anything_is_contacted() {
    let browser = Browser::new(Client::new("/nonexistent/relay.sock"));
    for (tool, args, needle) in [
        ("browser_run", json!({"items": []}), "tab: required"),
        ("browser_run", json!({"tab": 1}), "items"),
        ("browser_run", json!({"items": []}), "or url"),
        ("browser_run", json!({"tab": true, "url": "https://a.example/", "items": []}), "tab:"),
        ("browser_run", json!({"url": "https://a.example/", "items": [], "saveAs": "x"}), "saveAs"),
        ("browser_run", json!({"url": "https://a.example/"}), "items"),
        ("browser_run", json!({"url": "file:///etc/passwd", "items": []}), "http"),
        ("browser_run", json!({"url": "https://me:pw@a.example/", "items": []}), "password"),
        ("browser_run", json!({"plan": "x", "url": "https://a.example/"}), "url: not allowed"),
        ("browser_screenshot", json!({}), "tab: required"),
        ("browser_screenshot", json!({"tab": 1, "fullPage": true, "target": {"selector": "a"}}), "not both"),
        ("browser_screenshot", json!({"tab": 1, "saveTo": "a.png"}), "absolute"),
        ("browser_screenshot", json!({"tab": 1, "saveTo": "/a.jpg"}), ".png"),
        ("browser_screenshot", json!({"tab": 1, "image": false}), "saveTo"),
        ("browser_screenshot", json!({"tab": 1, "maxWidth": 0}), "maxWidth"),
        ("browser_screenshot", json!({"tab": 1, "format": "jpeg"}), "unknown argument"),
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
