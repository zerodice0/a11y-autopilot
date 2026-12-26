//! Engine behaviour against the in-memory backend.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

use super::plan::parse_run_args;
use super::*;
use crate::backend::fake::{FakeBackend, FakeEl, FakeState};
use crate::backend::{
    ActionKind, AppInfo, Capabilities, Capture, CaptureRequest, Change, Check, Children,
    DisplayInfo, InputGuard, InsertAt, Interruption, Rect, Reports, TakeoverErrorKind, ValueArg,
    WindowState,
};
use crate::cancel::CancelToken;
use crate::lock::InputLock;

fn engine(fake: FakeBackend, name: &str) -> Engine<FakeBackend> {
    engine_with(fake, name, |_| {})
}

fn engine_with(
    fake: FakeBackend,
    name: &str,
    tweak: impl FnOnce(&mut EngineConfig),
) -> Engine<FakeBackend> {
    let mut cfg = EngineConfig {
        lock_path: std::env::temp_dir()
            .join(format!("dax-engine-test-{}-{name}", std::process::id()))
            .join("input.lock"),
        lock_timeout: Duration::from_millis(200),
        default_settle: Duration::from_millis(100),
        poll_interval: Duration::from_millis(2),
        ..EngineConfig::default()
    };
    tweak(&mut cfg);
    Engine::new(fake, cfg)
}

/// The `eN` reference printed on the first line of `tree` that contains `needle`.
fn ref_of(tree: &str, needle: &str) -> String {
    tree.lines()
        .find(|l| l.contains(needle))
        .and_then(|l| l.split("[ref=").nth(1))
        .and_then(|s| s.split(']').next())
        .unwrap_or_else(|| panic!("no line with {needle} in:\n{tree}"))
        .to_string()
}

/// Window with a display and a few buttons. Returns (window, display, buttons).
struct Calc {
    window: usize,
    display: usize,
    plus: usize,
    other: usize,
}

fn calc(fake: &FakeBackend) -> Calc {
    let window = fake.add_app_window(
        "Calculator",
        Some("com.apple.calculator"),
        "Calculator",
        "Calculator",
    );
    fake.with(|s| {
        let group = s.add_node(Some(window), "group", None);
        let display = s.add_node(Some(group), "statictext", Some("Display"));
        s.nodes[display].value = Some("0".into());
        let plus = s.add_button(group, "plus");
        let other = s.add_button(group, "other");
        Calc {
            window,
            display,
            plus,
            other,
        }
    })
}

/// Pressing `plus` increments the display.
fn make_counter(fake: &FakeBackend, c: &Calc) {
    let (display, plus) = (c.display, c.plus);
    fake.on_perform(move |s: &mut FakeState, node, _| {
        if node == plus {
            let n: i64 = s.nodes[display]
                .value
                .as_deref()
                .unwrap_or("0")
                .parse()
                .unwrap_or(0);
            s.nodes[display].value = Some((n + 1).to_string());
        }
    });
}

fn first_window(e: &Engine<FakeBackend>) -> String {
    e.windows(None).unwrap().windows[0].id.clone()
}

fn run(e: &Engine<FakeBackend>, args: serde_json::Value) -> RunReport {
    let args = parse_run_args(&args).unwrap();
    e.run(&args, &CancelToken::new()).unwrap()
}

#[test]
fn forbidden_apps_are_hidden_and_refused() {
    let fake = FakeBackend::new();
    calc(&fake);
    fake.add_app_window(
        "1Password",
        Some("com.1password.1password"),
        "1Password",
        "Vault",
    );
    let e = engine(fake, "forbidden");

    let report = e.windows(None).unwrap();
    assert_eq!(report.windows.len(), 1);
    assert_eq!(report.windows[0].app, "Calculator");
    assert_eq!(report.hidden_apps, 1);
    assert_eq!(
        e.windows(Some("1password")).unwrap_err().code,
        "forbidden_app"
    );

    // A window id that was registered before the policy applied is refused too.
    let forbidden = AppInfo {
        name: "Passwords".into(),
        bundle_id: Some("com.apple.Passwords".into()),
        process: "Passwords".into(),
        pid: 1,
        aliases: Vec::new(),
        handle: String::new(),
    };
    let id = e.windows.lock().unwrap().upsert(WindowInfo {
        element: FakeEl(1),
        app: forbidden,
        title: "x".into(),
    });
    let w = format!("w{id}");
    assert_eq!(
        e.observe(&w, None, false).unwrap_err().code,
        "forbidden_app"
    );
    assert_eq!(e.screenshot(&w).unwrap_err().code, "forbidden_app");
    let args =
        parse_run_args(&json!({"window": w, "items": [{"steps": [{"op": "press", "ref": "e1"}]}]}))
            .unwrap();
    assert_eq!(
        e.run(&args, &CancelToken::new()).unwrap_err().code,
        "forbidden_app"
    );
}

#[test]
fn window_ids_are_stable_and_validated() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let e = engine(fake, "windows");
    let first = e.windows(None).unwrap().windows[0].id.clone();
    let second = e.windows(None).unwrap().windows[0].id.clone();
    assert_eq!(first, second);

    assert_eq!(
        e.observe("calculator", None, false).unwrap_err().code,
        "invalid_window"
    );
    assert_eq!(
        e.observe("w99", None, false).unwrap_err().code,
        "unknown_window"
    );
    e.backend.with(|s| s.nodes[c.window].dead = true);
    assert_eq!(
        e.observe(&first, None, false).unwrap_err().code,
        "window_gone"
    );
}

#[test]
fn observe_renders_refs_and_keeps_them_across_reads() {
    let fake = FakeBackend::new();
    calc(&fake);
    let e = engine(fake, "observe");
    let w = first_window(&e);
    let a = e.observe(&w, None, false).unwrap();
    let b = e.observe(&w, None, false).unwrap();
    assert_eq!(a, b);
    assert!(a.contains("- window \"Calculator\" [ref=e1]"), "{a}");
    assert!(a.contains("  - group [ref=e2]"), "{a}");
    assert!(
        a.contains("    - statictext \"Display\" [ref=e3]: \"0\""),
        "{a}"
    );
    assert!(
        a.contains("    - button \"plus\" [ref=e4] actions=press"),
        "{a}"
    );
}

#[test]
fn observe_limits_depth_and_nodes() {
    let fake = FakeBackend::new();
    calc(&fake);
    let e = engine(fake, "limits");
    let w = first_window(&e);
    let shallow = e.observe(&w, Some(1), false).unwrap();
    assert!(shallow.contains("- group"), "{shallow}");
    assert!(shallow.contains("+3 more children not shown"), "{shallow}");
    assert!(!shallow.contains("statictext"), "{shallow}");

    let fake2 = FakeBackend::new();
    calc(&fake2);
    let e2 = engine_with(fake2, "limits-nodes", |cfg| cfg.max_nodes = 3);
    let w2 = first_window(&e2);
    let out = e2.observe(&w2, None, false).unwrap();
    assert!(out.contains("truncated at 3 nodes"), "{out}");
    assert!(out.contains("more children not shown"), "{out}");
}

#[test]
fn observe_diff_reports_added_removed_and_changed_lines() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let e = engine(fake, "diff");
    let w = first_window(&e);

    let first = e.observe(&w, None, true).unwrap();
    assert!(first.contains("no previous observation"), "{first}");

    let unchanged = e.observe(&w, None, true).unwrap();
    assert!(unchanged.contains("no changes"), "{unchanged}");

    e.backend.with(|s| {
        s.nodes[c.display].value = Some("42".into());
        s.nodes[c.other].name = Some("renamed".into());
        let g = s.nodes[c.window].children[0];
        s.add_button(g, "fresh");
    });
    let d = e.observe(&w, None, true).unwrap();
    assert!(d.contains("+ button \"fresh\""), "{d}");
    assert!(
        d.contains("~ statictext \"Display\" [ref=e3]: \"42\""),
        "{d}"
    );
    // A renamed element gets a new reference: the old line disappears, the new one appears.
    assert!(d.contains("+ button \"renamed\""), "{d}");
    assert!(d.contains("- button \"other\""), "{d}");
    // Only changes are listed, not the whole tree.
    assert!(!d.contains("button \"plus\""), "{d}");
}

#[test]
fn secure_field_values_never_leave_the_engine() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let field = fake.with(|s| {
        let f = s.add_node(Some(c.window), "securetextfield", Some("Password"));
        s.nodes[f].value = Some("hunter2".into());
        s.nodes[f].secure = true;
        s.leak_secure_values = true; // a misbehaving backend hands the value over
        f
    });
    let e = engine(fake, "secure");
    let w = first_window(&e);
    let out = e.observe(&w, None, false).unwrap();
    assert!(out.contains("securetextfield \"Password\""), "{out}");
    assert!(!out.contains("hunter2"), "{out}");

    let r = run(
        &e,
        json!({"window": w, "items": [
            {"id": "write", "steps": [{"op": "setValue", "target": {"role": "securetextfield"}, "value": "x"}]},
            {"id": "insert", "steps": [{"op": "insertText", "target": {"role": "securetextfield"}, "text": "x"}]},
            {"id": "read", "expect": {"target": {"role": "securetextfield"}, "equals": "hunter2"}},
        ]}),
    );
    assert_eq!(r.done, 0);
    assert!(
        r.failures.iter().all(|f| f.reason == "secure_field"),
        "{:?}",
        r.failures
    );
    assert_eq!(r.failures.len(), 3);
    assert!(
        e.backend.log().is_empty(),
        "nothing may be written: {:?}",
        e.backend.log()
    );
    assert_eq!(
        e.backend.with(|s| s.nodes[field].value.clone()),
        Some("hunter2".into())
    );
}

#[test]
fn operator_secure_policy_writes_only_an_explicit_password_target() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let field = fake.with(|s| {
        let field = s.add_node(Some(c.window), "securetextfield", Some("Password"));
        s.nodes[field].secure = true;
        s.nodes[field].value = Some("old-password".into());
        s.takeover.focused_secure = true;
        s.leak_secure_values = true;
        field
    });
    let mut e = engine(fake, "secure-opt-in");
    e.policy.allow_secure_input = true;
    let w = first_window(&e);
    let selector = json!({"role": "securetextfield", "name": "Password"});
    let result = run(&e, json!({"window":w,"observe":true,"items":[
        {"steps":[{"op":"setValue","target":selector,"value":"new-password"}]},
        {"steps":[{"op":"insertText","target":selector,"text":"-extension"}]},
        {"steps":[{"op":"type","target":selector,"text":"-typed","takeover":true}]},
        {"steps":[{"op":"key","target":selector,"key":"left","takeover":true}]},
        {"steps":[{"op":"type","text":"never-delivered","takeover":true}]},
        {"steps":[{"op":"read","target":selector}]},
        {"expect":{"target":selector,"equals":"new-password-extension-typed"}}
    ]}));
    assert_eq!(result.done, 4, "{result:?}");
    assert_eq!(result.failures.iter().map(|f| f.reason.as_str()).collect::<Vec<_>>(), ["secure_field"; 3]);
    assert!(result.warnings.iter().any(|w| w.contains("length-only")));
    let serialized = result.to_json().to_string();
    for secret in ["old-password", "new-password", "-extension", "-typed", "never-delivered"] {
        assert!(!serialized.contains(secret));
    }
    assert_eq!(e.backend.with(|s| s.nodes[field].value.as_ref().unwrap().len()), 28);
    assert_eq!(e.backend.with(|s| s.takeover.inputs.len()), 2);
}

#[test]
fn operator_takeover_policy_selects_only_authorized_delivery() {
    use crate::policy::Takeover;
    for (policy, focused, background_available, background, takeover, failure) in [
        (Takeover::Refuse, false, false, true, false, Some("takeover_refused")),
        (Takeover::Refuse, true, true, true, false, None),
        (Takeover::Fallback, false, true, true, false, None),
        (Takeover::Fallback, false, false, true, true, None),
        (Takeover::Foreground, false, true, true, false, None),
        (Takeover::Foreground, true, true, false, true, None),
        (Takeover::Always, false, true, false, true, None),
    ] {
        let fake = FakeBackend::new();
        let c = calc(&fake);
        fake.with(|s| {
            s.window_states.insert(c.window, WindowState { focused, ..WindowState::default() });
            s.background.available = background_available;
        });
        let mut e = engine(fake, "takeover-policy");
        e.policy.takeover = policy;
        let plan = super::plan::parse_run_args_for(&json!({"window":first_window(&e),"items":[
            {"steps":[{"op":"key","key":"x"}]}
        ]}), policy).unwrap();
        let result = e.run(&plan, &CancelToken::new()).unwrap();
        assert_eq!(result.failures.first().map(|failure| failure.reason.as_str()), failure, "{result:?}");
        e.backend.with(|s| {
            assert_eq!(s.takeover.count("background:try:Calculator") == 1, background, "{policy:?}");
            assert_eq!(s.takeover.count("banner:start") == 1, takeover, "{policy:?}");
            assert_eq!(s.takeover.inputs.len(), usize::from(failure.is_none()));
        });
    }
}

#[test]
fn operator_idle_wait_rechecks_and_never_starts_on_timeout_or_cancellation() {
    for (samples, timeout, cancel, failure) in [
        (vec![true, false, true], 200, false, None),
        (vec![false], 20, false, Some("user_active")),
        (vec![], 200, false, Some("user_activity_unavailable")),
        (vec![false], 2000, true, None),
    ] {
        let fake = FakeBackend::new();
        calc(&fake);
        fake.with(|s| s.takeover.idle = samples.into());
        let e = engine(fake, "takeover-idle");
        let plan = parse_run_args(&json!({
            "window": first_window(&e), "waitForIdleMs": 10, "idleTimeoutMs": timeout,
            "items": [{"steps": [{"op":"key", "key":"x", "name":"plus", "takeover":true}]}]
        })).unwrap();
        let token = CancelToken::new();
        let report = thread::scope(|scope| {
            if cancel {
                scope.spawn(|| {
                    thread::sleep(Duration::from_millis(15));
                    token.cancel();
                });
            }
            e.run(&plan, &token).unwrap()
        });
        assert_eq!(report.failures.first().map(|f| f.reason.as_str()), failure, "{report:?}");
        assert_eq!(report.stopped.is_some(), cancel);
        e.backend.with(|s| {
            let sent = !cancel && failure.is_none();
            assert_eq!(s.takeover.count("banner:start"), usize::from(sent));
            assert_eq!(s.takeover.inputs.len(), usize::from(sent));
        });
    }
}

#[test]
fn input_safety_optional_idle_loss_stops_the_entire_plan() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.with(|s| {
        s.takeover.idle.push_back(false);
        s.nodes[c.plus].frame = Some(Rect::new(40.0, 30.0, 20.0, 20.0));
    });
    let e = engine(fake, "optional-idle-loss");
    let report = run(&e, json!({
        "window": first_window(&e), "waitForIdleMs": 5, "idleTimeoutMs": 15,
        "items": [
            {"steps": [
                {"op":"click","name":"plus","takeover":true,"optional":true},
                {"op":"press","name":"plus"}
            ]},
            {"steps": [{"op":"press","name":"other"}]}
        ]
    }));
    assert!(e.backend.log().is_empty(), "an unlocked plan sent input");
    assert_eq!(report.failures[0].reason, "user_active");
    assert_eq!(report.to_json()["notRun"], 1);
    assert!(report.to_json()["skipped"].is_null());
}

#[test]
fn input_safety_optional_cannot_hide_an_incomplete_type_or_nested_action() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.with(|s| {
        s.background.available = true;
        s.background.input_errors.extend([None, Some(TakeoverErrorKind::FocusLost)]);
    });
    let e = engine(fake, "optional-partial-type");
    let report = run(&e, json!({"window":first_window(&e),"items":[
        {"steps":[
            {"op":"type","text":"abcdefghijklmnopq","background":true,"optional":true},
            {"op":"press","name":"plus"}
        ]},
        {"steps":[
            {"op":"repeat","times":1,"optional":true,"steps":[
                {"op":"press","name":"other"},
                {"op":"press","name":"Missing"}
            ]},
            {"op":"press","name":"plus"}
        ]}
    ]}));
    assert_eq!(report.failures.iter().map(|f| f.reason.as_str()).collect::<Vec<_>>(), ["focus_lost", "not_found"]);
    assert!(report.to_json()["skipped"].is_null());
    assert_eq!(e.backend.with(|s| s.takeover.inputs.clone()), ["type:abcdefghijklmnop"]);
    assert_eq!(e.backend.log(), [format!("press:{}", c.other)]);
}

#[test]
fn input_safety_secure_recipient_cannot_reuse_focus_during_a_pending_click() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.with(|s| {
        let protected = s.add_node(Some(c.window), "securetextfield", Some("Password"));
        s.nodes[protected].secure = true;
        s.nodes[protected].focused = true;
        s.nodes[c.other].frame = Some(Rect::new(90.0, 70.0, 20.0, 20.0));
        s.next_focus.extend([Ok(Some(protected)), Ok(Some(protected)), Ok(Some(c.other))]);
    });
    let mut e = engine(fake, "delayed-secure-focus");
    e.policy.allow_secure_input = true;
    let report = run(&e, json!({"window":first_window(&e),"items":[{"steps":[
        {"op":"click","name":"other","takeover":true},
        {"op":"type","name":"Password","text":"must-not-be-sent","takeover":true}
    ]}]}));
    assert_eq!(report.failures[0].reason, "secure_field");
    assert!(!report.to_json().to_string().contains("must-not-be-sent"));
    assert_eq!(e.backend.with(|s| s.takeover.inputs.len()), 1);
}

#[test]
fn input_safety_idle_wait_revalidates_drag_targets_and_untargeted_focus() {
    for (drag, background) in [(true, false), (false, false), (true, true), (false, true)] {
        let fake = FakeBackend::new();
        let c = calc(&fake);
        fake.with(|s| {
            s.takeover.idle.push_back(true);
            s.background.available = true;
            if background {
                s.background.input_errors.push_back(Some(TakeoverErrorKind::BackgroundUnavailable));
            }
            s.nodes[c.plus].focused = true;
            s.nodes[c.plus].frame = Some(Rect::new(40.0, 30.0, 20.0, 20.0));
            s.nodes[c.other].frame = Some(Rect::new(90.0, 70.0, 20.0, 20.0));
            s.idle_effect = Some(Box::new(move |s| {
                if drag {
                    s.nodes[c.plus].name = Some("Recycled document".into());
                } else {
                    s.nodes[c.plus].focused = false;
                    s.nodes[c.other].focused = true;
                }
            }));
        });
        let e = engine(fake, "idle-revalidates-target");
        let step = if drag {
            json!({"op":"drag","from":{"name":"plus"},"to":{"name":"other"},"background":background,"takeover":true})
        } else {
            json!({"op":"type","text":"wrong destination","background":background,"takeover":true})
        };
        let report = run(&e, json!({"window":first_window(&e),"waitForIdleMs":5,
            "items":[{"steps":[step]}]
        }));
        assert!(e.backend.with(|s| s.takeover.inputs.is_empty()));
        assert_eq!(report.failures.len(), 1, "{report:?}");
        assert!(matches!(report.failures[0].reason.as_str(), "not_found" | "stale_ref" | "focus_lost"));
    }
}

#[test]
fn input_safety_menu_cleanup_does_not_send_escape_after_the_menu_closes() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let menu = fake.with(|s| {
        s.takeover.idle.push_back(true);
        s.idle_effect = Some(Box::new(move |s| {
            s.open_menus.remove(&c.window);
        }));
        s.add_node(None, "menu", Some("Popup"))
    });
    fake.on_perform(move |s, el, _| {
        if el == c.plus {
            s.open_menus.insert(c.window, vec![menu]);
        }
    });
    let e = engine(fake, "idle-menu-cleanup");
    let report = run(&e, json!({"window":first_window(&e),"waitForIdleMs":5,
        "items":[{"steps":[
            {"op":"press","name":"plus","menu":["Missing"],"takeover":true,"optional":true},
            {"op":"press","name":"other"}
        ]}]
    }));
    assert_eq!(e.backend.log(), [format!("press:{}", c.plus)]);
    assert!(e.backend.inputs().is_empty(), "Escape went to a closed menu");
    assert_eq!(report.failures[0].reason, "not_found");
}

#[test]
fn input_safety_idle_fallback_does_not_retarget_password_input() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.with(|s| {
        s.takeover.idle.push_back(true);
        s.background.available = true;
        s.background.input_errors.push_back(Some(TakeoverErrorKind::BackgroundUnavailable));
        let field = s.add_node(Some(c.window), "textfield", Some("Login"));
        s.nodes[field].secure = true;
        s.nodes[field].focused = true;
        s.idle_effect = Some(Box::new(move |s| s.nodes[field].secure = false));
    });
    let mut e = engine(fake, "idle-password-fallback");
    e.policy.allow_secure_input = true;
    let report = run(&e, json!({"window":first_window(&e),"waitForIdleMs":5,
        "items":[{"steps":[
            {"op":"type","name":"Login","text":"password-entry","background":true,"takeover":true}
        ]}]
    }));
    assert_eq!(report.failures[0].reason, "secure_field");
    assert!(e.backend.inputs().is_empty());
}

#[test]
fn input_safety_tab_can_move_out_of_the_explicit_password_field() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.with(|s| {
        let protected = s.add_node(Some(c.window), "securetextfield", Some("Password"));
        s.nodes[protected].secure = true;
        s.nodes[protected].focused = true;
        s.focus_on_tab = Some(c.other);
    });
    let mut e = engine(fake, "leave-explicit-password");
    e.policy.allow_secure_input = true;
    let report = run(&e, json!({"window":first_window(&e),"items":[{"steps":[
        {"op":"type","name":"Password","text":"password-entry","takeover":true},
        {"op":"key","key":"tab","name":"Password","takeover":true},
        {"op":"type","text":"ordinary-field","takeover":true}
    ]}]}));
    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(e.backend.with(|s| s.takeover.inputs.clone()), ["type:password-entry", "key:tab", "type:ordinary-field"]);
}

#[test]
fn run_presses_and_checks_expectations() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    make_counter(&fake, &c);
    let e = engine(fake, "run");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [
            {"id": "a", "steps": [{"op": "press", "target": {"role": "button", "name": "plus"}}],
             "expect": {"target": {"role": "statictext", "name": "Display"}, "equals": "1"}},
            {"id": "b", "steps": [
                {"op": "press", "target": {"role": "AXButton", "name": "plus"}},
                {"op": "press", "target": {"role": "button", "name": "plus"}}],
             "expect": {"target": {"role": "statictext", "name": "Display"}, "pattern": "^3$"}},
        ]}),
    );
    assert_eq!((r.done, r.total), (2, 2));
    assert!(r.failures.is_empty());
    assert!(r.stopped.is_none());
    assert_eq!(e.backend.log().len(), 3);
}

#[test]
fn run_observes_the_final_window_even_if_the_plan_fails() {
    let fake = FakeBackend::new();
    calc(&fake);
    let editor = fake.add_app_window("Editor", None, "editor", "Document");
    fake.with(|s| {
        s.add_button(editor, "Save");
    });
    let e = engine(fake, "run-observe-switch");
    let rows = e.windows(None).unwrap().windows;
    let start = &rows.iter().find(|w| w.app == "Calculator").unwrap().id;
    let end = &rows.iter().find(|w| w.app == "Editor").unwrap().id;
    let result = run(
        &e,
        json!({"window": start, "observe": true, "items": [
            {"steps": [{"op": "window", "title": "Document", "timeoutMs": 0},
                       {"op": "press", "target": {"name": "Not a button"}}]}
        ]}),
    )
    .to_json();
    assert_eq!(result["window"], *end);
    assert_eq!(result["failures"][0]["reason"], "not_found");
    let tree = result["observation"].as_str().unwrap();
    assert!(tree.starts_with(&format!("window {end} ")));
    assert!(tree.contains("button \"Save\""));
}

#[test]
fn run_observation_diff_reads_the_action_result_and_advances_the_baseline() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    make_counter(&fake, &c);
    let e = engine(fake, "run-observe-diff");
    let window = first_window(&e);
    let tree = e.observe(&window, None, false).unwrap();
    let plus = ref_of(&tree, "button \"plus\"");
    let result = run(
        &e,
        json!({"window": window, "observe": "diff", "items": [
            {"steps": [{"op": "press", "target": plus}]}
        ]}),
    )
    .to_json();
    let diff = result["observation"].as_str().unwrap();
    assert!(diff.contains("(+0 -0 ~1,"));
    assert!(diff
        .lines()
        .any(|line| line.starts_with("~ ") && line.ends_with(": \"1\"")));
    let next = e.observe(&window, None, true).unwrap();
    assert!(next.ends_with("no changes\n"));
}

#[test]
fn run_observation_does_not_turn_a_closed_window_into_a_plan_failure() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.on_perform(move |state, _, _| state.nodes[c.window].dead = true);
    let e = engine(fake, "run-observe-closed");
    let window = first_window(&e);
    let result = run(
        &e,
        json!({"window": window, "observe": true, "items": [
            {"steps": [{"op": "press", "target": {"name": "plus"}}]}
        ]}),
    )
    .to_json();
    assert_eq!(result["done"], 1);
    assert_eq!(result["observationError"]["error"], "window_gone");
    assert!(result.get("observation").is_none());
}

#[test]
fn unordered_run_checks_each_items_own_result_and_never_writes_a_secure_field() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    make_counter(&fake, &c);
    let (field, secret) = fake.with(|state| {
        let field = state.add_node(Some(c.window), "textfield", Some("Notes"));
        let secret = state.add_node(Some(c.window), "securetextfield", Some("Secret"));
        state.nodes[secret].value = Some("original".into());
        state.nodes[secret].secure = true;
        (field, secret)
    });
    let e = engine(fake, "unordered");
    let w = first_window(&e);
    let report = run(
        &e,
        json!({"window":w,"unordered":true,"observe":true,"settleMs":0,"items":[
            {"id":"count","steps":[{"op":"press","name":"plus"},{"op":"press","name":"plus"}],
             "expect":{"name":"Display","equals":"2"}},
            {"id":"notes","steps":[{"op":"setValue","name":"Notes","value":"new"}],
             "expect":{"name":"Notes","equals":"new"}},
            {"id":"secret","steps":[{"op":"setValue","name":"Secret","value":"unsafe"}]},
            {"id":"wrong","expect":{"name":"other","state":"disabled"}}
        ]}),
    );
    assert_eq!(report.done, 2);
    let tree = report.observation.as_ref().unwrap().as_ref().unwrap();
    assert!(tree
        .lines()
        .any(|line| line.contains("\"Notes\"") && line.ends_with("\"new\"")));
    assert_eq!(
        report
            .failures
            .iter()
            .map(|f| f.reason.as_str())
            .collect::<Vec<_>>(),
        ["secure_field", "expect_mismatch"]
    );
    e.backend.with(|state| {
        assert_eq!(state.nodes[field].value.as_deref(), Some("new"));
        assert_eq!(state.nodes[secret].value.as_deref(), Some("original"));
    });
}

#[test]
fn unordered_run_reports_screen_lock_and_secure_input() {
    let fake = FakeBackend::new();
    calc(&fake);
    fake.with(|state| state.operation_state_notes = vec!["screen locked", "secure input active"]);
    let e = engine(fake, "unordered-state-notes");
    let w = first_window(&e);
    let report = run(
        &e,
        json!({"window":w,"unordered":true,"items":[
            {"id":"one","steps":[{"op":"press","target":{"role":"button","name":"plus"}}]},
            {"id":"two","steps":[{"op":"press","target":{"role":"button","name":"other"}}]}
        ]}),
    );
    assert_eq!(report.done, 2);
    assert_eq!(report.warnings, ["screen locked", "secure input active"]);
}

#[test]
fn unordered_run_rejects_non_accessibility_steps_before_any_input() {
    let fake = FakeBackend::new();
    calc(&fake);
    let e = engine(fake, "unordered-invalid");
    let w = first_window(&e);
    for step in [
        json!({"op":"click","name":"plus","takeover":true}),
        json!({"op":"menu","path":["Edit","Copy"]}),
        json!({"op":"window","title":"Another Window"}),
        json!({"op":"read","name":"Display"}),
        json!({"op":"press","name":"plus","menu":["Edit"]}),
    ] {
        let args = parse_run_args(&json!({"window":w,"unordered":true,"items":[
            {"steps":[{"op":"press","name":"plus"}]},
            {"steps":[step]}
        ]}))
        .unwrap();
        let error = e.run(&args, &CancelToken::new()).unwrap_err();
        assert_eq!(error.code, "invalid_arguments");
        assert!(error.message.contains("unordered"), "step: {step}");
    }
    assert!(e.backend.log().is_empty());
}

#[test]
fn unordered_run_shares_the_users_abort_across_workers() {
    let fake = FakeBackend::new();
    calc(&fake);
    fake.script_guard(0, Interruption::UserAbort);
    let e = engine(fake, "unordered-abort");
    let w = first_window(&e);
    let items = vec![json!({"steps":[{"op":"press","name":"plus"}]}); 32];
    let report = run(&e, json!({"window":w,"unordered":true,"items":items}));
    assert_eq!(
        report.stopped.unwrap().reason,
        super::run::StopReason::UserAbort
    );
    assert!(e.backend.log().is_empty());
}

#[test]
fn run_walks_the_window_once_for_many_query_targets() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    make_counter(&fake, &c);
    let e = engine(fake, "snapshot");
    let w = first_window(&e);
    let steps: Vec<_> = (0..12)
        .map(|_| json!({"op": "press", "target": {"role": "button", "name": "plus"}}))
        .collect();
    let before = e.backend.with(|s| s.children_calls);
    let r = run(
        &e,
        json!({"window": w, "items": [{"id": 1, "steps": steps}]}),
    );
    assert_eq!(r.done, 1);
    // One breadth-first walk asks every node (5) for its children exactly once.
    assert_eq!(e.backend.with(|s| s.children_calls) - before, 5);
}

#[test]
fn mismatch_is_reported_with_expected_and_actual_and_the_run_continues() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    make_counter(&fake, &c);
    let e = engine(fake, "mismatch");
    let w = first_window(&e);
    let items = json!([
        {"id": "wrong", "steps": [{"op": "press", "target": {"role": "button", "name": "plus"}}],
         "expect": {"target": {"role": "statictext", "name": "Display"}, "equals": "99"}},
        {"id": "right", "steps": [{"op": "press", "target": {"role": "button", "name": "plus"}}],
         "expect": {"target": {"role": "statictext", "name": "Display"}, "equals": "2"}},
    ]);
    let started = Instant::now();
    let r = run(&e, json!({"window": w, "items": items, "settleMs": 50}));
    assert!(
        started.elapsed() >= Duration::from_millis(50),
        "the failing expect waits out settleMs"
    );
    assert_eq!((r.done, r.total), (1, 2));
    assert_eq!(r.failures.len(), 1);
    let f = &r.failures[0];
    assert_eq!(f.id, json!("wrong"));
    assert_eq!(f.reason, "expect_mismatch");
    assert_eq!(f.expected.as_deref(), Some("99"));
    assert_eq!(f.actual.as_deref(), Some("1"));
    assert_eq!(f.step, None);

    // stopOnMismatch halts at the first failing item.
    let r = run(
        &e,
        json!({"window": w, "items": items, "settleMs": 20, "stopOnMismatch": true}),
    );
    assert_eq!((r.done, r.failures.len()), (0, 1));
    assert_eq!(r.to_json()["notRun"], json!(1));
}

#[test]
fn expectation_that_becomes_true_while_waiting_passes() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let e = Arc::new(engine(fake, "settle"));
    let w = first_window(&e);
    let flipper = {
        let e = Arc::clone(&e);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            e.backend
                .with(|s| s.nodes[c.display].value = Some("late".into()));
        })
    };
    let args = parse_run_args(&json!({"window": w, "settleMs": 1000, "items": [
        {"id": 1, "expect": {"target": {"role": "statictext", "name": "Display"}, "equals": "late"}}
    ]}))
    .unwrap();
    let r = e.run(&args, &CancelToken::new()).unwrap();
    flipper.join().unwrap();
    assert_eq!(r.done, 1, "{:?}", r.failures);
}

#[test]
fn stale_ref_is_refused_without_sending_anything() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let e = engine(fake, "stale");
    let w = first_window(&e);
    let tree = e.observe(&w, None, false).unwrap();
    let plus_ref = ref_of(&tree, "button \"plus\"");
    let other_ref = ref_of(&tree, "button \"other\"");

    // The app relabels the button after the observation.
    e.backend
        .with(|s| s.nodes[c.plus].name = Some("minus".into()));
    let r = run(
        &e,
        json!({"window": w, "items": [{"id": "x", "steps": [{"op": "press", "target": plus_ref}]}]}),
    );
    assert_eq!(r.done, 0);
    assert_eq!(r.failures[0].reason, "stale_ref");
    assert_eq!(r.failures[0].step, Some(0));
    assert_eq!(r.failures[0].op.as_deref(), Some("press"));
    assert!(e.backend.log().is_empty());

    // Destroyed elements are stale too.
    e.backend.with(|s| s.nodes[c.other].dead = true);
    let r = run(
        &e,
        json!({"window": w, "items": [{"steps": [{"op": "press", "target": other_ref}]}]}),
    );
    assert_eq!(r.failures[0].reason, "stale_ref");
    assert!(e.backend.log().is_empty());
}

#[test]
fn unknown_and_foreign_refs_are_refused() {
    let fake = FakeBackend::new();
    calc(&fake);
    fake.add_app_window("Other", None, "other", "Other window");
    let e = engine(fake, "foreign");
    let ws = e.windows(None).unwrap().windows;
    let (w1, w2) = (ws[0].id.clone(), ws[1].id.clone());
    e.observe(&w1, None, false).unwrap();
    let r = run(
        &e,
        json!({"window": w1, "items": [{"id": 1, "steps": [{"op": "press", "target": "e999"}]}]}),
    );
    assert_eq!(r.failures[0].reason, "unknown_ref");
    let r = run(
        &e,
        json!({"window": w2, "items": [{"id": 1, "steps": [{"op": "press", "target": "e4"}]}]}),
    );
    assert_eq!(r.failures[0].reason, "wrong_window");
    assert!(e.backend.log().is_empty());
}

#[test]
fn query_targets_must_match_exactly_one_element() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.with(|s| {
        let g = s.nodes[c.window].children[0];
        s.add_button(g, "plus");
    });
    let e = engine(fake, "query");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [
            {"id": "dup", "steps": [{"op": "press", "target": {"role": "button", "name": "plus"}}]},
            {"id": "none", "steps": [{"op": "press", "target": {"role": "button", "name": "minus"}}]},
        ]}),
    );
    assert_eq!(r.failures.len(), 2);
    assert_eq!(r.failures[0].reason, "ambiguous");
    assert!(r.failures[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("2 elements match"));
    assert_eq!(r.failures[1].reason, "not_found");
    assert!(e.backend.log().is_empty());
}

#[test]
fn query_targets_follow_a_relabelled_element_but_old_refs_do_not() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let play = c.plus;
    fake.on_perform(move |s: &mut FakeState, node, _| {
        if node == play {
            let n = &mut s.nodes[node];
            n.name = Some(
                if n.name.as_deref() == Some("Play") {
                    "Pause"
                } else {
                    "Play"
                }
                .into(),
            );
        }
    });
    fake.with(|s| s.nodes[play].name = Some("Play".into()));
    let e = engine(fake, "relabel");
    let w = first_window(&e);
    // The second step names the button by its new label; the walk is refreshed on the miss.
    let r = run(
        &e,
        json!({"window": w, "items": [{"id": "toggle", "steps": [
            {"op": "press", "target": {"role": "button", "name": "Play"}},
            {"op": "press", "target": {"role": "button", "name": "Pause"}},
        ]}]}),
    );
    assert_eq!((r.done, r.failures.len()), (1, 0), "{:?}", r.failures);
    assert_eq!(e.backend.log().len(), 2);
}

#[test]
fn disabled_elements_are_not_pressed() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.with(|s| s.nodes[c.plus].disabled = true);
    let e = engine(fake, "disabled");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [{"id": 1, "steps": [{"op": "press", "target": {"role": "button", "name": "plus"}}]}]}),
    );
    assert_eq!(r.failures[0].reason, "disabled");
    assert!(e.backend.log().is_empty());
}

#[test]
fn unsupported_actions_report_action_unsupported() {
    let fake = FakeBackend::new();
    calc(&fake);
    let e = engine(fake, "unsupported");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [{"id": 1, "steps": [
            {"op": "perform", "target": {"role": "button", "name": "plus"}, "action": "showmenu"}]}]}),
    );
    assert_eq!(r.failures[0].reason, "action_unsupported");
}

#[test]
fn set_value_insert_text_and_focus_reach_the_backend() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let field = fake.with(|s| s.add_node(Some(c.window), "textfield", Some("Name")));
    let e = engine(fake, "text");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [{"id": 1,
            "steps": [
                {"op": "focus", "target": {"role": "textfield", "name": "Name"}},
                {"op": "setValue", "target": {"role": "textfield", "name": "Name"}, "value": "ab"},
                {"op": "insertText", "target": {"role": "textfield", "name": "Name"}, "text": "cd"},
            ],
            "expect": {"target": {"role": "textfield", "name": "Name"}, "equals": "abcd"}}]}),
    );
    assert_eq!(r.done, 1, "{:?}", r.failures);
    assert_eq!(
        e.backend.log(),
        vec![
            format!("focus:{field}"),
            format!("set:{field}:ab"),
            format!("insert:{field}:cd")
        ]
    );
}

#[test]
fn state_expectations_use_checked_selected_and_focus_states() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let boxn = fake.with(|s| {
        let b = s.add_node(Some(c.window), "checkbox", Some("Item 1"));
        s.nodes[b].actions = vec!["press".into()];
        s.nodes[b].checked = Some(Check::Off);
        b
    });
    fake.on_perform(move |s: &mut FakeState, node, _| {
        if node == boxn {
            s.nodes[node].checked = Some(Check::On);
        }
    });
    let e = engine(fake, "state");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "settleMs": 30, "items": [
            {"id": "before", "expect": {"target": {"role": "checkbox", "name": "Item 1"}, "state": "unchecked"}},
            {"id": "toggle", "steps": [{"op": "press", "target": {"role": "checkbox", "name": "Item 1"}}],
             "expect": {"target": {"role": "checkbox", "name": "Item 1"}, "state": "checked"}},
            {"id": "never", "expect": {"target": {"role": "checkbox", "name": "Item 1"}, "state": "focused"}},
        ]}),
    );
    assert_eq!(r.done, 2);
    assert_eq!(r.failures.len(), 1);
    assert_eq!(r.failures[0].id, json!("never"));
    assert_eq!(r.failures[0].expected.as_deref(), Some("focused"));
    assert_eq!(r.failures[0].actual.as_deref(), Some("checked, enabled"));
}

#[test]
fn wait_steps_sleep_and_wait_for_conditions() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let e = Arc::new(engine(fake, "wait"));
    let w = first_window(&e);
    let flipper = {
        let e = Arc::clone(&e);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            e.backend
                .with(|s| s.nodes[c.display].value = Some("go".into()));
        })
    };
    let args = parse_run_args(&json!({"window": w, "items": [
        {"id": "sleep", "steps": [{"op": "wait", "ms": 30}]},
        {"id": "until", "steps": [{"op": "wait", "until": {"target": {"role": "statictext", "name": "Display"}, "equals": "go"}, "timeoutMs": 1000}]},
        {"id": "timeout", "steps": [{"op": "wait", "until": {"target": {"role": "statictext", "name": "Display"}, "equals": "never"}, "timeoutMs": 30}]},
    ]}))
    .unwrap();
    let r = e.run(&args, &CancelToken::new()).unwrap();
    flipper.join().unwrap();
    assert_eq!(r.done, 2, "{:?}", r.failures);
    assert_eq!(r.failures[0].id, json!("timeout"));
    assert_eq!(r.failures[0].reason, "wait_timeout");
    assert_eq!(r.failures[0].expected.as_deref(), Some("never"));
}

#[test]
fn plan_flow_branches_on_current_conditions() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let e = engine(fake, "plan-flow-branches");
    let report = run(&e, json!({"window": first_window(&e), "items": [{"steps": [
        {"op":"if","when":{"target":{"name":"Display"},"equals":0},
         "then":[{"op":"press","name":"plus"}],"else":[{"op":"press","name":"not sent"}]},
        {"op":"if","when":{"target":{"name":"missing"},"state":"enabled"},
         "then":[{"op":"press","name":"not sent"}],"else":[{"op":"press","name":"other"}]},
        {"op":"if","when":{"target":{"name":"missing"},"state":"gone"},
         "then":[{"op":"press","name":"plus"}]},
        {"op":"if","when":{"window":{"title":"Calculator"},"state":"exists"},
         "then":[{"op":"press","name":"other"}]},
        {"op":"if","when":{"target":{"role":"button"},"state":"exists"},
         "else":[{"op":"press","name":"not sent"}],"then":[{"op":"press","name":"not sent"}]}
    ]}]}));
    assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
    assert_eq!(report.failures[0].reason, "ambiguous");
    assert_eq!(report.failures[0].step, Some(4));
    assert_eq!(e.backend.log(), [c.plus, c.other, c.plus, c.other].map(|n| format!("press:{n}")));
}

#[test]
fn plan_flow_waits_only_when_requested_and_refuses_incomplete_queries() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let e = engine(fake, "plan-flow-wait");
    let (started, marked) = std::sync::mpsc::sync_channel(1);
    e.backend.on_read(move |node| {
        if node == c.display {
            let _ = started.try_send(());
        }
    });
    thread::scope(|scope| {
        let engine = &e;
        scope.spawn(move || {
            marked.recv_timeout(Duration::from_secs(2)).unwrap();
            engine.backend.with(|s| s.nodes[c.display].value = Some("ready".into()));
        });
        let report = run(&e, json!({"window":first_window(&e),"items":[{"steps":[
            {"op":"if","when":{"name":"Display","equals":"ready"},"timeoutMs":500,
             "then":[{"op":"press","name":"plus"}],"else":[{"op":"press","name":"other"}]}
        ]}]}));
        assert_eq!(report.done, 1, "{:?}", report.failures);
        assert_eq!(e.backend.log(), [format!("press:{}", c.plus)]);
    });

    let fake = FakeBackend::new();
    calc(&fake);
    let e = engine_with(fake, "plan-flow-incomplete", |cfg| cfg.snapshot_max_nodes = 2);
    let report = run(&e, json!({"window":first_window(&e),"items":[{"steps":[
        {"op":"if","when":{"name":"unseen","state":"gone"},"then":[{"op":"press","name":"plus"}]}
    ]}]}));
    assert_eq!(report.failures[0].reason, "tree_truncated");
    assert!(e.backend.log().is_empty());
}

#[test]
fn plan_flow_repeat_checks_condition_at_the_right_boundary() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    make_counter(&fake, &c);
    let e = engine(fake, "plan-flow-repeat");
    let report = run(&e, json!({"window": first_window(&e), "items": [
        {"steps":[
            {"op":"repeat","times":2,"steps":[{"op":"press","name":"plus"}]},
            {"op":"repeat","whilst":{"name":"Display","pattern":"^[23]$"},"maxTimes":2,"steps":[{"op":"press","name":"plus"}]},
            {"op":"repeat","whilst":{"name":"Display","equals":"0"},"steps":[{"op":"press","name":"other"}]},
            {"op":"repeat","until":{"name":"Display","equals":"5"},"maxTimes":1,"steps":[{"op":"press","name":"plus"}]}
        ],"expect":{"name":"Display","equals":"5"}},
        {"steps":[
            {"op":"repeat","until":{"name":"Display","equals":"never"},"maxTimes":2,"steps":[{"op":"press","name":"plus"}]},
            {"op":"press","name":"other"}
        ]}
    ]}));
    assert_eq!(report.done, 1, "{:?}", report.failures);
    assert_eq!(report.failures[0].reason, "repeat_limit");
    assert_eq!(e.backend.log(), vec![format!("press:{}", c.plus); 7]);
}

#[test]
fn plan_flow_each_uses_snapshot_identity_when_rows_move_or_disappear() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let (first, removed, last) = fake.with(|s| {
        (s.add_button(c.window, "Row 1"), s.add_button(c.window, "Row 2"), s.add_button(c.window, "Row 3"))
    });
    let window = c.window;
    fake.on_perform(move |s, node, _| {
        if node == first {
            s.nodes[removed].dead = true;
            s.nodes[window].children.retain(|id| *id != removed);
            s.add_button(window, "Row 2"); // Same name, new element; never substitute it.
            s.nodes[window].children.reverse();
        }
    });
    let e = engine(fake, "plan-flow-find");
    let report = run(&e, json!({"window":first_window(&e),"items":[{"id":"rows","steps":[
        {"op":"forEach","in":{"find":{"role":"button","contains":"row"}},"as":"row","steps":[
            {"op":"press","target":{"var":"row"},"optional":true}
        ]}
    ]}]}));
    assert_eq!(report.done, 1, "{:?}", report.failures);
    assert_eq!(e.backend.log(), [first, last].map(|n| format!("press:{n}")));
    assert_eq!(report.to_json()["skipped"], json!([
        {"id":"rows","step":[0,"steps",1,0],"reason":"stale_ref"}
    ]));
}

#[test]
fn plan_flow_substitutes_values_without_reinterpreting_them() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let output = fake.with(|s| {
        s.nodes[c.display].value = Some("a+b.${other}".into());
        s.add_node(Some(c.window), "textfield", Some("Output"))
    });
    let e = engine(fake, "plan-flow-substitution");
    let report = run(&e, json!({"window":first_window(&e),"items":[{"steps":[
        {"op":"read","name":"Display","as":"raw"},
        {"op":"forEach","in":{"find":{"name":"Display"}},"as":"display","steps":[
            {"op":"set","as":"snapshot","value":"${display.value}"}
        ]},
        {"op":"set","as":"piece","target":{"name":"Display"},"pattern":"^([^+]+\\+b)"},
        {"op":"set","as":"destination","value":{"control":"Output"}},
        {"op":"if","when":{"name":"Display","pattern":"^${raw}$"},"then":[
            {"op":"wait","until":{"name":"Display","equals":"${snapshot}"},"timeoutMs":0},
            {"op":"forEach","in":[{"label":"first"}, {"label":"last"}],"as":"row","steps":[
                {"op":"setValue","name":"${destination.control}","value":"${row.label}:${piece}:$${raw}:$5:${not-a-variable}"}
            ]}
        ],"else":[{"op":"press","name":"not sent"}]}
    ],"expect":{"name":"Output","equals":"last:${piece}:$${raw}:$5:${not-a-variable}"}}]}));
    assert_eq!(report.done, 1, "{:?}", report.failures);
    assert_eq!(report.reads["raw"], "a+b.${other}");
    assert_eq!(e.backend.log(), [
        format!("set:{output}:first:a+b:${{raw}}:$5:${{not-a-variable}}"),
        format!("set:{output}:last:a+b:${{raw}}:$5:${{not-a-variable}}")
    ]);
}

#[test]
fn plan_flow_reports_unbound_variables_at_the_nested_step_without_input() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let e = engine(fake, "plan-flow-unknown");
    let window = first_window(&e);
    let invalid = parse_run_args(&json!({"window":window,"items":[{"steps":[
        {"op":"insertText","target":{"name":"Display"},"text":"${never}"}
    ]}]})).unwrap_err();
    assert!(invalid.contains("unknown variable"));
    let report = run(&e, json!({"window":window,"items":[{"steps":[
        {"op":"if","when":{"name":"Display","equals":"no"},"then":[{"op":"set","as":"maybe","value":"other"}]},
        {"op":"repeat","times":1,"steps":[
            {"op":"if","when":{"name":"Display","state":"exists"},"then":[{"op":"press","name":"${maybe}"}]}
        ]},
        {"op":"press","name":"plus"}
    ]},{"steps":[{"op":"press","name":"other"}]}]}));
    assert_eq!(e.backend.log(), [format!("press:{}", c.other)]);
    let failure = &report.to_json()["failures"][0];
    assert_eq!(failure["reason"], "unknown_variable");
    assert_eq!(failure["step"], json!([1,"steps",0,0,"then",0]));
    assert_eq!(failure["op"], "press");
}

#[test]
fn plan_flow_optional_unavailable_route_does_not_refuse_the_plan() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.with(|s| s.takeover.unavailable = Some("test route unavailable".into()));
    let e = engine(fake, "plan-flow-optional-route");
    let report = run(&e, json!({"window":first_window(&e),"items":[{"steps":[
        {"op":"key","key":"w","takeover":true,"optional":true},
        {"op":"press","name":"plus"}
    ]}]}));
    assert_eq!(report.to_json()["skipped"], json!([
        {"id":0,"step":0,"reason":"takeover_unavailable"}
    ]));
    assert_eq!(e.backend.log(), [format!("press:{}", c.plus)]);
}

#[test]
fn plan_flow_optional_cannot_hide_security_or_input_failure() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.add_app_window("1Password", Some("com.1password.1password"), "1password", "Passwords");
    fake.with(|s| {
        let protected = s.add_node(Some(c.window), "textfield", Some("Protected"));
        s.nodes[protected].secure = true;
        s.nodes[c.other].focused = true;
        s.background.available = true;
        s.background.input_errors.push_back(Some(TakeoverErrorKind::Failed));
    });
    let e = engine(fake, "plan-flow-optional");
    let report = run(&e, json!({"window":first_window(&e),"items":[
        {"id":"missing","steps":[{"op":"press","optional":true,"name":"No such button"},{"op":"press","name":"other"}]},
        {"id":"field","steps":[{"op":"read","optional":true,"name":"Protected"},{"op":"press","name":"plus"}]},
        {"id":"app","steps":[{"op":"window","optional":true,"app":"1Password","timeoutMs":0},{"op":"press","name":"plus"}]},
        {"id":"input","steps":[{"op":"key","optional":true,"key":"w","background":true},{"op":"press","name":"plus"}]}
    ]}));
    let trace = report.to_json();
    assert_eq!(trace["skipped"], json!([{"id":"missing","step":0,"reason":"not_found"}]));
    let reasons: Vec<_> = report.failures.iter().map(|f| f.reason.as_str()).collect();
    assert_eq!(reasons, ["secure_field", "forbidden_app", "input_failed"]);
    assert_eq!(e.backend.log(), [format!("press:{}", c.other)]);
}

#[test]
fn plan_flow_cancellation_stops_a_repeat_before_more_actions() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let token = CancelToken::new();
    let interject = token.clone();
    fake.on_perform(move |_, node, _| {
        if node == c.plus {
            interject.cancel();
        }
    });
    let e = engine(fake, "plan-flow-cancel");
    let args = parse_run_args(&json!({"window":first_window(&e),"items":[{"steps":[
        {"op":"repeat","optional":true,"times":1000,"steps":[
            {"op":"press","optional":true,"name":"plus"},{"op":"press","name":"other"}
        ]}
    ]}]})).unwrap();
    let report = e.run(&args, &token).unwrap();
    assert_eq!(e.backend.log(), [format!("press:{}", c.plus)]);
    let trace = report.to_json();
    assert_eq!(trace["stopped"], json!({"reason":"cancelled","item":0,"step":[0,"steps",0,1]}));
    assert!(trace["skipped"].is_null());
}

#[test]
fn plan_flow_enforces_depth_and_a_non_skippable_global_step_limit() {
    let fake = FakeBackend::new();
    calc(&fake);
    let e = engine(fake, "plan-flow-limit");
    let window = first_window(&e);
    let mut step = json!({"op":"wait","ms":0});
    for _ in 0..9 {
        step = json!({"op":"repeat","times":1,"steps":[step]});
    }
    assert!(parse_run_args(&json!({"window":window,"items":[{"steps":[step]}]})).unwrap_err().contains("nesting"));
    let report = run(&e, json!({"window":window,"items":[
        {"steps":[{"op":"repeat","times":11,"optional":true,"steps":[
            {"op":"repeat","times":1000,"steps":[{"op":"wait","ms":0}]}
        ]}]},
        {"steps":[{"op":"press","name":"plus"}]}
    ]}));
    let trace = report.to_json();
    assert_eq!(trace["failures"][0]["reason"], "step_limit");
    assert_eq!(trace["failures"][0]["step"], json!([0,"steps",9,0,"steps",989,0]));
    assert_eq!(trace["notRun"], 1);
    assert!(trace["skipped"].is_null());
    assert!(e.backend.log().is_empty());
}

#[test]
fn plan_flow_disallows_new_behavior_in_unordered_plans() {
    let fake = FakeBackend::new();
    calc(&fake);
    let e = engine(fake, "plan-flow-unordered");
    let window = first_window(&e);
    for step in [
        json!({"op":"repeat","times":1,"steps":[{"op":"press","name":"plus"}]}),
        json!({"op":"press","name":"plus","optional":true}),
    ] {
        let args = parse_run_args(&json!({"window":window,"unordered":true,"items":[{"steps":[step]}]})).unwrap();
        assert_eq!(e.run(&args, &CancelToken::new()).unwrap_err().code, "invalid_arguments");
    }
    assert!(e.backend.log().is_empty());
}

#[test]
fn plan_flow_simultaneous_keys_are_released_on_a_cancelled_hold() {
    for cancel in [false, true] {
        let fake = FakeBackend::new();
        let c = calc(&fake);
        let token = CancelToken::new();
        fake.with(|s| {
            s.nodes[c.other].focused = true;
            if cancel {
                let token = token.clone();
                s.takeover.on_input = Some(Box::new(move |input| {
                    if input == "key_down:d" {
                        token.cancel();
                    }
                }));
            }
        });
        let e = engine(fake, "plan-flow-held-keys");
        let args = parse_run_args(&json!({"window":first_window(&e),"items":[{"steps":[
            {"op":"key","keys":["w","d"],"holdMs":50,"takeover":true}
        ]}]})).unwrap();
        let report = e.run(&args, &token).unwrap();
        assert_eq!(report.stopped.is_some(), cancel, "{:?}", report.failures);
        assert_eq!(e.backend.inputs(), ["key_down:w","key_down:d","key_up:d","key_up:w"]);
    }
}

#[test]
fn cancellation_stops_before_the_next_step() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let token = CancelToken::new();
    let hook_token = token.clone();
    let plus = c.plus;
    fake.on_perform(move |_: &mut FakeState, node, _| {
        if node == plus {
            hook_token.cancel();
        }
    });
    let e = engine(fake, "cancel");
    let w = first_window(&e);
    let step = json!({"op": "press", "target": {"role": "button", "name": "plus"}});
    let args = parse_run_args(&json!({"window": w, "items": [
        {"id": "first", "steps": [step.clone(), step.clone(), step.clone()]},
        {"id": "second", "steps": [step]},
    ]}))
    .unwrap();
    let r = e.run(&args, &token).unwrap();
    assert_eq!(e.backend.log().len(), 1, "no action after the cancel");
    let stopped = r.stopped.clone().expect("stopped");
    assert_eq!(stopped.reason, StopReason::Cancelled);
    assert_eq!(stopped.item, Some(json!("first")));
    assert_eq!(stopped.step, Some(1));
    assert_eq!(r.done, 0);
    assert_eq!(r.to_json()["stopped"]["reason"], json!("cancelled"));
}

#[test]
fn cancellation_interrupts_a_sleep() {
    let fake = FakeBackend::new();
    calc(&fake);
    let e = engine(fake, "cancel-sleep");
    let w = first_window(&e);
    let token = CancelToken::new();
    let t2 = token.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        t2.cancel();
    });
    let args =
        parse_run_args(&json!({"window": w, "items": [{"steps": [{"op": "wait", "ms": 10000}]}]}))
            .unwrap();
    let started = Instant::now();
    let r = e.run(&args, &token).unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(r.stopped.unwrap().reason, StopReason::Cancelled);
}

#[test]
fn user_input_stops_the_run() {
    for (interruption, expected) in [
        (Interruption::UserIntervened, StopReason::UserIntervened),
        (Interruption::UserAbort, StopReason::UserAbort),
    ] {
        let fake = FakeBackend::new();
        let c = calc(&fake);
        make_counter(&fake, &c);
        // Each press checks before resolving its target and again before acting.
        fake.script_guard(6, interruption);
        let e = engine(fake, "guard");
        let w = first_window(&e);
        let steps: Vec<_> = (0..6)
            .map(|_| json!({"op": "press", "target": {"role": "button", "name": "plus"}}))
            .collect();
        let r = run(
            &e,
            json!({"window": w, "items": [{"id": "x", "steps": steps}]}),
        );
        assert_eq!(
            e.backend.log().len(),
            3,
            "three steps ran before the interruption"
        );
        assert_eq!(r.stopped.as_ref().unwrap().reason, expected);
        assert_eq!(r.stopped.as_ref().unwrap().step, Some(3));
    }
}

#[test]
fn a_busy_input_lock_stops_the_run_before_any_action() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    make_counter(&fake, &c);
    let e = engine(fake, "lock");
    let w = first_window(&e);
    let other = InputLock::new(e.cfg.lock_path.clone());
    let held = other.acquire(Duration::from_millis(100), || false).unwrap();

    let args = parse_run_args(&json!({"window": w, "items": [
        {"id": 1, "steps": [{"op": "press", "target": {"role": "button", "name": "plus"}}]}]}))
    .unwrap();
    let started = Instant::now();
    let r = e.run(&args, &CancelToken::new()).unwrap();
    assert!(started.elapsed() >= Duration::from_millis(190));
    assert_eq!(r.stopped.unwrap().reason, StopReason::InputBusy);
    assert!(e.backend.log().is_empty());

    drop(held);
    let r = e.run(&args, &CancelToken::new()).unwrap();
    assert_eq!(r.done, 1);
}

#[test]
fn the_lock_is_released_when_the_run_ends() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    make_counter(&fake, &c);
    let e = engine(fake, "lock-release");
    let w = first_window(&e);
    let args = parse_run_args(
        &json!({"window": w, "items": [{"id": 1, "steps": [{"op": "wait", "ms": 1}]}]}),
    )
    .unwrap();
    e.run(&args, &CancelToken::new()).unwrap();
    let probe = InputLock::new(e.cfg.lock_path.clone());
    assert!(probe.acquire(Duration::from_millis(50), || false).is_ok());
}

#[test]
fn a_slow_app_cannot_hold_an_observation_beyond_the_walk_budget() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.with(|s| {
        let g = s.nodes[c.window].children[0];
        for i in 0..30 {
            s.add_button(g, &format!("b{i}"));
        }
        s.read_delay = Duration::from_millis(20);
    });
    let e = engine_with(fake, "budget", |cfg| {
        cfg.walk_budget = Duration::from_millis(150)
    });
    let w = first_window(&e);
    let started = Instant::now();
    let out = e.observe(&w, None, false).unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(out.contains("truncated at"), "{out}");
    assert!(out.matches("button").count() < 30, "{out}");
}

#[test]
fn cancelling_while_the_window_is_being_walked_stops_before_any_action() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.with(|s| {
        let g = s.nodes[c.window].children[0];
        for i in 0..40 {
            s.add_button(g, &format!("b{i}"));
        }
    });
    let e = engine(fake, "cancel-walk");
    let w = first_window(&e);
    e.backend.with(|s| s.read_delay = Duration::from_millis(15));
    let token = CancelToken::new();
    let t2 = token.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(60));
        t2.cancel();
    });
    let args = parse_run_args(&json!({"window": w, "items": [
        {"id": "x", "steps": [{"op": "press", "target": {"role": "button", "name": "b39"}}]}]}))
    .unwrap();
    let started = Instant::now();
    let r = e.run(&args, &token).unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(r.stopped.unwrap().reason, StopReason::Cancelled);
    assert!(e.backend.log().is_empty());
}

fn press_plus(target: serde_json::Value) -> serde_json::Value {
    json!({"op": "press", "target": target})
}

#[test]
fn bulk_tree_replaces_the_walk_for_many_query_targets() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    make_counter(&fake, &c);
    fake.with(|s| s.bulk = true);
    let e = engine(fake, "batch");
    let w = first_window(&e);
    let steps: Vec<_> = (0..12)
        .map(|_| press_plus(json!({"role": "button", "name": "plus"})))
        .collect();
    let r = run(
        &e,
        json!({"window": w, "items": [{"id": 1, "steps": steps,
            "expect": {"target": {"role": "statictext", "name": "Display"}, "equals": "12"}}]}),
    );
    assert_eq!((r.done, r.failures.len()), (1, 0), "{:?}", r.failures);
    assert_eq!(e.backend.with(|s| s.children_calls), 0, "no tree walk");
    assert_eq!(e.backend.with(|s| s.bulk_reads), 1);
    assert_eq!(e.backend.log().len(), 12);
}

#[test]
fn bulk_tree_keeps_ambiguity_and_not_found_checks() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.with(|s| {
        let g = s.nodes[c.window].children[0];
        s.add_button(g, "plus");
        s.bulk = true;
    });
    let e = engine(fake, "batch-ambiguous");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [
            {"id": "dup", "steps": [press_plus(json!({"role": "button", "name": "plus"}))]},
            {"id": "none", "steps": [press_plus(json!({"role": "button", "name": "minus"}))]},
            {"id": "one", "steps": [press_plus(json!({"role": "button", "name": "other"}))]},
        ]}),
    );
    assert_eq!(r.done, 1);
    assert_eq!(r.failures.len(), 2);
    assert_eq!(r.failures[0].reason, "ambiguous");
    let detail = r.failures[0].detail.as_deref().unwrap();
    assert!(detail.contains("2 elements match"), "{detail}");
    // The batch registered references, so the candidates can be told apart.
    assert!(
        detail.contains("e4 button") && detail.contains("e6 button"),
        "{detail}"
    );
    assert_eq!(r.failures[1].reason, "not_found");
    assert_eq!(e.backend.log(), vec![format!("press:{}", c.other)]);
    assert_eq!(e.backend.with(|s| s.children_calls), 0);
}

#[test]
fn bulk_tree_that_no_longer_matches_the_element_sends_nothing() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.with(|s| {
        // The batch still reports "plus"; the element has been relabelled since.
        s.nodes[c.plus].name = Some("minus".into());
        s.bulk_overrides
            .insert(c.plus, ("button".into(), Some("plus".into())));
        s.bulk = true;
    });
    let e = engine(fake, "batch-stale");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [{"id": "x", "steps": [
            press_plus(json!({"role": "button", "name": "plus"}))]}]}),
    );
    assert_eq!(r.done, 0);
    assert_eq!(r.failures[0].reason, "stale_ref");
    // The one retry took a fresh batch and failed the same way.
    assert_eq!(e.backend.with(|s| s.bulk_reads), 2);
    assert!(e.backend.log().is_empty());
}

#[test]
fn a_bulk_read_that_declines_falls_back_to_the_walk() {
    let fake = FakeBackend::new();
    calc(&fake);
    fake.with(|s| s.bulk = true);
    // The window has five elements, more than the batch may return.
    let e = engine_with(fake, "batch-limit", |cfg| cfg.snapshot_max_nodes = 3);
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [{"id": "x", "steps": [
            {"op": "focus", "target": {"role": "statictext", "name": "Display"}}]}]}),
    );
    assert_eq!((r.done, r.failures.len()), (1, 0), "{:?}", r.failures);
    assert_eq!(e.backend.with(|s| s.bulk_reads), 1);
    assert!(e.backend.with(|s| s.children_calls) > 0, "walked instead");
}

#[test]
fn cancelling_during_a_bulk_read_stops_before_any_action_and_registers_nothing() {
    let fake = FakeBackend::new();
    calc(&fake);
    fake.with(|s| s.bulk = true);
    let token = CancelToken::new();
    let t2 = token.clone();
    fake.on_bulk(move |_| t2.cancel());
    let e = engine(fake, "batch-cancel");
    let w = first_window(&e);
    let args = parse_run_args(&json!({"window": w, "items": [{"id": "x", "steps": [
        press_plus(json!({"role": "button", "name": "plus"}))]}]}))
    .unwrap();
    let r = e.run(&args, &token).unwrap();
    assert_eq!(r.stopped.unwrap().reason, StopReason::Cancelled);
    assert!(e.backend.log().is_empty());
    assert!(e.refs.lock().unwrap().get(1).is_none());
}

fn named_press(e: &Engine<FakeBackend>, window: &str, name: &str) -> RunReport {
    run(
        e,
        json!({"window": window, "items": [{"steps": [
            press_plus(json!({"role": "button", "name": name}))
        ]}]}),
    )
}

fn tracked_calc(name: &str) -> (Engine<FakeBackend>, Calc, String) {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.with(|s| s.follow = true);
    let e = engine(fake, name);
    let w = first_window(&e);
    (e, c, w)
}

#[test]
fn unchanged_runs_check_only_container_counts_and_verify_targets_live() {
    let (e, c, w) = tracked_calc("tracked-runs");
    make_counter(&e.backend, &c);
    let read_counts = || {
        e.backend.with(|s| {
            (
                s.reads,
                s.children_calls,
                s.read_many_calls,
                s.count_only_calls,
            )
        })
    };
    let plan = |expected: &str| {
        json!({"window": w, "items": [{
            "steps": [press_plus(json!({"role": "button", "name": "plus"}))],
            "expect": {"target": {"role": "statictext", "name": "Display"}, "equals": expected}
        }]})
    };
    assert_eq!(run(&e, plan("1")).done, 1);
    let (reads, children, batches, counts) = read_counts();
    assert_eq!((reads, children, counts), (8, 5, 0), "one live walk");
    assert_eq!(run(&e, plan("2")).done, 1);
    assert_eq!(
        read_counts(),
        (reads + 3, children + 2, batches + 2, counts + 2)
    );
    assert_eq!(run(&e, plan("3")).done, 1);
    assert_eq!(
        read_counts(),
        (reads + 6, children + 4, batches + 4, counts + 4)
    );
}

#[test]
fn a_live_observation_seeds_the_next_run_without_another_tree_read() {
    let (e, _, w) = tracked_calc("observe-then-run");
    e.backend.with(|s| s.bulk = true);
    e.observe(&w, None, true).unwrap();
    let reads = e.backend.with(|s| s.reads);
    assert_eq!(named_press(&e, &w, "plus").done, 1);
    assert_eq!(
        e.backend
            .with(|s| (s.reads, s.bulk_reads, s.count_only_calls)),
        (reads + 2, 1, 2)
    );
}

#[test]
fn an_unreported_child_added_to_an_empty_container_can_make_a_target_ambiguous() {
    let (e, c, w) = tracked_calc("tracked-unreported-duplicate");
    let empty = e
        .backend
        .with(|s| s.add_node(Some(c.window), "group", None));
    assert_eq!(named_press(&e, &w, "plus").done, 1);
    e.backend.with(|s| s.add_button(empty, "plus"));
    let result = named_press(&e, &w, "plus");
    assert_eq!(result.failures[0].reason, "ambiguous");
    assert_eq!(e.backend.log(), [format!("press:{}", c.plus)]);
}

#[test]
fn a_child_reported_during_verification_can_make_a_target_ambiguous() {
    let (e, c, w) = tracked_calc("tracked-barrier");
    e.observe(&w, None, false).unwrap();
    let (win, plus, other) = (c.window, c.plus, c.other);
    e.backend.on_perform(move |s, node, _| {
        if node == other {
            let group = s.nodes[win].children[0];
            s.add_button(group, "plus");
            s.report_when_read(plus, Change::Children(FakeEl(group)));
        }
    });
    let result = run(
        &e,
        json!({"window": w, "items": [{"steps": [
            press_plus(json!({"role": "button", "name": "other"})),
            press_plus(json!({"role": "button", "name": "plus"}))
        ]}]}),
    );
    assert_eq!(result.failures[0].reason, "ambiguous");
    assert_eq!(result.failures[0].step, Some(1));
    assert_eq!(e.backend.log(), [format!("press:{other}")]);
}

#[test]
fn reported_identity_updates_share_the_verification_flight() {
    let (e, c, w) = tracked_calc("tracked-rename");
    assert_eq!(named_press(&e, &w, "plus").done, 1);
    e.backend
        .with(|s| s.nodes[c.other].name = Some("another".into()));
    e.backend.report(Change::Identity(FakeEl(c.other)));
    let before = e
        .backend
        .with(|s| (s.reads, s.children_calls, s.read_many_calls));
    assert_eq!(named_press(&e, &w, "plus").done, 1);
    assert_eq!(
        e.backend
            .with(|s| (s.reads, s.children_calls, s.read_many_calls)),
        (before.0 + 3, before.1 + 2, before.2 + 1)
    );
    assert_eq!(named_press(&e, &w, "another").done, 1);
    assert_eq!(e.backend.log().last(), Some(&format!("press:{}", c.other)));
}

#[test]
fn unreported_identity_mismatch_is_not_acted_on() {
    let (e, c, w) = tracked_calc("unreported-rename");
    assert_eq!(named_press(&e, &w, "plus").done, 1);
    e.backend
        .with(|s| s.nodes[c.plus].name = Some("minus".into()));
    let result = named_press(&e, &w, "plus");
    assert_eq!(result.failures[0].reason, "not_found");
    assert_eq!(e.backend.log(), [format!("press:{}", c.plus)]);
}

#[test]
fn a_lost_position_forces_one_live_rebuild() {
    let (e, c, w) = tracked_calc("tracked-position-lost");
    assert_eq!(named_press(&e, &w, "plus").done, 1);
    e.backend.lose_position();
    e.backend
        .with(|s| s.nodes[c.plus].name = Some("replacement".into()));
    let before = e.backend.with(|s| s.reads);
    assert_eq!(named_press(&e, &w, "replacement").done, 1);
    assert_eq!(e.backend.with(|s| s.reads) - before, 7);
    assert_eq!(named_press(&e, &w, "replacement").done, 1);
    assert_eq!(e.backend.with(|s| s.reads) - before, 9);
}

#[test]
fn a_removed_subtree_is_missing_after_one_live_rebuild() {
    let (e, c, w) = tracked_calc("tracked-remove");
    assert_eq!(named_press(&e, &w, "plus").done, 1);
    e.backend.with(|s| s.nodes[c.window].children.clear());
    e.backend.report(Change::Children(FakeEl(c.window)));
    let before = e.backend.with(|s| (s.reads, s.children_calls));
    let result = named_press(&e, &w, "plus");
    assert_eq!(result.failures[0].reason, "not_found");
    assert_eq!(
        e.backend.with(|s| (s.reads, s.children_calls)),
        (before.0 + 2, before.1 + 3)
    );
    assert_eq!(e.backend.log(), [format!("press:{}", c.plus)]);
}

#[test]
fn tracked_runs_match_live_runs_through_seeded_tree_mutations() {
    const ROLES: [&str; 2] = ["button", "checkbox"];
    const NAMES: [&str; 8] = [
        "One", "Two", "Three", "Four", "Five", "Six", "Seven", "Eight",
    ];

    fn fixture(follow: bool) -> (FakeBackend, [usize; 2]) {
        let fake = FakeBackend::new();
        let win = fake.add_app_window("Test", None, "test", "Tree");
        let parents = fake.with(|s| {
            s.follow = follow;
            let left = s.add_node(Some(win), "group", Some("left"));
            let right = s.add_node(Some(win), "group", Some("right"));
            for (side, parent) in [left, right].into_iter().enumerate() {
                for name in NAMES.iter().take(4) {
                    let el = s.add_button(parent, name);
                    s.nodes[el].role = ROLES[side].into();
                }
            }
            [left, right]
        });
        (fake, parents)
    }

    fn mutate(s: &mut FakeState, parents: [usize; 2], draw: u32) {
        let side = ((draw >> 8) & 1) as usize;
        let parent = parents[side];
        let other = parents[1 - side];
        let choice = (draw >> 12) as usize;
        let name = NAMES[choice % NAMES.len()];
        let role = ROLES[(choice >> 3) % ROLES.len()];
        let len = s.nodes[parent].children.len();
        let el = (len > 0).then(|| s.nodes[parent].children[choice % len]);
        match (draw % 6, el) {
            (0, Some(el)) => {
                s.nodes[el].name = Some(name.into());
                s.nodes[el].role = role.into();
                s.report(Change::Identity(FakeEl(el)));
            }
            (1, Some(_)) => {
                let moved = s.nodes[parent].children.remove(choice % len);
                s.nodes[other].children.insert(0, moved);
                s.report(Change::Children(FakeEl(parent)));
                if draw & 512 != 0 {
                    s.report(Change::Children(FakeEl(other)));
                }
            }
            (2, Some(_)) => {
                let removed = s.nodes[parent].children.remove(choice % len);
                s.nodes[removed].dead = true;
                s.report(Change::Children(FakeEl(parent)));
            }
            _ => {
                let el = s.add_button(parent, name);
                s.nodes[el].role = role.into();
                if draw & 512 != 0 {
                    s.report(Change::Children(FakeEl(parent)));
                }
            }
        }
    }

    let (fake, parents) = fixture(true);
    let tracked = engine(fake, "seeded-tracked-runs");
    let (fake, live_parents) = fixture(false);
    let live = engine(fake, "seeded-live-runs");
    let tw = first_window(&tracked);
    let lw = first_window(&live);
    let mut seed = 0x9e37_79b9u32;
    for tick in 0..80 {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        tracked.backend.with(|s| mutate(s, parents, seed));
        live.backend.with(|s| mutate(s, live_parents, seed));
        let role = ROLES[((seed >> 24) as usize) % ROLES.len()];
        let name = NAMES[((seed >> 28) as usize) % NAMES.len()];
        let attempt = |e: &Engine<FakeBackend>, w: &str| {
            let r = run(
                e,
                json!({"window": w, "items": [{"steps": [
                    press_plus(json!({"role": role, "name": name}))
                ]}]}),
            );
            let failure = r.failures.into_iter().map(|f| f.reason).collect::<Vec<_>>();
            let actions = e.backend.with(|s| std::mem::take(&mut s.log));
            (r.done, failure, actions)
        };
        assert_eq!(
            attempt(&tracked, &tw),
            attempt(&live, &lw),
            "mutation {tick}: {role} {name}"
        );
    }
}

#[test]
fn diff_reads_live_name_focus_and_value_changes_without_reports() {
    let (e, c, w) = tracked_calc("live-diff");
    e.observe(&w, None, false).unwrap();
    let before = e.backend.with(|s| (s.reads, s.children_calls));
    e.backend.with(|s| {
        s.nodes[c.plus].name = Some("renamed".into());
        s.nodes[c.other].focused = true;
        s.nodes[c.display].value = Some("42".into());
    });
    let diff = e.observe(&w, None, true).unwrap();
    assert!(diff.contains("+ button \"renamed\""), "{diff}");
    assert!(
        diff.contains("~ button \"other\" [ref=e5] (focused)"),
        "{diff}"
    );
    assert!(
        diff.contains("~ statictext \"Display\" [ref=e3]: \"42\""),
        "{diff}"
    );
    assert_eq!(
        e.backend.with(|s| (s.reads, s.children_calls)),
        (before.0 + 6, before.1 + 5)
    );
}

#[test]
fn bulk_observations_never_expose_secure_values() {
    let (e, c, w) = tracked_calc("tracked-secure");
    let field = e.backend.with(|s| {
        s.bulk = true;
        s.leak_secure_values = true;
        let field = s.add_node(Some(c.window), "textbox", Some("Password"));
        s.nodes[field].secure = true;
        s.nodes[field].value = Some("first-secret".into());
        field
    });
    assert!(!e.observe(&w, None, false).unwrap().contains("first-secret"));
    e.backend.with(|s| {
        s.nodes[field].name = Some("New password".into());
        s.nodes[field].value = Some("second-secret".into());
        s.report(Change::Identity(FakeEl(field)));
    });
    let diff = e.observe(&w, None, true).unwrap();
    assert!(diff.contains("+ textbox \"New password\""), "{diff}");
    assert!(!diff.contains("secret"), "{diff}");
    assert_eq!(e.backend.with(|s| s.bulk_reads), 2);
}

#[test]
fn observations_cut_by_depth_or_node_limit_do_not_seed_the_tracker() {
    for (max_depth, max_nodes) in [(Some(1), 800), (None, 4)] {
        let fake = FakeBackend::new();
        calc(&fake);
        fake.with(|s| s.follow = true);
        let e = engine_with(fake, "tracked-incomplete", |cfg| cfg.max_nodes = max_nodes);
        let w = first_window(&e);
        e.observe(&w, max_depth, false).unwrap();
        let before = e.backend.with(|s| s.children_calls);
        e.observe(&w, max_depth, true).unwrap();
        assert!(e.backend.with(|s| s.children_calls) > before);
        assert!(e.tracked.lock().unwrap().is_empty());
    }
}

#[test]
fn lists_that_do_not_report_their_rows_are_relisted_even_at_the_same_count() {
    let (e, c, w) = tracked_calc("silent-list");
    let group = e.backend.with(|s| {
        let group = s.nodes[c.window].children[0];
        s.nodes[group].reports = Reports::NotChildren;
        group
    });
    assert_eq!(named_press(&e, &w, "plus").done, 1);
    let new = e.backend.with(|s| {
        s.nodes[group].children.retain(|&el| el != c.plus);
        s.add_button(group, "plus")
    });
    let counts = e.backend.with(|s| s.count_only_calls);
    assert_eq!(named_press(&e, &w, "plus").done, 1);
    assert_eq!(
        e.backend.with(|s| s.count_only_calls),
        counts + 1,
        "only the window is counted"
    );
    assert_eq!(
        e.backend.log(),
        [format!("press:{}", c.plus), format!("press:{new}")]
    );
}

#[test]
fn windows_with_elements_that_report_nothing_are_never_kept() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.with(|s| {
        s.follow = true;
        s.nodes[c.other].reports = Reports::Nothing;
    });
    let e = engine(fake, "silent");
    let w = first_window(&e);
    e.observe(&w, None, false).unwrap();
    assert!(e.tracked.lock().unwrap().is_empty());
    e.backend
        .with(|s| s.nodes[c.other].name = Some("renamed".into()));
    let d = e.observe(&w, None, true).unwrap();
    assert!(d.contains("renamed"), "{d}");
    let r = run(
        &e,
        json!({"window": w, "items": [{"id": "x", "steps": [
            press_plus(json!({"role": "button", "name": "renamed"}))]}]}),
    );
    assert_eq!(r.done, 1);
    assert!(e.tracked.lock().unwrap().is_empty());

    // The same when such an element appears in a window that is followed.
    let e = {
        let fake = FakeBackend::new();
        let c = calc(&fake);
        fake.with(|s| s.follow = true);
        let e = engine(fake, "silent-later");
        let w = first_window(&e);
        e.observe(&w, None, false).unwrap();
        assert_eq!(e.tracked.lock().unwrap().len(), 1);
        e.backend.with(|s| {
            let g = s.nodes[c.window].children[0];
            let cell = s.add_button(g, "cell");
            s.nodes[cell].reports = Reports::Nothing;
            s.report(Change::Children(FakeEl(g)));
        });
        assert_eq!(named_press(&e, &w, "cell").done, 1);
        e
    };
    assert!(e.tracked.lock().unwrap().is_empty());
}

#[test]
fn a_named_app_needs_the_complete_list_only_when_a_match_shows_no_window() {
    for (bare, complete) in [(vec![], 0), (vec![2], 1), (vec![1, 2], 1)] {
        let fake = FakeBackend::new();
        for title in ["First", "Second"] {
            fake.add_app_window("Editor", None, "editor", title);
        }
        let pids: Vec<_> = fake.apps().unwrap().iter().map(|app| app.pid).collect();
        fake.with(|s| {
            s.quick_without_windows = Some(bare.iter().map(|n| pids[n - 1]).collect());
            s.complete_app_lists = 0;
        });
        let e = Engine::new(fake, EngineConfig::default());
        assert_eq!(e.windows(Some("editor")).unwrap().windows.len(), 2);
        assert_eq!(e.backend.with(|s| s.complete_app_lists), complete);
        // A part of the name could mean an app outside the quick list.
        assert_eq!(e.windows(Some("edit")).unwrap().windows.len(), 2);
        assert_eq!(e.backend.with(|s| s.complete_app_lists), complete + 1);
    }
}

struct BatchedFake(FakeBackend);

impl Backend for BatchedFake {
    type Element = FakeEl;
    const BATCH: usize = 8;

    fn apps(&self) -> BackendResult<Vec<AppInfo>> {
        self.0.apps()
    }

    fn windows(&self, app: &AppInfo) -> BackendResult<Vec<WindowInfo<FakeEl>>> {
        self.0.windows(app)
    }

    fn read(&self, el: &FakeEl, opts: ReadOpts) -> BackendResult<NodeInfo> {
        self.0.read(el, opts)
    }

    fn children(&self, el: &FakeEl, limit: usize) -> BackendResult<Children<FakeEl>> {
        self.0.children(el, limit)
    }

    fn read_many(&self, reads: &[(FakeEl, ReadOpts)]) -> Vec<BackendResult<NodeInfo>> {
        self.0.read_many(reads)
    }

    fn children_many(&self, els: &[FakeEl], limit: usize) -> Vec<BackendResult<Children<FakeEl>>> {
        self.0.children_many(els, limit)
    }

    fn perform(&self, el: &FakeEl, action: ActionKind<'_>) -> BackendResult<()> {
        self.0.perform(el, action)
    }

    fn set_value(&self, el: &FakeEl, value: &ValueArg) -> BackendResult<()> {
        self.0.set_value(el, value)
    }

    fn insert_text(&self, el: &FakeEl, text: &str, at: InsertAt) -> BackendResult<()> {
        self.0.insert_text(el, text, at)
    }

    fn focus(&self, el: &FakeEl) -> BackendResult<()> {
        self.0.focus(el)
    }

    fn capture(&self, request: &CaptureRequest<'_, FakeEl>) -> BackendResult<Capture> {
        self.0.capture(request)
    }

    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }

    fn input_guard(&self, app: Option<&AppInfo>) -> Box<dyn InputGuard> {
        self.0.input_guard(app)
    }
}

#[test]
fn batched_walk_matches_the_per_element_walk_at_every_depth_and_node_limit() {
    fn fixture() -> FakeBackend {
        let fake = FakeBackend::new();
        let c = calc(&fake);
        fake.with(|s| {
            let first_group = s.nodes[c.window].children[0];
            for j in 0..5 {
                let g = s.add_node(Some(c.window), "group", Some(&format!("group{j}")));
                for i in 0..4 {
                    let leaf = s.add_button(g, &format!("button{i}"));
                    if (i + j) % 3 == 0 {
                        s.add_node(Some(leaf), "label", Some("nested"));
                    }
                    if i == 0 && j % 2 == 0 {
                        s.nodes[leaf].dead = true;
                    }
                }
                s.nodes[g].children.extend([c.plus, first_group]);
            }
        });
        fake
    }

    let single = Engine::new(fixture(), EngineConfig::default());
    let batched = Engine::new(BatchedFake(fixture()), EngineConfig::default());
    let (root, max_limit) = single
        .backend
        .with(|s| (FakeEl(s.apps[0].1[0]), s.nodes.len() + 1));
    for depth in [0, 1, 2, 3, 4, usize::MAX] {
        for limit in 0..=max_limit {
            let a = single
                .collect_tree(&root, depth, limit, ReadOpts::IDENTITY, &|| false)
                .unwrap();
            let b = batched
                .collect_tree(&root, depth, limit, ReadOpts::IDENTITY, &|| false)
                .unwrap();
            assert_eq!(
                format!("{:?}", a.tree),
                format!("{:?}", b.tree),
                "depth {depth}, limit {limit}"
            );
        }
    }
    assert!(
        batched.backend.0.with(|s| s.children_many_calls)
            < single.backend.with(|s| s.children_many_calls)
    );
    assert!(
        batched.backend.0.with(|s| s.read_many_calls) < single.backend.with(|s| s.read_many_calls)
    );
}

#[test]
fn a_cancel_that_arrives_while_the_target_is_checked_sends_nothing() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let e = engine(fake, "cancel-verify");
    let w = first_window(&e);
    let tree = e.observe(&w, None, false).unwrap();
    let plus_ref = ref_of(&tree, "button \"plus\"");
    let token = CancelToken::new();
    let t2 = token.clone();
    let plus = c.plus;
    e.backend.on_read(move |node| {
        if node == plus {
            t2.cancel();
        }
    });
    let args = parse_run_args(&json!({"window": w, "items": [{"id": "x", "steps": [
        press_plus(json!(plus_ref))]}]}))
    .unwrap();
    let r = e.run(&args, &token).unwrap();
    let stopped = r.stopped.expect("stopped");
    assert_eq!(stopped.reason, StopReason::Cancelled);
    assert_eq!(stopped.step, Some(0));
    assert!(e.backend.log().is_empty());
}

#[test]
fn run_report_json_contains_only_what_happened() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    make_counter(&fake, &c);
    let e = engine(fake, "json");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [{"id": "ok", "steps": [{"op": "press", "target": {"role": "button", "name": "plus"}}]}]}),
    );
    let j = r.to_json();
    assert_eq!(j["window"], json!(w));
    assert_eq!(j["done"], json!(1));
    assert_eq!(j["total"], json!(1));
    assert_eq!(j["failures"], json!([]));
    assert!(j.get("stopped").is_none());
    assert!(j.get("notRun").is_none());
    assert!(j.get("warnings").is_none());
    assert!(j["ms"].is_u64());
}

const PRESS_PLUS: &str = r#"[{"id": "a", "steps": [{"op": "press", "target": {"role": "button", "name": "plus"}}],
    "expect": {"target": {"role": "statictext", "name": "Display"}, "equals": "1"}}]"#;

fn press_plus_plan(extra: serde_json::Value) -> serde_json::Value {
    let mut args =
        json!({ "items": serde_json::from_str::<serde_json::Value>(PRESS_PLUS).unwrap() });
    args.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    args
}

#[test]
fn run_by_app_name_needs_no_prior_window_listing() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    make_counter(&fake, &c);
    let e = engine(fake, "run-app");
    // No desktop_windows call first: the app name alone selects the window.
    for (i, app) in ["calculator", "com.apple.CALCULATOR", "Calc"]
        .into_iter()
        .enumerate()
    {
        let r = run(&e, press_plus_plan(json!({ "app": app })));
        assert_eq!((r.done, r.total), (1, 1), "{app}");
        assert!(r.failures.is_empty(), "{app}");
        assert_eq!(r.window.as_deref(), Some("w1"));
        assert_eq!(e.backend.log().len(), i + 1);
        e.backend
            .with(|s| s.nodes[c.display].value = Some("0".into()));
    }
}

#[test]
fn run_by_app_uses_the_window_id_of_desktop_windows() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    make_counter(&fake, &c);
    fake.add_app_window("Notes", None, "Notes", "Notes");
    let e = engine(fake, "run-app-id");
    let r = run(&e, press_plus_plan(json!({ "app": "Calculator" })));
    assert_eq!(r.to_json()["window"], json!("w1"));

    let listed = e.windows(None).unwrap();
    let calc_row = listed
        .windows
        .iter()
        .find(|w| w.app == "Calculator")
        .unwrap();
    assert_eq!(Some(calc_row.id.as_str()), r.window.as_deref());
    assert!(e.observe(&calc_row.id, None, false).is_ok());

    // Asking by id afterwards reaches the same window and reports the same id.
    e.backend
        .with(|s| s.nodes[c.display].value = Some("0".into()));
    let by_id = run(&e, press_plus_plan(json!({ "window": calc_row.id })));
    assert_eq!(by_id.window, r.window);
    assert_eq!(by_id.done, 1);
}

#[test]
fn run_needs_exactly_one_of_window_and_app() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    make_counter(&fake, &c);
    let e = engine(fake, "run-both");
    let w = first_window(&e);

    for args in [
        press_plus_plan(json!({ "window": w, "app": "Calculator" })),
        press_plus_plan(json!({})),
        press_plus_plan(json!({ "app": "  " })),
        press_plus_plan(json!({ "app": 5 })),
    ] {
        let out = crate::tools::call(&e, "desktop_run", &args, &CancelToken::new()).unwrap();
        assert!(out.is_error, "{args}");
        let v = out.structured.unwrap();
        assert_eq!(v["error"], "invalid_arguments", "{args}");
        assert!(
            v["message"].as_str().unwrap().contains("app"),
            "{}",
            v["message"]
        );
    }
    assert!(
        e.backend.log().is_empty(),
        "nothing may run on bad arguments"
    );
}

#[test]
fn run_by_app_without_a_matching_window_fails() {
    let fake = FakeBackend::new();
    calc(&fake);
    // An app that is running but has no window.
    fake.with(|s| {
        let (app, _) = s.apps[0].clone();
        s.apps.push((
            AppInfo {
                name: "Daemon".into(),
                bundle_id: None,
                process: "daemon".into(),
                pid: app.pid + 50,
                aliases: Vec::new(),
                handle: String::new(),
            },
            Vec::new(),
        ));
    });
    let e = engine(fake, "run-none");
    for app in ["Nonexistent", "Daemon"] {
        let args = parse_run_args(&press_plus_plan(json!({ "app": app }))).unwrap();
        let err = e.run(&args, &CancelToken::new()).unwrap_err();
        assert_eq!(err.code, "no_window", "{app}");
        assert!(err.message.contains(app), "{}", err.message);
        assert!(err.message.contains("w1 \"Calculator\" (Calculator)"), "{}", err.message);
    }
    assert!(e.backend.log().is_empty());
}

#[test]
fn run_by_app_with_several_windows_lists_the_candidates_and_runs_nothing() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    make_counter(&fake, &c);
    fake.with(|s| {
        let second = s.add_node(None, "window", Some("Scientific"));
        s.apps[0].1.push(second);
    });
    let e = engine(fake, "run-many");
    let args = parse_run_args(&press_plus_plan(json!({ "app": "Calculator" }))).unwrap();
    let err = e.run(&args, &CancelToken::new()).unwrap_err();
    assert_eq!(err.code, "ambiguous_window");
    assert!(err.message.contains("\"Calculator\""), "{}", err.message);
    assert!(err.message.contains("\"Scientific\""), "{}", err.message);
    assert!(e.backend.log().is_empty());

    // The listed ids work with `window`.
    let id = e.windows(Some("Calculator")).unwrap().windows[1].id.clone();
    assert!(err.message.contains(&id), "{}", err.message);
    let args = parse_run_args(&press_plus_plan(json!({ "window": id }))).unwrap();
    assert!(e.run(&args, &CancelToken::new()).is_ok());
}

#[test]
fn run_by_app_refuses_hidden_apps() {
    let fake = FakeBackend::new();
    calc(&fake);
    fake.add_app_window(
        "1Password",
        Some("com.1password.1password"),
        "1Password",
        "Vault",
    );
    let e = engine(fake, "run-forbidden");
    for app in ["1Password", "com.1password.1password", "1pass"] {
        let args = parse_run_args(&press_plus_plan(json!({ "app": app }))).unwrap();
        let err = e.run(&args, &CancelToken::new()).unwrap_err();
        assert_eq!(err.code, "forbidden_app", "{app}");
    }
    assert!(e.backend.log().is_empty());
}

// --- takeover: click, key and type --------------------------------------------------------

fn calc_with_frames(fake: &FakeBackend) -> Calc {
    let c = calc(fake);
    fake.with(|s| {
        s.nodes[c.plus].frame = Some(Rect::new(100.0, 100.0, 40.0, 20.0));
        s.nodes[c.other].frame = Some(Rect::new(200.0, 100.0, 40.0, 20.0));
    });
    c
}

fn click_plus() -> serde_json::Value {
    json!({"op": "click", "target": {"role": "button", "name": "plus"}, "takeover": true})
}

fn failure_reasons(r: &RunReport) -> Vec<(String, String)> {
    r.failures
        .iter()
        .map(|f| (f.id.to_string(), f.reason.clone()))
        .collect()
}

#[test]
fn a_takeover_starts_with_the_first_synthetic_step_and_ends_once_with_the_run() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    let e = engine(fake, "takeover-once");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [
            {"id": "a", "steps": [{"op": "wait", "ms": 1}, click_plus()]},
            {"id": "b", "steps": [{"op": "type", "text": "한글 abc", "takeover": true}]},
            {"id": "c", "steps": [{"op": "key", "key": "Cmd+Shift+G", "takeover": true},
                                  {"op": "key", "key": "escape", "takeover": true}]},
        ]}),
    );
    assert_eq!((r.done, r.total), (3, 3), "{:?}", r.failures);
    assert_eq!(
        e.backend.takeover_events(),
        [
            "banner:start",
            "activate:Calculator",
            "banner:stop",
            "restore:front",
            "restore:cursor"
        ]
    );
    assert_eq!(
        e.backend.inputs(),
        [
            "click:120,110",
            "type:한글 abc",
            "key:cmd+shift+g",
            "key:escape"
        ]
    );
    assert!(r.warnings.is_empty());
}

#[test]
fn a_run_without_synthetic_steps_never_touches_the_pointer_or_the_banner() {
    let fake = FakeBackend::new();
    let c = calc_with_frames(&fake);
    make_counter(&fake, &c);
    let e = engine(fake, "takeover-none");
    let w = first_window(&e);
    let r = run(&e, press_plus_plan(json!({ "window": w })));
    assert_eq!(r.done, 1);
    assert!(e.backend.takeover_events().is_empty());
    assert!(e.backend.inputs().is_empty());
}

#[test]
fn a_delayed_password_click_blocks_following_synthetic_keyboard_input() {
    for delivery in ["takeover", "background"] {
        let fake = FakeBackend::new();
        let calc = calc_with_frames(&fake);
        fake.with(|state| {
            state.background.available = true;
            let password = &mut state.nodes[calc.plus];
            password.secure = true;
            password.role = "securetextfield".into();
            password.name = Some("Password".into());
        });
        // The toolkit has not published the password control's focus yet.
        // The fake backend would otherwise accept both synthetic keyboard steps.
        let e = engine(fake, &format!("password-click-{delivery}"));
        let w = first_window(&e);
        let r = run(
            &e,
            json!({"window": w, "items": [
                {"id": "click", "steps": [{"op": "click", "target": {"role": "securetextfield", "name": "Password"}, (delivery): true}]},
                {"id": "type", "steps": [{"op": "type", "text": "x", (delivery): true}]},
                {"id": "key", "steps": [{"op": "key", "key": "a", (delivery): true}]}
            ]}),
        );
        assert_eq!(r.done, 1, "{delivery}: {:?}", r.failures);
        assert_eq!(
            failure_reasons(&r),
            [
                ("\"type\"".into(), "secure_field".into()),
                ("\"key\"".into(), "secure_field".into())
            ],
        );
        assert_eq!(e.backend.inputs().len(), 1, "only the click was sent");
    }
}

#[test]
fn pending_password_focus_guards_every_input_route() {
    let keyboard = [
        json!({"op": "type", "text": "bad", "takeover": true}),
        json!({"op": "key", "key": "a", "takeover": true}),
    ];
    let point = json!({"name": "Password"});
    let cases = [
        (
            "group",
            json!({"op": "click", "target": {"name": "Login"}, "takeover": true}),
            1,
        ),
        (
            "hit-error",
            json!({"op": "click", "target": {"name": "Login"}, "takeover": true}),
            1,
        ),
        (
            "drag",
            json!({"op": "drag", "from": point, "to": {"name": "other"}, "takeover": true}),
            2,
        ),
        (
            "modified-click",
            json!({"op": "click", "target": point, "modifiers": ["shift"], "takeover": true}),
            0,
        ),
        (
            "modified-drag",
            json!({"op": "drag", "from": point, "to": {"name": "other"}, "modifiers": ["shift"], "takeover": true}),
            0,
        ),
        (
            "modified-scroll",
            json!({"op": "scroll", "target": point, "dy": 20, "modifiers": ["shift"], "takeover": true}),
            0,
        ),
        (
            "tab",
            json!({"op": "key", "key": "tab", "takeover": true}),
            1,
        ),
        (
            "return",
            json!({"op": "key", "key": "return", "takeover": true}),
            1,
        ),
        (
            "press",
            json!({"op": "press", "target": {"name": "other"}}),
            0,
        ),
    ];
    let mut problems = Vec::new();
    for (name, step, sent) in cases {
        let fake = FakeBackend::new();
        let calc = calc_with_frames(&fake);
        fake.with(|s| {
            let group = s.nodes[calc.window].children[0];
            s.nodes[group].name = Some("Login".into());
            s.nodes[group].frame = s.nodes[calc.plus].frame;
            s.nodes[calc.plus].secure = true;
            s.nodes[calc.plus].role = "securetextfield".into();
            s.nodes[calc.plus].name = Some("Password".into());
            s.nodes[calc.other].focused = true;
            if name == "hit-error" {
                s.pointer_lookup_error = Some(crate::backend::ErrorKind::Busy);
            }
            if matches!(name, "tab" | "return" | "press") {
                // The first read after the operation still reports the old focus.
                s.next_focus
                    .extend([calc.other, calc.other, calc.plus, calc.plus].map(|el| Ok(Some(el))));
            }
            if sent == 0 && name != "press" {
                // Rejected modified pointers must not prevent normal keys later.
                s.nodes[calc.other].focused = false;
            }
        });
        let e = engine(fake, name);
        let w = first_window(&e);
        let mut items = vec![json!({"id": "action", "steps": [step]})];
        if sent != 0 || name == "press" {
            items.extend(keyboard.iter().map(|step| json!({"steps": [step]})));
        }
        let r = run(&e, json!({"window": w, "items": items}));
        let expected = if sent == 0 && name != "press" { 1 } else { 2 };
        let inputs = e.backend.inputs();
        if r.failures.len() != expected
            || r.failures.iter().any(|f| f.reason != "secure_field")
            || inputs.len() != sent
        {
            problems.push(format!("{name}: {:?}, {inputs:?}", r.failures));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn password_focus_splits_tab_inside_synthetic_text() {
    let fake = FakeBackend::new();
    let calc = calc_with_frames(&fake);
    fake.with(|s| {
        s.nodes[calc.plus].secure = true;
        s.nodes[calc.plus].role = "securetextfield".into();
        s.nodes[calc.other].focused = true;
        s.next_focus
            .extend([calc.other, calc.other, calc.plus].map(|el| Ok(Some(el))));
    });
    let e = engine(fake, "type-tab-to-password");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [{"steps": [
            {"op": "type", "text": "name\tsecret", "takeover": true}
        ]}]}),
    );
    assert_eq!(r.failures[0].reason, "secure_field");
    assert_eq!(e.backend.inputs(), ["type:name", "type:\t"]);
}

#[test]
fn undelivered_password_click_and_window_switch_do_not_block_typing() {
    for failed in [false, true] {
        let fake = FakeBackend::new();
        let calc = calc_with_frames(&fake);
        fake.add_app_window("Terminal", None, "Terminal", "Terminal");
        fake.with(|s| {
            s.nodes[calc.plus].secure = true;
            s.nodes[calc.plus].role = "securetextfield".into();
            s.nodes[calc.plus].name = Some("Password".into());
            s.nodes[calc.other].focused = true;
            s.background.available = true;
            if failed {
                s.background
                    .input_errors
                    .push_back(Some(TakeoverErrorKind::Occluded));
            }
        });
        let e = engine(
            fake,
            if failed {
                "password-refused"
            } else {
                "password-switch"
            },
        );
        let w = e
            .windows(None)
            .unwrap()
            .windows
            .into_iter()
            .find(|w| w.title == "Calculator")
            .unwrap()
            .id;
        let mut items = vec![json!({"id": "click", "steps": [
            {"op": "click", "target": {"name": "Password"}, "background": true}
        ]})];
        if !failed {
            items.push(json!({"steps": [{"op": "window", "title": "Terminal", "timeoutMs": 0}]}));
        }
        items.push(json!({"id": "type", "steps": [{"op": "type", "text": "ordinary", "background": true}]}));
        if !failed {
            items.push(json!({"steps": [{"op": "window", "title": "Calculator", "timeoutMs": 0}]}));
            items.push(json!({"id": "return", "steps": [{"op": "type", "text": "unsafe", "background": true}]}));
        }
        let r = run(&e, json!({"window": w, "items": items}));
        assert_eq!(
            e.backend.inputs().last().map(String::as_str),
            Some("type:ordinary"),
            "{r:?}"
        );
        assert_eq!(
            failure_reasons(&r),
            [if failed {
                ("\"click\"".into(), "occluded".into())
            } else {
                ("\"return\"".into(), "secure_field".into())
            }],
            "{r:?}"
        );
    }
}

#[test]
fn screen_keystrokes_resume_after_focus_has_left_the_password_field() {
    let fake = FakeBackend::new();
    let calc = calc_with_frames(&fake);
    fake.with(|s| {
        s.nodes[calc.plus].secure = true;
        s.window_states.insert(
            calc.window,
            WindowState {
                focused: true,
                ..WindowState::default()
            },
        );
        s.displays.push(DisplayInfo {
            id: "one".into(),
            name: "Main".into(),
            bounds: Rect::new(0.0, 0.0, 500.0, 400.0),
            scale: 1.0,
            primary: true,
        });
        s.nodes[calc.other].focused = true;
        s.next_focus.push_back(Ok(Some(calc.plus)));
    });
    let e = engine(fake, "screen-password-focus");
    use super::frames::{Frame, FrameTarget};
    e.frames.lock().unwrap().add(
        Frame {
            target: FrameTarget::Display("one".into()),
            width: 500,
            height: 400,
            area: Some(Rect::new(0.0, 0.0, 500.0, 400.0)),
            window: None,
        },
        true,
    );
    let r = run(
        &e,
        json!({"display": "one", "items": [{"steps": [
            {"op": "click", "at": {"x": 120, "y": 110}, "takeover": true},
            {"op": "click", "at": {"x": 220, "y": 110}, "takeover": true},
            {"op": "type", "text": "ordinary", "takeover": true},
            {"op": "key", "key": "a", "takeover": true}
        ]}]}),
    );
    assert!(r.failures.is_empty(), "{r:?}");
    assert_eq!(
        e.backend.inputs(),
        [
            "click:120.5,110.5",
            "click:220.5,110.5",
            "type:ordinary",
            "key:a"
        ]
    );
}

#[test]
fn typing_resumes_after_focus_stays_in_an_ordinary_editor() {
    let mut failures = Vec::new();
    for case in ["click", "press", "multiline"] {
        let fake = FakeBackend::new();
        let calc = calc_with_frames(&fake);
        fake.with(|s| {
            let group = s.nodes[calc.window].children[0];
            let password = s.add_node(Some(group), "securetextfield", Some("Password"));
            s.nodes[password].secure = true;
            let editor = &mut s.nodes[calc.plus];
            editor.role = if case == "multiline" {
                "textarea"
            } else {
                "textfield"
            }
            .into();
            editor.name = Some("Editor".into());
            editor.focused = true;
            if case == "multiline" {
                editor.selection = Some(0..0);
                editor.full_text = Some(String::new());
                for _ in 0..300 {
                    s.add_node(Some(group), "statictext", None);
                }
            }
        });
        let e = engine(fake, &format!("ordinary-editor-{case}"));
        let w = first_window(&e);
        let mut steps = Vec::new();
        match case {
            "click" => steps.push(json!({"op":"click","target":{"name":"Editor"},"takeover":true})),
            "press" => steps.push(json!({"op":"press","target":{"name":"other"}})),
            _ => {}
        }
        let text = if case == "multiline" {
            (1..=20).map(|n| format!("{n}\n")).collect()
        } else {
            "text".to_string()
        };
        steps.push(json!({"op":"type","text":text,"takeover":true}));
        let r = run(&e, json!({"window":w,"items":[{"steps":steps}]}));
        let actual = e
            .backend
            .inputs()
            .iter()
            .filter_map(|step| step.strip_prefix("type:"))
            .collect::<String>();
        if !r.failures.is_empty() || actual != text {
            failures.push(format!("{case}: entered {actual:?}; {:?}", r.failures));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn a_focus_lookup_error_cannot_turn_unchanged_focus_into_proof() {
    let fake = FakeBackend::new();
    let calc = calc_with_frames(&fake);
    fake.with(|s| {
        s.nodes[calc.plus].secure = true;
        s.nodes[calc.plus].role = "securetextfield".into();
        s.nodes[calc.other].focused = true;
        s.next_focus.extend([
            Ok(Some(calc.other)),
            Ok(Some(calc.other)),
            Err(crate::backend::ErrorKind::Busy),
        ]);
    });
    let e = engine(fake, "focus-lookup-error");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window":w,"items":[{"steps":[
            {"op":"key","key":"tab","takeover":true},
            {"op":"type","text":"do not send","takeover":true}
        ]}]}),
    );
    assert_eq!(e.backend.inputs(), ["key:tab"]);
    assert_eq!(r.failures[0].reason, "secure_field");
}

#[test]
fn focus_changing_keys_wait_before_typing() {
    for key in ["space", "alt+n", "escape", "cmd+k", "f4"] {
        let fake = FakeBackend::new();
        let calc = calc_with_frames(&fake);
        fake.with(|s| {
            s.nodes[calc.plus].secure = true;
            s.nodes[calc.plus].role = "securetextfield".into();
            s.nodes[calc.other].focused = true;
            s.next_focus
                .extend([calc.other, calc.other, calc.plus].map(|el| Ok(Some(el))));
        });
        let e = engine(fake, &format!("focus-key-{key}"));
        let w = first_window(&e);
        let r = run(
            &e,
            json!({"window":w,"items":[{"steps":[
                {"op":"key","key":key,"takeover":true},
                {"op":"type","text":"unsafe","takeover":true}
            ]}]}),
        );
        assert_eq!(e.backend.inputs().len(), 1, "{key}: {r:?}");
        assert_eq!(r.failures[0].reason, "secure_field", "{key}: {r:?}");
    }
}

#[test]
fn targeted_typing_can_leave_an_observed_password_field() {
    let fake = FakeBackend::new();
    let calc = calc_with_frames(&fake);
    fake.with(|s| {
        s.nodes[calc.plus].secure = true;
        s.nodes[calc.plus].role = "securetextfield".into();
        s.nodes[calc.plus].focused = true;
    });
    let e = engine(fake, "type-after-secure-click");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window":w,"items":[{"steps":[
            {"op":"click","target":{"name":"plus"},"takeover":true},
            {"op":"type","target":{"name":"other"},"text":"ordinary","takeover":true}
        ]}]}),
    );
    assert!(r.failures.is_empty(), "{r:?}");
    assert_eq!(e.backend.inputs(), ["click:120,110", "type:ordinary"]);
}

#[test]
fn a_later_editor_click_cannot_hide_a_delayed_password_focus() {
    let fake = FakeBackend::new();
    let calc = calc_with_frames(&fake);
    fake.with(|s| {
        let group = s.nodes[calc.window].children[0];
        let password = s.add_node(Some(group), "securetextfield", Some("Password"));
        s.nodes[password].secure = true;
        s.nodes[calc.plus].role = "textfield".into();
        s.nodes[calc.plus].focused = true;
        s.next_focus.extend(
            [
                calc.plus, calc.plus, calc.plus, password, password, password,
            ]
            .map(|el| Ok(Some(el))),
        );
    });
    let e = engine(fake, "focus-press-then-click");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window":w,"items":[{"steps":[
            {"op":"press","target":{"name":"other"}},
            {"op":"click","target":{"name":"plus"},"takeover":true},
            {"op":"type","text":"unsafe","takeover":true}
        ]}]}),
    );
    assert_eq!(e.backend.inputs(), ["click:120,110"], "{r:?}");
    assert_eq!(r.failures[0].reason, "secure_field");
}

#[test]
fn a_button_clicked_after_leaving_a_password_field_cannot_hide_a_delayed_return() {
    let fake = FakeBackend::new();
    let calc = calc_with_frames(&fake);
    fake.with(|s| {
        let group = s.nodes[calc.window].children[0];
        let password = s.add_node(Some(group), "securetextfield", Some("Password"));
        s.nodes[password].secure = true;
        s.nodes[password].frame = Some(Rect::new(300.0, 300.0, 20.0, 20.0));
        s.nodes[calc.plus].role = "textfield".into();
        // Two pointer baselines, then samples before the last click takes effect.
        s.next_focus
            .extend([password, calc.plus, calc.plus, calc.plus].map(|el| Ok(Some(el))));
        s.nodes[password].focused = true;
    });
    let e = engine(fake, "password-editor-button");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window":w,"items":[{"steps":[
            {"op":"click","target":{"name":"Password"},"takeover":true},
            {"op":"click","target":{"name":"plus"},"takeover":true},
            {"op":"click","target":{"name":"other"},"takeover":true},
            {"op":"type","text":"unsafe","takeover":true}
        ]}]}),
    );
    assert!(
        !e.backend.inputs().iter().any(|i| i.starts_with("type:")),
        "{r:?}"
    );
    assert_eq!(r.failures[0].reason, "secure_field", "{r:?}");
}

#[test]
fn a_late_ordinary_focus_change_after_two_actions_allows_typing() {
    let fake = FakeBackend::new();
    let calc = calc_with_frames(&fake);
    fake.with(|s| {
        s.nodes[calc.window].secure = false;
        let group = s.nodes[calc.window].children[0];
        let password = s.add_node(Some(group), "securetextfield", Some("Password"));
        s.nodes[password].secure = true;
        s.nodes[calc.plus].role = "textfield".into();
        s.nodes[calc.plus].focused = true;
        // The old focus answers a few samples before the ordinary editor takes over.
        s.next_focus.extend([calc.other; 5].map(|el| Ok(Some(el))));
        // GTK reports no focus for a moment while it moves.
        s.next_focus.push_back(Ok(None));
    });
    let e = engine(fake, "late-ordinary-focus");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window":w,"items":[{"steps":[
            {"op":"press","target":{"name":"other"}},
            {"op":"press","target":{"name":"other"}},
            {"op":"type","text":"ordinary","takeover":true}
        ]}]}),
    );
    assert!(r.failures.is_empty(), "{r:?}");
    assert_eq!(e.backend.inputs(), ["type:ordinary"]);
}

#[test]
fn focus_that_blinks_during_a_press_still_allows_typing() {
    let fake = FakeBackend::new();
    let calc = calc_with_frames(&fake);
    fake.with(|s| {
        let group = s.nodes[calc.window].children[0];
        let password = s.add_node(Some(group), "securetextfield", Some("Password"));
        s.nodes[password].secure = true;
        s.nodes[calc.plus].role = "textfield".into();
        s.nodes[calc.plus].focused = true;
        s.next_focus
            .extend([Ok(Some(calc.plus)), Ok(Some(calc.plus)), Ok(None)]);
    });
    let e = engine(fake, "blinking-focus");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window":w,"items":[{"steps":[
            {"op":"press","target":{"name":"other"}},
            {"op":"type","text":"ordinary","takeover":true}
        ]}]}),
    );
    assert!(r.failures.is_empty(), "{r:?}");
    assert_eq!(e.backend.inputs(), ["type:ordinary"]);
}

#[test]
fn a_password_wrapper_does_not_block_typing_after_an_ordinary_click() {
    let fake = FakeBackend::new();
    let calc = calc_with_frames(&fake);
    fake.with(|s| {
        let group = s.nodes[calc.window].children[0];
        s.nodes[calc.other].secure = true;
        s.nodes[calc.other].role = "securetextfield".into();
        let inner = s.add_node(Some(group), "securetextfield", Some("Inner"));
        s.nodes[inner].secure = true;
        s.nodes[calc.plus].role = "textfield".into();
        s.nodes[calc.plus].focused = true;
        s.next_focus.push_back(Ok(Some(inner)));
    });
    let e = engine(fake, "password-wrapper");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window":w,"items":[{"steps":[
            {"op":"click","target":{"name":"other"},"takeover":true},
            {"op":"click","target":{"name":"plus"},"takeover":true},
            {"op":"type","text":"ordinary","takeover":true}
        ]}]}),
    );
    assert!(r.failures.is_empty(), "{r:?}");
}

#[test]
fn switching_from_screen_does_not_discard_an_unobserved_password_click() {
    let fake = FakeBackend::new();
    let a = calc_with_frames(&fake);
    let b = fake.add_app_window("Editor", None, "Editor", "Other Window");
    fake.with(|s| {
        s.nodes[a.plus].secure = true;
        s.window_states.insert(
            a.window,
            WindowState {
                focused: true,
                ..WindowState::default()
            },
        );
        let editor = s.add_node(Some(b), "textfield", Some("Editor"));
        s.nodes[editor].focused = true;
        s.displays.push(DisplayInfo {
            id: "one".into(),
            name: "Main".into(),
            bounds: Rect::new(0.0, 0.0, 500.0, 400.0),
            scale: 1.0,
            primary: true,
        });
    });
    let e = engine(fake, "screen-password-window-switch");
    use super::frames::{Frame, FrameTarget};
    e.frames.lock().unwrap().add(
        Frame {
            target: FrameTarget::Display("one".into()),
            width: 500,
            height: 400,
            area: Some(Rect::new(0.0, 0.0, 500.0, 400.0)),
            window: None,
        },
        true,
    );
    let r = run(
        &e,
        json!({"display":"one","items":[{"steps":[
            {"op":"click","at":{"x":120,"y":110},"takeover":true},
            {"op":"window","title":"Other Window"},
            {"op":"type","text":"unsafe","takeover":true}
        ]}]}),
    );
    assert_eq!(e.backend.inputs(), ["click:120.5,110.5"], "{r:?}");
    assert_eq!(r.failures[0].reason, "secure_field");
}

#[test]
fn a_late_text_chunk_is_not_evidence_that_return_was_handled() {
    let fake = FakeBackend::new();
    let calc = calc_with_frames(&fake);
    fake.with(|s| {
        s.nodes[calc.plus].role = "textarea".into();
        s.nodes[calc.plus].focused = true;
        s.nodes[calc.other].secure = true;
        s.nodes[calc.other].role = "securetextfield".into();
        s.next_focus
            .extend([calc.plus, calc.plus, calc.other].map(|el| Ok(Some(el))));
    });
    let e = engine(fake, "late-chunk-not-return");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window":w,"items":[{"steps":[
            {"op":"type","text":"abc\nunsafe","takeover":true}
        ]}]}),
    );
    assert_eq!(e.backend.inputs(), ["type:abc", "type:\n"], "{r:?}");
    assert_eq!(r.failures[0].reason, "secure_field");
}

#[test]
fn multiline_count_waits_for_delayed_text_in_native_units() {
    use crate::backend::TextUnit;

    for (unit, typed) in [(TextUnit::Scalars, 2), (TextUnit::Utf16, 3)] {
        let fake = FakeBackend::new();
        let calc = calc_with_frames(&fake);
        fake.with(|s| {
            s.nodes[calc.plus].role = "textarea".into();
            s.nodes[calc.plus].focused = true;
            s.nodes[calc.other].secure = true;
            s.text_unit = unit;
            s.text_lengths = Some([7, 7, 7 + typed, 7 + typed, 8 + typed].into());
        });
        let e = engine(fake, &format!("newline-delayed-{typed}"));
        let w = first_window(&e);
        let r = run(
            &e,
            json!({"window":w,"items":[{"steps":[
                {"op":"type","text":"한🌱\nmore","takeover":true}
            ]}]}),
        );
        assert!(r.failures.is_empty(), "{r:?}");
        assert_eq!(e.backend.inputs(), ["type:한🌱", "type:\n", "type:more"]);
        e.backend.with(|s| {
            assert_eq!(s.text_samples_before_return, [2]);
            assert!(s.text_lengths.as_ref().unwrap().is_empty());
        });
    }
}

#[test]
fn multiline_count_never_allows_keys_after_return_focuses_a_password_field() {
    let fake = FakeBackend::new();
    let calc = calc_with_frames(&fake);
    fake.with(|s| {
        s.nodes[calc.plus].role = "textarea".into();
        s.nodes[calc.plus].focused = true;
        s.nodes[calc.other].secure = true;
        s.nodes[calc.other].role = "securetextfield".into();
        s.text_lengths = Some([0, 3, 4].into());
        s.focus_on_return = Some(calc.other);
    });
    let e = engine(fake, "newline-password-focus");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window":w,"items":[{"steps":[
            {"op":"type","text":"abc\nunsafe","takeover":true}
        ]}]}),
    );
    assert_eq!(e.backend.inputs(), ["type:abc", "type:\n"], "{r:?}");
    assert_eq!(r.failures[0].reason, "secure_field");
    e.backend
        .with(|s| assert_eq!(s.text_samples_before_return, [1]));
}

#[test]
fn multiline_count_falls_back_after_auto_indent() {
    let fake = FakeBackend::new();
    let calc = calc_with_frames(&fake);
    fake.with(|s| {
        s.nodes[calc.plus].role = "textarea".into();
        s.nodes[calc.plus].focused = true;
        s.nodes[calc.other].secure = true;
        s.text_lengths = Some([0, 3, 8, 16].into());
    });
    let e = engine(fake, "newline-auto-indent");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window":w,"items":[{"steps":[
            {"op":"type","text":"abc\nmore\nok","takeover":true}
        ]}]}),
    );
    assert!(r.failures.is_empty(), "{r:?}");
    assert_eq!(
        e.backend.inputs(),
        ["type:abc", "type:\n", "type:more", "type:\n", "type:ok"]
    );
    assert!(r.ms >= 500, "{r:?}");
    e.backend
        .with(|s| assert_eq!(s.text_samples_before_return, [2, 1]));
}

#[test]
fn a_large_focusless_window_can_prove_it_contains_no_password_field() {
    for protected in [false, true] {
        let fake = FakeBackend::new();
        let calc = calc_with_frames(&fake);
        fake.with(|s| {
            for _ in 0..350 {
                s.add_node(Some(calc.window), "statictext", None);
            }
            if protected {
                let field = s.add_node(Some(calc.window), "securetextfield", None);
                s.nodes[field].secure = true;
            }
        });
        let e = engine(fake, &format!("focusless-{protected}"));
        let w = first_window(&e);
        let r = run(
            &e,
            json!({"window":w,"items":[{"steps":[
                {"op":"activate","takeover":true},
                {"op":"type","text":"ordinary","takeover":true}
            ]}]}),
        );
        assert_eq!(r.failures.len(), usize::from(protected), "{r:?}");
        assert_eq!(
            e.backend.inputs().iter().any(|s| s == "type:ordinary"),
            !protected,
            "{r:?}"
        );
    }
}

#[test]
fn a_slow_first_sample_is_not_a_full_stable_focus_observation() {
    let fake = FakeBackend::new();
    let calc = calc_with_frames(&fake);
    fake.with(|s| {
        s.nodes[calc.plus].secure = true;
        s.nodes[calc.plus].role = "securetextfield".into();
        s.nodes[calc.other].focused = true;
        s.read_delay = Duration::from_millis(260);
        s.next_focus
            .extend([calc.other, calc.other, calc.plus].map(|el| Ok(Some(el))));
    });
    let e = engine(fake, "focus-slow-observation");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window":w,"items":[{"steps":[
            {"op":"key","key":"tab","takeover":true},
            {"op":"type","text":"unsafe","takeover":true}
        ]}]}),
    );
    assert_eq!(e.backend.inputs(), ["key:tab"], "{r:?}");
    assert_eq!(r.failures[0].reason, "secure_field");
}

#[test]
fn login_typing_resumes_when_tab_really_reaches_a_nonsecure_field() {
    let fake = FakeBackend::new();
    let calc = calc_with_frames(&fake);
    fake.with(|s| {
        let group = s.nodes[calc.window].children[0];
        let password = s.add_node(Some(group), "securetextfield", Some("Password"));
        s.nodes[password].secure = true;
        s.next_focus
            .extend([calc.plus, calc.plus, calc.other].map(|el| Ok(Some(el))));
    });
    let e = engine(fake, "login-tab-safe");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [{"steps": [
            {"op": "type", "text": "user", "takeover": true},
            {"op": "key", "key": "tab", "takeover": true},
            {"op": "type", "text": "ordinary", "takeover": true},
            {"op": "key", "key": "a", "takeover": true}
        ]}]}),
    );
    assert!(r.failures.is_empty(), "{r:?}");
    assert_eq!(
        e.backend.inputs(),
        ["type:user", "key:tab", "type:ordinary", "key:a"]
    );
}

#[test]
fn a_synthetic_step_without_takeover_true_runs_nothing() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    let e = engine(fake, "takeover-flag");
    let w = first_window(&e);
    let out = crate::tools::call(
        &e,
        "desktop_run",
        &json!({"window": w, "items": [
            {"steps": [{"op": "press", "target": {"role": "button", "name": "plus"}}]},
            {"steps": [{"op": "click", "target": {"role": "button", "name": "plus"}}]}]}),
        &CancelToken::new(),
    )
    .unwrap();
    assert!(out.is_error);
    let v = out.structured.unwrap();
    assert_eq!(v["error"], "invalid_arguments");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("items[1].steps[0].takeover"),
        "{}",
        v["message"]
    );
    // The whole plan is refused: not even the first, harmless item ran.
    assert!(e.backend.log().is_empty());
    assert!(e.backend.inputs().is_empty());
    assert!(e.backend.takeover_events().is_empty());
}

#[test]
fn typed_text_goes_out_in_short_pieces_in_order() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    let e = engine(fake, "takeover-chunks");
    let w = first_window(&e);
    let text = "가나다라마바사아자차카타파하 ABCDEFGHIJKLMNOPQRSTUVWXYZ 😀 end";
    let r = run(
        &e,
        json!({"window": w, "items": [{"steps": [{"op": "type", "text": text, "takeover": true}]}]}),
    );
    assert_eq!(r.done, 1, "{:?}", r.failures);
    let pieces: Vec<String> = e
        .backend
        .inputs()
        .iter()
        .map(|i| i.strip_prefix("type:").expect("only typing").to_string())
        .collect();
    assert!(pieces.len() >= 3, "{pieces:?}");
    assert!(pieces
        .iter()
        .all(|p| p.chars().count() <= super::run::TYPE_CHUNK_CHARS));
    assert_eq!(pieces.concat(), text, "no character lost or split");
    assert_eq!(e.backend.with(|s| s.takeover.count("banner:start")), 1);
}

#[test]
fn text_that_cannot_be_typed_completely_is_not_typed_in_part() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    fake.with(|s| s.takeover.untypable = Some('한'));
    let e = engine(fake, "takeover-untypable");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [{"steps": [
            {"op": "type", "text": "longer than one piece of typed text, 한", "takeover": true}
        ]}]}),
    );
    assert_eq!(r.done, 0);
    assert!(e.backend.inputs().is_empty(), "{:?}", e.backend.inputs());
}

#[test]
fn the_takeover_ends_when_an_item_fails_or_the_plan_has_more_failures() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    let e = engine(fake, "takeover-fail");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [
            {"id": "ok", "steps": [{"op": "key", "key": "return", "takeover": true}]},
            {"id": "missing", "steps": [{"op": "click", "target": {"role": "button", "name": "nope"}, "takeover": true}]},
            {"id": "ok2", "steps": [{"op": "key", "key": "tab", "takeover": true}]},
        ]}),
    );
    assert_eq!(
        failure_reasons(&r),
        [("\"missing\"".to_string(), "not_found".to_string())]
    );
    assert_eq!(e.backend.inputs(), ["key:return", "key:tab"]);
    assert_eq!(e.backend.with(|s| s.takeover.count("banner:start")), 1);
    assert_eq!(e.backend.with(|s| s.takeover.count("banner:stop")), 1);
    assert_eq!(e.backend.with(|s| s.takeover.count("restore:front")), 1);
    assert_eq!(e.backend.with(|s| s.takeover.count("restore:cursor")), 1);
}

#[test]
fn stop_on_mismatch_still_ends_the_takeover() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    let e = engine(fake, "takeover-mismatch");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "stopOnMismatch": true, "settleMs": 10, "items": [
            {"id": "first", "steps": [{"op": "key", "key": "return", "takeover": true}],
             "expect": {"target": {"role": "statictext", "name": "Display"}, "equals": "never"}},
            {"id": "second", "steps": [{"op": "key", "key": "tab", "takeover": true}]},
        ]}),
    );
    assert_eq!(r.failures.len(), 1);
    assert_eq!(e.backend.inputs(), ["key:return"]);
    assert_eq!(e.backend.with(|s| s.takeover.count("banner:stop")), 1);
    assert_eq!(e.backend.with(|s| s.takeover.count("restore:front")), 1);
}

#[test]
fn the_takeover_ends_when_the_user_stops_the_run() {
    for (interruption, expected) in [
        (Interruption::UserAbort, StopReason::UserAbort),
        (Interruption::UserIntervened, StopReason::UserIntervened),
    ] {
        let fake = FakeBackend::new();
        calc_with_frames(&fake);
        let interrupt = fake.interrupter(interruption);
        let mut keys = 0;
        fake.with(|s| {
            s.takeover.on_input = Some(Box::new(move |input| {
                if input.starts_with("key:") {
                    keys += 1;
                    if keys == 3 {
                        interrupt();
                    }
                }
            }));
        });
        let e = engine(fake, "takeover-user");
        let w = first_window(&e);
        let steps: Vec<_> = (0..6)
            .map(|_| json!({"op": "key", "key": "a", "takeover": true}))
            .collect();
        let r = run(
            &e,
            json!({"window": w, "items": [{"id": "x", "steps": steps}]}),
        );
        assert_eq!(r.stopped.as_ref().unwrap().reason, expected);
        assert_eq!(
            e.backend.inputs().len(),
            3,
            "three keys went out before the stop"
        );
        assert_eq!(
            e.backend.takeover_events(),
            [
                "banner:start",
                "activate:Calculator",
                "banner:stop",
                "restore:front",
                "restore:cursor"
            ],
            "{expected:?}"
        );
    }
}

#[test]
fn typing_stops_between_pieces_when_the_user_stops_the_run() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    let interrupt = fake.interrupter(Interruption::UserAbort);
    let mut pieces = 0;
    fake.with(|s| {
        s.takeover.on_input = Some(Box::new(move |input| {
            if input.starts_with("type:") {
                pieces += 1;
                if pieces == 2 {
                    interrupt();
                }
            }
        }));
    });
    let e = engine(fake, "takeover-type-abort");
    let w = first_window(&e);
    let text = "x".repeat(100);
    let r = run(
        &e,
        json!({"window": w, "items": [{"id": "t", "steps": [{"op": "type", "text": text, "takeover": true}]}]}),
    );
    assert_eq!(r.stopped.as_ref().unwrap().reason, StopReason::UserAbort);
    assert_eq!(
        e.backend.inputs().len(),
        2,
        "the stop came between pieces, not after the whole text"
    );
    assert_eq!(e.backend.with(|s| s.takeover.count("banner:stop")), 1);
    assert_eq!(e.backend.with(|s| s.takeover.count("restore:front")), 1);
}

#[test]
fn user_input_during_the_last_type_chunk_stops_the_plan() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    let interrupt = fake.interrupter(Interruption::UserIntervened);
    fake.with(|s| {
        s.takeover.on_input = Some(Box::new(move |input| {
            if input == "type:once" {
                interrupt();
            }
        }))
    });
    let e = engine(fake, "takeover-type-last-chunk");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [{"steps": [
            {"op": "type", "text": "once", "takeover": true}
        ]}]}),
    );
    assert_eq!(r.stopped.unwrap().reason, StopReason::UserIntervened);
    assert_eq!(e.backend.inputs(), ["type:once"]);
}

#[test]
fn the_takeover_ends_when_the_request_is_cancelled() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    let token = CancelToken::new();
    let hook_token = token.clone();
    fake.with(|s| {
        s.takeover.on_input = Some(Box::new(move |input: &str| {
            if input.starts_with("key:") {
                hook_token.cancel();
            }
        }))
    });
    let e = engine(fake, "takeover-cancel");
    let w = first_window(&e);
    let steps: Vec<_> = (0..4)
        .map(|_| json!({"op": "key", "key": "tab", "takeover": true}))
        .collect();
    let args =
        parse_run_args(&json!({"window": w, "items": [{"id": "x", "steps": steps}]})).unwrap();
    let r = e.run(&args, &token).unwrap();
    assert_eq!(r.stopped.as_ref().unwrap().reason, StopReason::Cancelled);
    assert_eq!(
        e.backend.inputs().len(),
        1,
        "nothing is sent after the cancel"
    );
    assert_eq!(e.backend.with(|s| s.takeover.count("banner:stop")), 1);
    assert_eq!(e.backend.with(|s| s.takeover.count("restore:front")), 1);
    assert_eq!(e.backend.with(|s| s.takeover.count("restore:cursor")), 1);
}

#[test]
fn secure_input_refuses_every_synthetic_step_before_anything_is_shown() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    fake.with(|s| s.takeover.secure_input = true);
    let e = engine(fake, "takeover-secure-input");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [
            {"id": "click", "steps": [click_plus()]},
            {"id": "key", "steps": [{"op": "key", "key": "return", "takeover": true}]},
            {"id": "type", "steps": [{"op": "type", "text": "x", "takeover": true}]},
        ]}),
    );
    assert_eq!(r.done, 0);
    assert!(
        r.failures.iter().all(|f| f.reason == "secure_input"),
        "{:?}",
        r.failures
    );
    assert_eq!(r.failures.len(), 3);
    assert!(e.backend.inputs().is_empty());
    assert!(
        e.backend.takeover_events().is_empty(),
        "no banner and no change of the app in front: {:?}",
        e.backend.takeover_events()
    );
}

#[test]
fn secure_input_that_starts_during_the_run_stops_further_input() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    // A password field takes focus somewhere after the first key went out.
    fake.with(|s| s.takeover.secure_input_after = Some(1));
    let e = engine(fake, "takeover-secure-later");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [
            {"id": "one", "steps": [{"op": "key", "key": "a", "takeover": true}]},
            {"id": "two", "steps": [{"op": "key", "key": "b", "takeover": true}]},
            {"id": "three", "steps": [{"op": "type", "text": "c", "takeover": true}]},
        ]}),
    );
    assert_eq!(r.done, 1);
    assert_eq!(
        failure_reasons(&r),
        [
            ("\"two\"".to_string(), "secure_input".to_string()),
            ("\"three\"".to_string(), "secure_input".to_string())
        ]
    );
    assert_eq!(e.backend.inputs(), ["key:a"]);
    assert_eq!(e.backend.with(|s| s.takeover.count("banner:stop")), 1);
    assert_eq!(e.backend.with(|s| s.takeover.count("restore:front")), 1);
}

#[test]
fn a_focused_password_field_refuses_keys_and_text_but_not_clicks() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    fake.with(|s| s.takeover.focused_secure = true);
    let e = engine(fake, "takeover-password");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [
            {"id": "click", "steps": [click_plus()]},
            {"id": "key", "steps": [{"op": "key", "key": "return", "takeover": true}]},
            {"id": "type", "steps": [{"op": "type", "text": "hunter2", "takeover": true}]},
        ]}),
    );
    assert_eq!(r.done, 1);
    assert_eq!(
        failure_reasons(&r),
        [
            ("\"key\"".to_string(), "secure_field".to_string()),
            ("\"type\"".to_string(), "secure_field".to_string())
        ]
    );
    assert_eq!(e.backend.inputs(), ["click:120,110"]);
}

#[test]
fn another_app_in_front_stops_input_from_going_astray() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    fake.with(|s| s.takeover.frontmost_other = true);
    let e = engine(fake, "takeover-focus");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [
            {"id": "click", "steps": [click_plus()]},
            {"id": "type", "steps": [{"op": "type", "text": "x", "takeover": true}]},
        ]}),
    );
    assert_eq!(
        failure_reasons(&r),
        [
            ("\"click\"".to_string(), "focus_lost".to_string()),
            ("\"type\"".to_string(), "focus_lost".to_string())
        ]
    );
    assert!(e.backend.inputs().is_empty());
}

#[test]
fn without_a_banner_nothing_is_sent_and_the_failure_is_not_retried() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    fake.with(|s| s.takeover.banner_error = Some("no window server".into()));
    let e = engine(fake, "takeover-banner");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [
            {"id": "click", "steps": [click_plus()]},
            {"id": "key", "steps": [{"op": "key", "key": "return", "takeover": true}]},
        ]}),
    );
    assert_eq!(r.done, 0);
    assert!(
        r.failures.iter().all(|f| f.reason == "banner_failed"),
        "{:?}",
        r.failures
    );
    assert!(r.failures[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("no window server"));
    assert!(e.backend.inputs().is_empty());
    assert!(
        e.backend.takeover_events().is_empty(),
        "the app in front was not touched: {:?}",
        e.backend.takeover_events()
    );
}

#[test]
fn without_a_key_window_nothing_is_sent_and_the_failure_is_not_retried() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    fake.with(|s| {
        s.takeover.activation_error =
            Some("the window of Calculator did not become the key window; nothing was sent".into())
    });
    let e = engine(fake, "takeover-activation");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [
            {"id": "click", "steps": [click_plus()]},
            {"id": "key", "steps": [{"op": "key", "key": "return", "takeover": true}]},
            {"id": "type", "steps": [{"op": "type", "text": "x", "takeover": true}]},
        ]}),
    );
    assert_eq!(r.done, 0);
    assert_eq!(
        failure_reasons(&r),
        [
            ("\"click\"".to_string(), "activation_failed".to_string()),
            ("\"key\"".to_string(), "activation_failed".to_string()),
            ("\"type\"".to_string(), "activation_failed".to_string())
        ]
    );
    assert!(r.failures[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("did not become the key window"));
    assert!(e.backend.inputs().is_empty());
    assert_eq!(
        e.backend.takeover_events(),
        ["banner:start", "banner:stop"],
        "the banner was shown once and closed again"
    );
}

#[test]
fn elements_that_are_not_on_a_screen_are_not_clicked() {
    let fake = FakeBackend::new();
    let c = calc_with_frames(&fake);
    fake.with(|s| {
        s.nodes[c.plus].frame = Some(Rect::new(5000.0, 100.0, 40.0, 20.0)); // off every screen
        s.nodes[c.other].frame = None; // not shown at all
        let g = s.nodes[c.window].children[0];
        let empty = s.add_button(g, "empty");
        s.nodes[empty].frame = Some(Rect::new(10.0, 10.0, 0.0, 0.0));
        let ok = s.add_button(g, "fine");
        s.nodes[ok].frame = Some(Rect::new(10.0, 10.0, 10.0, 10.0));
    });
    let e = engine(fake, "takeover-offscreen");
    let w = first_window(&e);
    let click = |name: &str| json!({"op": "click", "target": {"role": "button", "name": name}, "takeover": true});
    let r = run(
        &e,
        json!({"window": w, "items": [
            {"id": "off", "steps": [click("plus")]},
            {"id": "hidden", "steps": [click("other")]},
            {"id": "empty", "steps": [click("empty")]},
            {"id": "fine", "steps": [click("fine")]},
        ]}),
    );
    assert_eq!(
        failure_reasons(&r),
        [
            ("\"off\"".to_string(), "offscreen".to_string()),
            ("\"hidden\"".to_string(), "offscreen".to_string()),
            ("\"empty\"".to_string(), "offscreen".to_string()),
        ]
    );
    assert_eq!(
        e.backend.inputs(),
        ["click:15,15"],
        "only the visible element was clicked"
    );
    assert_eq!(e.backend.with(|s| s.takeover.count("banner:stop")), 1);
}

#[test]
fn disabled_and_changed_targets_are_not_clicked() {
    let fake = FakeBackend::new();
    let c = calc_with_frames(&fake);
    let e = engine(fake, "takeover-click-checks");
    let w = first_window(&e);
    let tree = e.observe(&w, None, false).unwrap();
    let plus_ref = ref_of(&tree, "button \"plus\"");
    e.backend.with(|s| {
        s.nodes[c.plus].name = Some("renamed".into());
        s.nodes[c.other].disabled = true;
    });
    let r = run(
        &e,
        json!({"window": w, "items": [
            {"id": "stale", "steps": [{"op": "click", "target": plus_ref, "takeover": true}]},
            {"id": "disabled", "steps": [{"op": "click", "target": {"role": "button", "name": "other"}, "takeover": true}]},
        ]}),
    );
    assert_eq!(
        failure_reasons(&r),
        [
            ("\"stale\"".to_string(), "stale_ref".to_string()),
            ("\"disabled\"".to_string(), "disabled".to_string())
        ]
    );
    assert!(e.backend.inputs().is_empty());
    assert!(
        e.backend.takeover_events().is_empty(),
        "a click that cannot go out does not start a takeover"
    );
}

#[test]
fn a_plan_that_needs_synthetic_input_is_refused_when_the_session_cannot_send_it() {
    let fake = FakeBackend::new();
    let c = calc_with_frames(&fake);
    make_counter(&fake, &c);
    fake.with(|s| s.takeover.unavailable = Some("a Wayland session".into()));
    let e = engine(fake, "takeover-unavailable");
    let w = first_window(&e);
    let args = parse_run_args(&json!({"window": w, "items": [
        {"id": "harmless", "steps": [{"op": "press", "target": {"role": "button", "name": "plus"}}]},
        {"id": "needs-input", "steps": [click_plus()]},
    ]}))
    .unwrap();
    let err = e.run(&args, &CancelToken::new()).unwrap_err();
    assert_eq!(err.code, "takeover_unavailable");
    assert!(err.message.contains("Wayland"), "{}", err.message);
    assert!(
        e.backend.log().is_empty(),
        "not even the harmless item ran: {:?}",
        e.backend.log()
    );
    assert!(e.backend.takeover_events().is_empty());

    // A plan that works through accessibility only is not affected.
    let r = run(&e, press_plus_plan(json!({ "window": w })));
    assert_eq!(r.done, 1);
}

#[test]
fn the_input_lock_is_held_until_the_takeover_has_ended() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    let e = engine(fake, "takeover-lock");
    let w = first_window(&e);
    let lock_path = e.cfg.lock_path.clone();
    e.backend.with(|s| s.takeover.lock_probe = Some(lock_path));
    let r = run(
        &e,
        json!({"window": w, "items": [{"steps": [{"op": "key", "key": "return", "takeover": true}]}]}),
    );
    assert_eq!(r.done, 1);
    assert_eq!(
        e.backend.with(|s| s.takeover.lock_held_at_end),
        Some(true),
        "other servers must not start while the app in front and the pointer are being restored"
    );
    let probe = InputLock::new(e.cfg.lock_path.clone());
    assert!(
        probe.acquire(Duration::from_millis(50), || false).is_ok(),
        "released afterwards"
    );
}

#[test]
fn a_forbidden_app_is_not_taken_over() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    fake.add_app_window(
        "1Password",
        Some("com.1password.1password"),
        "1Password",
        "Vault",
    );
    let e = engine(fake, "takeover-forbidden");
    for app in ["1Password", "com.1password.1password"] {
        let args = parse_run_args(&json!({"app": app, "items": [
            {"steps": [{"op": "type", "text": "x", "takeover": true}]}]}))
        .unwrap();
        let err = e.run(&args, &CancelToken::new()).unwrap_err();
        assert_eq!(err.code, "forbidden_app", "{app}");
    }
    assert!(e.backend.inputs().is_empty());
    assert!(e.backend.takeover_events().is_empty());
}

#[test]
fn background_only_runs_without_takeover_support_or_banner() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    fake.with(|s| {
        s.background.available = true;
        s.takeover.unavailable = Some("takeover is unavailable".into());
        s.takeover.frontmost_other = true;
    });
    let e = engine(fake, "background-only");
    let window = first_window(&e);
    let report = run(
        &e,
        json!({"window": window, "items": [{"steps": [
            {"op": "click", "target": {"name": "plus"}, "background": true},
            {"op": "key", "key": "tab", "background": true},
            {"op": "type", "text": "hello", "background": true}
        ]}]}),
    );
    assert_eq!(report.done, 1, "{:?}", report.failures);
    assert_eq!(
        e.backend.inputs(),
        ["click:120,110", "key:tab", "type:hello"]
    );
    assert_eq!(
        e.backend.takeover_events(),
        [
            "background:try:Calculator",
            "background:start:Calculator",
            "background:stop"
        ]
    );
    e.backend
        .with(|s| assert_eq!(s.prepared_apps, ["Calculator"]));
}

#[test]
fn fallback_only_retries_an_input_that_was_not_sent() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    fake.with(|s| {
        use TakeoverErrorKind::{BackgroundUnavailable, Failed};
        s.background.available = true;
        s.background.input_errors.extend([
            Some(BackgroundUnavailable),
            Some(BackgroundUnavailable),
            Some(Failed),
            None,
            Some(BackgroundUnavailable),
        ]);
    });
    let e = engine(fake, "background-fallback");
    let window = first_window(&e);
    let past_chunk = "a".repeat(super::run::TYPE_CHUNK_CHARS + 1);
    let report = run(
        &e,
        json!({"window": window, "items": [
            {"id": 1, "steps": [{"op": "key", "key": "tab", "background": true, "takeover": true}]},
            {"id": 2, "steps": [{"op": "key", "key": "enter", "background": true, "takeover": true}]},
            {"id": 3, "steps": [{"op": "key", "key": "escape", "background": true, "takeover": true}]},
            {"id": 4, "steps": [{"op": "type", "text": past_chunk, "background": true, "takeover": true}]}
        ]}),
    );
    assert_eq!(report.done, 2);
    assert_eq!(
        failure_reasons(&report),
        [
            ("3".into(), "input_failed".into()),
            ("4".into(), "input_failed".into())
        ]
    );
    assert_eq!(report.warnings.len(), 1);
    assert_eq!(
        e.backend.inputs(),
        ["key:tab", "key:return", "type:aaaaaaaaaaaaaaaa"]
    );
    e.backend.with(|s| {
        assert_eq!(s.takeover.count("background:start:Calculator"), 1);
        assert_eq!(s.takeover.count("banner:start"), 1);
    });
}

#[test]
fn only_background_unavailable_at_start_allows_takeover() {
    for (kind, expected) in [
        (TakeoverErrorKind::BackgroundUnavailable, true),
        (TakeoverErrorKind::SecureInput, false),
        (TakeoverErrorKind::Failed, false),
    ] {
        let fake = FakeBackend::new();
        calc_with_frames(&fake);
        fake.with(|s| s.background.start_error = Some(kind));
        let e = engine(fake, "background-start-fallback");
        let window = first_window(&e);
        let report = run(
            &e,
            json!({"window": window, "items": [{"steps": [
                {"op": "key", "key": "tab", "background": true, "takeover": true}
            ]}]}),
        );
        assert_eq!(report.done == 1, expected, "{:?}", report.failures);
        assert_eq!(e.backend.inputs().len(), usize::from(expected));
        assert_eq!(
            e.backend.with(|s| s.takeover.count("banner:start")),
            usize::from(expected)
        );
    }
}

#[test]
fn a_stop_while_a_key_is_held_releases_input_and_ends_both_sessions_under_the_lock() {
    for (cancel, expected) in [
        (false, StopReason::UserAbort),
        (true, StopReason::Cancelled),
    ] {
        let fake = FakeBackend::new();
        calc_with_frames(&fake);
        let token = CancelToken::new();
        let stop: Box<dyn Fn() + Send> = if cancel {
            let token = token.clone();
            Box::new(move || token.cancel())
        } else {
            Box::new(fake.interrupter(Interruption::UserAbort))
        };
        fake.with(|s| {
            s.takeover.on_input = Some(Box::new(move |input| {
                if input.starts_with("key:space:") {
                    stop();
                }
            }))
        });
        let e = engine(fake, "held-input-stop");
        let window = first_window(&e);
        e.backend.with(|s| {
            s.background.available = true;
            s.takeover.lock_probe = Some(e.cfg.lock_path.clone());
        });
        let args = parse_run_args(
            &json!({"window": window, "items": [{"id": "hold", "steps": [
                {"op": "key", "key": "tab", "background": true},
                {"op": "key", "key": "space", "takeover": true, "holdMs": 30000},
                {"op": "type", "text": "not sent", "takeover": true}
            ]}]}),
        )
        .unwrap();
        let report = e.run(&args, &token).unwrap();
        let stopped = report.stopped.unwrap();
        assert_eq!(stopped.reason, expected);
        assert_eq!(stopped.item, Some(json!("hold")));
        assert_eq!(stopped.step, Some(1));
        assert_eq!(
            e.backend.inputs(),
            ["key:tab", "key:space:30000ms", "release:key"]
        );
        e.backend.with(|s| {
            assert_eq!(s.takeover.count("banner:stop"), 1);
            assert_eq!(s.takeover.count("background:stop"), 1);
            assert_eq!(s.takeover.lock_held_at_end, Some(true));
            assert_eq!(s.background.lock_held_at_end, Some(true));
        });
    }
}

#[test]
fn read_only_plan_keeps_its_guard_when_switching_windows() {
    let fake = FakeBackend::new();
    calc(&fake);
    let editor = fake.add_app_window("Editor", None, "editor", "Document");
    fake.with(|s| {
        let notes = s.add_node(Some(editor), "text field", Some("Notes"));
        s.nodes[notes].value = Some("observed document".into());
    });
    let e = engine(fake, "read-guard-rebind");
    let _other_input = e.lock.acquire(Duration::ZERO, || false).unwrap();
    let report = run(&e, json!({"app":"Calculator", "items":[{"steps":[
        {"op":"wait","ms":0},
        {"op":"window","app":"Editor","timeoutMs":0},
        {"op":"read","target":{"name":"Notes"},"as":"document"},
    ]}]}));
    assert_eq!(report.reads["document"], "observed document");
    assert!(report.stopped.is_none(), "{report:?}");
    e.backend.with(|s| {
        assert!(s.guarded_apps.is_empty(), "a read must not take over the delivery watcher");
        assert_eq!(s.read_guarded_apps, [Some("Calculator".into()), Some("Editor".into())]);
    });
}

#[test]
fn a_window_step_ends_the_old_sessions_and_later_items_use_the_new_app() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    let editor = fake.add_app_window("Editor", None, "editor", "Document — 1");
    let save = fake.with(|s| {
        s.background.available = true;
        s.add_button(editor, "Save")
    });
    let e = engine(fake, "switch-window");
    let rows = e.windows(None).unwrap().windows;
    let source = &rows.iter().find(|w| w.app == "Calculator").unwrap().id;
    let dest = &rows.iter().find(|w| w.app == "Editor").unwrap().id;
    let report = run(
        &e,
        json!({"window": source, "items": [
            {"steps": [{"op": "key", "key": "tab", "background": true}, click_plus(),
                        {"op": "window", "title": "document", "timeoutMs": 0}]},
            {"steps": [{"op": "press", "target": {"name": "Save"}}, {"op": "activate", "takeover": true}],
             "expect": {"window": {"title": "document"}, "state": "exists"}},
            {"expect": {"window": {"title": "Missing"}, "state": "gone"}}
        ]}),
    );
    assert_eq!(report.done, 3, "{:?}", report.failures);
    assert_eq!(report.window.as_ref(), Some(dest));
    assert_eq!(e.backend.log(), [format!("press:{save}")]);
    assert_eq!(
        e.backend.inputs(),
        ["key:tab", "click:120,110", "keep_in_front"]
    );
    e.backend.with(|s| {
        assert_eq!(s.prepared_apps, ["Calculator", "Editor"]);
        assert_eq!(
            s.guarded_apps,
            [Some("Calculator".into()), Some("Editor".into())]
        );
        assert_eq!(s.takeover.count("restore:front"), 1);
        let idx = |needle| s.takeover.events.iter().position(|e| e == needle).unwrap();
        assert!(idx("background:stop") < idx("activate:Editor"));
        assert!(idx("banner:stop") < idx("activate:Editor"));
    });
}

#[test]
fn a_window_step_refuses_a_forbidden_app_without_switching_or_sending_input() {
    let fake = FakeBackend::new();
    calc_with_frames(&fake);
    fake.add_app_window(
        "1Password",
        Some("com.1password.1password"),
        "1password",
        "Passwords",
    );
    let e = engine(fake, "switch-refuses-password-manager");
    let window = first_window(&e);
    let report = run(
        &e,
        json!({"window": window, "items": [
            {"id": "forbidden", "steps": [{"op": "window", "app": "1Password", "timeoutMs": 0},
                    {"op": "type", "text": "not sent", "takeover": true}]},
            {"steps": [click_plus()]}
        ]}),
    );
    assert_eq!(report.done, 1);
    assert_eq!(report.window.as_ref(), Some(&window));
    assert_eq!(
        failure_reasons(&report),
        [("\"forbidden\"".into(), "forbidden_app".into())]
    );
    assert_eq!(e.backend.inputs(), ["click:120,110"]);
    e.backend
        .with(|s| assert_eq!(s.prepared_apps, ["Calculator"]));
}

#[test]
fn screenshot_points_follow_a_moved_window_but_never_use_a_stale_size() {
    let fake = FakeBackend::new();
    let calc = calc_with_frames(&fake);
    let original = Rect::new(100.0, 100.0, 40.0, 40.0);
    fake.with(|s| {
        s.window_states.insert(
            calc.window,
            WindowState {
                frame: Some(original),
                ..WindowState::default()
            },
        );
    });
    let e = engine(fake, "run-stale-frame");
    let window = first_window(&e);
    let shot = e.screenshot(&window).unwrap();
    e.backend.with(|s| {
        s.window_states.get_mut(&calc.window).unwrap().frame = Some(Rect {
            x: 120.0,
            ..original
        })
    });
    let report = run(
        &e,
        json!({"window": window, "items": [{"steps": [
            {"op": "click", "at": {"x": 0, "y": 0, "frame": shot.frame}, "takeover": true}
        ]}]}),
    );
    assert_eq!(report.done, 1, "{:?}", report.failures);
    assert_eq!(e.backend.inputs(), ["click:130,110"]);
    e.backend.with(|s| {
        s.window_states.get_mut(&calc.window).unwrap().frame = Some(Rect {
            width: 60.0,
            ..original
        })
    });
    let report = run(
        &e,
        json!({"window": window, "items": [{"steps": [
            {"op": "move", "at": {"x": 0, "y": 0}, "takeover": true}
        ]}]}),
    );
    assert_eq!(report.failures[0].reason, "stale_frame");
    assert_eq!(e.backend.inputs(), ["click:130,110"]);
}

#[test]
fn secure_fields_are_not_read_typed_into_or_selected() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.with(|s| {
        let el = s.add_node(Some(c.window), "textfield", Some("Secret"));
        s.nodes[el].secure = true;
        s.nodes[el].value = Some("secret-value".into());
        s.leak_secure_values = true;
    });
    let e = engine(fake, "run-secure-new-ops");
    let window = first_window(&e);
    let target = json!({"name": "Secret"});
    let report = run(
        &e,
        json!({"window": window, "items": [
            {"steps": [{"op": "read", "target": target}]},
            {"steps": [{"op": "type", "target": target, "text": "bar", "takeover": true}]},
            {"steps": [{"op": "selectText", "target": target, "all": true}]}
        ]}),
    );
    assert_eq!(
        report
            .failures
            .iter()
            .map(|f| f.reason.as_str())
            .collect::<Vec<_>>(),
        ["secure_field"; 3]
    );
    assert!(!report.to_json().to_string().contains("secret-value"));
    assert!(
        e.backend.log().is_empty(),
        "must not focus or read full text"
    );
    assert!(e.backend.inputs().is_empty());
}

#[test]
fn gone_rechecks_live_even_if_the_cached_element_is_still_readable() {
    let (e, c, window) = tracked_calc("run-gone-live");
    let plus_ref = ref_of(&e.observe(&window, None, false).unwrap(), "button \"plus\"");
    e.backend.on_perform(move |s, _, _| {
        for node in &mut s.nodes {
            node.children
                .retain(|&child| child != c.other && child != c.plus);
        }
        s.nodes[c.plus].dead = true;
    });
    let report = run(
        &e,
        json!({"window": window, "settleMs": 0, "items": [
            {"steps": [{"op": "press", "target": plus_ref}],
             "expect": {"target": {"name": "other"}, "state": "gone"}},
            {"expect": {"target": plus_ref, "state": "gone"}},
            {"expect": {"target": {"name": "Display"}, "state": "exists"}}
        ]}),
    );
    assert_eq!(report.done, 3, "{:?}", report.failures);
}

#[test]
fn indexed_value_queries_use_document_order_and_reads_preserve_distinct_default_keys() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.with(|s| {
        let group = s.add_node(Some(c.window), "group", None);
        let nested = s.add_node(Some(group), "textfield", Some("Åb nested"));
        let sibling = s.add_node(Some(c.window), "textfield", Some("Åb sibling"));
        for field in [nested, sibling] {
            s.nodes[field].value = Some("Old".into());
        }
    });
    let e = engine(fake, "run-indexed-read");
    let window = first_window(&e);
    let report = run(
        &e,
        json!({"window": window, "items": [{"id": "field", "steps": [
            {"op": "setValue", "target": {"role": "textfield", "contains": "åB", "value": "Old", "nth": 0}, "value": "New"},
            {"op": "read", "target": {"name": "Åb nested"}},
            {"op": "read", "target": {"name": "Åb sibling"}},
            {"op": "read", "target": {"role": "textfield", "value": "Old"}, "as": "matched"}
        ]}]}),
    );
    assert_eq!(report.done, 1, "{:?}", report.failures);
    assert_eq!(
        report.to_json()["reads"],
        json!({"field": "New", "field.2": "Old", "matched": "Old"})
    );
}

#[test]
fn targeted_keyboard_input_requires_focus_before_sending_a_key() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let (accepted, ignored) = fake.with(|s| {
        s.background.available = true;
        let accepted = s.add_node(Some(c.window), "textfield", Some("Accept"));
        let ignored = s.add_node(Some(c.window), "textfield", Some("Ignore"));
        s.nodes[ignored].ignores_focus = true;
        (accepted, ignored)
    });
    let e = engine(fake, "run-focus-key");
    let window = first_window(&e);
    let report = run(
        &e,
        json!({"window": window, "items": [
            {"steps": [{"op": "key", "target": {"name": "Accept"}, "key": "enter", "background": true}]},
            {"steps": [{"op": "type", "target": {"name": "Ignore"}, "text": "not sent", "background": true}]}
        ]}),
    );
    assert_eq!(report.done, 1);
    assert_eq!(report.failures[0].reason, "focus_failed");
    assert_eq!(
        e.backend.log(),
        [format!("focus:{accepted}"), format!("focus:{ignored}")]
    );
    assert_eq!(e.backend.inputs(), ["key:return"]);
}

#[test]
fn select_text_uses_the_whole_field_and_insert_text_replaces_the_selection() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    let field = fake.with(|s| {
        let field = s.add_node(Some(c.window), "textfield", Some("Editor"));
        s.nodes[field].value = Some("가猫".into());
        s.nodes[field].full_text = Some("가猫가猫".into());
        field
    });
    let e = engine(fake, "run-select-insert");
    let window = first_window(&e);
    let report = run(
        &e,
        json!({"window": window, "items": [{"steps": [
            {"op": "selectText", "target": {"name": "Editor"}, "start": 1, "end": 3},
            {"op": "insertText", "target": {"name": "Editor"}, "at": "selection", "text": "X"},
            {"op": "read", "target": {"name": "Editor"}, "as": "result"}
        ]}]}),
    );
    assert_eq!(report.done, 1, "{:?}", report.failures);
    assert_eq!(report.reads["result"], "가X猫");
    assert!(e.backend.log().contains(&format!("select:{field}:3..9")));
}

#[test]
fn a_display_plan_uses_screen_input_and_reports_the_resolved_display() {
    use super::frames::{Frame, FrameTarget};
    let fake = FakeBackend::new();
    let display = Rect::new(500.0, 0.0, 200.0, 100.0);
    fake.with(|s| {
        s.displays.push(DisplayInfo {
            id: "ext".into(),
            name: "External".into(),
            bounds: display,
            scale: 1.0,
            primary: true,
        })
    });
    let e = engine(fake, "run-display");
    e.frames.lock().unwrap().add(
        Frame {
            target: FrameTarget::Display("ext".into()),
            width: 200,
            height: 100,
            area: Some(display),
            window: None,
        },
        true,
    );
    let report = run(
        &e,
        json!({"display": "ext", "items": [{"steps": [
            {"op": "move", "at": {"x": 4, "y": 9}, "takeover": true},
            {"op": "drag", "from": {"x": 4, "y": 9}, "to": {"x": 6, "y": 5}, "takeover": true},
            {"op": "scroll", "at": {"x": 6, "y": 5}, "dx": -50, "dy": 42, "takeover": true}
        ]}]}),
    );
    assert_eq!(report.done, 1, "{:?}", report.failures);
    assert_eq!(report.to_json()["display"], "ext");
    assert!(report.to_json().get("window").is_none());
    let inputs = e.backend.inputs();
    assert_eq!(inputs[0], "move:504.5,9.5");
    assert!(inputs[1].starts_with("drag:[(504.5, 9.5), (506.5, 5.5)]"));
    assert_eq!(inputs[2], "release:drag");
    assert!(inputs[3].starts_with("scroll:506.5,5.5:-50,42:"));
    e.backend.with(|s| {
        assert_eq!(s.guarded_apps, [None]);
        assert!(!s.takeover.events.iter().any(|e| e.starts_with("activate:")));
    });
}

#[test]
fn active_display_is_where_the_focused_window_center_lies() {
    let fake = FakeBackend::new();
    let c = calc(&fake);
    fake.with(|s| {
        for (id, x, primary) in [("main", 0.0, true), ("external", 600.0, false)] {
            s.displays.push(DisplayInfo {
                id: id.into(),
                name: id.into(),
                bounds: Rect::new(x, 0.0, 600.0, 400.0),
                primary,
                scale: 1.0,
            });
        }
        s.window_states.insert(
            c.window,
            WindowState {
                frame: Some(Rect::new(570.0, 20.0, 160.0, 120.0)),
                focused: true,
                minimized: false,
            },
        );
    });
    let e = engine(fake, "run-active-display");
    let report = run(&e, json!({"display": "active", "items": []}));
    assert_eq!(report.display.as_deref(), Some("external"));
    e.backend
        .with(|s| s.window_states.get_mut(&c.window).unwrap().focused = false);
    let report = run(&e, json!({"display": "active", "items": []}));
    assert_eq!(report.display.as_deref(), Some("main"));
}

#[test]
fn a_background_click_that_would_open_an_unrequested_menu_uses_only_takeover() {
    let fake = FakeBackend::new();
    let c = calc_with_frames(&fake);
    fake.with(|s| {
        s.background.available = true;
        let menu = s.add_node(None, "menu", Some("Popup"));
        s.menus_on_input.insert("click:120,110".into(), vec![menu]);
    });
    let e = engine(fake, "run-popup-fallback");
    let window = first_window(&e);
    let report = run(
        &e,
        json!({"window": window, "items": [{"steps": [
            {"op": "click", "target": {"name": "plus"}, "background": true, "takeover": true}
        ]}]}),
    );
    assert_eq!(report.done, 1, "{:?}", report.failures);
    assert_eq!(e.backend.inputs(), ["click:120,110"]);
    assert_eq!(report.warnings.len(), 1);
    e.backend.with(|s| {
        assert_eq!(s.takeover.count("banner:start"), 1);
        assert_eq!(s.open_menus[&c.window].len(), 1);
    });
}

#[test]
fn click_menu_prefers_the_new_popup_and_closes_a_failed_lookup() {
    let fake = FakeBackend::new();
    let c = calc_with_frames(&fake);
    let (new_root, new_item) = fake.with(|s| {
        s.background.available = true;
        let old_root = s.add_node(None, "menu", Some("Previous"));
        let old_item = s.add_node(Some(old_root), "menuitem", Some("Copy"));
        s.nodes[old_item].actions.push("press".into());
        s.open_menus.insert(c.window, vec![old_root]);
        let new_root = s.add_node(None, "menu", Some("Popup"));
        let new_item = s.add_node(Some(new_root), "menuitem", Some("Copy…"));
        s.nodes[new_item].actions.push("press".into());
        s.nodes[new_root].actions.push("cancel".into());
        s.menus_on_input
            .insert("click:120,110".into(), vec![old_root, new_root]);
        (new_root, new_item)
    });
    let e = engine(fake, "run-menu");
    let window = first_window(&e);
    let report = run(
        &e,
        json!({"window": window, "items": [{"steps": [
            {"op": "click", "target": {"name": "plus"}, "background": true, "takeover": true, "menu": ["copy"]}
        ]}]}),
    );
    assert_eq!(report.done, 1, "{:?}", report.failures);
    assert_eq!(e.backend.log(), [format!("press:{new_item}")]);
    assert_eq!(e.backend.inputs(), ["click:120,110"]);
    assert!(report.warnings.is_empty());
    e.backend
        .with(|s| assert_eq!(s.takeover.count("banner:start"), 0));
    e.backend.with(|s| {
        s.open_menus.remove(&c.window);
        s.menus_on_input
            .insert("click:120,110".into(), vec![new_root]);
    });
    let report = run(
        &e,
        json!({"window": window, "items": [{"steps": [
            {"op": "click", "target": {"name": "plus"}, "takeover": true, "menu": ["Missing"]}
        ]}]}),
    );
    assert_eq!(report.failures.len(), 1);
    assert!(report.failures[0].detail.as_ref().unwrap().contains("Copy"));
    assert_eq!(
        e.backend.log().last(),
        Some(&format!("perform:{new_root}:cancel"))
    );
}

#[test]
fn menu_bar_commands_and_ax_triggered_popups_need_no_synthetic_input() {
    let fake = FakeBackend::new();
    let c = calc_with_frames(&fake);
    let (save, command, menu) = fake.with(|s| {
        s.nodes[c.plus].actions.push("showmenu".into());
        let bar = s.add_node(None, "menubar", None);
        s.menu_bars.insert(c.window, bar);
        let file = s.add_node(Some(bar), "menu", Some("File"));
        let save = s.add_node(Some(file), "menuitem", Some("Save…"));
        s.nodes[save].actions.push("press".into());
        let menu = s.add_node(None, "menu", Some("Popup"));
        let command = s.add_node(Some(menu), "menuitem", Some("Inspect"));
        s.nodes[command].actions.push("press".into());
        (save, command, menu)
    });
    let (trigger, window) = (c.plus, c.window);
    fake.on_perform(move |s, el, _| {
        if el == trigger {
            s.open_menus.insert(window, vec![menu]);
        } else if el == command {
            s.open_menus.remove(&window);
        }
    });
    let e = engine(fake, "run-menu-ax");
    let window = first_window(&e);
    let report = run(
        &e,
        json!({"window": window, "items": [{"steps": [
            {"op": "menu", "path": ["File", "Save"]},
            {"op": "press", "target": {"name": "plus"}, "menu": ["Inspect"]},
            {"op": "perform", "target": {"name": "plus"}, "action": "showmenu", "menu": ["Inspect"]}
        ]}]}),
    );
    assert_eq!(report.done, 1, "{:?}", report.failures);
    assert_eq!(
        e.backend.log(),
        [
            format!("press:{save}"),
            format!("press:{trigger}"),
            format!("press:{command}"),
            format!("perform:{trigger}:showmenu"),
            format!("press:{command}"),
        ]
    );
    assert!(e.backend.inputs().is_empty());
    assert!(e.backend.takeover_events().is_empty());
}

#[test]
fn press_without_a_default_action_fails_and_points_to_a_real_click() {
    let fake = FakeBackend::new();
    let c = calc_with_frames(&fake);
    // A web-like element: not disabled, shown, but accessibility offers no press.
    fake.with(|s| {
        let g = s.nodes[c.window].children[0];
        let link = s.add_node(Some(g), "link", Some("Docs"));
        s.nodes[link].actions = vec!["showmenu".into()];
    });
    let e = engine(fake, "press-unsupported");
    let w = first_window(&e);
    let r = run(
        &e,
        json!({"window": w, "items": [{"id": "p", "steps": [
            {"op": "press", "target": {"role": "link", "name": "Docs"}}]}]}),
    );
    assert_eq!(r.done, 0);
    let f = &r.failures[0];
    assert_eq!(f.reason, "action_unsupported");
    let detail = f.detail.as_deref().unwrap();
    assert!(
        detail.contains("showmenu"),
        "the available actions are listed: {detail}"
    );
    assert!(detail.contains("nothing was sent"), "{detail}");
    assert!(
        detail.contains("click") && detail.contains("\"takeover\": true"),
        "{detail}"
    );
    assert!(e.backend.log().is_empty(), "nothing was sent");

    // A named action that does not exist does not get the click hint.
    let r = run(
        &e,
        json!({"window": w, "items": [{"id": "n", "steps": [
            {"op": "perform", "target": {"role": "link", "name": "Docs"}, "action": "nope"}]}]}),
    );
    assert_eq!(r.failures[0].reason, "action_unsupported");
    assert!(!r.failures[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("takeover"));
}
