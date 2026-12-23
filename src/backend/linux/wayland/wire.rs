//! A bounded Wayland synchronization and anonymous protocol buffers.

use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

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
    let signal = Sync::default();
    let qh: QueueHandle<S> = queue.handle();
    conn.display().sync(&qh, signal.clone());
    until(queue, state, |_| signal.0.load(Ordering::Relaxed))
}

pub fn until<S>(
    queue: &mut EventQueue<S>,
    state: &mut S,
    done: impl Fn(&S) -> bool,
) -> Result<(), String> {
    queue
        .flush()
        .map_err(|e| format!("cannot send Wayland messages: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        queue
            .dispatch_pending(state)
            .map_err(|e| format!("invalid Wayland response: {e}"))?;
        if done(state) {
            return Ok(());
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
        if left.is_zero() {
            return Err("the Wayland compositor did not answer in time".into());
        }
        // SAFETY: fds contains a valid live descriptor and poll writes only one pollfd.
        let ready = unsafe { libc::poll(&mut fds, 1, left.as_millis().max(1) as libc::c_int) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("waiting for Wayland failed: {error}"));
        }
        if ready == 0 {
            return Err("the Wayland compositor did not answer in time".into());
        }
        read.read()
            .map_err(|e| format!("cannot read the Wayland compositor response: {e}"))?;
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
