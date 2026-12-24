//! Reference table: stable `eN` handles for elements.
//!
//! A reference identifies an element *as it was read*: the element plus its
//! role and name. Reading the same element again returns the same reference.
//! When the element's role or name changes, a new reference is issued and the
//! old one keeps its recorded identity, which no longer matches the element, so
//! acting on it fails as stale instead of hitting something unexpected.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;

use crate::backend::Tree;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct RowPart {
    role: String,
    name: Option<String>,
    value: Option<String>,
    children: usize,
}

#[derive(Clone, Debug)]
pub(super) struct RowRef {
    pub signature: Arc<[RowPart]>,
    pub offset: usize,
}

// Extract each row independently. An outline's nested rows do not contribute
// to their parent's identity, and secure rows never get a replacement hint.
pub(super) fn row_signatures<E>(
    tree: &Tree<E>,
) -> impl Iterator<Item = (Vec<usize>, Arc<[RowPart]>)> + '_ {
    tree.nodes
        .iter()
        .enumerate()
        .filter_map(move |(root, node)| {
            if node.info.role != "row" {
                return None;
            }
            let mut pending = vec![root];
            let mut indexes = Vec::new();
            let mut parts = Vec::new();
            let mut named = false;
            while let Some(index) = pending.pop() {
                let node = &tree.nodes[index];
                if node.info.secure || node.hidden_children > 0 {
                    return None;
                }
                if index != root && node.info.role == "row" {
                    continue;
                }
                named |= node.info.name.is_some() || node.info.value.is_some();
                parts.push(RowPart {
                    role: node.info.role.clone(),
                    name: node.info.name.clone(),
                    value: node.info.value.clone(),
                    children: node.children.len(),
                });
                indexes.push(index);
                pending.extend(node.children.iter().rev().copied());
            }
            named.then(|| (indexes, parts.into()))
        })
}

/// Table size at which the oldest generation is dropped. Reference numbers keep
/// counting up, so a dropped reference can never alias a new element.
const MAX_ENTRIES: usize = 200_000;

#[derive(Clone, Debug)]
pub(crate) struct RefEntry<E> {
    pub element: E,
    pub role: String,
    pub name: Option<String>,
    /// Registry id of the window the element was read in.
    pub window: u32,
    /// The name and role identified one named control in a complete observation.
    pub unique_in_full_window: bool,
    pub(super) row: Option<RowRef>,
}

pub(crate) struct RefTable<E> {
    next: u32,
    by_key: HashMap<(E, String, Option<String>), u32>,
    entries: HashMap<u32, RefEntry<E>>,
}

impl<E: Clone + Eq + Hash> RefTable<E> {
    pub fn new() -> Self {
        Self {
            next: 0,
            by_key: HashMap::new(),
            entries: HashMap::new(),
        }
    }

    pub fn intern(&mut self, element: &E, role: &str, name: Option<&str>, window: u32) -> u32 {
        let key = (element.clone(), role.to_string(), name.map(str::to_string));
        if let Some(&id) = self.by_key.get(&key) {
            return id;
        }
        if self.entries.len() >= MAX_ENTRIES {
            self.entries.clear();
            self.by_key.clear();
        }
        self.next += 1;
        let id = self.next;
        self.entries.insert(
            id,
            RefEntry {
                element: element.clone(),
                role: role.to_string(),
                name: name.map(str::to_string),
                window,
                unique_in_full_window: false,
                row: None,
            },
        );
        self.by_key.insert(key, id);
        id
    }

    pub fn mark_unique(&mut self, id: u32, unique: bool) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.unique_in_full_window = unique;
            entry.row = None;
        }
    }

    pub(super) fn mark_row(&mut self, id: u32, row: RowRef) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.row = Some(row);
        }
    }

    pub fn get(&self, id: u32) -> Option<&RefEntry<E>> {
        self.entries.get(&id)
    }

    /// Reference already issued for exactly this element reading, if any.
    pub fn lookup(&self, element: &E, role: &str, name: Option<&str>) -> Option<u32> {
        let key = (element.clone(), role.to_string(), name.map(str::to_string));
        self.by_key.get(&key).copied()
    }
}

/// Parses `e12` (also `E12` and `12`).
pub(crate) fn parse_ref(s: &str) -> Option<u32> {
    super::handles::parse(s, 'e')
}

pub(crate) fn format_window_id(id: u32) -> String {
    super::handles::format('w', id)
}

pub(crate) fn format_ref(id: u32) -> String {
    super::handles::format('e', id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_element_keeps_its_reference() {
        let mut t = RefTable::new();
        let a = t.intern(&7u32, "button", Some("OK"), 1);
        let b = t.intern(&7u32, "button", Some("OK"), 1);
        assert_eq!(a, b);
    }

    #[test]
    fn changed_name_issues_a_new_reference_and_keeps_the_old_identity() {
        let mut t = RefTable::new();
        let old = t.intern(&7u32, "button", Some("Play"), 1);
        let new = t.intern(&7u32, "button", Some("Pause"), 1);
        assert_ne!(old, new);
        assert_eq!(t.get(old).unwrap().name.as_deref(), Some("Play"));
        assert_eq!(t.get(new).unwrap().name.as_deref(), Some("Pause"));
    }

    #[test]
    fn ref_syntax() {
        assert_eq!(parse_ref("e12"), Some(12));
        assert_eq!(parse_ref("E3"), Some(3));
        assert_eq!(parse_ref(" 5 "), Some(5));
        assert_eq!(parse_ref("e"), None);
        assert_eq!(parse_ref("button"), None);
        assert_eq!(format_ref(9), "e9");
    }
}
