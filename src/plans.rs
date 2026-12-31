//! Named desktop and browser plans, kept so they can run again without a model.
//!
//! Saved arguments name windows by app, tabs by page and elements by role and
//! name rather than by process-local IDs. Replay uses the original tool's
//! parser, safety checks and expectations.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Map, Value};

use crate::backend::Backend;
use crate::engine::plan::{parse_run_args, RunArgs, WindowRef};
use crate::engine::{handles, Engine, RunReport, ToolError};
use crate::policy::Policy;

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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Desktop,
    Browser,
}

impl Kind {
    fn marker(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Browser => "browser",
        }
    }

    pub(crate) fn tool(self) -> &'static str {
        match self {
            Self::Desktop => "desktop_run",
            Self::Browser => "browser_run",
        }
    }
}

pub(crate) struct Stored {
    pub(crate) kind: Kind,
    pub(crate) args: Map<String, Value>,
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

    pub(crate) fn load(&self, name: &str) -> Result<Stored, ToolError> {
        let text = match fs::read_to_string(self.path(name)?) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Err(self.unknown(name)?),
            Err(e) => return Err(storage(e)),
        };
        let mut args: Map<String, Value> = serde_json::from_str(&text).map_err(|e| {
            ToolError::new("plan_storage", format!("saved plan {name:?} is damaged: {e}"))
        })?;
        let kind = match args.remove("kind") {
            None => Kind::Desktop,
            Some(Value::String(kind)) if kind == "desktop" => Kind::Desktop,
            Some(Value::String(kind)) if kind == "browser" => Kind::Browser,
            _ => {
                return Err(ToolError::new(
                    "plan_storage",
                    format!("saved plan {name:?} has an unknown kind"),
                ));
            }
        };
        Ok(Stored { kind, args })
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
    fn save(&self, name: &str, kind: Kind, mut plan: Map<String, Value>) -> Result<(), ToolError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = self.path(name)?;
        plan.insert("kind".into(), json!(kind.marker()));
        let write = || {
            fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.dir)?;
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let partial = self.dir.join(format!(".{}-{id}.tmp", std::process::id()));
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&partial)?;
            let result = file
                .write_all(Value::Object(plan).to_string().as_bytes())
                .and_then(|()| fs::rename(&partial, path));
            if result.is_err() {
                let _ = fs::remove_file(partial);
            }
            result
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
    pub(crate) fn recall(&self, call: &Value, kind: Kind) -> Result<Option<Value>, ToolError> {
        let Some(name) = call.get("plan").filter(|value| !value.is_null()) else {
            return Ok(None);
        };
        let name = name.as_str().ok_or_else(|| invalid("plan: expected a string"))?;
        let call = call.as_object().expect("plan field");
        let given = || call.iter().filter(|(key, value)| *key != "plan" && !value.is_null());
        if let Some((key, _)) = given().find(|(key, value)| {
            matches!(key.as_str(), "items" | "saveAs")
                || (kind == Kind::Browser && (matches!(key.as_str(), "tab" | "url") || (*key == "close" && **value != false)))
        }) {
            return Err(invalid(format!("{key}: not allowed together with plan")));
        }
        let Stored { kind: saved_kind, mut args } = self.load(name)?;
        if kind != saved_kind {
            return Err(invalid(format!("saved plan {name:?}: use {}", saved_kind.tool())));
        }
        if kind == Kind::Desktop && given().any(|(key, _)| SELECTORS.contains(&key.as_str())) {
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
        Ok(Some(Value::Object(args)))
    }

    pub(crate) fn request_save(self, call: &Value, kind: Kind) -> Result<Option<SaveRequest>, ToolError> {
        let Some(name) = call.get("saveAs").filter(|value| !value.is_null()) else {
            return Ok(None);
        };
        let name = name.as_str().ok_or_else(|| invalid("saveAs: expected a string"))?;
        self.path(name)?;
        Ok(Some(SaveRequest { store: self, name: name.into(), kind }))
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

pub(crate) struct SaveRequest {
    store: Store,
    name: String,
    kind: Kind,
}

impl SaveRequest {
    pub(crate) fn draft(
        self,
        policy: Policy,
        portable: impl FnOnce() -> Result<Map<String, Value>, String>,
    ) -> Draft {
        let plan = if policy.allow_secure_input {
            Err("plans are not saved while password input is allowed; they could hold a password".into())
        } else {
            portable()
        };
        Draft { request: self, plan }
    }
}

/// A plan that is saved if its run succeeds.
pub(crate) struct Draft {
    request: SaveRequest,
    /// Why the plan cannot be repeated by another server process, otherwise.
    plan: Result<Map<String, Value>, String>,
}

impl Draft {
    pub(crate) fn finish(self, report: &RunReport, result: &mut Value) {
        self.finish_run(report.total, report.done, report.stopped.is_some(), result);
    }

    /// Adds `saved` or `notSaved` with the reason to the result of the run.
    pub(crate) fn finish_run(self, total: usize, done: usize, stopped: bool, result: &mut Value) {
        let SaveRequest { store, name, kind } = self.request;
        let saved = if !stopped && total > 0 && done == total {
            self.plan.and_then(|plan| store.save(&name, kind, plan).map_err(|e| e.message))
        } else {
            Err("only a plan whose items all pass is saved".into())
        };
        match saved {
            Ok(()) => result["saved"] = json!(name),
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
    let store = Store::new(&engine.cfg.plans_dir);
    if let Some(saved) = store.recall(call, Kind::Desktop)? {
        return Ok((parse_run_args(&saved).map_err(invalid)?, None));
    }
    let args = parse_run_args(call).map_err(invalid)?;
    let draft = store
        .request_save(call, Kind::Desktop)?
        .map(|request| request.draft(engine.policy, || portable(engine, call, &args)));
    Ok((args, draft))
}

fn portable<B: Backend>(engine: &Engine<B>, call: &Value, args: &RunArgs) -> Result<Map<String, Value>, String> {
    if handles::is_private() {
        return Err("a plan on a private desktop cannot be saved; its windows end with the session".into());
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
            Ok(identity)
        })?;
    }
    Ok(plan)
}

/// Replaces element refs by role and name in everything but literal values.
/// Names returned by `identify` are text, not templates.
pub(crate) fn name_elements(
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
                fields.insert("name".into(), json!(name.replace("${", "$${")));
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
