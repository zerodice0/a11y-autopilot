//! Text editing, metadata, hit testing and menu navigation on the accessibility bus.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;

use futures_lite::future::{block_on, zip};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use super::{
    backend_error, join_all, state, value_f64, value_i32, value_string, AtspiRef, Bus, BusResult,
    IFACE_ACCESSIBLE, IFACE_APPLICATION, IFACE_COMPONENT, IFACE_EDITABLE_TEXT, IFACE_TEXT,
    IFACE_VALUE, ROOT_PATH,
};
use crate::backend::{BackendError, BackendResult, ErrorKind, InsertAt, ReadOpts, Rect};
use crate::roles::normalize_atspi_role;

const COLLECTION: &str = "org.a11y.atspi.Collection";
const SELECTION: &str = "org.a11y.atspi.Selection";
const TABLE: &str = "org.a11y.atspi.Table";
const NODE_LIMIT: usize = 5000;
const DEPTH_LIMIT: usize = 64;
const BATCH: usize = 64;
type Reference = (String, OwnedObjectPath);

fn reference((bus, path): Reference, epoch: u64) -> Option<AtspiRef> {
    (!bus.is_empty() && path.as_str() != "/org/a11y/atspi/null")
        .then(|| AtspiRef::new(&bus, path.as_str()).on_bus(epoch))
}

#[derive(Clone, Copy)]
enum Offsets {
    Scalars,
    Utf16,
}

impl Offsets {
    fn of(self, text: &str) -> usize {
        match self {
            Self::Scalars => text.chars().count(),
            Self::Utf16 => text.encode_utf16().count(),
        }
    }

    fn byte(self, text: &str, offset: i32) -> Option<usize> {
        let wanted = usize::try_from(offset).ok()?;
        let mut n = 0;
        for (i, ch) in text.char_indices() {
            if n == wanted {
                return Some(i);
            }
            n += match self {
                Self::Scalars => 1,
                Self::Utf16 => ch.len_utf16(),
            };
        }
        (n == wanted).then_some(text.len())
    }
}

fn number(value: OwnedValue) -> Option<String> {
    value_i32(&value).map(|n| n.to_string()).or_else(|| {
        value_f64(&value)
            .filter(|n| n.is_finite())
            .map(|n| n.to_string())
    })
}

fn relation_name(kind: u32) -> Option<&'static str> {
    Some(match kind {
        1 => "labelFor",
        2 => "labelledBy",
        3 => "controllerFor",
        4 => "controlledBy",
        5 => "memberOf",
        6 => "tooltipFor",
        7 => "nodeChildOf",
        8 => "nodeParentOf",
        9 => "extended",
        10 => "flowsTo",
        11 => "flowsFrom",
        12 => "subwindowOf",
        13 => "embeds",
        14 => "embeddedBy",
        15 => "popupFor",
        16 => "parentWindowOf",
        17 => "descriptionFor",
        18 => "describedBy",
        19 => "details",
        20 => "detailsFor",
        21 => "errorMessage",
        22 => "errorFor",
        _ => return None,
    })
}

impl Bus {
    pub(crate) fn press(&self, el: &AtspiRef) -> BackendResult<bool> {
        let actions = self
            .call(el, super::IFACE_ACTION, "GetActions", &())
            .and_then(|r| r.body().deserialize::<Vec<(String, String, String)>>())
            .map_err(|e| backend_error(&e, "reading activation actions"))?;
        let activation = |name: &str| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "press"
                    | "click"
                    | "activate"
                    | "jump"
                    | "toggle"
                    | "open"
                    | "show menu"
                    | "showmenu"
                    | "check"
                    | "uncheck"
                    | "select"
                    | "default.activate"
                    | "button.activate"
            )
        };
        let index =
            if actions.len() == 1 || actions.first().is_some_and(|(name, _, _)| activation(name)) {
                Some(0)
            } else {
                block_on(join_all((0..actions.len()).map(|i| async move {
                    self.call_async(el, super::IFACE_ACTION, "GetName", &(i as i32,))
                        .await
                        .and_then(|r| r.body().deserialize::<String>())
                })))
                .iter()
                .zip(&actions)
                .position(|(plain, (localized, _, _))| {
                    plain.as_ref().map_or_else(
                        |_| activation(localized),
                        |name| {
                            if name.is_empty() {
                                activation(localized)
                            } else {
                                activation(name)
                            }
                        },
                    )
                })
            }
            .ok_or_else(|| {
                BackendError::unsupported(format!(
                    "the element advertises no activation action; available: {}",
                    if actions.is_empty() {
                        "none".to_string()
                    } else {
                        actions
                            .into_iter()
                            .map(|(n, _, _)| n)
                            .collect::<Vec<_>>()
                            .join(", ")
                    },
                ))
            })?;
        self.do_action(el, index as i32)
            .map_err(|e| backend_error(&e, "performing the activation action"))
    }

    fn text_element(&self, el: &AtspiRef) -> BackendResult<Vec<u32>> {
        let (role, words) = self
            .role_and_state(el)
            .map_err(|e| backend_error(&e, "identifying the text element"))?;
        if role == "password text" {
            return Err(BackendError::new(
                ErrorKind::Permission,
                "the text of a secure field is not accessible",
            ));
        }
        Ok(words)
    }

    fn text_count(&self, el: &AtspiRef) -> BackendResult<i32> {
        self.get_property(el, IFACE_TEXT, "CharacterCount")
            .map_err(|e| backend_error(&e, "reading the text length"))
            .and_then(|v| {
                value_i32(&v).filter(|n| *n >= 0).ok_or_else(|| {
                    BackendError::failed("the toolkit reported an invalid text length")
                })
            })
    }

    fn qt_text(&self, el: &AtspiRef) -> bool {
        let root = AtspiRef::new(&el.bus, ROOT_PATH);
        self.get_property(&root, IFACE_APPLICATION, "ToolkitName")
            .ok()
            .and_then(|v| value_string(&v))
            .is_some_and(|name| name.eq_ignore_ascii_case("qt"))
    }

    fn text_snapshot(&self, el: &AtspiRef) -> BackendResult<(String, i32)> {
        let count = self.text_count(el)?;
        let text = block_on(self.text_async(el, 0, count))
            .map_err(|e| backend_error(&e, "reading the whole text"))?;
        Ok((text, count))
    }

    pub(crate) fn full_text(&self, el: &AtspiRef) -> BackendResult<String> {
        self.text_element(el)?;
        self.text_snapshot(el).map(|(text, _)| text)
    }

    fn offsets(&self, text: &str, count: i32, qt: bool) -> BackendResult<Offsets> {
        let offsets = if qt { Offsets::Utf16 } else { Offsets::Scalars };
        if offsets.of(text) == count as usize {
            Ok(offsets)
        } else {
            Err(BackendError::unsupported("the toolkit's text offsets do not match the text it returns; use a keyboard action instead"))
        }
    }

    fn selection_count(&self, el: &AtspiRef) -> BusResult<i32> {
        self.call(el, IFACE_TEXT, "GetNSelections", &())?
            .body()
            .deserialize()
    }

    fn selection(&self, el: &AtspiRef, index: i32) -> BusResult<(i32, i32)> {
        let (start, end): (i32, i32) = self
            .call(el, IFACE_TEXT, "GetSelection", &(index,))?
            .body()
            .deserialize()?;
        Ok((start.min(end), start.max(end)))
    }

    fn caret(&self, el: &AtspiRef) -> BackendResult<i32> {
        self.get_property(el, IFACE_TEXT, "CaretOffset")
            .map_err(|e| backend_error(&e, "reading the text caret"))
            .and_then(|v| value_i32(&v).filter(|n| *n >= 0)
                .ok_or_else(|| BackendError::unsupported("the toolkit does not report a usable caret; use insertText at end or a keyboard action")))
    }

    pub(crate) fn select_text(
        &self,
        el: &AtspiRef,
        text: &str,
        range: Range<usize>,
    ) -> BackendResult<()> {
        self.text_element(el)?;
        let (current, count) = self.text_snapshot(el)?;
        if current != text {
            return Err(BackendError::failed(
                "the text changed before it could be selected; read it again",
            ));
        }
        let offsets = self.offsets(text, count, self.qt_text(el))?;
        let start = text
            .get(..range.start)
            .map(|prefix| offsets.of(prefix) as i32);
        let end = text
            .get(..range.end)
            .map(|prefix| offsets.of(prefix) as i32);
        let (Some(start), Some(end)) = (start, end) else {
            return Err(BackendError::failed(
                "the requested text selection splits a character",
            ));
        };
        let err = |e| backend_error(&e, "selecting text");
        let selections = self.selection_count(el).map_err(err)?;
        if start > end || !(0..=1).contains(&selections) {
            return Err(BackendError::unsupported(
                "the toolkit does not provide a single editable text selection",
            ));
        }
        let reply = if start == end {
            self.call(el, IFACE_TEXT, "SetCaretOffset", &(start,))
        } else if selections == 0 {
            self.call(el, IFACE_TEXT, "AddSelection", &(start, end))
        } else {
            self.call(el, IFACE_TEXT, "SetSelection", &(0i32, start, end))
        }
        .map_err(err)?;
        let accepted = reply.body().deserialize::<bool>().map_err(err)?;
        let read_back = if start == end {
            self.caret(el)? == start && self.selection_count(el).map_err(err)? == 0
        } else {
            self.selection_count(el).map_err(err)? == 1
                && self.selection(el, 0).map_err(err)? == (start, end)
        };
        if read_back {
            Ok(())
        } else {
            Err(BackendError::unsupported(if accepted {
                "the toolkit did not report the requested selection or caret after setting it"
            } else {
                "the toolkit refused to set the requested selection or caret"
            }))
        }
    }

    pub(crate) fn insert_at(&self, el: &AtspiRef, text: &str, at: InsertAt) -> BackendResult<()> {
        let words = self.text_element(el)?;
        let qt = self.qt_text(el);
        // GTK's argument is a UTF-8 byte length; the Qt adapter resizes a QString.
        let len = i32::try_from(if qt {
            text.encode_utf16().count()
        } else {
            text.len()
        })
        .map_err(|_| BackendError::failed("the text is too long for one AT-SPI insertion"))?;
        // D-Bus strings cannot contain an interior NUL. Check before deleting a selection.
        if text.as_bytes().contains(&0) {
            return Err(BackendError::failed(
                "cannot insert text containing a NUL character through AT-SPI",
            ));
        }
        let err = |e| backend_error(&e, "inserting text");
        let (position, expected) = match at {
            InsertAt::End => (self.text_count(el)?, None),
            InsertAt::Selection => {
                let (current, count) = self.text_snapshot(el)?;
                let offsets = self.offsets(&current, count, qt)?;
                let units = i32::try_from(offsets.of(text)).map_err(|_| {
                    BackendError::failed("the text is too long for one AT-SPI insertion")
                })?;
                let (start, end) = match self.selection_count(el).map_err(err)? {
                    0 if state::has(&words, state::FOCUSED) || count == 0 => {
                        let caret = self.caret(el)?;
                        (caret, caret)
                    }
                    0 => return Err(BackendError::unsupported("an unfocused field's caret is not reliable; focus it, select text, or insert at end")),
                    1 => self.selection(el, 0).map_err(err)?,
                    _ => return Err(BackendError::unsupported("cannot replace more than one selection through AT-SPI")),
                };
                if offsets.byte(&current, start).is_none() || offsets.byte(&current, end).is_none()
                {
                    return Err(BackendError::unsupported(
                        "the toolkit's current selection or caret is not in the text",
                    ));
                }
                let expected = (count - (end - start)).checked_add(units).ok_or_else(|| {
                    BackendError::failed("the inserted text would exceed the AT-SPI offset range")
                })?;
                if end > start {
                    let interfaces = self.interfaces(el).map_err(err)?;
                    if !interfaces.iter().any(|i| i == IFACE_EDITABLE_TEXT) {
                        return Err(BackendError::unsupported(
                            "the selection is not in an editable text element",
                        ));
                    }
                    let deleted = self
                        .call(el, IFACE_EDITABLE_TEXT, "DeleteText", &(start, end))
                        .and_then(|r| r.body().deserialize::<bool>())
                        .map_err(err)?;
                    if !deleted || self.text_count(el)? != count - (end - start) {
                        return Err(BackendError::failed("the toolkit did not delete the selected range; no new text was inserted"));
                    }
                }
                (start, Some(expected))
            }
        };
        if !text.is_empty() && !self.insert_text(el, position, text, len).map_err(err)? {
            return Err(BackendError::failed(
                "the toolkit refused to insert the text (the element may be read-only)",
            ));
        }
        if let Some(expected) = expected {
            if self.text_count(el)? != expected {
                return Err(BackendError::failed(
                    "the toolkit did not insert the full text; read the text before retrying",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn parent(&self, el: &AtspiRef) -> BackendResult<Option<AtspiRef>> {
        let property = self
            .call(
                el,
                super::IFACE_PROPERTIES,
                "Get",
                &(IFACE_ACCESSIBLE, "Parent"),
            )
            .and_then(|r| {
                r.body()
                    .deserialize::<zbus::zvariant::Value<'_>>()
                    .and_then(|v| Reference::try_from(v).map_err(zbus::Error::from))
            });
        property
            .map(|r| reference(r, self.epoch))
            .or_else(|e| {
                let error = backend_error(&e, "reading the element's parent");
                if error.kind == ErrorKind::Unsupported {
                    Ok(None)
                } else {
                    Err(error)
                }
            })
            .map(|r| r.filter(|parent| parent != el))
    }

    pub(crate) fn attributes(&self, el: &AtspiRef) -> BackendResult<Vec<(String, String)>> {
        let core = block_on(self.core_async(el, true))
            .map_err(|e| backend_error(&e, "reading element attributes"))?;
        let interfaces = core.interfaces.unwrap_or_default();
        let secure = normalize_atspi_role(&core.role_name, false) == "securetextfield";
        let mut attributes = BTreeMap::from([
            ("nativeRole".to_string(), core.role_name),
            (
                "interfaces".to_string(),
                interfaces
                    .iter()
                    .map(|i| i.strip_prefix("org.a11y.atspi.").unwrap_or(i))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
        ]);
        if let Ok(pid) = block_on(self.process_id_async(&el.bus)) {
            attributes.insert("processId".to_string(), pid.to_string());
        }
        if secure {
            // Toolkit-provided metadata can include value, selected text, or a hint that repeats it.
            return Ok(attributes.into_iter().collect());
        }
        let mut properties = vec![
            (IFACE_ACCESSIBLE, "Description", "description"),
            (IFACE_ACCESSIBLE, "HelpText", "help"),
        ];
        let has = |iface| interfaces.iter().any(|i| i == iface);
        if has(IFACE_VALUE) {
            properties.extend([
                (IFACE_VALUE, "MinimumValue", "minimumValue"),
                (IFACE_VALUE, "MaximumValue", "maximumValue"),
                (IFACE_VALUE, "MinimumIncrement", "step"),
            ]);
        }
        if has(IFACE_TEXT) {
            properties.extend([
                (IFACE_TEXT, "CaretOffset", "caretOffset"),
                (IFACE_TEXT, "CharacterCount", "characterCount"),
            ]);
        }
        if has(SELECTION) {
            properties.push((SELECTION, "NSelectedChildren", "selectedChildren"));
        }
        if has(TABLE) {
            properties.extend([
                (TABLE, "NRows", "rows"),
                (TABLE, "NColumns", "columns"),
                (TABLE, "NSelectedRows", "selectedRows"),
                (TABLE, "NSelectedColumns", "selectedColumns"),
            ]);
        }
        let (values, (raw, relations)) = block_on(zip(
            join_all(
                properties
                    .iter()
                    .map(|(iface, property, _)| self.get_property_async(el, iface, property)),
            ),
            zip(
                self.call_async(el, IFACE_ACCESSIBLE, "GetAttributes", &()),
                self.call_async(el, IFACE_ACCESSIBLE, "GetRelationSet", &()),
            ),
        ));
        if let Ok(raw) = raw.and_then(|r| r.body().deserialize::<BTreeMap<String, String>>()) {
            attributes.extend(
                raw.into_iter()
                    .map(|(key, value)| (format!("atspi:{key}"), value)),
            );
        }
        for ((_, _, key), value) in properties.into_iter().zip(values) {
            if let Some(value) = value
                .ok()
                .and_then(|v| value_string(&v).or_else(|| number(v)))
                .filter(|v| !v.is_empty())
            {
                attributes.insert(key.to_string(), value);
            }
        }
        if let Ok(relations) =
            relations.and_then(|r| r.body().deserialize::<Vec<(u32, Vec<Reference>)>>())
        {
            let targets: Vec<_> = relations
                .into_iter()
                .filter_map(|(kind, refs)| Some((relation_name(kind)?, refs)))
                .flat_map(|(kind, refs)| {
                    refs.into_iter()
                        .filter_map(move |r| reference(r, self.epoch).map(|r| (kind, r)))
                })
                .filter(|(_, target)| target.bus == el.bus)
                .take(BATCH)
                .collect();
            for ((kind, target), name) in targets.iter().zip(block_on(join_all(
                targets.iter().map(|(_, target)| self.name_async(target)),
            ))) {
                let name = name
                    .ok()
                    .flatten()
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| target.path.to_string());
                attributes
                    .entry((*kind).to_string())
                    .and_modify(|v| {
                        v.push_str(", ");
                        v.push_str(&name);
                    })
                    .or_insert(name);
            }
        }
        if has(IFACE_TEXT) {
            if let Ok(count) = self.selection_count(el) {
                attributes.insert("selectionCount".to_string(), count.to_string());
                let ranges = (0..count.min(BATCH as i32))
                    .filter_map(|i| self.selection(el, i).ok())
                    .map(|(start, end)| format!("{start}..{end}"))
                    .collect::<Vec<_>>();
                if !ranges.is_empty() {
                    attributes.insert("selections".to_string(), ranges.join(", "));
                }
            }
        }
        Ok(attributes.into_iter().collect())
    }

    pub(crate) fn hit_test(
        &self,
        root: &AtspiRef,
        x: i32,
        y: i32,
        coord: u32,
    ) -> BackendResult<Option<AtspiRef>> {
        let err = |e| backend_error(&e, "finding an accessible element at the point");
        let mut current = root.clone();
        let mut seen = HashSet::new();
        let inside = |(left, top, w, h): (i32, i32, i32, i32)| {
            let frame = Rect::new(f64::from(left), f64::from(top), f64::from(w), f64::from(h));
            (left, top) != (i32::MIN, i32::MIN)
                && frame.is_usable()
                && x >= left
                && y >= top
                && i64::from(x) < i64::from(left) + i64::from(w)
                && i64::from(y) < i64::from(top) + i64::from(h)
        };
        let frame = if coord == 1 {
            self.window_extents(root)
        } else {
            self.extents(root)
        };
        let root_contains = frame.is_ok_and(inside);
        for _ in 0..DEPTH_LIMIT {
            seen.insert(current.clone());
            let hit = self
                .call(
                    &current,
                    IFACE_COMPONENT,
                    "GetAccessibleAtPoint",
                    &(x, y, coord),
                )
                .and_then(|r| r.body().deserialize::<Reference>())
                .map(|r| reference(r, self.epoch));
            let next = match hit {
                Ok(Some(next)) if !seen.contains(&next) => Some(next),
                Err(e) if err(e.clone()).kind != ErrorKind::Unsupported => return Err(err(e)),
                _ => None,
            };
            if let Some(next) = next {
                current = next;
            } else {
                return Ok((current != *root || root_contains).then_some(current));
            }
        }
        Err(BackendError::failed(
            "the toolkit did not finish hit-testing the accessibility tree",
        ))
    }

    pub(crate) fn focused_below(&self, root: &AtspiRef) -> BackendResult<Option<AtspiRef>> {
        // AT-SPI Collection.GetMatches: all bits in the state mask, other criteria empty,
        // canonical tree order, one match. Qt may advertise Collection without implementing it.
        let rule = (
            vec![1i32 << state::FOCUSED, 0],
            1i32,
            BTreeMap::<String, String>::new(),
            0i32,
            Vec::<i32>::new(),
            0i32,
            Vec::<String>::new(),
            0i32,
            false,
        );
        if let Ok(matches) = self
            .call(root, COLLECTION, "GetMatches", &(rule, 1u32, 1i32, true))
            .and_then(|r| r.body().deserialize::<Vec<Reference>>())
        {
            if let Some(found) = matches.into_iter().find_map(|r| reference(r, self.epoch)) {
                return Ok(Some(found));
            }
        }
        if let Some(tree) = self.bulk_tree(root, DEPTH_LIMIT, NODE_LIMIT, ReadOpts::IDENTITY) {
            if let Some(node) = tree
                .nodes
                .into_iter()
                .rfind(|node| node.info.states.focused)
            {
                return Ok(Some(node.element));
            }
            if !tree.truncated {
                return Ok(None);
            }
        }
        self.walk(
            std::slice::from_ref(root),
            |_, words, _| state::has(words, state::FOCUSED),
            true,
            false,
        )
        .map(|items| items.into_iter().last())
    }

    pub(crate) fn menu_bar(&self, root: &AtspiRef) -> BackendResult<Option<AtspiRef>> {
        if let Some(tree) = self.bulk_tree(root, DEPTH_LIMIT, NODE_LIMIT, ReadOpts::IDENTITY) {
            if let Some(node) = tree
                .nodes
                .into_iter()
                .find(|node| node.info.role == "menubar")
            {
                return Ok(Some(node.element));
            }
            if !tree.truncated {
                return Ok(None);
            }
        }
        self.walk(
            std::slice::from_ref(root),
            |role, _, _| role == "menu bar",
            true,
            false,
        )
        .map(|v| v.into_iter().next())
    }

    pub(crate) fn open_menus(&self, root: &AtspiRef) -> BackendResult<Vec<AtspiRef>> {
        self.walk(
            std::slice::from_ref(root),
            |role, words, visible_child| {
                let showing = state::has(words, state::SHOWING);
                match role {
                    // GTK 3 uses role=menu for both the command in the menu bar and its popup.
                    "menu" => showing && visible_child,
                    "popup menu" => showing,
                    // GTK 4 menubar popup children can live below a showing popover.
                    "menu item" | "check menu item" | "radio menu item" => showing && visible_child,
                    _ => false,
                }
            },
            false,
            true,
        )
    }

    pub(crate) fn top_levels(&self, root: &AtspiRef) -> BusResult<Vec<(AtspiRef, Option<String>)>> {
        let children = self.children(root)?;
        let cores = block_on(join_all(
            children.iter().map(|el| self.core_async(el, false)),
        ));
        Ok(children
            .into_iter()
            .zip(cores)
            .filter_map(|(el, core)| {
                let core = core.ok()?;
                let words = &core.words;
                if state::has(words, state::DEFUNCT) || state::has(words, state::STALE) {
                    return None;
                }
                (state::has(words, state::SHOWING)
                    || state::has(words, state::ICONIFIED)
                    || !matches!(core.role_name.as_str(), "menu" | "popup menu" | "tool tip"))
                .then_some((el, core.name))
            })
            .collect())
    }

    fn walk(
        &self,
        roots: &[AtspiRef],
        mut matches: impl FnMut(&str, &[u32], bool) -> bool,
        first: bool,
        menus: bool,
    ) -> BackendResult<Vec<AtspiRef>> {
        let mut seen = HashSet::new();
        let mut level = roots.to_vec();
        let mut found = Vec::new();
        for _ in 0..=DEPTH_LIMIT {
            if level.is_empty() {
                return Ok(found);
            }
            let mut next = Vec::new();
            for batch in level.chunks(BATCH) {
                let rows = block_on(join_all(batch.iter().map(|el| async move {
                    zip(
                        zip(self.role_name_async(el), self.state_words_async(el)),
                        self.children_async(el),
                    )
                    .await
                })));
                for (el, ((role, words), children)) in batch.iter().zip(rows) {
                    if !seen.insert(el.clone()) {
                        continue;
                    }
                    if seen.len() > NODE_LIMIT {
                        return Err(BackendError::failed(
                            "the accessibility tree exceeds 5000 elements; select a smaller window",
                        ));
                    }
                    let (role, words) = match (role, words) {
                        (Ok(role), Ok(words)) => (role, words),
                        (Err(e), _) | (_, Err(e)) if roots.contains(el) => {
                            return Err(backend_error(&e, "reading the accessibility tree"))
                        }
                        _ => continue,
                    };
                    let children = children.unwrap_or_default();
                    let visible_child = menus
                        && state::has(&words, state::SHOWING)
                        && matches!(
                            role.as_str(),
                            "menu" | "menu item" | "check menu item" | "radio menu item"
                        )
                        && block_on(join_all(children.iter().map(|ch| {
                            zip(self.role_name_async(ch), self.state_words_async(ch))
                        })))
                        .into_iter()
                        .any(|(role, words)| {
                            role.is_ok_and(|role| {
                                matches!(
                                    role.as_str(),
                                    "menu"
                                        | "popup menu"
                                        | "menu item"
                                        | "check menu item"
                                        | "radio menu item"
                                )
                            }) && words.is_ok_and(|w| state::has(&w, state::SHOWING))
                        });
                    if matches(&role, &words, visible_child) {
                        found.push(el.clone());
                        if first {
                            return Ok(found);
                        }
                        // Nested menus remain reachable below this root; do not list them twice.
                        if menus {
                            continue;
                        }
                    }
                    next.extend(children.into_iter().filter(|child| !seen.contains(child)));
                }
            }
            level = next;
        }
        Err(BackendError::failed(
            "the accessibility tree exceeds 64 levels; select a smaller window",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::Offsets;

    #[test]
    fn toolkit_offsets_reject_half_of_an_emoji() {
        let text = "é😀한";
        assert_eq!(Offsets::Scalars.byte(text, 2), Some(6));
        assert_eq!(Offsets::Utf16.byte(text, 2), None);
        assert_eq!(Offsets::Utf16.byte(text, 3), Some(6));
        assert_eq!(Offsets::Utf16.byte(text, 4), Some(9));
    }
}
