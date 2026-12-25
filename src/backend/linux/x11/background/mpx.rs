use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::seat::{self, Command as Op, Hold, Point, Reply};
use super::super::{guard, input, keymap, windows::Xserver};
use crate::backend::linux::{
    atspi::{state, AtspiRef, Bus},
    background::{not_sent, Outcome},
    native,
    password::{PasswordCache, PasswordCheck},
};
use crate::backend::takeover::TextTransaction;
use crate::backend::x11_logic::{scroll_notches, KeyMap, KEYSYM_SHIFT_L};
use crate::backend::{Button, ClickOpts, DragOpts, InputSession, StopCheck, TakeoverError, TakeoverErrorKind as Kind, WindowInfo};
use crate::keys::{Key, KeyCombo, Modifiers};
use crate::safety;

pub(in crate::backend::linux) const DEFAULT_DRAG_DURATION: Duration = Duration::from_millis(250);

struct Worker {
    process: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    line: String,
}

impl Worker {
    fn open(target: seat::Target) -> Result<Self, TakeoverError> {
        let exe = std::env::current_exe().map_err(|e| not_sent(e.to_string()))?;
        let mut process = Command::new(exe).arg(seat::SUBCOMMAND).process_group(0)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
            .map_err(|e| not_sent(e.to_string()))?;
        let stdin = process.stdin.take();
        let stdout = BufReader::new(process.stdout.take().expect("piped stdout"));
        let mut worker = Self { process, stdin, stdout, line: String::new() };
        worker.send(&target).map_err(|e| not_sent(e.message))?;
        worker.read().map_err(|e| not_sent(e.message))?;
        Ok(worker)
    }

    fn send(&mut self, value: &impl serde::Serialize) -> Outcome {
        let input = self.stdin.as_mut().expect("the guard's input is open");
        serde_json::to_writer(&mut *input, value).map_err(|e| TakeoverError::failed(e.to_string()))?;
        input.write_all(b"\n").map_err(|e| TakeoverError::failed(e.to_string()))
    }

    fn read(&mut self) -> Result<Reply, TakeoverError> {
        self.line.clear();
        self.stdout.read_line(&mut self.line).map_err(|e| TakeoverError::failed(e.to_string()))?;
        match serde_json::from_str(&self.line) {
            Ok(Reply::Refused(reason)) => Err(not_sent(reason)),
            Ok(Reply::Failed(reason)) => Err(TakeoverError::failed(reason)),
            Ok(value) => Ok(value),
            Err(_) => Err(TakeoverError::failed("the X11 background guard disconnected")),
        }
    }

    fn op(&mut self, value: Op) -> Result<Reply, TakeoverError> {
        self.send(&value)?;
        self.read()
    }

    fn send_op(&mut self, value: Op) -> Outcome { self.op(value).map(|_| ()) }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stdin = None;
        let _ = self.process.wait();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Toolkit {
    Gtk,
    Chromium,
    Electron,
}

impl Toolkit {
    fn detect(pid: u32, bus: Option<&Bus>, element: &AtspiRef) -> Result<Self, TakeoverError> {
        let maps = std::fs::read_to_string(format!("/proc/{pid}/maps"))
            .map_err(|_| not_sent("cannot identify the X11 target's loaded toolkit libraries"))?;
        let files = || maps.lines().filter_map(|line| line.split_whitespace().nth(5)).map(Path::new);
        let loaded = |library: &str| files().filter_map(|p| p.file_name()?.to_str())
            .any(|name| name.starts_with(library));
        let name = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
        if let Some(exe) = name.as_deref() {
            // Chromium and Electron also load GTK for theme integration.
            // Match the actual mapped runtime and files from its installation,
            // rather than assigning the window to the GTK input path.
            let sibling = |file: &str| files().any(|p| p.file_name().is_some_and(|n| n == file) && p.parent() == exe.parent());
            if loaded("libX11-xcb.so.") && files().any(|p| p == exe) && sibling("chrome_100_percent.pak") {
                if exe.file_name().is_some_and(|name| name == "chrome" || name == "chromium") {
                    return Ok(Self::Chromium);
                }
                if exe.file_name().is_some_and(|name| name == "electron")
                    && sibling("libffmpeg.so") && sibling("v8_context_snapshot.bin")
                {
                    return Ok(Self::Electron);
                }
            }
        }
        if loaded("libQt6Gui.so.") || loaded("libQt5Gui.so.") {
            return Err(not_sent("Qt X11 input can take the core focus and destabilize the X server"));
        }
        if loaded("libtk") {
            return Err(not_sent("Tk does not deliver input from the separate XI2 master"));
        }
        if bus.is_some_and(|bus| {
            let (name, version) = bus.background_toolkit(element);
            (matches!(name.as_str(), "gtk" | "gail") && version.starts_with("3.") && loaded("libgtk-3.so."))
                || (name == "gtk" && version.starts_with("4.") && loaded("libgtk-4.so."))
        }) {
            return Ok(Self::Gtk);
        }
        Err(not_sent("the X11 window has no verified MPX toolkit; loaded GTK libraries alone do not identify its toolkit"))
    }

    fn require(self, allowed: bool, input: &str) -> Outcome {
        if self == Self::Gtk || allowed { return Ok(()); }
        let toolkit = if self == Self::Electron { "Electron" } else { "Chromium" };
        Err(not_sent(format!("{toolkit} X11 does not reliably accept native background {input}")))
    }
}

pub(in crate::backend::linux) struct Mpx {
    server: Xserver,
    window: u32,
    pid: u32,
    toolkit: Toolkit,
    keyboard: Option<Keyboard>,
    worker: Option<Worker>,
    text: Option<Text>,
}

struct Keyboard {
    bus: Arc<Bus>,
    root: AtspiRef,
    scan: PasswordCache,
}

fn check_keyboard(keyboard: Option<&mut Keyboard>) -> Outcome {
    let Some(Keyboard { bus, root, scan }) = keyboard else {
        return Err(TakeoverError::new(Kind::SecureInput, "the X11 window has no accessible password information; no key was sent"));
    };
    if crate::policy::has_secure_recipient::<AtspiRef>() {
        return Err(PasswordCheck::WrongRecipient.into());
    }
    // A role search catches changes that AT-SPI notifications can miss (for
    // example a GtkEntry that becomes a password field without being replaced).
    // A toolkit without Collection must prove absence with a new bounded scan.
    let indexed = bus.collection_has_password(root).ok();
    if !scan.check(bus, root, indexed.is_some())?.has_fields() && indexed != Some(true) {
        return Ok(());
    }
    // An inactive window need not report its logical keyboard focus. A scan
    // finding a password field is not permission to send when focus is unknown.
    if let Some(el) = bus.focused_below(root).map_err(|_| PasswordCheck::QueryFailed)? {
        let (role, words) = bus.role_and_state(&el).map_err(|_| PasswordCheck::QueryFailed)?;
        if state::has(&words, state::FOCUSED)
            && !state::has(&words, state::DEFUNCT)
            && !state::has(&words, state::STALE)
            && el != *root
        {
            if crate::roles::normalize_atspi_role(&role, false) == "securetextfield" {
                return Err(PasswordCheck::Focused.into());
            }
            return Ok(());
        }
    }
    Err(TakeoverError::new(
        Kind::SecureInput,
        "the X11 window contains a password field and does not report a verified nonsecure keyboard focus; no key was sent",
    ))
}

struct Text {
    map: KeyMap,
    missing: Vec<u32>,
}

impl Mpx {
    pub(in crate::backend::linux) fn new(
        target: &WindowInfo<AtspiRef>, bus: Option<Arc<Bus>>,
    ) -> Result<Self, TakeoverError> {
        let server = Xserver::connect().map_err(not_sent)?;
        let window = if let Some(id) = native::window_id(&target.element) {
            server.native_id(id).map_err(|e| not_sent(e.message))?
        } else {
            bus.as_deref().and_then(|bus| server.match_window(bus, &server.candidates(), target))
                .ok_or_else(|| not_sent("cannot identify the target X11 window"))?
        };
        if server.client_pid(window) != Some(target.app.pid) {
            return Err(not_sent("the X11 target does not have a verified local process identity"));
        }
        if let Some(reason) = safety::forbidden_reason(&server.window_app(window)) {
            return Err(TakeoverError::new(Kind::Obstructed, reason));
        }
        let pid = target.app.pid;
        let toolkit = Toolkit::detect(pid, bus.as_deref(), &target.element)?;
        let keyboard = bus.map(|bus| Keyboard {
            bus,
            root: target.element.clone(),
            scan: PasswordCache::default(),
        });
        Ok(Self { server, window, pid, toolkit, keyboard, worker: None, text: None })
    }

    fn worker(&mut self) -> Result<&mut Worker, TakeoverError> {
        if super::super::super::desktop_apps::screen_locked() == Some(true) {
            return Err(TakeoverError::new(Kind::Obstructed, "the Linux desktop is locked"));
        }
        if self.worker.is_none() {
            self.worker = Some(Worker::open(seat::Target { window: self.window, pid: self.pid })?);
        }
        Ok(self.worker.as_mut().expect("guard is open"))
    }

    fn point(&self, x: f64, y: f64) -> Result<Point, TakeoverError> {
        let bounds = f64::from(i16::MIN)..=f64::from(i16::MAX);
        let (x,y) = (x.floor(), y.floor());
        if !bounds.contains(&x) || !bounds.contains(&y)
            || !self.server.root_rect().map_err(not_sent)?.contains(x,y)
        {
            return Err(TakeoverError::new(Kind::Offscreen, "the point is outside the X11 screen"));
        }
        Ok((x as i16, y as i16))
    }

    pub(in crate::backend::linux) fn await_keyboard(&mut self) -> Outcome {
        match &mut self.worker {
            Some(worker) => worker.send_op(Op::AwaitKeyboard),
            None => Ok(()),
        }
    }

    fn with_input(
        &mut self,
        points: Vec<Point>,
        keys: bool,
        run: impl FnOnce(&mut Worker, Option<&mut Keyboard>) -> Outcome,
    ) -> Outcome {
        if keys {
            self.await_keyboard()?;
            check_keyboard(self.keyboard.as_mut())?;
        }
        self.worker()?;
        let worker = self.worker.as_mut().expect("guard is open");
        worker.send_op(Op::Begin(points))?;
        let result = run(worker, self.keyboard.as_mut());
        let end = worker.send_op(Op::End);
        result.and(end)
    }

    fn finish(&mut self) { self.worker = None; }
}

fn keys_allowed(keys: &[Key], modifiers: Modifiers) -> Outcome {
    if modifiers.meta || keys.iter().any(|key| {
        matches!(key, Key::Escape | Key::F(10))
            || (modifiers.alt && matches!(key, Key::Tab | Key::F(_)))
    }) {
        return Err(not_sent("the key can open or switch a desktop popup"));
    }
    Ok(())
}

fn keyboard_point(worker: &mut Worker) -> Result<Point, TakeoverError> {
    match worker.op(Op::Keyboard)? {
        Reply::Point(point) => Ok(point),
        _ => Err(TakeoverError::failed("the X11 background guard did not resolve a keyboard recipient")),
    }
}

fn keys_down(worker: &mut Worker, keys: &[u8], at: Point, keyboard: Option<&mut Keyboard>) -> Outcome {
    if !keys.is_empty() {
        check_keyboard(keyboard)?;
    }
    for &key in keys { worker.send_op(Op::Down(Hold::Key(key), at))?; }
    Ok(())
}

impl InputSession for Mpx {
    fn click(&mut self, x: f64, y: f64, opts: &ClickOpts, stop: &mut StopCheck<'_>) -> Outcome {
        if opts.opens_menu { return Err(not_sent("the click could open a popup and take the desktop keyboard")); }
        self.toolkit.require(self.toolkit == Toolkit::Electron && *opts == ClickOpts::default(), "clicks of this kind")?;
        if !(1..=3).contains(&opts.count) || (opts.count > 1 && !opts.hold.is_zero()) {
            return Err(TakeoverError::failed("click count must be 1–3; a hold takes exactly one click"));
        }
        keys_allowed(&opts.keys, opts.modifiers)?;
        let keys = input::pointer_keys(&self.server, opts.modifiers, &opts.keys)?;
        let at = self.point(x, y)?;
        input::wait_stop(Duration::ZERO, stop)?;
        self.with_input(vec![at], !keys.is_empty(), |w, keyboard| {
            w.send_op(Op::Move(at))?;
            keys_down(w, &keys, at, keyboard)?;
            let button = Hold::Button(input::button_code(opts.button));
            for i in 0..opts.count {
                if i != 0 { input::wait_stop(Duration::from_millis(35), stop)?; }
                w.send_op(Op::Down(button, at))?;
                input::wait_stop(opts.hold, stop)?;
                w.send_op(Op::Up(button))?;
            }
            input::wait_stop(Duration::from_millis(20), stop)
        })
    }

    fn move_to(&mut self, x: f64, y: f64, stop: &mut StopCheck<'_>) -> Outcome {
        self.toolkit.require(false, "pointer motion")?;
        let at = self.point(x, y)?;
        input::wait_stop(Duration::ZERO, stop)?;
        self.with_input(vec![at], false, |w, _| {
            w.send_op(Op::Move(at))?;
            input::wait_stop(Duration::from_millis(20), stop)
        })
    }

    fn drag(&mut self, path: &[(f64, f64)], opts: &DragOpts, stop: &mut StopCheck<'_>) -> Outcome {
        self.toolkit.require(self.toolkit == Toolkit::Electron && opts.button == Button::Left
            && opts.modifiers.is_empty() && opts.keys.is_empty(), "drags of this kind")?;
        keys_allowed(&opts.keys, opts.modifiers)?;
        let keys = input::pointer_keys(&self.server, opts.modifiers, &opts.keys)?;
        let points = path.iter().map(|&(x,y)| self.point(x,y)).collect::<Result<Vec<_>,_>>()?;
        if points.len() < 2 { return Err(TakeoverError::failed("a drag needs at least two points")); }
        let at = points[0];
        let duration = if opts.duration.is_zero() { DEFAULT_DRAG_DURATION } else { opts.duration };
        let samples = input::drag_samples(&points, duration);
        let footprint = std::iter::once(at).chain(samples.iter().map(|&(pt,_)|pt)).collect();
        input::wait_stop(Duration::ZERO, stop)?;
        self.with_input(footprint, !keys.is_empty(), |w, keyboard| {
            w.send_op(Op::Move(at))?;
            keys_down(w, &keys, at, keyboard)?;
            let button = Hold::Button(input::button_code(opts.button));
            w.send_op(Op::Down(button, at))?;
            let started = Instant::now();
            for (at,time) in samples {
                input::wait_stop(time.saturating_sub(started.elapsed()), stop)?;
                w.send_op(Op::Move(at))?;
            }
            input::wait_stop(duration.saturating_sub(started.elapsed()), stop)?;
            w.send_op(Op::Up(button))?;
            input::wait_stop(Duration::from_millis(20), stop)
        })
    }

    fn scroll(&mut self, x: f64, y: f64, dx: f64, dy: f64, modifiers: Modifiers, stop: &mut StopCheck<'_>) -> Outcome {
        self.toolkit.require(self.toolkit == Toolkit::Electron && dx == 0.0 && modifiers.is_empty(), "scrolls of this kind")?;
        keys_allowed(&[], modifiers)?;
        let keys = input::pointer_keys(&self.server, modifiers, &[])?;
        let notches = |delta| scroll_notches(delta).ok_or_else(|| not_sent("the scroll exceeds 273 wheel notches per axis"));
        let axes = [ (notches(dy)?, if dy < 0.0 { 4 } else { 5 }), (notches(dx)?, if dx < 0.0 { 6 } else { 7 }) ];
        if axes.iter().all(|(count,_)| *count == 0) { return Ok(()); }
        let at = self.point(x,y)?;
        input::wait_stop(Duration::ZERO, stop)?;
        self.with_input(vec![at], !keys.is_empty(), |w, keyboard| {
            w.send_op(Op::Move(at))?;
            keys_down(w, &keys, at, keyboard)?;
            for (count, button) in axes {
                let hold = Hold::Button(button);
                for _ in 0..count {
                    input::wait_stop(Duration::ZERO, stop)?;
                    w.send_op(Op::Down(hold, at))?;
                    w.send_op(Op::Up(hold))?;
                }
            }
            input::wait_stop(Duration::from_millis(20), stop)
        })
    }

    fn key(&mut self, combo: &KeyCombo, hold: Duration, stop: &mut StopCheck<'_>) -> Outcome {
        self.hold_keys(std::slice::from_ref(combo), hold, stop)
    }

    fn hold_keys(&mut self, combos: &[KeyCombo], hold: Duration, stop: &mut StopCheck<'_>) -> Outcome {
        let alt_held = combos.iter().any(|combo| combo.modifiers.alt);
        for combo in combos {
            let modifiers = Modifiers { alt: alt_held, ..combo.modifiers };
            keys_allowed(&[combo.key], modifiers)?;
        }
        let map = self.server.keymap().map_err(not_sent)?;
        if self.toolkit != Toolkit::Gtk {
            self.toolkit.require(
                combos.iter().all(|combo| {
                    combo.modifiers.is_empty()
                        && matches!(combo.key, Key::Char(c) if c.is_ascii_graphic()
                            && map.lookup(keymap::symbol(c)).is_some_and(|stroke| !stroke.shift))
                }),
                "keys outside unmodified ASCII",
            )?;
        }
        let keys = input::key_bundle(&map, combos)?;
        input::wait_stop(Duration::ZERO, stop)?;
        self.with_input(Vec::new(), true, |w, keyboard| {
            let at = keyboard_point(w)?;
            w.send_op(Op::Move(at))?;
            keys_down(w, &keys, at, keyboard)?;
            // End and the guard's pipe-close handler both drain the same journal in reverse.
            input::wait_stop(hold.max(Duration::from_millis(10)), stop)
        })
    }

    fn check_text(&mut self, text: &str) -> Outcome {
        let map = self.server.keymap().map_err(not_sent)?;
        if self.toolkit != Toolkit::Gtk {
            self.toolkit.require(text.chars().all(|c| (c == ' ' || c.is_ascii_graphic())
                && map.lookup(keymap::symbol(c)).is_some_and(|stroke| !stroke.shift)), "text outside unmodified ASCII")?;
        }
        let mut missing: Vec<_> = text.chars().map(keymap::symbol).filter(|&sym| map.lookup(sym).is_none()).collect();
        missing.sort_unstable();
        missing.dedup();
        if missing.len() > map.unused_keycodes().count() {
            return Err(not_sent("the X11 keymap has too few unused keycodes for this text"));
        }
        if !missing.is_empty() && !keymap::supports_ping(&self.server, self.window).map_err(not_sent)? {
            return Err(not_sent("the X11 client cannot acknowledge temporary text keycodes"));
        }
        self.text = Some(Text { map, missing });
        Ok(())
    }

    fn type_text(&mut self, text: &str) -> Outcome {
        self.check_text(text)?;
        self.type_transaction(&mut |send| send(text))
    }

    fn type_transaction(&mut self, run: &mut TextTransaction<'_>) -> Outcome {
        let Text { map, missing } = self.text.take().ok_or_else(|| not_sent("the X11 text was not preflighted"))?;
        self.await_keyboard()?;
        check_keyboard(self.keyboard.as_mut())?;
        let window = self.window;
        // Open the worker before borrowing the original connection for the
        // keymap lease. The lease is restored only after the client responds.
        self.worker()?;
        let worker = self.worker.as_mut().expect("guard is open");
        worker.send_op(Op::Begin(Vec::new()))?;
        let result = (|| {
            let at = keyboard_point(worker)?;
            let mut send = |codes: &[u8]| {
                let shift_code = map.lookup(KEYSYM_SHIFT_L).map(|stroke| stroke.keycode);
                let mut sent = false;
                run(&mut |piece| {
                    if sent {
                        worker.send_op(Op::AwaitKeyboard)?;
                    }
                    check_keyboard(self.keyboard.as_mut()).map_err(|err| {
                        if sent {
                            TakeoverError::new(err.kind, "the X11 keyboard destination could no longer be verified as nonsecure; stopped before sending the remaining text")
                        } else {
                            err
                        }
                    })?;
                    for c in piece.chars() {
                        worker.send_op(Op::Move(at))?;
                        let sym = keymap::symbol(c);
                        let (code, shift, mapped_symbol) = match map.lookup(sym) {
                            Some(stroke) => (stroke.keycode, stroke.shift, None),
                            None => (*codes.get(missing.binary_search(&sym).map_err(|_| TakeoverError::failed("X11 text changed after preflight"))?)
                                .ok_or_else(|| TakeoverError::failed("the X11 text keycode is missing"))?, false, Some(sym)),
                        };
                        let shift = if shift { shift_code.ok_or_else(|| TakeoverError::failed("no Shift key in the X11 layout"))?.into() } else { None };
                        worker.send_op(Op::Tap { code, shift, at, mapped_symbol })?;
                        sent = true;
                    }
                    Ok(())
                })
            };
            if missing.is_empty() { send(&[]) } else {
                keymap::with_mapping(&self.server, &guard::current(), window, &missing, false, send)
            }
        })();
        result.and(worker.send_op(Op::End))
    }

    fn end(&mut self) -> Vec<String> { self.finish(); Vec::new() }
}
