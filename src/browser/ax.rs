//! Accessibility trees of web pages as the extension reports them, and their
//! text rendering.
//!
//! The extension sends the non-ignored nodes of Chrome's accessibility tree as a
//! flat list in document order. This module turns that list into the one line
//! per node text of `browser_observe`, hands out `bN` references, and offers the
//! small queries `browser_run` needs (find by role and name, read the text of a
//! node). Passwords never pass through here: a node the extension marks as
//! secure loses its value on arrival, even if it came with one.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

/// Longest name printed on a line, in characters.
const NAME_CLIP: usize = 120;
/// Longest value printed on a line, in characters.
const VALUE_CLIP: usize = 200;
/// Table size at which the oldest generation of references is dropped.
const MAX_REFS: usize = 200_000;
/// Most children of one node a listing may show, tried from the widest. A page
/// that does not fit is listed with the first of these that makes it fit.
const FAN_OUTS: [usize; 8] = [usize::MAX, 200, 100, 50, 25, 12, 6, 3];

/// Roles that hold what belongs together: a match inside one is listed with all of it.
const UNIT_ROLES: [&str; 6] = ["row", "listitem", "treeitem", "article", "dialog", "alertdialog"];
/// A unit with more nodes than this is not listed whole for a match inside it.
const UNIT_MAX_NODES: usize = 60;
/// Siblings listed before and after a match that is in no unit. Pages build rows
/// out of plain elements too, and those leave no trace in the tree.
const SIBLINGS: (usize, usize) = (2, 5);

/// Role of a password field. Its value is never read and it is never written.
pub const SECURE_ROLE: &str = "securetextfield";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tri {
    Off,
    On,
    Mixed,
}

impl Tri {
    fn parse(v: &Value) -> Option<Self> {
        match v.as_str()? {
            "true" => Some(Tri::On),
            "false" => Some(Tri::Off),
            "mixed" => Some(Tri::Mixed),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct States {
    /// `None` when the element is not checkable.
    pub checked: Option<Tri>,
    /// `aria-pressed` of toggle buttons; `None` for ordinary buttons.
    pub pressed: Option<Tri>,
    pub selected: bool,
    /// `None` when the element cannot be expanded.
    pub expanded: Option<bool>,
    pub disabled: bool,
    pub focused: bool,
    pub readonly: bool,
    pub required: bool,
    pub invalid: bool,
    /// Heading level.
    pub level: Option<u32>,
}

/// One node of a page's accessibility tree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Node {
    /// Index of the parent in the snapshot; `None` for roots.
    pub parent: Option<usize>,
    /// Chrome's id of the DOM node behind it; what actions are addressed with.
    pub backend: Option<i64>,
    /// Lower-case role without separators, e.g. `button`, `statictext`.
    pub role: String,
    pub name: Option<String>,
    pub value: Option<String>,
    /// The visible text of the element, when the extension read it (`read` and
    /// `query` answers carry it; a snapshot does not).
    pub content: Option<String>,
    pub states: States,
    /// A password field.
    pub secure: bool,
}

/// Lower-cases `raw` and drops everything but letters and digits.
pub fn canonical_role(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Role a caller wrote in a query, folded to the vocabulary of the tree:
/// the web names (`textbox`, `radio`, `img`) plus the desktop spellings.
pub fn query_role(raw: &str) -> String {
    let role = canonical_role(raw);
    let folded = match role.as_str() {
        "textfield" | "textarea" | "input" => "textbox",
        "pushbutton" => "button",
        "radiobutton" => "radio",
        "image" => "img",
        "text" => "statictext",
        "window" | "webarea" | "page" | "document" => "rootwebarea",
        "password" | "passwordfield" => SECURE_ROLE,
        other => other,
    };
    folded.to_string()
}

/// Collapses runs of white space and trims the ends. Accessible names come
/// from the page's text, whose spacing the caller cannot be expected to copy.
pub fn normalize_space(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Roles whose own value is their text; the name is only a label.
fn carries_value(role: &str) -> bool {
    matches!(
        role,
        "textbox" | "searchbox" | "spinbutton" | "combobox" | "slider" | SECURE_ROLE
    )
}

/// Roles whose descendants only repeat the typed text.
fn hides_descendants(role: &str) -> bool {
    matches!(role, "textbox" | "searchbox" | "spinbutton" | SECURE_ROLE)
}

/// Structural wrappers that say nothing when they have no name of their own.
fn is_wrapper(node: &Node) -> bool {
    matches!(
        node.role.as_str(),
        "generic" | "none" | "presentation" | "labeltext" | "paragraph" | ""
    ) && node.name.as_deref().is_none_or(str::is_empty)
        && node.value.as_deref().is_none_or(str::is_empty)
        && !node.states.focused
}

impl Node {
    /// Reads a node from the extension's JSON. The password rule applies here:
    /// a secure node has the secure role and no value, whatever the message says.
    pub fn from_json(v: &Value) -> Option<Self> {
        let o = v.as_object()?;
        let flag = |key: &str| o.get(key).and_then(Value::as_bool).unwrap_or(false);
        let text = |key: &str| match o.get(key) {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Number(n)) => Some(n.to_string()),
            Some(Value::Bool(b)) => Some(b.to_string()),
            _ => None,
        };
        let secure = flag("secure");
        let role = if secure {
            SECURE_ROLE.to_string()
        } else {
            canonical_role(o.get("role").and_then(Value::as_str)?)
        };
        let states = States {
            checked: o.get("checked").and_then(Tri::parse),
            pressed: o.get("pressed").and_then(Tri::parse),
            selected: flag("selected"),
            expanded: o.get("expanded").and_then(Value::as_bool),
            disabled: flag("disabled"),
            focused: flag("focused"),
            readonly: flag("readonly"),
            required: flag("required"),
            invalid: flag("invalid"),
            level: o
                .get("level")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok()),
        };
        Some(Node {
            parent: o
                .get("parent")
                .and_then(Value::as_i64)
                .and_then(|p| usize::try_from(p).ok()),
            backend: o.get("backend").and_then(Value::as_i64),
            role,
            name: text("name").filter(|s| !s.is_empty()),
            value: if secure { None } else { text("value") },
            content: if secure {
                None
            } else {
                text("text").filter(|t| !t.is_empty())
            },
            states,
            secure,
        })
    }

    /// The text `equals`, `pattern` and `contains` look at: the value of a field;
    /// for anything else the text on the page inside it (a status message, a
    /// heading, a button) or, when that was not read, its name.
    pub fn text(&self) -> &str {
        let value = self.value.as_deref();
        if carries_value(&self.role) {
            value.unwrap_or("")
        } else {
            self.content
                .as_deref()
                .or(value)
                .or(self.name.as_deref())
                .unwrap_or("")
        }
    }

    /// `role "name"`, how a node is named in messages.
    pub fn describe(&self) -> String {
        describe_identity(&self.role, self.name.as_deref())
    }
}

pub fn describe_identity(role: &str, name: Option<&str>) -> String {
    match name {
        Some(n) => format!("{role} {n:?}"),
        None => role.to_string(),
    }
}

/// The states of a node in words, for the `actual` field of a failed expectation.
pub fn state_summary(s: &States) -> String {
    let mut parts: Vec<&str> = Vec::new();
    match s.checked {
        Some(Tri::On) => parts.push("checked"),
        Some(Tri::Off) => parts.push("unchecked"),
        Some(Tri::Mixed) => parts.push("mixed"),
        None => {}
    }
    match s.pressed {
        Some(Tri::On) => parts.push("pressed"),
        Some(Tri::Off) => parts.push("unpressed"),
        Some(Tri::Mixed) => parts.push("pressed mixed"),
        None => {}
    }
    if s.selected {
        parts.push("selected");
    }
    match s.expanded {
        Some(true) => parts.push("expanded"),
        Some(false) => parts.push("collapsed"),
        None => {}
    }
    parts.push(if s.disabled { "disabled" } else { "enabled" });
    if s.focused {
        parts.push("focused");
    }
    parts.join(", ")
}

/// A page's accessibility tree as read by the extension.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub url: String,
    pub title: String,
    /// The extension stopped reading before the end of the page.
    pub cut: bool,
    /// Document order; a parent comes before its children.
    pub nodes: Vec<Node>,
}

impl Snapshot {
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let nodes = v
            .get("nodes")
            .and_then(Value::as_array)
            .ok_or("the snapshot has no nodes array")?;
        let mut parsed: Vec<Node> = Vec::with_capacity(nodes.len());
        for (i, raw) in nodes.iter().enumerate() {
            let mut node =
                Node::from_json(raw).ok_or_else(|| format!("nodes[{i}] is not a node"))?;
            // A parent that does not come first would break the walks below.
            node.parent = node.parent.filter(|&p| p < i);
            parsed.push(node);
        }
        Ok(Snapshot {
            url: v
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            title: v
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            cut: v.get("truncated").and_then(Value::as_bool).unwrap_or(false),
            nodes: parsed,
        })
    }

    /// Indices of the nodes with this role and name. Names compare with their
    /// white space collapsed.
    pub fn find(&self, role: Option<&str>, name: Option<&str>) -> Vec<usize> {
        let role = role.map(query_role);
        let name = name.map(normalize_space);
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| {
                n.backend.is_some()
                    && role.as_deref().is_none_or(|r| n.role == r)
                    && name.as_deref().is_none_or(|want| {
                        n.name.as_deref().map(normalize_space).as_deref() == Some(want)
                    })
            })
            .map(|(i, _)| i)
            .collect()
    }
}

/// What the text view shows of a snapshot: the nodes that say something, in a
/// tree that skips structural wrappers and text that repeats a name.
#[derive(Debug)]
pub struct View {
    entries: Vec<Entry>,
}

#[derive(Debug)]
struct Entry {
    /// Index into the snapshot.
    node: usize,
    depth: usize,
    /// Indices into `View::entries`.
    children: Vec<usize>,
}

impl View {
    pub fn build(snapshot: &Snapshot) -> View {
        let nodes = &snapshot.nodes;
        let mut kids: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
        let mut roots = Vec::new();
        for (i, node) in nodes.iter().enumerate() {
            match node.parent {
                Some(p) => kids[p].push(i),
                None => roots.push(i),
            }
        }

        let mut entries: Vec<Entry> = Vec::new();
        // (snapshot index, parent entry, depth)
        let mut stack: Vec<(usize, Option<usize>, usize)> =
            roots.iter().rev().map(|&r| (r, None, 0)).collect();
        while let Some((i, parent_entry, depth)) = stack.pop() {
            let node = &nodes[i];
            if is_wrapper(node) {
                // Its children take its place.
                stack.extend(kids[i].iter().rev().map(|&c| (c, parent_entry, depth)));
                continue;
            }
            if repeats_parent_name(node, node.parent.map(|p| &nodes[p])) {
                continue;
            }
            let entry = entries.len();
            entries.push(Entry {
                node: i,
                depth,
                children: Vec::new(),
            });
            if let Some(p) = parent_entry {
                entries[p].children.push(entry);
            }
            if hides_descendants(&node.role) {
                continue;
            }
            stack.extend(kids[i].iter().rev().map(|&c| (c, Some(entry), depth + 1)));
        }
        View { entries }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Chooses what to print, in document order. A page that has more nodes than
    /// fit is not cut where the budget runs out: first every node is limited to
    /// fewer and fewer children, so that long lists give way and every part of the
    /// page stays in view. `max_depth` counts the page root as 0.
    fn select(&self, max_depth: usize, max_nodes: usize) -> Selection {
        for fan_out in FAN_OUTS {
            let selection = self.pick(max_depth, fan_out, usize::MAX);
            if selection.count <= max_nodes {
                return selection;
            }
        }
        // Even the narrowest listing is too long: take the beginning of the page.
        self.pick(max_depth, FAN_OUTS[FAN_OUTS.len() - 1], max_nodes)
    }

    /// Chooses the nodes whose name or value contains `text`, ignoring case and
    /// spacing, with what they belong to and the way down from the page root. The
    /// root itself does not count: its name is the title of the page.
    fn find_text(&self, snapshot: &Snapshot, text: &str, max_nodes: usize) -> Found {
        let fold = |s: &str| normalize_space(s).to_lowercase();
        let wanted = fold(text);
        let mut shown = vec![false; self.entries.len()];
        let (mut count, mut matches, mut unlisted) = (0, 0, 0);
        // The entries from the root down to the current one.
        let mut path: Vec<usize> = Vec::new();
        for (i, entry) in self.entries.iter().enumerate() {
            path.truncate(entry.depth);
            path.push(i);
            let node = &snapshot.nodes[entry.node];
            let hit = [&node.name, &node.value]
                .into_iter()
                .flatten()
                .any(|t| fold(t).contains(&wanted));
            if entry.depth == 0 || !hit {
                continue;
            }
            matches += 1;
            let unit = path
                .iter()
                .rev()
                .find(|&&e| UNIT_ROLES.contains(&snapshot.nodes[self.entries[e].node].role.as_str()))
                .map(|&e| self.subtree(e))
                .filter(|unit| unit.len() <= UNIT_MAX_NODES);
            let mut wanted_nodes: Vec<usize> = path.clone();
            match unit {
                Some(unit) => wanted_nodes.extend(unit),
                None => {
                    let own = self.subtree(i);
                    if own.len() <= UNIT_MAX_NODES {
                        wanted_nodes.extend(own);
                    }
                    let siblings = &self.entries[path[path.len() - 2]].children;
                    let at = siblings.partition_point(|&s| s < i);
                    let from = at.saturating_sub(SIBLINGS.0);
                    let to = (at + 1 + SIBLINGS.1).min(siblings.len());
                    wanted_nodes.extend(&siblings[from..to]);
                }
            }
            wanted_nodes.retain(|&e| !shown[e]);
            wanted_nodes.sort_unstable();
            wanted_nodes.dedup();
            // Once one match does not fit, later ones are only counted.
            if unlisted > 0 || count + wanted_nodes.len() > max_nodes {
                unlisted += usize::from(!shown[i]);
                continue;
            }
            count += wanted_nodes.len();
            for e in wanted_nodes {
                shown[e] = true;
            }
        }
        let selection = Selection {
            hidden: vec![0; shown.len()],
            shown,
            count,
            truncated: false,
            fan_out: None,
        };
        Found { selection, matches, unlisted }
    }

    /// An entry and everything below it. Entries are in document order.
    fn subtree(&self, i: usize) -> std::ops::Range<usize> {
        let depth = self.entries[i].depth;
        let below = self.entries[i + 1..].iter().take_while(|e| e.depth > depth).count();
        i..i + 1 + below
    }

    /// Walks the view in document order, listing at most `fan_out` children of
    /// each node and at most `cap` nodes in all.
    fn pick(&self, max_depth: usize, fan_out: usize, cap: usize) -> Selection {
        let mut shown = vec![false; self.entries.len()];
        let mut hidden = vec![0usize; self.entries.len()];
        let mut count = 0usize;
        let mut truncated = false;
        let mut stack: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.depth == 0)
            .map(|(i, _)| i)
            .rev()
            .collect();
        while let Some(i) = stack.pop() {
            if count >= cap {
                truncated = true;
                break;
            }
            shown[i] = true;
            count += 1;
            let entry = &self.entries[i];
            if entry.depth >= max_depth {
                hidden[i] = entry.children.len();
                continue;
            }
            let take = entry.children.len().min(fan_out);
            hidden[i] = entry.children.len() - take;
            stack.extend(entry.children[..take].iter().rev());
        }
        Selection {
            shown,
            hidden,
            count,
            truncated,
            fan_out: (fan_out != usize::MAX).then_some(fan_out),
        }
    }
}

/// What a search for a text lists.
struct Found {
    selection: Selection,
    /// Nodes that contain the text.
    matches: usize,
    /// Matches left out because the listing was full.
    unlisted: usize,
}

struct Selection {
    shown: Vec<bool>,
    /// Children of each entry that are not listed.
    hidden: Vec<usize>,
    /// Entries listed.
    count: usize,
    /// The node limit ended the listing before the end of the page.
    truncated: bool,
    /// Children listed per node, when long lists were shortened to fit.
    fan_out: Option<usize>,
}

/// Text of a name-giving child that only says what its parent's name says.
fn repeats_parent_name(node: &Node, parent: Option<&Node>) -> bool {
    if node.role != "statictext" {
        return false;
    }
    let (Some(text), Some(parent_name)) = (
        node.name.as_deref().map(normalize_space),
        parent.and_then(|p| p.name.as_deref()).map(normalize_space),
    ) else {
        return false;
    };
    !text.is_empty() && parent_name.contains(&text)
}

fn clip(s: &str, max: usize) -> (String, usize) {
    let total = s.chars().count();
    if total <= max {
        return (s.to_string(), 0);
    }
    (s.chars().take(max).collect(), total - max)
}

fn quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// `- role "name" [ref=bN]: "value" (flags)`; the reference is left out of a
/// node that has none.
pub fn node_line(node: &Node, ref_id: Option<u32>) -> String {
    let mut s = String::from("- ");
    s.push_str(if node.role.is_empty() {
        "unknown"
    } else {
        &node.role
    });
    if let Some(name) = &node.name {
        let (text, extra) = clip(name, NAME_CLIP);
        s.push(' ');
        s.push_str(&quote(&text));
        if extra > 0 {
            s.push_str(&format!("… (+{extra} chars)"));
        }
    }
    if let Some(id) = ref_id {
        s.push_str(&format!(" [ref={}]", format_ref(id)));
    }
    if let Some(value) = &node.value {
        let (text, extra) = clip(value, VALUE_CLIP);
        s.push_str(": ");
        s.push_str(&quote(&text));
        if extra > 0 {
            s.push_str(&format!("… (+{extra} chars)"));
        }
    }
    let st = &node.states;
    match st.checked {
        Some(Tri::On) => s.push_str(" (checked)"),
        Some(Tri::Mixed) => s.push_str(" (mixed)"),
        _ => {}
    }
    match st.pressed {
        Some(Tri::On) => s.push_str(" (pressed)"),
        Some(Tri::Mixed) => s.push_str(" (pressed mixed)"),
        _ => {}
    }
    if st.selected {
        s.push_str(" (selected)");
    }
    match st.expanded {
        Some(true) => s.push_str(" (expanded)"),
        Some(false) => s.push_str(" (collapsed)"),
        None => {}
    }
    if st.disabled {
        s.push_str(" (disabled)");
    }
    if st.focused {
        s.push_str(" (focused)");
    }
    if st.readonly {
        s.push_str(" (readonly)");
    }
    if st.required {
        s.push_str(" (required)");
    }
    if st.invalid {
        s.push_str(" (invalid)");
    }
    if let Some(level) = st.level {
        s.push_str(&format!(" (level {level})"));
    }
    s
}

/// One printed line of an observation.
pub struct RenderLine {
    /// Line text without indentation.
    pub text: String,
    pub depth: usize,
    /// `None` for note lines and for nodes without a DOM node behind them.
    pub ref_id: Option<u32>,
}

/// The text view of a snapshot.
pub struct Rendered {
    pub lines: Vec<RenderLine>,
    /// Nodes printed.
    pub shown: usize,
    /// Nodes the view has in all.
    pub total: usize,
    /// The node limit ended the listing before the end of the page.
    pub truncated: bool,
    /// Children listed per node, when long lists were shortened to fit the node limit.
    pub fan_out: Option<usize>,
}

/// Renders a snapshot, interning a reference for every printed node that has a
/// DOM node behind it.
pub fn render(
    snapshot: &Snapshot,
    tab: i64,
    refs: &mut RefTable,
    max_depth: Option<usize>,
    max_nodes: usize,
) -> Rendered {
    let view = View::build(snapshot);
    let selection = view.select(max_depth.unwrap_or(usize::MAX), max_nodes);
    render_selection(snapshot, &view, &selection, tab, refs)
}

/// The parts of a page that contain a text.
pub struct TextMatches {
    pub rendered: Rendered,
    /// Nodes that contain the text.
    pub matches: usize,
    /// Matches left out to fit the node limit.
    pub unlisted: usize,
}

/// Renders only the parts of a snapshot that contain `text`: a whole table row,
/// list item or dialog where the match is in one.
pub fn render_matches(
    snapshot: &Snapshot,
    tab: i64,
    refs: &mut RefTable,
    text: &str,
    max_nodes: usize,
) -> TextMatches {
    let view = View::build(snapshot);
    let found = view.find_text(snapshot, text, max_nodes);
    TextMatches {
        rendered: render_selection(snapshot, &view, &found.selection, tab, refs),
        matches: found.matches,
        unlisted: found.unlisted,
    }
}

fn render_selection(
    snapshot: &Snapshot,
    view: &View,
    selection: &Selection,
    tab: i64,
    refs: &mut RefTable,
) -> Rendered {
    enum Visit {
        Entry(usize),
        Note(usize),
    }
    let mut lines = Vec::new();
    let mut shown = 0;
    let mut stack: Vec<Visit> = view
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.depth == 0)
        .map(|(i, _)| Visit::Entry(i))
        .rev()
        .collect();
    while let Some(visit) = stack.pop() {
        match visit {
            Visit::Entry(i) => {
                if !selection.shown[i] {
                    continue;
                }
                let entry = &view.entries[i];
                let node = &snapshot.nodes[entry.node];
                let ref_id = node
                    .backend
                    .map(|b| refs.intern(tab, b, &node.role, node.name.as_deref()));
                lines.push(RenderLine {
                    text: node_line(node, ref_id),
                    depth: entry.depth,
                    ref_id,
                });
                shown += 1;
                if selection.hidden[i] > 0 {
                    stack.push(Visit::Note(i));
                }
                stack.extend(entry.children.iter().rev().map(|&c| Visit::Entry(c)));
            }
            Visit::Note(i) => lines.push(RenderLine {
                text: format!("- … +{} more children not shown", selection.hidden[i]),
                depth: view.entries[i].depth + 1,
                ref_id: None,
            }),
        }
    }
    Rendered {
        lines,
        shown,
        total: view.len(),
        truncated: selection.truncated,
        fan_out: selection.fan_out,
    }
}

/// Lines of the most recent observation of a tab, for `diff`.
#[derive(Clone, Debug, Default)]
pub struct Observed {
    pub lines: Vec<(u32, String)>,
    /// Some nodes were left out to fit the node limit.
    pub shortened: bool,
    pub url: String,
    /// DOM node of the page root; a new document has a new one.
    root: Option<i64>,
    /// The latest reference handed out by then: an added line with an older one
    /// was on the page before and is back.
    newest_ref: u32,
}

impl Observed {
    pub fn new(snapshot: &Snapshot, rendered: &Rendered, refs: &RefTable) -> Self {
        Observed {
            newest_ref: refs.next,
            url: snapshot.url.clone(),
            root: snapshot.nodes.first().and_then(|n| n.backend),
            lines: rendered
                .lines
                .iter()
                .filter_map(|l| l.ref_id.map(|r| (r, l.text.clone())))
                .collect(),
            shortened: rendered.truncated || rendered.fan_out.is_some(),
        }
    }

    /// Whether both observations are of one document, so that comparing them
    /// line by line says something. Another site may reuse node ids.
    pub fn same_document(&self, other: &Observed) -> bool {
        fn origin(url: &str) -> impl Iterator<Item = &str> {
            url.split('/').take(3)
        }
        self.root == other.root && origin(&self.url).eq(origin(&other.url))
    }
}

/// Appends `lines`, leaving out the middle when they take more than `max`
/// bytes: what a page adds first or last (a dialog, a status message) says more
/// than the middle of a long list.
fn push_lines(out: &mut String, lines: &[String], max: usize) {
    let fits = |lines: &mut dyn Iterator<Item = &String>, max: usize| {
        let mut left = max;
        lines
            .take_while(|l| {
                let fits = l.len() < left;
                left = left.saturating_sub(l.len() + 1);
                fits
            })
            .count()
    };
    let (head, tail) = if fits(&mut lines.iter(), max) == lines.len() {
        (lines.len(), 0)
    } else {
        (fits(&mut lines.iter(), max / 2), fits(&mut lines.iter().rev(), max / 2))
    };
    for l in &lines[..head] {
        out.push_str(l);
        out.push('\n');
    }
    if head + tail < lines.len() {
        out.push_str(&format!("… {} more such lines not shown\n", lines.len() - head - tail));
    }
    for l in &lines[lines.len() - tail..] {
        out.push_str(l);
        out.push('\n');
    }
}

/// The report of `diff: true`: lines added (+), changed (~) and removed (-)
/// since the previous observation, what is new to the page before what is back
/// on it. Past `max_bytes`, lines that went or came back give way first: they say
/// nothing that was not read before, and a dialog can hide a whole page.
pub fn render_diff(
    tab: i64,
    title: &str,
    prev: &Observed,
    cur: &Observed,
    max_bytes: usize,
) -> String {
    let old: HashMap<u32, &str> = prev.lines.iter().map(|(r, t)| (*r, t.as_str())).collect();
    let new: HashSet<u32> = cur.lines.iter().map(|(r, _)| *r).collect();
    let strip = |t: &str| t.strip_prefix("- ").unwrap_or(t).to_string();
    let mut added = Vec::new();
    let mut back = Vec::new();
    let mut changed = Vec::new();
    for (r, t) in &cur.lines {
        match old.get(r) {
            None if *r <= prev.newest_ref => back.push(format!("+ {}", strip(t))),
            None => added.push(format!("+ {}", strip(t))),
            Some(o) if *o != t.as_str() => changed.push(format!("~ {}", strip(t))),
            Some(_) => {}
        }
    }
    let removed: Vec<String> = prev
        .lines
        .iter()
        .filter(|(r, _)| !new.contains(r))
        .map(|(_, t)| format!("- {}", strip(t)))
        .collect();
    let mut out = format!(
        "tab {tab} {title:?} · diff against the previous observation (+{} -{} ~{}, {} nodes now)\n",
        added.len() + back.len(),
        removed.len(),
        changed.len(),
        cur.lines.len()
    );
    if added.is_empty() && back.is_empty() && removed.is_empty() && changed.is_empty() {
        out.push_str("no changes\n");
    }
    let groups = [added, changed, back, removed];
    let size = |group: &Vec<String>| group.iter().map(|l| l.len() + 1).sum::<usize>();
    let fits = groups.iter().map(size).sum::<usize>() <= max_bytes;
    for (group, eighths) in groups.iter().zip([4, 2, 1, 1]) {
        push_lines(&mut out, group, if fits { usize::MAX } else { max_bytes / 8 * eighths });
    }
    if prev.shortened || cur.shortened {
        out.push_str("note: a tree was cut by the node limit, so added/removed lines may only reflect that cut\n");
    }
    out
}

/// `b12`
pub fn format_ref(id: u32) -> String {
    format!("b{id}")
}

/// Parses `b12` (also `B12` and `12`).
pub fn parse_ref(s: &str) -> Option<u32> {
    let t = s.trim();
    let digits = t
        .strip_prefix('b')
        .or_else(|| t.strip_prefix('B'))
        .unwrap_or(t);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// What a reference stands for: the node as it was read.
#[derive(Clone, Debug)]
pub struct RefEntry {
    pub tab: i64,
    pub backend: i64,
    pub role: String,
    pub name: Option<String>,
}

type RefKey = (i64, i64, String, Option<String>);

/// Reference table: stable `bN` handles for nodes.
///
/// A reference identifies a node as it was read: the DOM node plus its role and
/// name. Reading the same node again returns the same reference. When the role
/// or name changes, a new reference is issued and the old one keeps its recorded
/// identity, which no longer matches, so acting on it fails as stale instead of
/// hitting something unexpected.
#[derive(Default)]
pub struct RefTable {
    next: u32,
    by_key: HashMap<RefKey, u32>,
    entries: HashMap<u32, RefEntry>,
}

impl RefTable {
    pub fn intern(&mut self, tab: i64, backend: i64, role: &str, name: Option<&str>) -> u32 {
        let key: RefKey = (tab, backend, role.to_string(), name.map(str::to_string));
        if let Some(&id) = self.by_key.get(&key) {
            return id;
        }
        if self.entries.len() >= MAX_REFS {
            // Numbers keep counting up, so a dropped reference never aliases a new node.
            self.entries.clear();
            self.by_key.clear();
        }
        self.next += 1;
        let id = self.next;
        self.entries.insert(
            id,
            RefEntry {
                tab,
                backend,
                role: role.to_string(),
                name: name.map(str::to_string),
            },
        );
        self.by_key.insert(key, id);
        id
    }

    pub fn get(&self, id: u32) -> Option<&RefEntry> {
        self.entries.get(&id)
    }

    /// Reference already issued for exactly this reading, if any.
    pub fn lookup(&self, tab: i64, backend: i64, role: &str, name: Option<&str>) -> Option<u32> {
        let key: RefKey = (tab, backend, role.to_string(), name.map(str::to_string));
        self.by_key.get(&key).copied()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn snapshot(nodes: Value) -> Snapshot {
        Snapshot::from_json(&json!({"url": "http://x/", "title": "T", "nodes": nodes})).unwrap()
    }

    /// The page of the fixture used by the live checks, trimmed down.
    fn page() -> Snapshot {
        snapshot(json!([
            {"parent": null, "backend": 7, "role": "RootWebArea", "name": "Media tester"},
            {"parent": 0, "backend": 10, "role": "heading", "name": "Media tester", "level": 1},
            {"parent": 1, "backend": 11, "role": "StaticText", "name": "Media tester"},
            {"parent": 0, "backend": 12, "role": "button", "name": "이미지·영상 열기"},
            {"parent": 3, "backend": 13, "role": "StaticText", "name": "이미지·영상 열기"},
            {"parent": 0, "backend": 14, "role": "status", "name": ""},
            {"parent": 5, "backend": 15, "role": "StaticText", "name": "열린 파일 없음"},
            {"parent": 0, "backend": 20, "role": "generic"},
            {"parent": 7, "backend": 2, "role": "spinbutton", "name": "재생 시각(초)", "value": 0},
            {"parent": 8, "backend": 22, "role": "generic"},
            {"parent": 9, "backend": 23, "role": "StaticText", "name": "0"},
            {"parent": 7, "backend": 3, "role": "textbox", "name": "비밀번호", "value": "•••••••", "secure": true},
            {"parent": 0, "backend": 18, "role": "button", "name": "제거 결과", "pressed": "false"},
            {"parent": 0, "backend": 6, "role": "checkbox", "name": "자동 재생", "checked": "true", "focused": true},
        ]))
    }

    fn render_all(snapshot: &Snapshot, refs: &mut RefTable) -> Vec<String> {
        render(snapshot, 5, refs, None, 800)
            .lines
            .iter()
            .map(|l| format!("{}{}", "  ".repeat(l.depth), l.text))
            .collect()
    }

    #[test]
    fn the_text_view_has_one_line_per_node_with_refs_values_and_states() {
        let mut refs = RefTable::default();
        let lines = render_all(&page(), &mut refs);
        assert_eq!(
            lines,
            [
                "- rootwebarea \"Media tester\" [ref=b1]",
                "  - heading \"Media tester\" [ref=b2] (level 1)",
                "  - button \"이미지·영상 열기\" [ref=b3]",
                "  - status [ref=b4]",
                "    - statictext \"열린 파일 없음\" [ref=b5]",
                "  - spinbutton \"재생 시각(초)\" [ref=b6]: \"0\"",
                "  - securetextfield \"비밀번호\" [ref=b7]",
                "  - button \"제거 결과\" [ref=b8]",
                "  - checkbox \"자동 재생\" [ref=b9] (checked) (focused)",
            ]
        );
    }

    #[test]
    fn a_password_field_never_shows_a_value_even_when_the_message_carries_one() {
        let snapshot = page();
        let password = snapshot
            .nodes
            .iter()
            .find(|n| n.secure)
            .expect("the secure node");
        assert_eq!(password.value, None);
        assert_eq!(password.role, SECURE_ROLE);
        let mut refs = RefTable::default();
        let text = render_all(&snapshot, &mut refs).join("\n");
        assert!(!text.contains('•') && !text.contains("hunter2"), "{text}");

        // The same holds when the node arrives on its own (`read`, `query`).
        let node = Node::from_json(
            &json!({"backend": 3, "role": "textbox", "name": "pw", "value": "hunter2", "secure": true}),
        )
        .unwrap();
        assert_eq!(node.value, None);
        assert_eq!(node.text(), "");
        assert!(!node_line(&node, Some(1)).contains("hunter2"));
    }

    #[test]
    fn wrappers_and_repeated_text_are_left_out_of_the_view() {
        let mut refs = RefTable::default();
        let lines = render_all(&page(), &mut refs).join("\n");
        // The static text under the heading and the button only repeats their names.
        assert_eq!(lines.matches("statictext").count(), 1, "{lines}");
        // Unnamed generic wrappers and the inner text of the number field are gone.
        assert!(!lines.contains("generic"), "{lines}");
        assert!(!lines.contains("\"0\" [ref"), "{lines}");
    }

    #[test]
    fn references_are_stable_and_a_changed_name_gets_a_new_one() {
        let mut refs = RefTable::default();
        let first = render_all(&page(), &mut refs);
        let second = render_all(&page(), &mut refs);
        assert_eq!(first, second);
        let old = refs.lookup(5, 18, "button", Some("제거 결과")).unwrap();
        let new = refs.intern(5, 18, "button", Some("원래대로"));
        assert_ne!(old, new);
        assert_eq!(refs.get(old).unwrap().name.as_deref(), Some("제거 결과"));
        assert_eq!(refs.get(new).unwrap().name.as_deref(), Some("원래대로"));
    }

    #[test]
    fn ref_syntax() {
        assert_eq!(parse_ref("b12"), Some(12));
        assert_eq!(parse_ref("B3"), Some(3));
        assert_eq!(parse_ref(" 5 "), Some(5));
        assert_eq!(parse_ref("b"), None);
        assert_eq!(parse_ref("e12"), None);
        assert_eq!(parse_ref("button"), None);
        assert_eq!(format_ref(9), "b9");
    }

    fn list_page(lists: usize, items: usize) -> Snapshot {
        let mut nodes =
            vec![json!({"parent": null, "backend": 1, "role": "RootWebArea", "name": "P"})];
        let mut backend = 2;
        for l in 0..lists {
            let list = nodes.len();
            nodes.push(
                json!({"parent": 0, "backend": backend, "role": "list", "name": format!("L{l}")}),
            );
            backend += 1;
            for i in 0..items {
                nodes.push(json!({"parent": list, "backend": backend, "role": "listitem", "name": format!("L{l}I{i}")}));
                backend += 1;
            }
        }
        snapshot(Value::Array(nodes))
    }

    #[test]
    fn a_page_that_fits_is_listed_in_full() {
        let mut refs = RefTable::default();
        let rendered = render(&list_page(2, 10), 1, &mut refs, None, 800);
        assert_eq!((rendered.shown, rendered.total), (23, 23));
        assert!(!rendered.truncated && rendered.fan_out.is_none());
        assert!(!rendered.lines.iter().any(|l| l.text.contains("not shown")));
    }

    #[test]
    fn long_lists_give_way_so_that_every_part_of_the_page_stays_in_view() {
        // Three lists of 100 items are 304 nodes; the budget is 100.
        let mut refs = RefTable::default();
        let rendered = render(&list_page(3, 100), 1, &mut refs, None, 100);
        assert!(!rendered.truncated, "no part of the page was cut off");
        assert_eq!(rendered.fan_out, Some(25));
        assert_eq!(rendered.shown, 1 + 3 * (1 + 25));
        let text: Vec<&str> = rendered.lines.iter().map(|l| l.text.as_str()).collect();
        for list in ["\"L0\"", "\"L1\"", "\"L2\""] {
            assert!(
                text.iter().any(|l| l.contains(list)),
                "{list} is listed: {text:?}"
            );
        }
        assert_eq!(
            text.iter()
                .filter(|l| l.contains("+75 more children not shown"))
                .count(),
            3
        );
        // The items that are listed come first in each list.
        assert!(text.iter().any(|l| l.contains("L2I24")));
        assert!(!text.iter().any(|l| l.contains("L2I25")));
    }

    #[test]
    fn when_even_the_narrowest_listing_is_too_long_the_beginning_of_the_page_is_listed() {
        let mut refs = RefTable::default();
        let rendered = render(&list_page(10, 3), 1, &mut refs, None, 10);
        assert!(rendered.truncated);
        assert_eq!(rendered.shown, 10);
        assert_eq!(rendered.total, 41);
        let text: Vec<&str> = rendered.lines.iter().map(|l| l.text.as_str()).collect();
        assert!(text.iter().any(|l| l.contains("\"L1I2\"")), "{text:?}");
        assert!(!text.iter().any(|l| l.contains("\"L5\"")), "{text:?}");
    }

    fn table_page(rows: usize) -> Snapshot {
        let mut nodes = vec![
            json!({"parent": null, "backend": 1, "role": "RootWebArea", "name": "Orders 12"}),
            json!({"parent": 0, "backend": 2, "role": "heading", "name": "Orders"}),
            json!({"parent": 0, "backend": 3, "role": "table"}),
        ];
        for i in 0..rows {
            let (row, backend) = (nodes.len(), 100 + 10 * i);
            nodes.push(json!({"parent": 2, "backend": backend, "role": "row"}));
            nodes.push(json!({"parent": row, "backend": backend + 1, "role": "cell", "name": format!("{}", 1000 + i)}));
            nodes.push(json!({"parent": row, "backend": backend + 2, "role": "cell", "name": if i % 2 == 0 { "Kim  Haneul" } else { "Yun Gaon" }}));
            nodes.push(json!({"parent": row, "backend": backend + 3, "role": "cell"}));
            nodes.push(json!({"parent": row + 3, "backend": backend + 4, "role": "button"}));
        }
        snapshot(Value::Array(nodes))
    }

    fn matches(snapshot: &Snapshot, text: &str, max_nodes: usize) -> (TextMatches, Vec<String>) {
        let found = render_matches(snapshot, 5, &mut RefTable::default(), text, max_nodes);
        let lines = found
            .rendered
            .lines
            .iter()
            .map(|l| format!("{}{}", "  ".repeat(l.depth), l.text))
            .collect();
        (found, lines)
    }

    #[test]
    fn a_text_is_found_with_the_whole_row_it_is_in() {
        let (found, lines) = matches(&table_page(500), "1437", 300);
        assert_eq!((found.matches, found.unlisted), (1, 0));
        assert_eq!(
            lines,
            [
                "- rootwebarea \"Orders 12\" [ref=b1]",
                "  - table [ref=b2]",
                "    - row [ref=b3]",
                "      - cell \"1437\" [ref=b4]",
                "      - cell \"Yun Gaon\" [ref=b5]",
                "      - cell [ref=b6]",
                "        - button [ref=b7]",
            ]
        );
        // Case and spacing do not matter, and the page title is not a match.
        assert_eq!(matches(&table_page(4), "kim haneul", 300).0.matches, 2);
        let (none, lines) = matches(&table_page(4), "orders 12", 300);
        assert_eq!(none.matches, 0);
        assert!(lines.is_empty(), "{lines:?}");
    }

    #[test]
    fn matches_that_do_not_fit_are_counted_and_no_row_is_listed_in_part() {
        let (found, lines) = matches(&table_page(100), "kim", 32);
        assert_eq!((found.matches, found.unlisted), (50, 44));
        assert_eq!(found.rendered.shown, 32);
        assert_eq!(lines.iter().filter(|l| l.contains("- button")).count(), 6);
    }

    #[test]
    fn a_match_outside_any_row_is_listed_with_its_neighbours() {
        let mut nodes = vec![json!({"parent": null, "backend": 1, "role": "RootWebArea", "name": "P"})];
        for i in 0..20 {
            nodes.push(json!({"parent": 0, "backend": 10 + 2 * i, "role": "StaticText", "name": format!("order {i}.")}));
            nodes.push(json!({"parent": 0, "backend": 11 + 2 * i, "role": "button", "name": format!("cancel {i}.")}));
        }
        let (found, lines) = matches(&snapshot(Value::Array(nodes)), "order 7.", 300);
        assert_eq!(found.matches, 1);
        let text = lines.join("\n");
        for part in ["order 6.", "cancel 6.", "order 7.", "cancel 7.", "cancel 9."] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert_eq!(lines.len(), 9, "{text}");
    }

    #[test]
    fn a_unit_too_large_to_list_gives_way_to_the_match_itself() {
        let mut nodes = vec![
            json!({"parent": null, "backend": 1, "role": "RootWebArea", "name": "P"}),
            json!({"parent": 0, "backend": 2, "role": "dialog", "name": "Pick a city"}),
        ];
        for i in 0..200 {
            nodes.push(json!({"parent": 1, "backend": 10 + i, "role": "button", "name": format!("city {i}.")}));
        }
        let page = snapshot(Value::Array(nodes));
        let (_, lines) = matches(&page, "city 150.", 300);
        assert_eq!(lines.len(), 2 + 8, "{lines:?}");
        // The dialog's own name matches: it is named without its 200 buttons.
        let (_, lines) = matches(&page, "pick a", 300);
        assert_eq!(lines.len(), 2, "{lines:?}");
    }

    #[test]
    fn the_value_of_a_password_field_is_never_a_match() {
        assert_eq!(matches(&page(), "•", 300).0.matches, 0);
        assert_eq!(matches(&page(), "비밀번호", 300).0.matches, 1);
    }

    #[test]
    fn max_depth_counts_the_page_root_as_level_zero() {
        let mut refs = RefTable::default();
        let rendered = render(&page(), 5, &mut refs, Some(0), 800);
        assert_eq!(rendered.lines.len(), 2, "the root and a note");
        assert!(rendered.lines[1].text.contains("more children not shown"));
        assert!(!rendered.truncated);
    }

    #[test]
    fn long_names_and_values_are_clipped_with_a_remainder_count() {
        let node = Node {
            role: "textbox".into(),
            name: Some("n".repeat(130)),
            value: Some("x".repeat(250)),
            ..Node::default()
        };
        let line = node_line(&node, Some(1));
        assert!(line.contains("(+10 chars)"), "{line}");
        assert!(line.contains("(+50 chars)"), "{line}");
        assert!(!line.contains(&"x".repeat(201)));
    }

    #[test]
    fn newlines_stay_on_one_line() {
        let node = Node {
            role: "statictext".into(),
            name: Some("a\nb".into()),
            ..Node::default()
        };
        assert!(!node_line(&node, None).contains('\n'));
    }

    #[test]
    fn diff_lists_added_changed_and_removed_lines() {
        let mut refs = RefTable::default();
        let before = render(&page(), 5, &mut refs, None, 800);
        let mut changed = page();
        changed.nodes[12].states.pressed = Some(Tri::On); // 제거 결과
        changed.nodes.pop(); // the checkbox is gone
        changed.nodes.push(
            Node::from_json(
                &json!({"parent": 0, "backend": 99, "role": "dialog", "name": "새 창"}),
            )
            .unwrap(),
        );
        let after = render(&changed, 5, &mut refs, None, 800);
        let diff = render_diff(
            5,
            "T",
            &Observed::new(&page(), &before, &refs),
            &Observed::new(&changed, &after, &refs),
            usize::MAX,
        );
        assert!(diff.contains("(+1 -1 ~1,"), "{diff}");
        assert!(diff.contains("+ dialog \"새 창\""), "{diff}");
        assert!(diff.contains("~ button \"제거 결과\""), "{diff}");
        assert!(diff.contains("(pressed)"), "{diff}");
        assert!(diff.contains("- checkbox \"자동 재생\""), "{diff}");
        let same = render_diff(
            5,
            "T",
            &Observed::new(&changed, &after, &refs),
            &Observed::new(&changed, &after, &refs),
            usize::MAX,
        );
        assert!(same.contains("no changes"), "{same}");
    }

    #[test]
    fn a_long_diff_keeps_its_ends_and_every_kind_of_change_within_the_limit() {
        let line = |r: u32, t: &str| (r, format!("- statictext \"{t}\" [ref=b{r}]"));
        let lines = |ids: std::ops::Range<u32>, t: &str| -> Vec<_> {
            ids.map(|i| line(i, &format!("{t} {i}"))).collect()
        };
        let mut prev = Observed { lines: lines(0..500, "old"), ..Observed::default() };
        prev.lines.push(line(9000, "0 saved"));
        let mut cur = Observed { lines: lines(1000..1500, "new"), ..Observed::default() };
        cur.lines.push(line(9000, "1 saved"));
        let diff = render_diff(5, "T", &prev, &cur, 3000);
        assert!(diff.len() < 3300, "{} bytes", diff.len());
        assert!(diff.contains("(+500 -500 ~1,"), "{diff}");
        for part in ["+ statictext \"new 1000\"", "+ statictext \"new 1499\"", "~ statictext \"1 saved\"", "- statictext \"old 0\"", "- statictext \"old 499\"", "more such lines not shown"] {
            assert!(diff.contains(part), "{part}: {diff}");
        }
        assert!(!diff.contains("new 1250"), "{diff}");

        // Lines that were read before and are back come after what is new.
        cur.lines.push(line(20_000, "saved"));
        prev.newest_ref = 10_000;
        let diff = render_diff(5, "T", &prev, &cur, 3000);
        assert!(diff.contains("(+501 -500 ~1,"), "{diff}");
        let at = |part: &str| diff.find(part).unwrap_or_else(|| panic!("{part}: {diff}"));
        assert!(at("\"saved\"") < at("\"1 saved\"") && at("\"1 saved\"") < at("\"new 1000\""), "{diff}");
    }

    #[test]
    fn nodes_are_found_by_role_and_name_with_spacing_and_aliases_forgiven() {
        let snapshot = page();
        assert_eq!(snapshot.find(Some("button"), Some("제거 결과")).len(), 1);
        assert_eq!(
            snapshot.find(Some("Button"), Some("  제거   결과 ")).len(),
            1
        );
        assert_eq!(snapshot.find(Some("spinbutton"), None).len(), 1);
        assert_eq!(snapshot.find(Some("textfield"), Some("비밀번호")).len(), 0);
        assert_eq!(
            snapshot.find(Some("password"), Some("비밀번호")).len(),
            1,
            "a password field is a securetextfield"
        );
        assert_eq!(snapshot.find(Some("button"), Some("없음")).len(), 0);
    }

    #[test]
    fn text_is_the_value_of_a_field_and_the_name_of_everything_else() {
        let spin =
            Node::from_json(&json!({"role": "spinbutton", "name": "시각", "value": 12})).unwrap();
        assert_eq!(spin.text(), "12");
        let empty = Node::from_json(&json!({"role": "textbox", "name": "메모"})).unwrap();
        assert_eq!(
            empty.text(),
            "",
            "the label is not the content of an empty field"
        );
        let heading = Node::from_json(&json!({"role": "heading", "name": "제목"})).unwrap();
        assert_eq!(heading.text(), "제목");
        // A container has no name of its own worth comparing: what it shows is its text.
        let status =
            Node::from_json(&json!({"role": "status", "name": "알림", "text": "저장했습니다"}))
                .unwrap();
        assert_eq!(status.text(), "저장했습니다");
        // A field's label text inside it is not its content.
        let field =
            Node::from_json(&json!({"role": "textbox", "name": "메모", "text": "메모"})).unwrap();
        assert_eq!(field.text(), "");
    }

    #[test]
    fn a_parent_that_does_not_come_first_is_treated_as_no_parent() {
        let snapshot = snapshot(json!([
            {"parent": 1, "backend": 1, "role": "button", "name": "a"},
            {"parent": null, "backend": 2, "role": "button", "name": "b"},
        ]));
        assert_eq!(snapshot.nodes[0].parent, None);
        let mut refs = RefTable::default();
        assert_eq!(render_all(&snapshot, &mut refs).len(), 2);
    }

    #[test]
    fn state_words_cover_every_state_a_condition_can_name() {
        let mut s = States::default();
        assert_eq!(state_summary(&s), "enabled");
        s.checked = Some(Tri::Off);
        s.pressed = Some(Tri::On);
        s.expanded = Some(false);
        s.disabled = true;
        assert_eq!(state_summary(&s), "unchecked, pressed, collapsed, disabled");
    }
}
