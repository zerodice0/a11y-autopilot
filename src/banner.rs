//! The takeover banner process.
//!
//! The banner that tells the user their pointer and keyboard are in use is shown
//! by a separate process, this executable started with the `banner` argument.
//! The server itself is a plain stdio process without a GUI event loop, so it
//! cannot show a window; a child process can, and it ends together with the
//! takeover whatever happens to the server:
//!
//! * The child leaves when stdin reaches end of file, including when the server
//!   dies. A prewarmed worker can also show and hide its banner on command.
//! * The child prints `ready` only once the banner is on screen. If a prewarmed
//!   worker cannot show it, the server reaps it and tries a fresh child. The
//!   takeover cannot continue without a ready banner.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::{mpsc, Condvar, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// The command line argument that makes this executable run as the banner.
pub const SUBCOMMAND: &str = "banner";

/// The line the banner process prints when the banner is on screen.
pub const READY_LINE: &str = "ready";

/// How long the banner process may take to show the banner.
pub const READY_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a banner process gets to leave on its own after its stdin closed.
const STOP_GRACE: Duration = Duration::from_millis(500);
const IDLE_GRACE: Duration = Duration::from_secs(300);

/// What the `banner` argument runs: shows the banner of this platform until
/// stdin reaches end of file.
pub fn run_child(worker: bool) -> std::process::ExitCode {
    close_inherited_descriptors();
    #[cfg(target_os = "linux")]
    use crate::backend::linux::banner as platform;
    #[cfg(target_os = "macos")]
    use crate::backend::macos::banner as platform;
    if worker {
        platform::run_worker()
    } else {
        platform::run()
    }
}

/// Closes every descriptor above stderr that the server passed on by accident.
///
/// macOS has no atomic close-on-exec flag for new sockets, so a socket the
/// server opens while it starts the banner can reach this process. Kept open
/// here, it would hold a relay connection or a listening socket for as long as
/// the banner shows.
pub(crate) fn close_inherited_descriptors() {
    close_inherited_descriptors_except(None);
}

pub(crate) fn close_inherited_descriptors_except(keep: Option<libc::c_int>) {
    // SAFETY: sysconf and close have no memory safety requirements; closing a
    // descriptor that is not open only returns EBADF.
    unsafe {
        #[cfg(target_os = "linux")]
        {
            let close = |first: u32, last: u32| libc::syscall(libc::SYS_close_range, first, last, 0u32) == 0;
            let closed = match keep {
                Some(fd) if fd >= 3 => {
                    (fd == 3 || close(3, fd as u32 - 1)) && close(fd as u32 + 1, u32::MAX)
                }
                _ => close(3, u32::MAX),
            };
            if closed {
                return;
            }
        }
        let max = libc::sysconf(libc::_SC_OPEN_MAX);
        let max = if max <= 0 { 1024 } else { max.min(65_536) } as libc::c_int;
        for fd in 3..max {
            if Some(fd) != keep {
                libc::close(fd);
            }
        }
    }
}

/// Tests that start child processes hold this while their children live, and a
/// test that needs a socket file nobody listens on holds it while it makes one:
/// on macOS a socket becomes close-on-exec only after it exists, so a child
/// started in between inherits it and keeps it listening.
#[cfg(test)]
pub(crate) fn child_process_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A running banner process. Dropping it ends the banner.
pub struct Banner {
    active: Option<Active>,
}

enum Active {
    Borrowed(std::sync::Arc<Mutex<Banner>>),
    Worker(Worker),
    Legacy {
        child: Child,
        stdin: Option<ChildStdin>,
    },
}

pub(crate) struct BannerLease(std::sync::Arc<Mutex<Banner>>);

thread_local! {
    static LEASE: std::cell::RefCell<Option<std::sync::Arc<Mutex<Banner>>>> =
        const { std::cell::RefCell::new(None) };
}

impl BannerLease {
    pub(crate) fn new(banner: Banner) -> Self {
        Self(std::sync::Arc::new(Mutex::new(banner)))
    }

    pub(crate) fn is_running(&self) -> bool {
        self.0.lock().unwrap().is_running()
    }

    pub(crate) fn with<T>(&self, action: impl FnOnce() -> T) -> T {
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                LEASE.with_borrow_mut(|lease| *lease = None);
            }
        }
        let _clear = Clear;
        LEASE.with_borrow_mut(|lease| *lease = Some(self.0.clone()));
        action()
    }
}

struct Worker {
    child: Child,
    input: Option<ChildStdin>,
    replies: mpsc::Receiver<String>,
    initialized: bool,
}

static IDLE: Mutex<Option<(Worker, Instant)>> = Mutex::new(None);
static IDLE_CHANGED: Condvar = Condvar::new();
static REAPER: LazyLock<bool> = LazyLock::new(|| {
    thread::Builder::new()
        .name("banner-idle".into())
        .spawn(|| {
            let mut idle = IDLE.lock().unwrap();
            loop {
                let Some((_, deadline)) = idle.as_ref() else {
                    idle = IDLE_CHANGED.wait(idle).unwrap();
                    continue;
                };
                let left = deadline.saturating_duration_since(Instant::now());
                if !left.is_zero() {
                    idle = IDLE_CHANGED.wait_timeout(idle, left).unwrap().0;
                    continue;
                }
                let expired = idle.take();
                drop(idle);
                drop(expired);
                idle = IDLE.lock().unwrap();
            }
        })
        .is_ok()
});

impl Worker {
    fn spawn() -> Result<Self, String> {
        let exe = std::env::current_exe()
            .map_err(|e| format!("cannot locate the banner worker executable: {e}"))?;
        let mut child = Command::new(exe)
            .args([SUBCOMMAND, "--worker"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("cannot start the banner worker: {e}"))?;
        let input = child.stdin.take().expect("stdin is piped");
        let output = child.stdout.take().expect("stdout is piped");
        let (send, replies) = mpsc::sync_channel(1);
        if let Err(e) = thread::Builder::new()
            .name("banner-worker".into())
            .spawn(move || {
                for line in BufReader::new(output).lines() {
                    if line.ok().is_none_or(|line| send.send(line).is_err()) {
                        break;
                    }
                }
            })
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("cannot read the banner worker's replies: {e}"));
        }
        Ok(Self {
            child,
            input: Some(input),
            replies,
            initialized: false,
        })
    }

    fn expect(&self, line: &str, timeout: Duration) -> Result<(), String> {
        match self.replies.recv_timeout(timeout) {
            Ok(reply) if reply == line => Ok(()),
            Ok(reply) => Err(format!("banner worker: {reply}")),
            Err(error) => Err(format!("banner worker did not acknowledge {line}: {error}")),
        }
    }

    fn show(&mut self, timeout: Duration) -> Result<(), String> {
        if !self.initialized {
            self.expect("idle", timeout)?;
            self.initialized = true;
        }
        self.send("show")?;
        self.expect(READY_LINE, timeout)
    }

    fn send(&mut self, command: &str) -> Result<(), String> {
        writeln!(
            self.input.as_mut().expect("worker stdin is open"),
            "{command}"
        )
        .map_err(|e| format!("cannot tell the banner worker to {command}: {e}"))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        drop(self.input.take());
        if wait_exit(&mut self.child, STOP_GRACE).is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Banner {
    /// Prepare the helper without showing an overlay or blocking the plan.
    pub fn prewarm() {
        if !cfg!(target_os = "macos")
            && std::env::var_os("DISPLAY").is_none()
            && std::env::var_os("WAYLAND_DISPLAY").is_none()
        {
            return;
        }
        if *REAPER {
            let mut idle = IDLE.lock().unwrap();
            if idle.is_none() {
                *idle = Worker::spawn()
                    .ok()
                    .map(|worker| (worker, Instant::now() + IDLE_GRACE));
                IDLE_CHANGED.notify_one();
            }
        }
    }

    /// The child PID identifies this banner's overlay among other windows.
    pub(crate) fn pid(&self) -> Option<u32> {
        Some(match self.active.as_ref()? {
            Active::Borrowed(banner) => return banner.lock().unwrap().pid(),
            Active::Worker(worker) => worker.child.id(),
            Active::Legacy { child, .. } => child.id(),
        })
    }

    /// Starts the banner process of this executable and waits until it shows.
    pub fn start() -> Result<Banner, String> {
        if let Some(lease) = LEASE.with_borrow(Clone::clone) {
            if !lease.lock().unwrap().is_running() {
                return Err("the input control banner is no longer visible".into());
            }
            return Ok(Self { active: Some(Active::Borrowed(lease)) });
        }
        let idle = IDLE.lock().unwrap().take();
        Self::start_with(idle, READY_TIMEOUT, || {
            let exe = std::env::current_exe()
                .map_err(|e| format!("cannot locate this executable to start the banner: {e}"))?;
            let mut command = Command::new(exe);
            command.arg(SUBCOMMAND);
            Self::start_command(command, READY_TIMEOUT)
        })
    }

    fn start_with(
        idle: Option<(Worker, Instant)>,
        timeout: Duration,
        fallback: impl FnOnce() -> Result<Self, String>,
    ) -> Result<Self, String> {
        if let Some((mut worker, deadline)) = idle {
            if Instant::now() < deadline
                && worker.child.try_wait().is_ok_and(|status| status.is_none())
                && worker.show(timeout).is_ok()
            {
                return Ok(Self {
                    active: Some(Active::Worker(worker)),
                });
            }
        }
        fallback()
    }

    /// Starts `command` as the banner process: it must print [`READY_LINE`]
    /// within `timeout`. Fails, and leaves nothing running, otherwise.
    pub fn start_command(mut command: Command, timeout: Duration) -> Result<Banner, String> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = command
            .spawn()
            .map_err(|e| format!("cannot start the banner process: {e}"))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("stdout is piped");
        let mut banner = Banner {
            active: Some(Active::Legacy { child, stdin }),
        };

        let (tx, rx) = mpsc::channel::<String>();
        let reader = thread::Builder::new()
            .name("banner-ready".into())
            .spawn(move || {
                let mut line = String::new();
                // End of file (the child ended) leaves `line` empty.
                let _ = BufReader::new(stdout).read_line(&mut line);
                let _ = tx.send(line);
            });
        if let Err(e) = reader {
            return Err(format!("cannot start the banner reader thread: {e}"));
        }

        match rx.recv_timeout(timeout) {
            Ok(line) if line.trim() == READY_LINE => Ok(banner),
            Ok(line) if !line.trim().is_empty() => {
                // The child explains itself (for example that no display is reachable).
                banner.stop();
                Err(format!("the banner process failed: {}", line.trim()))
            }
            Ok(_) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                // The child closed its output without saying ready.
                let status = match banner.active.as_mut() {
                    Some(Active::Legacy { child, .. }) => {
                        wait_exit(child, Duration::from_millis(300))
                    }
                    _ => None,
                };
                banner.stop();
                Err(match status {
                    Some(status) => {
                        format!("the banner process ended before it was shown ({status})")
                    }
                    None => "the banner process closed its output without showing the banner"
                        .to_string(),
                })
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                banner.stop();
                Err(format!(
                    "the banner was not shown within {} s",
                    timeout.as_secs_f32()
                ))
            }
        }
    }

    /// Whether the banner process is still alive.
    pub fn is_running(&mut self) -> bool {
        let child = match self.active.as_mut() {
            Some(Active::Borrowed(banner)) => return banner.lock().unwrap().is_running(),
            Some(Active::Worker(worker)) => &mut worker.child,
            Some(Active::Legacy { child, .. }) => child,
            None => return false,
        };
        matches!(child.try_wait(), Ok(None))
    }

    /// Ends the banner: closes the child's stdin, which makes it leave, and kills
    /// it when it does not. Safe to call more than once.
    pub fn stop(&mut self) {
        match self.active.take() {
            Some(Active::Worker(mut worker)) => {
                if worker
                    .send("hide")
                    .and_then(|()| worker.expect("hidden", STOP_GRACE))
                    .is_ok()
                {
                    let old = IDLE
                        .lock()
                        .unwrap()
                        .replace((worker, Instant::now() + IDLE_GRACE));
                    IDLE_CHANGED.notify_one();
                    drop(old);
                }
            }
            Some(Active::Legacy { mut child, stdin }) => {
                drop(stdin);
                stop_child(&mut child);
            }
            Some(Active::Borrowed(_)) | None => {}
        }
    }
}

pub(crate) fn stop_child(child: &mut Child) {
    if wait_exit(child, STOP_GRACE).is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Waits up to `limit` for the child to end; `None` when it is still running.
fn wait_exit(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            _ => return None,
        }
    }
}

impl Drop for Banner {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.arg("-c").arg(script);
        c
    }

    fn temp_file(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("dax-banner-test-{}-{name}", std::process::id()))
    }

    fn process_exists(pid: i32) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[test]
    fn a_stalled_worker_is_reaped_before_a_fresh_banner_starts() {
        let _children = child_process_guard();
        let mut child = sh("exec cat >/dev/null")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let (_silent, replies) = mpsc::channel();
        let worker = Worker {
            input: child.stdin.take(),
            child,
            replies,
            initialized: true,
        };
        let pid = i32::try_from(worker.child.id()).unwrap();
        let banner = Banner::start_with(
            Some((worker, Instant::now() + IDLE_GRACE)),
            Duration::from_millis(20),
            || {
                assert!(
                    !process_exists(pid),
                    "the old worker must be reaped before retry"
                );
                Banner::start_command(sh("echo ready; exec cat >/dev/null"), READY_TIMEOUT)
            },
        )
        .unwrap();
        assert_ne!(banner.pid(), Some(pid as u32));
    }

    #[test]
    fn a_banner_that_says_ready_runs_until_it_is_stopped() {
        let _children = child_process_guard();
        let marker = temp_file("left");
        let _ = std::fs::remove_file(&marker);
        let script = format!(
            "echo ready; cat >/dev/null; echo left > {}",
            marker.display()
        );
        let mut banner = Banner::start_command(sh(&script), Duration::from_secs(5)).unwrap();
        assert!(banner.is_running());
        let started = Instant::now();
        banner.stop();
        assert!(!banner.is_running());
        assert!(started.elapsed() < Duration::from_millis(400));
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            "left",
            "closing stdin is what ends the banner, not a kill"
        );
        banner.stop(); // a second stop is harmless
        let _ = std::fs::remove_file(&marker);
    }

    #[test]
    fn dropping_the_banner_ends_the_process() {
        let _children = child_process_guard();
        let pid_file = temp_file("pid");
        let script = format!(
            "echo $$ > {}; echo ready; cat >/dev/null",
            pid_file.display()
        );
        let banner = Banner::start_command(sh(&script), Duration::from_secs(5)).unwrap();
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(process_exists(pid));
        drop(banner);
        assert!(
            !process_exists(pid),
            "the child was waited for before drop returned"
        );
        let _ = std::fs::remove_file(&pid_file);
    }

    #[test]
    fn a_stubborn_banner_is_killed() {
        let _children = child_process_guard();
        // Ignores end of file and the polite way out.
        let pid_file = temp_file("stubborn");
        let script = format!(
            "echo $$ > {}; echo ready; while true; do sleep 1; done",
            pid_file.display()
        );
        let mut banner = Banner::start_command(sh(&script), Duration::from_secs(5)).unwrap();
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        banner.stop();
        assert!(!process_exists(pid));
        let _ = std::fs::remove_file(&pid_file);
    }

    #[test]
    fn a_banner_that_reports_an_error_fails_the_start() {
        let _children = child_process_guard();
        let e = Banner::start_command(
            sh("echo 'cannot reach the window server'; exit 1"),
            Duration::from_secs(5),
        )
        .err()
        .expect("must fail");
        assert!(e.contains("cannot reach the window server"), "{e}");
    }

    #[test]
    fn a_banner_that_exits_silently_fails_the_start() {
        let _children = child_process_guard();
        let e = Banner::start_command(sh("exit 3"), Duration::from_secs(5))
            .err()
            .expect("must fail");
        assert!(e.contains("ended before it was shown"), "{e}");
        assert!(e.contains('3'), "the exit status is reported: {e}");
    }

    #[test]
    fn a_banner_that_never_shows_is_killed_at_the_timeout() {
        let _children = child_process_guard();
        let pid_file = temp_file("silent");
        let script = format!("echo $$ > {}; sleep 30", pid_file.display());
        let started = Instant::now();
        let e = Banner::start_command(sh(&script), Duration::from_millis(300))
            .err()
            .expect("must fail");
        assert!(e.contains("was not shown"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(3));
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(!process_exists(pid), "nothing is left running");
        let _ = std::fs::remove_file(&pid_file);
    }

    #[test]
    fn a_missing_executable_fails_the_start() {
        let _children = child_process_guard();
        let e = Banner::start_command(
            Command::new("/nonexistent/a11y-autopilot"),
            Duration::from_secs(1),
        )
        .err()
        .expect("must fail");
        assert!(e.contains("cannot start the banner process"), "{e}");
    }

    #[test]
    fn a_banner_that_dies_later_is_noticed() {
        let _children = child_process_guard();
        let mut banner =
            Banner::start_command(sh("echo ready; sleep 0.2"), Duration::from_secs(5)).unwrap();
        assert!(banner.is_running());
        thread::sleep(Duration::from_millis(600));
        assert!(!banner.is_running());
    }
}
