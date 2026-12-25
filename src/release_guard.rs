//! Keep a separate process and a copy of the input lease until held input is up.

use std::cell::RefCell;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitCode, Stdio};

use serde_json::{json, Value};

pub const SUBCOMMAND: &str = "release-input";
const LOCK: i32 = 3;

thread_local! {
    static SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
}

struct Scope {
    fd: i32,
    child: Option<Helper>,
    next: u64,
}

pub struct Guard;

pub fn install(fd: i32) -> Guard {
    SCOPE.with_borrow_mut(|scope| {
        *scope = Some(Scope {
            fd,
            child: None,
            next: 0,
        })
    });
    Guard
}

impl Drop for Guard {
    fn drop(&mut self) {
        SCOPE.with_borrow_mut(|scope| *scope = None);
    }
}

struct Helper {
    process: Child,
    send: Option<ChildStdin>,
    response: BufReader<ChildStdout>,
}

impl Helper {
    fn spawn(fd: i32) -> io::Result<Self> {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg(SUBCOMMAND)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // SAFETY: only async-signal-safe descriptor operations run before exec.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0
                    || libc::dup2(fd, LOCK) < 0
                    || libc::fcntl(LOCK, libc::F_SETFD, 0) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut process = command.spawn()?;
        let send = process.stdin.take();
        let response = BufReader::new(process.stdout.take().expect("piped stdout"));
        let mut child = Self {
            process,
            send,
            response,
        };
        child.ack()?;
        Ok(child)
    }

    fn send(&mut self, payload: Value) -> io::Result<()> {
        let pipe = self.send.as_mut().expect("helper stdin is open");
        serde_json::to_writer(&mut *pipe, &payload)?;
        pipe.write_all(b"\n")?;
        self.ack()
    }

    fn ack(&mut self) -> io::Result<()> {
        let mut reply = String::new();
        if self.response.read_line(&mut reply)? > 0 && reply == "ok\n" {
            Ok(())
        } else {
            Err(io::Error::other(
                "the release helper did not acknowledge input",
            ))
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.send = None;
        let _ = self.process.wait();
    }
}

pub(crate) fn record(payload: impl FnOnce() -> io::Result<Value>) -> io::Result<Option<u64>> {
    SCOPE.with_borrow_mut(|slot| {
        let Some(scope) = slot else { return Ok(None); };
        let mut payload = payload()?;
        let id = scope.next;
        scope.next += 1;
        if scope.child.is_none() {
            scope.child = Some(Helper::spawn(scope.fd)?);
        }
        payload["arm"] = id.into();
        scope.child.as_mut().expect("started helper").send(payload)?;
        Ok(Some(id))
    })
}

pub(crate) fn forget(id: u64) {
    SCOPE.with_borrow_mut(|scope| {
        if let Some(child) = scope.as_mut().and_then(|scope| scope.child.as_mut()) {
            let _ = child.send(json!({"clear": id}));
        }
    });
}

#[cfg(target_os = "macos")]
pub(crate) fn move_release(id: u64, at: [f64; 2]) -> io::Result<()> {
    SCOPE.with_borrow_mut(|scope| {
        if let Some(child) = scope.as_mut().and_then(|scope| scope.child.as_mut()) {
            child.send(json!({"move": id, "at": at}))?;
        }
        Ok(())
    })
}

pub fn run_child() -> ExitCode {
    // SAFETY: checking the inherited descriptor does not mutate the input lease.
    if unsafe { libc::fcntl(LOCK, libc::F_GETFD) } < 0 {
        return ExitCode::FAILURE;
    }
    // This child's only inherited non-stdio resource is the parent's flock.
    // SAFETY: closing an unopened descriptor is harmless. Keep the lease at fd 3.
    unsafe {
        let max = libc::sysconf(libc::_SC_OPEN_MAX).clamp(4, 65_536) as i32;
        for fd in 4..max {
            libc::close(fd);
        }
    }
    match watch(io::stdin().lock(), io::stdout().lock(), |msg| {
        #[cfg(target_os = "macos")]
        crate::backend::macos::release_guard::release(msg);
        #[cfg(target_os = "linux")]
        crate::backend::linux::release_guard_event(msg);
    }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn watch(
    input: impl BufRead,
    mut out: impl Write,
    mut replay: impl FnMut(Value),
) -> io::Result<()> {
    let mut held = std::collections::BTreeMap::new();
    let ack = |out: &mut dyn Write| out.write_all(b"ok\n").and_then(|()| out.flush());
    ack(&mut out)?;
    for line in input.lines() {
        let Ok(line) = line else {
            break;
        };
        let Ok(mut msg) = serde_json::from_str::<Value>(&line) else {
            break;
        };
        if let Some(id) = msg["arm"].as_u64() {
            held.insert(id, msg);
        } else if let Some(id) = msg["clear"].as_u64() {
            held.remove(&id);
        } else if let Some(id) = msg["move"].as_u64() {
            if let Some(record) = held.get_mut(&id) {
                record["at"] = msg["at"].take();
            }
        } else {
            break;
        }
        if ack(&mut out).is_err() {
            break;
        }
    }
    for msg in held.into_values().rev() {
        replay(msg);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eof_replays_only_unreleased_input_in_reverse_order() {
        let input = br#"{"arm":1,"at":[1,2]}
{"arm":2}
{"arm":3}
{"clear":2}
{"move":1,"at":[3,4]}
"#;
        let mut replies = Vec::new();
        let mut replayed = Vec::new();
        watch(&input[..], &mut replies, |msg| replayed.push(msg)).unwrap();
        assert_eq!(replies, b"ok\nok\nok\nok\nok\nok\n");
        assert_eq!(
            replayed,
            [json!({"arm": 3}), json!({"arm": 1, "at": [3, 4]})]
        );
    }

    #[test]
    fn keeps_input_armed_if_the_parent_dies_before_reading_the_ack() {
        struct ClosedAfterReady(bool);
        impl Write for ClosedAfterReady {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if std::mem::replace(&mut self.0, true) {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                Ok(data.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut replayed = Vec::new();
        watch(&br#"{"arm":42}"#[..], ClosedAfterReady(false), |msg| {
            replayed.push(msg)
        })
        .unwrap();
        assert_eq!(replayed, [json!({"arm": 42})]);
    }
}
