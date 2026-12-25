//! Prefer equivalent AT-SPI actions, without focusing a widget or changing the
//! clipboard. On verified X11 clients, a separate MPX seat handles native input.
//! Unavailable means no event or action was sent.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_lite::future::block_on;
use zbus::zvariant::Value;

use super::atspi::{state, value_f64, AtspiRef, Bus, IFACE_VALUE};
use super::{desktop_apps, native, process_names, wayland, x11};
use crate::backend::takeover::TextTransaction;
use crate::backend::x11_logic::{session_kind, SessionKind};
use crate::backend::{
    Button, ClickOpts, DragOpts, InputSession, StopCheck, TakeoverError, TakeoverErrorKind as Kind,
    WindowInfo,
};
use crate::keys::{Key, KeyCombo, Modifiers};
use crate::safety;

pub(super) type Outcome = Result<(), TakeoverError>;
type Target = Arc<Mutex<Option<AtspiRef>>>;
const HAS_POPUP: u32 = 42;
const VERTICAL: u32 = 29;
const HORIZONTAL: u32 = 14;

pub(super) fn not_sent(reason: impl Into<String>) -> TakeoverError {
    TakeoverError::new(
        Kind::BackgroundUnavailable,
        format!("{}; no input was sent. Use takeover: true or open the app with desktop_open using private: true", reason.into()),
    )
}

pub(super) fn support(kind: SessionKind, atspi: impl FnOnce() -> bool) -> Result<(), String> {
    match kind {
        SessionKind::Headless => Err(super::NO_DISPLAY.into()),
        SessionKind::X11 | SessionKind::Wayland => {
            if atspi() {
                Ok(())
            } else {
                Err("the desktop accessibility bus is not available for background input".into())
            }
        }
    }
}

pub(super) fn begin(
    window: &WindowInfo<AtspiRef>,
    bus: Option<Arc<Bus>>,
    target: Target,
) -> Result<Box<dyn InputSession>, TakeoverError> {
    let kind = session_kind();
    if kind == SessionKind::Headless {
        return Err(not_sent(super::NO_DISPLAY));
    }
    if desktop_apps::screen_locked() == Some(true) {
        return Err(TakeoverError::new(
            Kind::Obstructed,
            "the Linux desktop is locked",
        ));
    }
    *target.lock().unwrap() = None;
    if kind == SessionKind::X11 && native::window_id(&window.element).is_some() {
        return x11::background::Mpx::new(window, None).map(|s| Box::new(s) as Box<dyn InputSession>);
    }
    let bus = bus.filter(|_| native::window_id(&window.element).is_none())
        .ok_or_else(|| {
            not_sent("the window has no accessible controls or verified X11 input route")
        })?;
    let (toolkit, version) = bus.background_toolkit(&window.element);
    let gtk3 = matches!(toolkit.as_str(), "gtk" | "gail") && version.starts_with("3.");
    let gtk4 = toolkit == "gtk" && version.starts_with("4.");
    let session = Background {
        bus,
        target,
        gtk: gtk3 || gtk4,
        gtk3,
        kind,
        window: window.clone(),
        text: None,
        native_input: None,
        native_text: false,
    };
    session.identity()?;
    Ok(Box::new(session))
}

struct Background {
    bus: Arc<Bus>,
    target: Target,
    gtk: bool,
    gtk3: bool,
    kind: SessionKind,
    window: WindowInfo<AtspiRef>,
    text: Option<AtspiRef>,
    native_input: Option<x11::background::Mpx>,
    native_text: bool,
}

impl Background {
    fn native(&mut self) -> Result<&mut x11::background::Mpx, TakeoverError> {
        if self.native_input.is_none() {
            self.native_input = Some(x11::background::Mpx::new(&self.window, Some(Arc::clone(&self.bus)))?);
        }
        Ok(self.native_input.as_mut().expect("prepared X11 input"))
    }

    fn await_native_keyboard(&mut self) -> Outcome {
        if let Some(native) = &mut self.native_input {
            native.await_keyboard()?;
        }
        Ok(())
    }

    fn native_point(&self, x: f64, y: f64) -> Outcome {
        match self.hit(x, y) {
            Ok(el) => {
                // Leave known secure fields and popup controls on the same
                // refusal path as accessibility input, even for modified clicks.
                let (_, role, words) = self.pointer_role(&self.bus, el)?;
                if clickable(&role) && !available(&words) {
                    return Err(not_sent("the target control is disabled"));
                }
                Ok(())
            }
            Err(error) if error.kind == Kind::BackgroundUnavailable
                && error.message.starts_with("no accessible element in the target is at the point") => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn identity(&self) -> Outcome {
        let mut app = self.window.app.clone();
        let (process, aliases) = process_names(app.pid, &app.name);
        app.process = process;
        app.aliases.extend(aliases);
        if let Some(reason) = safety::forbidden_reason(&app) {
            return Err(TakeoverError::new(Kind::Obstructed, reason));
        }
        if self.bus.background_owner(&self.window.element) != Some(app.pid) {
            return Err(TakeoverError::new(
                Kind::Obstructed,
                "the target's AT-SPI process changed or disappeared",
            ));
        }
        let (_, words) = self
            .bus
            .role_and_state(&self.window.element)
            .map_err(|e| not_sent(format!("cannot verify the target window: {e}")))?;
        if state::has(&words, state::DEFUNCT)
            || state::has(&words, state::STALE)
            || state::has(&words, state::ICONIFIED)
        {
            return Err(not_sent(
                "the target accessibility window is defunct, stale or minimized",
            ));
        }
        Ok(())
    }

    fn in_window(&self, bus: &Bus, mut el: AtspiRef) -> Result<AtspiRef, TakeoverError> {
        let root = &self.window.element;
        let original = el.clone();
        for _ in 0..64 {
            if el == *root {
                return Ok(original);
            }
            if el.bus != root.bus || el.epoch != root.epoch {
                break;
            }
            let Some(parent) = bus.parent(&el).map_err(|e| not_sent(e.message))? else {
                break;
            };
            el = parent;
        }
        Err(not_sent(
            "the accessible element is not a descendant of the target window",
        ))
    }

    fn hit(&self, x: f64, y: f64) -> Result<AtspiRef, TakeoverError> {
        let (x, y, coords) = if self.kind == SessionKind::Wayland {
            let (left, top) = wayland::background_origin(&self.window, Some((x, y)))?;
            (x - left, y - top, 1)
        } else {
            x11::background::verify_point(&self.bus, &self.window, x, y)?;
            (x, y, 0)
        };
        if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&x)
            || !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&y)
        {
            return Err(TakeoverError::new(
                Kind::Offscreen,
                "the point is outside AT-SPI coordinates",
            ));
        }
        let bus = &self.bus;
        let el = bus
            .hit_test(
                &self.window.element,
                x.floor() as i32,
                y.floor() as i32,
                coords,
            )
            .map_err(|e| not_sent(e.message))?
            .ok_or_else(|| not_sent("no accessible element in the target is at the point"))?;
        self.in_window(bus, el)
    }

    fn pointer_role(
        &self,
        bus: &Bus,
        mut el: AtspiRef,
    ) -> Result<(AtspiRef, String, Vec<u32>), TakeoverError> {
        // Labels and icons can sit inside a button. Check ancestors too so
        // a label in a combo box cannot be used to open a popup in the back.
        let mut rank = 0;
        let mut leaf = None;
        for _ in 0..64 {
            let (role, words) = bus
                .role_and_state(&el)
                .map_err(|e| not_sent(e.to_string()))?;
            if state::has(&words, HAS_POPUP) || role.contains("menu") || role == "combo box" {
                return Err(not_sent(
                    "the element may open a popup and take the desktop keyboard",
                ));
            }
            if role == "password text" {
                return Err(TakeoverError::new(
                    Kind::SecureField,
                    "the point is in a password field",
                ));
            }
            let next_rank = if clickable(&role) {
                2
            } else if matches!(
                role.as_str(),
                "label" | "icon" | "image" | "static" | "filler"
            ) {
                0
            } else {
                1
            };
            if next_rank > rank {
                rank = next_rank;
                leaf = Some((el.clone(), role, words));
            }
            if el == self.window.element {
                return leaf
                    .ok_or_else(|| not_sent("no accessible control was found at the point"));
            }
            el = bus
                .parent(&el)
                .map_err(|e| not_sent(e.message))?
                .ok_or_else(|| not_sent("the control no longer belongs to the target"))?;
        }
        Err(not_sent(
            "the toolkit did not resolve the pointer's accessible ancestors",
        ))
    }

    fn accessible_click(&self, x: f64, y: f64, opts: &ClickOpts) -> Outcome {
        if *opts != ClickOpts::default() {
            return Err(not_sent(
                "only a plain left click has an equivalent accessible action",
            ));
        }
        let bus = &self.bus;
        let (el, role, words) = self.pointer_role(bus, self.hit(x, y)?)?;
        if !clickable(&role) || !available(&words) || !state::has(&words, state::SHOWING) {
            return Err(not_sent(
                "the element has no known equivalent to a plain left click",
            ));
        }
        let actions = block_on(bus.actions_async(&el)).map_err(|e| not_sent(e.to_string()))?;
        let action = actions
            .names
            .iter()
            .position(|name| activation(name))
            .ok_or_else(|| not_sent("the element does not expose an activation action"))?;
        send_action(bus, &el, action)
    }

    fn focused(&self, bus: &Bus) -> Result<Option<AtspiRef>, TakeoverError> {
        bus.focused_below(&self.window.element)
            .map_err(|e| not_sent(e.message))?
            .map(|el| self.in_window(bus, el))
            .transpose()
    }

    fn shortcut(&self, bus: &Bus, combo: &KeyCombo) -> Outcome {
        // GTK3's ATK bridge can raise a critical in DoAction on menu items
        // when the menu is closed, even though it advertises the action.
        if self.gtk3 {
            return Err(not_sent("GTK3 cannot safely activate a closed menu item"));
        }
        let items = bus
            .background_menu_items(&self.window.element)
            .map_err(|e| not_sent(e.message))?;
        let mut matched = None;
        for el in &items {
            let (role, words) = bus
                .role_and_state(el)
                .map_err(|e| not_sent(e.to_string()))?;
            if !matches!(
                role.as_str(),
                "menu item" | "check menu item" | "radio menu item"
            ) || !available(&words)
                || state::has(&words, HAS_POPUP)
                || !bus
                    .children(el)
                    .map_err(|e| not_sent(e.to_string()))?
                    .is_empty()
            {
                continue;
            }
            let actions = block_on(bus.actions_async(el)).map_err(|e| not_sent(e.to_string()))?;
            for (i, ((_, _, binding), name)) in
                actions.localized.iter().zip(&actions.names).enumerate()
            {
                if activation(name)
                    && accelerator(binding) == Some(*combo)
                    && matched.replace((el, i)).is_some()
                {
                    return Err(not_sent(
                        "more than one menu item has the requested shortcut",
                    ));
                }
            }
        }
        let (el, action) = matched
            .ok_or_else(|| not_sent("the window exposes no equivalent key or menu shortcut"))?;
        let el = self.in_window(bus, el.clone())?;
        send_action(bus, &el, action)
    }

    fn accessible_scroll(&self, x: f64, y: f64, dx: f64, dy: f64, modifiers: Modifiers) -> Outcome {
        if !self.gtk || !modifiers.is_empty() || (dx != 0.0 && dy != 0.0) {
            return Err(not_sent(
                "no equivalent single-axis GTK scrollbar action is available",
            ));
        }
        let (delta, orientation) = if dy != 0.0 {
            (dy, VERTICAL)
        } else {
            (dx, HORIZONTAL)
        };
        if delta == 0.0 {
            return Ok(());
        }
        let bus = &self.bus;
        let hit = self.hit(x, y)?;
        self.pointer_role(bus, hit.clone())?;
        let mut el = hit;
        for _ in 0..64 {
            let (role, _) = bus
                .role_and_state(&el)
                .map_err(|e| not_sent(e.to_string()))?;
            if role == "scroll pane" {
                let mut scrollbar = None;
                for child in bus.children(&el).map_err(|e| not_sent(e.to_string()))? {
                    let (role, words) = bus
                        .role_and_state(&child)
                        .map_err(|e| not_sent(e.to_string()))?;
                    if role == "scroll bar"
                        && available(&words)
                        && state::has(&words, orientation)
                        && scrollbar.replace(child).is_some()
                    {
                        return Err(not_sent(
                            "the scroll pane has more than one scrollbar on this axis",
                        ));
                    }
                }
                let scrollbar = scrollbar
                    .ok_or_else(|| not_sent("the scroll pane exposes no matching scrollbar"))?;
                let scrollbar = self.in_window(bus, scrollbar)?;
                let value = |name| {
                    bus.get_property(&scrollbar, IFACE_VALUE, name)
                        .ok()
                        .and_then(|v| value_f64(&v))
                        .filter(|v| v.is_finite())
                };
                let (Some(current), Some(min), Some(max)) = (
                    value("CurrentValue"),
                    value("MinimumValue"),
                    value("MaximumValue"),
                ) else {
                    return Err(not_sent(
                        "the scrollbar does not expose a numeric adjustment",
                    ));
                };
                if max < min {
                    return Err(not_sent("the scrollbar adjustment has invalid bounds"));
                }
                let new = (current + delta).clamp(min, max);
                if current == new {
                    return Ok(());
                }
                bus.set_property(&scrollbar, IFACE_VALUE, "CurrentValue", Value::F64(new))
                    .map_err(|e| {
                        TakeoverError::failed(format!("setting the scrollbar adjustment: {e}"))
                    })?;
                if value("CurrentValue").is_some_and(|actual| (actual - new).abs() <= 0.5) {
                    return Ok(());
                }
                return Err(TakeoverError::failed(
                    "the toolkit did not report the requested scrollbar offset",
                ));
            }
            if el == self.window.element {
                break;
            }
            let Some(parent) = bus.parent(&el).map_err(|e| not_sent(e.message))? else {
                break;
            };
            el = parent;
        }
        Err(not_sent("no accessible scroll pane contains the point"))
    }

    fn take_target(&self) -> Option<AtspiRef> {
        self.target.lock().unwrap().take()
    }

    fn check_key_start(&self, stop: &mut StopCheck<'_>) -> Outcome {
        self.identity()?;
        if crate::policy::has_secure_recipient::<AtspiRef>() {
            self.take_target();
            return Err(not_sent("the background keyboard editor cannot edit a password field without reading it"));
        }
        if stop() {
            return Err(TakeoverError::new(Kind::Stopped, "background key was stopped"));
        }
        Ok(())
    }

    fn nonsecure_key_focus(&self) -> Result<Option<AtspiRef>, TakeoverError> {
        let focused = self.focused(&self.bus)?;
        if let Some(el) = &focused {
            let (role, _) = self.bus
                .role_and_state(el)
                .map_err(|e| not_sent(e.to_string()))?;
            if role == "password text" {
                return Err(TakeoverError::new(
                    Kind::SecureField,
                    "the target's focused field is a password field",
                ));
            }
        }
        Ok(focused)
    }
}

fn available(words: &[u32]) -> bool {
    state::has(words, state::ENABLED) && state::has(words, state::SENSITIVE)
}

fn clickable(role: &str) -> bool {
    matches!(
        role,
        "button" | "push button" | "check box" | "radio button" | "toggle button" | "link"
    )
}

fn activation(name: &str) -> bool {
    matches!(name, "click" | "press" | "activate" | "toggle")
}

fn accelerator(binding: &str) -> Option<KeyCombo> {
    // AT-SPI uses mnemonic; menu navigation sequence; accelerator. Only the
    // accelerator is independent of a popup and therefore safe to invoke.
    let mut tail = binding.split(';').nth(2)?.trim();
    let mut spec = String::new();
    while let Some(rest) = tail.strip_prefix('<') {
        let (modifier, remaining) = rest.split_once('>')?;
        spec.push_str(modifier);
        spec.push('+');
        tail = remaining;
    }
    spec.push_str(tail);
    KeyCombo::parse(&spec).ok()
}

fn send_action(bus: &Bus, el: &AtspiRef, action: usize) -> Outcome {
    if bus.do_action(el, action as i32).map_err(|e| {
        TakeoverError::failed(format!("sending the background accessibility action: {e}"))
    })? {
        Ok(())
    } else {
        Err(TakeoverError::failed(
            "the toolkit refused the background accessibility action",
        ))
    }
}

impl InputSession for Background {
    fn click(&mut self, x: f64, y: f64, opts: &ClickOpts, stop: &mut StopCheck<'_>) -> Outcome {
        self.identity()?;
        if opts.opens_menu || (self.kind != SessionKind::X11 && (opts.button == Button::Right || opts.modifiers.ctrl)) {
            return Err(not_sent(
                "the click could open a popup and take the desktop keyboard",
            ));
        }
        if stop() {
            return Err(TakeoverError::new(
                Kind::Stopped,
                "background click was stopped",
            ));
        }
        let translated = self.accessible_click(x, y, opts);
        if self.kind == SessionKind::X11 && matches!(&translated, Err(e) if e.kind == Kind::BackgroundUnavailable) {
            self.native_point(x, y)?;
            return self.native()?.click(x, y, opts, stop);
        }
        translated
    }

    fn move_to(&mut self, x: f64, y: f64, stop: &mut StopCheck<'_>) -> Outcome {
        if self.kind != SessionKind::X11 {
            return Err(not_sent("this desktop has no verified window-scoped pointer motion"));
        }
        self.identity()?;
        self.native_point(x, y)?;
        self.native()?.move_to(x, y, stop)
    }

    fn drag(&mut self, path: &[(f64, f64)], opts: &DragOpts, stop: &mut StopCheck<'_>) -> Outcome {
        if self.kind != SessionKind::X11 {
            return Err(not_sent("this desktop has no verified window-scoped dragging"));
        }
        self.identity()?;
        for &(x, y) in path {
            self.native_point(x, y)?;
        }
        self.native()?.drag(path, opts, stop)
    }

    fn scroll(
        &mut self,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        modifiers: Modifiers,
        stop: &mut StopCheck<'_>,
    ) -> Outcome {
        self.identity()?;
        let translated = self.accessible_scroll(x, y, dx, dy, modifiers);
        if self.kind == SessionKind::X11 && matches!(&translated, Err(e) if e.kind == Kind::BackgroundUnavailable) {
            self.native_point(x, y)?;
            return self.native()?.scroll(x, y, dx, dy, modifiers, stop);
        }
        translated
    }

    fn hold_keys(&mut self, combos: &[KeyCombo], hold: Duration, stop: &mut StopCheck<'_>) -> Outcome {
        if let [combo] = combos {
            return self.key(combo, hold, stop);
        }
        if self.kind != SessionKind::X11 {
            return Err(not_sent("the accessibility route cannot hold multiple physical keys"));
        }
        self.check_key_start(stop)?;
        if self.take_target().is_some() {
            return Err(not_sent("the accessibility route cannot hold multiple physical keys on a specific element"));
        }
        self.await_native_keyboard()?;
        self.nonsecure_key_focus()?;
        self.native()?.hold_keys(combos, hold, stop)
    }

    fn key(&mut self, combo: &KeyCombo, hold: Duration, stop: &mut StopCheck<'_>) -> Outcome {
        self.check_key_start(stop)?;
        if combo.modifiers.meta
            || (combo.modifiers.alt && matches!(combo.key, Key::Tab | Key::F(_)))
            || matches!(combo.key, Key::F(10) | Key::Escape)
        {
            return Err(not_sent("the key can open or switch a desktop popup"));
        }
        if let Some(el) = self.take_target() {
            if !hold.is_zero() {
                return Err(not_sent("AT-SPI cannot hold a keyboard key"));
            }
            let bus = &self.bus;
            let el = self.in_window(bus, el)?;
            return bus.background_edit_key(&el, combo);
        }
        self.await_native_keyboard()?;
        let focused = self.nonsecure_key_focus()?;
        let bus = &self.bus;
        let shortcut =
            if hold.is_zero() && (matches!(combo.key, Key::F(_)) || !combo.modifiers.is_empty()) {
                // A matched action is sent to the menu item rather than to an
                // unknown keyboard recipient, even when no widget reports focus.
                let result = self.shortcut(bus, combo);
                match result {
                    Err(e) if e.kind == Kind::BackgroundUnavailable => Some(e),
                    result => return result,
                }
            } else {
                None
            };
        let translated = if !hold.is_zero() {
            Err(not_sent("AT-SPI cannot hold a keyboard key"))
        } else if let Some(el) = focused {
            bus.background_edit_key(&el, combo)
        } else {
            Err(shortcut
                .unwrap_or_else(|| not_sent("the toolkit reports no keyboard focus in the target")))
        };
        if self.kind == SessionKind::X11 && matches!(&translated, Err(e) if e.kind == Kind::BackgroundUnavailable) {
            return self.native()?.key(combo, hold, stop);
        }
        translated
    }

    fn check_text(&mut self, text: &str) -> Outcome {
        self.identity()?;
        self.text = None;
        self.native_text = false;
        if crate::policy::has_secure_recipient::<AtspiRef>() {
            return Err(not_sent("the background keyboard editor cannot edit a password field without reading it"));
        }
        let explicit = self.take_target();
        let from_focus = explicit.is_none();
        if from_focus {
            self.await_native_keyboard()?;
        }
        let bus = &self.bus;
        let translated: Result<AtspiRef, TakeoverError> = (|| {
            let el = match explicit {
                Some(el) => self.in_window(bus, el)?,
                None => self.focused(bus)?.ok_or_else(|| not_sent("the toolkit did not report an editable focus in the target; specify the text field as target"))?,
            };
            bus.check_background_text(&el, text)?;
            Ok(el)
        })();
        match translated {
            Ok(el) => self.text = Some(el),
            Err(e) if self.kind == SessionKind::X11 && from_focus && e.kind == Kind::BackgroundUnavailable => {
                self.native()?.check_text(text)?;
                self.native_text = true;
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }

    fn type_text(&mut self, text: &str) -> Outcome {
        self.identity()?;
        if self.native_text {
            return self.native()?.type_text(text);
        }
        let el = self
            .text
            .clone()
            .ok_or_else(|| not_sent("the text was not preflighted"))?;
        let el = self.in_window(&self.bus, el)?;
        self.bus.type_background_text(&el, text)
    }

    fn type_transaction(&mut self, run: &mut TextTransaction<'_>) -> Outcome {
        if self.native_text {
            return self.native()?.type_transaction(run);
        }
        run(&mut |piece| self.type_text(piece))
    }

    fn end(&mut self) -> Vec<String> {
        self.native_input.take().map_or_else(Vec::new, |mut native| native.end())
    }
}
