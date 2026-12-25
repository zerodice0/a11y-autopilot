//! Text editing, metadata, hit testing and menu navigation on the accessibility bus.

#[path = "../background/text.rs"]
mod background;

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::thread;
use std::time::{Duration, Instant};

use futures_lite::future::{block_on, zip};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use super::{
    backend_error, join_all, popup_trigger, state, value_f64, value_i32, value_string, AtspiRef,
    Bus, BusResult, IFACE_ACCESSIBLE, IFACE_APPLICATION, IFACE_COMPONENT, IFACE_EDITABLE_TEXT,
    IFACE_TEXT, IFACE_VALUE, ROOT_PATH,
};
use crate::backend::{
    BackendError, BackendResult, Check, ErrorKind, InsertAt, NodeInfo, ReadOpts, Rect,
    SecureWrite, TextUnit as Offsets, ValueArg,
};
use crate::roles::normalize_atspi_role;

type TopLevels = Vec<(AtspiRef, Option<String>)>;

const COLLECTION: &str = "org.a11y.atspi.Collection";
const SELECTION: &str = "org.a11y.atspi.Selection";
const TABLE: &str = "org.a11y.atspi.Table";
const NODE_LIMIT: usize = 5000;
const DEPTH_LIMIT: usize = 64;
const BATCH: usize = 64;
type Reference = (String, OwnedObjectPath);

#[derive(Clone, Copy, PartialEq, Eq)]
enum WalkKind {
    Focus,
    MenuBar,
    MenuItems,
    OpenMenus,
}

fn reference((bus, path): Reference, epoch: u64) -> Option<AtspiRef> {
    (!bus.is_empty() && path.as_str() != "/org/a11y/atspi/null")
        .then(|| AtspiRef::new(&bus, path.as_str()).on_bus(epoch))
}

impl Offsets {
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

fn activation_rank(name: &str, allow_open: bool) -> Option<u8> {
    match name {
        "press" | "click" | "activate" | "dodefault" | "default.activate" | "button.activate" => {
            Some(0)
        }
        "jump" | "toggle" | "check" | "uncheck" | "select" => Some(1),
        "open" | "show menu" | "showmenu" if allow_open => Some(2),
        _ => None,
    }
}

fn combo_role(role: &str) -> bool {
    matches!(
        role,
        "combo box" | "combo box menu button" | "combobox" | "comboboxmenubutton"
    )
}

fn check_mutable(info: &NodeInfo) -> BackendResult<()> {
    if info.secure {
        return Err(BackendError::new(
            ErrorKind::Permission,
            "this is a password field",
        ));
    }
    if info.states.disabled {
        return Err(BackendError::failed(
            "the control is disabled; nothing was sent",
        ));
    }
    if info.hidden {
        return Err(BackendError::failed(
            "the control is hidden; nothing was sent",
        ));
    }
    Ok(())
}

fn confirm<T>(
    mut read: impl FnMut() -> BackendResult<T>,
    matches: impl Fn(&T) -> bool,
) -> BackendResult<T> {
    let deadline = Instant::now() + Duration::from_millis(300);
    loop {
        let actual = read()?;
        if matches(&actual) || Instant::now() >= deadline {
            return Ok(actual);
        }
        thread::sleep(Duration::from_millis(15));
    }
}

impl Bus {
    pub(crate) fn enabled(&self, el: &AtspiRef) -> BackendResult<(String, Vec<u32>)> {
        let (role, words) = self
            .role_and_state(el)
            .map_err(|e| backend_error(&e, "identifying the control"))?;
        if !state::has(&words, state::ENABLED) && !state::has(&words, state::SENSITIVE) {
            return Err(BackendError::failed(
                "the control is disabled; nothing was sent",
            ));
        }
        if !state::has(&words, state::VISIBLE) && !state::has(&words, state::SHOWING) {
            return Err(BackendError::failed(
                "the control is hidden; nothing was sent",
            ));
        }
        Ok((role, words))
    }

    /// An `enabled` control that accessibility may change: never a password field.
    fn changeable(&self, el: &AtspiRef) -> BackendResult<(String, Vec<u32>)> {
        let control = self.enabled(el)?;
        if control.0 == "password text" {
            return Err(BackendError::new(
                ErrorKind::Permission,
                "this is a password field",
            ));
        }
        Ok(control)
    }

    pub(crate) fn press(&self, el: &AtspiRef) -> BackendResult<bool> {
        let (role, _) = self.changeable(el)?;
        self.press_control(el, &role, popup_trigger(&role))
    }

    pub(crate) fn press_verified(&self, el: &AtspiRef, info: &NodeInfo) -> BackendResult<bool> {
        check_mutable(info)?;
        self.press_control(el, &info.role, info.popup_trigger)
    }

    fn press_control(
        &self,
        el: &AtspiRef,
        role: &str,
        may_be_trigger: bool,
    ) -> BackendResult<bool> {
        let (combo, triples) = block_on(zip(
            self.combo_ancestor(el, role, may_be_trigger),
            self.action_triples(el),
        ));
        if let Some(combo) = combo {
            self.refuse_combo_popup(&combo)?;
        }
        // A single action is the default regardless of its localized name.
        // Selection-only controls and multi-action controls still need live resolution.
        match triples {
            Ok(triples) if triples.is_empty() => self.select_child(el),
            Ok(triples) if triples.len() == 1 => self
                .do_action(el, 0)
                .map_err(|e| backend_error(&e, "performing the activation action")),
            Ok(triples) => self.activate(el, block_on(self.named_actions(el, triples)), true),
            Err(e) => {
                let error = backend_error(&e, "reading activation actions");
                if error.kind == ErrorKind::Unsupported {
                    self.select_child(el)
                } else {
                    Err(error)
                }
            }
        }
    }

    pub(crate) fn guard_popup_action(&self, el: &AtspiRef) -> BackendResult<()> {
        let role = block_on(self.role_name_async(el))
            .map_err(|e| backend_error(&e, "identifying the popup control"))?;
        self.guard_popup_role(el, &role, popup_trigger(&role))
    }

    fn guard_popup_role(
        &self,
        el: &AtspiRef,
        role: &str,
        may_be_trigger: bool,
    ) -> BackendResult<()> {
        if let Some(combo) = block_on(self.combo_ancestor(el, role, may_be_trigger)) {
            self.refuse_combo_popup(&combo)?;
        }
        Ok(())
    }

    async fn combo_ancestor(
        &self,
        el: &AtspiRef,
        role: &str,
        may_be_trigger: bool,
    ) -> Option<AtspiRef> {
        if combo_role(role) {
            return Some(el.clone());
        }
        // GTK4 exposes the popup button as a descendant of the combo.
        if !may_be_trigger {
            return None;
        }
        let mut node = el.clone();
        for _ in 0..4 {
            let parent = self.parent_async(&node).await.ok()??;
            let role = self.role_name_async(&parent).await.ok()?;
            if combo_role(&role) {
                return Some(parent);
            }
            if !matches!(
                role.as_str(),
                "filler" | "panel" | "section" | "generic" | "unknown"
            ) {
                break;
            }
            node = parent;
        }
        None
    }

    pub(crate) fn press_choice(&self, el: &AtspiRef, path: &[String]) -> BackendResult<bool> {
        let (role, _) = self.changeable(el)?;
        if !combo_role(&role) {
            return Ok(false);
        }
        let [wanted] = path else {
            return Err(BackendError::failed(
                "a combo box needs one exact option name; nothing was sent",
            ));
        };
        self.select_combo(el, wanted)
    }

    pub(crate) fn activate_menu_item(&self, el: &AtspiRef) -> BackendResult<()> {
        let (identity, actions) =
            block_on(zip(self.role_and_state_async(el), self.actions_async(el)));
        let (role, words) =
            identity.map_err(|e| backend_error(&e, "verifying the menu command"))?;
        if !matches!(
            role.as_str(),
            "menu item" | "check menu item" | "radio menu item" | "menu" | "push button"
        ) || (!state::has(&words, state::ENABLED) && !state::has(&words, state::SENSITIVE))
        {
            return Err(BackendError::failed(
                "the menu command is no longer enabled; nothing was sent",
            ));
        }
        let actions = actions.map_err(|e| backend_error(&e, "reading activation actions"))?;
        if self.activate(el, actions, false)? {
            Ok(())
        } else {
            Err(BackendError::unsupported(
                "the toolkit refused the menu command",
            ))
        }
    }

    fn activate_action(&self, el: &AtspiRef, allow_open: bool) -> BackendResult<bool> {
        let actions = block_on(self.actions_async(el))
            .map_err(|e| backend_error(&e, "reading activation actions"))?;
        self.activate(el, actions, allow_open)
    }

    fn activate(
        &self,
        el: &AtspiRef,
        actions: super::Actions,
        allow_open: bool,
    ) -> BackendResult<bool> {
        let index = actions
            .names
            .iter()
            .enumerate()
            .filter_map(|(i, name)| Some((activation_rank(name, allow_open)?, i)))
            .min()
            .map(|(_, i)| i)
            // Java reports only a localized name for its single action.
            .or_else(|| match actions.names.as_slice() {
                [only] => (allow_open || activation_rank(only, true).is_none()).then_some(0),
                _ => None,
            })
            .ok_or_else(|| {
                BackendError::unsupported(format!(
                    "the element advertises no activation action; available: {}",
                    if actions.names.is_empty() {
                        "none".into()
                    } else {
                        actions.names.join(", ")
                    },
                ))
            })?;
        self.do_action(el, index as i32)
            .map_err(|e| backend_error(&e, "performing the activation action"))
    }

    fn toolkit(&self, el: &AtspiRef) -> String {
        let root = AtspiRef::new(&el.bus, ROOT_PATH).on_bus(self.epoch);
        self.get_property(&root, IFACE_APPLICATION, "ToolkitName")
            .ok()
            .and_then(|v| value_string(&v))
            .unwrap_or_default()
            .to_ascii_lowercase()
    }

    fn combo_choices(&self, el: &AtspiRef) -> BackendResult<Vec<(AtspiRef, String)>> {
        let mut containers = vec![el.clone()];
        let mut options = Vec::new();
        let mut seen = HashSet::new();
        while let Some(parent) = containers.pop() {
            if !seen.insert(parent.clone()) {
                continue;
            }
            let children = self
                .children(&parent)
                .map_err(|e| backend_error(&e, "reading combo-box options"))?;
            for child in children {
                if child.bus != el.bus {
                    continue;
                }
                let core = block_on(self.core_async(&child, false))
                    .map_err(|e| backend_error(&e, "reading a combo-box option"))?;
                if matches!(
                    core.role_name.as_str(),
                    "menu"
                        | "popup menu"
                        | "list"
                        | "list box"
                        | "panel"
                        | "scroll pane"
                        | "viewport"
                        | "filler"
                        | "section"
                ) {
                    containers.push(child);
                } else if matches!(
                    core.role_name.as_str(),
                    "menu item"
                        | "check menu item"
                        | "radio menu item"
                        | "list item"
                        | "list box option"
                        | "menu list option"
                        | "option"
                        | "check box"
                        | "radio button"
                        | "table cell"
                ) {
                    let label = match core.name.filter(|s| !s.is_empty()) {
                        Some(name) => name,
                        None => self.full_text(&child).unwrap_or_default(),
                    };
                    if !label.is_empty() {
                        options.push((child, label));
                    }
                }
                if seen.len() + containers.len() + options.len() > NODE_LIMIT {
                    return Err(BackendError::failed(
                        "the combo box exposes too many options; nothing was sent",
                    ));
                }
            }
        }
        Ok(options)
    }

    fn labels(options: &[(AtspiRef, String)]) -> String {
        let mut labels = options
            .iter()
            .take(20)
            .map(|(_, name)| format!("{name:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        if labels.is_empty() {
            labels.push_str("none exposed");
        } else if options.len() > 20 {
            labels.push_str(", …");
        }
        labels
    }

    pub(crate) fn refuse_combo_popup(&self, el: &AtspiRef) -> BackendResult<()> {
        let toolkit = self.toolkit(el);
        // Chromium's AX open does not grab the keyboard; native popup widgets can.
        if toolkit.starts_with("chrom") {
            return Ok(());
        }
        let options = self.combo_choices(el).unwrap_or_default();
        Err(BackendError::failed(format!(
            "opening this combo box can grab the user's keyboard; nothing was sent. Use setValue with an exact option name where the toolkit supports it. Options: {}",
            Self::labels(&options),
        )))
    }

    pub(crate) fn select_combo(&self, el: &AtspiRef, wanted: &str) -> BackendResult<bool> {
        let (role, _) = self.changeable(el)?;
        if !combo_role(&role) {
            return Ok(false);
        }
        let options = self.combo_choices(el)?;
        let mut matches = options.iter().filter(|(_, name)| name == wanted);
        let option = matches.next().filter(|_| matches.next().is_none());
        let Some((option, _)) = option else {
            return Err(BackendError::failed(format!(
                "expected one exact option {wanted:?}; nothing was sent. Options: {}",
                Self::labels(&options),
            )));
        };
        let toolkit = self.toolkit(el);
        if toolkit == "qt" {
            return Err(BackendError::failed(format!(
                "Qt exposes list-row actions but not a combo-box choice; nothing was sent. Options: {}",
                Self::labels(&options),
            )));
        }
        let has_selection = self
            .interfaces(el)
            .is_ok_and(|interfaces| interfaces.iter().any(|i| i == SELECTION));
        let read = || {
            let selected = has_selection
                .then(|| {
                    self.call(el, SELECTION, "GetSelectedChild", &(0i32,))
                        .and_then(|r| r.body().deserialize::<Reference>())
                        .ok()
                        .and_then(|r| reference(r, self.epoch))
                })
                .flatten();
            if let Some(selected) = selected {
                if let Some((_, name)) = options.iter().find(|(row, _)| selected == *row) {
                    return Ok(Some(name.clone()));
                }
            }
            if let Ok(words) = block_on(self.state_words_async(option)) {
                if state::has(&words, state::SELECTED) || state::has(&words, state::CHECKED) {
                    return Ok(Some(wanted.to_owned()));
                }
            }
            Ok(self.full_text(el).ok())
        };
        let chosen = |actual: &Option<String>| actual.as_deref() == Some(wanted);
        if chosen(&read()?) {
            return Ok(true);
        }
        let (_, words) = self
            .role_and_state(option)
            .map_err(|e| backend_error(&e, "revalidating the combo-box option"))?;
        if !state::has(&words, state::ENABLED) && !state::has(&words, state::SENSITIVE) {
            return Err(BackendError::failed(format!(
                "option {wanted:?} is disabled; nothing was sent"
            )));
        }
        if !self.activate_action(option, false)? {
            return Err(BackendError::failed(format!(
                "the toolkit refused the choice {wanted:?}"
            )));
        }
        let actual = confirm(read, chosen)?;
        if !chosen(&actual) {
            return Err(BackendError::failed(format!(
                "sent the choice {wanted:?}, but the combo box reports {actual:?}; inspect it before retrying",
            )));
        }
        Ok(true)
    }

    pub(crate) fn set_control_value(&self, el: &AtspiRef, value: &ValueArg) -> BackendResult<()> {
        let (role, words) = self.changeable(el)?;
        let checked = super::super::check_state(&role, &words);
        self.set_control_value_checked(el, value, &role, checked, popup_trigger(&role))
    }

    pub(crate) fn set_control_value_verified(
        &self,
        el: &AtspiRef,
        value: &ValueArg,
        info: &NodeInfo,
    ) -> BackendResult<()> {
        check_mutable(info)?;
        self.set_control_value_checked(
            el,
            value,
            &info.role,
            info.states.checked,
            info.popup_trigger,
        )
    }

    fn set_control_value_checked(
        &self,
        el: &AtspiRef,
        value: &ValueArg,
        role: &str,
        checked: Option<Check>,
        may_be_trigger: bool,
    ) -> BackendResult<()> {
        if let ValueArg::Bool(wanted) = value {
            self.guard_popup_role(el, role, may_be_trigger)?;
            let read = || {
                self.role_and_state(el)
                    .map_err(|e| backend_error(&e, "reading the check state"))
                    .map(|(role, words)| super::super::check_state(&role, &words))
            };
            let current =
                checked.ok_or_else(|| BackendError::unsupported("the element is not checkable"))?;
            let want = Some(if *wanted {
                crate::backend::Check::On
            } else {
                crate::backend::Check::Off
            });
            if Some(current) != want
                && (!self.activate_action(el, false)?
                    || confirm(read, |state| *state == want)? != want)
            {
                return Err(BackendError::failed(
                    "the requested check state was not confirmed; inspect it before retrying",
                ));
            }
            return Ok(());
        }
        if combo_role(role) {
            return match value {
                ValueArg::Text(wanted) => self.select_combo(el, wanted).map(|_| ()),
                _ => Err(BackendError::failed(
                    "a combo box needs an exact option name; nothing was sent",
                )),
            };
        }
        let ctx = "setting the value";
        let interfaces = self.interfaces(el).map_err(|e| backend_error(&e, ctx))?;
        let has = |iface: &str| interfaces.iter().any(|i| i == iface);
        if has(IFACE_VALUE) {
            let read = |key| {
                self.get_property(el, IFACE_VALUE, key)
                    .map_err(|e| backend_error(&e, "reading the numeric value"))
                    .and_then(|v| {
                        value_f64(&v).filter(|n| n.is_finite()).ok_or_else(|| {
                            BackendError::failed("the toolkit returned no finite numeric value")
                        })
                    })
            };
            let wanted: f64 = match value {
                ValueArg::Number(n) => *n,
                ValueArg::Text(s) => s.trim().parse().map_err(|_| {
                    BackendError::failed("expected a finite number; nothing was sent")
                })?,
                ValueArg::Bool(_) => unreachable!(),
            };
            if !wanted.is_finite() {
                return Err(BackendError::failed(
                    "expected a finite number; nothing was sent",
                ));
            }
            let (min, max) = (read("MinimumValue").ok(), read("MaximumValue").ok());
            if min.is_some_and(|n| wanted < n) || max.is_some_and(|n| wanted > n) {
                return Err(BackendError::failed(format!(
                    "{wanted} is outside the control's range ({min:?} to {max:?}); nothing was sent",
                )));
            }
            self.set_property(el, IFACE_VALUE, "CurrentValue", Value::from(wanted))
                .map_err(|e| backend_error(&e, ctx))?;
            let actual = confirm(|| read("CurrentValue"), |n| *n == wanted).map_err(|e| {
                BackendError::new(
                    e.kind,
                    format!(
                        "number was sent but not confirmed: {}; inspect before retrying",
                        e.message
                    ),
                )
            })?;
            return if actual == wanted {
                Ok(())
            } else {
                Err(BackendError::failed(format!(
                    "sent {wanted}, but the control reads {actual} (rounded or not applied); inspect it before retrying",
                )))
            };
        }
        if !has(IFACE_EDITABLE_TEXT) || !has(IFACE_TEXT) {
            return Err(BackendError::unsupported(
                "the element has no readable editable text or numeric value",
            ));
        }
        let number;
        let text = match value {
            ValueArg::Text(text) => text,
            ValueArg::Number(n) => {
                number = n.to_string();
                &number
            }
            ValueArg::Bool(_) => unreachable!(),
        };
        if !self
            .set_text_contents(el, text)
            .map_err(|e| backend_error(&e, ctx))?
        {
            return Err(BackendError::failed(
                "the element refused the new text (read-only?)",
            ));
        }
        let actual = confirm(|| self.full_text(el), |actual| actual == text).map_err(|e| {
            BackendError::new(
                e.kind,
                format!(
                    "text was sent but not confirmed: {}; inspect before retrying",
                    e.message
                ),
            )
        })?;
        if actual != *text {
            return Err(BackendError::failed(format!(
                "sent {} characters, but the field did not retain the requested text (it reads {} characters); inspect it before retrying",
                text.chars().count(), actual.chars().count(),
            )));
        }
        Ok(())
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

    fn secure_field_state(&self, el: &AtspiRef) -> BackendResult<Vec<u32>> {
        let (role, words) = self.role_and_state(el)
            .map_err(|e| backend_error(&e, "verifying the password field"))?;
        if normalize_atspi_role(&role, false) != "securetextfield" {
            return Err(BackendError::new(ErrorKind::Stale, "the element is not a password field"));
        }
        Ok(words)
    }

    pub(crate) fn secure_length(&self, el: &AtspiRef) -> Option<usize> {
        self.secure_field_state(el).ok()?;
        Some(self.text_count(el).ok()? as usize)
    }

    pub(crate) fn write_secure(&self, el: &AtspiRef, write: SecureWrite<'_>) -> BackendResult<Option<usize>> {
        let words = self.secure_field_state(el)?;
        let qt = self.qt_text(el);
        let offsets = if qt { Offsets::Utf16 } else { Offsets::Scalars };
        let text = match write {
            SecureWrite::Replace(text) | SecureWrite::Insert(text, _) => text,
        };
        if text.as_bytes().contains(&0) {
            return Err(BackendError::failed("AT-SPI cannot write a NUL character"));
        }
        let err = |e| backend_error(&e, "editing the password field");
        if matches!(write, SecureWrite::Replace(_)) {
            if !self.set_text_contents(el, text).map_err(err)? {
                return Err(BackendError::failed("the toolkit refused to replace the password field"));
            }
            return Ok(Some(offsets.of(text)));
        }
        let count = self.text_count(el)?;
        let (start, end) = if matches!(write, SecureWrite::Insert(_, InsertAt::End)) {
            (count, count)
        } else {
            match self.selection_count(el).map_err(err)? {
                0 if state::has(&words, state::FOCUSED) || count == 0 => {
                    let caret = self.caret(el)?;
                    (caret, caret)
                }
                1 => self.selection(el, 0).map_err(err)?,
                _ => return Err(BackendError::unsupported("the password field does not report a usable selection")),
            }
        };
        if start < 0 || end < start || end > count {
            return Err(BackendError::unsupported("the password field reported an invalid selection"));
        }
        let length = i32::try_from(if qt { offsets.of(text) } else { text.len() })
            .map_err(|_| BackendError::failed("the text is too long for AT-SPI"))?;
        let expected = (count - (end - start)) as usize + offsets.of(text);
        if end > start {
            let deleted = self.call(el, IFACE_EDITABLE_TEXT, "DeleteText", &(start, end))
                .and_then(|reply| reply.body().deserialize::<bool>())
                .map_err(err)?;
            if !deleted || self.text_count(el)? != count - (end - start) {
                return Err(BackendError::failed("the password selection was not removed; no new text was sent"));
            }
        }
        if !text.is_empty() && !self.insert_text(el, start, text, length).map_err(err)? {
            return Err(BackendError::failed("the password field refused the text insertion"));
        }
        Ok(Some(expected))
    }

    pub(crate) fn focused_text_length(&self, el: &AtspiRef) -> BackendResult<Option<usize>> {
        let words = self.text_element(el)?;
        if !state::has(&words, state::FOCUSED) || !state::has(&words, state::MULTI_LINE) {
            return Ok(None);
        }
        self.text_count(el).map(|count| Some(count as usize))
    }

    pub(crate) fn qt_text(&self, el: &AtspiRef) -> bool {
        self.toolkit(el) == "qt"
    }

    fn text_snapshot(&self, el: &AtspiRef) -> BackendResult<(String, i32)> {
        let count = self.text_count(el)?;
        let text = block_on(self.text_async(el, 0, count))
            .map_err(|e| backend_error(&e, "reading the whole text"))?;
        Ok((text, count))
    }

    pub(crate) fn full_text(&self, el: &AtspiRef) -> BackendResult<String> {
        let role = block_on(self.role_name_async(el))
            .map_err(|e| backend_error(&e, "identifying the text element"))?;
        if role == "password text" {
            return Err(BackendError::new(
                ErrorKind::Permission,
                "the text of a secure field is not accessible",
            ));
        }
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
        block_on(self.parent_async(el))
    }

    async fn parent_async(&self, el: &AtspiRef) -> BackendResult<Option<AtspiRef>> {
        self.parent_ref(el).await.or_else(|e| {
            let error = backend_error(&e, "reading the element's parent");
            if error.kind == ErrorKind::Unsupported {
                Ok(None)
            } else {
                Err(error)
            }
        })
    }

    pub(super) async fn parent_ref(&self, el: &AtspiRef) -> super::BusResult<Option<AtspiRef>> {
        let reply = self
            .call_async(
                el,
                super::IFACE_PROPERTIES,
                "Get",
                &(IFACE_ACCESSIBLE, "Parent"),
            )
            .await?;
        let body = reply.body();
        let value = body.deserialize::<zbus::zvariant::Value<'_>>()?;
        Ok(reference(Reference::try_from(value)?, self.epoch).filter(|parent| parent != el))
    }

    pub(crate) fn attributes(&self, el: &AtspiRef) -> BackendResult<Vec<(String, String)>> {
        let core = block_on(self.core_async(el, true))
            .map_err(|e| backend_error(&e, "reading element attributes"))?;
        let body = core.interfaces.map(|reply| reply.body());
        let interfaces: Vec<&str> = body
            .as_ref()
            .map(|body| body.deserialize())
            .transpose()
            .map_err(|e| backend_error(&e, "reading element interfaces"))?
            .unwrap_or_default();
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
        let has = |iface| interfaces.contains(&iface);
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

    pub(crate) fn contains_element(&self, ancestor: &AtspiRef, target: &AtspiRef) -> bool {
        let mut current = target.clone();
        for _ in 0..DEPTH_LIMIT {
            if current == *ancestor {
                return true;
            }
            if current.bus != ancestor.bus {
                break;
            }
            let Ok(Some(parent)) = self.parent(&current) else {
                break;
            };
            current = parent;
        }
        false
    }

    pub(crate) fn viewports(&self, root: &AtspiRef, el: &AtspiRef) -> Vec<AtspiRef> {
        let mut parent = el.clone();
        let mut clips = Vec::new();
        for _ in 0..DEPTH_LIMIT {
            let Ok(Some(next)) = self.parent(&parent) else {
                break;
            };
            if next == *root || next.bus != root.bus {
                break;
            }
            if block_on(self.role_name_async(&next)).is_ok_and(|role| {
                matches!(
                    role.as_str(),
                    "scroll pane" | "viewport" | "document web" | "internal frame",
                )
            }) {
                clips.push(next.clone());
            }
            parent = next;
        }
        clips
    }

    /// `ScrollTo(ANYWHERE)` does not move input focus or synthesize wheel events.
    pub(crate) fn scroll_to(&self, el: &AtspiRef) -> BackendResult<bool> {
        self.call(el, IFACE_COMPONENT, "ScrollTo", &(6u32,))
            .and_then(|r| r.body().deserialize())
            .map_err(|e| backend_error(&e, "scrolling the element into view"))
    }

    fn first_collection_match(
        &self, root: &AtspiRef, state: &[i32], roles: &[i32],
    ) -> super::BusResult<Option<AtspiRef>> {
        // Canonical tree order, one result, all bits in each supplied mask.
        let rule = (
            state,
            if state.is_empty() { 0i32 } else { 1i32 },
            BTreeMap::<String, String>::new(),
            0i32,
            roles,
            if roles.is_empty() { 0i32 } else { 1i32 },
            Vec::<String>::new(),
            0i32,
            false,
        );
        let matches = self
            .call(root, COLLECTION, "GetMatches", &(rule, 1u32, 1i32, true))?
            .body().deserialize::<Vec<Reference>>()?;
        Ok(matches.into_iter().find_map(|r| reference(r, self.epoch)))
    }

    pub(in crate::backend::linux) fn collection_has_password(
        &self, root: &AtspiRef,
    ) -> super::BusResult<bool> {
        // ATSPI_ROLE_PASSWORD_TEXT is 40; role masks use 32-bit words.
        self.first_collection_match(root, &[], &[0, 1 << 8, 0, 0]).map(|m| m.is_some())
    }

    pub(crate) fn focused_below(&self, root: &AtspiRef) -> BackendResult<Option<AtspiRef>> {
        if let Ok(Some(found)) = self.first_collection_match(root, &[1i32 << state::FOCUSED, 0], &[]) {
            return Ok(Some(found));
        }
        if let Some(tree) = self.bulk_tree(
            root,
            DEPTH_LIMIT,
            NODE_LIMIT,
            ReadOpts::IDENTITY,
            std::time::Instant::now() + super::CALL_TIMEOUT,
        ) {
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
            WalkKind::Focus,
            |_, words, _| state::has(words, state::FOCUSED),
        )
        .map(|items| items.into_iter().last())
    }

    pub(crate) fn menu_bar(&self, root: &AtspiRef) -> BackendResult<Option<AtspiRef>> {
        if let Some(tree) = self.bulk_tree(
            root,
            DEPTH_LIMIT,
            NODE_LIMIT,
            ReadOpts::IDENTITY,
            std::time::Instant::now() + super::CALL_TIMEOUT,
        ) {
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
            WalkKind::MenuBar,
            |role, _, _| role == "menu bar",
        )
        .map(|v| v.into_iter().next())
    }

    pub(crate) fn open_menus(&self, root: &AtspiRef) -> BackendResult<Vec<AtspiRef>> {
        self.walk(
            std::slice::from_ref(root),
            WalkKind::OpenMenus,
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
        )
    }

    pub(crate) fn top_levels(&self, root: &AtspiRef) -> BusResult<TopLevels> {
        block_on(self.top_levels_async(root))
    }

    pub(in crate::backend::linux) fn top_levels_many(
        &self,
        roots: &[Option<AtspiRef>],
    ) -> Vec<BusResult<TopLevels>> {
        let deadline = std::time::Instant::now() + super::ENUM_TIMEOUT;
        block_on(join_all(roots.iter().map(|root| async move {
            let Some(root) = root else {
                return Ok(Vec::new());
            };
            super::before(deadline, self.top_levels_async(root))
                .await
                .unwrap_or_else(|| Err(super::enumeration_timeout()))
        })))
    }

    async fn top_levels_async(&self, root: &AtspiRef) -> BusResult<TopLevels> {
        let children = self.children_async(root).await?;
        let cores = join_all(children.iter().map(|el| self.core_async(el, false))).await;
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
        kind: WalkKind,
        mut matches: impl FnMut(&str, &[u32], bool) -> bool,
    ) -> BackendResult<Vec<AtspiRef>> {
        let menus = kind == WalkKind::OpenMenus;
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
                        zip(self.role_name_async(el), async {
                            if matches!(kind, WalkKind::MenuBar | WalkKind::MenuItems) {
                                Ok(Vec::new())
                            } else {
                                self.state_words_async(el).await
                            }
                        }),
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
                        if matches!(kind, WalkKind::Focus | WalkKind::MenuBar) {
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
