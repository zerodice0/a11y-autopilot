//! Finding windows and elements.

use regex::Regex;
use serde_json::{json, Value};

use super::capture::FramePoint;
use super::refs::{format_ref, format_window_id};
use super::tree::{node_line, NO_ACCESSIBLE_CONTENT, OBSERVE_READ};
use super::{rect_json, Engine, ToolError, WindowsReport, MAX_WARNINGS};
use crate::backend::{
    AppInfo, Backend, Check, ErrorKind, NodeInfo, ReadOpts, ValueRead, WindowInfo,
};
use crate::safety;

const FIND_MAX_NODES: usize = 5000;

/// Selects windows by app and title. Both `None` selects every window.
#[derive(Clone, Debug, Default)]
pub struct WindowFilter {
    /// Same matching as the `app` argument of `desktop_windows`.
    pub app: Option<String>,
    /// Case-insensitive part of the title.
    pub title: Option<String>,
    pub title_pattern: Option<Regex>,
}

impl WindowFilter {
    pub(crate) fn parse_title_pattern(
        title: Option<&str>,
        pattern: Option<&str>,
    ) -> Result<Option<Regex>, String> {
        if title.is_some() && pattern.is_some() {
            return Err("title and titlePattern cannot be combined".into());
        }
        pattern
            .map(|p| Regex::new(p).map_err(|e| format!("invalid regular expression: {e}")))
            .transpose()
    }

    fn matches_title(&self, title: &str) -> bool {
        self.title
            .as_deref()
            .is_none_or(|part| title.to_lowercase().contains(&part.to_lowercase()))
            && self.title_pattern.as_ref().is_none_or(|p| p.is_match(title))
    }
}

pub(crate) enum ElementSearch<'a> {
    At(FramePoint),
    Focused,
    Query {
        role: Option<&'a str>,
        name: Option<&'a str>,
        value: Option<&'a str>,
        limit: usize,
    },
}

/// Windows with the ids they are registered under.
pub(crate) type FoundWindows<E> = Vec<(u32, WindowInfo<E>)>;

impl<B: Backend> Engine<B> {
    /// The windows that match now, registered under their ids. An empty list is
    /// not an error; an app the safety policy forbids is.
    pub(crate) fn find_windows(
        &self,
        filter: &WindowFilter,
    ) -> Result<FoundWindows<B::Element>, ToolError> {
        self.scan_windows(filter, None)
    }

    pub(crate) fn windows_filtered(
        &self,
        filter: &WindowFilter,
    ) -> Result<WindowsReport, ToolError> {
        let mut report = WindowsReport::default();
        let windows = self.scan_windows(filter, Some(&mut report))?;
        report.windows = self.window_rows(&windows);
        if report.warnings.len() > MAX_WARNINGS {
            let more = report.warnings.len() - MAX_WARNINGS;
            report.warnings.truncate(MAX_WARNINGS);
            report
                .warnings
                .push(format!("… and {more} more apps could not be read"));
        }
        Ok(report)
    }

    pub(crate) fn scan_windows(
        &self,
        filter: &WindowFilter,
        report: Option<&mut WindowsReport>,
    ) -> Result<FoundWindows<B::Element>, ToolError> {
        // A named app is usually among those that cost little to list. Only an
        // exact name counts there: a partial one could mean an app that is not.
        // One without windows there may have some in the complete list.
        if let Some(query) = &filter.app {
            if let Some(Ok(mut apps)) = self.backend.quick_apps(query.trim()) {
                apps.retain(|app| app.matches_exact(query.trim()));
                let pids: Vec<_> = apps.iter().map(|app| app.pid).collect();
                let any_title = WindowFilter {
                    app: filter.app.clone(),
                    ..WindowFilter::default()
                };
                let mut quick = WindowsReport::default();
                let mut found = self.scan_apps(apps, &any_title, Some(&mut quick))?;
                if !pids.is_empty()
                    && pids
                        .iter()
                        .all(|pid| found.iter().any(|(_, window)| window.app.pid == *pid))
                {
                    found.retain(|(_, window)| filter.matches_title(&window.title));
                    if let Some(report) = report {
                        *report = quick;
                    }
                    return Ok(found);
                }
            }
        }
        self.scan_apps(self.backend.apps()?, filter, report)
    }

    fn scan_apps(
        &self,
        apps: Vec<AppInfo>,
        filter: &WindowFilter,
        mut report: Option<&mut WindowsReport>,
    ) -> Result<FoundWindows<B::Element>, ToolError> {
        let query = filter
            .app
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let has_exact = query.is_some_and(|q| apps.iter().any(|a| a.matches_exact(q)));
        let matches_app = |app: &AppInfo| {
            query.is_none_or(|q| {
                if has_exact {
                    app.matches_exact(q)
                } else {
                    app.matches_partial(q)
                }
            })
        };
        if let Some(q) = query {
            if let Some(reason) = apps
                .iter()
                .filter(|app| matches_app(app))
                .find_map(safety::forbidden_reason)
            {
                return Err(ToolError::new("forbidden_app", format!("{q:?}: {reason}")));
            }
        }
        let mut windows = Vec::new();
        let (hidden, apps): (Vec<_>, Vec<_>) = apps
            .into_iter()
            .filter(matches_app)
            .partition(|app| safety::forbidden_reason(app).is_some());
        if let Some(report) = report.as_deref_mut() {
            report.hidden_apps += hidden.len();
        }
        if query.is_some() {
            for app in &apps {
                self.backend.prepare_app(app);
            }
        }
        for (app, listed) in apps.iter().zip(self.backend.windows_many(&apps)) {
            match listed {
                Ok(list) => {
                    let mut registry = self.windows.lock().unwrap();
                    for window in list {
                        if safety::forbidden_reason(&window.app).is_none()
                            && filter.matches_title(&window.title)
                        {
                            let id = registry.upsert(window.clone());
                            windows.push((id, window));
                        }
                    }
                }
                Err(e) if e.kind == ErrorKind::Permission => return Err(e.into()),
                Err(e) => {
                    if let Some(report) = report.as_deref_mut() {
                        report.warnings.push(format!("{}: {}", app.name, e.message));
                    }
                }
            }
        }
        Ok(windows)
    }

    pub(crate) fn find_on_screen(
        &self,
        at: Option<(&str, FramePoint)>,
        should_stop: &dyn Fn() -> bool,
    ) -> Result<Value, ToolError> {
        self.settle_read(should_stop);
        let hit = if let Some((display, point)) = at {
            let (x, y) = self.resolve_display_point(display, point)?;
            self.backend.screen_element_at(x, y)?
        } else if let Some(window) = self.backend.keyboard_window()? {
            if let Some(reason) = safety::forbidden_reason(&window.app) {
                return Err(ToolError::new("forbidden_app", reason));
            }
            self.backend.prepare_app(&window.app);
            self.backend.focused_element(&window)?.map(|el| (window, el))
        } else {
            None
        };
        let Some((window, element)) = hit else {
            return Ok(json!({ "window": null, "element": null }));
        };
        if let Some(reason) = safety::forbidden_reason(&window.app) {
            return Err(ToolError::new("forbidden_app", reason));
        }
        let id = self.windows.lock().unwrap().upsert(window.clone());
        let info = self.read_node(&element, OBSERVE_READ)?;
        let reference = self.refs.lock().unwrap().intern(
            &element, &info.role, info.name.as_deref(), id,
        );
        let state = self.backend.window_states(&[&window]).into_iter().next().unwrap_or_default();
        Ok(json!({
            "window": super::WindowRow::from_info(id, &window, state).to_json(),
            "element": node_line(&info, reference),
            "ref": format_ref(reference),
        }))
    }

    pub(crate) fn find_elements(
        &self,
        wid: u32,
        window: &WindowInfo<B::Element>,
        search: ElementSearch<'_>,
        should_stop: &dyn Fn() -> bool,
    ) -> Result<String, ToolError> {
        self.settle_read(should_stop);
        self.backend.prepare_app(&window.app);
        if let ElementSearch::Query {
            role,
            name,
            value,
            limit,
        } = search
        {
            let role = role.map(str::to_lowercase);
            let name = name.map(str::to_lowercase);
            let value = value.map(str::to_lowercase);
            let read = ReadOpts {
                value: if value.is_some() {
                    ValueRead::Always
                } else {
                    OBSERVE_READ.value
                },
                ..OBSERVE_READ
            };
            // In a live walk, actions and values can cost separate IPC calls.
            // A bulk read can already supply them without those calls.
            let mut defer = value.is_none() && (role.is_some() || name.is_some());
            let cancelled = || ToolError::new("cancelled", "the element search was cancelled");
            let (collected, matches, more) = 'search: loop {
                let (mut collected, lazy) = self.collect_tree_with_fallback(
                    &window.element,
                    usize::MAX,
                    FIND_MAX_NODES,
                    read,
                    defer.then_some(ReadOpts::IDENTITY),
                    should_stop,
                )?;
                if collected.tree.stopped {
                    return Err(cancelled());
                }
                let mut stack = vec![0];
                let mut matches = Vec::new();
                let mut more = false;
                while let Some(i) = stack.pop() {
                    let node = &mut collected.tree.nodes[i];
                    if contains(Some(&node.info.role), role.as_deref())
                        && contains(node.info.name.as_deref(), name.as_deref())
                        && contains(node.info.value.as_deref(), value.as_deref())
                    {
                        if matches.len() == limit {
                            more = true;
                            break;
                        }
                        if lazy {
                            if should_stop() {
                                return Err(cancelled());
                            }
                            match self.read_node(&node.element, read) {
                                Ok(info)
                                    if info.role == node.info.role
                                        && info.name == node.info.name =>
                                {
                                    node.info = info;
                                }
                                // Do not render a candidate that changed since the walk.
                                _ => {
                                    defer = false;
                                    continue 'search;
                                }
                            }
                        }
                        matches.push(i);
                    }
                    stack.extend(node.children.iter().rev().copied());
                }
                break (collected, matches, more);
            };
            let tree = &collected.tree;
            let mut lines = String::new();
            let mut refs = self.refs.lock().unwrap();
            for i in matches {
                let node = &tree.nodes[i];
                let info = &node.info;
                let id = refs.intern(&node.element, &info.role, info.name.as_deref(), wid);
                lines.push_str(&node_line(info, id));
                lines.push('\n');
            }
            if more {
                lines.push_str(&format!("… more matches; showing the first {limit}\n"));
            }
            if lines.is_empty() {
                lines.push_str("no matching elements\n");
                if collected.no_accessible_content() {
                    lines.push_str(NO_ACCESSIBLE_CONTENT);
                    lines.push('\n');
                }
            }
            if tree.truncated || !collected.reliable {
                lines.push_str(&format!("… partial search: the walk was cut or elements could not be read ({} nodes read, limit {FIND_MAX_NODES})\n", tree.nodes.len()));
            }
            return Ok(lines);
        }
        let (element, absent) = match search {
            ElementSearch::At(p) => {
                let (x, y) = self.resolve_window_point(wid, window, p)?;
                (
                    self.backend.element_at(window, x, y)?,
                    "no accessible element at that point",
                )
            }
            ElementSearch::Focused => (
                self.backend.focused_element(window)?,
                "no focused element in this window",
            ),
            ElementSearch::Query { .. } => unreachable!(),
        };
        let Some(element) = element else {
            return Ok(absent.to_owned());
        };
        let info = self.read_node(&element, OBSERVE_READ)?;
        let id = self
            .refs
            .lock()
            .unwrap()
            .intern(&element, &info.role, info.name.as_deref(), wid);
        Ok(node_line(&info, id))
    }

    pub(crate) fn inspect(&self, reference: &str, full_text: bool) -> Result<Value, ToolError> {
        let (id, entry) = self.ref_entry(reference)?;
        let window_id = format_window_id(entry.window);
        let (wid, window) = self.resolve_window(&window_id)?;
        self.backend.prepare_app(&window.app);
        let mut info = self.read_ref(
            &entry,
            ReadOpts {
                value: if full_text {
                    ValueRead::Skip
                } else {
                    ValueRead::Always
                },
                ..OBSERVE_READ
            },
        )?;
        if full_text && info.secure {
            return Err(ToolError::new(
                "secure_field",
                "a password field's text is never returned",
            ));
        }
        let text = if full_text {
            Some(self.backend.full_text(&entry.element)?)
        } else {
            info.value.take()
        };
        let frame = self.backend.frame(&window, &entry.element)?;
        let attributes: serde_json::Map<String, Value> = self
            .backend
            .attributes(&entry.element)?
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        let children = self.backend.children(&entry.element, 0)?.total;
        let mut result = json!({
            "ref": format_ref(id), "window": window_id, "role": info.role,
            "name": info.name.as_deref().unwrap_or_default(), "states": state_names(&info),
            "actions": info.actions, "attributes": attributes, "children": children,
        });
        if let Some(text) = text {
            result["value"] = json!(text);
        }
        if let Some(rect) = frame {
            result["frame"] = rect_json(rect);
        }
        if entry.element != window.element {
            if let Some(parent) = self.backend.parent(&entry.element)? {
                let p = self.read_node(&parent, ReadOpts::IDENTITY)?;
                let id = self
                    .refs
                    .lock()
                    .unwrap()
                    .intern(&parent, &p.role, p.name.as_deref(), wid);
                result["parent"] = json!({
                    "ref": format_ref(id), "role": p.role, "name": p.name.unwrap_or_default(),
                });
            }
        }
        Ok(result)
    }
}

fn contains(text: Option<&str>, query: Option<&str>) -> bool {
    query.is_none_or(|q| text.is_some_and(|s| s.to_lowercase().contains(q)))
}

fn state_names(info: &NodeInfo) -> Vec<&'static str> {
    let states = &info.states;
    let mut names = Vec::new();
    match states.checked {
        Some(Check::On) => names.push("checked"),
        Some(Check::Off) => names.push("unchecked"),
        Some(Check::Mixed) => names.push("mixed"),
        None => {}
    }
    if states.selected {
        names.push("selected");
    }
    if states.disabled {
        names.push("disabled");
    }
    if states.focused {
        names.push("focused");
    }
    if info.secure {
        names.push("secure");
    }
    names
}
