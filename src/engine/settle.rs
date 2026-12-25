//! A read barrier after input, independent of the plan's condition polling.

use std::thread;
use std::time::{Duration, Instant};

use super::Engine;
use crate::backend::{Backend, ReadOpts, WindowInfo};

/// Apps apply input within a few frames. A longer reaction belongs in `expect`.
const QUIET: Duration = Duration::from_millis(60);
/// The gap between two equal reads, one display frame.
const FRAME: Duration = Duration::from_millis(17);

pub(super) struct Pending<E> {
    pub(super) since: Instant,
    pub(super) window: Option<WindowInfo<E>>,
}

impl<B: Backend> Engine<B> {
    pub(crate) fn settle_read(&self, stopped: &dyn Fn() -> bool) {
        // Concurrent first readers share the same barrier. Never keep a stale
        // request pending after its deadline, even when that read is cancelled.
        let mut slot = self.pending_read.lock().unwrap();
        let Some(pending) = slot.take() else { return };
        let native_ax = cfg!(target_os = "macos");
        let deadline = pending.since + Duration::from_millis(if native_ax { 1500 } else { 600 });
        if stopped() || Instant::now() >= deadline {
            return;
        }
        let active;
        let window = if let Some(window) = pending.window.as_ref() {
            Some(window)
        } else {
            active = self.backend.keyboard_window().ok().flatten();
            active.as_ref()
        };
        if native_ax {
            let mut quiet_since = pending.since;
            while !stopped() && Instant::now() < deadline {
                let wait = (quiet_since + QUIET)
                    .min(deadline).saturating_duration_since(Instant::now());
                let cursor = window.and_then(|w| self.backend.event_cursor(&w.element));
                if let (Some(window), Some(cursor)) = (window, cursor) {
                    if self.backend.wait_for_event(&window.element, cursor, wait) {
                        if self.backend.event_cursor(&window.element) != Some(cursor) {
                            quiet_since = Instant::now();
                            continue;
                        }
                        if !wait.is_zero() && Instant::now() < quiet_since + QUIET {
                            continue;
                        }
                        break;
                    }
                }
                thread::sleep(wait);
                break;
            }
            return;
        }
        let stamp = || {
            let focused = self.backend.keyboard_window().ok().flatten().map(|w| w.element);
            let root = window.and_then(|w| {
                let info = self.read_node(&w.element, ReadOpts::IDENTITY).ok()?;
                let children = self.backend.children(&w.element, 0).ok()?.total;
                let geometry = self.backend.window_states(&[w]).into_iter().next();
                Some((info.role, info.name, info.states.focused, children, geometry))
            });
            (focused, root)
        };
        let since_input = pending.since.elapsed();
        if since_input >= 3 * QUIET {
            return;
        }
        thread::sleep((QUIET - FRAME).saturating_sub(since_input));
        let mut previous = stamp();
        loop {
            let wait = deadline.saturating_duration_since(Instant::now()).min(FRAME);
            if stopped() || wait.is_zero() {
                return;
            }
            thread::sleep(wait);
            if stopped() || Instant::now() >= deadline {
                return;
            }
            let current = stamp();
            if previous == current {
                return;
            }
            previous = current;
        }
    }
}
