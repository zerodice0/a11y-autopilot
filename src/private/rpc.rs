//! One controller thread owns the private desktop and its parent-death signal.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::process::arm_parent_death;
use super::{cancelled, failure, GUARDIAN};
use crate::cancel::CancelToken;

const IDLE: Duration = Duration::from_secs(60);
const TICK: Duration = Duration::from_secs(1);
const CANCEL_TICK: Duration = Duration::from_millis(20);
const STARTUP: Duration = Duration::from_secs(30);
const WINDOW_BUDGET: Duration = Duration::from_millis(250);
const IDLE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_IDLE_TIMEOUTS: u8 = 3;

struct Request {
    generation: Option<u64>,
    name: String,
    arguments: Value,
    cancel: CancelToken,
    deadline: Option<Instant>,
    reply: mpsc::Sender<Value>,
}

#[derive(Default)]
struct State {
    generation: AtomicU64,
    closing: AtomicBool,
}

#[derive(Default)]
pub(crate) struct Desktop {
    state: Arc<State>,
    actor: Mutex<Option<(mpsc::Sender<Request>, JoinHandle<()>)>>,
}

impl Desktop {
    pub fn generation(&self) -> Option<u64> {
        let generation = self.state.generation.load(Ordering::Acquire);
        (generation != 0).then_some(generation)
    }

    pub fn open(&self, arguments: Value, cancel: &CancelToken) -> Value {
        self.request(None, "desktop_open", arguments, cancel)
    }

    pub fn call(
        &self,
        generation: u64,
        name: &str,
        arguments: Value,
        cancel: &CancelToken,
    ) -> Value {
        self.request(Some(generation), name, arguments, cancel)
    }

    fn request(
        &self,
        generation: Option<u64>,
        name: &str,
        arguments: Value,
        cancel: &CancelToken,
    ) -> Value {
        let deadline = (name == "desktop_windows").then(|| Instant::now() + WINDOW_BUDGET);
        let mut actor = self.actor.lock().unwrap();
        if cancel.is_cancelled() {
            return cancelled();
        }
        if actor.is_none() && generation.is_none() {
            let (tx, rx) = mpsc::channel();
            let state = Arc::clone(&self.state);
            match thread::Builder::new()
                .name("private-desktop".into())
                .spawn(move || worker(state, rx))
            {
                Ok(handle) => *actor = Some((tx, handle)),
                Err(e) => {
                    return failure(
                        "private_session_unavailable",
                        format!("cannot start the private desktop controller: {e}"),
                    );
                }
            }
        }
        let Some((tx, _)) = actor.as_ref() else {
            return expired();
        };
        let (reply, rx) = mpsc::channel();
        let sent = tx.send(Request {
            generation,
            name: name.to_owned(),
            arguments,
            cancel: cancel.clone(),
            deadline,
            reply,
        });
        drop(actor);
        if sent.is_err() {
            return lost();
        }
        loop {
            if cancel.is_cancelled() {
                return cancelled();
            }
            let remaining = deadline.map_or(CANCEL_TICK, |end| {
                end.saturating_duration_since(Instant::now())
            });
            if remaining.is_zero() {
                return busy();
            }
            match rx.recv_timeout(remaining.min(CANCEL_TICK)) {
                Ok(value) => return value,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return lost(),
            }
        }
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.state.closing.store(true, Ordering::Release);
        if let Some((sender, thread)) = self.actor.get_mut().unwrap().take() {
            drop(sender);
            let _ = thread.join();
        }
    }
}

fn expired() -> Value {
    failure(
        "private_session_gone",
        "this private desktop has closed; open the app again and use its new ids",
    )
}

fn lost() -> Value {
    failure(
        "private_session_gone",
        "the private desktop stopped answering; open the app again before sending further input",
    )
}

fn busy() -> Value {
    failure(
        "private_session_busy",
        "window list is busy; private windows are not included in this scan",
    )
}

fn worker(state: Arc<State>, rx: mpsc::Receiver<Request>) {
    let mut current = None::<Rpc>;
    let mut latest = 0;
    let mut empty_since = None;
    let mut idle_timeouts = 0;
    let mut next_scan = Instant::now();
    while !state.closing.load(Ordering::Acquire) {
        match rx.recv_timeout(if current.is_some() {
            next_scan.saturating_duration_since(Instant::now())
        } else {
            TICK
        }) {
            Ok(Request {
                generation,
                name,
                arguments,
                cancel,
                deadline,
                reply,
            }) => {
                if cancel.is_cancelled() {
                    let _ = reply.send(cancelled());
                    continue;
                }
                if deadline.is_some_and(|end| Instant::now() >= end) {
                    let _ = reply.send(busy());
                    continue;
                }
                if let Some(generation) = generation {
                    if current.is_none() || latest != generation {
                        let _ = reply.send(expired());
                        continue;
                    }
                } else if current.is_none() {
                    match Rpc::start(latest + 1, &state, &cancel) {
                        Ok(rpc) => {
                            latest += 1;
                            current = Some(rpc);
                            state.generation.store(latest, Ordering::Release);
                            empty_since = None;
                            idle_timeouts = 0;
                            next_scan = Instant::now() + TICK;
                        }
                        Err(e) => {
                            let result = if cancel.is_cancelled() {
                                cancelled()
                            } else {
                                failure("private_session_unavailable", e)
                            };
                            let _ = reply.send(result);
                            continue;
                        }
                    }
                }
                match current
                    .as_mut()
                    .unwrap()
                    .call(&state, &cancel, &name, arguments, deadline)
                {
                    Ok(Some(result)) => {
                        if generation.is_none()
                            && result
                                .pointer("/structuredContent/windows")
                                .and_then(Value::as_array)
                                .is_some_and(|w| !w.is_empty())
                        {
                            empty_since = None;
                        }
                        let _ = reply.send(result);
                    }
                    Ok(None) => {
                        let _ = reply.send(cancelled());
                    }
                    Err(RpcError::Deadline) => {
                        let _ = reply.send(busy());
                    }
                    Err(RpcError::Closed(_)) => {
                        state.generation.store(0, Ordering::Release);
                        current = None;
                        let _ = reply.send(lost());
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if Instant::now() < next_scan || state.closing.load(Ordering::Acquire) {
            continue;
        }
        if let Some(rpc) = &mut current {
            let scan = rpc.call(
                &state,
                &CancelToken::new(),
                "desktop_windows",
                json!({}),
                Some(Instant::now() + IDLE_PROBE_TIMEOUT),
            );
            let now = Instant::now();
            next_scan = now + TICK;
            let stop = match scan {
                Ok(Some(result)) => {
                    idle_timeouts = 0;
                    match result
                        .pointer("/structuredContent/windows")
                        .and_then(Value::as_array)
                    {
                        Some(windows) if windows.is_empty() => {
                            now.duration_since(*empty_since.get_or_insert(now)) >= IDLE
                        }
                        _ => {
                            empty_since = None;
                            false
                        }
                    }
                }
                Err(RpcError::Deadline) => {
                    empty_since = None;
                    idle_timeouts += 1;
                    // A busy app can block a scan; never treat a missed reply
                    // as proof that the last window closed.
                    idle_timeouts >= MAX_IDLE_TIMEOUTS
                }
                Ok(None) | Err(RpcError::Closed(_)) => true,
            };
            if stop {
                state.generation.store(0, Ordering::Release);
                current = None;
            }
        }
    }
}

enum RpcError {
    Deadline,
    Closed(String),
}

struct Rpc {
    child: Child,
    input: ChildStdin,
    responses: mpsc::Receiver<Value>,
    request_id: u64,
}

impl Rpc {
    fn start(generation: u64, state: &State, cancel: &CancelToken) -> Result<Self, String> {
        let exe =
            std::env::current_exe().map_err(|e| format!("cannot find the MCP executable: {e}"))?;
        let mut command = Command::new(exe);
        command
            .arg(GUARDIAN)
            .arg(generation.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .process_group(0);
        arm_parent_death(&mut command);
        let mut child = command
            .spawn()
            .map_err(|e| format!("cannot start the private desktop guardian: {e}"))?;
        let stdout = child.stdout.take().unwrap();
        let input = child.stdin.take().unwrap();
        let (tx, responses) = mpsc::channel();
        let mut rpc = Self {
            child,
            input,
            responses,
            request_id: 0,
        };
        thread::Builder::new()
            .name("private-mcp-reader".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = Vec::new();
                while let Ok(n) = reader.read_until(b'\n', &mut line) {
                    if n == 0 {
                        break;
                    }
                    let Ok(message) = serde_json::from_slice(&line) else {
                        break;
                    };
                    if tx.send(message).is_err() {
                        break;
                    }
                    line.clear();
                }
            })
            .map_err(|e| format!("cannot start the private MCP reader: {e}"))?;
        rpc.send(&json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}))?;
        if rpc
            .receive(state, cancel, 0, Some(Instant::now() + STARTUP))
            .map_err(|e| match e {
                RpcError::Deadline => {
                    "the private desktop did not start before its deadline".to_owned()
                }
                RpcError::Closed(message) => message,
            })?
            .is_none()
        {
            return Err("private desktop startup was cancelled".into());
        }
        rpc.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
        Ok(rpc)
    }

    fn send(&mut self, request: &Value) -> Result<(), String> {
        serde_json::to_writer(&mut self.input, request)
            .map_err(|e| format!("cannot send to private MCP server: {e}"))?;
        self.input
            .write_all(b"\n")
            .map_err(|e| format!("cannot send to private MCP server: {e}"))
    }

    fn receive(
        &mut self,
        state: &State,
        cancel: &CancelToken,
        id: u64,
        deadline: Option<Instant>,
    ) -> Result<Option<Value>, RpcError> {
        loop {
            if cancel.is_cancelled() || state.closing.load(Ordering::Acquire) {
                self.cancel(id);
                return Ok(None);
            }
            let remaining = deadline.map_or(CANCEL_TICK, |end| {
                end.saturating_duration_since(Instant::now())
            });
            if remaining.is_zero() {
                self.cancel(id);
                return Err(RpcError::Deadline);
            }
            match self.responses.recv_timeout(remaining.min(CANCEL_TICK)) {
                Ok(mut response) if response["id"].as_u64() == Some(id) => {
                    if let Some(result) = response.get_mut("result") {
                        return Ok(Some(result.take()));
                    }
                    return Err(RpcError::Closed(
                        response["error"]["message"]
                            .as_str()
                            .unwrap_or("invalid private MCP response")
                            .to_owned(),
                    ));
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(RpcError::Closed(
                        "the private MCP server closed its output".into(),
                    ))
                }
            }
        }
    }

    fn cancel(&mut self, id: u64) {
        let _ = self.send(
            &json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}}),
        );
    }

    fn call(
        &mut self,
        state: &State,
        cancel: &CancelToken,
        name: &str,
        arguments: Value,
        deadline: Option<Instant>,
    ) -> Result<Option<Value>, RpcError> {
        self.request_id += 1;
        let id = self.request_id;
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}}))
            .map_err(RpcError::Closed)?;
        self.receive(state, cancel, id, deadline)
    }
}

impl Drop for Rpc {
    fn drop(&mut self) {
        // The guardian reaps even D-Bus-activated services and apps that
        // launched outside the compositor's process group.
        unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
        let _ = self.child.wait();
    }
}
