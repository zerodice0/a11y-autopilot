use super::*;
use crate::backend::fake::FakeBackend;
use crate::backend::{Rect, WindowState};
use crate::engine::EngineConfig;
use crate::lock::InputLock;

#[test]
fn retained_input_releases_on_failure_cancel_idle_and_disconnect() {
    let fixture = || {
        let fake = FakeBackend::new();
        let window = fake.add_app_window("Gesture", None, "Gesture", "Pad");
        fake.with(|state| {
            let pad = state.add_node(Some(window), "slider", Some("Pad"));
            state.nodes[pad].frame = Some(Rect::new(10.0, 10.0, 30.0, 30.0));
            state.window_states.insert(window, WindowState {
                frame: Some(Rect::new(0.0, 0.0, 100.0, 100.0)), focused: true, minimized: false,
            });
        });
        fake
    };
    let files = tempfile::tempdir().unwrap();
    let lock = files.path().join("input.lock");
    let fake_cfg = EngineConfig {
        lock_path: lock.clone(), lock_timeout: Duration::from_millis(30), ..EngineConfig::default()
    };
    let mut refused = Engine::new(fixture(), fake_cfg.clone());
    refused.policy.takeover = crate::policy::Takeover::Refuse;
    let refused = Arc::new(refused);
    let engine = Arc::new(Engine::new(fixture(), fake_cfg));
    let cancel = CancelToken::new();
    let call = |name, args: Value, token: &CancelToken| {
        crate::tools::call_session(&engine, name, &args, token).unwrap()
    };
    let start = |idle| json!({"action":"start","app":"Gesture", "idleMs":idle,"steps":[
        {"op":"down","target":{"role":"slider","name":"Pad"}},
        {"op":"keyDown","key":"shift"}
    ]});
    let events = || engine.backend().with(|state| state.takeover.inputs.clone());
    for (tool, args) in [
        ("desktop_gesture", start(1000)),
        ("desktop_control", json!({"action":"acquire"})),
    ] {
        let result = crate::tools::call_session(&refused, tool, &args, &cancel).unwrap();
        assert_eq!(result.structured.unwrap()["error"], "takeover_refused");
    }
    let rejected = crate::tools::call_session(&refused, "desktop_run", &json!({
        "app":"Gesture", "items":[{"steps":[
            {"op":"gesture","takeover":true,"steps":[{"op":"keyDown","key":"a"}]}
        ]}]
    }), &cancel).unwrap().structured.unwrap();
    assert_eq!(rejected["failures"][0]["reason"], "takeover_refused");
    assert!(refused.backend().with(|state| state.takeover.inputs.is_empty()),
        "a denied gesture must not send any input");
    let held = || events().iter().filter(|v| v.starts_with("down:")).count()
        - events().iter().filter(|v| v.starts_with("up:")).count();
    let control = call("desktop_control", json!({"action":"acquire","reason":"test"}), &cancel);
    assert!(!control.is_error, "{:?}", control.structured);
    let rival = InputLock::new(lock);
    assert!(rival.acquire(Duration::ZERO, || false).is_err());
    let inline = json!({"app":"Gesture","items":[{"steps":[{"op":"gesture","takeover":true,"steps":[
        {"op":"down","target":{"role":"slider","name":"Pad"}},
        {"op":"keyDown","key":"a"},
        {"op":"move","dx":1000,"dy":1000}
    ]}]}]});
    let output = call("desktop_run", inline, &cancel).structured.unwrap();
    assert_eq!(output["failures"][0]["reason"], "offscreen", "{output}");
    assert_eq!(held(), 0);
    assert!(rival.acquire(Duration::ZERO, || false).is_err(), "plan must not drop the control lease");

    let template = call("desktop_run", json!({"app":"Gesture","items":[{"steps":[
        {"op":"set","as":"letter","value":"x"},
        {"op":"repeat","times":1,"steps":[{"op":"gesture","takeover":true,"steps":[
            {"op":"keyDown","key":"${letter}"},{"op":"keyUp","key":"${letter}"}
        ]}]}
    ]}]}), &cancel).structured.unwrap();
    assert_eq!(template["done"], 1, "{template}");
    assert!(events().iter().any(|event| event == "down:Key(Char('x'))"));
    assert_eq!(held(), 0);

    let gesture = call("desktop_gesture", start(1000), &cancel).structured.unwrap();
    let id = gesture["gesture"].as_str().expect("control lock was reused");
    assert_eq!(held(), 2);
    let blocked = call("desktop_run", json!({"app":"Gesture","items":[{"steps":[
        {"op":"key","key":"x","takeover":true}
    ]}]}), &cancel).structured.unwrap();
    assert_eq!(blocked["error"], "gesture_active");
    let read = call("desktop_run", json!({"app":"Gesture","items":[{"steps":[
        {"op":"read","target":{"role":"slider","name":"Pad"}}
    ]}]}), &cancel).structured.unwrap();
    assert_eq!(read["done"], 1, "{read}");
    let advanced = call("desktop_gesture", json!({"action":"advance","gesture":id,"screenshot":true,"steps":[
        {"op":"move","dx":10,"dy":4}
    ]}), &cancel);
    assert!(!advanced.is_error, "{:?}", advanced.structured);
    assert!(advanced.content.iter().any(|part| matches!(part, crate::tools::Content::Image { .. })));
    assert_eq!(held(), 2, "capture must not release input");

    let cancelled = CancelToken::new();
    cancelled.cancel();
    let reply = call("desktop_gesture", json!({"action":"advance","gesture":id,"steps":[{"op":"wait","ms":100}]}), &cancelled).structured.unwrap();
    assert_eq!(reply["error"], "cancelled");
    assert_eq!(held(), 0);

    let gesture = call("desktop_gesture", start(40), &cancel).structured.unwrap();
    let id = gesture["gesture"].as_str().unwrap();
    let limit = Instant::now() + Duration::from_secs(2);
    while held() != 0 && Instant::now() < limit { thread::sleep(Duration::from_millis(5)); }
    assert_eq!(held(), 0);
    let ended = call("desktop_gesture", json!({"action":"finish","gesture":id}), &cancel).structured.unwrap();
    assert_eq!(ended["error"], "gesture_ended");
    assert_eq!(ended["reason"], "idle_timeout");

    assert!(!call("desktop_gesture", start(1000), &cancel).is_error);
    assert_eq!(held(), 2);
    engine.held.shutdown();
    assert_eq!(held(), 0);
    assert!(rival.acquire(Duration::ZERO, || false).is_ok());
}


fn held_key_fixture(with_warning: bool) -> (tempfile::TempDir, Arc<Engine<FakeBackend>>) {
    let fake = FakeBackend::new();
    let window = fake.add_app_window("Gesture", None, "Gesture", "Pad");
    fake.with(|state| {
        state.window_states.insert(window, WindowState {
            frame: Some(Rect::new(0.0, 0.0, 100.0, 100.0)), focused: true, minimized: false,
        });
        if with_warning {
            state.takeover.end_warning = Some("could not restore the cursor".into());
        }
    });
    let files = tempfile::tempdir().unwrap();
    let engine = Arc::new(Engine::new(fake, EngineConfig {
        lock_path: files.path().join("input.lock"), ..EngineConfig::default()
    }));
    (files, engine)
}

#[test]
fn gesture_cleanup_warning_survives_idle_and_failed_start() {
    let (_files, engine) = held_key_fixture(true);
    let cancel = CancelToken::new();
    let call = |args: Value| crate::tools::call_session(&engine, "desktop_gesture", &args, &cancel)
        .unwrap().structured.unwrap();
    let start = |steps: Value| json!({"action":"start","app":"Gesture","idleMs":20,"steps":steps});
    let failed = call(start(json!([
        {"op":"keyDown","key":"shift"},
        {"op":"move","dx":2,"dy":2}
    ])));
    assert_eq!(failed["error"], "invalid_gesture", "{failed}");
    assert_eq!(failed["warnings"], json!(["could not restore the cursor"]));
    let started = call(start(json!([{"op":"keyDown","key":"shift"}])));
    let id = started["gesture"].as_str().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let ended = loop {
        let response = call(json!({"action":"advance","gesture":id,"steps":[{"op":"wait","ms":0}]}));
        if response["error"] == "gesture_ended" {
            break response;
        }
        assert!(Instant::now() < deadline, "{response}");
        thread::sleep(Duration::from_millis(30));
    };
    assert_eq!(ended["reason"], "idle_timeout");
    assert_eq!(ended["warnings"], json!(["could not restore the cursor"]));
}

#[test]
fn abort_seen_first_by_gesture_closes_the_control_lease() {
    let (_files, engine) = held_key_fixture(false);
    let cancel = CancelToken::new();
    let call = |tool, args: Value| crate::tools::call_session(&engine, tool, &args, &cancel)
        .unwrap().structured.unwrap();
    assert_eq!(call("desktop_control", json!({"action":"acquire"}))["active"], true);
    let gesture = call("desktop_gesture", json!({"action":"start","app":"Gesture","steps":[
        {"op":"keyDown","key":"shift"}
    ]}));
    struct BeforeIntervention;
    impl InputGuard for BeforeIntervention {
        fn poll(&mut self) -> Option<Interruption> { None }
        fn warnings(&self) -> Vec<String> { Vec::new() }
    }
    let owner = Arc::clone(&engine);
    engine.held.request(move |state| {
        // Simulate input arriving after a successful control poll, but before
        // the gesture guard polls the shared Wayland seat monitor.
        state.control.as_mut().unwrap().guard = Box::new(BeforeIntervention);
        owner.backend().script_guard(0, Interruption::UserAbort);
        state.tick();
        assert!(state.control.is_none());
        Ok(())
    }).unwrap();
    assert_eq!(call("desktop_control", json!({"action":"state"}))["active"], false);
    let ended = call("desktop_gesture", json!({"action":"finish","gesture":gesture["gesture"]}));
    assert_eq!(ended["reason"], "user_abort", "{ended}");
    assert!(engine.backend().with(|state| state.takeover.inputs.last().unwrap().starts_with("up:")));
}

#[test]
fn input_worker_panic_releases_control_and_accepts_new_input() {
    let (_files, engine) = held_key_fixture(false);
    let cancel = CancelToken::new();
    let call = |tool, args: Value| crate::tools::call_session(&engine, tool, &args, &cancel)
        .unwrap().structured.unwrap();
    assert_eq!(call("desktop_control", json!({"action":"acquire"}))["active"], true);
    let gesture = call("desktop_gesture", json!({"action":"start","app":"Gesture","steps":[
        {"op":"keyDown","key":"shift"}
    ]}));
    assert_eq!(gesture["active"], true, "{gesture}");
    let error = engine.held.request::<()>(|_| panic!("simulated input worker panic")).unwrap_err();
    assert_eq!(error.code, "input_worker_panicked");
    assert_eq!(call("desktop_control", json!({"action":"state"}))["active"], false);
    assert!(engine.backend().with(|state| state.takeover.inputs.last().unwrap().starts_with("up:")));
    let report = call("desktop_run", json!({"app":"Gesture","items":[{"steps":[
        {"op":"key","key":"a","takeover":true}
    ]}]}));
    assert_eq!(report["done"], 1, "{report}");
}
