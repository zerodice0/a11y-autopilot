//! Detect cursor movement and seat activity outside our own emulation.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::backend::{InputGuard, Interruption};

use super::{idle::Idle, kwin, pointer, same_point};

type Point = (f64, f64);

pub(super) enum Observer {
    KWin(kwin::KWin),
    Umbriel(pointer::Pointer),
}

#[derive(Default, Clone)]
pub(in crate::backend::linux) struct Activity(Arc<Mutex<Option<Watch>>>);

struct Watch {
    control: bool,
    observer: Option<Observer>,
    idle: Option<Idle>,
    idle_unavailable: Option<String>,
    idle_after: Instant,
    quiet: bool,
    expected: Option<Point>,
    grace: Instant,
    next_poll: Instant,
    intervened: bool,
}

impl Activity {
    pub(super) fn control(
        &self,
        observer: Option<Observer>,
    ) -> Result<ControlGuard, String> {
        let mut idle = Idle::open()?;
        idle.resume()?;
        self.arm_watch(observer, Ok(idle), None, true);
        Ok(ControlGuard(self.clone()))
    }

    pub(super) fn controlling(&self) -> bool {
        self.0.lock().unwrap().as_ref().is_some_and(|watch| watch.control)
    }

    pub(super) fn arm(
        &self,
        observer: Option<Observer>,
        idle: Result<Idle, String>,
        known: Option<Point>,
    ) -> Option<Point> {
        self.arm_watch(observer, idle, known, false)
    }

    fn arm_watch(
        &self,
        observer: Option<Observer>,
        idle: Result<Idle, String>,
        known: Option<Point>,
        control: bool,
    ) -> Option<Point> {
        let now = Instant::now();
        let (idle, idle_unavailable) = match idle {
            Ok(idle) => (Some(idle), None),
            Err(error) => (None, Some(error)),
        };
        let mut watch = Watch {
            control,
            observer,
            idle,
            idle_unavailable,
            idle_after: now,
            quiet: false,
            expected: known,
            grace: now,
            next_poll: now,
            intervened: false,
        };
        let point = known.or_else(|| watch.position());
        watch.expected = point;
        *self.0.lock().unwrap() = Some(watch);
        point
    }

    pub(super) fn expect(&self, point: Point) {
        if let Some(watch) = self.0.lock().unwrap().as_mut() {
            watch.expected = Some(point);
            // Cursor capture reports after the compositor updates its cursor plane.
            watch.grace = if matches!(watch.observer, Some(Observer::Umbriel(_))) {
                Instant::now() + Duration::from_millis(30)
            } else {
                Instant::now()
            };
        }
    }

    pub(super) fn position(&self) -> Option<Point> {
        self.0.lock().unwrap().as_mut()?.position()
    }

    pub(super) fn confirm_cursor_restore(&self, point: Point, deadline: Instant) -> bool {
        let mut slot = self.0.lock().unwrap();
        match slot.as_mut().and_then(|watch| watch.observer.as_mut()) {
            Some(Observer::Umbriel(pointer)) => pointer.wait_for(point, deadline),
            _ => false,
        }
    }

    pub(super) fn observe(&self, position: Option<Point>) -> bool {
        self.0
            .lock()
            .unwrap()
            .as_mut()
            .is_some_and(|watch| watch.observe(position))
    }

    /// A nested transaction shares the outer pause. Only the outer transaction
    /// can rearm, once all sends and held-key releases have been acknowledged.
    pub(super) fn quiet(&self) -> (bool, Option<Quiet>) {
        let mut slot = self.0.lock().unwrap();
        let Some(watch) = slot.as_mut() else {
            return (true, None);
        };
        if watch.intervened {
            return (false, None);
        }
        if watch.quiet {
            return (true, None);
        }
        watch.resume_idle(Instant::now());
        let Some(idle) = watch.idle.as_mut() else {
            return (!watch.control, None);
        };
        let result = if idle.active() {
            match idle.suspend() {
                Ok(intervened) => Some(intervened),
                Err(error) => watch.reconnect_idle(error, || {
                    let mut idle = Idle::open()?;
                    idle.resume()?;
                    let intervened = idle.suspend()?;
                    Ok((idle, intervened))
                }),
            }
        } else {
            Some(false)
        };
        match result {
            Some(true) => {
                watch.intervened = true;
                (false, None)
            }
            Some(false) => {
                watch.quiet = true;
                (true, Some(Quiet(self.clone())))
            }
            None => (!watch.control, None),
        }
    }

    pub(super) fn start_idle(&self) {
        if let Some(watch) = self.0.lock().unwrap().as_mut() {
            watch.resume_idle(Instant::now());
        }
    }

    /// An input method can replay our keys through a second virtual device.
    /// Keep the idle subscription suspended, but leave pointer checks on.
    pub(super) fn defer_idle_until(&self, until: Instant) {
        if let Some(watch) = self.0.lock().unwrap().as_mut() {
            watch.idle_after = watch.idle_after.max(until);
        }
    }

    pub(super) fn disarm(&self) {
        let mut watch = self.0.lock().unwrap();
        if watch.as_ref().is_some_and(|watch| !watch.control) {
            watch.take();
        }
    }

    pub(super) fn interruption(&self) -> Option<Interruption> {
        let mut slot = self.0.lock().unwrap();
        let watch = slot.as_mut()?;
        let now = Instant::now();
        watch.resume_idle(now);
        if let Some(idle) = watch.idle.as_mut().filter(|idle| idle.active()) {
            match idle.poll() {
                Ok(resumed) => watch.intervened |= resumed,
                Err(error) => watch.rearm_idle(error),
            }
        }
        if !watch.intervened && now >= watch.next_poll {
            watch.next_poll = now + Duration::from_millis(50);
            let point = watch.position();
            watch.observe(point);
        }
        if watch.control && watch.idle.is_none() {
            Some(Interruption::UserIntervened)
        } else if watch.intervened {
            // Both guards read the same latch. It must have the same meaning
            // regardless of which one first observes the input.
            Some(if watch.control { Interruption::UserAbort } else { Interruption::UserIntervened })
        } else {
            None
        }
    }
}

pub(super) struct ControlGuard(Activity);

impl InputGuard for ControlGuard {
    fn can_watch_held(&self) -> bool {
        self.0 .0.lock().unwrap().as_ref().is_some_and(|watch| watch.idle.is_some())
    }

    fn poll(&mut self) -> Option<Interruption> {
        self.0.interruption().filter(|&event| event == Interruption::UserAbort)
    }

    fn warnings(&self) -> Vec<String> {
        vec!["On this Wayland desktop, any user input ends control instead of pressing Escape twice.".into()]
    }
}

impl Drop for ControlGuard {
    fn drop(&mut self) {
        self.0 .0.lock().unwrap().take();
    }
}

pub(super) struct Quiet(Activity);

impl Quiet {
    pub fn finish(self, acknowledged: bool) {
        if let Some(watch) = self.0 .0.lock().unwrap().as_mut() {
            watch.quiet = false;
            if acknowledged {
                watch.resume_idle(Instant::now());
            } else {
                // Do not rearm while an unacknowledged input may still be queued.
                watch.idle = None;
                watch.idle_unavailable =
                    Some("could not confirm it is safe to rearm after automatic input".into());
            }
        }
    }
}

impl Watch {
    fn reconnect_idle<T>(
        &mut self,
        error: String,
        reconnect: impl FnOnce() -> Result<(Idle, T), String>,
    ) -> Option<T> {
        self.idle = None;
        match reconnect() {
            Ok((idle, result)) => {
                self.idle = Some(idle);
                self.idle_unavailable = None;
                Some(result)
            }
            Err(retry) => {
                self.idle_unavailable = Some(format!("{error}; reconnecting failed: {retry}"));
                None
            }
        }
    }

    fn resume_idle(&mut self, now: Instant) {
        if !self.quiet && !self.intervened && now >= self.idle_after {
            if let Some(Err(error)) = self.idle.as_mut().map(Idle::resume) {
                self.rearm_idle(error);
            }
        }
    }

    fn rearm_idle(&mut self, error: String) {
        self.reconnect_idle(error, || {
            let mut idle = Idle::open()?;
            idle.resume()?;
            Ok((idle, ()))
        });
    }

    fn position(&mut self) -> Option<Point> {
        match self.observer.as_mut()? {
            Observer::KWin(kwin) => kwin.snapshot().ok()?.pointer,
            Observer::Umbriel(pointer) => pointer.sample().ok()?,
        }
    }

    fn observe(&mut self, point: Option<Point>) -> bool {
        if let Some(point) = point {
            if let Some(expected) = self.expected {
                if same_point(point, expected) {
                    self.grace = Instant::now();
                } else if Instant::now() >= self.grace {
                    self.intervened = true;
                }
            } else {
                self.expected = Some(point);
            }
        }
        self.intervened
    }
}

impl InputGuard for Activity {
    fn can_watch_held(&self) -> bool {
        self.0.lock().unwrap().as_ref().is_some_and(|watch| {
            watch.idle.is_some() && watch.observer.is_some()
        })
    }

    fn poll(&mut self) -> Option<Interruption> {
        self.interruption()
    }

    fn warnings(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|watch| watch.idle_unavailable.as_ref())
            .map(|error| {
                format!("Wayland key and stationary-click interruption is unavailable: {error}")
            })
            .into_iter()
            .collect()
    }
}
