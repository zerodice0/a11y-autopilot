//! A bounded Wayland synchronization and anonymous protocol buffers.

use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use wayland_client::backend::WaylandError;
use wayland_client::protocol::wl_callback;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};

#[derive(Clone, Default)]
pub struct Sync(Arc<AtomicBool>);

pub fn done(_: &wl_callback::WlCallback, _: wl_callback::Event, done: &Sync) {
    done.0.store(true, Ordering::Relaxed);
}

pub fn roundtrip<S: Dispatch<wl_callback::WlCallback, Sync> + 'static>(
    conn: &Connection,
    queue: &mut EventQueue<S>,
    state: &mut S,
) -> Result<(), String> {
    roundtrip_before(conn, queue, state, Instant::now() + Duration::from_secs(2))
}

pub fn roundtrip_before<S: Dispatch<wl_callback::WlCallback, Sync> + 'static>(
    conn: &Connection,
    queue: &mut EventQueue<S>,
    state: &mut S,
    deadline: Instant,
) -> Result<(), String> {
    roundtrip_impl(conn, queue, state, deadline, None)
}

pub fn roundtrip_checked<S: Dispatch<wl_callback::WlCallback, Sync> + 'static>(
    conn: &Connection,
    queue: &mut EventQueue<S>,
    state: &mut S,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    roundtrip_impl(
        conn,
        queue,
        state,
        Instant::now() + Duration::from_secs(2),
        Some(cancelled),
    )
}

fn roundtrip_impl<S: Dispatch<wl_callback::WlCallback, Sync> + 'static>(
    conn: &Connection,
    queue: &mut EventQueue<S>,
    state: &mut S,
    deadline: Instant,
    cancelled: Option<&dyn Fn() -> bool>,
) -> Result<(), String> {
    let signal = Sync::default();
    let qh: QueueHandle<S> = queue.handle();
    conn.display().sync(&qh, signal.clone());
    require_event(dispatch(
        queue,
        state,
        |_| signal.0.load(Ordering::Relaxed),
        deadline,
        cancelled,
    )?)
}

pub fn until<S>(
    queue: &mut EventQueue<S>,
    state: &mut S,
    done: impl Fn(&S) -> bool,
) -> Result<(), String> {
    require_event(dispatch(
        queue,
        state,
        done,
        Instant::now() + Duration::from_secs(2),
        None,
    )?)
}

fn require_event(done: bool) -> Result<(), String> {
    if done {
        Ok(())
    } else {
        Err("the Wayland compositor did not answer in time".into())
    }
}

pub fn dispatch<S>(
    queue: &mut EventQueue<S>,
    state: &mut S,
    done: impl Fn(&S) -> bool,
    deadline: Instant,
    cancelled: Option<&dyn Fn() -> bool>,
) -> Result<bool, String> {
    loop {
        if cancelled.is_some_and(|check| check()) {
            return Err("capture was cancelled".into());
        }
        queue
            .dispatch_pending(state)
            .map_err(|e| format!("invalid Wayland response: {e}"))?;
        // Dispatch handlers may queue requests needed to produce the next
        // event (e.g. a configured surface attaches its first frame).
        queue
            .flush()
            .map_err(|e| format!("cannot send Wayland messages: {e}"))?;
        if done(state) {
            return Ok(true);
        }
        let Some(read) = queue.prepare_read() else {
            continue;
        };
        let mut fds = libc::pollfd {
            fd: read.connection_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let left = deadline.saturating_duration_since(Instant::now());
        let wait = left.as_millis().max(u128::from(!left.is_zero()));
        let wait = if cancelled.is_some() {
            wait.min(10)
        } else {
            wait
        };
        // SAFETY: fds contains a valid live descriptor and poll writes only one pollfd.
        let ready = unsafe { libc::poll(&mut fds, 1, wait as libc::c_int) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("waiting for Wayland failed: {error}"));
        }
        if ready == 0 {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            continue;
        }
        match read.read() {
            Ok(_) => (),
            // A nonblocking read can drain a partial message batch without yet
            // completing a Wayland event. Keep the same bounded deadline.
            Err(WaylandError::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(format!("cannot read the Wayland compositor response: {e}")),
        }
    }
}

pub fn memfd(name: &CStr) -> Result<File, String> {
    // SAFETY: name is a non-null, NUL-terminated C string.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(format!(
            "cannot create an anonymous Wayland buffer: {}",
            io::Error::last_os_error()
        ));
    }
    // SAFETY: memfd_create returned a new descriptor and ownership is transferred to File.
    Ok(unsafe { File::from_raw_fd(fd) })
}
