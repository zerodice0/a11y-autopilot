use super::value_string;
use super::{
    backend_error, state, AtspiRef, Bus, IFACE_APPLICATION, IFACE_EDITABLE_TEXT, IFACE_TEXT,
    ROOT_PATH,
};
use crate::backend::linux::background::{not_sent, Outcome};
use crate::backend::{TakeoverError, TakeoverErrorKind as Kind};
use crate::keys::{Key, KeyCombo, Modifiers};
use futures_lite::future::block_on;
use std::ops::Range;

const EDITABLE: u32 = 7;
const READ_ONLY: u32 = 43;

struct Text {
    value: String,
    count: i32,
    range: Range<usize>,
    units: Range<i32>,
    single_line: bool,
    qt: bool,
}

impl Bus {
    pub(crate) fn background_menu_items(
        &self,
        root: &AtspiRef,
    ) -> crate::backend::BackendResult<Vec<AtspiRef>> {
        let Some(bar) = self.menu_bar(root)? else {
            return Ok(Vec::new());
        };
        self.walk(&[bar], super::WalkKind::MenuItems, |role, _, _| {
            matches!(role, "menu item" | "check menu item" | "radio menu item")
        })
    }

    pub(crate) fn background_owner(&self, el: &AtspiRef) -> Option<u32> {
        self.check_target(el).ok()?;
        block_on(self.process_id_async(&el.bus)).ok()
    }

    pub(crate) fn background_toolkit(&self, el: &AtspiRef) -> (String, String) {
        let root = AtspiRef::new(&el.bus, ROOT_PATH).on_bus(el.epoch);
        let prop = |name| {
            self.get_property(&root, IFACE_APPLICATION, name)
                .ok()
                .and_then(|v| value_string(&v))
                .unwrap_or_default()
        };
        (prop("ToolkitName").to_ascii_lowercase(), prop("Version"))
    }

    fn background_text(&self, el: &AtspiRef) -> Result<Text, TakeoverError> {
        let refuse = |e| not_sent(backend_error(&e, "checking the editable field").message);
        let (role, words) = self.role_and_state(el).map_err(refuse)?;
        if role == "password text" {
            return Err(TakeoverError::new(
                Kind::SecureField,
                "the target is a password field",
            ));
        }
        if !state::has(&words, EDITABLE)
            || !state::has(&words, state::ENABLED)
            || !state::has(&words, state::SENSITIVE)
            || state::has(&words, READ_ONLY)
        {
            return Err(not_sent("the target is not an enabled editable field"));
        }
        let interfaces = self.interfaces(el).map_err(refuse)?;
        if !interfaces.iter().any(|i| i == IFACE_EDITABLE_TEXT) {
            return Err(not_sent("the field does not expose AT-SPI EditableText"));
        }
        let unsupported = |e: crate::backend::BackendError| not_sent(e.message);
        let (value, count) = self.text_snapshot(el).map_err(unsupported)?;
        let qt = self.qt_text(el);
        let offsets = self.offsets(&value, count, qt).map_err(unsupported)?;
        let units = match self.selection_count(el).map_err(refuse)? {
            0 => {
                let caret = self.caret(el).map_err(unsupported)?;
                caret..caret
            }
            1 => {
                let (start, end) = self.selection(el, 0).map_err(refuse)?;
                start..end
            }
            _ => {
                return Err(not_sent(
                    "the toolkit does not report a single usable selection",
                ))
            }
        };
        let range = offsets
            .byte(&value, units.start)
            .zip(offsets.byte(&value, units.end))
            .map(|(start, end)| start..end)
            .ok_or_else(|| {
                not_sent("the caret or selection cannot be mapped to the field's text")
            })?;
        let single_line = state::has(&words, 26);
        Ok(Text {
            value,
            count,
            range,
            units,
            single_line,
            qt,
        })
    }

    pub(crate) fn check_background_text(&self, el: &AtspiRef, text: &str) -> Outcome {
        if text.chars().any(char::is_control) {
            return Err(not_sent(
                "background text editing cannot reproduce control keys",
            ));
        }
        self.background_text(el).map(|_| ())
    }

    fn replace_background_text(&self, el: &AtspiRef, edit: Text, text: &str) -> Outcome {
        let offsets = self
            .offsets(&edit.value, edit.count, edit.qt)
            .map_err(|e| not_sent(e.message))?;
        let end = i32::try_from(offsets.of(text))
            .ok()
            .and_then(|len| edit.units.start.checked_add(len))
            .ok_or_else(|| not_sent("the insertion is too large for AT-SPI text offsets"))?;
        let len = i32::try_from(if edit.qt {
            text.encode_utf16().count()
        } else {
            text.len()
        })
        .map_err(|_| not_sent("the insertion is too large for AT-SPI"))?;
        let failed =
            |e| TakeoverError::failed(backend_error(&e, "editing the background field").message);
        let mut expected = edit.value;
        expected.replace_range(edit.range, text);
        if !edit.units.is_empty() {
            let deleted = self
                .call(
                    el,
                    IFACE_EDITABLE_TEXT,
                    "DeleteText",
                    &(edit.units.start, edit.units.end),
                )
                .and_then(|m| m.body().deserialize::<bool>())
                .map_err(failed)?;
            if !deleted {
                return Err(TakeoverError::failed(
                    "the toolkit refused to delete the selected text",
                ));
            }
        }
        if !text.is_empty()
            && !self
                .insert_text(el, edit.units.start, text, len)
                .map_err(failed)?
        {
            return Err(TakeoverError::failed(
                "the toolkit refused to insert the text",
            ));
        }
        let (actual, _) = self
            .text_snapshot(el)
            .map_err(|e| TakeoverError::failed(e.message))?;
        if actual != expected {
            return Err(TakeoverError::failed(
                "the toolkit did not report the expected text after editing",
            ));
        }
        if self.caret(el).ok() == Some(end) && self.selection_count(el).ok() == Some(0) {
            return Ok(());
        }
        self.set_background_caret(el, end)
    }

    fn set_background_caret(&self, el: &AtspiRef, end: i32) -> Outcome {
        self.call(el, IFACE_TEXT, "SetCaretOffset", &(end,))
            .and_then(|m| m.body().deserialize::<bool>())
            .map_err(|e| {
                TakeoverError::failed(backend_error(&e, "setting the background caret").message)
            })?;
        if self.caret(el).ok() != Some(end) || self.selection_count(el).ok() != Some(0) {
            return Err(TakeoverError::failed(
                "the toolkit did not report the requested caret",
            ));
        }
        Ok(())
    }

    pub(crate) fn type_background_text(&self, el: &AtspiRef, text: &str) -> Outcome {
        if text.chars().any(char::is_control) {
            return Err(not_sent(
                "background text editing cannot reproduce control keys",
            ));
        }
        let edit = self.background_text(el)?;
        self.replace_background_text(el, edit, text)
    }

    pub(crate) fn background_edit_key(&self, el: &AtspiRef, combo: &KeyCombo) -> Outcome {
        let mut edit = self.background_text(el)?;
        let plain = combo.modifiers.is_empty();
        let ctrl = combo.modifiers
            == (Modifiers {
                ctrl: true,
                ..Modifiers::default()
            });
        match combo.key {
            Key::Char('a') if ctrl && edit.single_line => self
                .select_text(el, &edit.value, 0..edit.value.len())
                .map_err(|e| TakeoverError::failed(e.message)),
            Key::Home | Key::End if plain && edit.single_line => self.set_background_caret(
                el,
                if combo.key == Key::Home {
                    0
                } else {
                    edit.count
                },
            ),
            Key::Backspace | Key::ForwardDelete if plain => {
                if edit.range.is_empty() {
                    let backwards = combo.key == Key::Backspace;
                    let at = edit.range.start;
                    if (backwards && at == 0) || (!backwards && at == edit.value.len()) {
                        return Ok(());
                    }
                    // Toolkit deletion can operate on a whole grapheme, or on
                    // the last combining mark. Only stand-alone ASCII is exact.
                    let start = if backwards { at - 1 } else { at };
                    let end = start + 1;
                    if !edit.value.as_bytes()[start].is_ascii_graphic()
                        && edit.value.as_bytes()[start] != b' '
                        || edit
                            .value
                            .as_bytes()
                            .get(end)
                            .is_some_and(|b| !b.is_ascii())
                    {
                        return Err(not_sent(
                            "the adjacent character's deletion cannot be reproduced exactly",
                        ));
                    }
                    edit.range = start..end;
                    let start = if backwards {
                        edit.units.start - 1
                    } else {
                        edit.units.start
                    };
                    edit.units = start..start + 1;
                }
                self.replace_background_text(el, edit, "")
            }
            _ => Err(not_sent(
                "this key has no equivalent accessible text-editing action",
            )),
        }
    }
}
