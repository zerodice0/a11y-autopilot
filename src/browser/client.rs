//! The MCP server's side of the relay socket.
//!
//! Every browser tool call opens its own connection, talks to the host and
//! closes the connection when it is done. A closed connection gives back the
//! tab leases it held, so a call that fails, is cancelled or is killed never
//! leaves a tab locked.

use std::collections::VecDeque;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::frame::{read_json, write_json, MAX_SOCKET_FRAME};
use super::protocol::{code, RemoteError, PROTOCOL_VERSION};
use crate::cancel::CancelToken;

/// What to do when no extension can be reached.
pub const INSTALL_HINT: &str = "To set up the browser relay: run `a11y-autopilot install` once, then in Chrome open \
chrome://extensions, switch on Developer mode, choose \"Load unpacked\" and select the `extension` directory of the \
a11y-autopilot repository; the extension connects by itself (see the browser relay section of README.md)";

/// How long the host may take to answer `hello`.
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one frame may take to arrive once its first bytes did.
const FRAME_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a waiting call looks at its cancellation flag.
const CANCEL_POLL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, PartialEq)]
pub enum RelayError {
    /// There is no extension to talk to; the message says what to do about it.
    Unavailable(String),
    /// The host or the extension answered with an error.
    Remote(RemoteError),
    /// The host went away in the middle of a conversation.
    Disconnected(String),
    /// The host did not answer in time.
    Timeout(String),
    Cancelled,
    /// The host said something this client cannot read.
    Protocol(String),
}

impl RelayError {
    pub fn unavailable(reason: impl std::fmt::Display) -> Self {
        RelayError::Unavailable(format!("{reason}. {INSTALL_HINT}"))
    }
}

/// Something the host tells a client without being asked.
#[derive(Debug, Clone, PartialEq)]
pub enum RelayEvent {
    /// Chrome took the debugger off the tab (the user pressed Cancel on the
    /// "debugging" bar, the tab closed, or DevTools took over).
    Detached { tab: i64, reason: String },
}

/// What a plan runner needs from a connection: one request at a time, and the
/// events that arrived between requests.
pub trait Relay {
    fn call(&mut self, method: &str, params: Value, timeout: Duration)
        -> Result<Value, RelayError>;
    fn poll_event(&mut self) -> Option<RelayEvent>;
}

/// Where to find the host.
#[derive(Debug, Clone)]
pub struct Client {
    socket: PathBuf,
}

impl Client {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Connects and greets the host. Fails with [`RelayError::Unavailable`] when
    /// there is no host, or its extension is not there or does not match.
    pub fn connect(&self, cancel: &CancelToken) -> Result<Conn, RelayError> {
        let stream = UnixStream::connect(&self.socket).map_err(|e| {
            RelayError::unavailable(match e.kind() {
                io::ErrorKind::NotFound => format!(
                    "no browser is connected: the relay socket {} does not exist (Chrome is not running, \
                     or the extension or the native messaging host is not installed)",
                    self.socket.display()
                ),
                io::ErrorKind::ConnectionRefused => format!(
                    "no browser is connected: nothing listens on the relay socket {} (the host that made it \
                     is gone; reload the extension or restart Chrome)",
                    self.socket.display()
                ),
                _ => format!("cannot connect to the relay socket {}: {e}", self.socket.display()),
            })
        })?;
        let mut conn = Conn::from_stream(stream, cancel.clone())
            .map_err(|e| RelayError::unavailable(format!("cannot use the relay socket: {e}")))?;
        let hello = conn
            .call(
                "hello",
                json!({ "protocol": PROTOCOL_VERSION }),
                HELLO_TIMEOUT,
            )
            .map_err(|e| match e {
                RelayError::Remote(r) => RelayError::unavailable(match r.code.as_str() {
                    code::EXTENSION_DISCONNECTED | code::EXTENSION_NOT_READY => {
                        format!("the browser extension is not connected ({})", r.message)
                    }
                    _ => r.message,
                }),
                other => other,
            })?;
        let theirs = hello.get("protocol").and_then(Value::as_u64);
        if theirs != Some(u64::from(PROTOCOL_VERSION)) {
            return Err(RelayError::unavailable(format!(
                "the relay host speaks protocol {} but this server speaks protocol {PROTOCOL_VERSION}; \
                 restart Chrome (or reload the extension) so that it starts the installed a11y-autopilot",
                theirs.map_or("none".to_string(), |n| n.to_string())
            )));
        }
        conn.hello = hello;
        Ok(conn)
    }
}

/// One conversation with the host.
pub struct Conn {
    stream: UnixStream,
    next_id: u64,
    events: VecDeque<RelayEvent>,
    cancel: CancelToken,
    /// The host's answer to `hello`.
    pub hello: Value,
}

impl Conn {
    pub fn from_stream(stream: UnixStream, cancel: CancelToken) -> io::Result<Self> {
        stream.set_read_timeout(Some(FRAME_TIMEOUT))?;
        stream.set_write_timeout(Some(FRAME_TIMEOUT))?;
        Ok(Self {
            stream,
            next_id: 0,
            events: VecDeque::new(),
            cancel,
            hello: Value::Null,
        })
    }

    /// Whether a frame (or the end of the stream) can be read now, waiting up
    /// to `timeout` for it.
    fn readable(&self, timeout: Duration) -> io::Result<bool> {
        let mut fd = libc::pollfd {
            fd: self.stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
        loop {
            // SAFETY: `fd` is one valid pollfd and the count says so.
            let rc = unsafe { libc::poll(&mut fd, 1, ms) };
            if rc >= 0 {
                return Ok(rc > 0);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    /// Reads the frame that is ready. Events are queued; the message is
    /// returned otherwise.
    fn read_ready(&mut self) -> Result<Option<Value>, RelayError> {
        match read_json(&mut self.stream, MAX_SOCKET_FRAME) {
            Ok(Some(message)) => {
                if let Some(event) = parse_event(&message) {
                    self.events.push_back(event);
                    Ok(None)
                } else {
                    Ok(Some(message))
                }
            }
            Ok(None) => Err(RelayError::Disconnected(
                "the relay host closed the connection".into(),
            )),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => Err(RelayError::Protocol(format!(
                "the relay host sent something unreadable: {e}"
            ))),
            Err(e) => Err(RelayError::Disconnected(format!(
                "the relay connection failed: {e}"
            ))),
        }
    }
}

fn parse_event(message: &Value) -> Option<RelayEvent> {
    match message.get("event")?.as_str()? {
        "detached" => Some(RelayEvent::Detached {
            tab: message.get("tab")?.as_i64()?,
            reason: message
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        }),
        _ => None,
    }
}

impl Relay for Conn {
    fn call(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RelayError> {
        if self.cancel.is_cancelled() {
            return Err(RelayError::Cancelled);
        }
        self.next_id += 1;
        let id = self.next_id;
        write_json(
            &mut self.stream,
            &json!({ "id": id, "method": method, "params": params }),
            MAX_SOCKET_FRAME,
        )
        .map_err(|e| match e.kind() {
            io::ErrorKind::InvalidInput => RelayError::Protocol(e.to_string()),
            _ => RelayError::Disconnected(format!("cannot reach the relay host: {e}")),
        })?;
        let deadline = Instant::now() + timeout;
        loop {
            if self.cancel.is_cancelled() {
                return Err(RelayError::Cancelled);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(RelayError::Timeout(format!(
                    "{method} got no answer within {} s",
                    timeout.as_secs_f64().round()
                )));
            }
            let ready = self.readable(left.min(CANCEL_POLL)).map_err(|e| {
                RelayError::Disconnected(format!("the relay connection failed: {e}"))
            })?;
            if !ready {
                continue;
            }
            let Some(message) = self.read_ready()? else {
                continue;
            };
            // An answer to something asked earlier and given up on is not ours.
            if message.get("id") != Some(&json!(id)) {
                continue;
            }
            return match message.get("error") {
                Some(e) => Err(RelayError::Remote(RemoteError::from_json(e))),
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
        }
    }

    fn poll_event(&mut self) -> Option<RelayEvent> {
        // Events are queued as they are read; look at the socket once for news.
        if self.events.is_empty() && self.readable(Duration::ZERO).unwrap_or(false) {
            // A failure here resurfaces on the next call.
            let _ = self.read_ready();
        }
        self.events.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::thread;

    use super::*;

    fn temp_socket(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("a11y-c-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("relay.sock")
    }

    /// A stand-in for the host: serves one connection with `script`.
    fn host(path: &Path, script: impl FnOnce(UnixStream) + Send + 'static) {
        let listener = UnixListener::bind(path).unwrap();
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            script(stream);
        });
    }

    fn hello_ok(stream: &mut UnixStream) {
        let hello = read_json(stream, MAX_SOCKET_FRAME).unwrap().unwrap();
        assert_eq!(hello["method"], "hello");
        write_json(
            stream,
            &json!({"id": hello["id"], "result": {"protocol": PROTOCOL_VERSION, "host": "t", "extension": {"browser": "Chrome/1"}}}),
            MAX_SOCKET_FRAME,
        )
        .unwrap();
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_missing_socket_is_unavailable_and_says_how_to_install() {
        let path = temp_socket("missing");
        let err = Client::new(&path)
            .connect(&CancelToken::new())
            .err()
            .unwrap();
        let RelayError::Unavailable(message) = err else {
            panic!("expected Unavailable, got {err:?}");
        };
        assert!(message.contains("does not exist"), "{message}");
        assert!(message.contains("Load unpacked"), "{message}");
        assert!(message.contains("a11y-autopilot install"), "{message}");
        cleanup(&path);
    }

    #[test]
    fn a_dead_socket_file_is_unavailable() {
        let _children = crate::banner::child_process_guard();
        let path = temp_socket("dead");
        drop(UnixListener::bind(&path).unwrap());
        let err = Client::new(&path)
            .connect(&CancelToken::new())
            .err()
            .unwrap();
        let RelayError::Unavailable(message) = err else {
            panic!("expected Unavailable, got {err:?}");
        };
        assert!(message.contains("nothing listens"), "{message}");
        cleanup(&path);
    }

    #[test]
    fn calls_return_results_and_remote_errors_and_queue_events() {
        let path = temp_socket("calls");
        host(&path, |mut s| {
            hello_ok(&mut s);
            let first = read_json(&mut s, MAX_SOCKET_FRAME).unwrap().unwrap();
            // An event arrives before the answer, and so does an answer to an old request.
            write_json(
                &mut s,
                &json!({"event": "detached", "tab": 4, "reason": "canceled_by_user"}),
                MAX_SOCKET_FRAME,
            )
            .unwrap();
            write_json(
                &mut s,
                &json!({"id": 99, "result": "old"}),
                MAX_SOCKET_FRAME,
            )
            .unwrap();
            write_json(
                &mut s,
                &json!({"id": first["id"], "result": {"n": 1}}),
                MAX_SOCKET_FRAME,
            )
            .unwrap();
            let second = read_json(&mut s, MAX_SOCKET_FRAME).unwrap().unwrap();
            write_json(
                &mut s,
                &json!({"id": second["id"], "error": {"code": "stale_node", "message": "gone"}}),
                MAX_SOCKET_FRAME,
            )
            .unwrap();
        });
        let mut conn = Client::new(&path).connect(&CancelToken::new()).unwrap();
        assert_eq!(conn.hello["extension"]["browser"], "Chrome/1");
        let result = conn
            .call("tabs", json!({}), Duration::from_secs(5))
            .unwrap();
        assert_eq!(result, json!({"n": 1}));
        assert_eq!(
            conn.poll_event(),
            Some(RelayEvent::Detached {
                tab: 4,
                reason: "canceled_by_user".into()
            })
        );
        assert_eq!(conn.poll_event(), None);
        let err = conn
            .call("read", json!({"tab": 4}), Duration::from_secs(5))
            .unwrap_err();
        assert_eq!(
            err,
            RelayError::Remote(RemoteError::new("stale_node", "gone"))
        );
        cleanup(&path);
    }

    #[test]
    fn an_event_that_arrives_while_idle_is_found_by_polling() {
        let path = temp_socket("idle");
        host(&path, |mut s| {
            hello_ok(&mut s);
            write_json(
                &mut s,
                &json!({"event": "detached", "tab": 8, "reason": "target_closed"}),
                MAX_SOCKET_FRAME,
            )
            .unwrap();
            thread::sleep(Duration::from_millis(300));
        });
        let mut conn = Client::new(&path).connect(&CancelToken::new()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let event = loop {
            if let Some(e) = conn.poll_event() {
                break e;
            }
            assert!(Instant::now() < deadline, "no event arrived");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            event,
            RelayEvent::Detached {
                tab: 8,
                reason: "target_closed".into()
            }
        );
        cleanup(&path);
    }

    #[test]
    fn cancelling_ends_a_call_that_waits_for_an_answer() {
        let path = temp_socket("cancel");
        host(&path, |mut s| {
            hello_ok(&mut s);
            let _request = read_json(&mut s, MAX_SOCKET_FRAME).unwrap();
            thread::sleep(Duration::from_secs(2));
        });
        let cancel = CancelToken::new();
        let mut conn = Client::new(&path).connect(&cancel).unwrap();
        let trigger = cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            trigger.cancel();
        });
        let started = Instant::now();
        let err = conn
            .call("snapshot", json!({"tab": 1}), Duration::from_secs(30))
            .unwrap_err();
        assert_eq!(err, RelayError::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(1));
        cleanup(&path);
    }

    #[test]
    fn a_host_that_stays_silent_times_the_call_out() {
        let path = temp_socket("silent");
        host(&path, |mut s| {
            hello_ok(&mut s);
            let _request = read_json(&mut s, MAX_SOCKET_FRAME).unwrap();
            thread::sleep(Duration::from_secs(2));
        });
        let mut conn = Client::new(&path).connect(&CancelToken::new()).unwrap();
        let err = conn
            .call("snapshot", json!({"tab": 1}), Duration::from_millis(150))
            .unwrap_err();
        assert!(matches!(err, RelayError::Timeout(_)), "{err:?}");
        cleanup(&path);
    }

    #[test]
    fn a_host_that_hangs_up_is_a_disconnect() {
        let path = temp_socket("hangup");
        host(&path, |mut s| {
            hello_ok(&mut s);
            let _request = read_json(&mut s, MAX_SOCKET_FRAME).unwrap();
        });
        let mut conn = Client::new(&path).connect(&CancelToken::new()).unwrap();
        let err = conn
            .call("tabs", json!({}), Duration::from_secs(5))
            .unwrap_err();
        assert!(matches!(err, RelayError::Disconnected(_)), "{err:?}");
        cleanup(&path);
    }

    #[test]
    fn a_host_with_another_protocol_is_unavailable() {
        let path = temp_socket("proto");
        host(&path, |mut s| {
            let hello = read_json(&mut s, MAX_SOCKET_FRAME).unwrap().unwrap();
            write_json(
                &mut s,
                &json!({"id": hello["id"], "result": {"protocol": PROTOCOL_VERSION + 1}}),
                MAX_SOCKET_FRAME,
            )
            .unwrap();
        });
        let err = Client::new(&path)
            .connect(&CancelToken::new())
            .err()
            .unwrap();
        let RelayError::Unavailable(message) = err else {
            panic!("expected Unavailable, got {err:?}");
        };
        assert!(message.contains("protocol"), "{message}");
        cleanup(&path);
    }

    #[test]
    fn a_host_without_an_extension_is_unavailable() {
        let path = temp_socket("noext");
        host(&path, |mut s| {
            let hello = read_json(&mut s, MAX_SOCKET_FRAME).unwrap().unwrap();
            write_json(
                &mut s,
                &json!({"id": hello["id"], "error": {"code": code::EXTENSION_DISCONNECTED, "message": "not connected"}}),
                MAX_SOCKET_FRAME,
            )
            .unwrap();
        });
        let err = Client::new(&path)
            .connect(&CancelToken::new())
            .err()
            .unwrap();
        let RelayError::Unavailable(message) = err else {
            panic!("expected Unavailable, got {err:?}");
        };
        assert!(message.contains("extension is not connected"), "{message}");
        cleanup(&path);
    }

    #[test]
    fn a_cancelled_token_stops_a_call_before_it_sends_anything() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let cancel = CancelToken::new();
        cancel.cancel();
        let mut conn = Conn::from_stream(a, cancel).unwrap();
        assert_eq!(
            conn.call("tabs", json!({}), Duration::from_secs(1)),
            Err(RelayError::Cancelled)
        );
        b.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        assert!(
            read_json(&mut b, MAX_SOCKET_FRAME).is_err(),
            "nothing was sent"
        );
    }
}
