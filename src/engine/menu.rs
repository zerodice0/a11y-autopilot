//! Menus: listing a window's commands and finding one by its path of titles.

use std::collections::HashSet;

use super::frames::FrameError;
use super::Engine;
use crate::backend::{Backend, BackendError, Check, ErrorKind, NodeInfo, ReadOpts};

const MENU_LIMIT: usize = 150;
const MAX_LEVEL_NODES: usize = 5000;

/// One menu item.
pub(crate) struct MenuEntry<E> {
    pub element: E,
    /// Titles from the top level down to this item.
    pub path: Vec<String>,
    pub enabled: bool,
    pub checked: bool,
    pub checkable: bool,
    pub has_submenu: bool,
}

struct Item<E> {
    entry: MenuEntry<E>,
    label: String,
    role: String,
}

impl<E> Item<E> {
    fn new(element: E, label: String, role: String, enabled: bool, checked: Option<Check>) -> Self {
        let entry = MenuEntry {
            element,
            path: Vec::new(),
            enabled,
            checked: checked == Some(Check::On),
            checkable: checked.is_some(),
            has_submenu: is_menu(&role),
        };
        Self { entry, label, role }
    }
}

/// The items below a menu item, and whether it opens a submenu.
type Level<E> = (Vec<Item<E>>, bool);
/// The item a path leads to, the path in the menu's own labels, and the labels
/// of that item's level.
type PathEnd<E> = (Item<E>, Vec<String>, String);

impl<B: Backend> Engine<B> {
    /// The top-level items of `roots` (a menu bar or open menus), or the
    /// descendants of the submenu at `path`. No menu is opened.
    pub(crate) fn menu_entries(
        &self,
        roots: &[B::Element],
        path: &[String],
    ) -> Result<Vec<MenuEntry<B::Element>>, FrameError> {
        let level = self.root_level(roots, true)?;
        let (level, mut prefix) = if path.is_empty() {
            (level, Vec::new())
        } else {
            let (item, actual, _) = self.menu_path(level, path, true)?;
            (self.item_level(&item, true)?.0, actual)
        };
        let mut pending: Vec<_> = level
            .into_iter()
            .rev()
            .map(|item| (prefix.len(), item))
            .collect();
        let mut result = Vec::new();
        let mut visited = HashSet::new();
        while let Some((depth, mut item)) = pending.pop() {
            if !visited.insert(item.entry.element.clone()) {
                continue;
            }
            let (children, submenu) = self.item_level(&item, true)?;
            prefix.truncate(depth);
            prefix.push(item.label);
            if !path.is_empty() {
                pending.extend(children.into_iter().rev().map(|child| (depth + 1, child)));
            }
            item.entry.path = prefix.clone();
            item.entry.has_submenu = submenu;
            result.push(item.entry);
            if result.len() == MENU_LIMIT {
                break;
            }
        }
        Ok(result)
    }

    /// The enabled command at `path`. Failures list the items of the level
    /// where the path stopped, so the caller can use the actual accessible name.
    pub(crate) fn find_menu_item(
        &self,
        roots: &[B::Element],
        path: &[String],
    ) -> Result<B::Element, FrameError> {
        let level = self.root_level(roots, false)?;
        let (item, actual, siblings) = self.menu_path(level, path, false)?;
        if item.entry.has_submenu || self.item_level(&item, false)?.1 {
            return Err((
                "not_a_command",
                format!(
                    "menu item {:?} is only a submenu; items at this level: {siblings}",
                    actual.join(" > ")
                ),
            ));
        }
        Ok(item.entry.element)
    }

    fn root_level(
        &self,
        roots: &[B::Element],
        checked: bool,
    ) -> Result<Vec<Item<B::Element>>, FrameError> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for root in roots {
            self.read_level(root, false, checked, &mut seen, &mut out)?;
        }
        Ok(out)
    }

    fn item_level(
        &self,
        item: &Item<B::Element>,
        checked: bool,
    ) -> Result<Level<B::Element>, FrameError> {
        let mut out = Vec::new();
        let unwrap_menu = matches!(item.role.as_str(), "menuitem" | "menubaritem");
        let wrapper = self.read_level(
            &item.entry.element,
            unwrap_menu,
            checked,
            &mut HashSet::new(),
            &mut out,
        )?;
        let submenu = item.entry.has_submenu || wrapper || !out.is_empty();
        Ok((out, submenu))
    }

    fn read_level(
        &self,
        root: &B::Element,
        unwrap_menu: bool,
        checked: bool,
        seen: &mut HashSet<B::Element>,
        out: &mut Vec<Item<B::Element>>,
    ) -> Result<bool, FrameError> {
        if !seen.insert(root.clone()) {
            return Ok(false);
        }
        let children = self
            .backend
            .children(root, MAX_LEVEL_NODES)
            .map_err(menu_error)?;
        if children.total > MAX_LEVEL_NODES {
            return Err(("backend_error", format!("the menu has more than {MAX_LEVEL_NODES} elements at one level; use a more specific menu or accessibility target")));
        }
        let opts = ReadOpts {
            checked,
            ..ReadOpts::IDENTITY
        };
        let reads: Vec<_> = children.items.into_iter().map(|e| (e, opts)).collect();
        let info = self.backend.read_many(&reads);
        let mut found_menu = false;
        for ((element, _), info) in reads.into_iter().zip(info) {
            let NodeInfo {
                role, name, states, ..
            } = info.map_err(menu_error)?;
            let label = name.unwrap_or_default();
            if role == "separator" {
                continue;
            }
            if (unwrap_menu && role == "menu")
                || ((role == "group" || role == "menu") && label.trim().is_empty())
            {
                found_menu |= role == "menu";
                found_menu |=
                    self.read_level(&element, unwrap_menu && role != "menu", checked, seen, out)?;
            } else if !label.trim().is_empty()
                && matches!(role.as_str(), "menu" | "menuitem" | "menubaritem")
                && seen.insert(element.clone())
            {
                out.push(Item::new(
                    element,
                    label,
                    role,
                    !states.disabled,
                    states.checked,
                ));
            }
        }
        Ok(found_menu)
    }

    fn menu_path(
        &self,
        mut level: Vec<Item<B::Element>>,
        path: &[String],
        checked: bool,
    ) -> Result<PathEnd<B::Element>, FrameError> {
        let mut actual = Vec::with_capacity(path.len());
        for (i, label) in path.iter().enumerate() {
            let candidates = || labels_at_level(&level);
            let index = match_label(&level, label).map_err(|reason| {
                let description = if reason == "ambiguous" {
                    "is ambiguous"
                } else {
                    "was not found"
                };
                (
                    reason,
                    format!(
                        "menu item {label:?} {description}; items at this level: {}",
                        candidates()
                    ),
                )
            })?;
            if !level[index].entry.enabled {
                return Err((
                    "disabled",
                    format!(
                        "menu item {:?} is disabled; items at this level: {}",
                        level[index].label,
                        candidates()
                    ),
                ));
            }
            let last = i + 1 == path.len();
            let siblings = last.then(candidates);
            let item = level.swap_remove(index);
            actual.push(item.label.clone());
            if let Some(siblings) = siblings {
                return Ok((item, actual, siblings));
            }
            level = self.item_level(&item, checked)?.0;
        }
        Err((
            "not_found",
            format!(
                "a command needs a nonempty menu path; items at this level: {}",
                labels_at_level(&level)
            ),
        ))
    }
}

fn is_menu(role: &str) -> bool {
    matches!(role, "menu" | "menubaritem")
}

fn menu_error(e: BackendError) -> FrameError {
    let reason = match e.kind {
        ErrorKind::Stale => "stale_ref",
        ErrorKind::Unsupported => "action_unsupported",
        ErrorKind::Permission => "permission_denied",
        ErrorKind::Busy => "app_busy",
        ErrorKind::Failed => "backend_error",
    };
    (reason, e.message)
}

fn normalized_label(label: &str) -> &str {
    let label = label.trim();
    label
        .strip_suffix('…')
        .or_else(|| label.strip_suffix("..."))
        .unwrap_or(label)
        .trim_end()
}

fn match_label<E>(level: &[Item<E>], label: &str) -> Result<usize, &'static str> {
    let labels: Vec<_> = level.iter().map(|item| item.label.as_str()).collect();
    match_menu_label(&labels, label)
}

pub(crate) fn match_menu_label(level: &[&str], label: &str) -> Result<usize, &'static str> {
    fn unique(mut matches: impl Iterator<Item = usize>) -> Result<Option<usize>, &'static str> {
        let first = matches.next();
        if matches.next().is_some() {
            Err("ambiguous")
        } else {
            Ok(first)
        }
    }
    let label = normalized_label(label);
    let labels = || level.iter().map(|item| normalized_label(item)).enumerate();
    if let Some(index) = unique(labels().filter_map(|(i, s)| (s == label).then_some(i)))? {
        return Ok(index);
    }
    let folded = label.to_lowercase();
    unique(labels().filter_map(|(i, s)| (s.to_lowercase() == folded).then_some(i)))?
        .ok_or("not_found")
}

fn labels_at_level<E>(level: &[Item<E>]) -> String {
    if level.is_empty() {
        return "(none)".to_owned();
    }
    level
        .iter()
        .map(|item| {
            let state = if item.entry.enabled {
                ""
            } else {
                " (disabled)"
            };
            format!("{:?}{state}", item.label)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{
        ActionKind, AppInfo, BackendResult, Capabilities, Capture, CaptureRequest, Children,
        InputGuard, InsertAt, States, ValueArg, WindowInfo,
    };
    use crate::engine::EngineConfig;

    struct Menus;
    // AppKit-style labeled menu below a menu bar item, with a nested submenu,
    // a separator and an unnamed group around ordinary commands.
    const NODES: &[(&str, &str, &[usize])] = &[
        ("menubar", "", &[1]),
        ("menubaritem", "File", &[2]),
        ("menu", "File", &[3, 4, 5]),
        ("group", "", &[6, 7]),
        ("separator", "", &[]),
        ("menuitem", "Recent", &[8]),
        ("menuitem", "Save…", &[]),
        ("menuitem", "Print", &[]),
        ("menu", "Recent", &[9]),
        ("menuitem", "Document", &[]),
    ];

    impl Backend for Menus {
        type Element = usize;

        fn apps(&self) -> BackendResult<Vec<AppInfo>> {
            unreachable!()
        }

        fn windows(&self, _: &AppInfo) -> BackendResult<Vec<WindowInfo<usize>>> {
            unreachable!()
        }

        fn read(&self, el: &usize, _: ReadOpts) -> BackendResult<NodeInfo> {
            let (role, label, _) = NODES[*el];
            Ok(NodeInfo {
                role: role.into(),
                name: (!label.is_empty()).then(|| label.into()),
                states: States {
                    disabled: *el == 7,
                    ..States::default()
                },
                ..NodeInfo::default()
            })
        }

        fn children(&self, el: &usize, limit: usize) -> BackendResult<Children<usize>> {
            let children = NODES[*el].2;
            Ok(Children {
                items: children.iter().take(limit).copied().collect(),
                total: children.len(),
            })
        }

        fn perform(&self, _: &usize, _: ActionKind<'_>) -> BackendResult<()> {
            unreachable!()
        }
        fn set_value(&self, _: &usize, _: &ValueArg) -> BackendResult<()> {
            unreachable!()
        }
        fn insert_text(&self, _: &usize, _: &str, _: InsertAt) -> BackendResult<()> {
            unreachable!()
        }
        fn focus(&self, _: &usize) -> BackendResult<()> {
            unreachable!()
        }
        fn capture(&self, _: &CaptureRequest<'_, usize>) -> BackendResult<Capture> {
            unreachable!()
        }
        fn capabilities(&self) -> Capabilities {
            unreachable!()
        }
        fn input_guard(&self, _: Option<&AppInfo>) -> Box<dyn InputGuard> {
            unreachable!()
        }
    }

    #[test]
    fn menu_paths_skip_wrappers_and_separators_and_list_where_a_command_failed() {
        let engine = Engine::new(Menus, EngineConfig::default());
        let top = engine.menu_entries(&[0], &[]).unwrap();
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].path, ["File"]);
        assert!(top[0].has_submenu);
        let menu = engine.menu_entries(&[0], &["file".into()]).unwrap();
        let paths: Vec<_> = menu.iter().map(|item| item.path.join(" > ")).collect();
        assert_eq!(
            paths,
            [
                "File > Save…",
                "File > Print",
                "File > Recent",
                "File > Recent > Document"
            ]
        );
        assert_eq!(
            engine.find_menu_item(&[0], &["FILE".into(), "save...".into()]),
            Ok(6)
        );
        assert_eq!(
            engine.find_menu_item(&[0], &["File".into(), "Recent".into(), "document".into()]),
            Ok(9)
        );
        let (reason, detail) = engine
            .find_menu_item(&[0], &["File".into(), "Print".into()])
            .unwrap_err();
        assert_eq!(reason, "disabled");
        assert!(
            detail.contains("\"Save…\", \"Print\" (disabled), \"Recent\""),
            "{detail}"
        );
        let (reason, detail) = engine
            .find_menu_item(&[0], &["File".into(), "Recent".into()])
            .unwrap_err();
        assert_eq!(reason, "not_a_command");
        assert!(detail.contains("\"Print\""), "{detail}");
    }

    #[test]
    fn menu_matching_prefers_exact_case_then_folds_and_ignores_trailing_ellipsis() {
        let level = ["Export…", "EXPORT...", "Other"]
            .map(|label| Item::new((), label.into(), "menuitem".into(), true, None));
        assert_eq!(match_label(&level, "Export..."), Ok(0));
        assert_eq!(match_label(&level, "EXPORT"), Ok(1));
        assert_eq!(match_label(&level, "other"), Ok(2));
        assert_eq!(match_label(&level, "export"), Err("ambiguous"));
        assert_eq!(match_label(&level, "Export as"), Err("not_found"));
    }
}
