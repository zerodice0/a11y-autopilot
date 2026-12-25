use super::*;
use crate::backend::takeover::{Button, GestureKey};
use crate::engine::plan::{GestureMove, GestureStep};
use crate::engine::{Screenshot, DEFAULT_IMAGE_SIZE};
use crate::keys::Modifiers;
use crate::lock::LockGuard;

const TICK: Duration = Duration::from_millis(20);
const MAX_DURATION: Duration = Duration::from_secs(120);

#[derive(Clone, Debug)]
pub(crate) struct GestureScreenshot {
    pub name: Option<String>,
    pub shot: Screenshot,
}

struct Motion {
    bounds: Rect,
    position: Option<(f64, f64)>,
    primary: Option<Button>,
    held_buttons: Vec<Button>,
    held_keys: Vec<GestureKey>,
}

impl Motion {
    fn new(bounds: Rect) -> Self {
        Self {
            bounds,
            position: None,
            primary: None,
            held_buttons: Vec::new(),
            held_keys: Vec::new(),
        }
    }
}

fn checked_frame<B: Backend>(backend: &B, win: &WindowInfo<B::Element>) -> Result<Rect, Flow> {
    let state = backend.window_states(&[win]);
    let state = state.first().ok_or_else(|| fail("window_closed", "the gesture window closed"))?;
    let frame = state.frame.filter(Rect::is_usable).ok_or_else(|| {
        fail("window_unavailable", "the gesture window closed or its geometry cannot be verified")
    })?;
    if state.minimized || !state.focused {
        return Err(fail("focus_lost", "the gesture window lost focus"));
    }
    Ok(frame)
}

fn same_frame<B: Backend>(backend: &B, win: &WindowInfo<B::Element>, original: Rect) -> Result<(), Flow> {
    if checked_frame(backend, win)? != original {
        return Err(fail("stale_frame", "the gesture window moved or resized"));
    }
    Ok(())
}

fn interruption_reason(interruption: Interruption) -> StopReason {
    match interruption {
        Interruption::UserIntervened => StopReason::UserIntervened,
        Interruption::UserAbort => StopReason::UserAbort,
    }
}

fn monitor(guard: &mut dyn InputGuard, session: &mut dyn InputSession) -> Result<(), Flow> {
    if let Some(interruption) = guard.poll() {
        return Err(Flow::Stop(interruption_reason(interruption)));
    }
    if !guard.can_watch_held() {
        return Err(fail("takeover_unavailable", "cannot monitor user input during a held gesture"));
    }
    session.gesture_check().map_err(|err| {
        if err.kind == TakeoverErrorKind::Stopped {
            // The native check can see input after the preceding poll. Recover
            // the latched reason instead of guessing which event stopped it.
            Flow::Stop(guard.poll().map_or(StopReason::UserIntervened, interruption_reason))
        } else {
            takeover_flow(&err, "gesture")
        }
    })
}

fn flow_error(flow: Flow) -> ToolError {
    match flow {
        Flow::Stop(reason) => ToolError::new(reason.as_str(), "the gesture was interrupted"),
        Flow::Fail(err) => ToolError::new(err.reason, err.detail.unwrap_or_else(|| err.reason.into())),
    }
}

impl<B: Backend> Engine<B> {
    pub(super) fn inline_gesture(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        steps: &[GestureStep],
    ) -> Result<(), Flow> {
        self.check_takeover_allowed()?;
        ctx.current.window()?;
        self.check_stop(ctx)?;
        ctx.end_sessions();
        if !ctx.idle.quiet.is_zero() {
            self.wait_for_idle(ctx)?;
        }
        let (_, window) = ctx.current.window()?;
        ctx.takeover.start(|| self.backend.begin_gesture(window))?;
        let deadline = Instant::now() + MAX_DURATION;
        let bounds = checked_frame(self.backend(), window).inspect_err(|_| ctx.end_sessions())?;
        let mut motion = Motion::new(bounds);
        ctx.guard.set_held(true);
        let result = self.gesture_steps(ctx, &mut motion, steps, deadline);
        let released = ctx.takeover.active().gesture_release();
        ctx.guard.set_held(false);
        if ctx.show_cursor && !motion.held_buttons.is_empty() {
            self.overlay.cancel_cursor();
        }
        ctx.end_sessions();
        if let (Err(_), Err(error)) = (&result, &released) {
            ctx.warnings.push(error.message.clone());
        }
        result.and_then(|()| released.map_err(|err| takeover_flow(&err, "releasing gesture")))
    }

    fn gesture_check(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        motion: &Motion,
        deadline: Instant,
    ) -> Result<(), Flow> {
        self.check_stop(ctx)?;
        if Instant::now() >= deadline {
            return Err(fail("duration_elapsed", "the gesture reached its 120 second limit"));
        }
        same_frame(self.backend(), ctx.current.window()?.1, motion.bounds)?;
        monitor(ctx.guard.as_mut(), ctx.takeover.active())
    }

    fn gesture_target(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        point: &Point,
    ) -> Result<((f64, f64), Option<f64>), Flow> {
        match point {
            Point::Element(target) => {
                let (el, info) = self.resolve_verified(ctx, target, ReadOpts::IDENTITY)?;
                check_enabled(&el, &info)?;
                check_not_secure(&el, &info)?;
                let rect = self.backend.frame(ctx.current.window()?.1, &el.element)
                    .map_err(|err| backend_flow(err, &el.label))?
                    .filter(Rect::is_usable)
                    .ok_or_else(|| fail("offscreen", "the gesture element has no usable bounds"))?;
                Ok((rect.center(), Some(rect.height)))
            }
            Point::Pixel(pixel) => self.resolve_point(ctx, &PreparedPoint::Pixel(pixel), &mut None)
                .map(|point| (point, None)),
        }
    }

    fn gesture_pause(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        motion: &Motion,
        until: Instant,
        deadline: Instant,
    ) -> Result<(), Flow> {
        loop {
            self.gesture_check(ctx, motion, deadline)?;
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            thread::sleep(left.min(TICK));
        }
    }

    fn gesture_move(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        motion: &mut Motion,
        to: (f64, f64),
        duration: Duration,
        deadline: Instant,
    ) -> Result<(), Flow> {
        if !motion.bounds.contains(to.0, to.1) {
            return Err(fail("offscreen", "the gesture point is outside the held window"));
        }
        let from = motion.position.unwrap_or(to);
        let travel = (to.0 - from.0).hypot(to.1 - from.1);
        // A few small initial moves let app toolkits recognize a held drag.
        let samples = (travel / 12.0).ceil().max(duration.as_secs_f64() / 0.020).clamp(1.0, 3000.0) as u32;
        let start = Instant::now();
        for i in 1..=samples {
            let t = f64::from(i) / f64::from(samples);
            let point = (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
            self.gesture_pause(ctx, motion, start + duration.mul_f64(t), deadline)?;
            ctx.with_input(Route::Takeover, |session, stop| session.gesture_move(point.0, point.1, stop))?;
        }
        motion.position = Some(to);
        ctx.last_input = Some(Instant::now());
        if ctx.show_cursor {
            self.gesture_cursor(motion, deadline);
        }
        Ok(())
    }

    fn gesture_cursor(&self, motion: &Motion, deadline: Instant) {
        if let Some(point) = motion.position {
            if motion.held_buttons.is_empty() {
                self.overlay.cursor(point, 0);
            } else {
                self.overlay.hold_cursor(point, deadline.saturating_duration_since(Instant::now()));
            }
        }
    }

    fn gesture_button(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        motion: &mut Motion,
        button: Button,
        down: bool,
        deadline: Instant,
    ) -> Result<(), Flow> {
        if motion.held_buttons.contains(&button) == down {
            return Err(fail("invalid_gesture", if down { "the button is already held" } else { "the button is not held" }));
        }
        ctx.with_input(Route::Takeover, |session, stop| session.gesture_button(button, down, stop))?;
        if down {
            motion.held_buttons.push(button);
        } else {
            motion.held_buttons.retain(|held| *held != button);
            if motion.primary == Some(button) {
                motion.primary = None;
            }
        }
        ctx.last_input = Some(Instant::now());
        if ctx.show_cursor {
            if !down && motion.held_buttons.is_empty() {
                if let Some(point) = motion.position {
                    self.overlay.release_cursor(point);
                }
            } else {
                self.gesture_cursor(motion, deadline);
            }
        }
        Ok(())
    }

    fn gesture_steps(
        &self,
        ctx: &mut RunCtx<'_, B::Element>,
        motion: &mut Motion,
        steps: &[GestureStep],
        deadline: Instant,
    ) -> Result<(), Flow> {
        for step in steps {
            self.gesture_check(ctx, motion, deadline)?;
            match step {
                GestureStep::Down(point, button) => {
                    if motion.primary.is_some() {
                        return Err(fail("invalid_gesture", "use up before another down"));
                    }
                    let (to, _) = self.gesture_target(ctx, point)?;
                    self.gesture_move(ctx, motion, to, Duration::ZERO, deadline)?;
                    self.gesture_button(ctx, motion, *button, true, deadline)?;
                    motion.primary = Some(*button);
                }
                GestureStep::Move(movement, duration) => {
                    let to = match movement {
                        GestureMove::Absolute(point) => self.gesture_target(ctx, point)?.0,
                        GestureMove::Relative(dx, dy) => {
                            let from = motion.position.ok_or_else(|| fail("invalid_gesture", "position the pointer before relative motion"))?;
                            (from.0 + dx, from.1 + dy)
                        }
                    };
                    self.gesture_move(ctx, motion, to, *duration, deadline)?;
                }
                GestureStep::Key(key, down) => {
                    if motion.held_keys.contains(key) == *down {
                        return Err(fail("invalid_gesture", if *down { "the key is already held" } else { "the key is not held" }));
                    }
                    ctx.with_input(Route::Takeover, |session, _| session.gesture_key(*key, *down))?;
                    ctx.last_input = Some(Instant::now());
                    if *down { motion.held_keys.push(*key); } else { motion.held_keys.retain(|held| held != key); }
                }
                GestureStep::Button(button, down) => self.gesture_button(ctx, motion, *button, *down, deadline)?,
                GestureStep::Scroll(point, dx, dy, pages) => {
                    let (to, height) = self.gesture_target(ctx, point)?;
                    let dy = pages.map_or(*dy, |pages| pages * height.unwrap_or(motion.bounds.height));
                    if !dy.is_finite() {
                        return Err(fail("invalid_gesture", "the page scroll delta is too large"));
                    }
                    self.gesture_move(ctx, motion, to, Duration::ZERO, deadline)?;
                    ctx.with_input(Route::Takeover, |session, stop| session.scroll(to.0, to.1, *dx, dy, Modifiers::default(), stop))?;
                }
                GestureStep::Wait(duration) => self.gesture_pause(ctx, motion, Instant::now() + *duration, deadline)?,
                GestureStep::Screenshot(name) => {
                    self.gesture_pause(ctx, motion, Instant::now() + TICK, deadline)?;
                    let (id, win) = ctx.current.window()?;
                    let shot = self.capture_window(id, win, None, DEFAULT_IMAGE_SIZE, true).map_err(tool_flow)?;
                    self.gesture_check(ctx, motion, deadline)?;
                    ctx.screenshots.push(GestureScreenshot { name: name.clone(), shot });
                }
                GestureStep::Up => {
                    let button = motion.primary.ok_or_else(|| fail("invalid_gesture", "up needs an earlier down"))?;
                    self.gesture_button(ctx, motion, button, false, deadline)?;
                }
            }
        }
        self.gesture_check(ctx, motion, deadline)
    }
}

pub(crate) struct ActiveGesture<B: Backend> {
    current: Current<B::Element>,
    backend: Arc<B>,
    motion: Motion,
    // Drop the native session before its guard, recovery child and lock.
    takeover: SessionSlot,
    guard: Box<dyn InputGuard>,
    _power: Option<Box<dyn Send>>,
    _releases: crate::release_guard::Guard,
    _lock: Option<LockGuard>,
    cursor: Option<Arc<crate::overlay::Overlay<B>>>,
    deadline: Instant,
}

impl<B: Backend> ActiveGesture<B> {
    pub(crate) fn start(
        engine: &Engine<B>,
        window: &WindowRef,
        lock: Option<LockGuard>,
        control: Option<&LockGuard>,
        cancel: &CancelToken,
        show_cursor: bool,
    ) -> Result<Self, ToolError> {
        let (id, win) = match window {
            WindowRef::Id(id) => engine.resolve_window(id)?,
            WindowRef::App(app) => engine.resolve_app_window(app)?,
            WindowRef::Display(_) => return Err(ToolError::new("invalid_arguments", "gestures require a window")),
        };
        let power = engine.backend.operation_power_hold();
        engine.backend.prepare_app(&win.app);
        let mut guard = engine.backend.input_guard(Some(&win.app));
        if let Some(reason) = poll_stop(cancel, guard.as_mut()) {
            return Err(flow_error(Flow::Stop(reason)));
        }
        let fd = lock.as_ref().or(control).expect("gesture holds an input lease").raw_fd();
        let releases = crate::release_guard::install(fd);
        let mut takeover = SessionSlot::NotStarted;
        takeover.start(|| engine.backend.begin_gesture(&win)).map_err(flow_error)?;
        guard.set_held(true);
        let bounds = checked_frame(engine.backend(), &win).and_then(|bounds| {
            monitor(guard.as_mut(), takeover.active())?;
            Ok(bounds)
        }).map_err(|error| flow_error(error).with_warnings(takeover.finish()))?;
        Ok(Self {
            current: Current::Window(id, win),
            backend: Arc::clone(&engine.backend),
            motion: Motion::new(bounds),
            takeover,
            guard,
            _power: power,
            _releases: releases,
            _lock: lock,
            cursor: engine.overlay.cursor_requested(show_cursor).then(|| Arc::clone(&engine.overlay)),
            deadline: Instant::now() + MAX_DURATION,
        })
    }

    pub(crate) fn check(&mut self) -> Result<(), ToolError> {
        if Instant::now() >= self.deadline {
            return Err(ToolError::new("duration_elapsed", "the gesture reached its 120 second limit"));
        }
        let (_, window) = self.current.window().map_err(flow_error)?;
        same_frame(&*self.backend, window, self.motion.bounds).map_err(flow_error)?;
        monitor(self.guard.as_mut(), self.takeover.active()).map_err(flow_error)
    }

    pub(crate) fn advance(
        &mut self,
        engine: &Engine<B>,
        steps: &[GestureStep],
        screenshot: bool,
        cancel: &CancelToken,
    ) -> Result<(Vec<GestureScreenshot>, Vec<String>), ToolError> {
        let guard = std::mem::replace(&mut self.guard, Box::new(crate::backend::NoGuard));
        let mut ctx = RunCtx::new(self.current.clone(), cancel, guard, false, engine.cfg.default_settle);
        ctx.show_cursor = self.cursor.is_some();
        ctx.takeover = std::mem::replace(&mut self.takeover, SessionSlot::NotStarted);
        let result = engine.gesture_steps(&mut ctx, &mut self.motion, steps, self.deadline).and_then(|()| {
            if screenshot {
                engine.gesture_steps(&mut ctx, &mut self.motion, &[GestureStep::Screenshot(None)], self.deadline)?;
            }
            Ok(())
        });
        self.takeover = ctx.takeover;
        self.guard = ctx.guard;
        match result {
            Ok(()) => Ok((ctx.screenshots, ctx.warnings)),
            Err(error) => Err(flow_error(error).with_warnings(ctx.warnings)),
        }
    }

    pub(crate) fn finish(mut self) -> Vec<String> {
        self.takeover.finish()
    }
}

impl<B: Backend> Drop for ActiveGesture<B> {
    fn drop(&mut self) {
        if let Some(cursor) = &self.cursor {
            cursor.cancel_cursor();
        }
    }
}
