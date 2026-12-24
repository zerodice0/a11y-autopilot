//! Screen captures and their coordinate frames.

use super::find::WindowFilter;
use super::frames::{format_frame, Frame, FrameError, FrameTable, FrameTarget};
use super::refs::format_window_id;
use super::{Engine, Screenshot, ToolError, DEFAULT_IMAGE_SIZE};
use crate::backend::{Backend, CaptureRequest, CaptureTarget, DisplayInfo, Rect, WindowInfo};

#[derive(Clone, Copy)]
pub(crate) struct FramePoint {
    pub x: f64,
    pub y: f64,
    pub frame: Option<u32>,
}

#[derive(Clone, Copy)]
pub(crate) struct FrameRegion {
    pub origin: FramePoint,
    pub width: f64,
    pub height: f64,
}

impl<B: Backend> Engine<B> {
    pub(crate) fn resolve_display(&self, id: &str) -> Result<DisplayInfo, ToolError> {
        let displays = self.backend.displays()?;
        if id != "active" {
            return displays.into_iter().find(|d| d.id == id).ok_or_else(|| {
                ToolError::new(
                    "unknown_display",
                    format!("display {id:?} is not connected; see desktop_info"),
                )
            });
        }
        if displays.len() <= 1 {
            return displays.into_iter().next().ok_or_else(|| {
                ToolError::new("no_display", "no display is available; check desktop_info")
            });
        }
        let focus = self
            .find_windows(&WindowFilter::default())
            .ok()
            .and_then(|windows| {
                let refs: Vec<_> = windows.iter().map(|(_, w)| w).collect();
                self.backend
                    .window_states(&refs)
                    .into_iter()
                    .find(|w| w.focused)
                    .and_then(|w| w.frame)
            });
        let pick = focus
            .and_then(|r| {
                let (x, y) = r.center();
                displays.iter().position(|d| d.bounds.contains(x, y))
            })
            .or_else(|| displays.iter().position(|d| d.primary))
            .unwrap_or(0);
        displays.into_iter().nth(pick).ok_or_else(|| {
            ToolError::new("no_display", "no display is available; check desktop_info")
        })
    }

    /// Captures a window at the default output size.
    pub fn screenshot(&self, window: &str) -> Result<Screenshot, ToolError> {
        let (id, win) = self.resolve_window(window)?;
        self.capture_window(id, &win, None, DEFAULT_IMAGE_SIZE)
    }

    pub(crate) fn capture_window(
        &self,
        id: u32,
        win: &WindowInfo<B::Element>,
        region: Option<FrameRegion>,
        max_size: (u32, u32),
    ) -> Result<Screenshot, ToolError> {
        let frame = self.window_frame(win);
        self.capture_frame(
            CaptureTarget::Window(win),
            FrameTarget::Window(id),
            frame,
            format!("window {} {:?}", format_window_id(id), win.title),
            region,
            max_size,
        )
    }

    pub(crate) fn capture_display(
        &self,
        id: &str,
        region: Option<FrameRegion>,
        max_size: (u32, u32),
    ) -> Result<Screenshot, ToolError> {
        // An explicit display frame pins the physical display even if focus has
        // moved since it was captured with `display: "active"`.
        let frame_display = if id == "active" {
            region.and_then(|r| r.origin.frame).and_then(|id| {
                let probe = FrameTarget::Display(String::new());
                let table = self.frames.lock().unwrap();
                table
                    .find(Some(id), &probe)
                    .ok()
                    .and_then(|f| match &f.target {
                        FrameTarget::Display(d) => Some(d.clone()),
                        FrameTarget::Window(_) => None,
                    })
            })
        } else {
            None
        };
        let display = self.resolve_display(frame_display.as_deref().unwrap_or(id))?;
        self.capture_frame(
            CaptureTarget::Display(&display),
            FrameTarget::Display(display.id.clone()),
            None,
            format!("display {} {:?}", display.id, display.name),
            region,
            max_size,
        )
    }

    pub(crate) fn resolve_window_point(
        &self,
        id: u32,
        win: &WindowInfo<B::Element>,
        p: FramePoint,
    ) -> Result<(f64, f64), ToolError> {
        let frame = self.window_frame(win);
        self.frames
            .lock()
            .unwrap()
            .resolve(p.frame, &FrameTarget::Window(id), frame, p.x, p.y)
            .map_err(|(reason, detail)| ToolError::new(reason, detail))
    }

    fn window_frame(&self, win: &WindowInfo<B::Element>) -> Option<Rect> {
        self.backend
            .window_states(&[win])
            .first()
            .and_then(|s| s.frame)
    }

    fn capture_frame(
        &self,
        target: CaptureTarget<'_, B::Element>,
        frame_target: FrameTarget,
        window: Option<Rect>,
        label: String,
        region: Option<FrameRegion>,
        max_size: (u32, u32),
    ) -> Result<Screenshot, ToolError> {
        let screen_rect = region
            .map(|r| {
                map_region(&self.frames.lock().unwrap(), &frame_target, window, r)
                    .map_err(|(reason, detail)| ToolError::new(reason, detail))
            })
            .transpose()?;
        let shot = {
            let _hidden = self
                .overlay
                .hide()
                .map_err(|e| ToolError::new("overlay_unavailable", e))?;
            self.backend.capture(&CaptureRequest {
                target,
                region: screen_rect,
                max_size,
            })?
        };
        let pixels = shot.pixels.fit(max_size.0, max_size.1);
        let png = pixels
            .to_png()
            .map_err(|m| ToolError::new("backend_error", m))?;
        let area = shot.area.filter(Rect::is_usable);
        let frame = self.frames.lock().unwrap().add(
            Frame {
                target: frame_target,
                width: pixels.width,
                height: pixels.height,
                area,
                window,
            },
            region.is_none(),
        );
        let mut note = shot.note;
        if area.is_none() {
            let text = "The desktop did not report screen coordinates for this image; its frame cannot be used with at or region.";
            if let Some(note) = &mut note {
                note.push(' ');
                note.push_str(text);
            } else {
                note = Some(text.to_owned());
            }
        }
        Ok(Screenshot {
            png,
            frame: format_frame(frame),
            width: pixels.width,
            height: pixels.height,
            target: label,
            note,
        })
    }
}

fn map_region(
    table: &FrameTable,
    target: &FrameTarget,
    window: Option<Rect>,
    region: FrameRegion,
) -> Result<Rect, FrameError> {
    let p = region.origin;
    let frame = table.find(p.frame, target)?;
    if matches!(target, FrameTarget::Display(_)) && frame.target != *target {
        return Err((
            "wrong_display",
            "the screenshot is of a different display; use its display id or take a new screenshot"
                .to_owned(),
        ));
    }
    if !(p.x >= 0.0
        && p.y >= 0.0
        && region.width > 0.0
        && region.height > 0.0
        && p.x + region.width <= f64::from(frame.width)
        && p.y + region.height <= f64::from(frame.height))
    {
        return Err((
            "outside_frame",
            format!(
                "region must fit within the screenshot ({}x{} pixels)",
                frame.width, frame.height
            ),
        ));
    }
    let (x, y) = table.resolve(p.frame, target, window, p.x, p.y)?;
    let area = frame.area.expect("a resolved point has screen coordinates");
    let sx = area.width / f64::from(frame.width);
    let sy = area.height / f64::from(frame.height);
    // `resolve` returns the pixel center; cropping starts at its edge.
    Ok(Rect::new(
        x - sx / 2.0,
        y - sy / 2.0,
        region.width * sx,
        region.height * sy,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_follows_a_moved_window_and_maps_pixel_edges_at_the_image_boundary() {
        let mut table = FrameTable::default();
        let target = FrameTarget::Window(1);
        let original = Rect::new(100.0, 30.0, 60.0, 40.0);
        let id = table.add(
            Frame {
                target: target.clone(),
                width: 30,
                height: 10,
                area: Some(original),
                window: Some(original),
            },
            true,
        );
        let window = Some(Rect::new(50.0, 80.0, 60.0, 40.0));
        let origin = FramePoint {
            x: 20.0,
            y: 5.0,
            frame: Some(id),
        };
        let region = FrameRegion {
            origin,
            width: 10.0,
            height: 5.0,
        };
        assert_eq!(
            map_region(&table, &target, window, region).unwrap(),
            Rect::new(90.0, 100.0, 20.0, 20.0)
        );
        let too_wide = FrameRegion {
            width: 11.0,
            ..region
        };
        assert_eq!(
            map_region(&table, &target, window, too_wide).unwrap_err().0,
            "outside_frame"
        );
        let resized = Some(Rect::new(50.0, 80.0, 70.0, 40.0));
        assert_eq!(
            map_region(&table, &target, resized, region).unwrap_err().0,
            "stale_frame"
        );
    }
}
