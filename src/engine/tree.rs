//! Accessibility tree collection and its text rendering.

use std::collections::{HashSet, VecDeque};
use std::time::Instant;

use super::refs::format_ref;
use super::Engine;
use crate::backend::{Backend, BackendResult, Check, NodeInfo, ReadOpts};

/// Longest name printed on a line, in characters.
const NAME_CLIP: usize = 120;
/// Longest value printed on a line, in characters.
const VALUE_CLIP: usize = 200;

pub(crate) struct TreeNode<E> {
    pub element: E,
    pub info: NodeInfo,
    pub depth: usize,
    /// Indices into [`Tree::nodes`].
    pub children: Vec<usize>,
    /// Children that exist but were not collected (node limit or depth limit).
    pub hidden_children: usize,
}

pub(crate) struct Tree<E> {
    pub nodes: Vec<TreeNode<E>>,
    /// The node limit or the time budget stopped the walk before every node was visited.
    pub truncated: bool,
    /// The caller asked to stop (cancellation) before the walk finished.
    pub stopped: bool,
}

impl<B: Backend> Engine<B> {
    /// Breadth-first walk below `root`, so that the node limit trims the deepest
    /// levels first and the overall structure stays visible. The walk also ends
    /// when `cfg.walk_budget` has passed (an app that answers slowly must not
    /// hold a call for minutes) or when `should_stop` says so.
    pub(crate) fn collect_tree(
        &self,
        root: &B::Element,
        max_depth: usize,
        max_nodes: usize,
        opts: ReadOpts,
        should_stop: &dyn Fn() -> bool,
    ) -> BackendResult<Tree<B::Element>> {
        let deadline = Instant::now() + self.cfg.walk_budget;
        let root_info = self.read_node(root, opts)?;
        let mut nodes = vec![TreeNode {
            element: root.clone(),
            info: root_info,
            depth: 0,
            children: Vec::new(),
            hidden_children: 0,
        }];
        let mut seen: HashSet<B::Element> = HashSet::new();
        seen.insert(root.clone());
        let mut queue = VecDeque::from([0usize]);
        let mut truncated = false;
        let mut stopped = false;

        'walk: while let Some(i) = queue.pop_front() {
            let depth = nodes[i].depth;
            let element = nodes[i].element.clone();
            if depth >= max_depth {
                if let Ok(c) = self.backend.children(&element, 0) {
                    nodes[i].hidden_children = c.total;
                }
                continue;
            }
            let remaining = max_nodes.saturating_sub(nodes.len());
            if remaining == 0 {
                truncated = true;
                break;
            }
            let Ok(kids) = self.backend.children(&element, remaining) else {
                continue;
            };
            if kids.total > kids.items.len() {
                nodes[i].hidden_children = kids.total - kids.items.len();
                truncated = true;
            }
            for child in kids.items {
                // Every read can be slow, so the limits are checked per element.
                if should_stop() {
                    stopped = true;
                    break 'walk;
                }
                if Instant::now() >= deadline {
                    truncated = true;
                    break 'walk;
                }
                if !seen.insert(child.clone()) {
                    continue;
                }
                let Ok(info) = self.read_node(&child, opts) else {
                    continue;
                };
                let idx = nodes.len();
                nodes.push(TreeNode {
                    element: child,
                    info,
                    depth: depth + 1,
                    children: Vec::new(),
                    hidden_children: 0,
                });
                nodes[i].children.push(idx);
                queue.push_back(idx);
            }
        }
        Ok(Tree {
            nodes,
            truncated,
            stopped,
        })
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
            secure: false,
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
