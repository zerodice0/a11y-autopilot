use std::sync::Arc;

use serde_json::{json, Value};

use super::Store;
use crate::backend::fake::FakeBackend;
use crate::cancel::CancelToken;
use crate::engine::{Engine, EngineConfig};
use crate::tools;

struct Desk {
    engine: Arc<Engine<FakeBackend>>,
    files: tempfile::TempDir,
    notes: usize,
}

/// An app with one field, two buttons called "Add" and one called "Save".
/// Every call uses a new server process as far as ids are concerned.
fn desk(files: Option<tempfile::TempDir>) -> Desk {
    let files = files.unwrap_or_else(|| tempfile::tempdir().unwrap());
    let fake = FakeBackend::new();
    let window = fake.add_app_window("Ledger", Some("org.example.ledger"), "Ledger", "Ledger");
    let notes = fake.with(|state| {
        let notes = state.add_node(Some(window), "textfield", Some("Notes"));
        state.nodes[notes].value = Some(String::new());
        for name in ["Add", "Add", "Save"] {
            state.add_button(window, name);
        }
        notes
    });
    let engine = Arc::new(Engine::new(fake, EngineConfig {
        lock_path: files.path().join("input.lock"),
        plans_dir: files.path().join("plans"),
        default_settle: std::time::Duration::from_millis(50),
        ..EngineConfig::default()
    }));
    Desk { engine, files, notes }
}

impl Desk {
    fn call(&self, tool: &str, args: Value) -> tools::ToolOutput {
        tools::call_session(&self.engine, tool, &args, &CancelToken::new()).unwrap()
    }

    fn run(&self, args: Value) -> Value {
        self.call("desktop_run", args).structured.unwrap()
    }

    fn notes(&self) -> String {
        self.engine.backend().with(|state| state.nodes[self.notes].value.clone().unwrap())
    }

    fn restart(self) -> Desk {
        desk(Some(self.files))
    }
}

fn write_note(value: &str) -> Value {
    json!([{"id": "note", "steps": [
        {"op": "setValue", "target": {"role": "textfield", "name": "Notes"}, "value": value},
    ], "expect": {"target": {"role": "textfield", "name": "Notes"}, "equals": value}}])
}

#[test]
fn a_saved_plan_runs_in_a_new_server_with_other_values() {
    let first = desk(None);
    let saved = first.run(json!({
        "app": "Ledger", "vars": {"who": "Kim", "sum": 12}, "saveAs": "월말 정산",
        "items": write_note("${who}: ${sum}"),
    }));
    assert_eq!(saved["saved"], "월말 정산", "{saved}");
    assert_eq!(first.notes(), "Kim: 12");

    let later = first.restart();
    let info = later.call("desktop_info", json!({})).structured.unwrap();
    assert_eq!(info["plans"], json!(["월말 정산"]));
    let defaults = later.run(json!({"plan": "월말 정산"}));
    assert_eq!(defaults["done"], 1, "{defaults}");
    assert_eq!(later.notes(), "Kim: 12");
    later.run(json!({"plan": "월말 정산", "vars": {"sum": 40}}));
    assert_eq!(later.notes(), "Kim: 40");
    // The override is for that run only.
    later.run(json!({"plan": "월말 정산"}));
    assert_eq!(later.notes(), "Kim: 12");
}

#[test]
fn window_ids_and_refs_are_saved_as_app_role_and_name() {
    let first = desk(None);
    let tree = first.call("desktop_observe", json!({"app": "Ledger"}));
    let tools::Content::Text(tree) = &tree.content[0] else { panic!("no tree") };
    let refs = |name: &str| -> Vec<String> {
        tree.lines().filter(|line| line.contains(name))
            .map(|line| line.split("[ref=").nth(1).unwrap().split(']').next().unwrap().to_owned())
            .collect()
    };
    let press = |target: &str, name: &str| json!({
        "window": "w1", "saveAs": name, "items": [{"steps": [{"op": "press", "target": target}]}],
    });
    let saved = first.run(press(&refs("Save")[0], "save"));
    assert_eq!(saved["saved"], "save", "{saved}");
    // Two buttons share this name, so a later run could press the wrong one.
    let ambiguous = first.run(press(&refs("Add")[0], "add"));
    assert_eq!(ambiguous["done"], 1);
    assert!(ambiguous["notSaved"].as_str().unwrap().contains("nth"), "{ambiguous}");

    let later = first.restart();
    let again = later.run(json!({"plan": "save"}));
    assert_eq!(again["done"], 1, "{again}");
    assert_eq!(later.engine.backend().log().iter().filter(|l| l.contains("press")).count(), 1);
}

#[test]
fn only_a_complete_repeatable_plan_is_saved() {
    let d = desk(None);
    let missing = d.run(json!({"app": "Ledger", "saveAs": "x", "items": [
        {"steps": [{"op": "press", "target": {"role": "button", "name": "Gone"}}]},
    ]}));
    assert!(missing["notSaved"].is_string(), "{missing}");
    let mut wrong = write_note("a");
    wrong[0]["expect"]["equals"] = json!("b");
    assert!(d.run(json!({"app": "Ledger", "saveAs": "x", "items": wrong}))["notSaved"].is_string());
    assert_eq!(Store::new(d.files.path().join("plans")).names().unwrap(), Vec::<String>::new());

    let mut pixels = json!({"steps": [{"op": "click", "at": {"x": 1, "y": 2}, "takeover": true}]});
    let error = super::name_elements(&mut pixels, &mut |_| unreachable!()).unwrap_err();
    assert!(error.contains("coordinates"));
    // Literal data is never mistaken for a target.
    let literal = json!({"steps": [
        {"op": "set", "as": "row", "value": {"ref": "e1", "x": 1, "y": 2}},
        {"op": "forEach", "as": "r", "in": [{"ref": "e2"}], "steps": []},
    ]});
    let mut kept = literal.clone();
    super::name_elements(&mut kept, &mut |_| unreachable!()).unwrap();
    assert_eq!(kept, literal);
}

#[test]
fn password_input_mode_never_writes_a_plan() {
    let mut d = desk(None);
    Arc::get_mut(&mut d.engine).unwrap().policy.allow_secure_input = true;
    let result = d.run(json!({"app": "Ledger", "saveAs": "secret", "items": write_note("hunter2")}));
    assert_eq!(result["done"], 1);
    assert!(result["notSaved"].as_str().unwrap().contains("password"), "{result}");
    assert!(!d.files.path().join("plans").exists());
}

#[test]
fn wrong_names_and_variables_send_nothing() {
    let d = desk(None);
    let args = |extra: Value| {
        let mut args = json!({"app": "Ledger", "vars": {"who": "Kim"}, "items": write_note("${who}")});
        args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        args
    };
    for name in ["", "../x", "a/b", ".hidden", "a\0b", " a"] {
        let error = d.run(args(json!({"saveAs": name})));
        assert_eq!(error["error"], "invalid_arguments", "{name:?}: {error}");
        assert_eq!(d.run(json!({"plan": name}))["error"], "invalid_arguments", "{name:?}");
    }
    assert_eq!(d.notes(), "", "a plan with an invalid name must not run");

    d.run(args(json!({"saveAs": "note"})));
    let unknown = d.run(json!({"plan": "nope"}));
    assert_eq!(unknown["error"], "unknown_plan");
    assert!(unknown["message"].as_str().unwrap().contains("note"));
    let typo = d.run(json!({"plan": "note", "vars": {"whom": "Lee"}}));
    assert!(typo["message"].as_str().unwrap().contains("it has: who"), "{typo}");
    let both = d.run(json!({"plan": "note", "items": []}));
    assert!(both["message"].as_str().unwrap().contains("items"), "{both}");
    assert_eq!(d.notes(), "Kim");
}

#[test]
fn a_legacy_desktop_plan_runs_but_a_browser_plan_points_to_its_own_tool() {
    let d = desk(None);
    let dir = d.files.path().join("plans");
    std::fs::create_dir_all(&dir).unwrap();
    let legacy = json!({"app": "Ledger", "items": write_note("legacy")});
    std::fs::write(dir.join("old.json"), legacy.to_string()).unwrap();
    let played = d.run(json!({"plan": "old"}));
    assert_eq!(played["done"], 1, "{played}");
    assert_eq!(d.notes(), "legacy");

    let browser = json!({"kind": "browser", "tab": "https://example.test/", "items": []});
    std::fs::write(dir.join("browser.json"), browser.to_string()).unwrap();
    let error = d.run(json!({"plan": "browser"}));
    assert_eq!(error["error"], "invalid_arguments", "{error}");
    assert!(error["message"].as_str().unwrap().contains("use browser_run"), "{error}");
    assert_eq!(d.notes(), "legacy");
}

#[test]
fn a_plan_is_private_to_the_user_and_replaced_as_a_whole() {
    use std::os::unix::fs::PermissionsExt;
    let d = desk(None);
    for text in ["first", "second"] {
        let result = d.run(json!({"app": "Ledger", "saveAs": "note", "items": write_note(text)}));
        assert_eq!(result["saved"], "note", "{result}");
    }
    let dir = d.files.path().join("plans");
    let files: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|f| f.unwrap().file_name()).collect();
    assert_eq!(files, ["note.json"]);
    let mode = |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&dir), mode(&dir.join("note.json"))), (0o700, 0o600));
    d.run(json!({"plan": "note"}));
    assert_eq!(d.notes(), "second");
    let store = Store::new(dir);
    store.delete("note").unwrap();
    assert_eq!(store.delete("note").unwrap_err().code, "unknown_plan");
}
