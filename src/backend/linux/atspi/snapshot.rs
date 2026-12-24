//! Bulk reads of a window from the AT-SPI cache.
//!
//! `org.a11y.atspi.Cache.GetItems` reports references, child indices and
//! counts, interfaces, names, role numbers and state words for an application.
//! Rebuild the tree in the order and within the limits of the live walk, then
//! fetch only the requested details the cache does not report. Refuse the
//! cache if it cannot represent what the live walk would see.
//!
//! Some toolkits (GTK 3 scroll bars) report index `-1` for a child. For an
//! expanded parent with such a child, consult `GetChildren` once and require
//! agreement with the cache on membership and every known index. Bound these
//! blocking calls and do not make one for a parent whose children would
//! exceed the node limit.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use futures_lite::future::{block_on, zip};
use serde::de::{self, Deserialize, Deserializer, SeqAccess, Visitor};
use zbus::message::Body;
use zbus::zvariant::{ObjectPath, Signature, Type};
use zbus::Message;

use super::super::{node_info, number_of, text_of, wants_value, LinuxBackend};
use super::{
    backend_error, before, join_all, join_all_before, state, value_i32, value_string, AtspiRef,
    Bus, Core, IFACE_ACCESSIBLE, IFACE_APPLICATION, ROOT_PATH,
};
use crate::backend::{
    Backend, BackendResult, Children, NodeInfo, ReadOpts, Tree, TreeNode, ValueRead,
};
use crate::roles::normalize_atspi_role;

/// Object path of the null reference.
const NULL_PATH: &str = "/org/a11y/atspi/null";
/// Marks an empty slot or a missing parent.
const NONE: u32 = u32::MAX;
/// Most parents per snapshot whose child order is read with a live, blocking
/// `GetChildren`; one more refuses the snapshot.
const MAX_LIVE_PARENTS: usize = 4;
const MAX_ACTION_CACHE_ENTRIES: usize = 20_000;
const MAX_SNAPSHOT_BYTES: usize = 4 * 1024 * 1024;

/// `GetRoleName` text of every `AtspiRole` number (`atspi-constants.h`). An empty
/// entry is a role without a stable name (invalid, focus traversable, unknown,
/// extended); a snapshot containing one is refused. Separators and case do not
/// matter: the text only feeds [`normalize_atspi_role`].
const ROLE_NAMES: [&str; 131] = [
    "",
    "accelerator label",
    "alert",
    "animation",
    "arrow",
    "calendar",
    "canvas",
    "check box",
    "check menu item",
    "color chooser",
    "column header",
    "combo box",
    "date editor",
    "desktop icon",
    "desktop frame",
    "dial",
    "dialog",
    "directory pane",
    "drawing area",
    "file chooser",
    "filler",
    "",
    "font chooser",
    "frame",
    "glass pane",
    "html container",
    "icon",
    "image",
    "internal frame",
    "label",
    "layered pane",
    "list",
    "list item",
    "menu",
    "menu bar",
    "menu item",
    "option pane",
    "page tab",
    "page tab list",
    "panel",
    "password text",
    "popup menu",
    "progress bar",
    "push button",
    "radio button",
    "radio menu item",
    "root pane",
    "row header",
    "scroll bar",
    "scroll pane",
    "separator",
    "slider",
    "spin button",
    "split pane",
    "status bar",
    "table",
    "table cell",
    "table column header",
    "table row header",
    "tearoff menu item",
    "terminal",
    "text",
    "toggle button",
    "tool bar",
    "tool tip",
    "tree",
    "tree table",
    "",
    "viewport",
    "window",
    "",
    "header",
    "footer",
    "paragraph",
    "ruler",
    "application",
    "autocomplete",
    "editbar",
    "embedded",
    "entry",
    "chart",
    "caption",
    "document frame",
    "heading",
    "page",
    "section",
    "redundant object",
    "form",
    "link",
    "input method window",
    "table row",
    "tree item",
    "document spreadsheet",
    "document presentation",
    "document text",
    "document web",
    "document email",
    "comment",
    "list box",
    "grouping",
    "image map",
    "notification",
    "info bar",
    "level bar",
    "title bar",
    "block quote",
    "audio",
    "video",
    "definition",
    "article",
    "landmark",
    "log",
    "marquee",
    "math",
    "rating",
    "timer",
    "static",
    "math fraction",
    "math root",
    "subscript",
    "superscript",
    "description list",
    "description term",
    "description value",
    "footnote",
    "content deletion",
    "content insertion",
    "mark",
    "suggestion",
    "push button menu",
    "switch",
];

/// Normalized role per role number and multi-line flag, computed on first use.
struct Roles {
    cells: [[Option<String>; 2]; ROLE_NAMES.len()],
}

impl Roles {
    fn new() -> Self {
        Self {
            cells: std::array::from_fn(|_| [None, None]),
        }
    }

    /// `None` for a role number without a stable name.
    fn get(&mut self, role: u32, multi_line: bool) -> Option<&str> {
        let name = role_name(role)?;
        let cell = &mut self.cells[role as usize][multi_line as usize];
        Some(
            cell.get_or_insert_with(|| normalize_atspi_role(name, multi_line))
                .as_str(),
        )
    }
}

fn role_name(role: u32) -> Option<&'static str> {
    ROLE_NAMES
        .get(role as usize)
        .copied()
        .filter(|n| !n.is_empty())
}

/// The wire shape of one cache item, used for its signature only.
type Wire = (
    (&'static str, ObjectPath<'static>),
    (&'static str, ObjectPath<'static>),
    (&'static str, ObjectPath<'static>),
    i32,
    i32,
    Vec<&'static str>,
    &'static str,
    u32,
    &'static str,
    Vec<u32>,
);

/// One cache item, with only what a snapshot needs; strings borrow the reply.
struct Item<'a> {
    bus: &'a str,
    path: &'a str,
    app_bus: &'a str,
    parent_bus: &'a str,
    parent_path: &'a str,
    index: i32,
    child_count: i32,
    name: &'a str,
    role: u32,
    states: [u32; 2],
    interfaces: Interfaces,
}

impl Type for Item<'_> {
    const SIGNATURE: &'static Signature = <Wire as Type>::SIGNATURE;
}

/// Only the interfaces consulted when reading values and actions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Interfaces(u8);

impl Interfaces {
    const TEXT: u8 = 1;
    const VALUE: u8 = 2;
    const ACTION: u8 = 4;
    const EDITABLE_TEXT: u8 = 8;

    fn insert(&mut self, interface: &str) {
        self.0 |= if interface.ends_with("EditableText") {
            Self::TEXT | Self::EDITABLE_TEXT
        } else if interface.ends_with("Text") {
            Self::TEXT
        } else if interface.ends_with("Value") {
            Self::VALUE
        } else if interface.ends_with("Action") {
            Self::ACTION
        } else {
            0
        };
    }

    fn has(self, flag: u8) -> bool {
        self.0 & flag != 0
    }
}

struct StateWords([u32; 2]);

struct ItemVisitor;
struct InterfacesVisitor;
struct StateWordsVisitor;

const EXPECTED: &str = "an AT-SPI cache item";

fn field<'de, T, A>(seq: &mut A, at: usize) -> Result<T, A::Error>
where
    T: Deserialize<'de>,
    A: SeqAccess<'de>,
{
    seq.next_element::<T>()?
        .ok_or_else(|| <A::Error as de::Error>::invalid_length(at, &EXPECTED))
}

impl<'de> Deserialize<'de> for Item<'de> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_tuple(10, ItemVisitor)
    }
}

impl<'de> Visitor<'de> for ItemVisitor {
    type Value = Item<'de>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(EXPECTED)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Item<'de>, A::Error> {
        let (bus, Path(path)): (&str, Path<'_>) = field(&mut seq, 0)?;
        let (app_bus, _): (&str, Path<'_>) = field(&mut seq, 1)?;
        let (parent_bus, Path(parent_path)): (&str, Path<'_>) = field(&mut seq, 2)?;
        let index: i32 = field(&mut seq, 3)?;
        let child_count: i32 = field(&mut seq, 4)?;
        let interfaces: Interfaces = field(&mut seq, 5)?;
        let name: &str = field(&mut seq, 6)?;
        let role: u32 = field(&mut seq, 7)?;
        let _description: &str = field(&mut seq, 8)?;
        let StateWords(states) = field(&mut seq, 9)?;
        Ok(Item {
            bus,
            path,
            app_bus,
            parent_bus,
            parent_path,
            index,
            child_count,
            name,
            role,
            states,
            interfaces,
        })
    }
}

impl Type for Interfaces {
    const SIGNATURE: &'static Signature = <Vec<&str> as Type>::SIGNATURE;
}

impl<'de> Deserialize<'de> for Interfaces {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_seq(InterfacesVisitor)
    }
}

impl<'de> Visitor<'de> for InterfacesVisitor {
    type Value = Interfaces;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an array of strings")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Interfaces, A::Error> {
        let mut interfaces = Interfaces::default();
        while let Some(interface) = seq.next_element::<&str>()? {
            interfaces.insert(interface);
        }
        Ok(interfaces)
    }
}

impl<'de> Deserialize<'de> for StateWords {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_seq(StateWordsVisitor)
    }
}

impl<'de> Visitor<'de> for StateWordsVisitor {
    type Value = StateWords;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an array of state words")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<StateWords, A::Error> {
        let mut words = [0; 2];
        for word in &mut words {
            let Some(value) = seq.next_element()? else {
                return Ok(StateWords(words));
            };
            *word = value;
        }
        while seq.next_element::<u32>()?.is_some() {}
        Ok(StateWords(words))
    }
}

/// An object path borrowed from the reply (`ObjectPath` only lends its text
/// for as long as the path value itself lives).
struct Path<'a>(&'a str);

struct PathVisitor;

impl<'de> Deserialize<'de> for Path<'de> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_str(PathVisitor)
    }
}

impl<'de> Visitor<'de> for PathVisitor {
    type Value = Path<'de>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an object path")
    }

    fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Path<'de>, E> {
        Ok(Path(v))
    }
}

/// Display names are reused only for matching records from this connection.
/// They do not authorize actions: `perform` resolves named actions live.
#[derive(Default)]
pub(super) struct ActionCache(Mutex<HashMap<AtspiRef, CachedActions>>);

impl ActionCache {
    fn get(&self, target: &AtspiRef, item: &Item<'_>) -> Option<Vec<String>> {
        let mut cache = self.0.lock().unwrap();
        let entry = cache.get(target)?;
        if entry.matches(item) {
            return Some(entry.names.clone());
        }
        cache.remove(target);
        None
    }

    fn insert(&self, target: &AtspiRef, item: &Item<'_>, names: Vec<String>) {
        let mut cache = self.0.lock().unwrap();
        if cache.len() >= MAX_ACTION_CACHE_ENTRIES {
            cache.clear();
        }
        cache.insert(target.clone(), CachedActions::new(item, names));
    }
}

#[derive(Default)]
pub(super) struct SnapshotCache {
    decoded: Mutex<[Option<Decoded>; 2]>,
    slow_miss: Mutex<Option<SlowMiss>>,
}

struct SlowMiss {
    root: AtspiRef,
    max_depth: usize,
    max_nodes: usize,
    retry_at: Instant,
}

/// Reusable only after the producer confirms the exact bytes and any child
/// order the cache could not represent. GTK events alone are not a stamp.
struct Decoded {
    reply: Message,
    max_depth: usize,
    max_nodes: usize,
    tree: Tree<AtspiRef>,
    interfaces: Vec<Interfaces>,
    live_children: Vec<(AtspiRef, Vec<AtspiRef>)>,
}

impl Decoded {
    fn matches(&self, root: &AtspiRef, body: &Body, max_depth: usize, max_nodes: usize) -> bool {
        if self
            .tree
            .nodes
            .first()
            .is_none_or(|node| &node.element != root)
            || self.max_depth != max_depth
            || (self.max_nodes != max_nodes
                && (self.tree.truncated || self.tree.nodes.len() >= max_nodes))
        {
            return false;
        }
        let before = self.reply.body();
        before.signature() == body.signature()
            && before.data().context() == body.data().context()
            && before.data().bytes() == body.data().bytes()
    }
}

struct CachedActions {
    role: u32,
    name: Box<str>,
    states: [u32; 2],
    interfaces: Interfaces,
    names: Vec<String>,
}

impl CachedActions {
    fn new(item: &Item<'_>, names: Vec<String>) -> Self {
        Self {
            role: item.role,
            name: item.name.into(),
            states: item.states,
            interfaces: item.interfaces,
            names,
        }
    }

    fn matches(&self, item: &Item<'_>) -> bool {
        self.role == item.role
            && self.name.as_ref() == item.name
            && self.states == item.states
            && self.interfaces == item.interfaces
    }
}

async fn value_of(
    bus: &Bus,
    target: &AtspiRef,
    read: bool,
    interfaces: Interfaces,
    role: &str,
) -> Option<String> {
    if !read {
        return None;
    }
    let numeric = interfaces.has(Interfaces::VALUE);
    if numeric
        && matches!(
            role,
            "slider" | "scrollbar" | "progressindicator" | "levelindicator"
        )
    {
        return number_of(bus, target).await;
    }
    if interfaces.has(Interfaces::TEXT) {
        if let Some(text) = text_of(bus, target).await {
            return Some(text);
        }
    }
    if numeric {
        return number_of(bus, target).await;
    }
    None
}

impl Bus {
    pub(in crate::backend::linux) async fn read_node_async(
        &self,
        target: &AtspiRef,
        opts: ReadOpts,
    ) -> BackendResult<NodeInfo> {
        let ctx = "reading an element";
        // Fetch the interfaces with the identity if they will be needed
        // regardless of the role. Otherwise ask only if the role carries a value.
        let early_interfaces = opts.actions || opts.value == ValueRead::Always;
        let Core {
            name,
            role_name,
            words,
            interfaces,
        } = self
            .core_async(target, early_interfaces)
            .await
            .map_err(|e| backend_error(&e, ctx))?;
        let role = normalize_atspi_role(&role_name, state::has(&words, state::MULTI_LINE));
        let mut info = node_info(role, name, &role_name, &words);
        let read_value = wants_value(&info, opts.value);
        let interfaces = match interfaces {
            Some(reply) => Some(reply),
            None if read_value => Some(
                self.interface_reply(target)
                    .await
                    .map_err(|e| backend_error(&e, ctx))?,
            ),
            None => None,
        };
        let interfaces = match interfaces {
            Some(reply) => reply
                .body()
                .deserialize::<Interfaces>()
                .map_err(|e| backend_error(&e, ctx))?,
            None => Interfaces::default(),
        };
        (info.value, info.actions) = zip(
            value_of(self, target, read_value, interfaces, &info.role),
            async {
                if opts.actions && interfaces.has(Interfaces::ACTION) {
                    self.actions_async(target)
                        .await
                        .map(|actions| actions.names)
                        .unwrap_or_default()
                } else {
                    Vec::new()
                }
            },
        )
        .await;
        Ok(info)
    }

    pub(in crate::backend::linux) fn read_nodes(
        &self,
        reads: &[(AtspiRef, ReadOpts)],
    ) -> Vec<BackendResult<NodeInfo>> {
        block_on(join_all(
            reads
                .iter()
                .map(|(target, opts)| self.read_node_async(target, *opts)),
        ))
    }

    pub(in crate::backend::linux) fn read_nodes_before(
        &self,
        reads: &[(AtspiRef, ReadOpts)],
        deadline: Instant,
    ) -> Vec<BackendResult<NodeInfo>> {
        block_on(join_all_before(
            reads
                .iter()
                .map(|(target, opts)| self.read_node_async(target, *opts)),
            deadline,
            || Err(walk_timeout()),
        ))
    }

    async fn child_count(&self, target: &AtspiRef) -> super::BusResult<Option<usize>> {
        let value = self
            .get_property_async(target, IFACE_ACCESSIBLE, "ChildCount")
            .await?;
        Ok(value_i32(&value).and_then(|n| usize::try_from(n).ok()))
    }

    fn supports_indexed_children(&self, target: &AtspiRef, deadline: Instant) -> bool {
        // Only unique bus names keep identifying the same toolkit for this connection.
        if !target.bus.starts_with(':') {
            return false;
        }
        if let Some((_, supported)) = self
            .indexed_children_toolkit
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(bus, _)| *bus == target.bus)
        {
            return *supported;
        }
        let root = AtspiRef::new(&target.bus, ROOT_PATH).on_bus(self.epoch);
        let deadline = deadline.min(Instant::now() + super::ENUM_TIMEOUT);
        let Some(Ok(value)) = block_on(before(
            deadline,
            self.get_property_async(&root, IFACE_APPLICATION, "ToolkitName"),
        )) else {
            return false;
        };
        let supported =
            value_string(&value).is_some_and(|name| matches!(name.as_str(), "GTK" | "Qt"));
        *self.indexed_children_toolkit.lock().unwrap() = Some((target.bus.clone(), supported));
        supported
    }

    async fn indexed_child(&self, target: &AtspiRef, index: usize) -> super::BusResult<AtspiRef> {
        let reply = self
            .call_async(
                target,
                IFACE_ACCESSIBLE,
                "GetChildAtIndex",
                &(index as i32,),
            )
            .await?;
        let body = reply.body();
        let (bus, path): (&str, ObjectPath<'_>) = body.deserialize()?;
        Ok(AtspiRef::new(bus, path.as_str()).on_bus(self.epoch))
    }

    async fn indexed_prefix(&self, target: &AtspiRef, limit: usize) -> Option<Children<AtspiRef>> {
        // GTK and Qt can build thousands of accessible objects in GetChildren,
        // even when the consumer will only visit a small prefix.
        let total = self.child_count(target).await.ok()??;
        if total == 0 {
            return Some(Children {
                items: Vec::new(),
                total,
            });
        }
        if total < 1024 || limit > total / 3 {
            return None;
        }
        let mut items = Vec::with_capacity(limit);
        let mut seen = HashSet::with_capacity(limit);
        for start in (0..limit).step_by(LinuxBackend::BATCH) {
            let end = (start + LinuxBackend::BATCH).min(limit);
            let rows = join_all((start..end).map(|index| self.indexed_child(target, index))).await;
            for row in rows {
                let el = row.ok()?;
                if el.bus.is_empty()
                    || el.path.as_ref() == "/org/a11y/atspi/null"
                    || !seen.insert(el.clone())
                {
                    return None;
                }
                items.push(el);
            }
        }
        (self.child_count(target).await.ok()? == Some(total)).then_some(Children { items, total })
    }

    pub(in crate::backend::linux) async fn limited_children_async(
        &self,
        target: &AtspiRef,
        limit: usize,
    ) -> BackendResult<Children<AtspiRef>> {
        if limit == 0 {
            let count = self
                .get_property_async(target, IFACE_ACCESSIBLE, "ChildCount")
                .await
                .map_err(|e| backend_error(&e, "counting children"))?;
            return Ok(Children {
                items: Vec::new(),
                total: value_i32(&count).unwrap_or(0).max(0) as usize,
            });
        }
        let mut items = self
            .children_async(target)
            .await
            .map_err(|e| backend_error(&e, "listing children"))?;
        let total = items.len();
        items.truncate(limit);
        Ok(Children { items, total })
    }

    pub(in crate::backend::linux) fn limited_children_many(
        &self,
        targets: &[AtspiRef],
        limit: usize,
    ) -> Vec<BackendResult<Children<AtspiRef>>> {
        block_on(join_all(
            targets
                .iter()
                .map(|target| self.limited_children_async(target, limit)),
        ))
    }

    pub(in crate::backend::linux) fn children_before(
        &self,
        targets: &[AtspiRef],
        limit: usize,
        deadline: Instant,
    ) -> Vec<BackendResult<Children<AtspiRef>>> {
        let indexed = (1..=1600).contains(&limit)
            && targets.first().is_some_and(|first| {
                targets.iter().all(|target| target.bus == first.bus)
                    && self.supports_indexed_children(first, deadline)
            });
        block_on(join_all_before(
            targets.iter().map(|target| async move {
                if indexed {
                    if let Some(prefix) = self.indexed_prefix(target, limit).await {
                        return Ok(prefix);
                    }
                }
                self.limited_children_async(target, limit).await
            }),
            deadline,
            || Err(walk_timeout()),
        ))
    }

    pub(in crate::backend::linux) fn bulk_tree(
        &self,
        root: &AtspiRef,
        max_depth: usize,
        max_nodes: usize,
        opts: ReadOpts,
        deadline: Instant,
    ) -> Option<Tree<AtspiRef>> {
        let started = Instant::now();
        let wide_observe = opts.actions && max_nodes >= 1_024;
        if wide_observe
            && self
                .snapshot_cache
                .slow_miss
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|miss| {
                    started < miss.retry_at
                        && miss.root == *root
                        && miss.max_depth == max_depth
                        && miss.max_nodes == max_nodes
                })
        {
            return None;
        }
        let reply = block_on(before(deadline, self.cache_items_async(root)))?.ok()?;
        let body = reply.body();
        let slot_index = usize::from(opts.actions);
        let cached = {
            let mut slots = self.snapshot_cache.decoded.lock().unwrap();
            let slot = &mut slots[slot_index];
            if slot
                .as_ref()
                .is_some_and(|cached| cached.matches(root, &body, max_depth, max_nodes))
            {
                slot.take()
            } else {
                None
            }
        };
        let mut live_children = Vec::new();
        if let Some(mut cached) = cached {
            let same_order = cached.live_children.iter().all(|(parent, previous)| {
                let Some(Ok(now)) = block_on(before(deadline, self.children_async(parent))) else {
                    return false;
                };
                let equal = previous == &now;
                live_children.push((parent.clone(), now));
                equal
            });
            if same_order {
                let mut tree = cached.tree.clone();
                cached.reply = reply;
                self.snapshot_values(&mut tree, opts.value, &cached.interfaces, deadline);
                tree.truncated |= Instant::now() >= deadline;
                self.snapshot_cache.decoded.lock().unwrap()[slot_index] = Some(cached);
                return Some(tree);
            }
        }
        let items = items_of(&body)?;
        let Some((mut tree, order)) = snapshot(&items, root, max_depth, max_nodes, &mut |parent| {
            if let Some((_, known)) = live_children.iter().find(|(known, _)| known == parent) {
                return Some(known.clone());
            }
            let children = block_on(before(deadline, self.children_async(parent)))?.ok()?;
            live_children.push((parent.clone(), children.clone()));
            Some(children)
        }) else {
            let now = Instant::now();
            // A rejected large cache reply can itself cost hundreds of
            // milliseconds. Read live until the next bounded cache probe.
            if wide_observe && now - started >= Duration::from_millis(50) {
                *self.snapshot_cache.slow_miss.lock().unwrap() = Some(SlowMiss {
                    root: root.clone(),
                    max_depth,
                    max_nodes,
                    retry_at: now + Duration::from_secs(5),
                });
            }
            return None;
        };
        let interfaces: Vec<_> = order
            .iter()
            .map(|&idx| items[idx as usize].interfaces)
            .collect();
        let mut complete = true;
        if opts.actions {
            let mut requests = tree.nodes.iter_mut().zip(order).filter_map(|(node, idx)| {
                let item = &items[idx as usize];
                if !item.interfaces.has(Interfaces::ACTION) {
                    return None;
                }
                if let Some(names) = self.action_cache.get(&node.element, item) {
                    node.info.actions = names;
                    return None;
                }
                Some(async move {
                    let Ok(actions) = self.actions_async(&node.element).await else {
                        return false;
                    };
                    self.action_cache
                        .insert(&node.element, item, actions.names.clone());
                    node.info.actions = actions.names;
                    true
                })
            });
            let mut unique = Vec::with_capacity(LinuxBackend::BATCH);
            loop {
                unique.extend(requests.by_ref().take(LinuxBackend::BATCH));
                if unique.is_empty() {
                    break;
                }
                complete &= block_on(join_all_before(unique.drain(..), deadline, || false))
                    .into_iter()
                    .all(|ok| ok);
                if Instant::now() >= deadline {
                    complete = false;
                    break;
                }
            }
        }
        // A temporarily failed action read must not become permanent.
        if complete && body.data().bytes().len() <= MAX_SNAPSHOT_BYTES {
            let cached = Decoded {
                reply,
                max_depth,
                max_nodes,
                tree: tree.clone(),
                interfaces: interfaces.clone(),
                live_children,
            };
            self.snapshot_cache.decoded.lock().unwrap()[slot_index] = Some(cached);
        }
        self.snapshot_values(&mut tree, opts.value, &interfaces, deadline);
        tree.truncated |= Instant::now() >= deadline;
        Some(tree)
    }

    fn snapshot_values(
        &self,
        tree: &mut Tree<AtspiRef>,
        read: ValueRead,
        interfaces: &[Interfaces],
        deadline: Instant,
    ) {
        let mut requests = tree
            .nodes
            .iter_mut()
            .zip(interfaces)
            .filter_map(|(node, &ifaces)| {
                let read_value = wants_value(&node.info, read)
                    && (ifaces.has(Interfaces::TEXT) || ifaces.has(Interfaces::VALUE));
                let verify = if node.info.secure {
                    None
                } else {
                    match node.info.role.as_str() {
                        "textfield" | "textarea" if ifaces.has(Interfaces::TEXT) => Some("text"),
                        "listitem"
                            if ifaces.has(Interfaces::EDITABLE_TEXT)
                                && super::secure::gtk_list_item(&node.element, "list item") =>
                        {
                            Some("list item")
                        }
                        _ => None,
                    }
                };
                (verify.is_some() || read_value).then_some(async move {
                    if let Some(role) = verify {
                        match self.secure_role(&node.element, role).await {
                            Ok(true) => {
                                node.info.secure = true;
                                node.info.role = "securetextfield".into();
                                return true;
                            }
                            Ok(false) => (),
                            Err(_) => return false,
                        }
                    }
                    if read_value {
                        node.info.value =
                            value_of(self, &node.element, true, ifaces, &node.info.role).await;
                    }
                    true
                })
            });
        let mut batch = Vec::new();
        loop {
            batch.extend(requests.by_ref().take(LinuxBackend::BATCH));
            if batch.is_empty() {
                return;
            }
            tree.truncated |= block_on(join_all_before(batch.drain(..), deadline, || false))
                .into_iter()
                .any(|ok| !ok);
            if Instant::now() >= deadline {
                break;
            }
        }
    }
}

fn walk_timeout() -> crate::backend::BackendError {
    crate::backend::BackendError::failed("the accessibility walk exceeded its deadline")
}

/// The cache items of a `GetItems` reply body, only when the message
/// signature is exactly the one [`Item`] reads; any other wire shape is
/// refused instead of being decoded as if it matched.
fn items_of(body: &Body) -> Option<Vec<Item<'_>>> {
    if body.signature() != <Vec<Item<'_>> as Type>::SIGNATURE {
        return None;
    }
    body.deserialize_unchecked().ok()
}

/// States that make a cached node differ from, or not stand for, a live one.
const REFUSED_STATES: [u32; 4] = [
    state::DEFUNCT,
    state::STALE,
    state::TRANSIENT,
    state::MANAGES_DESCENDANTS,
];

fn cached_node(
    item: &Item<'_>,
    root: &AtspiRef,
    depth: usize,
    roles: &mut Roles,
) -> Option<TreeNode<AtspiRef>> {
    if item.app_bus != &*root.bus || REFUSED_STATES.iter().any(|&s| state::has(&item.states, s)) {
        return None;
    }
    let multi_line = state::has(&item.states, state::MULTI_LINE);
    let role = roles.get(item.role, multi_line)?.to_string();
    Some(TreeNode {
        element: AtspiRef {
            bus: root.bus.clone(),
            path: item.path.into(),
            epoch: root.epoch,
        },
        info: node_info(role, Some(item.name), role_name(item.role)?, &item.states),
        depth,
        children: Vec::new(),
        hidden_children: 0,
    })
}

/// Rebuilds the tree below `root` and records which cache row each node came from.
fn snapshot(
    items: &[Item<'_>],
    root: &AtspiRef,
    max_depth: usize,
    max_nodes: usize,
    children: &mut dyn FnMut(&AtspiRef) -> Option<Vec<AtspiRef>>,
) -> Option<(Tree<AtspiRef>, Vec<u32>)> {
    let n = items.len();
    if n >= NONE as usize {
        return None;
    }

    // Every object of the answer belongs to the application owning `root`, and
    // a path names one object only.
    let mut by_path: HashMap<&str, u32> = HashMap::with_capacity(n);
    for (i, it) in items.iter().enumerate() {
        if it.bus != &*root.bus || it.path.is_empty() || it.path == NULL_PATH {
            return None;
        }
        if by_path.insert(it.path, i as u32).is_some() {
            return None;
        }
    }
    let root_idx = *by_path.get(&*root.path)?;

    // Children per parent, counted first so that one flat table holds them all.
    let mut parents = vec![NONE; n];
    let mut starts = vec![0u32; n + 1];
    for (i, it) in items.iter().enumerate() {
        if it.parent_bus == &*root.bus {
            if let Some(&p) = by_path.get(it.parent_path) {
                parents[i] = p;
                starts[p as usize + 1] += 1;
            }
        }
    }
    for i in 0..n {
        starts[i + 1] += starts[i];
    }
    // `starts[p]..starts[p + 1]` is the slot range of parent `p`; slots are
    // addressed by the child's index in its parent. A child with index `-1` is
    // only counted (`unordered`). An index outside the range, below `-1` or
    // taken twice leaves a child without a slot, which the walk below notices
    // by comparing the filled slots with the children it expects.
    let mut slots = vec![NONE; starts[n] as usize];
    let mut unordered = vec![0u32; n];
    for (i, it) in items.iter().enumerate() {
        let p = parents[i];
        if p == NONE {
            continue;
        }
        if it.index == -1 {
            unordered[p as usize] += 1;
            continue;
        }
        if it.index < 0 {
            continue;
        }
        let (lo, hi) = (starts[p as usize], starts[p as usize + 1]);
        let k = it.index as u32;
        if k < hi - lo {
            let slot = &mut slots[(lo + k) as usize];
            if *slot == NONE {
                *slot = i as u32;
            }
        }
    }

    let mut roles = Roles::new();
    let mut seen = vec![false; n];
    let capacity = n.min(max_nodes.max(1));
    let mut order = Vec::with_capacity(capacity);
    let mut nodes = Vec::with_capacity(capacity);
    order.push(root_idx);
    nodes.push(cached_node(&items[root_idx as usize], root, 0, &mut roles)?);
    seen[root_idx as usize] = true;
    let mut truncated = false;
    let mut head = 0;
    let mut live_parents = 0;
    while head < nodes.len() {
        let i = order[head] as usize;
        let depth = nodes[head].depth;
        if depth >= max_depth {
            nodes[head].hidden_children = items[i].child_count.try_into().ok()?;
            head += 1;
            continue;
        }
        let remaining = max_nodes.saturating_sub(nodes.len());
        if remaining == 0 {
            truncated = true;
            break;
        }

        let (lo, hi) = (starts[i] as usize, starts[i + 1] as usize);
        let count = usize::try_from(items[i].child_count).ok()?;
        let take = count.min(remaining);
        let slots = &mut slots[lo..hi];
        let loose = unordered[i] as usize;
        if count > slots.len() {
            // GTK4 adds rows as objects are requested. A strictly ordered
            // prefix can answer a capped observation, never a full walk.
            if loose != 0 || slots.get(..take)?.contains(&NONE) {
                return None;
            }
        } else if count != slots.len()
            || slots.iter().filter(|&&c| c != NONE).count() + loose != count
        {
            return None;
        }
        if loose != 0 {
            if live_parents == MAX_LIVE_PARENTS || count > remaining {
                return None;
            }
            live_parents += 1;
            let live = children(&nodes[head].element)?;
            if live.len() != count {
                return None;
            }
            for (k, child) in live.iter().enumerate() {
                if child.bus != root.bus {
                    return None;
                }
                let c = *by_path.get(&*child.path)?;
                let cached = &items[c as usize];
                let ordered_elsewhere = cached.index != -1 && cached.index != k as i32;
                if parents[c as usize] != i as u32 || ordered_elsewhere {
                    return None;
                }
                slots[k] = c;
            }
        }
        let first = nodes.len();
        nodes[head].hidden_children = count - take;
        nodes[head].children = (first..first + take).collect();
        truncated |= take < count;
        for &c in &slots[..take] {
            if std::mem::replace(&mut seen[c as usize], true) {
                return None;
            }
            order.push(c);
            nodes.push(cached_node(
                &items[c as usize],
                root,
                depth + 1,
                &mut roles,
            )?);
        }
        head += 1;
    }
    Some((
        Tree {
            nodes,
            truncated,
            stopped: false,
        },
        order,
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::super::CACHE_PATH;
    use super::*;
    use crate::backend::{Check, States};
    use zbus::zvariant::{serialized::Context, to_bytes, Endian};

    const BUS: &str = ":1.7";
    const APP: &str = "/org/a11y/atspi/accessible/root";

    /// `snapshot` with no live child list available.
    fn snapshot(
        items: &[Item<'_>],
        root: &AtspiRef,
        max_nodes: usize,
    ) -> Option<Vec<TreeNode<AtspiRef>>> {
        super::snapshot(items, root, usize::MAX, max_nodes, &mut |_| None)
            .map(|(tree, _)| tree.nodes)
    }

    /// `snapshot` with a live child list per path; counts the calls.
    fn with_live(
        items: &[Item<'_>],
        root: &AtspiRef,
        live: &[(&str, Vec<&str>)],
        calls: &mut Vec<String>,
    ) -> Option<Vec<TreeNode<AtspiRef>>> {
        super::snapshot(items, root, usize::MAX, 100, &mut |p| {
            calls.push(p.path.to_string());
            live.iter()
                .find(|(path, _)| *path == &*p.path)
                .map(|(_, kids)| kids.iter().map(|k| AtspiRef::new(BUS, k)).collect())
        })
        .map(|(tree, _)| tree.nodes)
    }

    fn item<'a>(
        path: &'a str,
        parent: &'a str,
        index: i32,
        child_count: i32,
        role: u32,
        name: &'a str,
    ) -> Item<'a> {
        Item {
            bus: BUS,
            path,
            app_bus: BUS,
            parent_bus: BUS,
            parent_path: parent,
            index,
            child_count,
            name,
            role,
            states: [0; 2],
            interfaces: Interfaces::default(),
        }
    }

    /// Application root, two windows, buttons and a label below the first.
    ///
    /// ```text
    /// app
    /// |- /w1 (frame)
    /// |  |- /w1/a (push button "OK")
    /// |  `- /w1/b (panel)
    /// |     `- /w1/b/c (label, blank name)
    /// `- /w2 (frame)
    ///    `- /w2/a (push button "Other")
    /// ```
    fn app<'a>() -> Vec<Item<'a>> {
        vec![
            item(APP, "/registry", 0, 2, 75, "app"),
            item("/w2/a", "/w2", 0, 0, 43, "Other"),
            item("/w1/b/c", "/w1/b", 0, 0, 29, "  "),
            item("/w1", APP, 0, 2, 23, "One"),
            item("/w1/b", "/w1", 1, 1, 39, ""),
            item("/w2", APP, 1, 1, 23, "Two"),
            item("/w1/a", "/w1", 0, 0, 43, "OK"),
        ]
    }

    fn root(path: &str) -> AtspiRef {
        AtspiRef::new(BUS, path)
    }

    fn paths(snap: &[TreeNode<AtspiRef>]) -> Vec<&str> {
        snap.iter().map(|node| &*node.element.path).collect()
    }

    #[test]
    fn window_below_the_app_is_listed_breadth_first_with_normalized_identity() {
        let items = app();
        let snap = snapshot(&items, &root("/w1"), 100).unwrap();
        assert_eq!(paths(&snap), ["/w1", "/w1/a", "/w1/b", "/w1/b/c"]);
        let ident: Vec<_> = snap
            .iter()
            .map(|node| (node.info.role.as_str(), node.info.name.as_deref()))
            .collect();
        assert_eq!(
            ident,
            [
                ("window", Some("One")),
                ("button", Some("OK")),
                ("group", None),
                ("statictext", None),
            ]
        );
        assert!(snap.iter().all(|node| &*node.element.bus == BUS));

        let other = snapshot(&items, &root("/w2"), 100).unwrap();
        assert_eq!(paths(&other), ["/w2", "/w2/a"]);
    }

    #[derive(Debug, PartialEq, Eq)]
    struct WalkNode<'a> {
        path: &'a str,
        depth: usize,
        children: Vec<usize>,
        hidden: usize,
    }

    fn reference_walk<'a>(
        items: &[Item<'a>],
        root_path: &'a str,
        max_depth: usize,
        max_nodes: usize,
    ) -> (Vec<WalkNode<'a>>, bool) {
        let mut nodes = vec![WalkNode {
            path: root_path,
            depth: 0,
            children: Vec::new(),
            hidden: 0,
        }];
        let mut queue = VecDeque::from([0]);
        let mut truncated = false;
        while let Some(idx) = queue.pop_front() {
            let parent = &nodes[idx];
            if parent.depth >= max_depth {
                let item = items.iter().find(|item| item.path == parent.path).unwrap();
                nodes[idx].hidden = item.child_count as usize;
                continue;
            }
            let remaining = max_nodes.saturating_sub(nodes.len());
            if remaining == 0 {
                truncated = true;
                break;
            }
            let mut children: Vec<_> = items
                .iter()
                .filter(|item| item.parent_path == parent.path)
                .collect();
            children.sort_unstable_by_key(|item| item.index);
            let depth = parent.depth + 1;
            if children.len() > remaining {
                nodes[idx].hidden = children.len() - remaining;
                truncated = true;
            }
            for child in children.into_iter().take(remaining) {
                let next = nodes.len();
                nodes.push(WalkNode {
                    path: child.path,
                    depth,
                    children: Vec::new(),
                    hidden: 0,
                });
                nodes[idx].children.push(next);
                queue.push_back(next);
            }
        }
        (nodes, truncated)
    }

    #[test]
    fn depth_and_node_limits_match_the_element_walk() {
        let items = app();
        for path in [APP, "/w1", "/w2", "/w2/a"] {
            for depth in 0..=5 {
                for limit in 0..=items.len() + 1 {
                    let (tree, _) =
                        super::snapshot(&items, &root(path), depth, limit, &mut |_| None).unwrap();
                    let actual: Vec<_> = tree
                        .nodes
                        .iter()
                        .map(|node| WalkNode {
                            path: &node.element.path,
                            depth: node.depth,
                            children: node.children.clone(),
                            hidden: node.hidden_children,
                        })
                        .collect();
                    assert_eq!(
                        (actual, tree.truncated),
                        reference_walk(&items, path, depth, limit),
                        "{path}, depth {depth}, node limit {limit}",
                    );
                    assert!(!tree.stopped);
                }
            }
        }
    }

    #[test]
    fn limits_do_not_read_children_of_unexpanded_nodes() {
        let mut items = app();
        items[2].role = 0;
        items[2].index = 4;
        for (depth, limit) in [(1, 100), (100, 3)] {
            let (tree, _) = super::snapshot(&items, &root("/w1"), depth, limit, &mut |_| {
                panic!("must not read the hidden list")
            })
            .unwrap();
            assert_eq!(paths(&tree.nodes), ["/w1", "/w1/a", "/w1/b"]);
        }

        // The node limit omits the second child at 2, but at 3 it is already
        // read when the queue starts expanding children of the root.
        items[4].role = 0;
        assert!(snapshot(&items, &root("/w1"), 2).is_some());
        assert!(snapshot(&items, &root("/w1"), 3).is_none());
    }

    #[test]
    fn a_cached_prefix_must_cover_every_requested_child() {
        let mut items = vec![
            item("/w", "/app", 0, 4, 23, "Window"),
            item("/w/first", "/w", 0, 0, 43, "First"),
            item("/w/second", "/w", 1, 0, 43, "Second"),
        ];
        let (tree, _) = super::snapshot(&items, &root("/w"), 10, 3, &mut |_| {
            panic!("an ordered prefix does not need a second child list")
        })
        .unwrap();
        assert_eq!(paths(&tree.nodes), ["/w", "/w/first", "/w/second"]);
        assert_eq!(tree.nodes[0].hidden_children, 2);
        assert!(tree.truncated);
        assert!(snapshot(&items, &root("/w"), 5).is_none());
        items[2].index = 3;
        assert!(snapshot(&items, &root("/w"), 3).is_none());
    }

    #[test]
    fn multi_line_text_is_a_text_area() {
        let mut items = app();
        items[1] = item("/w2/a", "/w2", 0, 0, 61, "Notes");
        assert_eq!(
            snapshot(&items, &root("/w2"), 10).unwrap()[1].info.role,
            "textfield"
        );
        items[1].states[0] = 1 << state::MULTI_LINE;
        assert_eq!(
            snapshot(&items, &root("/w2"), 10).unwrap()[1].info.role,
            "textarea"
        );
        // A multi-line flag never changes other roles.
        items[1].role = 43;
        assert_eq!(
            snapshot(&items, &root("/w2"), 10).unwrap()[1].info.role,
            "button"
        );
    }

    #[test]
    fn role_numbers_follow_the_public_atspi_enum() {
        let table = [
            (7, "checkbox"),
            (16, "dialog"),
            (23, "window"),
            (29, "statictext"),
            (40, "securetextfield"),
            (39, "group"),
            (43, "button"),
            (44, "radiobutton"),
            (62, "togglebutton"),
            (69, "window"),
            (75, "application"),
            (79, "textfield"),
            (116, "statictext"),
            (130, "switch"),
        ];
        let mut roles = Roles::new();
        for (number, expected) in table {
            assert_eq!(roles.get(number, false), Some(expected), "role {number}");
        }
        assert_eq!(roles.get(61, false), Some("textfield"));
        assert_eq!(roles.get(61, true), Some("textarea"));
        for refused in [0, 21, 67, 70, 131, 1000, u32::MAX] {
            assert_eq!(roles.get(refused, false), None, "role {refused}");
        }
        // Every other role is known and agrees with the shared normalization.
        for number in (1..131u32).filter(|n| ![21, 67, 70].contains(n)) {
            let name = ROLE_NAMES[number as usize];
            assert!(!name.is_empty(), "role {number}");
            assert_eq!(
                roles.get(number, false).unwrap(),
                normalize_atspi_role(name, false)
            );
        }
    }

    #[test]
    fn an_unknown_role_anywhere_in_the_window_refuses_the_snapshot() {
        for role in [0, 21, 67, 70, 131] {
            let mut items = app();
            items[2].role = role;
            assert!(snapshot(&items, &root("/w1"), 100).is_none(), "role {role}");
            // The other window is unaffected.
            assert!(snapshot(&items, &root("/w2"), 100).is_some());
        }
    }

    #[test]
    fn incomplete_or_inconsistent_children_refuse_the_snapshot() {
        // A child is missing from the answer.
        let mut items = app();
        items.retain(|i| i.path != "/w1/a");
        assert!(snapshot(&items, &root("/w1"), 100).is_none());

        // The parent announces more children than the cache holds.
        let mut items = app();
        items[3].child_count = 3;
        assert!(snapshot(&items, &root("/w1"), 100).is_none());

        // ... or fewer.
        let mut items = app();
        items[3].child_count = 1;
        assert!(snapshot(&items, &root("/w1"), 100).is_none());

        // A negative count.
        let mut items = app();
        items[2].child_count = -1;
        assert!(snapshot(&items, &root("/w1"), 100).is_none());

        // Two children claim the same index.
        let mut items = app();
        items[6].index = 1;
        assert!(snapshot(&items, &root("/w1"), 100).is_none());

        // An index past the end, and a negative one.
        let mut items = app();
        items[6].index = 2;
        assert!(snapshot(&items, &root("/w1"), 100).is_none());
        items[6].index = -1;
        assert!(snapshot(&items, &root("/w1"), 100).is_none());
    }

    /// A GTK 3 scroll pane: the viewport has index 0, both scroll bars `-1`.
    fn scrolled<'a>() -> Vec<Item<'a>> {
        vec![
            item("/w", "/registry", 0, 1, 23, "Win"),
            item("/w/sp", "/w", 0, 3, 49, ""),
            item("/w/sp/h", "/w/sp", -1, 0, 48, ""),
            item("/w/sp/v", "/w/sp", -1, 0, 48, ""),
            item("/w/sp/vp", "/w/sp", 0, 0, 68, ""),
        ]
    }

    #[test]
    fn two_gtk_scroll_bars_take_their_order_from_the_live_child_list() {
        let items = scrolled();
        let live = [("/w/sp", vec!["/w/sp/vp", "/w/sp/v", "/w/sp/h"])];
        let mut calls = Vec::new();
        let snap = with_live(&items, &root("/w"), &live, &mut calls).unwrap();
        assert_eq!(
            paths(&snap),
            ["/w", "/w/sp", "/w/sp/vp", "/w/sp/v", "/w/sp/h"]
        );
        assert_eq!(snap[3].info.role, "scrollbar");
        // Only the parent with an unordered child is read, once.
        assert_eq!(calls, ["/w/sp"]);

        let live = [("/w/sp", vec!["/w/sp/vp", "/w/sp/h", "/w/sp/v"])];
        let snap = with_live(&items, &root("/w"), &live, &mut Vec::new()).unwrap();
        assert_eq!(paths(&snap)[3..], ["/w/sp/h", "/w/sp/v"]);

        // Without a usable live list the snapshot is refused, not guessed.
        assert!(snapshot(&items, &root("/w"), 100).is_none());
    }

    #[test]
    fn ordered_windows_never_read_the_live_child_list() {
        let mut calls = Vec::new();
        assert!(with_live(&app(), &root("/w1"), &[], &mut calls).is_some());
        assert!(calls.is_empty());
        // A window that does not reach the unordered parent does not read it.
        let mut items = scrolled();
        items.push(item("/o", "/registry", 1, 0, 23, "Other"));
        assert!(with_live(&items, &root("/o"), &[], &mut calls).is_some());
        assert!(calls.is_empty());
    }

    #[test]
    fn live_child_lists_are_bounded_per_snapshot_and_by_the_node_limit() {
        // A window with `n` scroll panes, each with one unordered child.
        let paths: Vec<(String, String)> = (0..5)
            .map(|i| (format!("/w/p{i}"), format!("/w/p{i}/c")))
            .collect();
        let build = |n: usize| {
            let mut items = vec![item("/w", "/registry", 0, n as i32, 23, "Win")];
            for (i, (p, c)) in paths.iter().take(n).enumerate() {
                items.push(item(p, "/w", i as i32, 1, 49, ""));
                items.push(item(c, p, -1, 0, 48, ""));
            }
            items
        };
        let run = |items: &[Item<'_>], max_nodes: usize, calls: &mut Vec<String>| {
            super::snapshot(items, &root("/w"), usize::MAX, max_nodes, &mut |p| {
                calls.push(p.path.to_string());
                let (_, c) = paths.iter().find(|(path, _)| *path == *p.path)?;
                Some(vec![AtspiRef::new(BUS, c)])
            })
            .map(|(tree, _)| tree.nodes)
        };

        // Four parents are read; the fifth is refused without another call.
        let mut calls = Vec::new();
        assert_eq!(run(&build(4), 100, &mut calls).unwrap().len(), 9);
        assert_eq!(calls.len(), 4);
        let mut calls = Vec::new();
        assert!(run(&build(5), 100, &mut calls).is_none());
        assert_eq!(calls.len(), 4);

        // Children that would exceed the node limit are refused before the
        // call; the exact limit still passes.
        let items = scrolled();
        let mut calls = Vec::new();
        let live = |calls: &mut Vec<String>, max_nodes| {
            super::snapshot(&items, &root("/w"), usize::MAX, max_nodes, &mut |p| {
                calls.push(p.path.to_string());
                Some(
                    ["/w/sp/vp", "/w/sp/v", "/w/sp/h"]
                        .iter()
                        .map(|k| AtspiRef::new(BUS, k))
                        .collect(),
                )
            })
        };
        assert!(live(&mut calls, 4).is_none());
        assert!(calls.is_empty());
        assert_eq!(live(&mut calls, 5).unwrap().0.nodes.len(), 5);
        assert_eq!(calls, ["/w/sp"]);
    }

    #[test]
    fn a_live_child_list_that_disagrees_refuses_the_snapshot() {
        let items = scrolled();
        let refuse = |kids: Vec<&str>| {
            with_live(&items, &root("/w"), &[("/w/sp", kids)], &mut Vec::new()).is_none()
        };
        // Contradicts the viewport's cached index.
        assert!(refuse(vec!["/w/sp/h", "/w/sp/vp", "/w/sp/v"]));
        assert!(refuse(vec!["/w/sp/h", "/w/sp/v", "/w/sp/vp"]));
        // A child is missing, repeated, extra or foreign.
        assert!(refuse(vec!["/w/sp/vp", "/w/sp/h"]));
        assert!(refuse(vec!["/w/sp/vp", "/w/sp/h", "/w/sp/h"]));
        assert!(refuse(vec!["/w/sp/vp", "/w/sp/h", "/w/sp/v", "/w/sp/x"]));
        assert!(refuse(vec!["/w/sp/vp", "/w/sp/h", "/x"]));
        // A cached node of another parent, and the parent itself.
        assert!(refuse(vec!["/w/sp/vp", "/w/sp/h", "/w"]));
        assert!(refuse(vec!["/w/sp/vp", "/w/sp/h", "/w/sp"]));
        // The call failed, or answers for another application.
        assert!(with_live(&items, &root("/w"), &[], &mut Vec::new()).is_none());
        let foreign = super::snapshot(&items, &root("/w"), usize::MAX, 100, &mut |_| {
            Some(vec![
                AtspiRef::new(BUS, "/w/sp/vp"),
                AtspiRef::new(BUS, "/w/sp/h"),
                AtspiRef::new(":1.8", "/w/sp/v"),
            ])
        });
        assert!(foreign.is_none());
    }

    #[test]
    fn other_incomplete_indexes_stay_refused_even_with_a_live_list() {
        let live = [("/w/sp", vec!["/w/sp/vp", "/w/sp/v", "/w/sp/h"])];
        let refuse =
            |items: &[Item<'_>]| with_live(items, &root("/w"), &live, &mut Vec::new()).is_none();
        // Another negative index, an index past the end, a repeated index.
        let mut items = scrolled();
        items[2].index = -2;
        assert!(refuse(&items));
        let mut items = scrolled();
        items[4].index = 3;
        assert!(refuse(&items));
        let mut items = scrolled();
        items[2].index = 0;
        assert!(refuse(&items));
        // A child count that does not match, a missing child.
        let mut items = scrolled();
        items[1].child_count = 2;
        assert!(refuse(&items));
        let mut items = scrolled();
        items.remove(3);
        assert!(refuse(&items));
        // An index that agrees with the live list is accepted.
        let mut items = scrolled();
        items[3].index = 1;
        assert!(!refuse(&items));
        items[3].index = 2;
        assert!(refuse(&items));
    }

    #[test]
    fn unstable_node_states_refuse_the_snapshot() {
        for bit in [
            state::DEFUNCT,
            state::STALE,
            state::TRANSIENT,
            state::MANAGES_DESCENDANTS,
        ] {
            // The root, a middle node and a leaf of the window.
            for at in [3, 4, 6] {
                let mut items = app();
                items[at].states[0] = 1 << bit;
                assert!(snapshot(&items, &root("/w1"), 100).is_none(), "{bit} {at}");
            }
            // Outside the window it does not matter.
            let mut items = app();
            items[1].states[0] = 1 << bit;
            assert!(snapshot(&items, &root("/w1"), 100).is_some(), "{bit}");
        }
    }

    #[test]
    fn damage_outside_the_window_does_not_matter() {
        let mut items = app();
        // /w2 loses its child; /w1 is still complete.
        items.retain(|i| i.path != "/w2/a");
        assert!(snapshot(&items, &root("/w1"), 100).is_some());
        assert!(snapshot(&items, &root("/w2"), 100).is_none());
    }

    #[test]
    fn duplicate_paths_and_other_applications_refuse_the_snapshot() {
        let mut items = app();
        items.push(item("/w1/a", "/w1", 0, 0, 43, "OK"));
        assert!(snapshot(&items, &root("/w1"), 100).is_none());

        let mut items = app();
        items[1].bus = ":1.8";
        assert!(snapshot(&items, &root("/w1"), 100).is_none());

        let mut items = app();
        items[6].app_bus = ":1.8";
        assert!(snapshot(&items, &root("/w1"), 100).is_none());
        assert!(snapshot(&items, &root("/w2"), 100).is_some());

        // A root of another application is not in the answer at all.
        assert!(snapshot(&app(), &AtspiRef::new(":1.8", "/w1"), 100).is_none());
    }

    #[test]
    fn missing_root_null_nodes_and_cycles_refuse_the_snapshot() {
        assert!(snapshot(&app(), &root("/nope"), 100).is_none());
        assert!(snapshot(&[], &root("/w1"), 100).is_none());

        let mut items = app();
        items[6].path = NULL_PATH;
        assert!(snapshot(&items, &root("/w1"), 100).is_none());

        // /x and /y are each other's parent; walking from /x comes back to it.
        let cycle = vec![
            item("/x", "/y", 0, 1, 39, ""),
            item("/y", "/x", 0, 1, 39, ""),
        ];
        assert!(snapshot(&cycle, &root("/x"), 100).is_none());
        // A node that is its own parent.
        let own = vec![item("/x", "/x", 0, 1, 39, "")];
        assert!(snapshot(&own, &root("/x"), 100).is_none());
    }

    type Row<'a> = (
        (&'a str, ObjectPath<'a>),
        (&'a str, ObjectPath<'a>),
        (&'a str, ObjectPath<'a>),
        i32,
        i32,
        Vec<&'a str>,
        &'a str,
        u32,
        &'a str,
        Vec<u32>,
    );

    fn path(p: &str) -> ObjectPath<'_> {
        ObjectPath::try_from(p).unwrap()
    }

    fn row<'a>(node: &'a str, parent: &'a str, states: Vec<u32>) -> Row<'a> {
        (
            (BUS, path(node)),
            (BUS, path(APP)),
            (BUS, path(parent)),
            3,
            2,
            vec!["org.a11y.atspi.Accessible", "org.a11y.atspi.Component"],
            "Név ✓",
            61,
            "description",
            states,
        )
    }

    #[test]
    fn the_wire_signature_is_the_public_cache_signature() {
        assert_eq!(
            <Vec<Item<'_>> as Type>::SIGNATURE.to_string(),
            "a((so)(so)(so)iiassusau)"
        );
        assert_eq!(
            <Vec<Item<'_>> as Type>::SIGNATURE,
            <Vec<Row<'static>> as Type>::SIGNATURE
        );
    }

    #[test]
    fn items_are_read_from_the_wire_encoding() {
        let first_word = (1 << state::MULTI_LINE)
            | (1 << state::SELECTED)
            | (1 << state::SENSITIVE)
            | (1 << state::FOCUSED);
        let second_word = (1 << (state::CHECKABLE - 32)) | (1 << (state::INDETERMINATE - 32));
        let mut rows = vec![
            row("/n/1", "/n", vec![first_word, second_word]),
            row("/n/2", "/n", vec![]),
            row("/n/3", "/n", vec![1 << state::ENABLED]),
        ];
        rows[0]
            .5
            .extend(["org.a11y.atspi.Value", "org.a11y.atspi.Action"]);
        rows[2].5.push("org.a11y.atspi.EditableText");
        rows[2].7 = 40;
        for endian in [Endian::Little, Endian::Big] {
            let bytes = to_bytes(Context::new_dbus(endian, 0), &rows).unwrap();
            let (items, _): (Vec<Item<'_>>, usize) = bytes.deserialize().unwrap();
            assert_eq!(items.len(), 3);
            let first = &items[0];
            assert_eq!((first.bus, first.path, first.app_bus), (BUS, "/n/1", BUS));
            assert_eq!((first.parent_bus, first.parent_path), (BUS, "/n"));
            assert_eq!((first.index, first.child_count, first.role), (3, 2, 61));
            assert_eq!(first.name, "Név ✓");
            assert_eq!(first.states, [first_word, second_word]);
            assert_eq!(
                first.interfaces,
                Interfaces(Interfaces::VALUE | Interfaces::ACTION)
            );
            assert_eq!(items[1].states, [0; 2]);
            assert_eq!(items[1].interfaces, Interfaces::default());
            assert_eq!(items[2].path, "/n/3");
            assert_eq!(items[2].states, [1 << state::ENABLED, 0]);
            assert_eq!(
                items[2].interfaces,
                Interfaces(Interfaces::TEXT | Interfaces::EDITABLE_TEXT)
            );

            let mut roles = Roles::new();
            let text = cached_node(first, &root("/n"), 0, &mut roles).unwrap().info;
            assert_eq!(text.role, "textarea");
            assert_eq!(
                text.states,
                States {
                    checked: Some(Check::Mixed),
                    selected: true,
                    disabled: false,
                    focused: true,
                },
            );
            assert!(!wants_value(&text, ValueRead::Always));
            let password = cached_node(&items[2], &root("/n"), 0, &mut roles)
                .unwrap()
                .info;
            assert!(password.secure);
            assert!(!wants_value(&password, ValueRead::Always));
        }
    }

    #[test]
    fn action_cache_requires_the_same_role_name_states_and_interfaces() {
        let original = Item {
            interfaces: Interfaces(Interfaces::ACTION),
            ..item("/w/a", "/w", 0, 0, 43, "Open")
        };
        let target = root(original.path);
        let cache = ActionCache::default();
        for changed in [
            Item {
                role: 44,
                ..original
            },
            Item {
                name: "Close",
                ..original
            },
            Item {
                states: [1 << state::FOCUSED, 0],
                ..original
            },
            Item {
                states: [0, 1 << (state::CHECKABLE - 32)],
                ..original
            },
            Item {
                interfaces: Interfaces::default(),
                ..original
            },
        ] {
            cache.insert(&target, &original, vec!["press".into()]);
            assert_eq!(cache.get(&target, &original).unwrap(), ["press"]);
            assert!(cache.get(&root("/w/b"), &original).is_none());
            assert!(cache.get(&target, &changed).is_none());
            assert!(cache.get(&target, &original).is_none());
        }
    }

    #[test]
    fn a_different_wire_shape_is_an_error_not_a_misread() {
        type OldRow<'a> = (
            (&'a str, ObjectPath<'a>),
            (&'a str, ObjectPath<'a>),
            (&'a str, ObjectPath<'a>),
            Vec<(&'a str, ObjectPath<'a>)>,
            Vec<&'a str>,
            &'a str,
            u32,
            &'a str,
            Vec<u32>,
        );
        // The older cache layout carried a children list instead of index and count.
        let old: Vec<OldRow<'_>> = vec![(
            (BUS, path("/a")),
            (BUS, path(APP)),
            (BUS, path(APP)),
            vec![],
            vec![],
            "n",
            43,
            "",
            vec![0, 0],
        )];
        let message = zbus::message::Message::method_call(CACHE_PATH, "GetItems")
            .unwrap()
            .build(&old)
            .unwrap();
        let body = message.body();
        assert_ne!(
            *body.signature(),
            *<Vec<Item<'_>> as Type>::SIGNATURE,
            "the old layout must have a different message signature"
        );
        assert!(items_of(&body).is_none());

        // The same code path accepts the current layout.
        let current = vec![row("/n/1", "/n", vec![0, 0])];
        let message = zbus::message::Message::method_call(CACHE_PATH, "GetItems")
            .unwrap()
            .build(&current)
            .unwrap();
        let body = message.body();
        let items = items_of(&body).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].path, "/n/1");
    }
}
