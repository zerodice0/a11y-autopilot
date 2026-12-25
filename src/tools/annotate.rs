use std::time::Duration;

use serde_json::{json, Value};

use super::args::{invalid, Args};
use super::{Content, ToolOutput};
use crate::backend::{Backend, ReadOpts, Rect, WindowInfo};
use crate::cancel::CancelToken;
use crate::engine::frames::{parse_frame, FrameTarget};
use crate::engine::refs::{format_window_id, parse_ref};
use crate::engine::{Engine, ToolError};
use crate::overlay::{
    self,
    raster::{Point, Shape, Style, TextRun, ACCENT},
    scene::{self, Edit, Mark, COMMAND_BYTES, MARK_LIMIT, POINT_LIMIT, SCENE_POINTS},
    RenderBudget, Target,
};

pub(super) fn schema() -> Value {
    let point = json!({"type":"array","items":{"type":"number"},"minItems":2,"maxItems":2});
    let marks = json!({"type":"array","minItems":1,"maxItems":MARK_LIMIT,"items":{
        "type":"object","additionalProperties":false,"required":["kind"],"properties":{
            "kind":{"enum":["box","fill","rect","line","polyline","freehand","arrow","marker","angle","circle","arc","text","label","platter"]},
            "target":{"type":"string","description":"Window element ref instead of coordinates, except for angle and arc."},
            "x":{"type":"number"},"y":{"type":"number"},"width":{"type":"number","exclusiveMinimum":0},"height":{"type":"number","exclusiveMinimum":0},
            "points":{"type":"array","items":point,"minItems":2,"maxItems":POINT_LIMIT,"description":"Angle requires exactly three points, vertex second."},
            "center":point,"radius":{"type":"number","exclusiveMinimum":0},"at":point,
            "start":{"type":"number","description":"Degrees clockwise from right."},"sweep":{"type":"number","minimum":-360,"maximum":360},
            "label":{"type":"string"},"text":{"type":"string"},
            "size":{"type":"number","minimum":4,"maximum":256},
            "strokeWidth":{"type":"number","minimum":0,"maximum":128},
            "color":{"type":"array","items":{"type":"integer","minimum":0,"maximum":255},"minItems":4,"maxItems":4}
        }
    }});
    json!({"type":"object","additionalProperties":false,
        "oneOf":[{"required":["window"]},{"required":["app"]},{"required":["display"]}],
        "properties":{
            "window":{"type":"string","description":"Window ID from desktop_windows."},
            "app":{"type":"string","description":"Select the app's only window."},
            "display":{"type":"string","description":"Display ID from desktop_info. Use logical coordinates local to its frame."},
            "frame":{"type":"string","description":"Window screenshot frame ID; defaults to the last whole window screenshot."},
            "op":{"enum":["add","remove","move","duplicate","erase","pick","list"],"description":"Give one edit. Marks without op replace the scene."},
            "durationMs":{"type":"integer","minimum":1,"maximum":600000,"description":"Presentation lifetime. A new scene defaults to 60000."},
            "animate":{"type":"boolean","default":false,"description":"Draw, type, glide or fade unless reduced motion is on."},
            "ids":{"type":"array","minItems":1,"maxItems":MARK_LIMIT,"items":{"type":"integer","minimum":1}},
            "dx":{"type":"number"},"dy":{"type":"number"},"at":point,
            "clear":{"type":"boolean","description":"Clear all marks for this target."},
            "render":{"type":"boolean","description":"Return the given marks as transparent PNG without changing the scene."},
            "marks":marks
        }
    })
}

pub(super) fn annotate<B: Backend>(engine: &Engine<B>, args: &Args<'_>, cancel: &CancelToken) -> Result<ToolOutput, ToolError> {
    let budget = RenderBudget::new(cancel);
    budget.check().map_err(render_error)?;
    if !args.within_json_bytes(COMMAND_BYTES) {
        return Err(invalid("annotation command exceeds 8 MiB"));
    }
    let op = args.nonempty("op")?;
    if op.is_some_and(|op| !matches!(op, "add" | "remove" | "move" | "duplicate" | "erase" | "pick" | "list")) {
        return Err(invalid("unknown annotation operation"));
    }
    let clear = args.boolean("clear")?.unwrap_or(false);
    let render = args.boolean("render")?.unwrap_or(false);
    if (clear && (render || op.is_some())) || (render && op.is_some()) {
        return Err(invalid("give only one annotation operation"));
    }
    let op = if clear { "clear" } else { op.unwrap_or(if render { "render" } else { "replace" }) };
    let mut allowed = vec!["window", "app", "display", "op", "clear", "render"];
    allowed.extend(match op {
        "clear" => &["animate"][..],
        "list" => &[],
        "pick" => &["at", "frame"],
        "erase" => &["at", "frame", "animate"],
        "remove" => &["ids", "animate"],
        "move" | "duplicate" => &["ids", "dx", "dy", "frame", "animate"],
        "replace" | "add" => &["marks", "frame", "durationMs", "animate"],
        "render" => &["marks", "frame"],
        _ => return Err(invalid("unknown annotation operation")),
    });
    args.only(&allowed)?;
    let animate = args.boolean("animate")?.unwrap_or(false);
    let duration = args.uint("durationMs", 1, 600_000)?.map(Duration::from_millis);
    let frame_id = args.nonempty("frame")?.map(|s| parse_frame(s).ok_or_else(|| invalid("frame: expected a screenshot id for this desktop"))).transpose()?;

    let (target, rect, mut result) = if let Some(display) = args.nonempty("display")? {
        if args.get("window").is_some() || args.get("app").is_some() || frame_id.is_some() {
            return Err(invalid("display cannot be combined with window, app or frame"));
        }
        let display = engine.backend().displays()?.into_iter().find(|d| d.id == display)
            .ok_or_else(|| ToolError::new("unknown_display", format!("display {display:?} is not listed in desktop_info")))?;
        let r = display.bounds;
        let result = json!({"display":display.id});
        (Target::Display(display.id), Some(r), result)
    } else {
        let (id, win) = super::desktop::Target::parse(args, false)?.resolve_window(engine)?;
        let rect = overlay::position(engine.backend(), &win);
        (Target::Window(id, Box::new(win)), rect, json!({"window":format_window_id(id)}))
    };
    let marks = if matches!(op, "replace" | "add" | "render") {
        Some(args.get("marks").and_then(Value::as_array)
            .filter(|m| (1..=MARK_LIMIT).contains(&m.len()))
            .ok_or_else(|| invalid(format!("marks: expected 1 to {MARK_LIMIT} marks")))?)
    } else { None };
    let needs_pixels = marks.is_some_and(|marks| marks.iter().any(|m| m.get("target").is_none_or(Value::is_null)));
    let mut frame = None;
    if let Target::Window(id, _) = &target {
        if needs_pixels || frame_id.is_some() {
            let table = engine.frames.lock().unwrap();
            let target = FrameTarget::Window(*id);
            let entry = table.find(frame_id, &target).map_err(frame_error)?;
            let area = if render && marks.is_some_and(|marks| marks.iter().all(|m| m.get("target").is_none_or(Value::is_null))) {
                None
            } else {
                let origin = table.resolve(frame_id, &target, rect, 0.0, 0.0).map_err(frame_error)?;
                entry.area.map(|mut area| {
                    area.x = origin.0 - area.width / f64::from(entry.width) / 2.0;
                    area.y = origin.1 - area.height / f64::from(entry.height) / 2.0;
                    area
                })
            };
            frame = Some((entry.width, entry.height, area));
        }
    }
    let output = if let (true, Some((w, h, area))) = (render, frame) {
        area.unwrap_or(Rect::new(0.0, 0.0, w.into(), h.into()))
    } else {
        rect.map(|r| Rect::new(r.x.round(), r.y.round(), r.width.round(), r.height.round()))
            .unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0))
    };
    let (width, height) = if let (true, Some((w, h, _))) = (render, frame) {
        (w, h)
    } else {
        (output.width as u32, output.height as u32)
    };
    let screen = |(x, y): Point| {
        ((x - output.x) * f64::from(width) / output.width, (y - output.y) * f64::from(height) / output.height)
    };
    let scale = match (render, frame) {
        (false, Some((w, h, Some(area)))) => (area.width / f64::from(w), area.height / f64::from(h)),
        _ => (1.0, 1.0),
    };
    let local = |(x, y): Point| {
        let (w, h) = frame.map_or((width, height), |(w, h, _)| (w, h));
        if x < 0.0 || y < 0.0 || x > f64::from(w) || y > f64::from(h) {
            return Err(ToolError::new("outside_frame", format!("({x}, {y}) is outside the {w}x{h} frame")));
        }
        if render || frame.is_none() {
            return Ok((x, y));
        }
        let (_, _, area) = frame.unwrap();
        let area = area.ok_or_else(|| unavailable("the screenshot has no screen geometry"))?;
        Ok(screen((area.x + x * scale.0, area.y + y * scale.1)))
    };
    let ref_bounds = |s: &str| {
        let Target::Window(id, win) = &target else {
            return Err(invalid("display marks cannot use element refs"));
        };
        let r = element_bounds(engine, *id, win, s)?;
        Ok(bounds(screen((r.x, r.y)), screen((r.x + r.width, r.y + r.height))))
    };
    let checked_marks = || {
        if !output.is_usable() {
            return Err(unavailable("the target has no visible screen geometry"));
        }
        let marks = marks.unwrap();
        let mut parsed = Vec::with_capacity(marks.len());
        let mut points = 0;
        for mark in marks {
            budget.check().map_err(render_error)?;
            let mark = draw(mark, &local, &ref_bounds, scale.0)?;
            points += mark.points();
            if points > SCENE_POINTS {
                return Err(invalid("a scene supports at most 262144 path and glyph points"));
            }
            parsed.push(mark);
        }
        Ok(parsed)
    };
    let ids = || args.get("ids").and_then(Value::as_array)
        .filter(|a| (1..=MARK_LIMIT).contains(&a.len()))
        .ok_or_else(|| invalid("ids: expected a nonempty list of mark IDs"))
        .and_then(|a| a.iter().map(|v| v.as_u64().filter(|&n| n > 0).ok_or_else(|| invalid("ids: expected positive integer mark IDs"))).collect());
    let offset = || {
        let dx = args.number("dx")? * scale.0;
        let dy = args.number("dy")? * scale.1;
        if dx.abs() > 32768.0 || dy.abs() > 32768.0 {
            return Err(invalid("dx and dy must be within 32768 screen points"));
        }
        Ok((dx, dy))
    };
    let at = || local(point(args.get("at").ok_or_else(|| invalid("at: expected [x, y]"))?)?);
    let edit = match op {
        "render" => {
            let pixels = scene::render(checked_marks()?, width, height, &|| budget.check()).map_err(render_error)?;
            let data = pixels.to_png().map_err(unavailable)?;
            budget.check().map_err(render_error)?;
            return Ok(ToolOutput {
                content: vec![Content::Image { data, mime: "image/png" }],
                structured: None,
                is_error: false,
            });
        }
        "replace" => Edit::Replace(checked_marks()?, duration.unwrap_or(Duration::from_secs(60))),
        "add" => Edit::Add(checked_marks()?, duration),
        "clear" => Edit::Clear,
        "list" => Edit::List,
        "pick" => Edit::Pick(at()?),
        "erase" => Edit::Erase(at()?),
        "move" => Edit::Move(ids()?, offset()?),
        "duplicate" => Edit::Duplicate(ids()?, offset()?),
        "remove" => Edit::Remove(ids()?),
        _ => unreachable!(),
    };
    let receipt = engine.overlay.edit(target, rect, edit, animate, &budget).map_err(render_error)?;
    if clear {
        result["cleared"] = json!(true);
    }
    if op == "list" {
        result["marks"] = json!(receipt.marks.iter().map(|(id, kind)| json!({"id": id, "kind": kind})).collect::<Vec<_>>());
    } else if op == "pick" {
        result["id"] = json!(receipt.ids.first());
    } else if !clear {
        result["ids"] = json!(receipt.ids);
    }
    result["presented"] = json!(receipt.presented);
    if let Some(dur) = receipt.duration {
        result["durationMs"] = json!(dur.as_millis());
    }
    Ok(ToolOutput::json(result, false))
}

fn render_error(message: String) -> ToolError {
    match message.split_once(": ") {
        Some(("unknown_mark", detail)) => ToolError::new("unknown_mark", detail),
        Some(("cancelled", detail)) => ToolError::new("cancelled", detail),
        Some(("invalid_arguments", detail)) => invalid(detail),
        _ => unavailable(message),
    }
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

fn point(v: &Value) -> Result<Point, ToolError> {
    let p = v.as_array().filter(|a| a.len() == 2).ok_or_else(|| invalid("points must be [x, y]"))?;
    let [Some(x), Some(y)] = [p[0].as_f64(), p[1].as_f64()] else {
        return Err(invalid("point coordinates must be finite numbers"));
    };
    Ok((x, y))
}

fn draw(
    value: &Value,
    pixel: &impl Fn(Point) -> Result<Point, ToolError>,
    target_rect: &impl Fn(&str) -> Result<Rect, ToolError>,
    scale: f64,
) -> Result<Mark, ToolError> {
    let m = Args::parse(value, "mark")?;
    let (kind, fields): (&'static str, &[&str]) = match m.nonempty("kind")? {
        Some("box") => ("box", &["x", "y", "width", "height"]),
        Some("fill") => ("fill", &["x", "y", "width", "height"]),
        Some("rect") => ("rect", &["x", "y", "width", "height"]),
        Some("line") => ("line", &["points"]),
        Some("polyline") => ("polyline", &["points"]),
        Some("freehand") => ("freehand", &["points"]),
        Some("arrow") => ("arrow", &["points"]),
        Some("angle") => ("angle", &["points"]),
        Some("marker") => ("marker", &["points"]),
        Some("circle") => ("circle", &["center", "radius"]),
        Some("arc") => ("arc", &["center", "radius", "start", "sweep"]),
        Some("text") => ("text", &["at", "text"]),
        Some("label") => ("label", &["at", "text"]),
        Some("platter") => ("platter", &["at", "text"]),
        _ => return Err(invalid("unknown or missing mark.kind")),
    };
    let mut allowed = vec!["kind", "label", "strokeWidth", "size", "color"];
    if !matches!(kind, "arc" | "angle") {
        allowed.push("target");
    }
    allowed.extend_from_slice(fields);
    m.only(&allowed)?;
    let target = m.nonempty("target")?.map(target_rect).transpose()?;
    if target.is_some() && fields.iter().any(|&f| f != "text" && m.get(f).is_some()) {
        return Err(invalid("mark.target cannot be combined with coordinate geometry"));
    }
    let mut color = ACCENT;
    if let Some(value) = m.get("color") {
        let items = value.as_array().filter(|a| a.len() == 4)
            .ok_or_else(|| invalid("mark.color needs four RGBA bytes"))?;
        for (out, v) in color.iter_mut().zip(items) {
            *out = v.as_u64().and_then(|n| u8::try_from(n).ok())
                .ok_or_else(|| invalid("mark.color channels must be 0 to 255"))?;
        }
    }
    let scale = if target.is_some() { 1.0 } else { scale };
    let mut style = Style {
        color,
        line: number(&m, "strokeWidth", if kind == "marker" { 13.0 } else { 3.0 }, 0.0, 128.0)? * scale,
        // A heavily downscaled screenshot must not turn one glyph into a
        // full-screen allocation inside the glyph rasterizer.
        font: (number(&m, "size", 17.0, 4.0, 256.0)? * scale).min(512.0),
    };
    let coordinate = |key| m.get(key).ok_or_else(|| invalid(format!("mark.{key} is required"))).and_then(point).and_then(pixel);
    let label = m.nonempty("label")?;
    let font_size = style.font;
    let text = |at, s: &str, platter| {
        TextRun::new(checked_text(s)?, font_size).map(|r| Shape::Text(at, r, platter)).map_err(unavailable)
    };
    let mut parts = Vec::new();
    let (shape, anchor) = match kind {
        "box" | "fill" | "rect" => {
            let r = if let Some(r) = target { r } else {
                let (x, y) = (m.number("x")?, m.number("y")?);
                let (w, h) = (m.number("width")?, m.number("height")?);
                if w <= 0.0 || h <= 0.0 {
                    return Err(invalid("mark width and height must be positive"));
                }
                bounds(pixel((x, y))?, pixel((x + w, y + h))?)
            };
            let shape = if kind == "rect" { Shape::Rect(r) } else { Shape::Box(r, kind == "fill" || style.line == 0.0) };
            (shape, (r.x + 4.0, r.y + 4.0))
        }
        "line" | "polyline" | "freehand" | "arrow" | "marker" | "angle" => {
            let points = if let Some(r) = target {
                let center = r.center();
                vec![(center.0 - 32.0, center.1 - 24.0), center]
            } else {
                let p = m.get("points").and_then(Value::as_array)
                    .filter(|p| if kind == "angle" { p.len() == 3 } else { (2..=POINT_LIMIT).contains(&p.len()) })
                    .ok_or_else(|| invalid(if kind == "angle" { "angle needs exactly three points" } else { "mark.points needs 2 to 2048 points" }))?;
                p.iter().map(|v| point(v).and_then(pixel)).collect::<Result<Vec<_>, _>>()?
            };
            let anchor = points[0];
            if kind == "marker" {
                style.color[3] = style.color[3].min(115);
            }
            if kind == "angle" {
                let (a, b, c) = (points[0], points[1], points[2]);
                let (ab, cb) = ((a.0 - b.0, a.1 - b.1), (c.0 - b.0, c.1 - b.1));
                let arm = ab.0.hypot(ab.1).min(cb.0.hypot(cb.1));
                if arm == 0.0 {
                    return Err(invalid("angle arms must have positive length"));
                }
                let start = ab.1.atan2(ab.0);
                let sweep = (cb.1.atan2(cb.0) - start + std::f64::consts::PI).rem_euclid(std::f64::consts::TAU) - std::f64::consts::PI;
                let radius = (arm * 0.42).min(36.0);
                let middle = start + sweep / 2.0;
                let at = (b.0 + (radius + 5.0) * middle.cos(), b.1 + (radius + 5.0) * middle.sin());
                parts.push((Shape::Arc(b, radius, start, sweep), style));
                parts.push((text(at, &format!("{:.0}°", sweep.to_degrees().abs()), false)?, style));
            }
            (Shape::Path(points.into(), kind == "arrow"), anchor)
        }
        "circle" | "arc" => {
            let (center, rx, ry) = if let Some(r) = target {
                (r.center(), r.width / 2.0, r.height / 2.0)
            } else {
                let radius = m.number("radius")?;
                if !(0.0 < radius && radius <= 16384.0) {
                    return Err(invalid("mark.radius must be greater than 0 and at most 16384"));
                }
                (coordinate("center")?, radius * scale, radius * scale)
            };
            let shape = if kind == "arc" {
                let start = m.number("start")?.rem_euclid(360.0).to_radians();
                let sweep = m.number("sweep")?;
                if sweep == 0.0 || sweep.abs() > 360.0 {
                    return Err(invalid("mark.sweep must be nonzero and between -360 and 360 degrees"));
                }
                Shape::Arc(center, rx, start, sweep.to_radians())
            } else { Shape::Circle(center, rx, ry) };
            (shape, (center.0 - rx + 4.0, center.1 + 4.0))
        }
        _ => {
            let at = if let Some(r) = target { (r.x, r.y) } else { coordinate("at")? };
            (text(at, m.nonempty("text")?.or(label).ok_or_else(|| invalid("mark.text is required"))?, kind == "platter")?, at)
        }
    };
    parts.push((shape, style));
    if let Some(label) = label.filter(|_| !matches!(kind, "text" | "label" | "platter")) {
        parts.push((text(anchor, label, false)?, style));
    }
    Ok(Mark::new(kind, parts))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_angle_and_platter_use_their_own_raster_geometry() {
        let mark = |v| draw(&v, &Ok, &|_| unreachable!(), 1.0).unwrap();
        let pixels = scene::render(vec![
            mark(json!({"kind":"marker","points":[[12,14],[55,14]]})),
            mark(json!({"kind":"angle","points":[[12,78],[12,46],[52,46]],"size":12})),
            mark(json!({"kind":"platter","at":[65,16],"text":"AA","size":16})),
        ], 110, 94, &|| Ok(())).unwrap();
        let rgba = |x: usize, y: usize| {
            &pixels.rgba[(y * pixels.width as usize + x) * 4..][..4]
        };
        assert_eq!(rgba(30, 18)[3], 115, "the wide stroke must remain translucent");
        assert_eq!(rgba(30, 24)[3], 0);
        assert!(rgba(12, 67)[3] > 200 && rgba(37, 46)[3] > 200, "angle arms meet at the middle point");
        assert!((rgba(20, 56)[3] > 100) || (rgba(21, 56)[3] > 100), "the arc marks the inside of the angle");
        assert_eq!(rgba(5, 58)[3], 0, "no stroke on the other side of the angle");
        assert_eq!(rgba(64, 19), [20, 22, 30, 255], "text must have its own backing plate");
        assert!(pixels.rgba.chunks_exact(4).skip(16 * 110).take(24 * 110)
            .enumerate().any(|(i, px)| i % 110 >= 65 && px[2] > 150), "the plate must not replace the text");
        assert_eq!(rgba(105, 30)[3], 0);
    }
}
