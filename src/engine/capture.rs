//! Screen captures and their coordinate frames.

use super::find::WindowFilter;
use super::frames::{format_frame, Frame, FrameError, FrameTable, FrameTarget};
use super::refs::format_window_id;
use super::{Engine, Screenshot, ToolError, DEFAULT_IMAGE_SIZE};
use crate::backend::{Backend, Capture, CaptureRequest, CaptureTarget, DisplayInfo, Rect, WindowInfo};
use crate::image::Pixels;

pub(crate) const ALL_DISPLAYS: &str = "all";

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

#[derive(Clone, Copy)]
struct CaptureOutput {
    max_size: (u32, u32),
    encode: bool,
}

struct FrameOutput {
    target: FrameTarget,
    window: Option<Rect>,
    label: String,
    whole: bool,
    layout: Option<Vec<DisplayInfo>>,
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
        self.settle_read(&|| false);
        let (id, win) = self.resolve_window(window)?;
        self.capture_window(id, &win, None, DEFAULT_IMAGE_SIZE, true)
    }

    pub(crate) fn run_display(&self, id: &str) -> Result<String, ToolError> {
        if id == ALL_DISPLAYS {
            self.virtual_displays()?;
            Ok(id.to_owned())
        } else {
            Ok(self.resolve_display(id)?.id)
        }
    }

    fn virtual_displays(&self) -> Result<Vec<DisplayInfo>, ToolError> {
        let mut displays = self.backend.displays()?;
        displays.retain(|d| d.bounds.is_usable());
        if displays.is_empty() {
            return Err(ToolError::new("no_display", "no display is available; check desktop_info"));
        }
        displays.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        Ok(displays)
    }

    pub(crate) fn capture_window(
        &self,
        id: u32,
        win: &WindowInfo<B::Element>,
        region: Option<FrameRegion>,
        max_size: (u32, u32),
        encode: bool,
    ) -> Result<Screenshot, ToolError> {
        let frame = self.window_frame(win);
        self.capture_frame(
            CaptureTarget::Window(win),
            FrameTarget::Window(id),
            frame,
            format!("window {} {:?}", format_window_id(id), win.title),
            region,
            CaptureOutput { max_size, encode },
        )
    }

    pub(crate) fn capture_display(
        &self,
        id: &str,
        region: Option<FrameRegion>,
        max_size: (u32, u32),
        encode: bool,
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
        let id = frame_display.as_deref().unwrap_or(id);
        if id == ALL_DISPLAYS {
            let target = FrameTarget::Display(id.into());
            let displays = self.virtual_displays()?;
            let bounds = displays.iter().skip(1).fold(displays[0].bounds, |a, d| {
                let b = d.bounds;
                let x = a.x.min(b.x);
                let y = a.y.min(b.y);
                Rect::new(x, y, (a.x + a.width).max(b.x + b.width) - x,
                    (a.y + a.height).max(b.y + b.height) - y)
            });
            let area = region.map(|r| {
                let table = self.frames.lock().unwrap();
                if table.layout(r.origin.frame, &target).is_some_and(|layout| layout != displays) {
                    return Err(ToolError::new("stale_frame", "display layout changed; take a new screenshot"));
                }
                map_region(&table, &target, None, r)
                    .map_err(|(reason, detail)| ToolError::new(reason, detail))
            }).transpose()?.unwrap_or(bounds);
            let shot = {
                let _hidden = self.overlay.hide(Some(area)).map_err(|e| ToolError::new("overlay_unavailable", e))?;
                self.compose_displays(&displays, area, max_size)?
            };
            return self.register_capture(shot, FrameOutput {
                target,
                window: None,
                label: "display all".into(),
                whole: region.is_none(),
                layout: Some(displays),
            }, encode);
        }
        let display = self.resolve_display(id)?;
        self.capture_frame(
            CaptureTarget::Display(&display),
            FrameTarget::Display(display.id.clone()),
            None,
            format!("display {} {:?}", display.id, display.name),
            region,
            CaptureOutput { max_size, encode },
        )
    }

    fn compose_displays(
        &self,
        displays: &[DisplayInfo],
        area: Rect,
        max_size: (u32, u32),
    ) -> Result<Capture, ToolError> {
        let scale = displays.iter().fold(1.0_f64, |scale, d| scale.max(d.scale));
        let scale = scale
            .min(f64::from(max_size.0) / area.width)
            .min(f64::from(max_size.1) / area.height);
        let width = ((area.width * scale).round() as u32).max(1);
        let height = ((area.height * scale).round() as u32).max(1);
        let mut rgba = vec![0; width as usize * height as usize * 4];
        let edge = |point: f64, origin: f64, length: f64, pixels: u32| {
            (((point - origin) * f64::from(pixels) / length - 0.5).ceil() as u32).min(pixels)
        };
        for display in displays {
            let d = display.bounds;
            let (left, right) = (edge(d.x, area.x, area.width, width),
                                edge(d.x + d.width, area.x, area.width, width));
            let (top, bottom) = (edge(d.y, area.y, area.height, height),
                                 edge(d.y + d.height, area.y, area.height, height));
            if left == right || top == bottom {
                continue;
            }
            let wanted = Rect::new(d.x.max(area.x), d.y.max(area.y),
                (d.x + d.width).min(area.x + area.width) - d.x.max(area.x),
                (d.y + d.height).min(area.y + area.height) - d.y.max(area.y));
            let part = self.backend.capture(&CaptureRequest {
                target: CaptureTarget::Display(display),
                region: (d != wanted).then_some(wanted),
                max_size: (right - left, bottom - top),
            })?;
            let source = part.area.filter(Rect::is_usable).ok_or_else(|| ToolError::new(
                "no_coordinates", format!("display {:?} did not report where its screenshot lies", display.id),
            ))?;
            let screen_x = |x: u32| area.x + (f64::from(x) + 0.5) * area.width / f64::from(width);
            let screen_y = |y: u32| area.y + (f64::from(y) + 0.5) * area.height / f64::from(height);
            if !source.contains(screen_x(left), screen_y(top))
                || !source.contains(screen_x(right - 1), screen_y(bottom - 1))
            {
                return Err(ToolError::new("stale_frame", format!(
                    "display {:?} reported {:?}, but the capture covers {:?}",
                    display.id, wanted, source,
                )));
            }
            let sample = |p: f64, origin: f64, span: f64, size: u32| {
                (((p - origin) * f64::from(size) / span) as usize).min(size as usize - 1)
            };
            let source_x: Vec<_> = (left..right).map(|x| {
                sample(screen_x(x), source.x, source.width, part.pixels.width)
            }).collect();
            for y in top..bottom {
                let dy = y as usize * width as usize + left as usize;
                let sy = sample(screen_y(y), source.y, source.height, part.pixels.height)
                    * part.pixels.width as usize;
                for (x, &sx) in source_x.iter().enumerate() {
                    rgba[(dy + x) * 4..(dy + x + 1) * 4]
                        .copy_from_slice(&part.pixels.rgba[(sy + sx) * 4..(sy + sx + 1) * 4]);
                }
            }
        }
        Ok(Capture {
            pixels: Pixels { width, height, rgba },
            area: Some(area),
            note: None,
        })
    }

    pub(crate) fn resolve_display_point(
        &self,
        id: &str,
        point: FramePoint,
    ) -> Result<(f64, f64), ToolError> {
        let Some(frame_id) = point.frame else {
            // System-wide hit testing is in native desktop coordinates unless
            // the caller names a screenshot frame.
            let contains = if id == ALL_DISPLAYS {
                self.virtual_displays()?.iter().any(|d| d.bounds.contains(point.x, point.y))
            } else {
                self.resolve_display(id)?.bounds.contains(point.x, point.y)
            };
            return if contains {
                Ok((point.x, point.y))
            } else {
                Err(ToolError::new("offscreen", "the point is not on the selected display"))
            };
        };
        let id = if id == "active" {
            let table = self.frames.lock().unwrap();
            match &table.find(Some(frame_id), &FrameTarget::Display(String::new()))
                .map_err(|(reason, detail)| ToolError::new(reason, detail))?.target
            {
                FrameTarget::Display(id) => id.clone(),
                FrameTarget::Window(_) => unreachable!("a display frame was required"),
            }
        } else {
            self.run_display(id)?
        };
        self.resolve_input_point(&FrameTarget::Display(id), None, point)
    }

    pub(crate) fn resolve_input_point(
        &self,
        target: &FrameTarget,
        window: Option<Rect>,
        point: FramePoint,
    ) -> Result<(f64, f64), ToolError> {
        let as_tool = |(reason, detail)| ToolError::new(reason, detail);
        let table = self.frames.lock().unwrap();
        // An explicit screen frame may be reused across window and display
        // plans. FrameTable still rejects pixels from another window.
        let position = table.resolve(point.frame, target, window, point.x, point.y).map_err(as_tool)?;
        if let Some(layout) = table.layout(point.frame, target) {
            if !layout.iter().any(|d| d.bounds.contains(position.0, position.1)) {
                return Err(ToolError::new("offscreen", "the point falls in a gap between displays"));
            }
            let current = self.virtual_displays()?;
            if layout != current {
                return Err(ToolError::new("stale_frame", "display layout changed; take a new screenshot"));
            }
        }
        Ok(position)
    }

    pub(crate) fn resolve_window_point(
        &self,
        id: u32,
        win: &WindowInfo<B::Element>,
        p: FramePoint,
    ) -> Result<(f64, f64), ToolError> {
        let frame = self.window_frame(win);
        self.resolve_input_point(&FrameTarget::Window(id), frame, p)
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
        output: CaptureOutput,
    ) -> Result<Screenshot, ToolError> {
        let CaptureOutput { max_size, encode } = output;
        let screen_rect = region
            .map(|r| {
                map_region(&self.frames.lock().unwrap(), &frame_target, window, r)
                    .map_err(|(reason, detail)| ToolError::new(reason, detail))
            })
            .transpose()?;
        let overlay_area = match target {
            CaptureTarget::Display(display) => Some(screen_rect.unwrap_or(display.bounds)),
            CaptureTarget::Window(_) => None,
        };
        let shot = {
            let _hidden = self
                .overlay
                .hide(overlay_area)
                .map_err(|e| ToolError::new("overlay_unavailable", e))?;
            let request = CaptureRequest { target, region: screen_rect, max_size };
            let shot = self.backend.capture(&request)?;
            // A portal may fall back to the full desktop. Do not use that
            // image if we only confirmed removal for the requested display.
            #[cfg(target_os = "linux")]
            let shot = if shot.area.is_none() && overlay_area.is_some() && self.overlay.pending_wayland_paint() {
                let _all_hidden = self.overlay.hide(None)
                    .map_err(|e| ToolError::new("overlay_unavailable", e))?;
                self.backend.capture(&request)?
            } else {
                shot
            };
            shot
        };
        let shot = Capture { pixels: shot.pixels.fit(max_size.0, max_size.1), ..shot };
        self.register_capture(shot, FrameOutput {
            target: frame_target,
            window,
            label,
            whole: region.is_none(),
            layout: None,
        }, encode)
    }

    fn register_capture(
        &self,
        shot: Capture,
        output: FrameOutput,
        encode: bool,
    ) -> Result<Screenshot, ToolError> {
        let FrameOutput { target, window, label, whole, layout } = output;
        let pixels = shot.pixels;
        let png = if encode {
            pixels.to_png().map_err(|m| ToolError::new("backend_error", m))?
        } else {
            Vec::new()
        };
        let area = shot.area.filter(Rect::is_usable);
        let mut table = self.frames.lock().unwrap();
        let frame = table.add(
            Frame {
                target,
                width: pixels.width,
                height: pixels.height,
                area,
                window,
            },
            whole,
        );
        if let Some(layout) = layout {
            table.remember_layout(frame, layout);
        }
        drop(table);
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
