//! Named plans: a `desktop_run` that succeeded, kept so that it can run again
//! without a model writing it a second time.
//!
//! A plan is stored as the arguments of the call, made independent of the
//! server process that ran it: a window id becomes its app and an element ref
//! becomes the role and name it was read with. Running it again goes through
//! the same parser, safety checks and expectations as the first run.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;

use serde_json::{json, Map, Value};

use crate::backend::Backend;
use crate::engine::plan::{parse_run_args, RunArgs, WindowRef};
use crate::engine::{handles, Engine, RunReport, ToolError};

const MAX_NAME_CHARS: usize = 64;
const SELECTORS: [&str; 3] = ["window", "app", "display"];

/// `$XDG_DATA_HOME/a11y-autopilot/plans`, by default below `~/.local/share`.
pub(crate) fn default_dir() -> PathBuf {
    crate::setup::xdg_home("XDG_DATA_HOME", ".local/share")
        .unwrap_or_else(std::env::temp_dir)
        .join("a11y-autopilot/plans")
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::new("invalid_arguments", message)
}

fn storage(error: std::io::Error) -> ToolError {
    ToolError::new("plan_storage", format!("cannot use the saved plans: {error}"))
}

/// The plans of one directory, one JSON file each.
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn path(&self, name: &str) -> Result<PathBuf, ToolError> {
        let valid = !name.starts_with(['.', ' '])
            && !name.ends_with(' ')
            && (1..=MAX_NAME_CHARS).contains(&name.chars().count())
            && name.chars().all(|c| c.is_alphanumeric() || " -_.".contains(c));
        if !valid {
            return Err(invalid(format!(
                "plan name {name:?}: use 1 to {MAX_NAME_CHARS} letters, digits, spaces, '-', '_' or '.'"
            )));
        }
        Ok(self.dir.join(format!("{name}.json")))
    }

    pub fn names(&self) -> Result<Vec<String>, ToolError> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(storage(e)),
        };
        let mut names: Vec<String> = entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter_map(|file| file.strip_suffix(".json").map(str::to_owned))
            .filter(|name| self.path(name).is_ok())
            .collect();
        names.sort_unstable();
        Ok(names)
    }

    pub fn load(&self, name: &str) -> Result<Map<String, Value>, ToolError> {
        let text = match fs::read_to_string(self.path(name)?) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Err(self.unknown(name)?),
            Err(e) => return Err(storage(e)),
        };
        serde_json::from_str(&text).map_err(|e| {
            ToolError::new("plan_storage", format!("saved plan {name:?} is damaged: {e}"))
        })
    }

    fn unknown(&self, name: &str) -> Result<ToolError, ToolError> {
        let names = self.names()?;
        let known = if names.is_empty() { "none".into() } else { names.join(", ") };
        Ok(ToolError::new(
            "unknown_plan",
            format!("no saved plan {name:?}; saved plans: {known}"),
        ))
    }

    /// Replaces the plan in one step, so a reader never sees half a file. Only
    /// the user can read it: a plan can hold text that was typed.
    fn save(&self, name: &str, plan: &Value) -> Result<(), ToolError> {
        let path = self.path(name)?;
        let write = || {
            fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.dir)?;
            let partial = self.dir.join(format!(".{}.tmp", std::process::id()));
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&partial)?;
            file.write_all(plan.to_string().as_bytes())?;
            fs::rename(&partial, path)
        };
        write().map_err(storage)
    }

    pub fn delete(&self, name: &str) -> Result<(), ToolError> {
        match fs::remove_file(self.path(name)?) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Err(self.unknown(name)?),
            Err(e) => Err(storage(e)),
        }
    }

    /// The full arguments of a call that names a saved plan.
    fn recall(&self, name: &Value, call: &Map<String, Value>) -> Result<Value, ToolError> {
        let name = name.as_str().ok_or_else(|| invalid("plan: expected a string"))?;
        let given = || call.iter().filter(|(key, value)| *key != "plan" && !value.is_null());
        if let Some((key, _)) = given().find(|(key, _)| matches!(key.as_str(), "items" | "saveAs")) {
            return Err(invalid(format!("{key}: not allowed together with plan")));
        }
        let mut args = self.load(name)?;
        if given().any(|(key, _)| SELECTORS.contains(&key.as_str())) {
            for key in SELECTORS {
                args.remove(key);
            }
        }
        for (key, value) in given() {
            if key == "vars" {
                set_vars(&mut args, value)?;
            } else {
                args.insert(key.clone(), value.clone());
            }
        }
        Ok(Value::Object(args))
    }
}

fn set_vars(args: &mut Map<String, Value>, new: &Value) -> Result<(), ToolError> {
    let new = new.as_object().ok_or_else(|| invalid("vars: expected an object"))?;
    let mut none = Map::new();
    let vars = args.get_mut("vars").and_then(Value::as_object_mut).unwrap_or(&mut none);
    for (name, value) in new {
        let Some(slot) = vars.get_mut(name) else {
            let known: Vec<&str> = vars.keys().map(String::as_str).collect();
            return Err(invalid(format!(
                "vars.{name}: this plan has no such variable; it has: {}",
                if known.is_empty() { "none".into() } else { known.join(", ") }
            )));
        };
        *slot = value.clone();
    }
    Ok(())
}

/// A plan that is saved if its run succeeds.
pub(crate) struct Draft {
    store: Store,
    name: String,
    /// Why the plan cannot be repeated by another server process, otherwise.
    plan: Result<Value, String>,
}

impl Draft {
    /// Adds `saved` or `notSaved` with the reason to the result of the run.
    pub(crate) fn finish(self, report: &RunReport, result: &mut Value) {
        let complete = report.stopped.is_none() && report.total > 0 && report.done == report.total;
        let saved = if complete {
            self.plan.and_then(|plan| self.store.save(&self.name, &plan).map_err(|e| e.message))
        } else {
            Err("only a plan whose items all pass is saved".into())
        };
        match saved {
            Ok(()) => result["saved"] = json!(self.name),
            Err(reason) => result["notSaved"] = json!(reason),
        }
    }
}

/// Reads the arguments of `desktop_run`, which can name a saved plan or ask for
/// this one to be saved.
pub(crate) fn prepare<B: Backend>(
    engine: &Engine<B>,
    call: &Value,
) -> Result<(RunArgs, Option<Draft>), ToolError> {
    let given = |key| call.get(key).filter(|value| !value.is_null());
    let store = Store::new(&engine.cfg.plans_dir);
    if let (Some(name), Some(call)) = (given("plan"), call.as_object()) {
        let args = parse_run_args(&store.recall(name, call)?).map_err(invalid)?;
        return Ok((args, None));
    }
    let args = parse_run_args(call).map_err(invalid)?;
    let Some(name) = given("saveAs") else {
        return Ok((args, None));
    };
    let name = name.as_str().ok_or_else(|| invalid("saveAs: expected a string"))?;
    store.path(name)?;
    let plan = portable(engine, call, &args);
    Ok((args, Some(Draft { store, name: name.into(), plan })))
}

fn portable<B: Backend>(engine: &Engine<B>, call: &Value, args: &RunArgs) -> Result<Value, String> {
    if handles::is_private() {
        return Err("a plan on a private desktop cannot be saved; its windows end with the session".into());
    }
    if engine.policy.allow_secure_input {
        return Err("plans are not saved while password input is allowed; they could hold a password".into());
    }
    let mut plan = call.as_object().expect("parsed arguments").clone();
    plan.remove("saveAs");
    plan.remove("observe");
    if let WindowRef::Id(id) = &args.window {
        let (_, window) = engine.resolve_window(id).map_err(|e| e.message)?;
        plan.remove("window");
        plan.insert("app".into(), json!(window.app.app_id()));
    }
    if let Some(items) = plan.get_mut("items") {
        let mut windows = HashMap::new();
        name_elements(items, &mut |reference| {
            let (_, entry) = engine.ref_entry(reference).map_err(|e| e.message)?;
            if let std::collections::hash_map::Entry::Vacant(slot) = windows.entry(entry.window) {
                slot.insert(engine.name_counts(entry.window).map_err(|e| e.message)?);
            }
            let identity = (entry.role, entry.name.unwrap_or_default());
            if identity.1.is_empty() || windows[&entry.window].get(&identity) != Some(&1) {
                return Err(format!("{reference} has no role and name of its own; target it with role, name and nth"));
            }
            // The name is text here, not a template.
            Ok((identity.0, identity.1.replace("${", "$${")))
        })?;
    }
    Ok(Value::Object(plan))
}

/// Replaces element refs by role and name in everything but literal values.
fn name_elements(
    value: &mut Value,
    identify: &mut impl FnMut(&str) -> Result<(String, String), String>,
) -> Result<(), String> {
    match value {
        Value::Array(values) => values.iter_mut().try_for_each(|v| name_elements(v, identify)),
        Value::Object(fields) => {
            if fields.contains_key("x") && fields.contains_key("y") {
                return Err("it uses screenshot coordinates, which are not valid in a later run".into());
            }
            if let Some(Value::String(reference)) = fields.get("target") {
                let target = json!({ "ref": reference });
                fields.insert("target".into(), target);
            }
            if let Some(Value::String(reference)) = fields.get("ref") {
                let (role, name) = identify(reference)?;
                fields.remove("ref");
                fields.insert("role".into(), json!(role));
                fields.insert("name".into(), json!(name));
            }
            fields
                .iter_mut()
                .filter(|(key, v)| *key != "value" && !(*key == "in" && v.is_array()))
                .try_for_each(|(_, v)| name_elements(v, identify))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests;
