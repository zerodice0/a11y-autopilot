//! Keep a separate process and a copy of the input lease until held input is up.

use std::cell::RefCell;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitCode, Stdio};

use serde_json::{json, Value};

pub const SUBCOMMAND: &str = "macos-release-input";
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
                if libc::dup2(fd, LOCK) < 0 || libc::fcntl(LOCK, libc::F_SETFD, 0) < 0 {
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

pub(super) fn record(
    event: &super::synth::Event,
    route: super::synth::Route,
    at: Option<super::synth::CgPoint>,
) -> io::Result<Option<u64>> {
    SCOPE.with_borrow_mut(|slot| {
        let Some(scope) = slot else { return Ok(None); };
        let payload = event.release_data().ok_or_else(|| io::Error::other("could not serialize the input release"))?;
        let id = scope.next;
        scope.next += 1;
        if scope.child.is_none() { scope.child = Some(Helper::spawn(scope.fd)?); }
        let (pid, number, ox, oy) = match route {
            super::synth::Route::Hid => (0, 0, 0.0, 0.0),
            super::synth::Route::Window(w) => (w.pid, w.number, w.origin.x, w.origin.y),
        };
        let point = at.map(|p| [p.x, p.y]);
        scope.child.as_mut().expect("started helper").send(json!({"arm": id, "pid": pid, "number": number, "origin": [ox, oy], "at": point, "event": payload}))?;
        Ok(Some(id))
    })
}

pub(super) fn forget(id: u64) {
    SCOPE.with_borrow_mut(|scope| {
        if let Some(child) = scope.as_mut().and_then(|scope| scope.child.as_mut()) {
            let _ = child.send(json!({"clear": id}));
        }
    });
}

pub(super) fn move_release(id: u64, at: super::synth::CgPoint) -> io::Result<()> {
    SCOPE.with_borrow_mut(|scope| {
        if let Some(child) = scope.as_mut().and_then(|scope| scope.child.as_mut()) {
            child.send(json!({"move": id, "at": [at.x, at.y]}))?;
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
        release(msg);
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

fn release(mut msg: Value) -> Option<()> {
    use super::synth::{CgPoint, Event, Route, WindowRoute};
    let bytes: Vec<u8> = serde_json::from_value(msg["event"].take()).ok()?;
    let event = Event::from_release_data(&bytes)?;
    let point = |data: &Value| {
        Some(CgPoint {
            x: data[0].as_f64()?,
            y: data[1].as_f64()?,
        })
    };
    let at = point(&msg["at"]);
    let pid = msg["pid"].as_i64()? as i32;
    let route = if pid == 0 {
        if event.physical_input_held() {
            return None;
        }
        Route::Hid
    } else {
        let number = msg["number"].as_u64()? as u32;
        if super::background::current_window(number)?.pid != pid as u32 {
            return None;
        }
        Route::Window(WindowRoute {
            pid,
            number,
            origin: point(&msg["origin"])?,
            set_local: super::background::symbol(c"CGEventSetWindowLocation")?,
            set_field: super::background::symbol(c"SLEventSetIntegerValueField")?,
        })
    };
    event.post(route, at);
    if let Route::Window(window) = route {
        // Keep the sender alive across a WindowServer round trip: exiting
        // immediately after a PID post can lose the release in transit.
        let _ = super::background::current_window(window.number);
    }
    Some(())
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
