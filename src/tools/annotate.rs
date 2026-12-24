use std::time::Duration;

use serde_json::{json, Value};

use super::args::{invalid, Args};
use super::{Content, ToolOutput};
use crate::backend::{Backend, ReadOpts, Rect, WindowInfo};
use crate::engine::frames::{parse_frame, FrameTarget};
use crate::engine::refs::{format_window_id, parse_ref};
use crate::engine::{Engine, ToolError};
use crate::overlay::{
    self,
    raster::{Canvas, Point, Shape, Style, ACCENT},
};

const LIMIT: usize = 128;
const POINT_LIMIT: usize = 2048;

pub(super) fn schema() -> Value {
    let point = json!({"type":"array","items":{"type":"number"},"minItems":2,"maxItems":2});
    json!({
        "frame": {"type":"string","description":"Screenshot frame id; omit for the last whole screenshot of this window."},
        "durationMs":{"type":"integer","minimum":1,"maximum":600000,"default":60000},
        "clear":{"type":"boolean","description":"Remove the marks shown over this window."},
        "render":{"type":"boolean","description":"Return only the transparent PNG; do not show or replace an overlay."},
        "marks":{"type":"array","minItems":1,"maxItems":LIMIT,"items":{
            "type":"object","additionalProperties":false,"required":["kind"],"properties":{
                "kind":{"enum":["box","fill","line","polyline","freehand","arrow","circle","text","label"]},
                "target":{"type":"string","description":"Element ref instead of pixel coordinates."},
                "x":{"type":"number"},"y":{"type":"number"},"width":{"type":"number","exclusiveMinimum":0},"height":{"type":"number","exclusiveMinimum":0},
                "points":{"type":"array","items":point,"minItems":2,"maxItems":POINT_LIMIT},
                "center":point,"radius":{"type":"number","exclusiveMinimum":0},"at":point,
                "label":{"type":"string"},"text":{"type":"string"},
                "size":{"type":"number","minimum":4,"maximum":256},
                "strokeWidth":{"type":"number","minimum":0,"maximum":128},
                "color":{"type":"array","items":{"type":"integer","minimum":0,"maximum":255},"minItems":4,"maxItems":4}
            }
        }}
    })
}

pub(super) fn annotate<B: Backend>(
    engine: &Engine<B>,
    args: &Args<'_>,
) -> Result<ToolOutput, ToolError> {
    args.only(&[
        "window",
        "app",
        "marks",
        "frame",
        "durationMs",
        "clear",
        "render",
    ])?;
    let (id, win) = super::desktop::Target::parse(args, false)?.resolve_window(engine)?;
    let render = args.boolean("render")?.unwrap_or(false);
    let duration = args.uint("durationMs", 1, 600_000)?.unwrap_or(60_000);
    let frame_id = args
        .nonempty("frame")?
        .map(|s| {
            parse_frame(s)
                .ok_or_else(|| invalid("frame: expected a screenshot id for this desktop"))
        })
        .transpose()?;
    if args.boolean("clear")?.unwrap_or(false) {
        if args.get("marks").is_some()
            || frame_id.is_some()
            || render
            || args.get("durationMs").is_some()
        {
            return Err(invalid(
                "clear cannot be combined with marks, frame, durationMs or render",
            ));
        }
        engine.overlay.clear(id).map_err(unavailable)?;
        return Ok(ToolOutput::json(
            json!({"window":format_window_id(id), "cleared":true}),
            false,
        ));
    }
    let marks = args
        .get("marks")
        .and_then(Value::as_array)
        .filter(|m| (1..=LIMIT).contains(&m.len()))
        .ok_or_else(|| {
            invalid(format!(
                "marks: expected 1 to {LIMIT} marks unless clearing"
            ))
        })?;
    let rect = overlay::position(engine.backend(), &win);
    let dims = |r: Rect| (r.width.round() as u32, r.height.round() as u32);
    let needs_pixels = marks
        .iter()
        .any(|m| m.get("target").is_none_or(Value::is_null));
    let target = FrameTarget::Window(id);
    let mut frame = None;
    if needs_pixels || frame_id.is_some() {
        let table = engine.frames.lock().unwrap();
        let entry = table.find(frame_id, &target).map_err(frame_error)?;
        let area = if render
            && marks
                .iter()
                .all(|m| m.get("target").is_none_or(Value::is_null))
        {
            // A pure raster preview is useful even when the compositor did not disclose geometry.
            None
        } else {
            let origin = table
                .resolve(frame_id, &target, rect, 0.0, 0.0)
                .map_err(frame_error)?;
            entry.area.map(|mut area| {
                area.x = origin.0 - area.width / f64::from(entry.width) / 2.0;
                area.y = origin.1 - area.height / f64::from(entry.height) / 2.0;
                area
            })
        };
        frame = Some((entry.width, entry.height, area));
    }
    let (width, height, output) = if let (true, Some((w, h, area))) = (render, frame) {
        (
            w,
            h,
            area.unwrap_or(Rect::new(0.0, 0.0, w.into(), h.into())),
        )
    } else {
        let bounds = rect.ok_or_else(|| unavailable("the window has no visible screen geometry; Wayland needs KWin scripting or Umbriel compositor IPC"))?;
        let (w, h) = dims(bounds);
        (
            w,
            h,
            if render {
                bounds
            } else {
                Rect::new(bounds.x.round(), bounds.y.round(), w.into(), h.into())
            },
        )
    };
    let screen = |(x, y): Point| {
        (
            (x - output.x) * f64::from(width) / output.width,
            (y - output.y) * f64::from(height) / output.height,
        )
    };
    let scale = if render {
        1.0
    } else if let Some((w, _, Some(area))) = frame {
        area.width / f64::from(w)
    } else {
        1.0
    };
    let from_frame = |(x, y): Point| {
        let (w, h, area) = frame.ok_or_else(|| invalid("pixel marks need a screenshot frame"))?;
        if x < 0.0 || y < 0.0 || x > f64::from(w) || y > f64::from(h) {
            return Err(ToolError::new(
                "outside_frame",
                format!("({x}, {y}) is outside the {w}x{h} frame"),
            ));
        }
        if render {
            return Ok((x, y));
        }
        let area = area.ok_or_else(|| unavailable("the screenshot has no screen geometry"))?;
        Ok(screen((
            area.x + x * area.width / f64::from(w),
            area.y + y * area.height / f64::from(h),
        )))
    };
    let ref_bounds = |s: &str| {
        let r = element_bounds(engine, id, &win, s)?;
        Ok(bounds(
            screen((r.x, r.y)),
            screen((r.x + r.width, r.y + r.height)),
        ))
    };
    let mut canvas = Canvas::new(width, height).map_err(invalid)?;
    for mark in marks {
        draw(&mut canvas, mark, &from_frame, &ref_bounds, scale)?;
    }
    let pixels = canvas.finish();
    if render {
        return Ok(ToolOutput {
            content: vec![Content::Image {
                data: pixels.to_png().map_err(unavailable)?,
                mime: "image/png",
            }],
            structured: None,
            is_error: false,
        });
    }
    let rect = rect.expect("presentation required window bounds");
    engine
        .overlay
        .show(id, win, rect, pixels, Duration::from_millis(duration))
        .map_err(unavailable)?;
    Ok(ToolOutput::json(
        json!({"window":format_window_id(id), "presented": true, "durationMs":duration}),
        false,
    ))
}

fn frame_error((reason, detail): (&'static str, String)) -> ToolError {
    ToolError::new(reason, detail)
}
fn unavailable(detail: impl Into<String>) -> ToolError {
    ToolError::new("overlay_unavailable", detail)
}
fn bounds(a: Point, b: Point) -> Rect {
    Rect::new(a.0, a.1, b.0 - a.0, b.1 - a.1)
}

fn element_bounds<B: Backend>(
    engine: &Engine<B>,
    id: u32,
    win: &WindowInfo<B::Element>,
    name: &str,
) -> Result<Rect, ToolError> {
    let target = parse_ref(name)
        .ok_or_else(|| invalid("target: expected an element ref for this desktop"))?;
    let entry = engine
        .refs
        .lock()
        .unwrap()
        .get(target)
        .cloned()
        .ok_or_else(|| {
            ToolError::new(
                "unknown_ref",
                format!("no element {name:?}; use desktop_observe"),
            )
        })?;
    if entry.window != id {
        return Err(ToolError::new(
            "wrong_window",
            format!("{name} belongs to a different window"),
        ));
    }
    let node = engine.read_node(&entry.element, ReadOpts::IDENTITY)?;
    if entry.role != node.role || entry.name != node.name {
        return Err(ToolError::new(
            "stale_ref",
            format!("{name} changed; use desktop_observe for its current ref"),
        ));
    }
    if node.secure {
        return Err(ToolError::new(
            "secure_field",
            "password fields cannot be annotated",
        ));
    }
    engine
        .backend()
        .frame(win, &entry.element)?
        .filter(Rect::is_usable)
        .ok_or_else(|| ToolError::new("no_coordinates", format!("{name} has no screen bounds")))
}

fn draw(
    canvas: &mut Canvas,
    value: &Value,
    pixel: &impl Fn(Point) -> Result<Point, ToolError>,
    target_rect: &impl Fn(&str) -> Result<Rect, ToolError>,
    scale: f64,
) -> Result<(), ToolError> {
    let m = Args::parse(value, "mark")?;
    let kind = m
        .nonempty("kind")?
        .ok_or_else(|| invalid("mark.kind is required"))?;
    let fields: &[&str] = match kind {
        "box" | "fill" => &["x", "y", "width", "height"],
        "line" | "polyline" | "freehand" | "arrow" => &["points"],
        "circle" => &["center", "radius"],
        "text" | "label" => &["at", "text"],
        _ => return Err(invalid("unknown mark.kind")),
    };
    let mut allowed = vec!["kind", "target", "label", "strokeWidth", "size", "color"];
    allowed.extend(fields);
    m.only(&allowed)?;
    let target = m.nonempty("target")?.map(target_rect).transpose()?;
    if target.is_some()
        && fields
            .iter()
            .filter(|&&f| f != "text")
            .any(|f| m.get(f).is_some())
    {
        return Err(invalid(
            "mark.target cannot be combined with pixel geometry",
        ));
    }
    let color = if let Some(value) = m.get("color") {
        let items = value
            .as_array()
            .filter(|a| a.len() == 4)
            .ok_or_else(|| invalid("mark.color needs four RGBA bytes"))?;
        let mut rgba = [0; 4];
        for (out, v) in rgba.iter_mut().zip(items) {
            *out = v
                .as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .ok_or_else(|| invalid("mark.color channels must be 0 to 255"))?;
        }
        rgba
    } else {
        ACCENT
    };
    let style = Style {
        color,
        line: number(&m, "strokeWidth", 3.0, 0.0, 128.0)?
            * if target.is_some() { 1.0 } else { scale },
        font: number(&m, "size", 17.0, 4.0, 256.0)? * if target.is_some() { 1.0 } else { scale },
    };
    let point = |v: &Value| {
        let p = v
            .as_array()
            .filter(|a| a.len() == 2)
            .ok_or_else(|| invalid("mark points must be [x, y]"))?;
        let x = p[0]
            .as_f64()
            .ok_or_else(|| invalid("mark point x must be a number"))?;
        let y = p[1]
            .as_f64()
            .ok_or_else(|| invalid("mark point y must be a number"))?;
        Ok::<Point, ToolError>((x, y))
    };
    let coordinate = |key| {
        m.get(key)
            .ok_or_else(|| invalid(format!("mark.{key} is required")))
            .and_then(point)
    };
    let label = m.nonempty("label")?;
    let mut anchor = (0.0, 0.0);
    let shape = match kind {
        "box" | "fill" => {
            let r = if let Some(target) = target {
                target
            } else {
                let (x, y) = (m.number("x")?, m.number("y")?);
                let (w, h) = (m.number("width")?, m.number("height")?);
                if w <= 0.0 || h <= 0.0 {
                    return Err(invalid("mark width and height must be positive"));
                }
                bounds(pixel((x, y))?, pixel((x + w, y + h))?)
            };
            anchor = (r.x + 4.0, r.y + 4.0);
            Shape::Box(r, kind == "fill" || style.line == 0.0)
        }
        "line" | "polyline" | "freehand" | "arrow" => {
            let points = if let Some(r) = target {
                let center = r.center();
                vec![(center.0 - 32.0, center.1 - 24.0), center]
            } else {
                let p = m
                    .get("points")
                    .and_then(Value::as_array)
                    .filter(|p| (2..=POINT_LIMIT).contains(&p.len()))
                    .ok_or_else(|| invalid("mark.points needs 2 to 2048 points"))?;
                p.iter()
                    .map(|v| point(v).and_then(pixel))
                    .collect::<Result<_, _>>()?
            };
            anchor = points[0];
            Shape::Path(points, kind == "arrow")
        }
        "circle" => {
            let (center, rx, ry) = if let Some(r) = target {
                (r.center(), r.width / 2.0, r.height / 2.0)
            } else {
                let radius = m.number("radius")?;
                if !(0.0 < radius && radius <= 16384.0) {
                    return Err(invalid(
                        "mark.radius must be greater than 0 and at most 16384",
                    ));
                }
                (
                    pixel(coordinate("center")?)?,
                    radius * scale,
                    radius * scale,
                )
            };
            anchor = (center.0 - rx + 4.0, center.1 + 4.0);
            Shape::Circle(center, rx, ry)
        }
        _ => {
            let at = if let Some(r) = target {
                (r.x, r.y)
            } else {
                pixel(coordinate("at")?)?
            };
            Shape::Text(
                at,
                checked_text(
                    m.nonempty("text")?
                        .or(label)
                        .ok_or_else(|| invalid("mark.text is required"))?,
                )?,
            )
        }
    };
    canvas.draw(shape, style).map_err(unavailable)?;
    if let Some(label) = label.filter(|_| !matches!(kind, "text" | "label")) {
        canvas
            .draw(Shape::Text(anchor, checked_text(label)?), style)
            .map_err(unavailable)?;
    }
    Ok(())
}

fn checked_text(text: &str) -> Result<&str, ToolError> {
    if text.len() > 1024 || text.chars().any(|c| c.is_control() && c != '\n') {
        return Err(invalid(
            "mark text must be at most 1024 bytes with no control characters except newline",
        ));
    }
    Ok(text)
}

fn number(args: &Args<'_>, key: &str, default: f64, min: f64, max: f64) -> Result<f64, ToolError> {
    if args.get(key).is_none() {
        return Ok(default);
    }
    let n = args.number(key)?;
    if (min..=max).contains(&n) {
        Ok(n)
    } else {
        Err(invalid(format!(
            "mark.{key}: expected a number from {min} to {max}"
        )))
    }
}
