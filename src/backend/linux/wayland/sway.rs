//! Sway supplies window positions and activation through its same-session IPC.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;

use super::kwin::{Snapshot, Window};
use crate::backend::{TakeoverError, TakeoverErrorKind};

pub(super) struct Sway {
    socket: PathBuf,
    pid: i32,
}

impl Sway {
    pub(super) fn connect() -> Result<Self, String> {
        let socket = PathBuf::from(std::env::var_os("SWAYSOCK").ok_or("SWAYSOCK is not set")?);
        let display = PathBuf::from(std::env::var_os("WAYLAND_DISPLAY").ok_or("WAYLAND_DISPLAY is not set")?);
        let display = if display.is_absolute() { display } else {
            PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").ok_or("XDG_RUNTIME_DIR is not set")?).join(display)
        };
        let wayland = UnixStream::connect(display).map_err(|e| e.to_string())?;
        let ipc = UnixStream::connect(&socket).map_err(|e| e.to_string())?;
        let wayland = peer(&wayland)?;
        let ipc = peer(&ipc)?;
        if wayland != ipc || ipc <= 0 { return Err("SWAYSOCK is not owned by this Wayland compositor".into()); }
        Ok(Self { socket, pid: ipc })
    }

    fn request<T: serde::de::DeserializeOwned>(&self, kind: u32, body: &str) -> Result<T, String> {
        fn request<T: serde::de::DeserializeOwned>(mut conn: UnixStream, kind: u32, body: &str) -> std::io::Result<T> {
            let timeout = Some(Duration::from_millis(500));
            conn.set_read_timeout(timeout)?;
            conn.set_write_timeout(timeout)?;
            let mut header = [0; 14];
            header[..6].copy_from_slice(b"i3-ipc");
            header[6..10].copy_from_slice(&(body.len() as u32).to_le_bytes());
            header[10..14].copy_from_slice(&kind.to_le_bytes());
            conn.write_all(&header)?;
            conn.write_all(body.as_bytes())?;
            conn.read_exact(&mut header)?;
            let len = u32::from_le_bytes(header[6..10].try_into().unwrap());
            if &header[..6] != b"i3-ipc" || header[10..14] != kind.to_le_bytes() || len > 8 * 1024 * 1024 {
                return Err(std::io::Error::other("invalid sway IPC response header"));
            }
            let mut response = vec![0; len as usize];
            conn.read_exact(&mut response)?;
            Ok(serde_json::from_slice(&response)?)
        }
        let conn = UnixStream::connect(&self.socket).map_err(|e| format!("cannot reconnect to sway IPC: {e}"))?;
        if peer(&conn)? != self.pid {
            return Err("sway IPC changed compositor processes during the call".into());
        }
        request(conn, kind, body).map_err(|e| format!("sway IPC failed: {e}"))
    }

    pub(super) fn snapshot(&self) -> Result<Snapshot, String> {
        let root: Node = self.request(4, "")?;
        let mut snapshot = Snapshot { active: None, pointer: None, windows: Vec::new(), displays: Vec::new() };
        root.append(&mut snapshot, false, false);
        Ok(snapshot)
    }

    pub(super) fn check_keyboard_focus(&self, window: &str) -> Result<(), TakeoverError> {
        #[derive(Deserialize)]
        struct Seat { focus: u64 }
        let seats: Vec<Seat> = self.request(101, "").map_err(TakeoverError::failed)?;
        // GET_SEATS reports 0 when a layer or another non-tree surface holds
        // focus. Without a seat-to-device match only a single seat is safe.
        if !matches!(seats.as_slice(), [seat] if seat.focus != 0 && window.parse() == Ok(seat.focus)) {
            return Err(TakeoverError::new(TakeoverErrorKind::FocusLost,
                "sway IPC could not verify keyboard focus on the target window; a layer surface may have focus"));
        }
        Ok(())
    }

    pub(super) fn activate(&self, id: &str, expected: Option<&str>) -> Result<Snapshot, String> {
        let before = self.snapshot()?;
        if before.active.as_deref() != expected {
            return Err("the focused sway window changed before activation".into());
        }
        if before.window(id).is_none() {
            return Err("the target sway window disappeared before activation".into());
        }
        let id: u64 = id.parse().map_err(|_| "invalid sway container ID")?;
        #[derive(Deserialize)]
        struct Reply { success: bool, error: Option<String> }
        let replies: Vec<Reply> = self.request(0, &format!("[con_id={id}] focus"))?;
        match replies.as_slice() {
            [reply] if reply.success => self.snapshot(),
            [reply] => Err(reply.error.clone().unwrap_or_else(|| "sway rejected focus".into())),
            _ => Err("sway returned no activation status".into()),
        }
    }
}

fn peer(socket: &UnixStream) -> Result<i32, String> {
    let mut credentials = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the descriptor is live and credentials and length are writable.
    if unsafe { libc::getsockopt(socket.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, credentials.as_mut_ptr().cast(), &mut len) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    if len as usize != std::mem::size_of::<libc::ucred>() { return Err("invalid Wayland peer credentials".into()); }
    // SAFETY: a successful getsockopt initialized the full ucred.
    Ok(unsafe { credentials.assume_init() }.pid)
}

#[derive(Deserialize, Default)]
struct Geometry { x: f64, y: f64, width: f64, height: f64 }

#[derive(Deserialize)]
struct Node {
    id: u64,
    #[serde(rename = "type")]
    kind: String,
    name: Option<String>,
    pid: Option<i32>,
    app_id: Option<String>,
    shell: Option<String>,
    visible: Option<bool>,
    focused: bool,
    rect: Geometry,
    #[serde(default)]
    window_rect: Geometry,
    #[serde(default)]
    nodes: Vec<Node>,
    #[serde(default)]
    floating_nodes: Vec<Node>,
}

impl Node {
    fn append(self, snapshot: &mut Snapshot, floating: bool, hidden: bool) {
        let hidden = hidden || self.kind == "output" && self.name.as_deref() == Some("__i3");
        if let Some(pid) = self.pid.filter(|&pid| pid > 0) {
            let id = self.id.to_string();
            if self.focused && !hidden { snapshot.active = Some(id.clone()); }
            let Geometry { x, y, width, height } = self.rect;
            let frame = [x, y, width, height];
            let client = if self.window_rect.width > 0.0 && self.window_rect.height > 0.0 {
                [x + self.window_rect.x, y + self.window_rect.y, self.window_rect.width, self.window_rect.height]
            } else { frame };
            snapshot.windows.push(Window {
                id, pid, caption: self.name.unwrap_or_default(), app_id: self.app_id.unwrap_or_default(),
                class: String::new(), resource: String::new(), frame, buffer: client, client,
                minimized: hidden, on_desktop: self.visible.unwrap_or(self.focused) && !hidden,
                stack: i32::from(floating), xwayland: self.shell.as_deref() == Some("xwayland"),
                parent: String::new(), output: String::new(), toplevel: true,
            });
        }
        for child in self.nodes { child.append(snapshot, floating, hidden); }
        for child in self.floating_nodes { child.append(snapshot, true, hidden); }
    }
}
