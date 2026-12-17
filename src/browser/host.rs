//! The native messaging host: the process Chrome starts for the extension.
//!
//! Chrome speaks framed JSON to it on stdin and stdout and ends it by closing
//! them. The host serves what the extension reports to MCP servers that connect
//! to the relay socket (see [`super::hub`]).
//!
//! One host serves the socket at a time. A second browser profile that loads the
//! extension starts a second host; it waits, without disturbing the first, and
//! takes the socket over when the first one ends. Ownership is a `flock` on a
//! file next to the socket: the kernel releases it however the owner dies, so a
//! host that was killed leaves nothing behind that could keep the others out.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use super::hub::Hub;
use super::protocol::extension_origin;
use super::socket_path;

/// How often a host that does not own the socket looks again.
const STANDBY_POLL: Duration = Duration::from_millis(500);

/// A bound relay socket and the lock that makes it ours. Dropping it removes
/// the socket file.
pub struct Bound {
    pub listener: UnixListener,
    path: PathBuf,
    _lock: File,
}

impl Drop for Bound {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn lock_path(socket: &Path) -> PathBuf {
    let mut name = socket.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// Binds the relay socket unless another host owns it (`None`). The socket is
/// readable and writable by its owner alone.
pub fn try_bind(path: &Path) -> io::Result<Option<Bound>> {
    if let Some(dir) = path.parent() {
        // A directory made for the socket is private; an existing one is left as it is.
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path(path))?;
    // SAFETY: `lock` owns a valid descriptor for the duration of the call.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let e = io::Error::last_os_error();
        return if e.kind() == io::ErrorKind::WouldBlock {
            Ok(None)
        } else {
            Err(e)
        };
    }
    // Whoever owned the socket before is gone: its file is stale.
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, Permissions::from_mode(0o600))?;
    Ok(Some(Bound {
        listener,
        path: path.to_path_buf(),
        _lock: lock,
    }))
}

/// The user id of the process on the other end of a connection.
#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    // SAFETY: a zeroed plain-old-data struct that the call fills.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the pointers refer to `cred` and `len`, which outlive the call.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::addr_of_mut!(cred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.uid)
}

#[cfg(target_os = "macos")]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: the pointers refer to locals that outlive the call.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

/// Serves clients of the socket until the process ends. A connection from
/// another user is closed without a word.
fn accept_clients(hub: &Arc<Hub>, listener: &UnixListener) {
    // SAFETY: no arguments, cannot fail.
    let me = unsafe { libc::geteuid() };
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                eprintln!("a11y-autopilot: accepting a client failed: {e}");
                continue;
            }
        };
        match peer_uid(&stream) {
            Ok(uid) if uid == me => {}
            Ok(uid) => {
                eprintln!("a11y-autopilot: refused a client of user {uid}");
                continue;
            }
            Err(e) => {
                eprintln!("a11y-autopilot: cannot tell who connected: {e}");
                continue;
            }
        }
        let hub = Arc::clone(hub);
        let spawned = thread::Builder::new()
            .name("relay-client".into())
            .spawn(move || hub.serve_client(stream));
        if let Err(e) = spawned {
            eprintln!("a11y-autopilot: cannot start a client thread: {e}");
        }
    }
}

/// Waits for the socket to be free, binds it and serves it.
fn serve_when_free(hub: Arc<Hub>, path: PathBuf, slot: Arc<Mutex<Option<Bound>>>) {
    loop {
        match try_bind(&path) {
            Ok(Some(bound)) => {
                let listener = match bound.listener.try_clone() {
                    Ok(l) => l,
                    Err(e) => {
                        eprintln!("a11y-autopilot: cannot use the relay socket: {e}");
                        std::process::exit(1);
                    }
                };
                // The main thread drops it on the way out, which removes the file.
                *slot.lock().unwrap() = Some(bound);
                accept_clients(&hub, &listener);
                return;
            }
            Ok(None) => thread::sleep(STANDBY_POLL),
            Err(e) => {
                eprintln!(
                    "a11y-autopilot: cannot open the relay socket {}: {e}",
                    path.display()
                );
                std::process::exit(1);
            }
        }
    }
}

/// Runs the host. `origin` is the extension origin Chrome passes as the first
/// argument; it is absent when the host is started by hand.
pub fn run(origin: Option<&str>) -> ExitCode {
    if let Some(origin) = origin {
        if origin != extension_origin() {
            eprintln!(
                "a11y-autopilot: this host serves {} only, not {origin}",
                extension_origin()
            );
            return ExitCode::FAILURE;
        }
    }
    let hub = Hub::new(io::stdout());
    let (done_tx, done_rx) = mpsc::channel::<()>();
    {
        let hub = Arc::clone(&hub);
        thread::spawn(move || {
            hub.pump_extension(io::stdin().lock());
            let _ = done_tx.send(());
        });
    }
    let slot: Arc<Mutex<Option<Bound>>> = Arc::new(Mutex::new(None));
    {
        let hub = Arc::clone(&hub);
        let slot = Arc::clone(&slot);
        let path = socket_path();
        thread::spawn(move || serve_when_free(hub, path, slot));
    }
    // The browser closing the pipe is the signal to stop.
    let _ = done_rx.recv();
    drop(slot.lock().unwrap().take());
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use super::*;

    fn temp_socket(name: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("a11y-r-{}-{name}", std::process::id()))
            .join("relay.sock")
    }

    fn cleanup(path: &Path) {
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn the_socket_is_private_and_only_one_host_owns_it_at_a_time() {
        let path = temp_socket("own");
        let first = try_bind(&path).unwrap().expect("the free socket");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            dir_mode, 0o700,
            "a directory made for the socket is private"
        );

        assert!(
            try_bind(&path).unwrap().is_none(),
            "a second host must wait"
        );
        // The owner is reachable meanwhile.
        UnixStream::connect(&path).expect("connect to the owner");

        drop(first);
        assert!(!path.exists(), "the socket file goes with its owner");
        let second = try_bind(&path).unwrap();
        assert!(second.is_some(), "the waiting host takes over");
        drop(second);
        cleanup(&path);
    }

    #[test]
    fn a_stale_socket_file_of_a_dead_host_is_replaced() {
        let path = temp_socket("stale");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // What a killed host leaves: a socket file nobody listens on.
        drop(UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        assert!(UnixStream::connect(&path).is_err());

        let bound = try_bind(&path)
            .unwrap()
            .expect("the stale socket is taken over");
        UnixStream::connect(&path).expect("the new owner listens");
        drop(bound);
        cleanup(&path);
    }

    #[test]
    fn the_peer_of_a_connection_is_identified_by_user_id() {
        let (a, _b) = UnixStream::pair().unwrap();
        // SAFETY: no arguments, cannot fail.
        let me = unsafe { libc::geteuid() };
        assert_eq!(peer_uid(&a).unwrap(), me);
    }
}
