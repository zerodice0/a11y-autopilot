use std::os::fd::AsRawFd;
use std::thread;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::res::{ClientIdMask, ClientIdSpec, ConnectionExt as _};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConfigureWindowAux,
    ConnectionExt as _, EventMask,
    InputFocus, MapState, StackMode, Window, WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::{protocol::Event, CURRENT_TIME};

use super::super::{
    atspi::{AtspiRef, Bus},
    native::{self, NativeWindow},
    process_names,
};
use super::x;
use crate::backend::takeover::Rect;
use crate::backend::x11_logic::{capture_area, pick_window, KeyMap, WindowCandidate};
use crate::backend::{AppInfo, BackendError, BackendResult, DisplayInfo, WindowInfo, WindowState};

const ACTIVATE_WAIT: Duration = Duration::from_millis(1500);

struct WindowWatch {
    conn: RustConnection,
    root: Window,
    clients: Atom,
}

pub(in crate::backend::linux) fn watch_windows() -> Option<Box<dyn crate::backend::WindowWatch>> {
    let (conn, screen) = super::connect().ok()?;
    let root = conn.setup().roots[screen].root;
    let clients = conn.intern_atom(true, b"_NET_CLIENT_LIST").ok()?.reply().ok()?.atom;
    if clients == 0 {
        return None;
    }
    conn.change_window_attributes(
        root, &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    ).ok()?.check().ok()?;
    Some(Box::new(WindowWatch { conn, root, clients }))
}

impl crate::backend::WindowWatch for WindowWatch {
    fn wait(&mut self, deadline: Instant, cancelled: &mut dyn FnMut() -> bool) -> bool {
        while !cancelled() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match self.conn.poll_for_event() {
                Ok(Some(Event::PropertyNotify(e))) if e.window == self.root && e.atom == self.clients => return true,
                Ok(Some(_)) => continue,
                Ok(None) => (),
                Err(_) => return false,
            }
            let mut fd = libc::pollfd {
                fd: self.conn.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: fd belongs to the live X11 connection.
            let ready = unsafe { libc::poll(&mut fd, 1, left.as_millis().clamp(1, 10) as libc::c_int) };
            if ready < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                return false;
            }
        }
        true
    }
}

struct Atoms {
    active: Atom,
    client_list: Atom,
    pid: Atom,
    name: Atom,
    utf8: Atom,
    state: Atom,
    hidden: Atom,
    leader: Atom,
    kind: Atom,
    normal: Atom,
    dialog: Atom,
}

pub(super) struct Xserver {
    pub(super) conn: RustConnection,
    pub(super) root: Window,
    pub(super) screen: usize,
    atoms: Atoms,
    ewmh_active: bool,
    has_res_pid: bool,
}

impl Xserver {
    pub(super) fn connect() -> Result<Self, String> {
        let (conn, screen) = x(super::connect(), "cannot connect to the X server")?;
        let root = conn.setup().roots[screen].root;
        let names = [
            "_NET_ACTIVE_WINDOW",
            "_NET_CLIENT_LIST",
            "_NET_SUPPORTED",
            "_NET_WM_PID",
            "_NET_WM_NAME",
            "UTF8_STRING",
            "_NET_WM_STATE",
            "_NET_WM_STATE_HIDDEN",
            "WM_CLIENT_LEADER",
            "_NET_WM_WINDOW_TYPE",
            "_NET_WM_WINDOW_TYPE_NORMAL",
            "_NET_WM_WINDOW_TYPE_DIALOG",
        ];
        let cookies = names.map(|name| conn.intern_atom(false, name.as_bytes()));
        let mut atoms = [0; 12];
        for ((slot, cookie), name) in atoms.iter_mut().zip(cookies).zip(names) {
            *slot = x(x(cookie, name)?.reply(), name)?.atom;
        }
        let [active, client_list, supported, pid, name, utf8, state, hidden, leader, kind, normal, dialog] =
            atoms;
        let has_res_pid = conn
            .res_query_version(1, 2)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| (r.server_major, r.server_minor) >= (1, 2));
        let mut server = Self {
            conn,
            root,
            screen,
            atoms: Atoms {
                active,
                client_list,
                pid,
                name,
                utf8,
                state,
                hidden,
                leader,
                kind,
                normal,
                dialog,
            },
            ewmh_active: false,
            has_res_pid,
        };
        server.ewmh_active = server
            .property32(root, supported, AtomEnum::ATOM)
            .contains(&active);
        Ok(server)
    }

    pub(super) fn check_xtest(&self) -> Result<(), String> {
        x(
            x(self.conn.xtest_get_version(2, 2), "XTEST")?.reply(),
            "the X server has no XTEST extension",
        )?;
        Ok(())
    }

    fn property32(&self, window: Window, property: Atom, kind: AtomEnum) -> Vec<u32> {
        self.conn
            .get_property(false, window, property, kind, 0, 8192)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|values| values.collect()))
            .unwrap_or_default()
    }

    fn property_scalar(&self, window: Window, property: Atom, kind: AtomEnum) -> Option<u32> {
        let reply = self
            .conn
            .get_property(false, window, property, kind, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let value = reply.value32()?.next();
        value
    }

    fn property_one(&self, window: Window, property: Atom, kind: AtomEnum) -> Option<u32> {
        self.property_scalar(window, property, kind)
            .filter(|&v| v != 0)
    }

    fn property_text(&self, window: Window, property: Atom, kind: Atom) -> Option<String> {
        let reply = self
            .conn
            .get_property(false, window, property, kind, 0, 1024)
            .ok()?
            .reply()
            .ok()?;
        (!reply.value.is_empty()).then(|| String::from_utf8_lossy(&reply.value).into_owned())
    }

    pub(super) fn window_title(&self, window: Window) -> Option<String> {
        self.property_text(window, self.atoms.name, self.atoms.utf8)
            .or_else(|| {
                self.property_text(window, AtomEnum::WM_NAME.into(), AtomEnum::STRING.into())
            })
    }

    fn stated_pid(&self, window: Window) -> Option<u32> {
        self.property_one(window, self.atoms.pid, AtomEnum::CARDINAL)
    }

    pub(super) fn client_pid(&self, window: Window) -> Option<u32> {
        if !self.has_res_pid {
            return None;
        }
        let spec = ClientIdSpec {
            client: window,
            mask: ClientIdMask::LOCAL_CLIENT_PID,
        };
        let reply = self.conn.res_query_client_ids(&[spec]).ok()?.reply().ok()?;
        reply
            .ids
            .iter()
            .find_map(|id| id.value.first().copied())
            .filter(|&pid| pid > 0)
    }

    pub(super) fn window_pid(&self, window: Window) -> Option<u32> {
        self.stated_pid(window).or_else(|| self.client_pid(window))
    }

    fn window_class(&self, window: Window) -> Option<String> {
        self.property_text(window, AtomEnum::WM_CLASS.into(), AtomEnum::STRING.into())
    }

    fn ancestors(&self, mut window: Window) -> Vec<Window> {
        let mut path = Vec::new();
        while window != self.root && window > 1 {
            path.push(window);
            let Some(tree) = self
                .conn
                .query_tree(window)
                .ok()
                .and_then(|c| c.reply().ok())
            else {
                break;
            };
            window = tree.parent;
        }
        path
    }

    /// Map an input subwindow or a window-manager decoration back to its client.
    /// Override-redirect popups can instead name a transient parent or leader.
    fn identity_window(&self, window: Window) -> Window {
        if self.stated_pid(window).is_some() || self.window_class(window).is_some() {
            return window;
        }
        let path = self.ancestors(window);
        for (index, &part) in path.iter().enumerate() {
            if index != 0 && (self.stated_pid(part).is_some() || self.window_class(part).is_some())
            {
                return part;
            }
            for property in [AtomEnum::WM_TRANSIENT_FOR.into(), self.atoms.leader] {
                if let Some(owner) = self.property_one(part, property, AtomEnum::WINDOW) {
                    if owner != self.root {
                        return owner;
                    }
                }
            }
        }
        if let Some(&frame) = path.last() {
            if let Some(client) = self
                .property32(self.root, self.atoms.client_list, AtomEnum::WINDOW)
                .into_iter()
                .find(|&w| self.ancestors(w).last() == Some(&frame))
            {
                return client;
            }
        }
        window
    }

    pub(super) fn window_app(&self, window: Window) -> AppInfo {
        let client = self.identity_window(window);
        let pid = self
            .window_pid(client)
            .or_else(|| {
                (window != client)
                    .then(|| self.client_pid(window))
                    .flatten()
            })
            .unwrap_or(0);
        let (process, mut aliases) = process_names(pid, "");
        if let Some(class) = self.window_class(client) {
            aliases.extend(
                class
                    .split('\0')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            );
        }
        let name = aliases
            .last()
            .cloned()
            .or_else(|| (!process.is_empty()).then(|| process.clone()))
            .or_else(|| self.window_title(client))
            .unwrap_or_else(|| format!("X window {client:#x}"));
        AppInfo {
            name,
            bundle_id: None,
            process,
            pid,
            aliases,
            handle: String::new(),
        }
    }

    pub(super) fn keyboard_window(&self) -> Result<Option<Window>, String> {
        let focus = x(
            x(self.conn.get_input_focus(), "checking X keyboard focus")?.reply(),
            "checking X keyboard focus",
        )?
        .focus;
        if focus == 0 {
            Ok(None)
        } else if focus == 1 || focus == self.root {
            // With PointerRoot (or the root as focus), keyboard delivery
            // follows the pointer rather than the WM's active-window property.
            let pointer = x(
                x(
                    self.conn.query_pointer(self.root),
                    "checking the pointer's window",
                )?
                .reply(),
                "checking the pointer's window",
            )?;
            if !pointer.same_screen {
                return Err("keyboard focus follows the pointer on a different X screen".into());
            }
            Ok(self
                .window_at(pointer.root_x, pointer.root_y)?
                .map(|w| self.identity_window(w)))
        } else {
            Ok(Some(self.identity_window(focus)))
        }
    }

    pub(super) fn active_property(&self) -> Option<Atom> {
        self.ewmh_active.then_some(self.atoms.active)
    }

    pub(super) fn active_window(&self) -> Option<Window> {
        if self.ewmh_active {
            self.property_one(self.root, self.atoms.active, AtomEnum::WINDOW)
        } else {
            self.keyboard_window().ok().flatten()
        }
    }

    /// Find the deepest input window at the point. TranslateCoordinates walks
    /// server stacking and honors both bounding and input shapes, including
    /// the empty input regions used by our banner and annotations.
    pub(super) fn window_at(&self, px: i16, py: i16) -> Result<Option<Window>, String> {
        let mut window = self.root;
        loop {
            let reply = x(
                x(
                    self.conn.translate_coordinates(self.root, window, px, py),
                    "finding the window at the point",
                )?
                .reply(),
                "finding the window at the point",
            )?;
            if reply.child == 0 {
                return Ok((window != self.root).then_some(window));
            }
            window = reply.child;
        }
    }

    pub(super) fn root_rect(&self) -> Result<Rect, String> {
        let geometry = x(
            x(self.conn.get_geometry(self.root), "reading the screen size")?.reply(),
            "reading the screen size",
        )?;
        Ok(Rect::new(
            0.0,
            0.0,
            f64::from(geometry.width),
            f64::from(geometry.height),
        ))
    }

    pub(super) fn window_rect(&self, window: Window) -> Option<Rect> {
        let geometry = self.conn.get_geometry(window).ok()?.reply().ok()?;
        let origin = self
            .conn
            .translate_coordinates(window, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        origin.same_screen.then(|| {
            Rect::new(
                f64::from(origin.dst_x),
                f64::from(origin.dst_y),
                f64::from(geometry.width),
                f64::from(geometry.height),
            )
        })
    }

    fn client_windows(&self) -> Vec<Window> {
        let ids = self.property32(self.root, self.atoms.client_list, AtomEnum::WINDOW);
        if !ids.is_empty() || self.ewmh_active {
            ids
        } else {
            self.conn
                .query_tree(self.root)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|tree| tree.children)
                .unwrap_or_default()
        }
    }

    pub(super) fn candidates(&self) -> Vec<WindowCandidate> {
        self.client_windows()
            .into_iter()
            .map(|id| WindowCandidate {
                id,
                pid: self.stated_pid(id),
                title: self.window_title(id).unwrap_or_default(),
                rect: self.window_rect(id),
            })
            .collect()
    }

    pub(super) fn match_window(
        &self,
        bus: &Bus,
        candidates: &[WindowCandidate],
        window: &WindowInfo<AtspiRef>,
    ) -> Option<Window> {
        let extents = bus
            .extents(&window.element)
            .ok()
            .map(|(x, y, w, h)| Rect::new(f64::from(x), f64::from(y), f64::from(w), f64::from(h)));
        pick_window(candidates, window.app.pid, &window.title, extents.as_ref())
    }

    pub(super) fn native_id(&self, id: &str) -> BackendResult<Window> {
        let window = id
            .parse()
            .ok()
            .filter(|&w| w > 1 && w != self.root)
            .ok_or_else(|| {
                BackendError::stale(format!("invalid X11 window id {id:?}; list windows again"))
            })?;
        self.conn.get_window_attributes(window).map_err(|e| BackendError::failed(e.to_string()))?
            .reply().map_err(|e| {
                if matches!(&e, x11rb::errors::ReplyError::X11Error(error) if error.error_kind == x11rb::protocol::ErrorKind::Window) {
                    BackendError::stale(format!("X11 window {id} is gone; list windows again"))
                } else {
                    BackendError::failed(format!("cannot read X11 window {id}: {e}"))
                }
            })?;
        Ok(window)
    }

    fn minimized(&self, window: Window) -> bool {
        self.property32(window, self.atoms.state, AtomEnum::ATOM)
            .contains(&self.atoms.hidden)
    }

    fn native_windows(&self) -> Vec<NativeWindow> {
        let active = self.active_window();
        self.client_windows()
            .into_iter()
            .filter_map(|id| {
                let attrs = self.conn.get_window_attributes(id).ok()?.reply().ok()?;
                if attrs.override_redirect || attrs.class != WindowClass::INPUT_OUTPUT {
                    return None;
                }
                let kinds = self.property32(id, self.atoms.kind, AtomEnum::ATOM);
                if kinds
                    .first()
                    .is_some_and(|kind| *kind != self.atoms.normal && *kind != self.atoms.dialog)
                {
                    return None;
                }
                let minimized = self.minimized(id);
                if !minimized && attrs.map_state != MapState::VIEWABLE {
                    // A WM-managed client can be unmapped simply because it is on another desktop.
                    let desktop = self
                        .conn
                        .intern_atom(true, b"_NET_WM_DESKTOP")
                        .ok()?
                        .reply()
                        .ok()?
                        .atom;
                    if desktop == 0
                        || self
                            .property_scalar(id, desktop, AtomEnum::CARDINAL)
                            .is_none()
                    {
                        return None;
                    }
                }
                let app_id = self.window_class(id).and_then(|class| {
                    class
                        .split('\0')
                        .rfind(|s| !s.is_empty())
                        .map(str::to_owned)
                });
                let pid = self.window_pid(id);
                if pid == Some(std::process::id()) {
                    return None;
                }
                Some(NativeWindow {
                    id: id.to_string(),
                    pid,
                    title: self.window_title(id).unwrap_or_default(),
                    app_id,
                    frame: self.window_rect(id)?,
                    focused: active == Some(id),
                    minimized,
                })
            })
            .collect()
    }

    pub(super) fn displays(&self) -> Result<Vec<DisplayInfo>, String> {
        let root = self.root_rect()?;
        let mut displays: Vec<_> = self
            .conn
            .randr_get_monitors(self.root, true)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .into_iter()
            .flat_map(|r| r.monitors)
            .filter_map(|m| {
                // RandR can advertise a monitor larger than the drawable root
                // (for example on Xvfb). Only drawable pixels are addressable.
                let bounds = capture_area(Rect::new(
                    f64::from(m.x), f64::from(m.y),
                    f64::from(m.width), f64::from(m.height),
                ), None, root)?;
                let name = self
                    .conn
                    .get_atom_name(m.name)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| String::from_utf8_lossy(&r.name).into_owned())
                    .unwrap_or_else(|| format!("monitor-{}", m.name));
                Some(DisplayInfo {
                    id: name.clone(),
                    name,
                    bounds,
                    scale: 1.0,
                    primary: m.primary,
                })
            })
            .collect();
        if displays.is_empty() {
            displays.push(DisplayInfo {
                id: format!("screen-{}", self.screen),
                name: "X11 screen".into(),
                bounds: root,
                scale: 1.0,
                primary: true,
            });
        } else if !displays.iter().any(|display| display.primary) {
            displays[0].primary = true;
        }
        Ok(displays)
    }

    pub(super) fn pointer(&self) -> Option<(i16, i16)> {
        let pointer = self.conn.query_pointer(self.root).ok()?.reply().ok()?;
        pointer
            .same_screen
            .then_some((pointer.root_x, pointer.root_y))
    }

    /// Buttons whose press the server has processed and whose release it has not.
    pub(super) fn buttons(&self) -> Option<u16> {
        let pointer = self.conn.query_pointer(self.root).ok()?.reply().ok()?;
        Some(u16::from(pointer.mask))
    }

    pub(super) fn keymap(&self) -> Result<KeyMap, String> {
        let setup = self.conn.setup();
        let min = setup.min_keycode;
        let reply = x(
            x(
                self.conn
                    .get_keyboard_mapping(min, setup.max_keycode - min + 1),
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

    /// Ask the window manager to activate the client, or set focus directly
    /// when there is no window manager.
    pub(super) fn activate(&self, window: Window) -> Result<(), String> {
        if self.ewmh_active {
            if self.active_window() == Some(window) {
                return Ok(());
            }
            x(
                x(
                    self.conn.change_window_attributes(
                        self.root,
                        &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                            .event_mask(EventMask::PROPERTY_CHANGE),
                    ),
                    "monitoring the active window",
                )?
                .check(),
                "monitoring the active window",
            )?;
            let event = ClientMessageEvent::new(
                32,
                window,
                self.atoms.active,
                [2u32, CURRENT_TIME, 0, 0, 0],
            );
            x(
                x(
                    self.conn.send_event(
                        false,
                        self.root,
                        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                        event,
                    ),
                    "activating the window",
                )?
                .check(),
                "activating the window",
            )?;
            let deadline = Instant::now() + ACTIVATE_WAIT;
            loop {
                if self.active_window() == Some(window) {
                    return Ok(());
                }
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err("the window manager did not activate the window".into());
                    }
                    match x(self.conn.poll_for_event(), "reading activation events")? {
                        Some(Event::PropertyNotify(e))
                            if e.window == self.root && e.atom == self.atoms.active =>
                        {
                            break
                        }
                        Some(_) => continue,
                        None => {}
                    }
                    let mut fd = libc::pollfd {
                        fd: self.conn.stream().as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: fd is a valid descriptor owned by this connection.
                    if unsafe {
                        libc::poll(&mut fd, 1, remaining.as_millis().max(1) as libc::c_int)
                    } < 0
                    {
                        let error = std::io::Error::last_os_error();
                        if error.kind() != std::io::ErrorKind::Interrupted {
                            return Err(format!("waiting for window activation: {error}"));
                        }
                    }
                }
            }
        }
        x(
            x(
                self.conn.configure_window(
                    window,
                    &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                ),
                "raising the window",
            )?
            .check(),
            "raising the window",
        )?;
        x(
            x(
                self.conn
                    .set_input_focus(InputFocus::PARENT, window, CURRENT_TIME),
                "focusing the window",
            )?
            .check(),
            "focusing the window",
        )
    }
}

pub fn menu_properties(
    bus: Option<&Bus>,
    window: &WindowInfo<AtspiRef>,
) -> Option<(Window, std::collections::HashMap<&'static str, String>)> {
    let server = Xserver::connect().ok()?;
    let id = if let Some(native) = native::window_id(&window.element) {
        server.native_id(native).ok()?
    } else {
        server.match_window(bus?, &server.candidates(), window)?
    };
    if window.app.pid == 0 || server.window_pid(id) != Some(window.app.pid) {
        return None;
    }
    let props = [
        "_KDE_NET_WM_APPMENU_SERVICE_NAME",
        "_KDE_NET_WM_APPMENU_OBJECT_PATH",
        "_GTK_UNIQUE_BUS_NAME",
        "_GTK_APPLICATION_OBJECT_PATH",
        "_GTK_WINDOW_OBJECT_PATH",
        "_GTK_MENUBAR_OBJECT_PATH",
        "_GTK_APP_MENU_OBJECT_PATH",
    ]
    .into_iter()
    .filter_map(|name| {
        let atom = server
            .conn
            .intern_atom(true, name.as_bytes())
            .ok()?
            .reply()
            .ok()?
            .atom;
        if atom == 0 {
            return None;
        }
        Some((name, server.property_text(id, atom, AtomEnum::ANY.into())?))
    })
    .collect();
    Some((id, props))
}

pub fn bring_here(bus: &Bus, window: &WindowInfo<AtspiRef>) -> BackendResult<()> {
    let server = Xserver::connect().map_err(BackendError::unsupported)?;
    let id = if let Some(native) = native::window_id(&window.element) {
        server.native_id(native)?
    } else {
        server
            .match_window(bus, &server.candidates(), window)
            .ok_or_else(|| {
                BackendError::stale("cannot identify the X11 window; list windows again")
            })?
    };
    let pid = window.app.pid;
    if pid == 0 || server.window_pid(id) != Some(pid) {
        return Err(BackendError::stale(
            "the X11 window's owner cannot be verified",
        ));
    }
    let atom = |name: &[u8]| {
        let unknown = |e: String| BackendError::unsupported(e);
        let cookie = server
            .conn
            .intern_atom(true, name)
            .map_err(|e| unknown(e.to_string()))?;
        let atom = cookie.reply().map_err(|e| unknown(e.to_string()))?.atom;
        if atom == 0 {
            return Err(unknown(
                "the X11 window manager has no virtual desktop protocol".into(),
            ));
        }
        Ok(atom)
    };
    let active = server.active_window();
    let current_atom = atom(b"_NET_CURRENT_DESKTOP")?;
    let desktop_atom = atom(b"_NET_WM_DESKTOP")?;
    let read_desktop =
        |window, property| server.property_scalar(window, property, AtomEnum::CARDINAL);
    let current = read_desktop(server.root, current_atom).ok_or_else(|| {
        BackendError::unsupported("the X11 window manager did not report the current desktop")
    })?;
    let old = read_desktop(id, desktop_atom).ok_or_else(|| {
        BackendError::unsupported("the window does not report its virtual desktop")
    })?;
    if old == current || old == u32::MAX {
        return Ok(());
    }

    if server.window_pid(id) != Some(pid)
        || server.active_window() != active
        || read_desktop(server.root, current_atom) != Some(current)
    {
        return Err(BackendError::failed(
            "window ownership, focus or desktop changed; nothing was moved",
        ));
    }
    let event = ClientMessageEvent::new(32, id, desktop_atom, [current, 2, 0, 0, 0]);
    let failed = |e: String| BackendError::failed(format!("moving the X11 window: {e}"));
    server
        .conn
        .send_event(
            false,
            server.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        )
        .map_err(|e| failed(e.to_string()))?
        .check()
        .map_err(|e| failed(e.to_string()))?;

    let deadline = Instant::now() + ACTIVATE_WAIT;
    loop {
        if server.active_window() != active
            || read_desktop(server.root, current_atom) != Some(current)
        {
            return Err(BackendError::failed("the active window or current desktop changed during the move; inspect before retrying"));
        }
        if read_desktop(id, desktop_atom) == Some(current) && server.window_pid(id) == Some(pid) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(BackendError::failed(
                "the window manager did not confirm the move; inspect before retrying",
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

pub fn displays() -> BackendResult<Vec<DisplayInfo>> {
    Xserver::connect()
        .and_then(|server| server.displays())
        .map_err(BackendError::failed)
}

pub fn native_windows() -> BackendResult<Vec<NativeWindow>> {
    Xserver::connect()
        .map(|server| server.native_windows())
        .map_err(BackendError::failed)
}

pub(in crate::backend::linux) fn screen_window_owner(
    x: f64,
    y: f64,
) -> BackendResult<Option<(u32, String)>> {
    let range = f64::from(i16::MIN)..=f64::from(i16::MAX);
    if !range.contains(&x) || !range.contains(&y) {
        return Ok(None);
    }
    let server = Xserver::connect().map_err(BackendError::failed)?;
    let Some(hit) = server
        .window_at(x.floor() as i16, y.floor() as i16)
        .map_err(BackendError::failed)?
    else {
        return Ok(None);
    };
    let window = server.identity_window(hit);
    Ok(server
        .client_pid(hit)
        .map(|pid| (pid, server.window_title(window).unwrap_or_default())))
}

pub fn native_frame(id: &str) -> BackendResult<Option<Rect>> {
    let server = Xserver::connect().map_err(BackendError::failed)?;
    let window = server.native_id(id)?;
    server.window_rect(window).map(Some).ok_or_else(|| {
        BackendError::stale(format!("X11 window {id} has no frame; list windows again"))
    })
}

pub fn window_states(bus: &Bus, windows: &[&WindowInfo<AtspiRef>]) -> Vec<WindowState> {
    let Ok(server) = Xserver::connect() else {
        return vec![WindowState::default(); windows.len()];
    };
    let mut candidates = None;
    let active = server.active_window();
    windows
        .iter()
        .map(|window| {
            let matched = if let Some(native) = native::window_id(&window.element) {
                server.native_id(native).ok()
            } else {
                server.match_window(
                    bus,
                    candidates.get_or_insert_with(|| server.candidates()),
                    window,
                )
            };
            let Some(id) = matched else {
                return WindowState::default();
            };
            let frame = server.window_rect(id);
            WindowState {
                frame,
                focused: active == Some(id),
                minimized: server.minimized(id),
            }
        })
        .collect()
}
