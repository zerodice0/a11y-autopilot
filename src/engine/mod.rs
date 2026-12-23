//! Platform independent engine: window registry, observation, plan execution.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

use crate::backend::{
    AppInfo, Backend, BackendError, BackendResult, ErrorKind, NodeInfo, ReadOpts, Screenshot,
    ValueRead, WindowInfo,
};
use crate::lock::InputLock;
use crate::safety;

pub mod plan;
mod refs;
mod run;
mod tracked;
mod tree;

pub use run::{Failure, RunReport, StopReason, Stopped};

use refs::RefTable;
use tracked::Tracked;
use tree::{redacted, render};

/// Most per-app problems listed in a `desktop_windows` result.
const MAX_WARNINGS: usize = 5;

/// An error returned to the caller as a failed tool result.
#[derive(Debug, Clone)]
pub struct ToolError {
    pub code: &'static str,
    pub message: String,
}

impl ToolError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({ "error": self.code, "message": self.message })
    }
}

impl From<BackendError> for ToolError {
    fn from(e: BackendError) -> Self {
        let code = match e.kind {
            ErrorKind::Stale => "stale",
            ErrorKind::Unsupported => "unsupported",
            ErrorKind::Permission => "permission_denied",
            ErrorKind::Busy => "app_busy",
            ErrorKind::Failed => "backend_error",
        };
        ToolError::new(code, e.message)
    }
}

#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub lock_path: std::path::PathBuf,
    /// How long `desktop_run` waits for another process to release the input lock.
    pub lock_timeout: Duration,
    /// Node limit of `desktop_observe`.
    pub max_nodes: usize,
    /// Node limit of the window walk used to resolve `{role, name}` targets.
    pub snapshot_max_nodes: usize,
    /// Longest a single walk of a window's tree may take.
    pub walk_budget: Duration,
    /// Default time an `expect` may take to become true.
    pub default_settle: Duration,
    /// Pause between polls while waiting for a condition.
    pub poll_interval: Duration,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            lock_path: InputLock::default_path(),
            lock_timeout: Duration::from_secs(5),
            max_nodes: 800,
            snapshot_max_nodes: 4000,
            walk_budget: Duration::from_secs(20),
            default_settle: Duration::from_millis(1000),
            poll_interval: Duration::from_millis(10),
        }
    }
}

/// Windows seen so far. An id stays attached to the same window element for as
/// long as the server runs.
struct WindowRegistry<E> {
    next: u32,
    by_element: HashMap<E, u32>,
    entries: HashMap<u32, WindowInfo<E>>,
}

impl<E: Clone + Eq + Hash> WindowRegistry<E> {
    fn new() -> Self {
        Self {
            next: 0,
            by_element: HashMap::new(),
            entries: HashMap::new(),
        }
    }

    fn upsert(&mut self, info: WindowInfo<E>) -> u32 {
        if let Some(&id) = self.by_element.get(&info.element) {
            self.entries.insert(id, info);
            return id;
        }
        self.next += 1;
        let id = self.next;
        self.by_element.insert(info.element.clone(), id);
        self.entries.insert(id, info);
        id
    }

    fn get(&self, id: u32) -> Option<&WindowInfo<E>> {
        self.entries.get(&id)
    }
}

/// One row of `desktop_windows`.
#[derive(Clone, Debug)]
pub struct WindowRow {
    pub id: String,
    pub app: String,
    pub app_id: String,
    pub title: String,
    pub pid: u32,
}

#[derive(Clone, Debug, Default)]
pub struct WindowsReport {
    pub windows: Vec<WindowRow>,
    /// Apps left out because the safety policy forbids them.
    pub hidden_apps: usize,
    pub warnings: Vec<String>,
}

impl WindowsReport {
    pub fn to_json(&self) -> Value {
        let windows: Vec<Value> = self
            .windows
            .iter()
            .map(|w| {
                json!({
                    "id": w.id,
                    "app": w.app,
                    "appId": w.app_id,
                    "title": w.title,
                    "pid": w.pid,
                })
            })
            .collect();
        let mut v = json!({ "windows": windows });
        if self.hidden_apps > 0 {
            v["hiddenApps"] = json!(self.hidden_apps);
        }
        if !self.warnings.is_empty() {
            v["warnings"] = json!(self.warnings);
        }
        v
    }
}

/// Lines of the most recent observation of a window, for `diff`.
struct Observed {
    lines: Vec<(u32, String)>,
    truncated: bool,
}

pub struct Engine<B: Backend> {
    pub(crate) backend: B,
    pub(crate) cfg: EngineConfig,
    pub(crate) refs: Mutex<RefTable<B::Element>>,
    windows: Mutex<WindowRegistry<B::Element>>,
    observed: Mutex<HashMap<u32, Observed>>,
    tracked: Mutex<HashMap<u32, Tracked<B::Element>>>,
    pub(crate) lock: InputLock,
}

fn parse_window_id(s: &str) -> Option<u32> {
    let t = s.trim();
    let digits = t
        .strip_prefix('w')
        .or_else(|| t.strip_prefix('W'))
        .unwrap_or(t);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Apps selected by `filter`: exact matches if any, otherwise partial matches.
fn filter_apps(apps: Vec<AppInfo>, filter: Option<&str>) -> Vec<AppInfo> {
    let Some(f) = filter.map(str::trim).filter(|f| !f.is_empty()) else {
        return apps;
    };
    if apps.iter().any(|a| a.matches_exact(f)) {
        return apps.into_iter().filter(|a| a.matches_exact(f)).collect();
    }
    apps.into_iter().filter(|a| a.matches_partial(f)).collect()
}

impl<B: Backend> Engine<B> {
    pub fn new(backend: B, cfg: EngineConfig) -> Self {
        let lock = InputLock::new(cfg.lock_path.clone());
        Self {
            backend,
            cfg,
            refs: Mutex::new(RefTable::new()),
            windows: Mutex::new(WindowRegistry::new()),
            observed: Mutex::new(HashMap::new()),
            tracked: Mutex::new(HashMap::new()),
            lock,
        }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Reads an element and drops the value of secure fields even if a backend
    /// returned one: password-style values never leave the engine.
    pub(crate) fn read_node(&self, el: &B::Element, opts: ReadOpts) -> BackendResult<NodeInfo> {
        self.backend.read(el, opts).map(redacted)
    }

    /// Lists windows (optionally of one app) and registers their ids.
    pub fn windows(&self, app: Option<&str>) -> Result<WindowsReport, ToolError> {
        let apps = filter_apps(self.backend.apps()?, app);
        let (visible, hidden): (Vec<AppInfo>, Vec<AppInfo>) = apps
            .into_iter()
            .partition(|a| safety::forbidden_reason(a).is_none());
        if let Some(f) = app {
            if visible.is_empty() && !hidden.is_empty() {
                return Err(ToolError::new(
                    "forbidden_app",
                    format!("'{f}': {}", safety::FORBIDDEN_REASON),
                ));
            }
        }
        let mut report = WindowsReport {
            hidden_apps: hidden.len(),
            ..WindowsReport::default()
        };
        for a in &visible {
            match self.backend.windows(a) {
                Ok(list) => {
                    let mut reg = self.windows.lock().unwrap();
                    for w in list {
                        let title = w.title.clone();
                        let id = reg.upsert(w);
                        report.windows.push(WindowRow {
                            id: format!("w{id}"),
                            app: a.name.clone(),
                            app_id: a.app_id().to_string(),
                            title,
                            pid: a.pid,
                        });
                    }
                }
                Err(e) if e.kind == ErrorKind::Permission => return Err(e.into()),
                Err(e) => report.warnings.push(format!("{}: {}", a.name, e.message)),
            }
        }
        if report.warnings.len() > MAX_WARNINGS {
            let more = report.warnings.len() - MAX_WARNINGS;
            report.warnings.truncate(MAX_WARNINGS);
            report
                .warnings
                .push(format!("… and {more} more apps could not be read"));
        }
        Ok(report)
    }

    /// Looks a window id up, applies the safety policy and checks the window
    /// still exists.
    pub(crate) fn resolve_window(
        &self,
        id: &str,
    ) -> Result<(u32, WindowInfo<B::Element>), ToolError> {
        let n = parse_window_id(id).ok_or_else(|| {
            ToolError::new(
                "invalid_window",
                format!(
                    "'{id}' is not a window id; use an id returned by desktop_windows (e.g. w1)"
                ),
            )
        })?;
        let info = self
            .windows
            .lock()
            .unwrap()
            .get(n)
            .cloned()
            .ok_or_else(|| {
                ToolError::new(
                    "unknown_window",
                    format!("window w{n} is unknown; call desktop_windows first"),
                )
            })?;
        if safety::forbidden_reason(&info.app).is_some() {
            return Err(ToolError::new(
                "forbidden_app",
                format!("{}: {}", info.app.name, safety::FORBIDDEN_REASON),
            ));
        }
        match self.read_node(&info.element, ReadOpts::IDENTITY) {
            Ok(_) => Ok((n, info)),
            Err(e) if e.kind == ErrorKind::Stale => Err(ToolError::new(
                "window_gone",
                format!("window w{n} no longer exists; call desktop_windows again"),
            )),
            Err(e) => Err(e.into()),
        }
    }

    /// Resolves an app name to its only window, registering it under the same id
    /// `desktop_windows` reports. Fails without choosing when the app has no
    /// window or several.
    pub(crate) fn resolve_app_window(
        &self,
        app: &str,
    ) -> Result<(u32, WindowInfo<B::Element>), ToolError> {
        let report = self.windows(Some(app))?;
        match report.windows.as_slice() {
            [row] => self.resolve_window(&row.id),
            [] => {
                let mut message = format!("no window found for app '{app}'");
                if !report.warnings.is_empty() {
                    message.push_str(&format!(" ({})", report.warnings.join("; ")));
                }
                Err(ToolError::new("no_window", message))
            }
            rows => {
                let candidates: Vec<String> = rows
                    .iter()
                    .map(|w| format!("{} \"{}\" ({})", w.id, w.title, w.app))
                    .collect();
                Err(ToolError::new(
                    "ambiguous_window",
                    format!(
                        "app '{app}' matches {} windows: {}; nothing was run, call again with window set to one of these ids",
                        rows.len(),
                        candidates.join(", ")
                    ),
                ))
            }
        }
    }

    /// Renders the window's accessibility tree, one node per line.
    pub fn observe(
        &self,
        window: &str,
        max_depth: Option<usize>,
        diff: bool,
    ) -> Result<String, ToolError> {
        let (wid, win) = self.resolve_window(window)?;
        drop(self.take_tracked(wid));
        let position = if max_depth.is_none() {
            self.backend.follow(&win.element)
        } else {
            None
        };
        let collected = self.collect_tree(
            &win.element,
            max_depth.unwrap_or(usize::MAX),
            self.cfg.max_nodes,
            ReadOpts {
                value: ValueRead::IfLikely,
                actions: true,
                checked: true,
            },
            &|| false,
        )?;
        let tree = &collected.tree;
        let ref_ids: Vec<u32> = {
            let mut refs = self.refs.lock().unwrap();
            tree.nodes
                .iter()
                .map(|n| refs.intern(&n.element, &n.info.role, n.info.name.as_deref(), wid))
                .collect()
        };
        let rendered = render(tree, &ref_ids);
        let lines: Vec<(u32, String)> = rendered
            .iter()
            .filter_map(|l| l.ref_id.map(|r| (r, l.text.clone())))
            .collect();
        let previous = self.observed.lock().unwrap().insert(
            wid,
            Observed {
                lines: lines.clone(),
                truncated: tree.truncated,
            },
        );

        let header = format!(
            "window w{wid} {:?} · app {} ({}) · pid {} · {} nodes",
            win.title,
            win.app.name,
            win.app.app_id(),
            win.app.pid,
            tree.nodes.len()
        );
        let truncated = tree.truncated;
        if let Some(position) = position.filter(|_| tree.nodes.len() < self.cfg.snapshot_max_nodes)
        {
            if let Ok(tracked) = Tracked::new(&self.backend, collected, position) {
                self.put_tracked(wid, tracked);
            }
        }
        let mut out = String::new();
        if diff {
            match previous {
                Some(prev) => {
                    out.push_str(&render_diff(wid, &win.title, &prev, &lines, truncated));
                    return Ok(out);
                }
                None => {
                    out.push_str(&header);
                    out.push_str(" · no previous observation, full tree\n");
                }
            }
        } else {
            out.push_str(&header);
            out.push('\n');
        }
        for l in &rendered {
            for _ in 0..l.depth {
                out.push_str("  ");
            }
            out.push_str(&l.text);
            out.push('\n');
        }
        if truncated {
            out.push_str(&format!(
                "… truncated at {} nodes or {} s; pass a smaller maxDepth to see a shallower level completely\n",
                self.cfg.max_nodes,
                self.cfg.walk_budget.as_secs()
            ));
        }
        Ok(out)
    }

    pub fn screenshot(&self, window: &str) -> Result<Screenshot, ToolError> {
        let (_, win) = self.resolve_window(window)?;
        self.backend.screenshot(&win).map_err(Into::into)
    }
}

fn render_diff(
    wid: u32,
    title: &str,
    prev: &Observed,
    cur: &[(u32, String)],
    cur_truncated: bool,
) -> String {
    let old: HashMap<u32, &str> = prev.lines.iter().map(|(r, t)| (*r, t.as_str())).collect();
    let new: HashMap<u32, &str> = cur.iter().map(|(r, t)| (*r, t.as_str())).collect();
    let strip = |t: &str| t.strip_prefix("- ").unwrap_or(t).to_string();
    let mut added = Vec::new();
    let mut changed = Vec::new();
    for (r, t) in cur {
        match old.get(r) {
            None => added.push(format!("+ {}", strip(t))),
            Some(o) if *o != t.as_str() => changed.push(format!("~ {}", strip(t))),
            Some(_) => {}
        }
    }
    let removed: Vec<String> = prev
        .lines
        .iter()
        .filter(|(r, _)| !new.contains_key(r))
        .map(|(_, t)| format!("- {}", strip(t)))
        .collect();
    let mut out = format!(
        "window w{wid} {:?} · diff against the previous observation (+{} -{} ~{}, {} nodes now)\n",
        title,
        added.len(),
        removed.len(),
        changed.len(),
        cur.len()
    );
    if added.is_empty() && removed.is_empty() && changed.is_empty() {
        out.push_str("no changes\n");
    }
    for l in added.iter().chain(changed.iter()).chain(removed.iter()) {
        out.push_str(l);
        out.push('\n');
    }
    if prev.truncated || cur_truncated {
        out.push_str("note: a tree was cut by the node limit, so added/removed lines may only reflect that cut\n");
    }
    out
}

#[cfg(test)]
mod tests;
