//! Click-through annotation and agent-cursor surfaces, owned by a stdio child.

pub(crate) mod child;
pub(crate) mod raster;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitCode, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::backend::{Backend, Rect, WindowInfo};
use crate::image::Pixels;

pub const SUBCOMMAND: &str = "overlay";
const CURSOR: u32 = 0;
const CHECK: Duration = Duration::from_millis(100);
const TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(target_os = "linux")]
static SURFACE_PIDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

#[cfg(target_os = "linux")]
pub(crate) fn owns_surface(pid: i32) -> bool {
    u32::try_from(pid).is_ok_and(|pid| SURFACE_PIDS.lock().unwrap().contains(&pid))
}

type ResultSender = mpsc::Sender<Result<(), String>>;

enum Event<E> {
    Show(
        u32,
        Box<WindowInfo<E>>,
        Rect,
        Pixels,
        Duration,
        ResultSender,
    ),
    Clear(u32, ResultSender),
    Hide(ResultSender),
    Resume,
    Cursor(f64, f64, bool),
    Drag(Vec<(f64, f64)>, Duration),
    CancelCursor,
    Press(Box<WindowInfo<E>>, E),
    Stop,
}

struct Slot<E> {
    tx: Option<mpsc::SyncSender<Event<E>>>,
    captures: usize,
}

pub(crate) struct Overlay<B: Backend> {
    backend: Arc<B>,
    worker: Mutex<Slot<B::Element>>,
    cursor_default: bool,
}

pub(crate) struct Hidden<'a, E>(&'a Mutex<Slot<E>>);

impl<E> Drop for Hidden<'_, E> {
    fn drop(&mut self) {
        let mut slot = self.0.lock().unwrap();
        slot.captures -= 1;
        if let Some(tx) = &slot.tx {
            let _ = tx.send(Event::Resume);
        }
    }
}

impl<B: Backend> Overlay<B> {
    pub(crate) fn new(backend: Arc<B>) -> Self {
        Self {
            backend,
            worker: Mutex::new(Slot {
                tx: None,
                captures: 0,
            }),
            cursor_default: std::env::var_os("A11Y_AUTOPILOT_CURSOR").as_deref()
                == Some("1".as_ref()),
        }
    }

    pub(crate) fn cursor_requested(&self, show: bool) -> bool {
        show || self.cursor_default
    }

    fn worker(
        &self,
        mut slot: std::sync::MutexGuard<'_, Slot<B::Element>>,
    ) -> Result<mpsc::SyncSender<Event<B::Element>>, String> {
        if let Some(tx) = &slot.tx {
            return Ok(tx.clone());
        }
        let (tx, rx) = mpsc::sync_channel(64);
        let backend = self.backend.clone();
        let captures = slot.captures;
        thread::Builder::new()
            .name("overlay".into())
            .spawn(move || work(&*backend, rx, captures, Process::start))
            .map_err(|e| format!("cannot start the overlay thread: {e}"))?;
        slot.tx = Some(tx.clone());
        Ok(tx)
    }

    pub(crate) fn show(
        &self,
        id: u32,
        win: WindowInfo<B::Element>,
        rect: Rect,
        pixels: Pixels,
        duration: Duration,
    ) -> Result<(), String> {
        request(&self.worker(self.worker.lock().unwrap())?, |reply| {
            Event::Show(id, Box::new(win), rect, pixels, duration, reply)
        })
    }

    pub(crate) fn clear(&self, id: u32) -> Result<(), String> {
        let tx = self.worker.lock().unwrap().tx.clone();
        if let Some(tx) = tx {
            request(&tx, |reply| Event::Clear(id, reply))?;
        }
        Ok(())
    }

    pub(crate) fn hide(&self) -> Result<Hidden<'_, B::Element>, String> {
        let pending = {
            let mut slot = self.worker.lock().unwrap();
            slot.captures += 1;
            slot.tx.as_ref().map(|tx| {
                let (reply, rx) = mpsc::channel();
                tx.send(Event::Hide(reply)).map(|()| rx)
            })
        };
        let guard = Hidden(&self.worker);
        if let Some(result) = pending {
            receive(result.map_err(|_| "the overlay thread stopped")?)?;
        }
        Ok(guard)
    }

    fn cursor_event(&self, event: impl FnOnce() -> Event<B::Element>) {
        if let Ok(slot) = self.worker.try_lock() {
            if slot.captures == 0 {
                if let Ok(tx) = self.worker(slot) {
                    let _ = tx.try_send(event());
                }
            }
        }
    }

    pub(crate) fn cursor(&self, (x, y): (f64, f64), click: bool) {
        self.cursor_event(|| Event::Cursor(x, y, click));
    }

    pub(crate) fn drag(&self, path: &[(f64, f64)], duration: Duration) {
        if path.len() >= 2 {
            self.cursor_event(|| Event::Drag(path.to_vec(), duration));
        }
    }

    pub(crate) fn cancel_cursor(&self) {
        self.cursor_event(|| Event::CancelCursor);
    }

    pub(crate) fn press(&self, win: &WindowInfo<B::Element>, el: &B::Element) {
        self.cursor_event(|| Event::Press(Box::new(win.clone()), el.clone()));
    }
}

impl<B: Backend> Drop for Overlay<B> {
    fn drop(&mut self) {
        if let Some(tx) = self.worker.get_mut().unwrap().tx.take() {
            let _ = tx.try_send(Event::Stop);
        }
    }
}

fn request<E>(
    tx: &mpsc::SyncSender<Event<E>>,
    event: impl FnOnce(ResultSender) -> Event<E>,
) -> Result<(), String> {
    let (reply, rx) = mpsc::channel();
    tx.send(event(reply))
        .map_err(|_| "the overlay thread stopped")?;
    receive(rx)
}

fn receive(rx: mpsc::Receiver<Result<(), String>>) -> Result<(), String> {
    rx.recv_timeout(TIMEOUT * 2)
        .map_err(|_| "the overlay thread did not answer")?
}

/// The backend must know where it can put the surface; guessed AX positions on
/// compositors without trustworthy window geometry are not used.
pub(crate) fn position<B: Backend>(backend: &B, window: &WindowInfo<B::Element>) -> Option<Rect> {
    let state = backend.window_states(&[window]).into_iter().next()?;
    (!state.minimized)
        .then_some(state.frame?)
        .filter(Rect::is_usable)
}

struct Process {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    timeout: Duration,
}

enum CommandError {
    Rejected(String),
    Disconnected(String),
}

impl CommandError {
    fn message(self) -> String {
        match self {
            Self::Rejected(message) | Self::Disconnected(message) => message,
        }
    }
}

impl Process {
    fn start() -> Result<Self, String> {
        let mut command = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
        command.arg(SUBCOMMAND);
        Self::start_command(command, TIMEOUT)
    }

    fn start_command(mut command: Command, timeout: Duration) -> Result<Self, String> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot start the overlay process: {e}"))?;
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        #[cfg(target_os = "linux")]
        SURFACE_PIDS.lock().unwrap().push(child.id());
        let mut process = Self {
            child,
            stdin,
            stdout,
            timeout,
        };
        process.response().map_err(CommandError::message)?;
        Ok(process)
    }

    fn response(&mut self) -> Result<(), CommandError> {
        use std::os::fd::AsRawFd;
        let deadline = Instant::now() + self.timeout;
        let mut fd = libc::pollfd {
            fd: self.stdout.get_ref().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let mut partial = Vec::new();
        loop {
            // A readable pipe might contain only the start of a line.
            if self.stdout.buffer().is_empty() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(CommandError::Disconnected(
                        "the overlay process did not respond".into(),
                    ));
                }
                let millis = remaining.as_micros().div_ceil(1000).max(1) as i32;
                match unsafe { libc::poll(&mut fd, 1, millis) } {
                    0 => continue,
                    -1 => {
                        let error = io::Error::last_os_error();
                        if error.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(CommandError::Disconnected(error.to_string()));
                    }
                    _ => (),
                }
            }
            let bytes = match self.stdout.fill_buf() {
                Ok([]) => {
                    return Err(CommandError::Disconnected(
                        "the overlay process closed its output".into(),
                    ));
                }
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(CommandError::Disconnected(error.to_string())),
            };
            if let Some(end) = bytes.iter().position(|&byte| byte == b'\n') {
                let line = if partial.is_empty() {
                    &bytes[..end]
                } else {
                    partial.extend_from_slice(&bytes[..end]);
                    &partial
                };
                let result = match std::str::from_utf8(line).map(|s| s.trim_end_matches('\r')) {
                    Ok(crate::banner::READY_LINE) => Ok(()),
                    Ok(line) if line.starts_with("error: ") => {
                        Err(CommandError::Rejected(line["error: ".len()..].to_owned()))
                    }
                    _ => Err(CommandError::Disconnected(
                        "the overlay process sent an invalid response".into(),
                    )),
                };
                self.stdout.consume(end + 1);
                return result;
            }
            let len = bytes.len();
            partial.extend_from_slice(bytes);
            self.stdout.consume(len);
        }
    }

    fn command(
        &mut self,
        message: Value,
        bytes: &[u8],
        acknowledge: bool,
    ) -> Result<(), CommandError> {
        let input = self.stdin.as_mut().unwrap();
        serde_json::to_writer(&mut *input, &message).map_err(|e| {
            CommandError::Disconnected(format!("cannot send the overlay command: {e}"))
        })?;
        input
            .write_all(b"\n")
            .and_then(|()| input.write_all(bytes))
            .map_err(|e| {
                CommandError::Disconnected(format!("cannot send the overlay command: {e}"))
            })?;
        if acknowledge {
            self.response()
        } else {
            Ok(())
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        SURFACE_PIDS
            .lock()
            .unwrap()
            .retain(|pid| *pid != self.child.id());
        self.stdin.take();
        crate::banner::stop_child(&mut self.child);
    }
}

fn send(
    process: &mut Option<Process>,
    message: Value,
    bytes: &[u8],
    acknowledge: bool,
) -> Result<(), String> {
    let Some(child) = process else { return Ok(()) };
    let result = child.command(message, bytes, acknowledge);
    // Replies have no IDs, so the stream cannot be reused once a reply is lost.
    if matches!(result, Err(CommandError::Disconnected(_))) {
        *process = None;
    }
    result.map_err(CommandError::message)
}

fn work<B: Backend>(
    backend: &B,
    rx: mpsc::Receiver<Event<B::Element>>,
    mut hidden: usize,
    mut start: impl FnMut() -> Result<Process, String>,
) {
    let mut process: Option<Process> = None;
    let mut watches = HashMap::<u32, (Box<WindowInfo<B::Element>>, Rect, Instant)>::new();
    let mut cursor_retry = Instant::now();
    let mut check_at = Instant::now() + CHECK;
    loop {
        let event = if watches.is_empty() {
            match rx.recv() {
                Ok(event) => Some(event),
                Err(_) => break,
            }
        } else {
            match rx.recv_timeout(check_at.saturating_duration_since(Instant::now())) {
                Ok(event) => Some(event),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        };
        if Instant::now() >= check_at {
            watches.retain(|id, (win, rect, until)| {
                if Instant::now() < *until && position(backend, win.as_ref()) == Some(*rect) {
                    return true;
                }
                let _ = send(&mut process, json!(["clear", id]), &[], true);
                false
            });
            if process.is_none() {
                watches.clear();
            }
            check_at = Instant::now() + CHECK;
        }
        let Some(event) = event else { continue };
        match event {
            Event::Show(id, win, rect, pixels, duration, reply) => {
                let result = (|| {
                    if position(backend, &win) != Some(rect) {
                        return Err(
                            "the window moved, resized or closed before the overlay could be shown"
                                .into(),
                        );
                    }
                    if hidden > 0 {
                        return Err(
                            "the overlay cannot be presented while a screenshot is running".into(),
                        );
                    }
                    if let Some(child) = &mut process {
                        if !matches!(child.child.try_wait(), Ok(None)) {
                            process = None;
                            watches.clear();
                        }
                    }
                    if process.is_none() {
                        process = Some(start()?);
                    }
                    send(
                        &mut process,
                        json!([
                            "show",
                            id,
                            rect.x,
                            rect.y,
                            rect.width,
                            rect.height,
                            pixels.width,
                            pixels.height,
                            duration.as_millis() as u64
                        ]),
                        &pixels.rgba,
                        true,
                    )?;
                    watches.insert(id, (win, rect, Instant::now() + duration));
                    Ok(())
                })();
                let _ = reply.send(result);
            }
            Event::Clear(id, reply) => {
                watches.remove(&id);
                let result = send(&mut process, json!(["clear", id]), &[], true);
                let _ = reply.send(result);
            }
            Event::Hide(reply) => {
                hidden += 1;
                let result = if hidden == 1 {
                    send(&mut process, json!(["hidden", true]), &[], true)
                } else {
                    Ok(())
                };
                if result.is_err() {
                    process = None;
                    watches.clear();
                }
                let _ = reply.send(Ok(()));
            }
            Event::Resume => {
                hidden = hidden.saturating_sub(1);
                if hidden == 0 {
                    let _ = send(&mut process, json!(["hidden", false]), &[], true);
                }
            }
            Event::Cursor(x, y, click) => {
                if hidden == 0 {
                    send_visual(
                        &mut process,
                        &mut cursor_retry,
                        json!(["cursor", x, y, click]),
                        &mut start,
                    );
                }
            }
            Event::Drag(path, duration) => {
                if hidden == 0 {
                    let millis = if duration.is_zero() {
                        260
                    } else {
                        duration.as_millis() as u64
                    };
                    send_visual(
                        &mut process,
                        &mut cursor_retry,
                        json!(["drag", millis, path]),
                        &mut start,
                    );
                }
            }
            Event::CancelCursor => {
                let _ = send(&mut process, json!(["cancel_cursor"]), &[], false);
            }
            Event::Press(win, el) => {
                if hidden == 0 {
                    if let Ok(Some(rect)) = backend.frame(&win, &el) {
                        let (x, y) = rect.center();
                        send_visual(
                            &mut process,
                            &mut cursor_retry,
                            json!(["cursor", x, y, true]),
                            &mut start,
                        );
                    }
                }
            }
            Event::Stop => break,
        }
        if process.is_none() {
            watches.clear();
        }
    }
}

fn send_visual(
    process: &mut Option<Process>,
    retry: &mut Instant,
    command: Value,
    start: &mut impl FnMut() -> Result<Process, String>,
) {
    if process.is_none() && Instant::now() >= *retry {
        *process = start().ok();
        *retry = Instant::now() + TIMEOUT;
    }
    let _ = send(process, command, &[], false);
}

pub fn run_child() -> ExitCode {
    crate::banner::close_inherited_descriptors();
    match child::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            child::reply(Err(e));
            ExitCode::FAILURE
        }
    }
}
