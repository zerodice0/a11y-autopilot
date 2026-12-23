//! Umbriel's window state and virtual input, guarded by compositor IPC.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use wayland_client::protocol::{wl_callback, wl_pointer, wl_registry, wl_seat};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1 as vkm, zwp_virtual_keyboard_v1 as vk,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1 as vpm, zwlr_virtual_pointer_v1 as vp,
};

use super::kwin::{Snapshot, Window};
use super::wire::{self, Sync};
use crate::backend::{DisplayInfo, Rect};

const DEADLINE: Duration = Duration::from_secs(2);
const MAX_REPLY: u64 = 1024 * 1024;
pub const BANNER_NAMESPACE: &str = "a11y-autopilot-takeover";

fn socket() -> Option<PathBuf> {
    if let Some(socket) = std::env::var_os("UMBRIEL_SOCKET")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Some(socket);
    }
    let display = std::env::var("WAYLAND_DISPLAY").ok()?;
    if display.is_empty() || display.contains('/') {
        return None;
    }
    let path =
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join(format!("umbriel-{display}.sock"));
    path.exists().then_some(path)
}

pub fn session() -> bool {
    socket().is_some()
}

fn request(req: &serde_json::Value) -> Result<impl BufRead, String> {
    let cmd = req["cmd"].as_str().unwrap_or("request");
    let path = socket().ok_or("Umbriel's IPC socket is not available")?;
    let mut stream = UnixStream::connect(path)
        .map_err(|e| format!("cannot connect to Umbriel IPC for {cmd}: {e}"))?;
    stream
        .set_write_timeout(Some(DEADLINE))
        .map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(DEADLINE))
        .map_err(|e| e.to_string())?;
    writeln!(stream, "{req}").map_err(|e| format!("cannot send Umbriel IPC query {cmd}: {e}"))?;
    Ok(BufReader::new(stream).take(MAX_REPLY))
}

fn reply<T: serde::de::DeserializeOwned>(
    reader: &mut impl BufRead,
    cmd: &str,
) -> Result<T, String> {
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("cannot read Umbriel IPC {cmd}: {e}"))?;
    serde_json::from_str(&line).map_err(|e| format!("invalid Umbriel IPC reply for {cmd}: {e}"))
}

fn result<T: serde::de::DeserializeOwned>(req: serde_json::Value) -> Result<T, String> {
    let cmd = req["cmd"].as_str().unwrap_or("request");
    let mut reader = request(&req)?;
    let response: serde_json::Value = reply(&mut reader, cmd)?;
    let value = response
        .get("ok")
        .ok_or_else(|| format!("Umbriel IPC refused {cmd}: {response}"))?;
    T::deserialize(value).map_err(|e| format!("invalid Umbriel IPC result for {cmd}: {e}"))
}

pub fn activate(id: &str, expected: Option<&str>) -> Result<Snapshot, String> {
    let before = snapshot()?;
    if before.active.as_deref() != expected {
        return Err("Umbriel focus changed before the activation request".into());
    }
    result::<()>(serde_json::json!({"cmd":"action","action":"window-focus","window":id}))?;
    snapshot()
}

#[derive(Deserialize)]
struct TopLevel {
    id: String,
    pid: i32,
    title: String,
    app_id: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    active: bool,
    visible: bool,
    minimized: bool,
    floating: bool,
    fullscreen: bool,
    pinned: bool,
    scratchpad: String,
    parent: String,
    workspace: String,
    output: String,
}

#[derive(Deserialize)]
struct Layer {
    layer: String,
    namespace: String,
    pid: i32,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    mapped: bool,
    focused: bool,
}

#[derive(Deserialize)]
struct Monitor {
    name: String,
    description: String,
    enabled: bool,
    position: Position,
    logical_size: Size,
    scale: f64,
}

#[derive(Deserialize)]
struct Position {
    x: f64,
    y: f64,
}

#[derive(Deserialize)]
struct Size {
    width: f64,
    height: f64,
}

pub fn displays() -> Result<Vec<DisplayInfo>, String> {
    Ok(
        result::<Vec<Monitor>>(serde_json::json!({"cmd":"outputs"}))?
            .into_iter()
            .filter(|o| o.enabled)
            .enumerate()
            .map(|(i, o)| DisplayInfo {
                id: o.name.clone(),
                name: if o.description.is_empty() {
                    o.name
                } else {
                    o.description
                },
                bounds: Rect::new(
                    o.position.x,
                    o.position.y,
                    o.logical_size.width,
                    o.logical_size.height,
                ),
                scale: o.scale,
                primary: i == 0,
            })
            .collect(),
    )
}

const TILED: i32 = 0;
const FLOATING: i32 = 10;
const SCRATCHPAD: i32 = 20;
const TOP: i32 = 30;
const FULLSCREEN: i32 = 40;
const PINNED: i32 = 50;
const OVERLAY: i32 = 60;

fn toplevels(windows: Vec<TopLevel>) -> impl Iterator<Item = (bool, Window)> {
    // FocusManager raises within the role's scene tree. The floating tree
    // only moves above fullscreen while an ordinary float owns focus.
    let raised = windows
        .iter()
        .find(|w| w.active && w.floating && !w.pinned && !w.fullscreen && !w.workspace.is_empty())
        .filter(|w| {
            windows
                .iter()
                .any(|peer| peer.visible && peer.fullscreen && peer.workspace == w.workspace)
        })
        .map(|w| w.workspace.clone());
    windows.into_iter().map(move |w| {
        let stack = if w.pinned {
            PINNED
        } else if w.fullscreen {
            FULLSCREEN
        } else if !w.scratchpad.is_empty() {
            SCRATCHPAD
        } else if w.floating {
            if raised.as_deref() == Some(w.workspace.as_str()) {
                FULLSCREEN + 1
            } else {
                FLOATING
            }
        } else {
            TILED
        };
        let bounds = [w.x, w.y, w.w, w.h];
        (
            w.active,
            Window {
                id: w.id,
                pid: w.pid,
                caption: w.title,
                app_id: w.app_id,
                class: String::new(),
                resource: String::new(),
                frame: bounds,
                client: bounds,
                buffer: bounds,
                minimized: w.minimized,
                on_desktop: w.visible,
                stack,
                parent: w.parent,
                output: w.output,
                toplevel: true,
            },
        )
    })
}

#[derive(Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
enum StateEvent {
    Overview { open: bool },
    Windows(Vec<TopLevel>),
    Layers(Vec<Layer>),
}

pub fn snapshot() -> Result<Snapshot, String> {
    // Initial subscription events are generated in one dispatch; separate
    // queries could mix old focus with newer layer geometry.
    let mut reader = request(&serde_json::json!({
        "cmd": "subscribe", "events": ["overview", "windows", "layers"]
    }))?;
    let StateEvent::Overview { open } = reply(&mut reader, "overview")? else {
        return Err("Umbriel did not report the overview state".into());
    };
    let StateEvent::Windows(toplevels_list) = reply(&mut reader, "windows")? else {
        return Err("Umbriel did not report window state".into());
    };
    let StateEvent::Layers(layers) = reply(&mut reader, "layers")? else {
        return Err("Umbriel did not report layer state".into());
    };
    let mut active = None;
    let mut windows: Vec<_> = toplevels(toplevels_list)
        .map(|(focused, window)| {
            if focused {
                active = Some(window.id.clone());
            }
            window
        })
        .collect();
    for (index, layer) in layers.into_iter().enumerate() {
        if !layer.mapped {
            continue;
        }
        let id = format!("layer-{index}");
        if layer.focused {
            active = Some(id.clone());
        }
        let bounds = [layer.x, layer.y, layer.w, layer.h];
        windows.push(Window {
            id,
            pid: layer.pid,
            caption: layer.namespace,
            app_id: String::new(),
            class: String::new(),
            resource: String::new(),
            frame: bounds,
            client: bounds,
            buffer: bounds,
            minimized: false,
            on_desktop: true,
            stack: match layer.layer.as_str() {
                "background" => -20,
                "bottom" => -10,
                "top" => TOP,
                _ => OVERLAY,
            },
            parent: String::new(),
            output: String::new(),
            toplevel: false,
        });
    }
    Ok(Snapshot {
        active: if open { None } else { active },
        pointer: None,
        windows,
        displays: Vec::new(),
    })
}

/// A raised target beats ordinary peers in the same tree, not an attached
/// transient, panel or overlay whose placement the IPC cannot prove.
pub fn covers(candidate: &Window, target: &Window) -> bool {
    if candidate.id == target.id || candidate.id == target.parent {
        return false;
    }
    if !candidate.toplevel {
        return candidate.stack >= TOP;
    }
    !candidate.parent.is_empty()
        || candidate.stack > target.stack
        || (candidate.stack == target.stack
            && (!target.parent.is_empty() || candidate.output != target.output))
}

#[derive(Default)]
struct Globals {
    keyboard: Option<vkm::ZwpVirtualKeyboardManagerV1>,
    pointer: Option<vpm::ZwlrVirtualPointerManagerV1>,
    seat: Option<wl_seat::WlSeat>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Globals {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "zwp_virtual_keyboard_manager_v1" => {
                    state.keyboard = Some(registry.bind(name, 1, qh, ()))
                }
                "zwlr_virtual_pointer_manager_v1" => {
                    state.pointer = Some(registry.bind(name, version.min(2), qh, ()))
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, 1, qh, ()))
                }
                _ => (),
            }
        }
    }
}

impl Dispatch<wl_callback::WlCallback, Sync> for Globals {
    fn event(
        _: &mut Self,
        proxy: &wl_callback::WlCallback,
        event: wl_callback::Event,
        done: &Sync,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        wire::done(proxy, event, done);
    }
}

delegate_noop!(Globals: ignore wl_seat::WlSeat);
delegate_noop!(Globals: ignore vkm::ZwpVirtualKeyboardManagerV1);
delegate_noop!(Globals: ignore vk::ZwpVirtualKeyboardV1);
delegate_noop!(Globals: ignore vpm::ZwlrVirtualPointerManagerV1);
delegate_noop!(Globals: ignore vp::ZwlrVirtualPointerV1);

fn globals() -> Result<(Connection, EventQueue<Globals>, Globals), String> {
    let conn = Connection::connect_to_env()
        .map_err(|e| format!("cannot connect to Umbriel's Wayland socket: {e}"))?;
    let mut queue = conn.new_event_queue();
    conn.display().get_registry(&queue.handle(), ());
    let mut globals = Globals::default();
    super::wire::roundtrip(&conn, &mut queue, &mut globals)?;
    if globals.keyboard.is_none() || globals.pointer.is_none() || globals.seat.is_none() {
        return Err("Umbriel does not advertise both virtual-keyboard-v1 and virtual-pointer-v1 on a Wayland seat".into());
    }
    Ok((conn, queue, globals))
}

pub fn support() -> Result<(), String> {
    globals()?;
    snapshot()?;
    Ok(())
}

pub struct Input {
    conn: Connection,
    queue: EventQueue<Globals>,
    globals: Globals,
    keyboard: vk::ZwpVirtualKeyboardV1,
    pointer: vp::ZwlrVirtualPointerV1,
    modifiers: u32,
    symbol: Option<i32>,
    width: u32,
    height: u32,
    x: f64,
    y: f64,
    pub bounds: Vec<Rect>,
}

impl Input {
    pub fn start() -> Result<Self, String> {
        let bounds: Vec<_> = displays()?
            .into_iter()
            .map(|display| display.bounds)
            .collect();
        let left = bounds
            .iter()
            .map(|b| b.x)
            .reduce(f64::min)
            .ok_or("Umbriel has no enabled display")?;
        let top = bounds.iter().map(|b| b.y).reduce(f64::min).unwrap_or(0.0);
        let right = bounds
            .iter()
            .map(|b| b.x + b.width)
            .reduce(f64::max)
            .unwrap_or(left);
        let bottom = bounds
            .iter()
            .map(|b| b.y + b.height)
            .reduce(f64::max)
            .unwrap_or(top);
        let (conn, queue, globals) = globals()?;
        let qh = queue.handle();
        let seat = globals.seat.as_ref().ok_or("Umbriel has no input seat")?;
        let keyboard = globals
            .keyboard
            .as_ref()
            .ok_or("Umbriel has no virtual keyboard")?
            .create_virtual_keyboard(seat, &qh, ());
        let pointer = globals
            .pointer
            .as_ref()
            .ok_or("Umbriel has no virtual pointer")?
            .create_virtual_pointer(Some(seat), &qh, ());
        let mut input = Self {
            conn,
            queue,
            globals,
            keyboard,
            pointer,
            modifiers: 0,
            symbol: None,
            x: left,
            y: top,
            width: (right - left) as u32,
            height: (bottom - top) as u32,
            bounds,
        };
        input.upload_keymap(None)?;
        Ok(input)
    }

    fn sync(&mut self) -> Result<(), String> {
        super::wire::roundtrip(&self.conn, &mut self.queue, &mut self.globals)
    }

    fn timestamp(&self) -> u32 {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: the monotonic clock writes a timespec into this valid pointer.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
        (time.tv_sec as u64 * 1000 + time.tv_nsec as u64 / 1_000_000) as u32
    }

    fn upload_keymap(&mut self, symbol: Option<i32>) -> Result<(), String> {
        let override_key = symbol
            .map(|s| format!("replace key <I248> {{ [ U{:04X} ] }};", s & 0x00ff_ffff))
            .unwrap_or_default();
        let mut keymap = format!(
            r#"xkb_keymap {{
            xkb_keycodes {{ include "evdev+aliases(qwerty)" }};
            xkb_types {{ include "complete" }};
            xkb_compatibility {{ include "complete" }};
            xkb_symbols {{ include "pc+us+inet(evdev)" {override_key} }};
        }};"#
        );
        keymap.push('\0');
        let mut file = super::wire::memfd(c"a11y-autopilot-keymap")?;
        file.write_all(keymap.as_bytes())
            .map_err(|e| format!("cannot write the virtual keyboard keymap: {e}"))?;
        self.keyboard.keymap(1, file.as_fd(), keymap.len() as u32);
        self.sync()?;
        self.symbol = symbol;
        Ok(())
    }

    pub fn keycode(&mut self, code: i32, down: bool) -> Result<(), String> {
        self.keyboard
            .key(self.timestamp(), code as u32, u32::from(down));
        let modifier = match code {
            42 => 1,
            29 => 4,
            56 => 8,
            125 => 64,
            _ => 0,
        };
        if modifier != 0 {
            if down {
                self.modifiers |= modifier;
            } else {
                self.modifiers &= !modifier;
            }
            self.keyboard.modifiers(self.modifiers, 0, 0, 0);
        }
        self.sync()
    }

    pub fn keysym(&mut self, symbol: i32, down: bool) -> Result<(), String> {
        if down && self.symbol != Some(symbol) {
            self.upload_keymap(Some(symbol))?;
        }
        self.keycode(240, down) // <I248> is XKB code 248, evdev code 240.
    }

    pub fn motion(&mut self, x: f64, y: f64) -> Result<(), String> {
        self.pointer.motion_absolute(
            self.timestamp(),
            (x - self.x).round() as u32,
            (y - self.y).round() as u32,
            self.width,
            self.height,
        );
        self.pointer.frame();
        self.sync()
    }

    pub fn button(&mut self, code: i32, down: bool) -> Result<(), String> {
        let state = if down {
            wl_pointer::ButtonState::Pressed
        } else {
            wl_pointer::ButtonState::Released
        };
        self.pointer.button(self.timestamp(), code as u32, state);
        self.pointer.frame();
        self.sync()
    }

    pub fn scroll(&mut self, axis: u32, ticks: i32) -> Result<(), String> {
        let axis = if axis == 0 {
            wl_pointer::Axis::VerticalScroll
        } else {
            wl_pointer::Axis::HorizontalScroll
        };
        self.pointer.axis_source(wl_pointer::AxisSource::Wheel);
        self.pointer
            .axis_discrete(self.timestamp(), axis, f64::from(ticks) * 15.0, ticks);
        self.pointer.frame();
        self.sync()
    }
}
