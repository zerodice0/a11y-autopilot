//! Accessibility tree collection and its text rendering.

use std::collections::HashSet;
use std::time::Instant;

use super::refs::format_ref;
use super::Engine;
use crate::backend::{
    Backend, BackendResult, Check, NodeInfo, ReadOpts, Tree, TreeNode, ValueRead,
};

pub(super) const OBSERVE_READ: ReadOpts = ReadOpts {
    value: ValueRead::IfLikely,
    actions: true,
    checked: true,
};

/// Longest name printed on a line, in characters.
const NAME_CLIP: usize = 120;
/// Longest value printed on a line, in characters.
const VALUE_CLIP: usize = 200;

pub(super) struct Collected<E> {
    pub tree: Tree<E>,
    /// Some failed reads can be skipped when printing, but not when caching.
    pub reliable: bool,
}

pub(super) const NO_ACCESSIBLE_CONTENT: &str =
    "The window has no accessible content beyond its chrome; use desktop_screenshot and at points in desktop_run.";

impl<E> Collected<E> {
    pub fn no_accessible_content(&self) -> bool {
        let Some(window) = self.tree.nodes.first() else {
            return false;
        };
        self.reliable
            && !self.tree.truncated
            && window.info.role == "window"
            && self.tree.nodes.iter().all(|n| n.hidden_children == 0)
            && window.children.iter().all(|&i| {
                matches!(
                    self.tree.nodes[i].info.role.as_str(),
                    "titlebar" | "closebutton" | "minimizebutton" | "maximizebutton" | "zoombutton"
                )
            })
    }
}

pub(super) fn redacted(mut info: NodeInfo) -> NodeInfo {
    if info.secure {
        info.value = None;
    }
    info
}

impl<B: Backend> Engine<B> {
    /// Breadth-first walk below `root`, so that the node limit trims the deepest
    /// levels first and the overall structure stays visible. The walk also ends
    /// when `cfg.walk_budget` has passed (an app that answers slowly must not
    /// hold a call for minutes) or when `should_stop` says so.
    pub(super) fn collect_tree(
        &self,
        root: &B::Element,
        max_depth: usize,
        max_nodes: usize,
        opts: ReadOpts,
        should_stop: &dyn Fn() -> bool,
    ) -> BackendResult<Collected<B::Element>> {
        self.collect_tree_with_fallback(root, max_depth, max_nodes, opts, None, should_stop)
            .map(|(collected, _)| collected)
    }

    /// Let a search defer details only when the backend cannot supply them
    /// in bulk. The flag distinguishes rows that still need detailed reads.
    pub(super) fn collect_tree_with_fallback(
        &self,
        root: &B::Element,
        max_depth: usize,
        max_nodes: usize,
        opts: ReadOpts,
        fallback: Option<ReadOpts>,
        should_stop: &dyn Fn() -> bool,
    ) -> BackendResult<(Collected<B::Element>, bool)> {
        let deadline = Instant::now() + self.cfg.walk_budget.min(B::WALK_BUDGET);
        if should_stop() {
            return Ok((
                Collected {
                    tree: Tree {
                        nodes: Vec::new(),
                        truncated: false,
                        stopped: true,
                    },
                    reliable: false,
                },
                false,
            ));
        }
        let bulk = self
            .backend
            .bulk_tree_before(root, max_depth, max_nodes, opts, deadline);
        if let Some(mut tree) =
            bulk.filter(|tree| !tree.nodes.is_empty() && tree.nodes.len() <= max_nodes.max(1))
        {
            tree.stopped |= should_stop();
            tree.truncated |= Instant::now() >= deadline;
            for node in &mut tree.nodes {
                if node.info.secure {
                    node.info.value = None;
                }
            }
            return Ok((
                Collected {
                    tree,
                    reliable: true,
                },
                false,
            ));
        }
        self.walk_tree(
            root,
            max_depth,
            max_nodes,
            fallback.unwrap_or(opts),
            deadline,
            should_stop,
        )
        .map(|collected| (collected, fallback.is_some()))
    }

    /// `collect_tree` without the bulk path, which reads the whole window even
    /// for a small `root`.
    pub(super) fn walk_tree(
        &self,
        root: &B::Element,
        max_depth: usize,
        max_nodes: usize,
        opts: ReadOpts,
        deadline: Instant,
        should_stop: &dyn Fn() -> bool,
    ) -> BackendResult<Collected<B::Element>> {
        if should_stop() {
            return Ok(Collected {
                tree: Tree {
                    nodes: Vec::new(),
                    truncated: false,
                    stopped: true,
                },
                reliable: false,
            });
        }
        let root_info = self
            .backend
            .read_many_before(&[(root.clone(), opts)], deadline)
            .into_iter()
            .next()
            .ok_or_else(|| {
                crate::backend::BackendError::failed("the root of the tree could not be read")
            })??;
        let mut tree = Tree {
            nodes: vec![TreeNode {
                element: root.clone(),
                info: redacted(root_info),
                depth: 0,
                children: Vec::new(),
                hidden_children: 0,
            }],
            truncated: false,
            stopped: false,
        };
        let mut seen = HashSet::from([root.clone()]);
        let mut reliable = true;
        let mut next = 0;
        let mut parents = Vec::new();
        let mut reads = Vec::new();
        let mut read_parents = Vec::new();

        'walk: while next < tree.nodes.len() {
            if walk_stopped(&mut tree, deadline, should_stop) {
                break;
            }
            let at_depth_limit = tree.nodes[next].depth >= max_depth;
            let limit = if at_depth_limit {
                0
            } else {
                let remaining = max_nodes.saturating_sub(tree.nodes.len());
                if remaining == 0 {
                    tree.truncated = true;
                    break;
                }
                remaining
            };
            // A common limit is safe for the flight; each earlier parent may
            // consume some of that budget before the next one is processed.
            let start = next;
            while next < tree.nodes.len()
                && next - start < B::BATCH
                && (tree.nodes[next].depth >= max_depth) == at_depth_limit
            {
                parents.push(tree.nodes[next].element.clone());
                next += 1;
            }
            let lists = self.backend.children_many_before(&parents, limit, deadline);
            reliable &= lists.len() == parents.len();
            parents.clear();
            for (parent, result) in (start..next).zip(lists) {
                if at_depth_limit {
                    if let Ok(kids) = result {
                        tree.nodes[parent].hidden_children = kids.total;
                    } else {
                        reliable = false;
                    }
                    continue;
                }
                let mut remaining = max_nodes.saturating_sub(tree.nodes.len());
                let guaranteed = remaining.saturating_sub(reads.len());
                // Before crossing the node limit, find out how many earlier
                // reads actually succeeded. Otherwise combine sparse siblings
                // from several parents into the same flight.
                if !reads.is_empty()
                    && (guaranteed == 0
                        || result.as_ref().is_ok_and(|kids| kids.total > guaranteed))
                {
                    if walk_stopped(&mut tree, deadline, should_stop) {
                        break 'walk;
                    }
                    reliable &=
                        self.finish_reads(&mut tree, &mut reads, &mut read_parents, deadline);
                    remaining = max_nodes.saturating_sub(tree.nodes.len());
                }
                if remaining == 0 {
                    tree.truncated = true;
                    break 'walk;
                }
                let Ok(kids) = result else {
                    reliable = false;
                    continue;
                };
                let listed = kids.items.len().min(remaining);
                if kids.total > listed {
                    tree.nodes[parent].hidden_children = kids.total - listed;
                    tree.truncated = true;
                }
                for child in kids.items.into_iter().take(listed) {
                    if reads.is_empty() && walk_stopped(&mut tree, deadline, should_stop) {
                        break 'walk;
                    }
                    if !seen.insert(child.clone()) {
                        continue;
                    }
                    reads.push((child, opts));
                    read_parents.push(parent);
                    if reads.len() == B::BATCH {
                        reliable &=
                            self.finish_reads(&mut tree, &mut reads, &mut read_parents, deadline);
                    }
                }
            }
            if !reads.is_empty() {
                if walk_stopped(&mut tree, deadline, should_stop) {
                    break;
                }
                reliable &= self.finish_reads(&mut tree, &mut reads, &mut read_parents, deadline);
            }
        }
        tree.truncated |= Instant::now() >= deadline;
        Ok(Collected { tree, reliable })
    }

    fn finish_reads(
        &self,
        tree: &mut Tree<B::Element>,
        reads: &mut Vec<(B::Element, ReadOpts)>,
        parents: &mut Vec<usize>,
        deadline: Instant,
    ) -> bool {
        let results = self.backend.read_many_before(reads, deadline);
        let mut reliable = results.len() == reads.len();
        for (((element, _), parent), result) in reads.drain(..).zip(parents.drain(..)).zip(results)
        {
            let Ok(info) = result else {
                reliable = false;
                continue;
            };
            let index = tree.nodes.len();
            let depth = tree.nodes[parent].depth + 1;
            tree.nodes.push(TreeNode {
                element,
                info: redacted(info),
                depth,
                children: Vec::new(),
                hidden_children: 0,
            });
            tree.nodes[parent].children.push(index);
        }
        reliable
    }
}

fn walk_stopped<E>(tree: &mut Tree<E>, deadline: Instant, should_stop: &dyn Fn() -> bool) -> bool {
    if should_stop() {
        tree.stopped = true;
        true
    } else if Instant::now() >= deadline {
        tree.truncated = true;
        true
    } else {
        false
    }
}

/// One output line of an observation.
pub(crate) struct RenderLine {
    /// Line text without indentation.
    pub text: String,
    pub depth: usize,
    /// `None` for note lines (such as "+3 more children").
    pub ref_id: Option<u32>,
}

/// Depth-first rendering in document order. `refs[i]` is the reference of node `i`.
pub(crate) fn render<E>(tree: &Tree<E>, refs: &[u32]) -> Vec<RenderLine> {
    enum Visit {
        Node(usize),
        Note(usize),
    }
    let mut out = Vec::with_capacity(tree.nodes.len());
    let mut stack = vec![Visit::Node(0)];
    while let Some(v) = stack.pop() {
        match v {
            Visit::Node(i) => {
                let n = &tree.nodes[i];
                out.push(RenderLine {
                    text: node_line(&n.info, refs[i]),
                    depth: n.depth,
                    ref_id: Some(refs[i]),
                });
                if n.hidden_children > 0 {
                    stack.push(Visit::Note(i));
                }
                for &c in n.children.iter().rev() {
                    stack.push(Visit::Node(c));
                }
            }
            Visit::Note(i) => {
                let n = &tree.nodes[i];
                out.push(RenderLine {
                    text: format!("- … +{} more children not shown", n.hidden_children),
                    depth: n.depth + 1,
                    ref_id: None,
                });
            }
        }
    }
    out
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

/// `- role "name" [ref=eN]: "value" (flags) actions=a,b`
pub(crate) fn node_line(info: &NodeInfo, ref_id: u32) -> String {
    let mut s = String::from("- ");
    if info.role.is_empty() {
        s.push_str("unknown");
    } else {
        s.push_str(&info.role);
    }
    if let Some(name) = &info.name {
        let (text, extra) = clip(name, NAME_CLIP);
        s.push(' ');
        s.push_str(&quote(&text));
        if extra > 0 {
            s.push_str(&format!("… (+{extra} chars)"));
        }
    }
    s.push_str(&format!(" [ref={}]", format_ref(ref_id)));
    if let Some(value) = &info.value {
        let (text, extra) = clip(value, VALUE_CLIP);
        s.push_str(": ");
        s.push_str(&quote(&text));
        if extra > 0 {
            s.push_str(&format!("… (+{extra} chars)"));
        }
    }
    match info.states.checked {
        Some(Check::On) => s.push_str(" (checked)"),
        Some(Check::Mixed) => s.push_str(" (mixed)"),
        _ => {}
    }
    if info.states.selected {
        s.push_str(" (selected)");
    }
    if info.states.disabled {
        s.push_str(" (disabled)");
    }
    if info.states.focused {
        s.push_str(" (focused)");
    }
    if !info.actions.is_empty() {
        s.push_str(" actions=");
        s.push_str(&info.actions.join(","));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::States;

    #[test]
    fn line_format_covers_name_value_flags_and_actions() {
        let info = NodeInfo {
            role: "checkbox".into(),
            name: Some("Item \"1\"".into()),
            value: None,
            states: States {
                checked: Some(Check::On),
                disabled: true,
                ..States::default()
            },
            actions: vec!["press".into()],
            ..NodeInfo::default()
        };
        assert_eq!(
            node_line(&info, 5),
            "- checkbox \"Item \\\"1\\\"\" [ref=e5] (checked) (disabled) actions=press"
        );
    }

    #[test]
    fn long_values_are_clipped_with_a_remainder_count() {
        let info = NodeInfo {
            role: "textarea".into(),
            value: Some("x".repeat(250)),
            ..NodeInfo::default()
        };
        let line = node_line(&info, 1);
        assert!(line.contains("(+50 chars)"), "{line}");
        assert!(!line.contains(&"x".repeat(201)));
    }

    #[test]
    fn newlines_stay_on_one_line() {
        let info = NodeInfo {
            role: "statictext".into(),
            value: Some("a\nb".into()),
            ..NodeInfo::default()
        };
        assert!(!node_line(&info, 1).contains('\n'));
    }
}
