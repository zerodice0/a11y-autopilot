//! The relay core inside the native messaging host.
//!
//! Chrome starts the host, and the host is connected to exactly one extension.
//! MCP servers (one per agent harness) connect to the host as clients over the
//! relay socket. The hub relays their requests to the extension and the
//! extension's answers back, and keeps two runs from working on one tab at the
//! same time: a client takes a tab's lease (`lock`) before it sends anything
//! that names the tab, and gives it back by disconnecting.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::frame::{read_json, write_frame, write_json, MAX_NATIVE_FRAME, MAX_SOCKET_FRAME};
use super::protocol::{code, reply, RemoteError, PROTOCOL_VERSION};

/// Methods a client may have the extension run.
const FORWARDED_METHODS: &[&str] = &[
    "tabs", "open", "navigate", "close", "attach", "release", "snapshot", "read", "query", "act", "screenshot", "screenshotPart",
];

/// How long `hello` waits for an extension that has not reported in yet.
const HELLO_WAIT: Duration = Duration::from_secs(2);
/// How long a client waits for a tab's lease when it does not say.
const DEFAULT_LOCK_WAIT: Duration = Duration::from_secs(10);
const MAX_LOCK_WAIT: Duration = Duration::from_secs(120);
/// How long a write to a client may block before the client is given up on.
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// The write end of one client connection.
struct ClientSink {
    id: u64,
    out: Mutex<UnixStream>,
}

impl ClientSink {
    fn send(&self, message: &Value) {
        let mut out = self.out.lock().unwrap();
        if write_json(&mut *out, message, MAX_SOCKET_FRAME).is_err() {
            // A client that cannot take its answers is gone or stuck; its
            // reader thread ends when the stream is shut down.
            let _ = out.shutdown(Shutdown::Both);
        }
    }
}

struct Pending {
    sink: Arc<ClientSink>,
    /// The id the client used; the extension sees the hub's own.
    id: Value,
}

struct Lease {
    client: u64,
    since: Instant,
}

#[derive(Default)]
struct State {
    extension_alive: bool,
    /// What the extension said about itself when it connected.
    hello: Option<Value>,
    next_request: u64,
    pending: HashMap<u64, Pending>,
    next_client: u64,
    clients: HashMap<u64, Arc<ClientSink>>,
    leases: HashMap<i64, Lease>,
}

pub struct Hub {
    state: Mutex<State>,
    changed: Condvar,
    /// Messages for the extension; a writer thread frames them onto the pipe.
    to_extension: mpsc::Sender<Vec<u8>>,
}

impl Hub {
    /// A hub whose extension reads from `extension_out`.
    pub fn new(extension_out: impl Write + Send + 'static) -> Arc<Hub> {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let hub = Arc::new(Hub {
            state: Mutex::new(State {
                extension_alive: true,
                ..State::default()
            }),
            changed: Condvar::new(),
            to_extension: tx,
        });
        let weak = Arc::downgrade(&hub);
        thread::Builder::new()
            .name("relay-extension-writer".into())
            .spawn(move || {
                let mut out = extension_out;
                for payload in rx {
                    if let Err(e) = write_frame(&mut out, &payload, MAX_NATIVE_FRAME) {
                        eprintln!("a11y-autopilot: cannot write to the browser: {e}");
                        if let Some(hub) = weak.upgrade() {
                            hub.extension_closed();
                        }
                        break;
                    }
                }
            })
            .expect("start the extension writer thread");
        hub
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Queues a message for the extension.
    fn send_to_extension(&self, message: &Value) -> Result<(), RemoteError> {
        let bytes = message.to_string().into_bytes();
        if bytes.len() > MAX_NATIVE_FRAME {
            return Err(RemoteError::new(
                code::REQUEST_TOO_LARGE,
                format!(
                    "the request is {} bytes; Chrome accepts at most {MAX_NATIVE_FRAME} bytes from a native host",
                    bytes.len()
                ),
            ));
        }
        self.to_extension.send(bytes).map_err(|_| disconnected())
    }

    /// Handles one message from the extension.
    pub fn on_extension_message(&self, message: Value) {
        if let Some(event) = message.get("event").and_then(Value::as_str) {
            match event {
                "hello" => {
                    self.state().hello = Some(message);
                    self.changed.notify_all();
                }
                "detached" => self.forward_detach(&message),
                _ => {}
            }
            return;
        }
        let Some(hub_id) = message.get("id").and_then(Value::as_u64) else {
            return;
        };
        // Answers to requests nobody waits for (leases released on disconnect) land here too.
        let Some(pending) = self.state().pending.remove(&hub_id) else {
            return;
        };
        let result = match message.get("error") {
            Some(e) => Err(RemoteError::from_json(e)),
            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        };
        pending.sink.send(&reply(&pending.id, result));
    }

    /// Tells the client holding the tab that Chrome detached the debugger.
    fn forward_detach(&self, event: &Value) {
        let Some(tab) = event.get("tab").and_then(Value::as_i64) else {
            return;
        };
        let holder = {
            let st = self.state();
            st.leases
                .get(&tab)
                .and_then(|lease| st.clients.get(&lease.client))
                .map(Arc::clone)
        };
        if let Some(sink) = holder {
            sink.send(event);
        }
    }

    /// The extension's pipe ended: everything waiting for it fails.
    pub fn extension_closed(&self) {
        let pending: Vec<Pending> = {
            let mut st = self.state();
            st.extension_alive = false;
            st.pending.drain().map(|(_, p)| p).collect()
        };
        self.changed.notify_all();
        for p in pending {
            p.sink.send(&reply(&p.id, Err(disconnected())));
        }
    }

    fn wait_for_hello(&self, timeout: Duration) -> Result<Value, RemoteError> {
        let deadline = Instant::now() + timeout;
        let mut st = self.state();
        loop {
            // An extension that said hello and left is not there.
            if !st.extension_alive {
                return Err(disconnected());
            }
            if let Some(hello) = &st.hello {
                return Ok(hello.clone());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(RemoteError::new(
                    code::EXTENSION_NOT_READY,
                    "the host is running but the extension has not reported in",
                ));
            }
            st = self.changed.wait_timeout(st, deadline - now).unwrap().0;
        }
    }

    fn hello(&self) -> Result<Value, RemoteError> {
        let mut extension = self.wait_for_hello(HELLO_WAIT)?;
        if let Some(o) = extension.as_object_mut() {
            o.remove("event");
        }
        let theirs = extension.get("protocol").and_then(Value::as_u64);
        if theirs != Some(u64::from(PROTOCOL_VERSION)) {
            return Err(RemoteError::new(
                code::EXTENSION_OUTDATED,
                format!(
                    "the extension speaks protocol {} but this host speaks protocol {PROTOCOL_VERSION}; \
                     reload the extension at chrome://extensions so that it matches the installed a11y-autopilot",
                    theirs.map_or("none".to_string(), |n| n.to_string())
                ),
            ));
        }
        Ok(json!({
            "protocol": PROTOCOL_VERSION,
            "host": env!("CARGO_PKG_VERSION"),
            "extension": extension,
        }))
    }

    /// Gives `sink` the lease of a tab, waiting for the current holder to let go.
    fn lock(&self, sink: &ClientSink, params: &Value) -> Result<Value, RemoteError> {
        let tab = tab_param(params)?.ok_or_else(|| bad_request("tab: required integer"))?;
        let wait = match params.get("timeoutMs") {
            None | Some(Value::Null) => DEFAULT_LOCK_WAIT,
            Some(v) => v
                .as_u64()
                .map(Duration::from_millis)
                .ok_or_else(|| bad_request("timeoutMs: expected a non-negative integer"))?
                .min(MAX_LOCK_WAIT),
        };
        let deadline = Instant::now() + wait;
        let mut st = self.state();
        loop {
            if !st.extension_alive {
                return Err(disconnected());
            }
            match st.leases.get(&tab) {
                None => {
                    st.leases.insert(
                        tab,
                        Lease {
                            client: sink.id,
                            since: Instant::now(),
                        },
                    );
                    return Ok(json!({}));
                }
                Some(lease) if lease.client == sink.id => return Ok(json!({})),
                Some(lease) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(RemoteError::new(
                            code::TAB_BUSY,
                            format!(
                                "tab {tab} is in use by another run (for {:.1} s); try again when it is done",
                                lease.since.elapsed().as_secs_f64()
                            ),
                        ));
                    }
                    st = self.changed.wait_timeout(st, deadline - now).unwrap().0;
                }
            }
        }
    }

    /// Asks the extension to let go of a tab (detach the debugger). Nobody waits
    /// for the answer.
    fn release_in_extension(&self, tab: i64) {
        let id = {
            let mut st = self.state();
            st.next_request += 1;
            st.next_request
        };
        let _ = self
            .send_to_extension(&json!({ "id": id, "method": "release", "params": { "tab": tab } }));
    }

    fn forward(&self, sink: &Arc<ClientSink>, id: Value, method: &str, params: Value) {
        let fail = |e: RemoteError| sink.send(&reply(&id, Err(e)));
        if !FORWARDED_METHODS.contains(&method) {
            return fail(bad_request(format!("unknown method '{method}'")));
        }
        let tab = match tab_param(&params) {
            Ok(tab) => tab,
            Err(e) => return fail(e),
        };
        let request = {
            let mut st = self.state();
            if !st.extension_alive {
                drop(st);
                return fail(disconnected());
            }
            if let Some(tab) = tab {
                if st.leases.get(&tab).map(|l| l.client) != Some(sink.id) {
                    drop(st);
                    return fail(RemoteError::new(
                        code::LOCK_REQUIRED,
                        format!("tab {tab} is not locked by this client; send lock first"),
                    ));
                }
            }
            st.next_request += 1;
            let hub_id = st.next_request;
            st.pending.insert(
                hub_id,
                Pending {
                    sink: Arc::clone(sink),
                    id: id.clone(),
                },
            );
            (
                hub_id,
                json!({ "id": hub_id, "method": method, "params": params }),
            )
        };
        if let Err(e) = self.send_to_extension(&request.1) {
            self.state().pending.remove(&request.0);
            fail(e);
        }
    }

    fn dispatch(&self, sink: &Arc<ClientSink>, message: Value) {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            sink.send(&reply(&id, Err(bad_request("method: required string"))));
            return;
        };
        let params = message
            .get("params")
            .cloned()
            .filter(|p| !p.is_null())
            .unwrap_or_else(|| json!({}));
        let result = match method {
            "hello" => self.hello(),
            "lock" => self.lock(sink, &params),
            _ => {
                self.forward(sink, id, method, params);
                return;
            }
        };
        sink.send(&reply(&id, result));
    }

    /// Serves one client until it disconnects, then gives back its leases.
    pub fn serve_client(&self, stream: UnixStream) {
        let Ok(writer) = stream.try_clone() else {
            return;
        };
        let _ = writer.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
        let sink = {
            let mut st = self.state();
            st.next_client += 1;
            let sink = Arc::new(ClientSink {
                id: st.next_client,
                out: Mutex::new(writer),
            });
            st.clients.insert(sink.id, Arc::clone(&sink));
            sink
        };
        let mut reader = stream;
        while let Ok(Some(message)) = read_json(&mut reader, MAX_SOCKET_FRAME) {
            self.dispatch(&sink, message);
        }
        self.drop_client(&sink);
    }

    fn drop_client(&self, sink: &ClientSink) {
        let tabs: Vec<i64> = {
            let mut st = self.state();
            st.clients.remove(&sink.id);
            st.pending.retain(|_, p| p.sink.id != sink.id);
            let tabs: Vec<i64> = st
                .leases
                .iter()
                .filter(|(_, l)| l.client == sink.id)
                .map(|(t, _)| *t)
                .collect();
            for tab in &tabs {
                st.leases.remove(tab);
            }
            tabs
        };
        self.changed.notify_all();
        for tab in tabs {
            self.release_in_extension(tab);
        }
    }

    /// Reads messages from the extension until its pipe ends, then closes the hub.
    pub fn pump_extension(&self, mut input: impl Read) {
        loop {
            match read_json(&mut input, MAX_NATIVE_FRAME) {
                Ok(Some(message)) => self.on_extension_message(message),
                Ok(None) => break,
                Err(e) => {
                    eprintln!("a11y-autopilot: the browser sent something unreadable: {e}");
                    break;
                }
            }
        }
        self.extension_closed();
    }
}

fn disconnected() -> RemoteError {
    RemoteError::new(
        code::EXTENSION_DISCONNECTED,
        "the browser extension is not connected",
    )
}

fn bad_request(message: impl Into<String>) -> RemoteError {
    RemoteError::new(code::BAD_REQUEST, message)
}

/// The `tab` parameter: absent, or an integer.
fn tab_param(params: &Value) -> Result<Option<i64>, RemoteError> {
    match params.get("tab") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| bad_request("tab: expected an integer")),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::Receiver;

    use super::*;

    /// A hub whose extension is the test: requests it receives come out of `requests`.
    struct Rig {
        hub: Arc<Hub>,
        requests: Receiver<Value>,
    }

    fn rig() -> Rig {
        let (hub_end, mut test_end) = UnixStream::pair().unwrap();
        let hub = Hub::new(hub_end);
        let (tx, requests) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(Some(message)) = read_json(&mut test_end, MAX_NATIVE_FRAME) {
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        hub.on_extension_message(
            json!({"event": "hello", "protocol": PROTOCOL_VERSION, "version": "0.0.1", "browser": "Chrome/1"}),
        );
        Rig { hub, requests }
    }

    impl Rig {
        fn client(&self) -> UnixStream {
            let (client_end, hub_end) = UnixStream::pair().unwrap();
            client_end
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let hub = Arc::clone(&self.hub);
            thread::spawn(move || hub.serve_client(hub_end));
            client_end
        }

        /// The next request the extension received.
        fn next_request(&self) -> Value {
            self.requests
                .recv_timeout(Duration::from_secs(5))
                .expect("a request for the extension")
        }

        fn answer(&self, request: &Value, result: Value) {
            self.hub
                .on_extension_message(json!({"id": request["id"], "result": result}));
        }
    }

    fn send(stream: &mut UnixStream, id: u64, method: &str, params: Value) {
        write_json(
            stream,
            &json!({"id": id, "method": method, "params": params}),
            MAX_SOCKET_FRAME,
        )
        .unwrap();
    }

    fn receive(stream: &mut UnixStream) -> Value {
        read_json(stream, MAX_SOCKET_FRAME)
            .expect("a readable frame")
            .expect("a frame")
    }

    fn call(stream: &mut UnixStream, id: u64, method: &str, params: Value) -> Value {
        send(stream, id, method, params);
        receive(stream)
    }

    #[test]
    fn requests_of_two_clients_are_relayed_and_answers_find_their_way_back() {
        let rig = rig();
        let mut a = rig.client();
        let mut b = rig.client();
        send(&mut a, 7, "tabs", json!({}));
        let first = rig.next_request();
        send(&mut b, 7, "tabs", json!({}));
        let second = rig.next_request();
        assert_ne!(
            first["id"], second["id"],
            "the extension sees the hub's own ids"
        );

        // Answered in the opposite order; each client gets the answer to its own request.
        rig.answer(&second, json!({"for": "b"}));
        rig.answer(&first, json!({"for": "a"}));
        assert_eq!(receive(&mut a), json!({"id": 7, "result": {"for": "a"}}));
        assert_eq!(receive(&mut b), json!({"id": 7, "result": {"for": "b"}}));
    }

    #[test]
    fn errors_from_the_extension_keep_their_code_and_detail() {
        let rig = rig();
        let mut a = rig.client();
        send(&mut a, 1, "tabs", json!({}));
        let request = rig.next_request();
        rig.hub.on_extension_message(json!({
            "id": request["id"],
            "error": {"code": "stale_node", "message": "gone", "detail": {"tab": 5}}
        }));
        let answer = receive(&mut a);
        assert_eq!(answer["id"], 1);
        assert_eq!(answer["error"]["code"], "stale_node");
        assert_eq!(answer["error"]["detail"], json!({"tab": 5}));
    }

    #[test]
    fn a_tab_method_needs_the_lease_of_the_client_that_sends_it() {
        let rig = rig();
        let mut a = rig.client();
        let mut b = rig.client();

        let denied = call(&mut a, 1, "attach", json!({"tab": 5}));
        assert_eq!(denied["error"]["code"], code::LOCK_REQUIRED);

        assert_eq!(
            call(&mut a, 2, "lock", json!({"tab": 5}))["result"],
            json!({})
        );
        assert_eq!(
            call(&mut a, 3, "lock", json!({"tab": 5}))["result"],
            json!({}),
            "locking a tab one holds already is fine"
        );
        let busy = call(&mut b, 1, "lock", json!({"tab": 5, "timeoutMs": 80}));
        assert_eq!(busy["error"]["code"], code::TAB_BUSY, "{busy}");
        assert_eq!(
            call(&mut b, 2, "act", json!({"tab": 5, "op": "click"}))["error"]["code"],
            code::LOCK_REQUIRED,
            "the lease belongs to the other client"
        );
        // A tab that nobody holds can be locked by someone else at the same time.
        assert_eq!(
            call(&mut b, 3, "lock", json!({"tab": 6}))["result"],
            json!({})
        );

        // The holder's own requests go through.
        send(&mut a, 4, "act", json!({"tab": 5, "op": "click"}));
        let request = rig.next_request();
        assert_eq!(request["method"], "act");
        rig.answer(&request, json!({"clicked": true}));
        assert_eq!(receive(&mut a)["result"], json!({"clicked": true}));
    }

    #[test]
    fn a_lease_goes_back_when_its_client_disconnects() {
        let rig = rig();
        let mut a = rig.client();
        let mut b = rig.client();
        assert_eq!(
            call(&mut a, 1, "lock", json!({"tab": 9}))["result"],
            json!({})
        );
        send(&mut b, 1, "lock", json!({"tab": 9, "timeoutMs": 5000}));
        thread::sleep(Duration::from_millis(50));
        drop(a);
        assert_eq!(receive(&mut b)["result"], json!({}));
        let release = rig.next_request();
        assert_eq!(release["method"], "release");
        assert_eq!(
            release["params"],
            json!({"tab": 9}),
            "the debugger is let go"
        );
    }

    #[test]
    fn pending_requests_fail_when_the_extension_goes_away_and_later_ones_fail_at_once() {
        let rig = rig();
        let mut a = rig.client();
        send(&mut a, 1, "tabs", json!({}));
        let _unanswered = rig.next_request();
        rig.hub.extension_closed();
        assert_eq!(
            receive(&mut a)["error"]["code"],
            code::EXTENSION_DISCONNECTED
        );
        assert_eq!(
            call(&mut a, 2, "tabs", json!({}))["error"]["code"],
            code::EXTENSION_DISCONNECTED
        );
        assert_eq!(
            call(&mut a, 3, "lock", json!({"tab": 1}))["error"]["code"],
            code::EXTENSION_DISCONNECTED
        );
        assert_eq!(
            call(&mut a, 4, "hello", json!({}))["error"]["code"],
            code::EXTENSION_DISCONNECTED
        );
    }

    #[test]
    fn a_detach_event_reaches_the_client_that_holds_the_tab_even_when_it_is_idle() {
        let rig = rig();
        let mut holder = rig.client();
        let mut other = rig.client();
        call(&mut holder, 1, "lock", json!({"tab": 3}));
        rig.hub.on_extension_message(
            json!({"event": "detached", "tab": 3, "reason": "canceled_by_user"}),
        );
        let event = receive(&mut holder);
        assert_eq!(event["event"], "detached");
        assert_eq!(event["reason"], "canceled_by_user");
        // Nobody else hears about it.
        other
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        assert!(read_json(&mut other, MAX_SOCKET_FRAME).is_err());
    }

    #[test]
    fn hello_reports_both_sides_and_waits_for_a_late_extension() {
        let (hub_end, _test_end) = UnixStream::pair().unwrap();
        let hub = Hub::new(hub_end);
        let (client_end, hub_side) = UnixStream::pair().unwrap();
        let served = Arc::clone(&hub);
        thread::spawn(move || served.serve_client(hub_side));
        let mut client = client_end;
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        send(
            &mut client,
            1,
            "hello",
            json!({"protocol": PROTOCOL_VERSION}),
        );
        thread::sleep(Duration::from_millis(100));
        hub.on_extension_message(
            json!({"event": "hello", "protocol": PROTOCOL_VERSION, "version": "0.1.0", "browser": "Chrome/159"}),
        );
        let answer = receive(&mut client);
        assert_eq!(answer["result"]["protocol"], PROTOCOL_VERSION);
        assert_eq!(answer["result"]["extension"]["browser"], "Chrome/159");
        assert!(answer["result"]["extension"].get("event").is_none());
    }

    #[test]
    fn an_extension_with_another_protocol_is_reported_as_outdated() {
        let (hub_end, _test_end) = UnixStream::pair().unwrap();
        let hub = Hub::new(hub_end);
        hub.on_extension_message(json!({"event": "hello", "protocol": PROTOCOL_VERSION + 1}));
        let e = hub.hello().unwrap_err();
        assert_eq!(e.code, code::EXTENSION_OUTDATED);
        assert!(e.message.contains("reload the extension"), "{}", e.message);
    }

    #[test]
    fn a_silent_extension_is_reported_after_the_wait() {
        let (hub_end, _test_end) = UnixStream::pair().unwrap();
        let hub = Hub::new(hub_end);
        let e = hub.wait_for_hello(Duration::from_millis(50)).unwrap_err();
        assert_eq!(e.code, code::EXTENSION_NOT_READY);
    }

    #[test]
    fn a_request_too_large_for_chrome_is_refused_and_leaves_no_trace() {
        let rig = rig();
        let mut a = rig.client();
        call(&mut a, 1, "lock", json!({"tab": 1}));
        let huge = "x".repeat(MAX_NATIVE_FRAME);
        let answer = call(
            &mut a,
            2,
            "act",
            json!({"tab": 1, "op": "fill", "value": huge}),
        );
        assert_eq!(answer["error"]["code"], code::REQUEST_TOO_LARGE);
        assert!(rig.hub.state().pending.is_empty());
    }

    #[test]
    fn only_the_methods_of_the_protocol_are_forwarded() {
        let rig = rig();
        let mut a = rig.client();
        let answer = call(&mut a, 1, "Runtime.evaluate", json!({"expression": "1"}));
        assert_eq!(answer["error"]["code"], code::BAD_REQUEST);
        let answer = call(&mut a, 2, "tabs", json!({"tab": "x"}));
        assert_eq!(answer["error"]["code"], code::BAD_REQUEST);
        assert!(
            rig.requests.try_recv().is_err(),
            "nothing reached the extension"
        );
    }
}
