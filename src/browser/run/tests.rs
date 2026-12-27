//! Plans run against a model of a page that answers like the extension does.

use serde_json::json;

use super::*;
use crate::browser::fake::{node, page, FakePage, TAB};
use crate::browser::plan::parse_run_args;

fn cfg() -> RunConfig {
    RunConfig {
        default_settle: Duration::from_millis(100),
        poll_interval: Duration::from_millis(5),
        snapshot_max_nodes: 6000,
        call_timeout: Duration::from_secs(5),
        page_quiet: Duration::from_millis(5),
        page_limit: Duration::from_millis(100),
        page_timeout: Duration::from_secs(5),
    }
}

fn execute(page: &mut FakePage, plan: Value) -> RunReport {
    execute_with(page, plan, &CancelToken::new())
}

fn execute_with(page: &mut FakePage, plan: Value, cancel: &CancelToken) -> RunReport {
    let args = parse_run_args(&plan, Some(Path::new("/home/me"))).expect("a valid plan");
    let refs = Mutex::new(RefTable::default());
    run(page, &refs, TAB, &args, cancel, &cfg())
}

fn temp_file(name: &str) -> String {
    let dir = std::env::temp_dir().join(format!("a11y-run-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, b"video").unwrap();
    path.display().to_string()
}

fn only_failure(report: &RunReport) -> &Failure {
    assert_eq!(report.failures.len(), 1, "{report:?}");
    &report.failures[0]
}

#[test]
fn the_media_workflow_runs_as_one_plan_with_one_read_of_the_page() {
    let mut page = page();
    let file = temp_file("clip.mp4");
    let report = execute(
        &mut page,
        json!({"tab": "tester", "items": [{
            "id": "workflow",
            "steps": [
                {"op": "setFiles", "target": {"role": "button", "name": "이미지·영상 열기"}, "files": [file]},
                {"op": "click", "target": {"role": "button", "name": "제거 결과"}},
                {"op": "fill", "target": {"role": "spinbutton", "name": "재생 시각(초)"}, "value": 12},
            ],
            "expect": {"target": {"role": "spinbutton", "name": "재생 시각(초)"}, "equals": "12"}
        }]}),
    );
    assert_eq!((report.done, report.total), (1, 1), "{report:?}");
    assert!(report.failures.is_empty() && report.stopped.is_none());
    assert_eq!(
        page.count("snapshot"),
        1,
        "the page is read once for all targets"
    );
    assert_eq!(page.count("act:"), 3);
    assert_eq!(page.named("제거 결과").pressed, Some(Tri::On));
    assert_eq!(page.named("재생 시각(초)").value.as_deref(), Some("12"));
    assert!(page.nodes.iter().any(|n| n.name == "열린 파일: clip.mp4"));
}

#[test]
fn a_failed_expectation_reports_expected_and_actual_after_the_settle_time() {
    let mut page = page();
    let started = Instant::now();
    let report = execute(
        &mut page,
        json!({"tab": 5, "items": [{
            "id": "x",
            "steps": [{"op": "fill", "target": {"role": "spinbutton"}, "value": 12}],
            "expect": {"target": {"role": "spinbutton"}, "equals": "13"}
        }]}),
    );
    let f = only_failure(&report);
    assert_eq!(f.reason, "expect_mismatch");
    assert_eq!(f.expected.as_deref(), Some("13"));
    assert_eq!(f.actual.as_deref(), Some("12"));
    assert_eq!(f.step, None);
    assert!(
        started.elapsed() >= Duration::from_millis(90),
        "it waited for the settle time"
    );
    assert_eq!(report.done, 0);
}

#[test]
fn a_stale_ref_is_refused_by_the_identity_check_and_nothing_is_sent() {
    let mut page = page();
    // Another run read the page earlier; a reference to the button as it was.
    let refs = Mutex::new(RefTable::default());
    let old = refs
        .lock()
        .unwrap()
        .intern(TAB, 7, "button", Some("제거 결과"));
    page.named("제거 결과").name = "원래대로".to_string();
    let args = parse_run_args(
        &json!({"tab": 5, "items": [{"id": "r", "steps": [{"op": "click", "target": format_ref(old)}]}]}),
        None,
    )
    .unwrap();
    let report = run(&mut page, &refs, TAB, &args, &CancelToken::new(), &cfg());
    let f = only_failure(&report);
    assert_eq!(f.reason, "stale_ref");
    assert_eq!(f.step, Some(0));
    assert_eq!(f.op.as_deref(), Some("click"));
    assert!(
        f.detail.as_deref().unwrap().contains("원래대로"),
        "{:?}",
        f.detail
    );
    assert_eq!(
        page.named("원래대로").pressed,
        Some(Tri::Off),
        "nothing was clicked"
    );
}

#[test]
fn unknown_refs_and_refs_of_another_tab_are_refused_without_a_request() {
    let mut page = page();
    let refs = Mutex::new(RefTable::default());
    let foreign = refs
        .lock()
        .unwrap()
        .intern(9, 7, "button", Some("제거 결과"));
    let args = parse_run_args(
        &json!({"tab": 5, "items": [
            {"id": "unknown", "steps": [{"op": "click", "target": "b999"}]},
            {"id": "foreign", "steps": [{"op": "click", "target": format_ref(foreign)}]},
        ]}),
        None,
    )
    .unwrap();
    let report = run(&mut page, &refs, TAB, &args, &CancelToken::new(), &cfg());
    let reasons: Vec<&str> = report.failures.iter().map(|f| f.reason.as_str()).collect();
    assert_eq!(reasons, ["unknown_ref", "wrong_tab"]);
    assert_eq!(page.count("act:"), 0);
}

#[test]
fn a_query_target_is_looked_up_again_when_the_page_was_redrawn() {
    let mut page = page();
    page.redraw_on_next_act = true;
    let report = execute(
        &mut page,
        json!({"tab": 5, "items": [{"id": "c", "steps": [
            {"op": "click", "target": {"role": "button", "name": "제거 결과"}}
        ]}]}),
    );
    assert_eq!(report.done, 1, "{report:?}");
    assert_eq!(
        page.count("snapshot"),
        2,
        "the second read finds the new node ids"
    );
    assert_eq!(page.named("제거 결과").pressed, Some(Tri::On));
}

#[test]
fn a_target_that_is_not_there_or_not_unique_fails_the_item_with_candidates() {
    let mut page = page();
    page.nodes.push(node(12, Some(0), "button", "확인", "ok1"));
    page.nodes.push(node(13, Some(0), "button", "확인", "ok2"));
    let report = execute(
        &mut page,
        json!({"tab": 5, "items": [
            {"id": "twice", "steps": [{"op": "click", "target": {"role": "button", "name": "확인"}}]},
            {"id": "never", "steps": [{"op": "click", "target": {"role": "button", "name": "없는 버튼"}}]},
        ]}),
    );
    assert_eq!(report.failures.len(), 2, "{report:?}");
    assert_eq!(report.failures[0].reason, "ambiguous");
    let detail = report.failures[0].detail.as_deref().unwrap();
    assert!(
        detail.contains("2 elements match") && detail.contains("button \"확인\""),
        "{detail}"
    );
    let candidates = regex::Regex::new(r#"\bb\d+ button "확인""#).unwrap();
    assert_eq!(
        candidates.find_iter(detail).count(),
        2,
        "both candidates are named with the ref that picks them: {detail}"
    );
    assert_eq!(report.failures[1].reason, "not_found");
    assert_eq!(page.count("act:"), 0);
}

#[test]
fn disabled_and_obscured_targets_fail_with_the_extensions_reason() {
    let mut page = page();
    let report = execute(
        &mut page,
        json!({"tab": 5, "items": [
            {"id": "d", "steps": [{"op": "click", "target": {"role": "button", "name": "비활성 버튼"}}]},
        ]}),
    );
    assert_eq!(only_failure(&report).reason, "disabled");

    let mut page = page_with_act_error(RemoteError::new("obscured", "covered by a dialog"));
    let report = execute(
        &mut page,
        json!({"tab": 5, "items": [
            {"id": "o", "steps": [{"op": "click", "target": {"role": "button", "name": "원본"}}]},
        ]}),
    );
    let f = only_failure(&report);
    assert_eq!(f.reason, "obscured");
    assert!(f.detail.as_deref().unwrap().contains("covered by a dialog"));
}

fn page_with_act_error(error: RemoteError) -> FakePage {
    let mut p = page();
    p.act_error = Some(error);
    p
}

#[test]
fn password_fields_are_neither_written_nor_read() {
    let mut page = page();
    let report = execute(
        &mut page,
        json!({"tab": 5, "items": [
            {"id": "write", "steps": [{"op": "fill", "target": {"role": "password", "name": "비밀번호"}, "value": "x"}]},
            {"id": "read", "expect": {"target": {"role": "securetextfield", "name": "비밀번호"}, "equals": "x"}},
        ]}),
    );
    let reasons: Vec<&str> = report.failures.iter().map(|f| f.reason.as_str()).collect();
    assert_eq!(reasons, ["secure_field", "secure_field"], "{report:?}");
    assert_eq!(page.count("act:"), 0, "nothing was sent to the field");
    assert!(
        report
            .failures
            .iter()
            .all(|f| !format!("{f:?}").contains('•')),
        "no value leaks into the report"
    );
}

#[test]
fn stop_on_mismatch_leaves_the_rest_unrun() {
    let mut page = page();
    let plan = |stop: bool| {
        json!({"tab": 5, "stopOnMismatch": stop, "items": [
            {"id": "bad", "steps": [{"op": "click", "target": {"role": "button", "name": "없음"}}]},
            {"id": "good", "steps": [{"op": "click", "target": {"role": "button", "name": "제거 결과"}}]},
        ]})
    };
    let report = execute(&mut page, plan(true));
    assert_eq!((report.done, report.failures.len()), (0, 1));
    assert_eq!(report.to_json()["notRun"], 1);
    let report = execute(&mut page, plan(false));
    assert_eq!((report.done, report.failures.len()), (1, 1));
    assert!(report.to_json().get("notRun").is_none());
}

#[test]
fn a_detached_debugger_stops_the_run_and_says_what_did_not_run() {
    let mut page = page();
    page.detach_after_acts = Some((1, "canceled_by_user".into()));
    let report = execute(
        &mut page,
        json!({"tab": 5, "items": [
            {"id": "a", "steps": [{"op": "click", "target": {"role": "button", "name": "제거 결과"}}]},
            {"id": "b", "steps": [{"op": "click", "target": {"role": "button", "name": "원본"}}]},
            {"id": "c", "steps": [{"op": "click", "target": {"role": "button", "name": "원본"}}]},
        ]}),
    );
    let stopped = report.stopped.as_ref().expect("the run stopped");
    assert_eq!(stopped.reason, StopReason::UserAbort);
    assert_eq!(stopped.item, Some(json!("b")));
    assert_eq!(report.done, 1);
    let json = report.to_json();
    assert_eq!(json["stopped"]["reason"], "user_abort");
    assert_eq!(json["notRun"], 2);
    assert_eq!(
        page.count("act:"),
        1,
        "nothing was sent after the user cancelled"
    );
}

#[test]
fn a_closed_tab_or_a_lost_extension_stops_the_run() {
    for (error, reason) in [
        (
            RemoteError::new("no_such_tab", "gone"),
            StopReason::TabClosed,
        ),
        (
            RemoteError::new("extension_disconnected", "gone"),
            StopReason::ExtensionDisconnected,
        ),
        (
            {
                let mut e = RemoteError::new("debugger_detached", "detached");
                e.detail = Some(json!({"reason": "replaced_with_devtools"}));
                e
            },
            StopReason::Detached,
        ),
    ] {
        let mut page = page_with_act_error(error);
        let report = execute(
            &mut page,
            json!({"tab": 5, "items": [
                {"id": "a", "steps": [{"op": "click", "target": {"role": "button", "name": "원본"}}]},
                {"id": "b", "steps": [{"op": "click", "target": {"role": "button", "name": "원본"}}]},
            ]}),
        );
        assert_eq!(report.stopped.as_ref().unwrap().reason, reason);
        assert_eq!(page.count("act:"), 1);
    }
}

#[test]
fn a_tab_that_moves_to_a_password_manager_stops_the_run() {
    fn leave(page: &mut FakePage) {
        page.url = "https://vault.bitwarden.com/#/vault".into();
    }
    let click = json!({"op": "click", "target": {"role": "button", "name": "제거 결과"}});
    // Whatever comes next, by whatever kind of target, sends and reports nothing.
    for (next, requests) in [
        (json!({"steps": [{"op": "click", "target": {"role": "button", "name": "원본"}}]}), 0),
        (json!({"steps": [{"op": "fill", "target": {"selector": "#t"}, "value": 1}]}), 1),
        (json!({"steps": [{"op": "type", "text": "x"}]}), 0),
        (json!({"steps": [{"op": "key", "key": "Enter"}]}), 0),
        (json!({"steps": [{"op": "wait", "until": {"target": {"selector": "#t"}, "state": "gone"}}]}), 1),
        (json!({"expect": {"target": {"selector": "#t"}, "equals": "x"}}), 1),
    ] {
        let mut page = page();
        page.after_act = Some(leave);
        let report = execute(
            &mut page,
            json!({"tab": 5, "items": [{"id": "a", "steps": [click]}, next, {"id": "c", "steps": [click]}]}),
        );
        assert_eq!(report.stopped.as_ref().expect("the run stopped").reason, StopReason::ForbiddenTab, "{next}");
        assert_eq!((report.done, report.failures.len()), (1, 0), "{next}");
        assert_eq!(page.count("act:"), 1, "{next}: {:?}", page.log);
        assert_eq!(page.count("query"), requests, "{next}: {:?}", page.log);
        let json = report.to_json();
        assert_eq!(json["stopped"]["reason"], "forbidden_tab");
        assert_eq!(json["notRun"], 2);
    }
}

#[test]
fn cancelling_stops_before_the_next_step() {
    let cancel = CancelToken::new();
    let mut page = page();
    let trigger = cancel.clone();
    page.on_act = Some(Box::new(move || trigger.cancel()));
    let report = execute_with(
        &mut page,
        json!({"tab": 5, "items": [{"id": "a", "steps": [
            {"op": "click", "target": {"role": "button", "name": "제거 결과"}},
            {"op": "click", "target": {"role": "button", "name": "원본"}},
        ]}]}),
        &cancel,
    );
    assert_eq!(
        report.stopped.as_ref().unwrap().reason,
        StopReason::Cancelled
    );
    assert_eq!(report.stopped.as_ref().unwrap().step, Some(1));
    assert_eq!(page.count("act:"), 1);
}

#[test]
fn waits_poll_until_the_condition_holds_or_time_runs_out() {
    let mut page = page();
    page.press_after_reads = Some(3);
    let report = execute(
        &mut page,
        json!({"tab": 5, "items": [{"id": "w", "steps": [
            {"op": "wait", "until": {"target": {"role": "button", "name": "제거 결과"}, "state": "pressed"}, "timeoutMs": 2000}
        ]}]}),
    );
    assert_eq!(report.done, 1, "{report:?}");
    assert!(page.reads >= 4, "it read the button until it was pressed");

    let mut page = crate::browser::fake::page();
    let report = execute(
        &mut page,
        json!({"tab": 5, "items": [{"id": "w", "steps": [
            {"op": "wait", "until": {"target": {"role": "button", "name": "제거 결과"}, "state": "pressed"}, "timeoutMs": 60}
        ]}]}),
    );
    let f = only_failure(&report);
    assert_eq!(f.reason, "wait_timeout");
    assert_eq!(f.step, Some(0));
    assert_eq!(f.expected.as_deref(), Some("pressed"));
    assert_eq!(f.actual.as_deref(), Some("unpressed, enabled"));
}

#[test]
fn text_conditions_look_at_the_value_or_the_name() {
    let mut page = page();
    let report = execute(
        &mut page,
        json!({"tab": 5, "items": [
            {"id": "name", "expect": {"target": {"role": "statictext"}, "contains": "파일 없음"}},
            {"id": "re", "expect": {"target": {"role": "spinbutton"}, "pattern": "^0$"}},
            {"id": "bad", "expect": {"target": {"role": "statictext"}, "contains": "클립"}},
        ]}),
    );
    assert_eq!(report.done, 2, "{report:?}");
    let f = only_failure(&report);
    assert_eq!(f.id, json!("bad"));
    assert_eq!(f.expected.as_deref(), Some("contains \"클립\""));
    assert_eq!(f.actual.as_deref(), Some("열린 파일 없음"));
}

#[test]
fn exists_and_gone_conditions_look_for_the_element_itself() {
    let mut page = page();
    let report = execute(
        &mut page,
        json!({"tab": 5, "items": [
            {"id": "there", "expect": {"target": {"role": "button", "name": "원본"}, "state": "exists"}},
            {"id": "absent", "expect": {"target": {"role": "button", "name": "없음"}, "state": "gone"}},
            {"id": "never-there", "expect": {"target": {"role": "button", "name": "없음"}, "state": "exists"}},
            {"id": "still-there", "expect": {"target": {"role": "button", "name": "원본"}, "state": "gone"}},
        ]}),
    );
    assert_eq!(report.done, 2, "{report:?}");
    let reasons: Vec<(&str, Option<&str>)> = report
        .failures
        .iter()
        .map(|f| (f.reason.as_str(), f.actual.as_deref()))
        .collect();
    assert_eq!(
        reasons[0],
        ("expect_mismatch", Some("absent")),
        "{reasons:?}"
    );
    assert_eq!(reasons[1].0, "expect_mismatch");
    assert!(reasons[1].1.unwrap().starts_with("present"), "{reasons:?}");
}

#[test]
fn selector_targets_name_one_element_and_report_the_count_otherwise() {
    let mut page = page();
    let report = execute(
        &mut page,
        json!({"tab": 5, "items": [
            {"id": "one", "steps": [{"op": "fill", "target": {"selector": "#t"}, "value": "7.5"}],
             "expect": {"target": {"selector": "#t"}, "equals": "7.5"}},
            {"id": "many", "steps": [{"op": "click", "target": {"selector": ".any-button"}}]},
            {"id": "none", "steps": [{"op": "click", "target": {"selector": "#nothing"}}]},
        ]}),
    );
    assert_eq!(report.done, 1, "{report:?}");
    assert_eq!(report.failures[0].reason, "ambiguous");
    assert!(report.failures[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("4 elements match"));
    assert_eq!(report.failures[1].reason, "not_found");
    assert_eq!(
        page.count("snapshot"),
        0,
        "selectors do not read the whole page"
    );
    // No identity is sent for a selector: the selector is the identity.
    assert!(page.log.iter().any(|l| l == "act:fill:8"));
}

#[test]
fn a_file_that_does_not_exist_fails_before_anything_is_sent() {
    let mut page = page();
    let report = execute(
        &mut page,
        json!({"tab": 5, "items": [{"id": "f", "steps": [
            {"op": "setFiles", "target": {"role": "button", "name": "이미지·영상 열기"}, "files": ["/no/such/file.mp4"]}
        ]}]}),
    );
    let f = only_failure(&report);
    assert_eq!(f.reason, "file_not_found");
    assert!(f.detail.as_deref().unwrap().contains("/no/such/file.mp4"));
    assert_eq!(page.count("act:"), 0);
}

#[test]
fn type_and_key_without_a_target_go_to_the_focused_element() {
    let mut page = page();
    let report = execute(
        &mut page,
        json!({"tab": 5, "items": [{"id": "k", "steps": [
            {"op": "activate"},
            {"op": "type", "text": "hello"},
            {"op": "key", "key": "Enter"},
        ]}]}),
    );
    assert_eq!(report.done, 1, "{report:?}");
    assert_eq!(page.log, ["act:activate:-", "act:type:-", "act:key:-"]);
}

#[test]
fn a_request_that_times_out_fails_the_item_as_busy() {
    struct Slow;
    impl Relay for Slow {
        fn call(&mut self, _: &str, _: Value, _: Duration) -> Result<Value, RelayError> {
            Err(RelayError::Timeout(
                "snapshot got no answer within 30 s".into(),
            ))
        }
        fn poll_event(&mut self) -> Option<RelayEvent> {
            None
        }
    }
    let args = parse_run_args(
        &json!({"tab": 5, "items": [{"id": "t", "steps": [{"op": "click", "target": {"role": "button", "name": "x"}}]}]}),
        None,
    )
    .unwrap();
    let refs = Mutex::new(RefTable::default());
    let report = run(&mut Slow, &refs, TAB, &args, &CancelToken::new(), &cfg());
    assert_eq!(only_failure(&report).reason, "app_busy");
}

#[test]
fn the_report_lists_only_what_failed() {
    let mut report = RunReport::new(5, 3);
    report.done = 2;
    report.failures.push(Failure {
        id: json!("x"),
        step: Some(1),
        op: Some("click".into()),
        reason: "obscured".into(),
        expected: None,
        actual: None,
        detail: Some("covered".into()),
    });
    let v = report.to_json();
    assert_eq!(v["tab"], 5);
    assert_eq!(
        (v["done"].clone(), v["total"].clone()),
        (json!(2), json!(3))
    );
    assert_eq!(v["failures"][0]["step"], 1);
    assert_eq!(v["failures"][0]["op"], "click");
    assert!(v.get("notRun").is_none() && v.get("stopped").is_none());
}
