//! Platform independent engine: window registry, observation, plan execution.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::backend::{
    Backend, BackendError, BackendResult, ErrorKind, NodeInfo, ReadOpts, Rect, WindowInfo,
    WindowState,
};
use crate::lock::InputLock;
use crate::safety;

pub(crate) mod capture;
pub(crate) mod find;
pub(crate) mod frames;
pub(crate) mod handles;
pub(crate) mod held;
pub(crate) mod menu;
pub mod plan;
pub(crate) mod record;

pub(crate) mod refs;
mod run;
mod settle;
mod tracked;
mod tree;

pub use run::{Failure, RunReport, StopReason, Stopped};
pub(crate) use run::GestureScreenshot;

pub use find::WindowFilter;
use frames::FrameTable;
use refs::{format_ref, format_window_id, parse_ref, RefEntry, RefTable};
use tracked::Tracked;
use tree::{redacted, render};

/// Most per-app problems listed in a `desktop_windows` result.
const MAX_WARNINGS: usize = 5;
/// Windows named in the error about an app that has none.
const MAX_OPEN_WINDOWS: usize = 12;

/// Screenshots are scaled down to this size unless the caller asks for more:
/// larger images are scaled by some clients, and then a pixel the model names is
/// not the pixel of this image.
pub const DEFAULT_IMAGE_SIZE: (u32, u32) = (1280, 896);

/// A screenshot ready to be sent, registered as frame `frame`.
#[derive(Clone, Debug)]
pub struct Screenshot {
    pub png: Vec<u8>,
    pub frame: String,
    pub width: u32,
    pub height: u32,
    pub target: String,
    pub note: Option<String>,
}

/// An error returned to the caller as a failed tool result.
#[derive(Debug, Clone)]
pub struct ToolError {
    pub code: &'static str,
    pub message: String,
    reason: Option<&'static str>,
    warnings: Vec<String>,
}

impl ToolError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            reason: None,
            warnings: Vec::new(),
        }
    }

    pub(crate) fn with_reason(mut self, reason: &'static str) -> Self {
        self.reason = Some(reason);
        self
    }

    pub(crate) fn with_warnings(mut self, warnings: Vec<String>) -> Self {
        self.warnings.extend(warnings);
        self
    }

    pub fn to_json(&self) -> Value {
        let mut value = json!({ "error": self.code, "message": self.message });
        if let Some(reason) = self.reason {
            value["reason"] = json!(reason);
        }
        if !self.warnings.is_empty() {
            value["warnings"] = json!(self.warnings);
        }
        value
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
    /// Directory of the plans that `desktop_run` saves.
    pub plans_dir: std::path::PathBuf,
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
            plans_dir: crate::plans::default_dir(),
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
    pub state: WindowState,
}

pub(crate) fn rect_json(r: Rect) -> Value {
    json!({ "x": r.x, "y": r.y, "width": r.width, "height": r.height })
}

impl WindowRow {
    pub(crate) fn from_info<E>(id: u32, win: &WindowInfo<E>, state: WindowState) -> Self {
        Self {
            id: format_window_id(id),
            app: win.app.name.clone(),
            app_id: win.app.app_id().to_string(),
            title: win.title.clone(),
            pid: win.app.pid,
            state,
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        let mut row = json!({
            "id": self.id, "app": self.app, "appId": self.app_id,
            "title": self.title, "pid": self.pid,
        });
        if handles::is_private() {
            row["private"] = json!(true);
        }
        if let Some(frame) = self.state.frame {
            row["x"] = json!(frame.x);
            row["y"] = json!(frame.y);
            row["width"] = json!(frame.width);
            row["height"] = json!(frame.height);
        }
        if self.state.focused {
            row["focused"] = json!(true);
        }
        if self.state.minimized {
            row["minimized"] = json!(true);
        }
        row
    }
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
        let windows: Vec<_> = self.windows.iter().map(WindowRow::to_json).collect();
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

#[derive(Default)]
pub(crate) struct ObserveOptions<'a> {
    pub subtree: Option<&'a str>,
    pub max_depth: Option<usize>,
    pub max_nodes: Option<usize>,
    pub diff: bool,
}

/// Lines of the most recent observation of a window, for `diff`.
struct Observed {
    lines: Vec<(u32, String)>,
    truncated: bool,
}

pub struct Engine<B: Backend> {
    pub(crate) backend: Arc<B>,
    pub(crate) overlay: Arc<crate::overlay::Overlay<B>>,
    pub(crate) cfg: EngineConfig,
    pub(crate) policy: crate::policy::Policy,
    pub(crate) refs: Mutex<RefTable<B::Element>>,
    windows: Mutex<WindowRegistry<B::Element>>,
    observed: Mutex<HashMap<u32, Observed>>,
    tracked: Mutex<HashMap<u32, Tracked<B::Element>>>,
    pub(crate) frames: Mutex<FrameTable>,
    pending_read: Mutex<Option<settle::Pending<B::Element>>>,
    pub(crate) lock: InputLock,
    pub(crate) held: held::Held<B>,
}

fn parse_window_id(s: &str) -> Option<u32> {
    handles::parse(s, 'w')
}

impl<B: Backend> Engine<B> {
    pub fn new(backend: B, cfg: EngineConfig) -> Self {
        let lock = InputLock::new(cfg.lock_path.clone());
        let backend = Arc::new(backend);
        let overlay = Arc::new(crate::overlay::Overlay::new(backend.clone()));
        Self {
            backend,
            overlay,
            cfg,
            policy: crate::policy::Policy::server(),
            refs: Mutex::new(RefTable::new()),
            windows: Mutex::new(WindowRegistry::new()),
            observed: Mutex::new(HashMap::new()),
            tracked: Mutex::new(HashMap::new()),
            frames: Mutex::new(FrameTable::default()),
            pending_read: Mutex::new(None),
            lock,
            held: held::Held::default(),
        }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub(crate) fn takeover_policy(&self) -> crate::policy::Takeover {
        self.policy.takeover
    }

    /// Reads an element and drops the value of secure fields even if a backend
    /// returned one: password-style values never leave the engine.
    pub(crate) fn read_node(&self, el: &B::Element, opts: ReadOpts) -> BackendResult<NodeInfo> {
        self.backend.read(el, opts).map(redacted)
    }

    /// Lists windows (optionally of one app) and registers their ids.
    pub fn windows(&self, app: Option<&str>) -> Result<WindowsReport, ToolError> {
        self.windows_filtered(&WindowFilter {
            app: app.map(str::to_owned),
            ..WindowFilter::default()
        })
    }

    pub(crate) fn window_rows(&self, windows: &[(u32, WindowInfo<B::Element>)]) -> Vec<WindowRow> {
        let infos: Vec<_> = windows.iter().map(|(_, w)| w).collect();
        let states = self.backend.window_states(&infos);
        windows
            .iter()
            .zip(states)
            .map(|((id, win), state)| WindowRow::from_info(*id, win, state))
            .collect()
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
                    "'{id}' is not a window id for this desktop; use an id returned by desktop_windows"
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
                    format!(
                        "window {} is unknown; call desktop_windows first",
                        format_window_id(n)
                    ),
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
                format!(
                    "window {} no longer exists; call desktop_windows again",
                    format_window_id(n)
                ),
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
        let filter = WindowFilter {
            app: Some(app.to_owned()),
            ..WindowFilter::default()
        };
        let mut report = WindowsReport::default();
        match self.scan_windows(&filter, Some(&mut report))?.as_slice() {
            [(id, _)] => self.resolve_window(&format_window_id(*id)),
            [] => {
                let mut message = format!("no window found for app '{app}'");
                report.warnings.truncate(MAX_WARNINGS);
                if !report.warnings.is_empty() {
                    message.push_str(&format!(" ({})", report.warnings.join("; ")));
                }
                let open = self.scan_windows(&WindowFilter::default(), None)?;
                if !open.is_empty() {
                    let rows: Vec<String> = open
                        .iter()
                        .take(MAX_OPEN_WINDOWS)
                        .map(|(id, w)| format!("{} {:?} ({})", format_window_id(*id), w.title, w.app.name))
                        .collect();
                    message.push_str(&format!("; app is an app name, not a window title. Open windows: {}", rows.join(", ")));
                    if open.len() > rows.len() {
                        message.push_str(&format!(" and {} more", open.len() - rows.len()));
                    }
                }
                Err(ToolError::new("no_window", message))
            }
            rows => {
                let candidates: Vec<String> = rows
                    .iter()
                    .map(|(id, w)| {
                        format!("{} {:?} ({})", format_window_id(*id), w.title, w.app.name)
                    })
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

    /// How many elements of the window share each role and name.
    pub(crate) fn name_counts(&self, window: u32) -> Result<HashMap<(String, String), u32>, ToolError> {
        let (_, win) = self.resolve_window(&format_window_id(window))?;
        let read = self.collect_tree(
            &win.element, usize::MAX, self.cfg.max_nodes, ReadOpts::IDENTITY, &|| false,
        )?;
        let mut counts = HashMap::new();
        for node in read.tree.nodes {
            if let Some(name) = node.info.name {
                *counts.entry((node.info.role, name)).or_insert(0) += 1;
            }
        }
        Ok(counts)
    }

    pub(crate) fn ref_entry(
        &self,
        reference: &str,
    ) -> Result<(u32, RefEntry<B::Element>), ToolError> {
        let id = parse_ref(reference).ok_or_else(|| {
            ToolError::new("invalid_ref", format!("{reference:?} is not an element ref for this desktop; use a ref from desktop_observe or desktop_find"))
        })?;
        self.refs
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .map(|entry| (id, entry))
            .ok_or_else(|| {
                ToolError::new(
                    "unknown_ref",
                    format!(
                        "{} is unknown; observe or find the element again",
                        format_ref(id)
                    ),
                )
            })
    }

    pub(crate) fn read_ref(
        &self,
        entry: &RefEntry<B::Element>,
        opts: ReadOpts,
    ) -> Result<NodeInfo, ToolError> {
        match self.read_node(&entry.element, opts) {
            Ok(info) if info.role == entry.role && info.name == entry.name => Ok(info),
            Ok(_) | Err(BackendError { kind: ErrorKind::Stale, .. }) => Err(ToolError::new(
                "stale_ref", "the element no longer has the role and name recorded in this ref; observe or find the element again",
            )),
            Err(e) => Err(e.into()),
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
        self.observe_window(
            wid,
            &win,
            &ObserveOptions {
                max_depth,
                diff,
                ..ObserveOptions::default()
            },
            &|| false,
        )
    }

    pub(crate) fn observe_window(
        &self,
        wid: u32,
        win: &WindowInfo<B::Element>,
        opts: &ObserveOptions<'_>,
        should_stop: &dyn Fn() -> bool,
    ) -> Result<String, ToolError> {
        self.settle_read(should_stop);
        self.backend.prepare_app(&win.app);
        let root = opts
            .subtree
            .map(|reference| {
                let (_, entry) = self.ref_entry(reference)?;
                if entry.window != wid {
                    return Err(ToolError::new(
                        "wrong_window",
                        format!(
                            "{reference} belongs to window {}",
                            format_window_id(entry.window)
                        ),
                    ));
                }
                self.read_ref(&entry, ReadOpts::IDENTITY)?;
                Ok(entry.element)
            })
            .transpose()?;
        let max_nodes = opts.max_nodes.unwrap_or(self.cfg.max_nodes);
        let position = if root.is_none() {
            drop(self.take_tracked(wid));
            if opts.max_depth.is_none() {
                self.backend.follow(&win.element)
            } else {
                None
            }
        } else {
            None
        };
        let collected = self.collect_tree(
            root.as_ref().unwrap_or(&win.element),
            opts.max_depth.unwrap_or(usize::MAX),
            max_nodes,
            tree::OBSERVE_READ,
            should_stop,
        )?;
        if collected.tree.stopped {
            return Err(ToolError::new("cancelled", "the observation was cancelled"));
        }
        let tree = &collected.tree;
        let ref_ids: Vec<u32> = {
            let mut refs = self.refs.lock().unwrap();
            tree.nodes
                .iter()
                .map(|n| refs.intern(&n.element, &n.info.role, n.info.name.as_deref(), wid))
                .collect()
        };
        if cfg!(target_os = "macos")
            && root.is_none()
            && opts.max_depth.is_none()
            && collected.reliable
            && !tree.truncated
            && tree.nodes.iter().all(|node| node.hidden_children == 0)
        {
            let mut counts = HashMap::new();
            for n in &tree.nodes {
                if let Some(name) = n.info.name.as_deref() {
                    *counts.entry((n.info.role.as_str(), name)).or_insert(0u32) += 1;
                }
            }
            let mut refs = self.refs.lock().unwrap();
            for (n, id) in tree.nodes.iter().zip(&ref_ids) {
                let unique = n
                    .info
                    .name
                    .as_deref()
                    .is_some_and(|name| counts.get(&(n.info.role.as_str(), name)) == Some(&1));
                refs.mark_unique(*id, unique);
            }
            let mut unique_rows = HashMap::new();
            for (indexes, signature) in refs::row_signatures(tree) {
                unique_rows
                    .entry(signature)
                    .and_modify(|existing| *existing = None)
                    .or_insert(Some(indexes));
            }
            for (signature, indexes) in unique_rows {
                if let Some(indexes) = indexes {
                    for (offset, index) in indexes.into_iter().enumerate() {
                        refs.mark_row(
                            ref_ids[index],
                            refs::RowRef {
                                signature: signature.clone(),
                                offset,
                            },
                        );
                    }
                }
            }
        }
        let rendered = render(tree, &ref_ids);
        let diff = if root.is_none() {
            let next = Observed {
                lines: rendered
                    .iter()
                    .filter_map(|l| l.ref_id.map(|r| (r, l.text.clone())))
                    .collect(),
                truncated: tree.truncated,
            };
            let mut observed = self.observed.lock().unwrap();
            let diff = opts
                .diff
                .then(|| {
                    observed
                        .get(&wid)
                        .map(|prev| render_diff(wid, &win.title, prev, &next.lines, next.truncated))
                })
                .flatten();
            observed.insert(wid, next);
            diff
        } else {
            None
        };

        let minimized = self.backend.window_minimized(win);
        let status = if minimized { " (minimized)" } else { "" };
        let header = format!(
            "window {} {:?}{status} · app {} ({}) · pid {} · {} nodes",
            format_window_id(wid),
            win.title,
            win.app.name,
            win.app.app_id(),
            win.app.pid,
            tree.nodes.len()
        );
        let truncated = tree.truncated;
        let no_accessible_content = root.is_none() && collected.no_accessible_content();
        if let Some(position) = position.filter(|_| tree.nodes.len() < self.cfg.snapshot_max_nodes)
        {
            if let Ok(tracked) = Tracked::new(self.backend(), collected, position) {
                self.put_tracked(wid, tracked);
            }
        }
        let mut out = String::new();
        if let Some(mut diff) = diff {
            if no_accessible_content {
                diff.push_str(tree::NO_ACCESSIBLE_CONTENT);
                diff.push('\n');
            }
            return Ok(diff);
        }
        out.push_str(&header);
        if let Some(reference) = opts.subtree {
            out.push_str(&format!(" · subtree {reference}"));
        } else if opts.diff {
            out.push_str(" · no previous observation, full tree");
        }
        out.push('\n');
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
                max_nodes,
                self.cfg.walk_budget.min(B::WALK_BUDGET).as_secs()
            ));
        } else if no_accessible_content {
            out.push_str(tree::NO_ACCESSIBLE_CONTENT);
            out.push('\n');
        }
        Ok(out)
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
        "window {} {:?} · diff against the previous observation (+{} -{} ~{}, {} nodes now)\n",
        format_window_id(wid),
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
