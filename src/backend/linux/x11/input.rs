use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use x11rb::protocol::xproto::{self, Window};

use super::super::{native, password::PasswordCheck};
use super::{guard, keymap, scan_password_fields, windows::Xserver, AtspiRef, Bus, PasswordScan};
use crate::backend::takeover::{
    Button, ClickOpts, DragOpts, InputSession, Rect, SessionTarget, StopCheck, TakeoverError,
    TakeoverErrorKind as Kind, TextTransaction,
};
use crate::backend::x11_logic::{
    keysym, scroll_notches, KeyMap, KeyStroke, KEYSYM_ALT_L, KEYSYM_CONTROL_L, KEYSYM_SHIFT_L,
    KEYSYM_SUPER_L,
};
use crate::banner::Banner;
use crate::keys::{Key, KeyCombo, Modifiers};
use crate::safety;

const KEY_HOLD: Duration = Duration::from_millis(10);
const CLICK_GAP: Duration = Duration::from_millis(35);
const CURSOR_TOLERANCE: i32 = 3;
const PASSWORD_RESCAN: Duration = Duration::from_millis(250);
const STOP_SLICE: Duration = Duration::from_millis(20);
const POINTER_WINDOW_WAIT: Duration = Duration::from_millis(500);

const KEY_PRESS: u8 = xproto::KEY_PRESS_EVENT;
const KEY_RELEASE: u8 = xproto::KEY_RELEASE_EVENT;
const BUTTON_PRESS: u8 = xproto::BUTTON_PRESS_EVENT;
const BUTTON_RELEASE: u8 = xproto::BUTTON_RELEASE_EVENT;
const MOTION: u8 = xproto::MOTION_NOTIFY_EVENT;

type Point = (i16, i16);
type Feed = guard::Feed;

struct Target {
    window: Window,
    element: AtspiRef,
    pid: u32,
    client_pid: Option<u32>,
    name: String,
}

struct FocusScan {
    window: Window,
    at: Instant,
    scan: PasswordScan,
}

pub struct X11Takeover {
    server: Arc<Xserver>,
    bus: Arc<Bus>,
    feed: Feed,
    target: Option<Target>,
    monitors: Vec<Rect>,
    banner: Option<Banner>,
    previous_active: Option<Window>,
    previous_pointer: Option<Point>,
    last_pointer: Option<Point>,
    password_scan: Option<FocusScan>,
    text: Option<keymap::Prepared>,
    notes: Vec<String>,
}

/// Start a banner-backed XTest session. Screen sessions leave focus alone.
pub fn begin(
    bus: Arc<Bus>,
    target: SessionTarget<'_, AtspiRef>,
) -> Result<X11Takeover, TakeoverError> {
    let server = Xserver::connect().map_err(TakeoverError::unavailable)?;
    server.check_xtest().map_err(TakeoverError::unavailable)?;
    let target = match target {
        SessionTarget::Screen => None,
        SessionTarget::Window(info) => {
            let window = if let Some(id) = native::window_id(&info.element) {
                server
                    .native_id(id)
                    .map_err(|err| TakeoverError::new(Kind::Activation, err.message))?
            } else {
                server
                    .match_window(&bus, &server.candidates(), info)
                    .ok_or_else(|| {
                        TakeoverError::new(
                            Kind::Activation,
                            format!(
                                "no X window of {} (pid {}) matches {:?}",
                                info.app.name, info.app.pid, info.title
                            ),
                        )
                    })?
            };
            let owner = server.window_app(window);
            if let Some(reason) =
                safety::forbidden_reason(&info.app).or_else(|| safety::forbidden_reason(&owner))
            {
                return Err(TakeoverError::new(
                    Kind::Obstructed,
                    format!("{}: {reason}", owner.name),
                ));
            }
            Some(Target {
                window,
                element: info.element.clone(),
                pid: info.app.pid,
                client_pid: server.client_pid(window),
                name: info.app.name.clone(),
            })
        }
    };
    let previous_active = target
        .as_ref()
        .and_then(|t| server.active_window().filter(|&w| w != t.window));
    let previous_pointer = server.pointer();
    let monitors = server
        .displays()
        .map_err(TakeoverError::unavailable)?
        .into_iter()
        .map(|d| d.bounds)
        .collect();
    let banner = Banner::start().map_err(|message| TakeoverError::new(Kind::Banner, message))?;
    let takeover = X11Takeover {
        server: Arc::new(server),
        bus,
        feed: guard::current(),
        target,
        monitors,
        banner: Some(banner),
        previous_active,
        previous_pointer,
        last_pointer: None,
        password_scan: None,
        text: None,
        notes: Vec::new(),
    };
    if let Some(target) = &takeover.target {
        takeover
            .server
            .activate(target.window)
            .map_err(|message| TakeoverError::new(Kind::Activation, message))?;
    }
    Ok(takeover)
}

impl X11Takeover {
    fn target_owns(&self, window: Window) -> bool {
        self.target
            .as_ref()
            .is_some_and(|t| window == t.window || self.server.window_pid(window) == Some(t.pid))
    }

    fn root_point(&self, (x, y): (f64, f64)) -> Result<Point, TakeoverError> {
        let point = (x.round(), y.round());
        if !x.is_finite()
            || !y.is_finite()
            || point.0 < f64::from(i16::MIN)
            || point.1 < f64::from(i16::MIN)
            || point.0 > f64::from(i16::MAX)
            || point.1 > f64::from(i16::MAX)
            || !self.monitors.iter().any(|m| m.contains(point.0, point.1))
        {
            return Err(TakeoverError::new(
                Kind::Offscreen,
                format!("the point ({x:.0}, {y:.0}) is outside the X11 displays; nothing was sent"),
            ));
        }
        Ok((point.0 as i16, point.1 as i16))
    }

    fn wait_for_pointer_window(
        &self,
        at: Point,
        deadline: Instant,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        loop {
            wait_stop(Duration::ZERO, stop)?;
            if guard::interrupted(&self.feed) {
                return Err(TakeoverError::new(
                    Kind::Stopped,
                    "user input interrupted the takeover",
                ));
            }
            let result = check_pointer_target(&self.server, self.target.as_ref(), at);
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || !matches!(&result, Err(e) if e.kind == Kind::Occluded) {
                return result;
            }
            thread::sleep(left.min(STOP_SLICE));
        }
    }

    /// An app with no AT-SPI tree has no accessible password fields to check.
    /// The separate X window-owner check still refuses password managers and
    /// security prompts by process and WM_CLASS before any input is sent.
    fn password_root(&self, window: Window, pid: u32) -> Result<Option<AtspiRef>, TakeoverError> {
        if let Some(target) = self
            .target
            .as_ref()
            .filter(|t| t.window == window && native::window_id(&t.element).is_none())
        {
            return Ok(Some(target.element.clone()));
        }
        if pid == 0 {
            return Ok(None);
        }
        let roots = self.bus.app_roots(|owner| owner == pid).map_err(|err| {
            TakeoverError::failed(format!(
                "cannot check the focused window for password fields ({err}); nothing was sent"
            ))
        })?;
        let root = match roots.as_slice() {
            [] => return Ok(None), // A self-drawn app may have no AT-SPI tree.
            [(root, _)] => root,
            _ => {
                return Err(TakeoverError::failed(
                    "cannot uniquely identify the focused accessibility app; nothing was sent",
                ))
            }
        };
        let children = self.bus.children(root).map_err(|err| {
            TakeoverError::failed(format!(
                "cannot read the focused application's windows ({err}); nothing was sent"
            ))
        })?;
        if let Some(title) = self
            .server
            .window_title(window)
            .filter(|title| !title.is_empty())
        {
            let names = self.bus.names(&children);
            let mut matches = names.into_iter().zip(children.iter()).filter(|(name, _)| {
                name.as_ref().ok().and_then(|name| name.as_ref()) == Some(&title)
            });
            if let Some((_, only)) = matches.next().filter(|_| matches.next().is_none()) {
                return Ok(Some(only.clone()));
            }
        }
        Ok(Some(root.clone()))
    }

    fn check_password(&mut self, window: Window, pid: u32) -> Result<(), TakeoverError> {
        if let Some(cached) = self
            .password_scan
            .as_ref()
            .filter(|c| c.window == window && c.at.elapsed() < PASSWORD_RESCAN)
        {
            let result = cached.scan.check_focus(&self.bus);
            if result != Err(PasswordCheck::Disappeared) {
                return result.map_err(Into::into);
            }
        }
        let (scan, result) = self.password_root(window, pid)?.map_or_else(
            || {
                let scan = PasswordScan::default();
                let result = scan.check_focus(&self.bus);
                (scan, result)
            },
            |root| scan_password_fields(&self.bus, &root),
        );
        self.password_scan = Some(FocusScan {
            window,
            at: Instant::now(),
            scan,
        });
        result.map_err(Into::into)
    }

    fn ready(&mut self, keyboard: bool) -> Result<(), TakeoverError> {
        if guard::interrupted(&self.feed) {
            return Err(TakeoverError::new(
                Kind::Stopped,
                "user input interrupted the takeover",
            ));
        }
        if !self.banner.as_mut().is_some_and(Banner::is_running) {
            return Err(TakeoverError::new(
                Kind::Banner,
                "the takeover banner is no longer visible; nothing was sent",
            ));
        }
        let active = self.server.active_window();
        if let Some(target) = &self.target {
            if !active.is_some_and(|active| self.target_owns(active)) {
                let actual = active
                    .and_then(|w| self.server.window_title(w))
                    .unwrap_or_else(|| "no window".into());
                return Err(TakeoverError::new(
                    Kind::FocusLost,
                    format!(
                        "{actual:?} is active, not a window of {}; nothing was sent",
                        target.name
                    ),
                ));
            }
        }
        if keyboard {
            // The input focus can differ from the WM's active window, e.g.
            // while an override-redirect security prompt has taken focus.
            let focus = self
                .server
                .keyboard_window()
                .map_err(TakeoverError::failed)?;
            if let Some(window) = focus {
                let app = self.server.window_app(window);
                if let Some(reason) = safety::forbidden_reason(&app) {
                    return Err(TakeoverError::new(
                        Kind::Obstructed,
                        format!(
                            "{} has keyboard focus: {reason}; nothing was sent",
                            app.name
                        ),
                    ));
                }
                if self.target.is_some() && !self.target_owns(window) {
                    return Err(TakeoverError::new(
                        Kind::FocusLost,
                        format!("{} has keyboard focus; nothing was sent", app.name),
                    ));
                }
                self.check_password(window, app.pid)?;
            }
        }
        Ok(())
    }

    fn move_pointer(&mut self, point: Point) -> Result<(), TakeoverError> {
        guard::fake_checked(&self.server, &self.feed, MOTION, 0, point, |server| {
            check_pointer_target(server, self.target.as_ref(), point)
        })?;
        self.last_pointer = Some(point);
        Ok(())
    }

    fn type_stroke(&self, stroke: KeyStroke, map: &KeyMap) -> Result<(), TakeoverError> {
        let mut held = Held::new(&self.server, &self.feed);
        if stroke.shift {
            held.down(KEY_PRESS, keycode_of(map, KEYSYM_SHIFT_L, "Shift")?)?;
        }
        held.down(KEY_PRESS, stroke.keycode)?;
        held.release_all()
    }
}

fn check_pointer_target(
    server: &Xserver,
    target: Option<&Target>,
    (x, y): Point,
) -> Result<(), TakeoverError> {
    let Some(window) = server.window_at(x, y).map_err(TakeoverError::failed)? else {
        let Some(target) = target else {
            return Ok(());
        };
        return Err(TakeoverError::new(
            Kind::Occluded,
            format!(
                "the target window of {} is not at ({x}, {y}); no pointer input was sent there",
                target.name
            ),
        ));
    };
    let cover = server.window_app(window);
    if let Some(reason) = safety::forbidden_reason(&cover) {
        return Err(TakeoverError::new(
            Kind::Obstructed,
            format!(
                "{} covers ({x}, {y}): {reason}; nothing was sent there",
                cover.name
            ),
        ));
    }
    // WM_PID is a client hint, not a delivery identity. XRes can prove that a
    // descendant or popup really belongs to the same local process.
    if let Some(target) = target.filter(|t| {
        if let Some(pid) = t.client_pid {
            server.client_pid(window) != Some(pid)
        } else {
            window != t.window
        }
    }) {
        return Err(TakeoverError::new(
            Kind::Occluded,
            format!(
                "{} covers the target window of {} at ({x}, {y}); no input was sent to that window",
                cover.name, target.name
            ),
        ));
    }
    Ok(())
}

fn keycode_of(map: &KeyMap, symbol: u32, name: &str) -> Result<u8, TakeoverError> {
    map.lookup(symbol).map(|k| k.keycode).ok_or_else(|| {
        TakeoverError::failed(format!(
            "the keyboard layout has no {name} key; nothing was sent"
        ))
    })
}

fn held_keys(map: &KeyMap, m: Modifiers, extra: &[Key]) -> Result<Vec<u8>, TakeoverError> {
    let mut keys = Vec::with_capacity(4 + extra.len());
    for (on, symbol, name) in [
        (m.ctrl, KEYSYM_CONTROL_L, "Control"),
        (m.alt, KEYSYM_ALT_L, "Alt"),
        (m.shift, KEYSYM_SHIFT_L, "Shift"),
        (m.meta, KEYSYM_SUPER_L, "Super"),
    ] {
        if on {
            keys.push(keycode_of(map, symbol, name)?);
        }
    }
    for &key in extra {
        let stroke = map.lookup(keysym(key)).ok_or_else(|| {
            TakeoverError::failed(format!(
                "the keyboard layout has no key for {key}; nothing was sent"
            ))
        })?;
        if stroke.shift {
            let shift = keycode_of(map, KEYSYM_SHIFT_L, "Shift")?;
            if !keys.contains(&shift) {
                keys.push(shift);
            }
        }
        if !keys.contains(&stroke.keycode) {
            keys.push(stroke.keycode);
        }
    }
    Ok(keys)
}

fn pointer_keys(
    server: &Xserver,
    modifiers: Modifiers,
    keys: &[Key],
) -> Result<Vec<u8>, TakeoverError> {
    if modifiers == Modifiers::default() && keys.is_empty() {
        Ok(Vec::new())
    } else {
        held_keys(
            &server.keymap().map_err(TakeoverError::failed)?,
            modifiers,
            keys,
        )
    }
}

fn button_code(button: Button) -> u8 {
    match button {
        Button::Left => 1,
        Button::Middle => 2,
        Button::Right => 3,
    }
}

fn wait_stop(duration: Duration, stop: &mut StopCheck<'_>) -> Result<(), TakeoverError> {
    let start = Instant::now();
    loop {
        if stop() {
            return Err(TakeoverError::new(
                Kind::Stopped,
                "input was stopped; held buttons and keys were released",
            ));
        }
        let remaining = duration.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(());
        }
        thread::sleep(remaining.min(STOP_SLICE));
    }
}

/// Releases everything in reverse order on every exit, including a panic.
struct Held<'a> {
    server: &'a Xserver,
    feed: &'a Feed,
    releases: Vec<(u8, u8)>,
}

impl<'a> Held<'a> {
    fn new(server: &'a Xserver, feed: &'a Feed) -> Self {
        Self {
            server,
            feed,
            releases: Vec::new(),
        }
    }

    fn down(&mut self, kind: u8, code: u8) -> Result<(), TakeoverError> {
        let release = if kind == KEY_PRESS {
            KEY_RELEASE
        } else {
            BUTTON_RELEASE
        };
        if !self.releases.contains(&(release, code)) {
            self.releases.push((release, code));
            guard::fake(self.server, self.feed, kind, code, (0, 0))
                .map_err(TakeoverError::failed)?;
        }
        Ok(())
    }

    fn down_pointer(
        &mut self,
        target: Option<&Target>,
        point: Point,
        button: u8,
    ) -> Result<(), TakeoverError> {
        guard::fake_checked(
            self.server,
            self.feed,
            BUTTON_PRESS,
            button,
            (0, 0),
            |server| {
                check_pointer_target(server, target, point)?;
                if server.pointer() != Some(point) {
                    return Err(TakeoverError::failed(
                        "the pointer moved away from the checked point; no button was pressed",
                    ));
                }
                self.releases.push((BUTTON_RELEASE, button));
                Ok(())
            },
        )
    }

    fn down_keys(&mut self, keys: &[u8]) -> Result<(), TakeoverError> {
        keys.iter().try_for_each(|&key| self.down(KEY_PRESS, key))
    }

    fn release_last(&mut self) -> Result<(), TakeoverError> {
        if let Some(&(kind, code)) = self.releases.last() {
            guard::fake(self.server, self.feed, kind, code, (0, 0))
                .map_err(TakeoverError::failed)?;
            self.releases.pop();
        }
        Ok(())
    }

    fn release_all(&mut self) -> Result<(), TakeoverError> {
        let mut error = None;
        for i in (0..self.releases.len()).rev() {
            let (kind, code) = self.releases[i];
            match guard::fake(self.server, self.feed, kind, code, (0, 0)) {
                Ok(()) => {
                    self.releases.remove(i);
                }
                Err(reason) => {
                    error.get_or_insert_with(|| TakeoverError::failed(reason));
                }
            }
        }
        error.map_or(Ok(()), Err)
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

/// Sample a polyline by distance, keeping both long fast moves and short slow
/// moves continuous. The first move of a segment is at most four pixels along
/// the path, so toolkits see motion near the initial button press.
fn drag_samples(points: &[Point], duration: Duration) -> Vec<(Point, Duration)> {
    let distance = |a: Point, b: Point| {
        (f64::from(b.0) - f64::from(a.0)).hypot(f64::from(b.1) - f64::from(a.1))
    };
    let total: f64 = points.windows(2).map(|p| distance(p[0], p[1])).sum();
    if total == 0.0 {
        return vec![(points[0], duration)];
    }
    let mut samples = Vec::new();
    let mut traversed = 0.0;
    for pair in points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let len = distance(a, b);
        if len == 0.0 {
            continue;
        }
        let first = (4.0 / len).min(1.0);
        let count = ((len * (1.0 - first) / 16.0).ceil() as usize)
            .max((duration.as_secs_f64() * len * (1.0 - first) / total / 0.016).ceil() as usize);
        for step in 0..=count {
            let f = if count == 0 {
                1.0
            } else {
                first + (1.0 - first) * step as f64 / count as f64
            };
            let at = (
                (f64::from(a.0) + (f64::from(b.0) - f64::from(a.0)) * f).round() as i16,
                (f64::from(a.1) + (f64::from(b.1) - f64::from(a.1)) * f).round() as i16,
            );
            let time = duration.mul_f64(((traversed + len * f) / total).min(1.0));
            if samples.last().is_none_or(|&(prev, _)| prev != at) {
                samples.push((at, time));
            }
        }
        traversed += len;
    }
    samples
}

impl InputSession for X11Takeover {
    fn click(
        &mut self,
        x: f64,
        y: f64,
        opts: &ClickOpts,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        if !(1..=3).contains(&opts.count) || (opts.count > 1 && !opts.hold.is_zero()) {
            return Err(TakeoverError::failed(
                "click count must be 1–3; a hold takes exactly one click",
            ));
        }
        let point = self.root_point((x, y))?;
        let keys = pointer_keys(&self.server, opts.modifiers, &opts.keys)?;
        self.ready(!keys.is_empty())?;
        self.wait_for_pointer_window(point, Instant::now() + POINTER_WINDOW_WAIT, stop)?;
        self.move_pointer(point)?;
        let server = Arc::clone(&self.server);
        let feed = self.feed.clone();
        let mut held = Held::new(&server, &feed);
        for index in 0..opts.count {
            if index > 0 {
                wait_stop(CLICK_GAP, stop)?;
            }
            // Moving first can open a popup, so check the actual landing spot
            // again immediately before pressing the button.
            self.ready(index == 0 && !keys.is_empty())?;
            if index == 0 && !keys.is_empty() {
                check_pointer_target(&self.server, self.target.as_ref(), point)?;
                held.down_keys(&keys)?;
            }
            held.down_pointer(self.target.as_ref(), point, button_code(opts.button))?;
            wait_stop(opts.hold, stop)?;
            held.release_last()?;
        }
        held.release_all()
    }

    fn move_to(&mut self, x: f64, y: f64, stop: &mut StopCheck<'_>) -> Result<(), TakeoverError> {
        let point = self.root_point((x, y))?;
        self.ready(false)?;
        self.wait_for_pointer_window(point, Instant::now() + POINTER_WINDOW_WAIT, stop)?;
        self.move_pointer(point)
    }

    fn drag(
        &mut self,
        path: &[(f64, f64)],
        opts: &DragOpts,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        if path.len() < 2 {
            return Err(TakeoverError::failed("a drag needs at least two points"));
        }
        let points = path
            .iter()
            .map(|&point| self.root_point(point))
            .collect::<Result<Vec<_>, _>>()?;
        let duration = if opts.duration.is_zero() {
            Duration::from_millis(250)
        } else {
            opts.duration
        };
        let samples = drag_samples(&points, duration);
        let keys = pointer_keys(&self.server, opts.modifiers, &opts.keys)?;
        self.ready(!keys.is_empty())?;
        let deadline = Instant::now() + POINTER_WINDOW_WAIT;
        for point in std::iter::once(points[0]).chain(samples.iter().map(|&(point, _)| point)) {
            self.root_point((f64::from(point.0), f64::from(point.1)))?;
            self.wait_for_pointer_window(point, deadline, stop)?;
        }
        self.move_pointer(points[0])?;
        self.ready(!keys.is_empty())?;
        if !keys.is_empty() {
            check_pointer_target(&self.server, self.target.as_ref(), points[0])?;
        }
        let server = Arc::clone(&self.server);
        let feed = self.feed.clone();
        let mut held = Held::new(&server, &feed);
        held.down_keys(&keys)?;
        held.down_pointer(self.target.as_ref(), points[0], button_code(opts.button))?;
        let started = Instant::now();
        for (point, time) in samples {
            wait_stop(time.saturating_sub(started.elapsed()), stop)?;
            self.ready(false)?;
            self.move_pointer(point)?;
        }
        wait_stop(duration.saturating_sub(started.elapsed()), stop)?;
        held.release_all()
    }

    fn scroll(
        &mut self,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        modifiers: Modifiers,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        let notches = |delta| {
            scroll_notches(delta).ok_or_else(|| {
                TakeoverError::failed(
            "scroll delta must be finite and at most 273 wheel notches per axis; nothing was sent")
            })
        };
        let axes = [
            (notches(dy)?, if dy < 0.0 { 4 } else { 5 }),
            (notches(dx)?, if dx < 0.0 { 6 } else { 7 }),
        ];
        if axes.iter().all(|&(count, _)| count == 0) {
            return Err(TakeoverError::failed("scroll needs a nonzero delta"));
        }
        let point = self.root_point((x, y))?;
        let keys = pointer_keys(&self.server, modifiers, &[])?;
        self.ready(!keys.is_empty())?;
        self.wait_for_pointer_window(point, Instant::now() + POINTER_WINDOW_WAIT, stop)?;
        self.move_pointer(point)?;
        self.ready(!keys.is_empty())?;
        if !keys.is_empty() {
            check_pointer_target(&self.server, self.target.as_ref(), point)?;
        }
        let server = Arc::clone(&self.server);
        let feed = self.feed.clone();
        let mut held = Held::new(&server, &feed);
        held.down_keys(&keys)?;
        for (count, button) in axes {
            for _ in 0..count {
                self.ready(false)?;
                held.down_pointer(self.target.as_ref(), point, button)?;
                held.release_last()?;
            }
        }
        held.release_all()
    }

    fn key(
        &mut self,
        combo: &KeyCombo,
        hold: Duration,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        self.ready(true)?;
        let map = self.server.keymap().map_err(TakeoverError::failed)?;
        let keys = held_keys(&map, combo.modifiers, &[combo.key])?;
        wait_stop(Duration::ZERO, stop)?;
        let mut held = Held::new(&self.server, &self.feed);
        held.down_keys(&keys)?;
        wait_stop(if hold.is_zero() { KEY_HOLD } else { hold }, stop)?;
        held.release_all()
    }

    fn check_text(&mut self, text: &str) -> Result<(), TakeoverError> {
        self.text = None;
        if !text.is_empty() {
            // An explicit secure recipient is focused after keymap preflight.
            // Each actual stroke below still checks that exact recipient.
            self.ready(!crate::policy::has_secure_recipient::<AtspiRef>())?;
            self.text = Some(keymap::Prepared::new(&self.server, text, true)?);
        }
        Ok(())
    }

    fn type_text(&mut self, text: &str) -> Result<(), TakeoverError> {
        if text.is_empty() {
            return Ok(());
        }
        self.check_text(text)?;
        self.type_transaction(&mut |send| send(text))
    }

    fn type_transaction(&mut self, run: &mut TextTransaction<'_>) -> Result<(), TakeoverError> {
        let plan = self
            .text
            .take()
            .ok_or_else(|| TakeoverError::failed("X11 text was not prepared"))?;
        let server = Arc::clone(&self.server);
        let feed = self.feed.clone();
        plan.run(&server, &feed, |batch| {
            run(&mut |text| {
                batch.type_piece(&server, &feed, text, |stroke, map| {
                    self.ready(true)?;
                    match stroke {
                        keymap::Stroke::PrepareMap => Ok(()),
                        keymap::Stroke::Key(key, None) => self.type_stroke(key, map),
                        keymap::Stroke::Key(key, Some((target, symbol))) => {
                            keymap::tap_mapped(&server, &feed, key.keycode, target, symbol)
                        }
                    }
                })
            })
        })
    }

    fn keep_in_front(&mut self) {
        self.previous_active = None;
    }

    fn end(&mut self) -> Vec<String> {
        let Some(mut banner) = self.banner.take() else {
            return Vec::new();
        };
        banner.stop();
        if let Some(previous) = self.previous_active.take() {
            if self
                .server
                .active_window()
                .is_some_and(|w| self.target_owns(w))
            {
                if let Err(reason) = self.server.activate(previous) {
                    self.notes.push(format!(
                        "Could not put the previous window back in front: {reason}."
                    ));
                }
            }
        }
        if let (Some(before), Some(last)) = (self.previous_pointer, self.last_pointer) {
            let untouched = self.server.pointer().is_some_and(|now| {
                (i32::from(now.0) - i32::from(last.0)).abs() <= CURSOR_TOLERANCE
                    && (i32::from(now.1) - i32::from(last.1)).abs() <= CURSOR_TOLERANCE
            });
            if untouched {
                if let Err(reason) = guard::fake(&self.server, &self.feed, MOTION, 0, before) {
                    self.notes
                        .push(format!("Could not move the pointer back: {reason}."));
                }
            }
        }
        std::mem::take(&mut self.notes)
    }
}

impl Drop for X11Takeover {
    fn drop(&mut self) {
        self.end();
    }
}
