//! Click-through annotation and agent-cursor surfaces, owned by a stdio child.

pub(crate) mod child;
pub(crate) mod raster;
pub(crate) mod scene;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitCode, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::backend::{Backend, ClickOpts, Rect, WindowInfo};
use crate::image::Pixels;

use self::raster::Point;
use self::scene::{Edit, MarkId, Receipt, Scene};

pub const SUBCOMMAND: &str = "overlay";
pub(crate) const CURSOR: u32 = 0;
const CHECK: Duration = Duration::from_millis(100);
const TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(target_os = "linux")]
static SURFACE_PIDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

#[cfg(target_os = "linux")]
pub(crate) fn owns_surface(pid: i32) -> bool {
    u32::try_from(pid).is_ok_and(|pid| SURFACE_PIDS.lock().unwrap().contains(&pid))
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
}

enum Event<E> {
    Edit(EditRequest<E>, ResultSender<Receipt>),
    Hide(ResultSender),
    Resume,
    Cursor(Point, u32, Option<Duration>),
    ReleaseCursor(Point),
    Drag(Vec<Point>, Duration),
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

    pub(crate) fn edit(
        &self,
        target: Target<B::Element>,
        rect: Option<Rect>,
        edit: Edit,
        animate: bool,
    ) -> Result<Receipt, String> {
        request(&self.worker(self.worker.lock().unwrap())?, |reply| {
            Event::Edit(EditRequest { target, rect, edit, animate }, reply)
        })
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
        &self, enabled: bool, path: &[Point], duration: Duration, input: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        if enabled { self.drag(path, duration); }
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
        if let Some(tx) = self.worker.get_mut().unwrap().tx.take() {
            let _ = tx.try_send(Event::Stop);
        }
    }
}

fn request<E, T>(
    tx: &mpsc::SyncSender<Event<E>>,
    event: impl FnOnce(ResultSender<T>) -> Event<E>,
) -> Result<T, String> {
    let (reply, rx) = mpsc::channel();
    tx.send(event(reply))
        .map_err(|_| "the overlay thread stopped")?;
    receive(rx)
}

fn receive<T>(rx: mpsc::Receiver<Result<T, String>>) -> Result<T, String> {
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
        let input = self.stdin.as_mut().unwrap();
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
    next_mark: MarkId,
    next_surface: u32,
}

impl<E: Clone> Scenes<E> {
    fn edit<B: Backend<Element = E>>(
        &mut self,
        backend: &B,
        process: &mut Option<Process>,
        start: &mut impl FnMut() -> Result<Process, String>,
        request: EditRequest<E>,
    ) -> Result<Receipt, String> {
        let EditRequest { target, rect, edit, animate } = request;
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
            if process.as_mut().is_some_and(|child| !matches!(child.child.try_wait(), Ok(None))) {
                *process = None;
                self.watches.clear();
            }
            if process.is_none() {
                *process = Some(start()?);
            }
            watch = Some(Watch {
                target, rect, scene,
                until: Instant::now() + duration.unwrap_or(Duration::from_secs(60)),
            });
        }
        let mut watch = watch.unwrap();
        let now = Instant::now();
        let query = edit.is_query();
        let animate = animate && process.as_ref().is_some_and(|p| !p.reduced);
        let result = watch.scene.edit(edit, &mut self.next_mark, now, animate);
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
            if let Err(error) = watch.flush(process, &mut self.next_surface, shown) {
                let _ = remove_surfaces(process, watch.scene.tiles.into_values());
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
        &mut self, backend: &B, process: &mut Option<Process>, now: Instant, check_bounds: bool, animate: bool,
    ) {
        self.watches.retain(|_, watch| {
            if now >= watch.until || (check_bounds && watch.target.bounds(backend) != Some(watch.rect)) {
                let _ = remove_surfaces(process, std::mem::take(&mut watch.scene.tiles).into_values());
                return false;
            }
            if animate && watch.scene.animating() {
                watch.scene.advance(now);
                if watch.flush(process, &mut self.next_surface, now).is_err() {
                    let _ = remove_surfaces(process, std::mem::take(&mut watch.scene.tiles).into_values());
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
    fn flush(&mut self, process: &mut Option<Process>, next: &mut u32, now: Instant) -> Result<(), String> {
        let Some(child) = process else { return Err("the overlay process stopped".into()) };
        let dirty = self.scene.take_dirty();
        let mut clear = Vec::new();
        let mut headers = Vec::new();
        let mut images = Vec::<Pixels>::new();
        for tile in dirty {
            if let Some(((x, y), pixels)) = self.scene.tile(tile, now) {
                let id = self.scene.tiles.entry(tile).or_insert_with(|| {
                    *next = next.checked_add(1).expect("overlay surface IDs exhausted");
                    *next
                });
                headers.push(json!([id, self.rect.x.round()+x, self.rect.y.round()+y, pixels.width, pixels.height]));
                images.push(pixels);
            } else if let Some(id) = self.scene.tiles.remove(&tile) {
                clear.push(id);
            }
        }
        if clear.is_empty() && images.is_empty() { return Ok(()); }
        let result = child.command(json!(["tiles", clear, headers]), images.iter().map(|p| p.rgba.as_slice()), true);
        finish_command(process, result)
    }
}

fn work<B: Backend>(
    backend: &B,
    rx: mpsc::Receiver<Event<B::Element>>,
    mut hidden: usize,
    mut start: impl FnMut() -> Result<Process, String>,
) {
    let mut process: Option<Process> = None;
    let mut scenes = Scenes { watches: HashMap::new(), next_mark: 0, next_surface: CURSOR };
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
            if hidden == 0 && scenes.watches.values().any(|watch| watch.scene.animating()) {
                deadline = deadline.min(animate_at);
            }
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(event) => Some(event),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        };
        let now = Instant::now();
        let check = now >= check_at;
        let animate = now >= animate_at && hidden == 0;
        if check || animate {
            scenes.sweep(backend, &mut process, now, check, animate);
            if check { check_at = now + CHECK; }
            if animate { animate_at = now + Duration::from_millis(25); }
        }
        if process.is_none() {
            scenes.watches.clear();
        }
        let Some(event) = event else { continue };
        match event {
            Event::Edit(mut request, reply) => {
                let result = if hidden > 0 && !(request.edit.is_query() || matches!(request.edit, Edit::Clear)) {
                    Err("the overlay cannot be edited while a screenshot is running".into())
                } else {
                    request.animate &= hidden == 0;
                    scenes.edit(backend, &mut process, &mut start, request)
                };
                let _ = reply.send(result);
            }
            Event::Hide(reply) => {
                hidden += 1;
                let result = if hidden == 1 {
                    send(&mut process, json!(["hidden", true]), true)
                } else {
                    Ok(())
                };
                if result.is_err() {
                    process = None;
                    scenes.watches.clear();
                }
                let _ = reply.send(Ok(()));
            }
            Event::Resume => {
                hidden = hidden.saturating_sub(1);
                if hidden == 0 && send(&mut process, json!(["hidden", false]), true).is_err() {
                    process = None;
                }
            }
            Event::Cursor((x, y), count, hold) => {
                if hidden == 0 {
                    send_visual(&mut process, &mut cursor_retry, json!(["cursor", x, y, count, hold.map(|d| d.as_millis() as u64)]), &mut start);
                }
            }
            Event::ReleaseCursor((x, y)) => {
                let _ = send(&mut process, json!(["release_cursor", x, y]), false);
            }
            Event::Drag(path, duration) => {
                if hidden == 0 {
                    let millis = duration.as_millis() as u64;
                    send_visual(&mut process, &mut cursor_retry, json!(["drag", millis, path]), &mut start);
                }
            }
            Event::CancelCursor => {
                let _ = send(&mut process, json!(["cancel_cursor"]), false);
            }
            Event::Press(win, el) => {
                if hidden == 0 {
                    if let Ok(Some(rect)) = backend.frame(&win, &el) {
                        let (x, y) = rect.center();
                        send_visual(&mut process, &mut cursor_retry, json!(["cursor", x, y, 1, null]), &mut start);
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
    start: &mut impl FnMut() -> Result<Process, String>,
) {
    if process.is_none() && Instant::now() >= *retry {
        *process = start().ok();
        *retry = Instant::now() + TIMEOUT;
    }
    let _ = send(process, command, false);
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
