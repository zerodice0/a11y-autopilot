//! Takeover on X11: real keyboard and pointer input through XTest.
//!
//! The banner (a child process, see `crate::banner`) comes first. Then the
//! takeover notes which window is active and where the pointer is, and activates
//! the target's window (`_NET_ACTIVE_WINDOW`). It ends by closing the banner and
//! giving the user back the active window and the pointer position, except where
//! the user has moved on themselves meanwhile.
//!
//! Wayland is refused: a Wayland compositor accepts no synthetic input from a
//! client, and XTest only reaches X clients running under XWayland.
//!
//! Positions come from the accessibility API (AT-SPI component extents, in
//! screen coordinates, which are real on X11). Every input first checks that the
//! banner is up and that the target's app is the active one, and for the keyboard
//! that no password field has the focus.

use std::collections::{HashSet, VecDeque};
use std::fmt::Display;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{
    self, AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, EventMask,
    InputFocus, StackMode, Window,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::CURRENT_TIME;

use super::atspi::{state, AtspiRef, Bus};
use crate::backend::takeover::{Rect, Takeover, TakeoverError, TakeoverErrorKind as Kind};
use crate::backend::x11_logic::{
    char_keysym, keysym, pick_window, session_kind, KeyMap, KeyStroke, SessionKind,
    WindowCandidate, KEYSYM_ALT_L, KEYSYM_CONTROL_L, KEYSYM_SHIFT_L, KEYSYM_SUPER_L,
};
use crate::backend::WindowInfo;
use crate::banner::Banner;
use crate::keys::KeyCombo;
use crate::roles::normalize_atspi_role;

/// How long the window manager gets to make the target's window the active one.
const ACTIVATE_WAIT: Duration = Duration::from_millis(1500);
/// A key press is held this long.
const KEY_HOLD: Duration = Duration::from_millis(10);
/// After a keyboard mapping change, clients need a moment to learn about it.
const MAPPING_SETTLE: Duration = Duration::from_millis(25);
/// Pause between two typed characters.
const TYPE_PACE: Duration = Duration::from_millis(3);
/// The pointer may be this far from where the takeover left it and still count
/// as untouched, in pixels.
const CURSOR_TOLERANCE: i32 = 3;
/// How long the list of password fields of the window is trusted.
const PASSWORD_RESCAN_INTERVAL: Duration = Duration::from_millis(250);
/// Limits of one walk of the window's accessibility tree for password fields.
const PASSWORD_SCAN_NODES: usize = 3000;
const PASSWORD_SCAN_BUDGET: Duration = Duration::from_millis(1500);

// X11 core event types for XTest.
const KEY_PRESS: u8 = xproto::KEY_PRESS_EVENT;
const KEY_RELEASE: u8 = xproto::KEY_RELEASE_EVENT;
const BUTTON_PRESS: u8 = xproto::BUTTON_PRESS_EVENT;
const BUTTON_RELEASE: u8 = xproto::BUTTON_RELEASE_EVENT;
const MOTION_NOTIFY: u8 = xproto::MOTION_NOTIFY_EVENT;

fn x<T, E: Display>(result: Result<T, E>, what: &str) -> Result<T, String> {
    result.map_err(|e| format!("{what}: {e}"))
}

struct Atoms {
    net_active_window: u32,
    net_client_list: u32,
    net_supported: u32,
    net_wm_pid: u32,
    net_wm_name: u32,
    utf8_string: u32,
}

/// A connection to the X server with what the takeover needs of it.
struct Xserver {
    conn: RustConnection,
    root: Window,
    width: i32,
    height: i32,
    atoms: Atoms,
}

impl Xserver {
    fn connect() -> Result<Xserver, String> {
        let (conn, screen_num) = x(
            RustConnection::connect(None),
            "cannot connect to the X server",
        )?;
        let (root, width, height) = {
            let screen = &conn.setup().roots[screen_num];
            (
                screen.root,
                i32::from(screen.width_in_pixels),
                i32::from(screen.height_in_pixels),
            )
        };
        // Without XTest there is no way to send input.
        x(
            x(conn.xtest_get_version(2, 2), "XTEST")?.reply(),
            "the X server has no XTEST extension",
        )?;
        let atom = |name: &str| -> Result<u32, String> {
            let reply = x(conn.intern_atom(false, name.as_bytes()), name)?;
            Ok(x(reply.reply(), name)?.atom)
        };
        let atoms = Atoms {
            net_active_window: atom("_NET_ACTIVE_WINDOW")?,
            net_client_list: atom("_NET_CLIENT_LIST")?,
            net_supported: atom("_NET_SUPPORTED")?,
            net_wm_pid: atom("_NET_WM_PID")?,
            net_wm_name: atom("_NET_WM_NAME")?,
            utf8_string: atom("UTF8_STRING")?,
        };
        Ok(Xserver {
            conn,
            root,
            width,
            height,
            atoms,
        })
    }

    /// The 32-bit values of a property, empty when it is not set.
    fn property_u32(&self, window: Window, property: u32, kind: impl Into<u32>) -> Vec<u32> {
        let Ok(cookie) = self
            .conn
            .get_property(false, window, property, kind, 0, 8192)
        else {
            return Vec::new();
        };
        cookie
            .reply()
            .ok()
            .and_then(|r| r.value32().map(|values| values.collect()))
            .unwrap_or_default()
    }

    fn property_text(&self, window: Window, property: u32, kind: impl Into<u32>) -> Option<String> {
        let reply = self
            .conn
            .get_property(false, window, property, kind, 0, 1024)
            .ok()?
            .reply()
            .ok()?;
        (!reply.value.is_empty()).then(|| String::from_utf8_lossy(&reply.value).into_owned())
    }

    /// Whether the window manager implements `_NET_ACTIVE_WINDOW`.
    fn ewmh_active_window(&self) -> bool {
        self.property_u32(self.root, self.atoms.net_supported, AtomEnum::ATOM)
            .contains(&self.atoms.net_active_window)
    }

    fn active_window(&self) -> Option<Window> {
        self.property_u32(self.root, self.atoms.net_active_window, AtomEnum::WINDOW)
            .first()
            .copied()
            .filter(|&w| w != 0)
    }

    fn window_pid(&self, window: Window) -> Option<u32> {
        self.property_u32(window, self.atoms.net_wm_pid, AtomEnum::CARDINAL)
            .first()
            .copied()
    }

    fn window_title(&self, window: Window) -> Option<String> {
        self.property_text(window, self.atoms.net_wm_name, self.atoms.utf8_string)
            .or_else(|| self.property_text(window, AtomEnum::WM_NAME.into(), AtomEnum::STRING))
    }

    /// Position and size of a window in screen coordinates.
    fn window_rect(&self, window: Window) -> Option<Rect> {
        let geometry = self.conn.get_geometry(window).ok()?.reply().ok()?;
        let origin = self
            .conn
            .translate_coordinates(window, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        Some(Rect::new(
            f64::from(origin.dst_x),
            f64::from(origin.dst_y),
            f64::from(geometry.width),
            f64::from(geometry.height),
        ))
    }

    /// The application windows: the window manager's client list, or the
    /// children of the root window when there is no window manager.
    fn window_candidates(&self) -> Vec<WindowCandidate> {
        let mut ids = self.property_u32(self.root, self.atoms.net_client_list, AtomEnum::WINDOW);
        if ids.is_empty() {
            ids = self
                .conn
                .query_tree(self.root)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|tree| tree.children)
                .unwrap_or_default();
        }
        ids.into_iter()
            .map(|id| WindowCandidate {
                id,
                pid: self.window_pid(id),
                title: self.window_title(id).unwrap_or_default(),
                rect: self.window_rect(id),
            })
            .collect()
    }

    /// The monitors, or the whole root window when RandR does not say.
    fn monitors(&self) -> Vec<Rect> {
        let monitors = self
            .conn
            .randr_get_monitors(self.root, true)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| {
                r.monitors
                    .iter()
                    .map(|m| {
                        Rect::new(
                            f64::from(m.x),
                            f64::from(m.y),
                            f64::from(m.width),
                            f64::from(m.height),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if monitors.is_empty() {
            vec![Rect::new(
                0.0,
                0.0,
                f64::from(self.width),
                f64::from(self.height),
            )]
        } else {
            monitors
        }
    }

    fn pointer(&self) -> Option<(i32, i32)> {
        let reply = self
            .conn
            .query_pointer(self.root)
            .ok()
            .and_then(|c| c.reply().ok())?;
        Some((i32::from(reply.root_x), i32::from(reply.root_y)))
    }

    fn keymap(&self) -> Result<KeyMap, String> {
        let (min, max) = {
            let setup = self.conn.setup();
            (setup.min_keycode, setup.max_keycode)
        };
        let reply = x(
            x(
                self.conn.get_keyboard_mapping(min, max - min + 1),
                "reading the keyboard mapping",
            )?
            .reply(),
            "reading the keyboard mapping",
        )?;
        Ok(KeyMap {
            min_keycode: min,
            keysyms_per_keycode: usize::from(reply.keysyms_per_keycode),
            keysyms: reply.keysyms,
        })
    }

    /// Waits until the server has handled everything sent so far.
    fn sync(&self) {
        if let Ok(cookie) = self.conn.get_input_focus() {
            let _ = cookie.reply();
        }
    }

    fn fake(&self, kind: u8, detail: u8, root_x: i16, root_y: i16) -> Result<(), String> {
        x(
            self.conn
                .xtest_fake_input(kind, detail, 0, self.root, root_x, root_y, 0),
            "sending input",
        )?;
        Ok(())
    }

    fn move_pointer(&self, to_x: i32, to_y: i32) -> Result<(), String> {
        self.fake(MOTION_NOTIFY, 0, to_x as i16, to_y as i16)?;
        x(self.conn.flush(), "sending input")?;
        // The input is only delivered once the server has handled the request.
        self.sync();
        Ok(())
    }

    fn key(&self, keycode: u8, down: bool) -> Result<(), String> {
        self.fake(if down { KEY_PRESS } else { KEY_RELEASE }, keycode, 0, 0)?;
        x(self.conn.flush(), "sending input")
    }

    fn button(&self, down: bool) -> Result<(), String> {
        self.fake(if down { BUTTON_PRESS } else { BUTTON_RELEASE }, 1, 0, 0)?;
        x(self.conn.flush(), "sending input")
    }

    /// Asks the window manager to make `window` the active window, or, where there
    /// is none, raises it and gives it the input focus.
    fn activate(&self, window: Window) -> Result<(), String> {
        if self.ewmh_active_window() {
            // Source 2: a pager, that is, a request of the user and not of an app.
            let event = ClientMessageEvent::new(
                32,
                window,
                self.atoms.net_active_window,
                [2u32, CURRENT_TIME, 0, 0, 0],
            );
            x(
                self.conn.send_event(
                    false,
                    self.root,
                    EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                    event,
                ),
                "activating the window",
            )?;
            x(self.conn.flush(), "activating the window")?;
            let deadline = Instant::now() + ACTIVATE_WAIT;
            while Instant::now() < deadline {
                if self.active_window() == Some(window) {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(20));
            }
            return Err("the window manager did not activate the window".to_string());
        }
        x(
            self.conn.configure_window(
                window,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            ),
            "raising the window",
        )?;
        x(
            self.conn
                .set_input_focus(InputFocus::PARENT, window, CURRENT_TIME),
            "focusing the window",
        )?;
        x(self.conn.flush(), "focusing the window")?;
        self.sync();
        Ok(())
    }
}

/// Whether synthetic input can work in this session.
pub fn support() -> Result<(), TakeoverError> {
    match session_kind() {
        SessionKind::Wayland => Err(TakeoverError::unavailable(
            "this is a Wayland session, which accepts no synthetic keyboard or pointer input from here; only X11 sessions do",
        )),
        SessionKind::Headless => Err(TakeoverError::unavailable(
            "no display is set (DISPLAY), so there is nothing to send input to",
        )),
        SessionKind::X11 => Xserver::connect()
            .map(|_| ())
            .map_err(TakeoverError::unavailable),
    }
}

/// The password fields of a window and whether the whole tree was searched.
struct PasswordScan {
    fields: Vec<AtspiRef>,
    /// False when a limit stopped the walk before every element had been seen.
    complete: bool,
}

/// Looks for the password fields below `root`, up to a limit of nodes and time.
fn scan_password_fields(bus: &Bus, root: &AtspiRef) -> PasswordScan {
    let deadline = Instant::now() + PASSWORD_SCAN_BUDGET;
    let mut fields = Vec::new();
    let mut seen: HashSet<AtspiRef> = HashSet::new();
    let mut queue = VecDeque::from([root.clone()]);
    seen.insert(root.clone());
    let mut visited = 0;
    while let Some(element) = queue.pop_front() {
        if visited >= PASSWORD_SCAN_NODES || Instant::now() >= deadline {
            return PasswordScan {
                fields,
                complete: false,
            };
        }
        visited += 1;
        // An element that cannot be read any more is gone, and so are its children.
        let Ok((role, _)) = bus.role_and_state(&element) else {
            continue;
        };
        if normalize_atspi_role(&role, false) == "securetextfield" {
            fields.push(element.clone());
        }
        if let Ok(children) = bus.children(&element) {
            for child in children {
                if seen.insert(child.clone()) {
                    queue.push_back(child);
                }
            }
        }
    }
    PasswordScan {
        fields,
        complete: true,
    }
}

pub struct X11Takeover {
    server: Xserver,
    bus: Arc<Bus>,
    window_ref: AtspiRef,
    target_pid: u32,
    target_name: String,
    /// The X window of the target.
    window: Window,
    monitors: Vec<Rect>,
    banner: Option<Banner>,
    previous_active: Option<Window>,
    previous_pointer: Option<(i32, i32)>,
    /// Where the last click left the pointer; `None` while it is untouched.
    last_pointer: Option<(i32, i32)>,
    password_fields: Vec<AtspiRef>,
    /// Whether the last search for password fields saw the whole window.
    password_scan_complete: bool,
    password_scan_at: Option<Instant>,
    ended: bool,
}

/// Starts a takeover in the app of `window`. Nothing stays changed when it fails.
pub fn begin(bus: Arc<Bus>, window: &WindowInfo<AtspiRef>) -> Result<X11Takeover, TakeoverError> {
    support()?;
    let server = Xserver::connect().map_err(TakeoverError::unavailable)?;
    let banner = Banner::start().map_err(|m| TakeoverError::new(Kind::Banner, m))?;

    let extents = bus
        .extents(&window.element)
        .ok()
        .map(|(x, y, w, h)| Rect::new(f64::from(x), f64::from(y), f64::from(w), f64::from(h)));
    let candidates = server.window_candidates();
    let Some(x_window) = pick_window(&candidates, window.app.pid, &window.title, extents.as_ref())
    else {
        return Err(TakeoverError::new(
            Kind::Activation,
            format!(
                "no X window of {} (pid {}) matches the window \"{}\"",
                window.app.name, window.app.pid, window.title
            ),
        ));
    };

    let takeover = X11Takeover {
        monitors: server.monitors(),
        previous_active: server.active_window().filter(|&w| w != x_window),
        previous_pointer: server.pointer(),
        server,
        bus,
        window_ref: window.element.clone(),
        target_pid: window.app.pid,
        target_name: window.app.name.clone(),
        window: x_window,
        banner: Some(banner),
        last_pointer: None,
        password_fields: Vec::new(),
        password_scan_complete: false,
        password_scan_at: None,
        ended: false,
    };
    // On failure `takeover` is dropped here, which closes the banner again.
    takeover
        .server
        .activate(x_window)
        .map_err(|m| TakeoverError::new(Kind::Activation, m))?;
    Ok(takeover)
}

impl X11Takeover {
    fn on_screen(&self, px: f64, py: f64) -> bool {
        self.monitors.iter().any(|m| m.contains(px, py))
    }

    /// Whether a password field of the window has the keyboard focus. An error
    /// when that cannot be ruled out because the window has too many elements to
    /// search in the time allowed.
    fn password_field_has_focus(&mut self) -> Result<bool, String> {
        let stale = self
            .password_scan_at
            .is_none_or(|at| at.elapsed() > PASSWORD_RESCAN_INTERVAL);
        if stale {
            let scan = scan_password_fields(&self.bus, &self.window_ref);
            self.password_fields = scan.fields;
            self.password_scan_complete = scan.complete;
            self.password_scan_at = Some(Instant::now());
        }
        for field in &self.password_fields {
            match self.bus.role_and_state(field) {
                Ok((_, words)) if state::has(&words, state::FOCUSED) => return Ok(true),
                // A field that is gone has no focus.
                _ => {}
            }
        }
        if self.password_scan_complete {
            Ok(false)
        } else {
            Err(format!(
                "the window has more than {PASSWORD_SCAN_NODES} accessibility elements or takes longer than {} ms to read",
                PASSWORD_SCAN_BUDGET.as_millis()
            ))
        }
    }

    /// The checks every input makes first. Fails, and sends nothing, when the
    /// banner is gone, another app's window is active, or (keyboard) a password
    /// field has the focus.
    fn ready(&mut self, keyboard: bool) -> Result<(), TakeoverError> {
        let banner_up = self.banner.as_mut().is_some_and(Banner::is_running);
        if !banner_up {
            return Err(TakeoverError::new(
                Kind::Banner,
                "the takeover banner is not on screen any more; nothing is sent without it",
            ));
        }
        if self.server.ewmh_active_window() {
            match self.server.active_window() {
                Some(active) if active == self.window => {}
                Some(active) if self.server.window_pid(active) == Some(self.target_pid) => {}
                other => {
                    let who = other
                        .and_then(|w| self.server.window_title(w))
                        .unwrap_or_else(|| "no window".to_string());
                    return Err(TakeoverError::new(
                        Kind::FocusLost,
                        format!(
                            "\"{who}\" is active, not a window of {}; nothing was sent",
                            self.target_name
                        ),
                    ));
                }
            }
        }
        if keyboard {
            match self.password_field_has_focus() {
                Ok(false) => {}
                Ok(true) => {
                    return Err(TakeoverError::new(
                        Kind::SecureField,
                        "the focused element is a password field; nothing was sent",
                    ))
                }
                Err(m) => {
                    return Err(TakeoverError::failed(format!(
                        "cannot tell whether a password field has the focus ({m}); nothing was sent"
                    )))
                }
            }
        }
        Ok(())
    }

    fn keycode_of(map: &KeyMap, symbol: u32, name: &str) -> Result<u8, String> {
        map.lookup(symbol)
            .map(|k| k.keycode)
            .ok_or_else(|| format!("the keyboard layout has no {name} key"))
    }

    fn tap(&self, stroke: KeyStroke, map: &KeyMap, hold_shift: bool) -> Result<(), String> {
        let shift = if stroke.shift && !hold_shift {
            Some(Self::keycode_of(map, KEYSYM_SHIFT_L, "Shift")?)
        } else {
            None
        };
        if let Some(code) = shift {
            self.server.key(code, true)?;
        }
        self.server.key(stroke.keycode, true)?;
        thread::sleep(KEY_HOLD);
        self.server.key(stroke.keycode, false)?;
        if let Some(code) = shift {
            self.server.key(code, false)?;
        }
        Ok(())
    }

    fn press(&self, combo: &KeyCombo) -> Result<(), String> {
        let map = self.server.keymap()?;
        let m = combo.modifiers;
        let mut held: Vec<u8> = Vec::new();
        if m.ctrl {
            held.push(Self::keycode_of(&map, KEYSYM_CONTROL_L, "Control")?);
        }
        if m.alt {
            held.push(Self::keycode_of(&map, KEYSYM_ALT_L, "Alt")?);
        }
        if m.shift {
            held.push(Self::keycode_of(&map, KEYSYM_SHIFT_L, "Shift")?);
        }
        if m.meta {
            held.push(Self::keycode_of(&map, KEYSYM_SUPER_L, "Super")?);
        }
        let stroke = map
            .lookup(keysym(combo.key))
            .ok_or_else(|| format!("the keyboard layout has no key for {}", combo.key))?;
        for &code in &held {
            self.server.key(code, true)?;
        }
        let result = self.tap(stroke, &map, m.shift);
        // Whatever happened, the modifiers must not stay down.
        for &code in held.iter().rev() {
            let _ = self.server.key(code, false);
        }
        result
    }

    /// Types a character the layout has no key for: a key code without symbols is
    /// given the character for the moment (what xdotool does).
    fn type_with_borrowed_key(&self, symbol: u32, map: &KeyMap) -> Result<(), String> {
        let scratch = map
            .unused_keycode()
            .ok_or("no free key code to type this character with")?;
        let set = |sym: u32| -> Result<(), String> {
            x(
                self.server
                    .conn
                    .change_keyboard_mapping(1, scratch, 1, &[sym]),
                "changing the keyboard mapping",
            )?;
            x(self.server.conn.flush(), "changing the keyboard mapping")?;
            self.server.sync();
            Ok(())
        };
        set(symbol)?;
        thread::sleep(MAPPING_SETTLE);
        let result = self.tap(
            KeyStroke {
                keycode: scratch,
                shift: false,
            },
            map,
            false,
        );
        thread::sleep(MAPPING_SETTLE);
        let restored = set(0);
        result.and(restored)
    }

    fn type_char(&self, c: char, map: &KeyMap) -> Result<(), String> {
        match c {
            '\n' => return self.press(&KeyCombo::parse("return").expect("return is a key")),
            '\t' => return self.press(&KeyCombo::parse("tab").expect("tab is a key")),
            _ => {}
        }
        let symbol = char_keysym(c);
        match map.lookup(symbol) {
            Some(stroke) => self.tap(stroke, map, false)?,
            None => self.type_with_borrowed_key(symbol, map)?,
        }
        thread::sleep(TYPE_PACE);
        Ok(())
    }
}

impl Takeover for X11Takeover {
    fn click(&mut self, px: f64, py: f64) -> Result<(), TakeoverError> {
        if !self.on_screen(px, py) {
            return Err(TakeoverError::new(
                Kind::Offscreen,
                format!("the point ({px:.0}, {py:.0}) is not on any screen; nothing was sent"),
            ));
        }
        self.ready(false)?;
        let (cx, cy) = (px.round() as i32, py.round() as i32);
        let sent = (|| -> Result<(), String> {
            self.server.move_pointer(cx, cy)?;
            thread::sleep(Duration::from_millis(20));
            self.server.button(true)?;
            thread::sleep(Duration::from_millis(30));
            self.server.button(false)?;
            self.server.sync();
            Ok(())
        })();
        sent.map_err(TakeoverError::failed)?;
        self.last_pointer = Some((cx, cy));
        Ok(())
    }

    fn key(&mut self, combo: &KeyCombo) -> Result<(), TakeoverError> {
        self.ready(true)?;
        let sent = self.press(combo);
        // Input still queued when the connection closes can be lost, a key release
        // included: wait until the server has taken everything.
        self.server.sync();
        sent.map_err(TakeoverError::failed)
    }

    fn type_text(&mut self, text: &str) -> Result<(), TakeoverError> {
        self.ready(true)?;
        let map = self.server.keymap().map_err(TakeoverError::failed)?;
        let sent = text.chars().try_for_each(|c| self.type_char(c, &map));
        self.server.sync();
        sent.map_err(TakeoverError::failed)
    }

    fn end(&mut self) -> Vec<String> {
        if self.ended {
            return Vec::new();
        }
        self.ended = true;
        let mut problems = Vec::new();
        if let Some(mut banner) = self.banner.take() {
            banner.stop();
        }
        // The window that was active comes back only if the target is still the
        // active app: otherwise the user (or the app) has moved on.
        if let Some(previous) = self.previous_active.take() {
            let target_active = self.server.active_window().is_some_and(|w| {
                w == self.window || self.server.window_pid(w) == Some(self.target_pid)
            });
            if target_active {
                if let Err(e) = self.server.activate(previous) {
                    problems.push(format!(
                        "could not put the previous window back in front: {e}"
                    ));
                }
            }
        }
        // The pointer goes back only if it is where the last click left it.
        if let (Some((bx, by)), Some((lx, ly))) = (self.previous_pointer, self.last_pointer) {
            let untouched = self.server.pointer().is_some_and(|(px, py)| {
                (px - lx).abs() <= CURSOR_TOLERANCE && (py - ly).abs() <= CURSOR_TOLERANCE
            });
            if untouched {
                if let Err(e) = self.server.move_pointer(bx, by) {
                    problems.push(format!("could not move the pointer back: {e}"));
                }
            }
        }
        problems
    }
}

impl Drop for X11Takeover {
    fn drop(&mut self) {
        self.end();
    }
}
