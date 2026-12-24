//! XTEST text is safe on KWin only while it stays inside the identified rootless XWayland server.

use std::ffi::OsStr;
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use x11rb::protocol::xproto::{ConnectionExt as _, Window};

use super::{keymap, windows::Xserver, x};
use crate::backend::takeover::{TakeoverError, TextTransaction};

pub struct XWaylandText {
    server: Xserver,
    window: Window,
    plan: keymap::Prepared,
}

impl XWaylandText {
    pub fn open(compositor: u32, app_pid: u32, title: &str, text: &str) -> Result<Self, String> {
        let display =
            std::env::var("DISPLAY").map_err(|_| "the XWayland DISPLAY is unavailable")?;
        let number = display
            .strip_prefix(':')
            .and_then(|s| s.split('.').next())
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .ok_or("the XWayland display is not a local socket")?;
        let display = format!(":{number}");
        let server = Xserver::connect()?;
        let peer = peer_pid(&server)?;
        if peer != compositor {
            return Err("the X socket is not owned by the target Wayland compositor".into());
        }
        if !has_direct_xwayland(peer, &display)? {
            return Err(
                "could not verify a rootless XWayland server without XTEST portal forwarding"
                    .into(),
            );
        }
        server.check_xtest()?;
        let window = server
            .active_window()
            .ok_or("there is no active XWayland window")?;
        if server.active_property().is_none()
            || server.client_pid(window) != Some(app_pid)
            || server.window_title(window).as_deref() != Some(title)
        {
            return Err("the active XWayland window does not match KWin's focused window".into());
        }
        let plan = keymap::Prepared::new(&server, text, false).map_err(|error| error.message)?;
        Ok(Self {
            server,
            window,
            plan,
        })
    }

    fn has_focus(&self) -> Result<bool, String> {
        if self.server.active_window() != Some(self.window) {
            return Ok(false);
        }
        let conn = &self.server.conn;
        let mut focus = x(
            x(conn.get_input_focus(), "reading XWayland focus")?.reply(),
            "reading XWayland focus",
        )?
        .focus;
        while focus > 1 && focus != self.server.root {
            if focus == self.window {
                return Ok(true);
            }
            focus = x(
                x(
                    conn.query_tree(focus),
                    "reading the XWayland focus hierarchy",
                )?
                .reply(),
                "reading the XWayland focus hierarchy",
            )?
            .parent;
        }
        Ok(false)
    }

    pub fn type_transaction(
        &self,
        run: &mut TextTransaction<'_>,
        mut dispatch: impl FnMut(
            Option<&mut dyn FnMut() -> Result<(), TakeoverError>>,
        ) -> Result<(), TakeoverError>,
    ) -> Result<(), TakeoverError> {
        let feed = Default::default();
        self.plan.run(&self.server, &feed, |batch| {
            run(&mut |text| {
                batch.type_piece(&self.server, &feed, text, |stroke, _| match stroke {
                    keymap::Stroke::PrepareMap => dispatch(None),
                    keymap::Stroke::Key(key, Some((target, symbol))) => dispatch(Some(&mut || {
                        if self.window != target
                            || !self.has_focus().map_err(TakeoverError::failed)?
                        {
                            return Err(TakeoverError::failed(
                                "the designated XWayland text window lost focus",
                            ));
                        }
                        keymap::tap_mapped(&self.server, &feed, key.keycode, target, symbol)
                    })),
                    keymap::Stroke::Key(_, None) => {
                        unreachable!("XWayland always maps each text symbol")
                    }
                })
            })
        })
    }
}

fn peer_pid(server: &Xserver) -> Result<u32, String> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the live socket and sized output storage remain valid through getsockopt.
    let status = unsafe {
        libc::getsockopt(
            server.conn.stream().as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut length,
        )
    };
    if status != 0 || cred.pid <= 0 {
        return Err("cannot verify the XWayland socket peer".into());
    }
    Ok(cred.pid as u32)
}

fn has_direct_xwayland(compositor: u32, display: &str) -> Result<bool, String> {
    let children = fs::read_to_string(format!("/proc/{compositor}/task/{compositor}/children"))
        .map_err(|e| format!("cannot identify the compositor's XWayland instance: {e}"))?;
    let mut verified = false;
    for child in children.split_ascii_whitespace() {
        let Ok(pid) = child.parse::<u32>() else {
            continue;
        };
        let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe")) else {
            continue;
        };
        if exe.file_name() != Some(OsStr::new("Xwayland")) {
            continue;
        }
        let args = fs::read(format!("/proc/{pid}/cmdline")).map_err(|e| e.to_string())?;
        let mut args = args.split(|&b| b == 0);
        let executable = args.next().unwrap_or_default();
        if Path::new(OsStr::from_bytes(executable)).file_name() != Some(OsStr::new("Xwayland")) {
            continue;
        }
        let mut matching = false;
        let mut rootless = false;
        let mut portal = false;
        for arg in args {
            matching |= arg == display.as_bytes();
            rootless |= arg == b"-rootless";
            portal |= arg == b"-enable-ei-portal";
        }
        if matching {
            if verified || !rootless || portal {
                return Ok(false);
            }
            verified = true;
        }
    }
    Ok(verified)
}
