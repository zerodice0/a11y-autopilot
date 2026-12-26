//! Noctalia's per-compositor IPC status, without spawning its CLI.

use std::cell::Cell;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::{ffi::OsStrExt, fs::FileTypeExt, net::UnixStream};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;

const TIMEOUT: Duration = Duration::from_millis(20);
const LOCK_HINT_TTL: Duration = Duration::from_millis(100);

pub(super) struct Noctalia {
    socket: PathBuf,
    lock_hint: Cell<Option<(Instant, bool)>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Status {
    pub(super) locked: bool,
    polkit: bool,
}

impl Noctalia {
    pub(super) fn detect() -> Option<Self> {
        if std::env::var_os("WAYLAND_SOCKET").is_some() {
            return None;
        }
        let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
        let display = PathBuf::from(std::env::var_os("WAYLAND_DISPLAY")?);
        let display = if display.is_absolute() {
            display.strip_prefix(&runtime).ok()?
        } else {
            &display
        };
        let mut parts = display.components();
        let Component::Normal(name) = parts.next()? else {
            return None;
        };
        if parts.next().is_some() {
            return None;
        }
        let mut filename = OsString::from("noctalia-");
        filename.push(name);
        filename.push(".sock");
        let socket = runtime.join(filename);
        if !socket.symlink_metadata().ok()?.file_type().is_socket() {
            return None;
        }
        if connect(&socket).is_err_and(|e| {
            matches!(e.kind(), io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound)
        }) {
            // The shell may have exited without unlinking its socket.
            return None;
        }
        Some(Self { socket, lock_hint: Cell::new(None) })
    }

    pub(super) fn status(&self) -> Option<Status> {
        let mut connection = connect(&self.socket).ok()?;
        connection.set_write_timeout(Some(TIMEOUT)).ok()?;
        // Commands are prefixed with the working directory and delimited by
        // EOF, not a newline. Status does not need the caller's directory.
        connection.write_all(b"/\x1estatus").ok()?;
        connection.shutdown(Shutdown::Write).ok()?;
        let start = Instant::now();
        let mut bytes = [0; 512];
        let mut len = 0;
        while len < bytes.len() {
            let remaining = TIMEOUT.checked_sub(start.elapsed())?;
            connection.set_read_timeout(Some(remaining.max(Duration::from_micros(1)))).ok()?;
            let n = connection.read(&mut bytes[len..]).ok()?;
            if n == 0 {
                return parse(&bytes[..len]);
            }
            len += n;
        }
        None
    }

    pub(super) fn input_status(&self) -> Option<Status> {
        if let Some(status) = self.status() {
            self.lock_hint.set(None);
            return Some(status);
        }
        let locked = if let Some((_, locked)) = self.lock_hint.get()
            .filter(|(at, _)| at.elapsed() < LOCK_HINT_TTL)
        {
            locked
        } else {
            let locked = super::desktop_apps::logind_locked() == Some(true);
            self.lock_hint.set(Some((Instant::now(), locked)));
            locked
        };
        // A positive hint confirms the lock, but a negative hint cannot
        // identify Noctalia's active panel or prove the screen is unlocked.
        locked.then_some(Status { locked: true, polkit: false })
    }
}

fn connect(path: &Path) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    // A pathname socket also needs a trailing NUL.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (out, &byte) in address.sun_path.iter_mut().zip(bytes) {
        *out = byte as libc::c_char;
    }
    // A blocking Unix connect could wait indefinitely on a full accept queue.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let result = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&raw const address).cast(),
            std::mem::size_of_val(&address) as libc::socklen_t,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn parse(bytes: &[u8]) -> Option<Status> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Reply<'a> {
        locked: bool,
        panel_open: bool,
        #[serde(borrow)]
        active_panel_id: Option<std::borrow::Cow<'a, str>>,
    }
    let reply: Reply<'_> = serde_json::from_slice(bytes).ok()?;
    if reply.panel_open && reply.active_panel_id.as_deref().is_none_or(str::is_empty) {
        return None;
    }
    Some(Status {
        locked: reply.locked,
        polkit: reply.active_panel_id.as_deref() == Some("polkit"),
    })
}

pub(super) fn refusal(state: Option<Status>, panel_recipient: bool) -> Option<&'static str> {
    match state {
        Some(Status { locked: true, .. }) => Some("the Linux desktop is locked"),
        Some(Status { polkit: true, .. }) => {
            Some("Noctalia's polkit panel is a protected system security prompt")
        }
        None if panel_recipient => {
            Some("cannot rule out a Noctalia security prompt at the input target")
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_shell_status_and_rejects_incomplete_replies() {
        assert_eq!(
            parse(br#"{"barVisible":true,"panelOpen":false,"activePanelId":null,"locked":true}"#),
            Some(Status { locked: true, polkit: false }),
        );
        assert_eq!(
            parse(br#"{"panelOpen":true,"activePanelId":"polk\u0069t","locked":false}"#),
            Some(Status { locked: false, polkit: true }),
        );
        assert!(parse(br#"{"panelOpen":true,"locked":false}"#).is_none());
        assert!(parse(br#"{"panelOpen":false,"locked":"false"}"#).is_none());
        assert!(parse(b"error: incomplete IPC command\n").is_none());
    }

    #[test]
    fn blocks_lock_and_polkit_globally_but_unknown_state_only_at_a_panel() {
        let locked = parse(br#"{"panelOpen":false,"activePanelId":null,"locked":true}"#);
        let polkit = parse(br#"{"panelOpen":true,"activePanelId":"polkit","locked":false}"#);
        let launcher = parse(br#"{"panelOpen":true,"activePanelId":"launcher","locked":false}"#);
        for panel_recipient in [false, true] {
            assert!(refusal(locked, panel_recipient).is_some());
            assert!(refusal(polkit, panel_recipient).is_some());
            assert_eq!(refusal(launcher, panel_recipient), None);
        }
        assert!(refusal(None, true).is_some());
        assert_eq!(refusal(None, false), None);
    }
}
