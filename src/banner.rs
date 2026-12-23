//! The takeover banner process.
//!
//! The banner that tells the user their pointer and keyboard are in use is shown
//! by a separate process, this executable started with the `banner` argument.
//! The server itself is a plain stdio process without a GUI event loop, so it
//! cannot show a window; a child process can, and it ends together with the
//! takeover whatever happens to the server:
//!
//! * The server writes nothing to the child. It keeps the child's stdin open
//!   and closes it to end the banner. The child leaves when stdin reaches end
//!   of file, which the system also delivers when the server dies.
//! * The child prints `ready` on stdout once the banner is on screen. A child
//!   that prints anything else, exits or stays silent makes [`Banner::start`]
//!   fail, and the takeover does not go on without a banner.

use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc;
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

/// What the `banner` argument runs: shows the banner of this platform until
/// stdin reaches end of file.
pub fn run_child() -> std::process::ExitCode {
    close_inherited_descriptors();
    #[cfg(target_os = "macos")]
    {
        crate::backend::macos::banner::run()
    }
    #[cfg(target_os = "linux")]
    {
        crate::backend::linux::banner::run()
    }
}

/// Closes every descriptor above stderr that the server passed on by accident.
///
/// macOS has no atomic close-on-exec flag for new sockets, so a socket the
/// server opens while it starts the banner can reach this process. Kept open
/// here, it would hold a relay connection or a listening socket for as long as
/// the banner shows.
fn close_inherited_descriptors() {
    // SAFETY: sysconf and close have no memory safety requirements; closing a
    // descriptor that is not open only returns EBADF.
    unsafe {
        let max = libc::sysconf(libc::_SC_OPEN_MAX);
        let max = if max <= 0 { 1024 } else { max.min(65_536) } as libc::c_int;
        for fd in 3..max {
            libc::close(fd);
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
    child: Child,
    /// Held open for as long as the banner is wanted.
    stdin: Option<ChildStdin>,
}

impl Banner {
    /// The PID used to distinguish this process's pass-through overlay from other windows.
    #[cfg(target_os = "linux")]
    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Starts the banner process of this executable and waits until it shows.
    pub fn start() -> Result<Banner, String> {
        let exe = std::env::current_exe()
            .map_err(|e| format!("cannot locate this executable to start the banner: {e}"))?;
        let mut command = Command::new(exe);
        command.arg(SUBCOMMAND);
        Banner::start_command(command, READY_TIMEOUT)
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
        let mut banner = Banner { child, stdin };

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
                let status = wait_exit(&mut banner.child, Duration::from_millis(300));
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
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Ends the banner: closes the child's stdin, which makes it leave, and kills
    /// it when it does not. Safe to call more than once.
    pub fn stop(&mut self) {
        self.stdin = None;
        if wait_exit(&mut self.child, STOP_GRACE).is_some() {
            return;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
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
