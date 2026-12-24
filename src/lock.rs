//! Cross-process input lock.
//!
//! Several MCP server instances (one per agent harness) can run at the same
//! time on one desktop. `desktop_run` holds an exclusive `flock` on a shared
//! file while it executes so that plans from different instances never
//! interleave their actions.

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

/// Interval between attempts while another process holds the lock.
const RETRY_INTERVAL: Duration = Duration::from_millis(20);

#[derive(Debug)]
pub enum LockError {
    /// Another process kept the lock for the whole wait.
    Busy,
    /// The caller asked to stop waiting.
    Cancelled,
    Io(io::Error),
}

impl From<io::Error> for LockError {
    fn from(e: io::Error) -> Self {
        LockError::Io(e)
    }
}

/// Handle to the lock file location. Every acquisition opens its own file
/// description, so two acquisitions inside one process also exclude each other.
#[derive(Debug, Clone)]
pub struct InputLock {
    path: PathBuf,
}

/// Holds the lock until dropped (closing the descriptor releases the `flock`).
#[derive(Debug)]
pub struct LockGuard {
    _file: File,
}

#[cfg(target_os = "macos")]
impl LockGuard {
    pub(crate) fn raw_fd(&self) -> i32 {
        self._file.as_raw_fd()
    }
}

impl InputLock {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// `$A11Y_AUTOPILOT_LOCK_FILE` if set, otherwise `~/.cache/a11y-autopilot/input.lock`.
    pub fn default_path() -> PathBuf {
        if let Some(p) = std::env::var_os("A11Y_AUTOPILOT_LOCK_FILE") {
            return PathBuf::from(p);
        }
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        home.join(".cache")
            .join("a11y-autopilot")
            .join("input.lock")
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Takes the exclusive lock, waiting up to `timeout`. `should_stop` is polled
    /// while waiting so a cancelled request does not sit in the queue.
    pub fn acquire(
        &self,
        timeout: Duration,
        should_stop: impl Fn() -> bool,
    ) -> Result<LockGuard, LockError> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.path)?;
        let deadline = Instant::now() + timeout;
        loop {
            // SAFETY: `file` owns a valid descriptor for the duration of the call.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                // Record the holder for debugging; failures here are irrelevant.
                let _ = file.set_len(0);
                let _ = file.rewind();
                let _ = writeln!(file, "{}", std::process::id());
                return Ok(LockGuard { _file: file });
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::WouldBlock => {}
                io::ErrorKind::Interrupted => continue,
                _ => return Err(LockError::Io(err)),
            }
            if should_stop() {
                return Err(LockError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(LockError::Busy);
            }
            thread::sleep(RETRY_INTERVAL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_lock(name: &str) -> InputLock {
        let dir =
            std::env::temp_dir().join(format!("dax-lock-test-{}-{}", std::process::id(), name));
        InputLock::new(dir.join("input.lock"))
    }

    #[test]
    fn second_acquire_waits_then_reports_busy() {
        let lock = temp_lock("busy");
        let held = lock.acquire(Duration::from_millis(100), || false).unwrap();
        let started = Instant::now();
        let err = lock
            .acquire(Duration::from_millis(150), || false)
            .unwrap_err();
        assert!(matches!(err, LockError::Busy));
        assert!(started.elapsed() >= Duration::from_millis(140));
        drop(held);
        assert!(lock.acquire(Duration::from_millis(100), || false).is_ok());
    }

    #[test]
    fn waiter_gets_the_lock_when_holder_releases() {
        let lock = temp_lock("handoff");
        let held = lock.acquire(Duration::from_millis(100), || false).unwrap();
        let waiter = {
            let lock = lock.clone();
            thread::spawn(move || lock.acquire(Duration::from_secs(2), || false).is_ok())
        };
        thread::sleep(Duration::from_millis(100));
        drop(held);
        assert!(waiter.join().unwrap());
    }

    #[test]
    fn stop_request_aborts_the_wait() {
        let lock = temp_lock("stop");
        let _held = lock.acquire(Duration::from_millis(100), || false).unwrap();
        let err = lock.acquire(Duration::from_secs(5), || true).unwrap_err();
        assert!(matches!(err, LockError::Cancelled));
    }
}
