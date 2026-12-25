//! Owns native held-input state on one thread, including between MCP calls.

use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::plan::{GestureStep, RunArgs, WindowRef};
use super::run::{ActiveGesture, GestureScreenshot};
use super::{Engine, RunReport, ToolError};
use crate::backend::{Backend, InputGuard, Interruption};
use crate::banner::BannerLease;
use crate::cancel::CancelToken;
use crate::lock::{LockError, LockGuard};

#[cfg(test)]
mod tests;

const WATCH_TICK: Duration = Duration::from_millis(25);
type Job<B> = Box<dyn FnOnce(&mut State<B>) + Send>;

pub(crate) struct Held<B: Backend> {
    worker: Mutex<Option<Worker<B>>>,
    closed: AtomicBool,
    control_status: Arc<Mutex<Option<Arc<ControlStatus>>>>,
}

struct Worker<B: Backend> {
    send: mpsc::Sender<Job<B>>,
    thread: JoinHandle<()>,
}

impl<B: Backend> Default for Held<B> {
    fn default() -> Self {
        Self { worker: Mutex::new(None), closed: AtomicBool::new(false), control_status: Arc::new(Mutex::new(None)) }
    }
}

impl<B: Backend> Held<B> {
    fn request<T: Send + 'static>(
        &self,
        call: impl FnOnce(&mut State<B>) -> Result<T, ToolError> + Send + 'static,
    ) -> Result<T, ToolError> {
        let unavailable = || ToolError::new("input_worker_unavailable", "the held input worker is not running");
        let (reply, receive) = mpsc::sync_channel(1);
        let job: Job<B> = Box::new(move |state| {
            let result = match catch_unwind(AssertUnwindSafe(|| call(state))) {
                Ok(result) => result,
                Err(_) => Err(ToolError::new(
                    "input_worker_panicked",
                    "the input worker aborted; check the result before sending any input again",
                ).with_warnings(state.recover())),
            };
            let _ = reply.send(result);
        });
        {
            let mut worker = self.worker.lock().unwrap();
            if self.closed.load(Ordering::Acquire) { return Err(unavailable()); }
            if worker.is_none() {
                let (send, jobs) = mpsc::channel();
                let control_status = Arc::clone(&self.control_status);
                let thread = thread::Builder::new().name("held-desktop-input".into())
                    .spawn(move || State::new(control_status).serve(jobs))
                    .map_err(|err| ToolError::new("input_worker_unavailable", err.to_string()))?;
                *worker = Some(Worker { send, thread });
            }
            worker.as_ref().expect("worker started").send.send(job).map_err(|_| unavailable())?;
        }
        receive.recv().map_err(|_| unavailable())?
    }

    pub(crate) fn run(
        engine: &Arc<Engine<B>>,
        args: RunArgs,
        cancel: &CancelToken,
    ) -> Result<RunReport, ToolError> {
        if args.reads_only() {
            return engine.run(&args, cancel);
        }
        let owner = Arc::clone(engine);
        let cancel = cancel.clone();
        engine.held.request(move |state| {
            if state.gesture.is_some() {
                return Err(gesture_active());
            }
            match state.control.as_ref() {
                Some(lease) => {
                    let cancel = lease.status.bound(&cancel);
                    lease.with_banner(|| owner.run_with_lock(&args, &cancel, Some(&lease.lock)))
                }
                None => owner.run(&args, &cancel),
            }
        })
    }

    pub(crate) fn gesture(
        engine: &Arc<Engine<B>>,
        command: GestureCommand,
        cancel: &CancelToken,
    ) -> Result<GestureReply, ToolError> {
        let owner = Arc::clone(engine);
        let cancel = cancel.clone();
        engine.held.request(move |state| state.gesture(&owner, command, &cancel))
    }

    pub(crate) fn control(
        engine: &Arc<Engine<B>>,
        command: ControlCommand,
        cancel: &CancelToken,
    ) -> Result<Value, ToolError> {
        match command {
            ControlCommand::State => {
                let status = engine.held.control_status.lock().unwrap();
                return Ok(status.as_ref().filter(|status| status.ended().is_none())
                    .map_or_else(|| json!({"active":false}), |status| status.json()));
            }
            ControlCommand::Release => {
                if let Some(status) = engine.held.control_status.lock().unwrap().as_ref() {
                    status.cancel.cancel();
                }
            }
            ControlCommand::Acquire { .. } => {}
        }
        let owner = Arc::clone(engine);
        let cancel = cancel.clone();
        engine.held.request(move |state| state.control(&owner, command, &cancel))
    }

    pub(crate) fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        if let Some(status) = self.control_status.lock().unwrap().as_ref() {
            status.cancel.cancel();
        }
        let worker = self.worker.lock().unwrap().take();
        if let Some(worker) = worker {
            drop(worker.send);
            if worker.thread.thread().id() != thread::current().id() {
                let _ = worker.thread.join();
            }
        }
    }
}

impl<B: Backend> Drop for Held<B> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub(crate) enum GestureCommand {
    Start { window: WindowRef, steps: Vec<GestureStep>, screenshot: bool, idle: Duration, show_cursor: bool },
    Advance { id: String, steps: Vec<GestureStep>, screenshot: bool },
    Finish { id: String },
}

pub(crate) struct GestureReply {
    pub id: String,
    pub active: bool,
    pub screenshots: Vec<GestureScreenshot>,
    pub warnings: Vec<String>,
}

pub(crate) enum ControlCommand {
    Acquire { reason: String, duration: Duration },
    Release,
    State,
}

struct Gesture<B: Backend> {
    id: String,
    active: ActiveGesture<B>,
    idle: Duration,
    idle_at: Instant,
    last_call: CancelToken,
}

struct Control {
    banner: Option<BannerLease>,
    guard: Box<dyn InputGuard>,
    lock: LockGuard,
    status: Arc<ControlStatus>,
}

struct ControlStatus {
    cancel: CancelToken,
    acquire_call: CancelToken,
    deadline: Instant,
    reason: String,
    warnings: Vec<String>,
}

impl ControlStatus {
    fn ended(&self) -> Option<&'static str> {
        if self.cancel.is_cancelled() {
            Some("released")
        } else if self.acquire_call.is_cancelled() {
            Some("cancelled")
        } else if Instant::now() >= self.deadline {
            Some("duration_elapsed")
        } else {
            None
        }
    }

    fn bound(&self, cancel: &CancelToken) -> CancelToken {
        cancel.until(self.deadline).or_cancelled(&self.cancel)
    }

    fn json(&self) -> Value {
        let mut state = json!({"active": true, "reason": self.reason,
            "remainingMs": self.deadline.saturating_duration_since(Instant::now()).as_millis() as u64});
        if !self.warnings.is_empty() {
            state["warnings"] = json!(self.warnings);
        }
        state
    }
}

impl Control {
    fn with_banner<T>(&self, f: impl FnOnce() -> T) -> T {
        match &self.banner {
            Some(banner) => banner.with(f),
            None => f(),
        }
    }

    fn ended(&mut self) -> Option<&'static str> {
        if let Some(reason) = self.status.ended() {
            Some(reason)
        } else if self.guard.poll() == Some(Interruption::UserAbort) {
            Some("user_abort")
        } else if !self.guard.can_watch_held() {
            Some("watch_unavailable")
        } else if self.banner.as_ref().is_some_and(|banner| !banner.is_running()) {
            Some("banner_failed")
        } else {
            None
        }
    }

}

struct State<B: Backend> {
    gesture: Option<Gesture<B>>,
    control: Option<Control>,
    control_status: Arc<Mutex<Option<Arc<ControlStatus>>>>,
    known: VecDeque<(String, &'static str, Vec<String>)>,
    control_cleanup: Vec<String>,
    next: u64,
}

fn gesture_active() -> ToolError {
    ToolError::new("gesture_active", "finish the active gesture before sending other desktop input")
}

fn acquire<B: Backend>(engine: &Engine<B>, cancel: &CancelToken) -> Result<LockGuard, ToolError> {
    engine.lock.acquire(engine.cfg.lock_timeout, || cancel.is_cancelled()).map_err(|err| match err {
        LockError::Busy => ToolError::new("input_busy", "another desktop action is holding the input lock"),
        LockError::Cancelled => ToolError::new("cancelled", "the request was cancelled"),
        LockError::Io(err) => ToolError::new("lock_error", format!("cannot use the input lock: {err}")),
    })
}

fn takeover_allowed<B: Backend>(engine: &Engine<B>) -> Result<(), ToolError> {
    if engine.takeover_policy() == crate::policy::Takeover::Refuse {
        Err(ToolError::new("takeover_refused", crate::policy::TAKEOVER_REFUSAL))
    } else {
        Ok(())
    }
}

impl<B: Backend> State<B> {
    fn new(control_status: Arc<Mutex<Option<Arc<ControlStatus>>>>) -> Self {
        Self { gesture: None, control: None, control_status, known: VecDeque::new(),
            control_cleanup: Vec::new(), next: 0 }
    }

    fn serve(mut self, jobs: mpsc::Receiver<Job<B>>) {
        loop {
            self.tick_safely();
            if self.gesture.is_some() || self.control.is_some() {
                match jobs.recv_timeout(WATCH_TICK) {
                    Ok(job) => { self.tick_safely(); job(&mut self); }
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match jobs.recv() {
                    Ok(job) => job(&mut self),
                    Err(_) => break,
                }
            }
        }
        self.end_gesture("connection_closed");
        self.control = None;
        self.control_status.lock().unwrap().take();
    }

    fn recover(&mut self) -> Vec<String> {
        self.control_status.lock().unwrap().take();
        let control = self.control.take();
        let result = catch_unwind(AssertUnwindSafe(|| self.end_gesture("input_worker_panicked")));
        drop(control);
        result.unwrap_or_else(|_| vec!["the input worker also aborted while restoring the desktop".into()])
    }

    fn tick_safely(&mut self) {
        if catch_unwind(AssertUnwindSafe(|| self.tick())).is_err() {
            self.control_cleanup = self.recover();
        }
    }

    fn end_control(&mut self, reason: &'static str) {
        self.control_cleanup = self.end_gesture(reason);
        self.control = None;
        self.control_status.lock().unwrap().take();
    }

    fn tick(&mut self) {
        if let Some(reason) = self.control.as_mut().and_then(Control::ended) {
            self.end_control(reason);
        }
        let reason = self.gesture.as_mut().and_then(|gesture| {
            if gesture.last_call.is_cancelled() { Some("cancelled") }
            else if Instant::now() >= gesture.idle_at { Some("idle_timeout") }
            else { gesture.active.check().err().map(|err| err.code) }
        });
        if let Some(reason) = reason {
            if reason == "user_abort" && self.control.is_some() {
                self.end_control(reason);
            } else {
                self.end_gesture(reason);
            }
        }
    }

    fn end_gesture(&mut self, reason: &'static str) -> Vec<String> {
        let Some(gesture) = self.gesture.take() else { return Vec::new(); };
        if self.known.len() == 64 { self.known.pop_front(); }
        let warnings = gesture.active.finish();
        self.known.push_back((gesture.id, reason, warnings.clone()));
        warnings
    }

    fn matching(&mut self, id: &str) -> Result<&mut Gesture<B>, ToolError> {
        if self.gesture.as_ref().is_some_and(|gesture| gesture.id == id) {
            return Ok(self.gesture.as_mut().expect("matching gesture"));
        }
        if let Some((_, reason, warnings)) = self.known.iter().find(|(old, _, _)| old == id) {
            return Err(ToolError::new("gesture_ended", format!("gesture {id} ended: {reason}"))
                .with_reason(reason).with_warnings(warnings.clone()));
        }
        Err(ToolError::new("unknown_gesture", "the gesture id does not belong to this MCP session"))
    }

    fn gesture(&mut self, engine: &Engine<B>, command: GestureCommand, cancel: &CancelToken) -> Result<GestureReply, ToolError> {
        match command {
            GestureCommand::Start { window, steps, screenshot, idle, show_cursor } => {
                if self.gesture.is_some() { return Err(gesture_active()); }
                takeover_allowed(engine)?;
                engine.backend.takeover_support().map_err(|err| ToolError::new(err.kind.reason(), err.message))?;
                let lock = if self.control.is_none() { Some(acquire(engine, cancel)?) } else { None };
                let bounded = self.control.as_ref().map_or_else(|| cancel.clone(), |lease| lease.status.bound(cancel));
                let mut active = match &self.control {
                    Some(lease) => lease.with_banner(|| ActiveGesture::start(engine, &window, lock, Some(&lease.lock), &bounded, show_cursor)),
                    None => ActiveGesture::start(engine, &window, lock, None, &bounded, show_cursor),
                }?;
                let (screenshots, warnings) = match active.advance(engine, &steps, screenshot, &bounded) {
                    Ok(result) => result,
                    Err(error) => return Err(error.with_warnings(active.finish())),
                };
                self.next += 1;
                let id = format!("g{}", self.next);
                self.gesture = Some(Gesture {
                    id: id.clone(), active, idle, idle_at: Instant::now() + idle, last_call: cancel.clone(),
                });
                Ok(GestureReply { id, active: true, screenshots, warnings })
            }
            GestureCommand::Advance { id, steps, screenshot } => {
                let bounded = self.control.as_ref().map_or_else(|| cancel.clone(), |lease| lease.status.bound(cancel));
                let gesture = self.matching(&id)?;
                match gesture.active.advance(engine, &steps, screenshot, &bounded) {
                    Ok((screenshots, warnings)) => {
                        gesture.idle_at = Instant::now() + gesture.idle;
                        gesture.last_call = cancel.clone();
                        Ok(GestureReply { id, active: true, screenshots, warnings })
                    }
                    Err(error) => {
                        let warnings = if error.code == "user_abort" && self.control.is_some() {
                            self.end_control(error.code);
                            self.control_cleanup.clone()
                        } else {
                            self.end_gesture(error.code)
                        };
                        Err(error.with_warnings(warnings))
                    }
                }
            }
            GestureCommand::Finish { id } => {
                self.matching(&id)?;
                let warnings = self.end_gesture("finished");
                Ok(GestureReply { id, active: false, screenshots: Vec::new(), warnings })
            }
        }
    }

    fn control(&mut self, engine: &Engine<B>, command: ControlCommand, cancel: &CancelToken) -> Result<Value, ToolError> {
        match command {
            ControlCommand::Acquire { reason, duration } => {
                if self.gesture.is_some() { return Err(gesture_active()); }
                if self.control.is_some() { return Err(ToolError::new("control_active", "release the current control lease before acquiring a new one")); }
                takeover_allowed(engine)?;
                engine.backend.takeover_support().map_err(|err| ToolError::new(err.kind.reason(), err.message))?;
                let lock = acquire(engine, cancel)?;
                let guard = engine.backend.control_guard().map_err(|err| ToolError::new(err.kind.reason(), err.message))?;
                let banner = engine.backend.control_banner().map_err(|err| ToolError::new(err.kind.reason(), err.message))?.map(BannerLease::new);
                if cancel.is_cancelled() { return Err(ToolError::new("cancelled", "the request was cancelled")); }
                let status = Arc::new(ControlStatus {
                    cancel: CancelToken::new(), acquire_call: cancel.clone(), deadline: Instant::now() + duration, reason,
                    warnings: guard.warnings(),
                });
                let result = status.json();
                *self.control_status.lock().unwrap() = Some(status.clone());
                self.control = Some(Control { banner, guard, lock, status });
                self.control_cleanup.clear();
                Ok(result)
            }
            ControlCommand::Release => {
                if self.control.is_some() {
                    self.control_cleanup = self.end_gesture("released");
                    self.control = None;
                }
                self.control_status.lock().unwrap().take();
                let warnings = std::mem::take(&mut self.control_cleanup);
                if warnings.is_empty() {
                    Ok(json!({"active":false}))
                } else {
                    Ok(json!({"active":false,"warnings":warnings}))
                }
            }
            ControlCommand::State => unreachable!("control state does not queue on the worker"),
        }
    }
}
