//! Screenshots as coordinate systems: `at: {x, y}` in a plan names a pixel of an
//! image the caller has looked at, and this table turns it into a screen point.

use std::collections::{HashMap, VecDeque};

use crate::backend::{DisplayInfo, Rect};

/// Keep at least two complete recordings (each up to 120 frames).
const MAX_FRAMES: usize = 256;
/// How much a window's size may differ from its size in the screenshot.
const SIZE_TOLERANCE: f64 = 1.0;

/// What a screenshot shows, or what a plan runs in.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum FrameTarget {
    /// Registry id of a window.
    Window(u32),
    /// A display id.
    Display(String),
}

#[derive(Clone, Debug)]
pub(crate) struct Frame {
    pub target: FrameTarget,
    /// Size of the image as the caller got it.
    pub width: u32,
    pub height: u32,
    /// The part of the screen it shows; `None` when unknown (not clickable).
    pub area: Option<Rect>,
    /// Where the window was at that moment, for a window whose position is known.
    pub window: Option<Rect>,
}

/// The `reason` of a step failure and its explanation.
pub(crate) type FrameError = (&'static str, String);

#[derive(Default)]
pub(crate) struct FrameTable {
    next: u32,
    order: VecDeque<u32>,
    entries: HashMap<u32, Frame>,
    layouts: HashMap<u32, Vec<DisplayInfo>>,
    /// The last screenshot of a whole target; a zoomed part does not count.
    latest: HashMap<FrameTarget, u32>,
}

pub(crate) fn format_frame(id: u32) -> String {
    super::handles::format('f', id)
}

/// Parses `f3` (also `F3` and `3`).
pub(crate) fn parse_frame(s: &str) -> Option<u32> {
    super::handles::parse(s, 'f')
}

impl FrameTable {
    /// Remembers a screenshot. `whole`: it shows its whole target, so it becomes
    /// the one that `at` without a frame refers to.
    pub fn add(&mut self, frame: Frame, whole: bool) -> u32 {
        self.next += 1;
        let id = self.next;
        if whole {
            self.latest.insert(frame.target.clone(), id);
        }
        self.entries.insert(id, frame);
        self.order.push_back(id);
        if self.order.len() > MAX_FRAMES {
            if let Some(old) = self.order.pop_front() {
                self.entries.remove(&old);
                self.layouts.remove(&old);
                self.latest.retain(|_, &mut latest| latest != old);
            }
        }
        id
    }

    pub(crate) fn remember_layout(&mut self, id: u32, displays: Vec<DisplayInfo>) {
        self.layouts.insert(id, displays);
    }

    pub(crate) fn layout(&self, id: Option<u32>, target: &FrameTarget) -> Option<&[DisplayInfo]> {
        let id = id.or_else(|| self.latest.get(target).copied())?;
        self.layouts.get(&id).map(Vec::as_slice)
    }

    pub fn invalidate(&mut self, target: &FrameTarget) {
        self.latest.remove(target);
        self.entries.retain(|_, frame| &frame.target != target);
        self.order.retain(|id| self.entries.contains_key(id));
        self.layouts.retain(|id, _| self.entries.contains_key(id));
    }

    /// The screenshot `at` refers to: `id`, or the last one of `target`.
    pub fn find(&self, id: Option<u32>, target: &FrameTarget) -> Result<&Frame, FrameError> {
        let frame = match id {
            Some(id) => self.entries.get(&id).ok_or_else(|| {
                (
                    "unknown_frame",
                    format!(
                        "{} is not a screenshot this server remembers; take a new one with desktop_screenshot",
                        format_frame(id)
                    ),
                )
            })?,
            None => self
                .latest
                .get(target)
                .and_then(|id| self.entries.get(id))
                .ok_or_else(|| {
                    (
                        "no_frame",
                        "a point needs a screenshot to refer to; call desktop_screenshot for this window or display first"
                            .to_string(),
                    )
                })?,
        };
        // A picture of a display is good for any window on it; a picture of
        // another window is a mistake.
        if matches!(frame.target, FrameTarget::Window(_)) && frame.target != *target {
            return Err((
                "wrong_window",
                "the screenshot shows another window than the one this step works in".to_string(),
            ));
        }
        Ok(frame)
    }

    /// The screen point of the pixel (`x`, `y`). `window` is where the target
    /// window is now: the point moves along with it, and a window whose size
    /// changed since the screenshot needs a new one.
    pub fn resolve(
        &self,
        id: Option<u32>,
        target: &FrameTarget,
        window: Option<Rect>,
        x: f64,
        y: f64,
    ) -> Result<(f64, f64), FrameError> {
        let frame = self.find(id, target)?;
        if !(x >= 0.0 && y >= 0.0 && x < f64::from(frame.width) && y < f64::from(frame.height)) {
            return Err((
                "outside_frame",
                format!(
                    "({x}, {y}) lies outside the screenshot, which is {}x{} pixels",
                    frame.width, frame.height
                ),
            ));
        }
        let Some(area) = frame.area else {
            return Err((
                "no_coordinates",
                "this desktop does not tell where the screenshot is on the screen, so its pixels cannot be clicked; use a screenshot of the display"
                    .to_string(),
            ));
        };
        let (mut dx, mut dy) = (0.0, 0.0);
        if let (Some(then), FrameTarget::Window(_)) = (frame.window, &frame.target) {
            let Some(now) = window else {
                return Err((
                    "stale_frame",
                    "the window has no position on the screen any more; take a new screenshot"
                        .to_string(),
                ));
            };
            if (now.width - then.width).abs() > SIZE_TOLERANCE
                || (now.height - then.height).abs() > SIZE_TOLERANCE
            {
                return Err((
                    "stale_frame",
                    format!(
                        "the window was {}x{} in the screenshot and is {}x{} now; take a new screenshot",
                        then.width, then.height, now.width, now.height
                    ),
                ));
            }
            (dx, dy) = (now.x - then.x, now.y - then.y);
        }
        // The middle of the pixel.
        Ok((
            area.x + dx + (x + 0.5) * area.width / f64::from(frame.width),
            area.y + dy + (y + 0.5) * area.height / f64::from(frame.height),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window_frame(width: u32, height: u32) -> Frame {
        Frame {
            target: FrameTarget::Window(1),
            width,
            height,
            area: Some(Rect::new(100.0, 50.0, 400.0, 200.0)),
            window: Some(Rect::new(100.0, 50.0, 400.0, 200.0)),
        }
    }

    #[test]
    fn a_pixel_becomes_a_screen_point_that_follows_the_window() {
        let mut table = FrameTable::default();
        let target = FrameTarget::Window(1);
        table.add(window_frame(200, 100), true);
        let here = Some(Rect::new(100.0, 50.0, 400.0, 200.0));
        assert_eq!(
            table.resolve(None, &target, here, 10.0, 0.0),
            Ok((121.0, 51.0))
        );
        let moved = Some(Rect::new(110.0, 40.0, 400.0, 200.0));
        assert_eq!(
            table.resolve(None, &target, moved, 10.0, 0.0),
            Ok((131.0, 41.0))
        );
        let resized = Some(Rect::new(100.0, 50.0, 500.0, 200.0));
        assert_eq!(
            table
                .resolve(None, &target, resized, 10.0, 0.0)
                .unwrap_err()
                .0,
            "stale_frame"
        );
        assert_eq!(
            table
                .resolve(None, &target, here, 200.0, 0.0)
                .unwrap_err()
                .0,
            "outside_frame"
        );
        assert_eq!(
            table
                .resolve(None, &target, here, f64::NAN, 0.0)
                .unwrap_err()
                .0,
            "outside_frame"
        );
    }

    #[test]
    fn a_zoomed_part_is_used_only_by_name() {
        let mut table = FrameTable::default();
        let target = FrameTarget::Window(1);
        let zoom = Frame {
            area: Some(Rect::new(200.0, 100.0, 20.0, 10.0)),
            ..window_frame(200, 100)
        };
        let id = table.add(zoom, false);
        let here = Some(Rect::new(100.0, 50.0, 400.0, 200.0));
        assert_eq!(
            table.resolve(None, &target, here, 0.0, 0.0).unwrap_err().0,
            "no_frame"
        );
        assert_eq!(
            table.resolve(Some(id), &target, here, 100.0, 50.0),
            Ok((210.05, 105.05))
        );
        assert_eq!(
            table
                .resolve(Some(id), &FrameTarget::Window(2), here, 0.0, 0.0)
                .unwrap_err()
                .0,
            "wrong_window"
        );
    }

    #[test]
    fn a_display_works_for_any_window_and_old_frames_are_forgotten() {
        let mut table = FrameTable::default();
        let display = Frame {
            target: FrameTarget::Display("1".into()),
            window: None,
            ..window_frame(400, 200)
        };
        let id = table.add(display.clone(), true);
        assert_eq!(
            table.resolve(Some(id), &FrameTarget::Window(9), None, 0.0, 0.0),
            Ok((100.5, 50.5))
        );
        for _ in 0..MAX_FRAMES {
            table.add(display.clone(), false);
        }
        assert_eq!(
            table.find(Some(id), &display.target).unwrap_err().0,
            "unknown_frame"
        );
        assert_eq!(table.find(None, &display.target).unwrap_err().0, "no_frame");
        assert_eq!(parse_frame("f12"), Some(12));
        assert_eq!(parse_frame("fx"), None);
    }
}
