//! Click-through annotation and agent-cursor surfaces, owned by a stdio child.

pub(crate) mod child;
mod lifecycle;
#[cfg(target_os = "linux")]
pub(crate) mod paint_log;
pub(crate) mod raster;
pub(crate) mod scene;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{ChildStdin, ChildStdout, Command, ExitCode};
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::backend::{Backend, ClickOpts, Rect, WindowInfo};
use crate::cancel::CancelToken;
use crate::image::Pixels;

use self::lifecycle::{Lifecycle, Shared};
use self::raster::Point;
use self::scene::{Edit, Receipt, Scene};

pub const SUBCOMMAND: &str = "overlay";
pub(crate) const CURSOR: u32 = 0;
const CHECK: Duration = Duration::from_millis(100);
const TIMEOUT: Duration = Duration::from_secs(5);
const HIDE_LIMIT: Duration = Duration::from_millis(250);
const EDIT_LIMIT: Duration = Duration::from_secs(2);
const FRAME_LIMIT: Duration = Duration::from_millis(350);

static SURFACE_PIDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

pub(crate) fn owns_surface(pid: i32) -> bool {
    u32::try_from(pid).is_ok_and(owns_surface_pid)
}

fn owns_surface_pid(pid: u32) -> bool {
    SURFACE_PIDS.lock().unwrap().contains(&pid)
}

#[cfg(target_os = "macos")]
pub(crate) fn has_surfaces() -> bool {
    !SURFACE_PIDS.lock().unwrap().is_empty()
}

#[derive(Clone)]
pub(crate) struct RenderBudget {
    deadline: Instant,
    cancel: CancelToken,
}

impl RenderBudget {
    pub(crate) fn new(cancel: &CancelToken) -> Self {
        Self { deadline: Instant::now() + EDIT_LIMIT, cancel: cancel.clone() }
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        if self.cancel.is_cancelled() {
            Err("cancelled: the annotation request was cancelled".into())
        } else if Instant::now() >= self.deadline {
            Err("the annotation drawing deadline expired".into())
        } else {
            Ok(())
        }
    }

    fn check_paint(&self, lifecycle: &Lifecycle) -> Result<(), String> {
        self.check()?;
        if lifecycle.retired() || lifecycle.capturing() {
            return Err("the annotation was interrupted by a capture".into());
        }
        Ok(())
    }

    fn wire_deadline(&self) -> u64 {
        monotonic_nanos().saturating_add(
            self.deadline.saturating_duration_since(Instant::now()).as_nanos() as u64,
        )
    }
}

fn monotonic_nanos() -> u64 {
    let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // CLOCK_MONOTONIC uses the same clock in both processes.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) } != 0 {
        return u64::MAX;
    }
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

type ResultSender<T = ()> = mpsc::Sender<Result<T, String>>;

pub(crate) enum Target<E> {
    Window(u32, Box<WindowInfo<E>>),
    Display(String),
}

#[derive(PartialEq, Eq, Hash)]
enum TargetKey {
    Window(u32),
    Display(String),
}

impl<E> Target<E> {
    fn key(&self) -> TargetKey {
        match self {
            Self::Window(id, _) => TargetKey::Window(*id),
            Self::Display(id) => TargetKey::Display(id.clone()),
        }
    }
}

impl<E: Clone> Target<E> {
    fn bounds<B: Backend<Element = E>>(&self, backend: &B) -> Option<Rect> {
        match self {
            Self::Window(_, win) => position(backend, win),
            Self::Display(id) => backend.displays().ok()?.into_iter().find(|display| &display.id == id).map(|display| display.bounds),
        }
    }
}

struct EditRequest<E> {
    target: Target<E>,
    rect: Option<Rect>,
    edit: Edit,
    animate: bool,
    budget: RenderBudget,
}

enum Event<E> {
    Edit(EditRequest<E>, ResultSender<Receipt>),
    Hide(Option<Rect>, ResultSender),
    Resume,
    Cursor(Point, u32, Option<Duration>),
    ReleaseCursor(Point),
    Drag(Vec<Point>, Duration),
    CancelCursor,
    Press(Box<WindowInfo<E>>, E),
    Stop,
}

struct Worker<E> {
    tx: mpsc::SyncSender<Event<E>>,
    lifecycle: Arc<Lifecycle>,
    thread: thread::JoinHandle<()>,
}

struct Slot<E> {
    worker: Option<Worker<E>>,
    shared: Arc<Shared>,
}

pub(crate) struct Overlay<B: Backend> {
    backend: Arc<B>,
    worker: Mutex<Slot<B::Element>>,
    cursor_default: bool,
}

pub(crate) struct Hidden<'a, E>(&'a Mutex<Slot<E>>);

impl<E> Drop for Hidden<'_, E> {
    fn drop(&mut self) {
        let slot = self.0.lock().unwrap();
        if slot.shared.captures.fetch_sub(1, Ordering::SeqCst) == 1 {
            if let Some(worker) = &slot.worker {
                // If the queue is full, it already guarantees the worker will wake.
                let _ = worker.tx.try_send(Event::Resume);
            }
        }
    }
}

impl<B: Backend> Overlay<B> {
    pub(crate) fn new(backend: Arc<B>) -> Self {
        Self {
            backend,
            worker: Mutex::new(Slot {
                worker: None,
                shared: Arc::new(Shared::default()),
            }),
            cursor_default: std::env::var_os("A11Y_AUTOPILOT_CURSOR").as_deref()
                == Some("1".as_ref()),
        }
    }

    pub(crate) fn cursor_requested(&self, show: bool) -> bool {
        show || self.cursor_default
    }

    fn worker<'a>(&self, slot: &'a mut Slot<B::Element>) -> Result<&'a Worker<B::Element>, String> {
        if slot.worker.as_ref().is_some_and(|w| w.thread.is_finished() || w.lifecycle.retired()) {
            slot.worker.as_ref().unwrap().lifecycle.retire()?;
            slot.worker = None;
        }
        if slot.worker.is_none() {
            let (tx, rx) = mpsc::sync_channel(64);
            let backend = self.backend.clone();
            let lifecycle = Arc::new(Lifecycle::new(slot.shared.clone()));
            let state = lifecycle.clone();
            let thread = thread::Builder::new()
                .name("overlay".into())
                .spawn(move || work(&*backend, rx, &state, Process::start))
                .map_err(|e| format!("cannot start the overlay thread: {e}"))?;
            slot.worker = Some(Worker { tx, lifecycle, thread });
        }
        Ok(slot.worker.as_ref().unwrap())
    }

    pub(crate) fn edit(
        &self,
        target: Target<B::Element>,
        rect: Option<Rect>,
        edit: Edit,
        animate: bool,
        budget: &RenderBudget,
    ) -> Result<Receipt, String> {
        budget.check()?;
        let (reply, rx) = mpsc::channel();
        let mut event = Event::Edit(EditRequest { target, rect, edit, animate, budget: budget.clone() }, reply);
        let lifecycle = {
            let mut slot = self.worker.lock().unwrap();
            loop {
                let worker = self.worker(&mut slot)?;
                match worker.tx.try_send(event) {
                    Ok(()) => break worker.lifecycle.clone(),
                    Err(mpsc::TrySendError::Full(_)) => return Err("the overlay queue is full".into()),
                    Err(mpsc::TrySendError::Disconnected(unsent)) => {
                        worker.lifecycle.retire()?;
                        budget.check()?;
                        event = unsent;
                    }
                }
            }
        };
        // If painting or platform IPC cannot finish in time, revoke the worker
        // and reap its child before returning. No accepted command can show later.
        loop {
            let remaining = budget.deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(remaining.min(Duration::from_millis(25))) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    lifecycle.retire()?;
                    return Err("the overlay thread stopped".into());
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Err(error) = budget.check() {
                        lifecycle.retire()?;
                        return Err(error);
                    }
                }
            }
        }
    }

    pub(crate) fn hide(&self, area: Option<Rect>) -> Result<Hidden<'_, B::Element>, String> {
        let (shared, pending) = {
            let slot = self.worker.lock().unwrap();
            slot.shared.captures.fetch_add(1, Ordering::SeqCst);
            let pending = slot.worker.as_ref().map(|worker| {
                let (reply, rx) = mpsc::channel();
                let rx = worker.tx.try_send(Event::Hide(area, reply)).ok().map(|()| rx);
                (worker.lifecycle.clone(), rx)
            });
            (slot.shared.clone(), pending)
        };
        let guard = Hidden(&self.worker);
        if let Some((lifecycle, rx)) = pending {
            if !rx.is_some_and(|rx| matches!(rx.recv_timeout(HIDE_LIMIT), Ok(Ok(())))) {
                lifecycle.retire()?;
            }
        }
        shared.settled(area)?;
        Ok(guard)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn pending_wayland_paint(&self) -> bool {
        let slot = self.worker.lock().unwrap();
        slot.worker.as_ref().is_some_and(|w| w.lifecycle.pending_wayland_paint())
            || slot.shared.pending_wayland_paint()
    }

    fn cursor_event(&self, event: impl FnOnce() -> Event<B::Element>) {
        if let Ok(mut slot) = self.worker.try_lock() {
            if slot.shared.captures.load(Ordering::SeqCst) == 0 {
                // Input never waits for emergency child cleanup.
                if slot.worker.as_ref().is_some_and(|w|
                    (w.lifecycle.retired() || w.thread.is_finished()) && !w.lifecycle.child_is_gone()
                ) {
                    return;
                }
                if let Ok(worker) = self.worker(&mut slot) {
                    let _ = worker.tx.try_send(event());
                }
            }
        }
    }

    pub(crate) fn cursor(&self, point: Point, click_count: u32) {
        self.cursor_event(|| Event::Cursor(point, click_count, None));
    }

    pub(crate) fn hold_cursor(&self, point: Point, duration: Duration) {
        self.cursor_event(|| Event::Cursor(point, 1, Some(duration)));
    }

    pub(crate) fn release_cursor(&self, point: Point) {
        self.cursor_event(|| Event::ReleaseCursor(point));
    }

    pub(crate) fn click_action<T, E>(
        &self,
        enabled: bool,
        point: Point,
        opts: &ClickOpts,
        input: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        if enabled && opts.hold.is_zero() {
            self.cursor(point, opts.count.into());
        } else if enabled {
            self.hold_cursor(point, opts.hold);
        }
        let result = input();
        if enabled {
            if result.is_err() {
                self.cancel_cursor();
            } else if !opts.hold.is_zero() {
                self.release_cursor(point);
            }
        }
        result
    }

    pub(crate) fn point_action<T, E>(
        &self, enabled: bool, point: Point, input: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        if enabled { self.cursor(point, 0); }
        let result = input();
        if enabled && result.is_err() { self.cancel_cursor(); }
        result
    }

    pub(crate) fn drag_action<T, E>(
        &self, enabled: bool, path: &[Point], duration: Duration, foreground: bool,
        input: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        if enabled {
            #[cfg(target_os = "linux")]
            use crate::backend::linux::cursor_drag_duration;
            #[cfg(target_os = "macos")]
            use crate::backend::macos::cursor_drag_duration;
            let duration = if duration.is_zero() { cursor_drag_duration(path, foreground) } else { duration };
            self.drag(path, duration);
        }
        let result = input();
        if enabled {
            match (&result, path.last()) {
                (Ok(_), Some(&last)) => self.release_cursor(last),
                _ => self.cancel_cursor(),
            }
        }
        result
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
        if let Some(worker) = self.worker.get_mut().unwrap().worker.take() {
            let _ = worker.lifecycle.retire();
            let _ = worker.tx.try_send(Event::Stop);
        }
    }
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
    lifecycle: Arc<Lifecycle>,
    pid: u32,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    timeout: Duration,
    reduced: bool,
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
    fn start(lifecycle: &Arc<Lifecycle>) -> Result<Self, String> {
        let mut command = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
        command.arg(SUBCOMMAND);
        let wayland = cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some();
        Self::start_command(lifecycle, command, TIMEOUT, wayland)
    }

    fn start_command(lifecycle: &Arc<Lifecycle>, command: Command, timeout: Duration, wayland: bool) -> Result<Self, String> {
        let (pid, stdin, stdout) = lifecycle.spawn(command, wayland)?;
        let mut process = Self {
            lifecycle: lifecycle.clone(),
            pid,
            stdin,
            stdout: BufReader::new(stdout),
            timeout,
            reduced: false,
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
                    Ok("ready reduced-motion") => {
                        self.reduced = true;
                        Ok(())
                    }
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

    fn command<'a>(
        &mut self,
        message: Value,
        bytes: impl IntoIterator<Item = &'a [u8]>,
        acknowledge: bool,
    ) -> Result<(), CommandError> {
        if matches!(message[0].as_str(), Some("cursor" | "drag"))
            || message[0] == "tiles" && message[2].as_array().is_some_and(|tiles| !tiles.is_empty())
        {
            self.lifecycle.drawing(self.pid);
        }
        let input = &mut self.stdin;
        serde_json::to_writer(&mut *input, &message).map_err(|e| {
            CommandError::Disconnected(format!("cannot send the overlay command: {e}"))
        })?;
        input
            .write_all(b"\n")
            .and_then(|()| bytes.into_iter().try_for_each(|chunk| input.write_all(chunk)))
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
        let _ = self.lifecycle.stop(Some(self.pid));
    }
}

fn send(
    process: &mut Option<Process>,
    message: Value,
    acknowledge: bool,
) -> Result<(), String> {
    let Some(child) = process else { return Ok(()) };
    let result = child.command(message, [], acknowledge);
    finish_command(process, result)
}

fn finish_command(process: &mut Option<Process>, result: Result<(), CommandError>) -> Result<(), String> {
    // Replies have no IDs, so the stream cannot be reused once a reply is lost.
    if matches!(result, Err(CommandError::Disconnected(_))) {
        *process = None;
    }
    result.map_err(CommandError::message)
}

struct Watch<E> {
    target: Target<E>,
    rect: Rect,
    scene: Scene,
    until: Instant,
}

struct Scenes<E> {
    watches: HashMap<TargetKey, Watch<E>>,
    next_surface: u32,
}

impl<E: Clone> Scenes<E> {
    fn edit<B: Backend<Element = E>>(
        &mut self,
        backend: &B,
        process: &mut Option<Process>,
        lifecycle: &Arc<Lifecycle>,
        start: &mut impl FnMut(&Arc<Lifecycle>) -> Result<Process, String>,
        request: EditRequest<E>,
    ) -> Result<Receipt, String> {
        let EditRequest { target, rect, edit, animate, budget } = request;
        budget.check()?;
        let key = target.key();
        let mut watch = self.watches.remove(&key);
        if watch.as_ref().is_some_and(|w| Some(w.rect) != rect || w.until <= Instant::now()) {
            let old = watch.take().unwrap();
            remove_surfaces(process, old.scene.tiles.into_values())?;
        }
        let duration = edit.duration();
        if watch.is_none() {
            if !matches!(edit, Edit::Add(..) | Edit::Replace(..)) {
                return match edit {
                    Edit::Move(ids, _) | Edit::Remove(ids) | Edit::Duplicate(ids, _) => Err(format!("unknown_mark: no annotation with id {}", ids[0])),
                    _ => Ok(Receipt::default()),
                };
            }
            let rect = rect.filter(|r| r.is_usable()).ok_or("the target has no visible screen geometry")?;
            if target.bounds(backend) != Some(rect) {
                return Err("the target moved, resized or closed before the overlay could be shown".into());
            }
            let scene = Scene::new(rect.width.round() as u32, rect.height.round() as u32)?;
            if process.as_ref().is_some_and(|child| !lifecycle.alive(child.pid)) {
                *process = None;
                self.watches.clear();
            }
            if process.is_none() {
                budget.check_paint(lifecycle)?;
                *process = Some(start(lifecycle)?);
            }
            watch = Some(Watch {
                target, rect, scene,
                until: Instant::now() + duration.unwrap_or(Duration::from_secs(60)),
            });
        }
        let mut watch = watch.unwrap();
        let now = Instant::now();
        let query = edit.is_query();
        let confirm_clear = matches!(edit, Edit::Clear);
        let animate = animate && process.as_ref().is_some_and(|p| !p.reduced);
        let result = watch.scene.edit(edit, &lifecycle.shared.next_mark, now, animate, &|| budget.check());
        let mut receipt = match result {
            Err(error) => {
                self.watches.insert(key, watch);
                return Err(error);
            }
            Ok(receipt) => receipt,
        };
        if let Some(duration) = duration {
            watch.until = now + duration;
        }
        if !query {
            let shown = if animate { now + Duration::from_millis(16) } else { now };
            watch.scene.advance(shown);
            if let Err(error) = watch.flush(process, lifecycle, &mut self.next_surface, shown, &budget, confirm_clear) {
                // A rejected platform call may have updated some tiles. Remove
                // its scene, never replay a cancelled or outdated edit.
                if budget.check_paint(lifecycle).is_err() {
                    *process = None;
                } else {
                    let _ = remove_surfaces(process, watch.scene.tiles.into_values());
                }
                return Err(error);
            }
        }
        if !watch.scene.is_empty() {
            self.watches.insert(key, watch);
        } else {
            receipt.presented = false;
        }
        Ok(receipt)
    }

    fn sweep<B: Backend<Element = E>>(
        &mut self, backend: &B, process: &mut Option<Process>, lifecycle: &Lifecycle, now: Instant, check_bounds: bool, animate: bool,
    ) {
        self.watches.retain(|_, watch| {
            if now >= watch.until || (check_bounds && watch.target.bounds(backend) != Some(watch.rect)) {
                let _ = remove_surfaces(process, std::mem::take(&mut watch.scene.tiles).into_values());
                return false;
            }
            if animate && watch.scene.animating() {
                watch.scene.advance(now);
                let budget = RenderBudget { deadline: Instant::now() + FRAME_LIMIT, cancel: CancelToken::default() };
                if watch.flush(process, lifecycle, &mut self.next_surface, now, &budget, false).is_err() {
                    *process = None;
                    return false;
                }
            }
            !watch.scene.is_empty()
        });
    }
}

fn remove_surfaces(process: &mut Option<Process>, ids: impl Iterator<Item = u32>) -> Result<(), String> {
    let ids: Vec<_> = ids.collect();
    if ids.is_empty() { return Ok(()); }
    send(process, json!(["tiles", ids, []]), true)
}

impl<E> Watch<E> {
    fn flush(&mut self, process: &mut Option<Process>, lifecycle: &Lifecycle, next: &mut u32, now: Instant, budget: &RenderBudget, confirm_clear: bool) -> Result<(), String> {
        let Some(child) = process else { return Err("the overlay process stopped".into()) };
        let mut clear = Vec::new();
        let mut cleared_tiles = Vec::new();
        let mut headers = Vec::new();
        let mut images = Vec::<Pixels>::new();
        let check = || budget.check_paint(lifecycle);
        for tile in self.scene.take_dirty() {
            budget.check()?;
            if let Some(((x, y), pixels)) = self.scene.tile(tile, now, &check)? {
                let id = self.scene.tiles.entry(tile).or_insert_with(|| {
                    // u32::MAX belongs to the Wayland paint fence.
                    *next = next.checked_add(1).filter(|id| *id < u32::MAX).expect("overlay surface IDs exhausted");
                    *next
                });
                headers.push(json!([id, self.rect.x.round()+x, self.rect.y.round()+y, pixels.width, pixels.height]));
                images.push(pixels);
            } else if let Some(&id) = self.scene.tiles.get(&tile) {
                clear.push(id);
                cleared_tiles.push(tile);
            }
        }
        if clear.is_empty() && images.is_empty() { return Ok(()); }
        budget.check()?;
        if !images.is_empty() { check()?; }
        let result = child.command(json!(["tiles", clear, headers, budget.wire_deadline(), confirm_clear]), images.iter().map(|p| p.rgba.as_slice()), true);
        finish_command(process, result)?;
        budget.check()?;
        for tile in cleared_tiles {
            self.scene.tiles.remove(&tile);
        }
        Ok(())
    }
}

fn work<B: Backend>(
    backend: &B,
    rx: mpsc::Receiver<Event<B::Element>>,
    lifecycle: &Arc<Lifecycle>,
    mut start: impl FnMut(&Arc<Lifecycle>) -> Result<Process, String>,
) {
    let mut process: Option<Process> = None;
    let mut hidden = false;
    let mut scenes = Scenes { watches: HashMap::new(), next_surface: CURSOR };
    let mut cursor_retry = Instant::now();
    let mut check_at = Instant::now() + CHECK;
    let mut animate_at = Instant::now();
    loop {
        let event = if scenes.watches.is_empty() {
            match rx.recv() {
                Ok(event) => Some(event),
                Err(_) => break,
            }
        } else {
            let mut deadline = check_at;
            if !lifecycle.capturing() && scenes.watches.values().any(|watch| watch.scene.animating()) {
                deadline = deadline.min(animate_at);
            }
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(event) => Some(event),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        };
        if lifecycle.retired() {
            break;
        }
        // Captures preempt both the draw loop and periodic geometry queries.
        // Resume also happens here if its wake-up could not fit in the queue.
        let capturing = lifecycle.capturing();
        if hidden && !capturing {
            if send(&mut process, json!(["hidden", false]), true).is_err() {
                process = None;
            }
            hidden = false;
        }
        if !capturing {
            let now = Instant::now();
            let check = now >= check_at;
            let animate = now >= animate_at;
            if check || animate {
                scenes.sweep(backend, &mut process, lifecycle, now, check, animate);
                if check { check_at = now + CHECK; }
                if animate { animate_at = now + Duration::from_millis(25); }
            }
        } else {
            check_at = Instant::now() + CHECK;
        }
        if process.is_none() {
            scenes.watches.clear();
        }
        let Some(event) = event else { continue };
        match event {
            Event::Edit(mut request, reply) => {
                let result = if capturing && !(request.edit.is_query() || matches!(request.edit, Edit::Clear)) {
                    Err("the overlay cannot be edited while a screenshot is running".into())
                } else {
                    request.animate &= !capturing;
                    scenes.edit(backend, &mut process, lifecycle, &mut start, request)
                };
                let _ = reply.send(result);
            }
            Event::Hide(area, reply) => {
                let area = area.map(|r| [r.x, r.y, r.width, r.height]);
                if send(&mut process, json!(["hidden", true, area]), true).is_err() {
                    process = None;
                    scenes.watches.clear();
                }
                hidden = true;
                let result = if process.is_none() { lifecycle.stop(None) } else { Ok(()) };
                let _ = reply.send(result);
            }
            Event::Resume => (),
            Event::Cursor((x, y), count, hold) => {
                if !capturing {
                    send_visual(&mut process, &mut cursor_retry, json!(["cursor", x, y, count, hold.map(|d| d.as_millis() as u64)]), lifecycle, &mut start);
                }
            }
            Event::ReleaseCursor((x, y)) => {
                let _ = send(&mut process, json!(["release_cursor", x, y]), false);
            }
            Event::Drag(path, duration) => {
                if !capturing {
                    let millis = duration.as_millis() as u64;
                    send_visual(&mut process, &mut cursor_retry, json!(["drag", millis, path]), lifecycle, &mut start);
                }
            }
            Event::CancelCursor => {
                let _ = send(&mut process, json!(["cancel_cursor"]), false);
            }
            Event::Press(win, el) => {
                if !capturing {
                    if let Ok(Some(rect)) = backend.frame(&win, &el) {
                        let (x, y) = rect.center();
                        send_visual(&mut process, &mut cursor_retry, json!(["cursor", x, y, 1, null]), lifecycle, &mut start);
                    }
                }
            }
            Event::Stop => break,
        }
    }
}

fn send_visual(
    process: &mut Option<Process>,
    retry: &mut Instant,
    command: Value,
    lifecycle: &Arc<Lifecycle>,
    start: &mut impl FnMut(&Arc<Lifecycle>) -> Result<Process, String>,
) {
    if process.is_none() && Instant::now() >= *retry {
        *process = start(lifecycle).ok();
        *retry = Instant::now() + TIMEOUT;
    }
    let _ = send(process, command, false);
}

pub fn run_child() -> ExitCode {
    #[cfg(target_os = "linux")]
    crate::banner::close_inherited_descriptors_except(
        paint_log::PaintLog::inherited_descriptor().ok().flatten(),
    );
    #[cfg(not(target_os = "linux"))]
    crate::banner::close_inherited_descriptors();
    match child::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            child::reply(Err(e));
            ExitCode::FAILURE
        }
    }
}
