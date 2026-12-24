//! Keep a window's target candidates between runs.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::time::Instant;

use super::tree::Collected;
use super::Engine;
use crate::backend::{Backend, Change, ErrorKind, NodeInfo, Position, ReadOpts, Reports, Tree};
use crate::roles::role_is_leaf;

const MAX_WINDOWS: usize = 16;
const MAX_PENDING: usize = 64;
/// Beyond these limits a live tree is cheaper than repairing the cached one.
const MAX_COUNT_CHECKS: usize = 256;
const MAX_NEW_CHILDREN: usize = 32;
pub(super) const MAX_ROUNDS: usize = 3;

pub(super) struct Tracked<E> {
    pub tree: Tree<E>,
    position: Position,
    pub last_used: Instant,
    indices: HashMap<E, usize>,
    parents: Vec<Option<usize>>,
    pub identity: HashSet<E>,
    pub children: HashSet<E>,
}

fn followable<B: Backend>(
    backend: &B,
    window: &B::Element,
    el: &B::Element,
    info: &NodeInfo,
) -> bool {
    info.reports != Reports::Nothing && backend.covers(window, el)
}

impl<E: Clone + Eq + Hash> Tracked<E> {
    pub fn new<B: Backend<Element = E>>(
        backend: &B,
        collected: Collected<E>,
        position: Position,
    ) -> Result<Self, Tree<E>> {
        let Collected { mut tree, reliable } = collected;
        if !reliable || tree.nodes.is_empty() || tree.truncated || tree.stopped {
            return Err(tree);
        }
        let window = &tree.nodes[0];
        if !tree
            .nodes
            .iter()
            .all(|n| followable(backend, &window.element, &n.element, &n.info))
        {
            return Err(tree);
        }
        let mut indices = HashMap::with_capacity(tree.nodes.len());
        let mut parents = vec![None; tree.nodes.len()];
        for (i, node) in tree.nodes.iter().enumerate() {
            if node.hidden_children != 0 || indices.insert(node.element.clone(), i).is_some() {
                return Err(tree);
            }
            for &c in &node.children {
                if c <= i || c >= parents.len() || parents[c].replace(i).is_some() {
                    return Err(tree);
                }
            }
        }
        if parents[1..].iter().any(Option::is_none) {
            return Err(tree);
        }
        for node in &mut tree.nodes {
            node.info.value = None;
            node.info.actions = Vec::new();
            node.info.states = Default::default();
        }
        Ok(Self {
            tree,
            position,
            last_used: Instant::now(),
            indices,
            parents,
            identity: HashSet::new(),
            children: HashSet::new(),
        })
    }

    fn within_pending_limit(&self) -> bool {
        self.identity.len() + self.children.difference(&self.identity).count() <= MAX_PENDING
    }

    /// Returns whether any newly reported change could affect name lookup.
    pub fn sync<B: Backend<Element = E>>(&mut self, backend: &B, window: &E) -> Option<bool> {
        let (changes, position) = backend.changes(window, self.position)?;
        if position < self.position {
            return None;
        }
        self.position = position;
        let mut lookup_changed = false;
        for change in changes {
            let (el, pending) = match change {
                Change::Identity(el) => (el, &mut self.identity),
                Change::Children(el) => (el, &mut self.children),
            };
            if self.indices.contains_key(&el) {
                lookup_changed = true;
                pending.insert(el);
            }
        }
        self.within_pending_limit().then_some(lookup_changed)
    }

    /// Detect additions that the toolkit did not report. A fresh tree does not
    /// need this check, and later steps in the run only follow events.
    pub fn check_structure<B: Backend<Element = E>>(
        &mut self,
        backend: &B,
        should_stop: &dyn Fn() -> bool,
    ) -> Option<()> {
        let mut counts = Vec::new();
        for node in &self.tree.nodes {
            if self.children.contains(&node.element) {
                continue;
            }
            if node.info.reports == Reports::NotChildren {
                self.children.insert(node.element.clone());
            } else if !node.children.is_empty() || !role_is_leaf(&node.info.role) {
                counts.push(node.element.clone());
                if counts.len() > MAX_COUNT_CHECKS {
                    return None;
                }
            }
        }
        if !self.within_pending_limit() {
            return None;
        }
        let mut stale = HashSet::new();
        for batch in counts.chunks(B::BATCH) {
            if should_stop() {
                return None;
            }
            let results = backend.children_many(batch, 0);
            if results.len() != batch.len() {
                return None;
            }
            for (el, result) in batch.iter().zip(results) {
                let i = self.indices[el];
                match result {
                    Ok(kids) if kids.total == self.tree.nodes[i].children.len() => {}
                    Ok(_) => {
                        self.children.insert(el.clone());
                    }
                    Err(e) if e.kind == ErrorKind::Stale => {
                        stale.insert(i);
                    }
                    Err(_) => return None,
                }
            }
        }
        self.remove_stale(&stale)?;
        self.within_pending_limit().then_some(())
    }

    pub fn index(&self, el: &E) -> Option<usize> {
        self.indices.get(el).copied()
    }

    pub fn update_identity(&mut self, index: usize, info: &NodeInfo) -> Option<()> {
        if info.reports == Reports::Nothing {
            return None;
        }
        let cached = &mut self.tree.nodes[index].info;
        cached.role.clone_from(&info.role);
        cached.name.clone_from(&info.name);
        cached.reports = info.reports;
        Some(())
    }

    pub fn remove_stale(&mut self, stale: &HashSet<usize>) -> Option<()> {
        if stale.is_empty() {
            return Some(());
        }
        self.mark_stale_parents(stale)?;
        self.compact(&HashMap::new(), stale, usize::MAX)
    }

    fn mark_stale_parents(&mut self, stale: &HashSet<usize>) -> Option<()> {
        for &index in stale {
            let parent = self.parents[index]?;
            self.children
                .insert(self.tree.nodes[parent].element.clone());
        }
        Some(())
    }

    /// Reestablish breadth-first order after splicing. A moved node's new
    /// owner takes precedence over the old edge even when the two are read in
    /// different batches. Nodes no longer reachable from the root disappear.
    fn compact(
        &mut self,
        owners: &HashMap<usize, usize>,
        stale: &HashSet<usize>,
        max_nodes: usize,
    ) -> Option<()> {
        let mut old: Vec<_> = self.tree.nodes.drain(..).map(Some).collect();
        let mut order = vec![(0usize, None::<usize>)];
        self.indices.clear();
        self.parents.clear();
        let mut i = 0;
        while let Some(&(index, parent)) = order.get(i) {
            let mut node = old.get_mut(index)?.take()?;
            self.indices.insert(node.element.clone(), i);
            self.parents.push(parent);
            node.depth = parent.map_or(0, |p| self.tree.nodes[p].depth + 1);
            node.children.retain_mut(|c| {
                if stale.contains(c) || owners.get(c).is_some_and(|&p| p != index) {
                    return false;
                }
                let old_index = *c;
                *c = order.len();
                order.push((old_index, Some(i)));
                true
            });
            // The live walk sets truncated when it reaches the exact node
            // limit before it can enumerate the next parent's children.
            if order.len() >= max_nodes {
                return None;
            }
            self.tree.nodes.push(node);
            i += 1;
        }
        self.identity.retain(|e| self.indices.contains_key(e));
        self.children.retain(|e| self.indices.contains_key(e));
        self.within_pending_limit().then_some(())
    }

    pub fn apply_children<B: Backend<Element = E>>(
        &mut self,
        engine: &Engine<B>,
        max_nodes: usize,
        should_stop: &dyn Fn() -> bool,
    ) -> Option<()> {
        if self.children.is_empty() {
            return Some(());
        }
        let before = self.tree.nodes.len();
        let window = self.tree.nodes[0].element.clone();
        let deadline = Instant::now() + engine.cfg.walk_budget;
        let mut walks = 0;
        let mut reads: Vec<_> = self.children.drain().collect();
        reads.sort_unstable_by_key(|el| self.indices[el]);
        let mut lists = HashMap::<usize, Vec<usize>>::new();
        let mut stale = HashSet::new();
        for batch in reads.chunks(B::BATCH) {
            if should_stop() {
                return None;
            }
            let results = engine.backend.children_many(batch, max_nodes);
            if results.len() != batch.len() {
                return None;
            }
            for (el, result) in batch.iter().zip(results) {
                let parent = self.indices[el];
                let children = match result {
                    Ok(children) if children.total == children.items.len() => children.items,
                    Err(e) if e.kind == ErrorKind::Stale => {
                        stale.insert(parent);
                        continue;
                    }
                    _ => return None,
                };
                let mut indices = Vec::with_capacity(children.len());
                for child in children {
                    let index = if let Some(i) = self.index(&child) {
                        i
                    } else {
                        walks += 1;
                        if walks > MAX_NEW_CHILDREN {
                            return None;
                        }
                        let collected = engine
                            .walk_tree(
                                &child,
                                usize::MAX,
                                max_nodes,
                                ReadOpts::IDENTITY,
                                deadline,
                                should_stop,
                            )
                            .ok()?;
                        if !collected.reliable || collected.tree.truncated || collected.tree.stopped
                        {
                            return None;
                        }
                        let nodes = collected.tree.nodes;
                        let mut remap = Vec::with_capacity(nodes.len());
                        let mut children = Vec::with_capacity(nodes.len());
                        for mut node in nodes {
                            if !followable(engine.backend(), &window, &node.element, &node.info) {
                                return None;
                            }
                            children.push(std::mem::take(&mut node.children));
                            if let Some(i) = self.index(&node.element) {
                                self.tree.nodes[i].info = node.info;
                                remap.push(i);
                            } else {
                                let i = self.tree.nodes.len();
                                if i - before >= max_nodes {
                                    return None;
                                }
                                self.indices.insert(node.element.clone(), i);
                                self.tree.nodes.push(node);
                                self.parents.push(None);
                                remap.push(i);
                            }
                        }
                        for (&i, mut kids) in remap.iter().zip(children) {
                            for c in &mut kids {
                                *c = *remap.get(*c)?;
                            }
                            if lists.insert(i, kids).is_some() {
                                return None;
                            }
                        }
                        *remap.first()?
                    };
                    indices.push(index);
                }
                if lists.insert(parent, indices).is_some() {
                    return None;
                }
            }
        }
        if stale.is_empty()
            && self.tree.nodes.len() == before
            && lists
                .iter()
                .all(|(&p, children)| self.tree.nodes[p].children == *children)
        {
            return Some(());
        }
        self.mark_stale_parents(&stale)?;
        let mut owners = HashMap::new();
        for (p, children) in lists {
            for &c in &children {
                if c == 0 || c == p || stale.contains(&c) || owners.insert(c, p).is_some() {
                    return None;
                }
            }
            self.tree.nodes[p].children = children;
        }
        self.compact(&owners, &stale, max_nodes)
    }
}

impl<B: Backend> Engine<B> {
    pub(super) fn take_tracked(&self, window: u32) -> Option<Tracked<B::Element>> {
        self.tracked.lock().unwrap().remove(&window)
    }

    pub(super) fn put_tracked(&self, window: u32, mut tree: Tracked<B::Element>) {
        tree.last_used = Instant::now();
        let mut trees = self.tracked.lock().unwrap();
        if trees
            .get(&window)
            .is_some_and(|other| other.position > tree.position)
        {
            return;
        }
        trees.insert(window, tree);
        if trees.len() > MAX_WINDOWS {
            if let Some(oldest) = trees
                .iter()
                .min_by_key(|(_, tree)| tree.last_used)
                .map(|(&id, _)| id)
            {
                trees.remove(&oldest);
            }
        }
    }
}
