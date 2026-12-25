use std::sync::{Arc, Mutex};

use ab_glyph::{Font, OutlinedGlyph, PxScale, ScaleFont};

use crate::backend::Rect;
use crate::image::Pixels;

pub(crate) type Point = (f64, f64);
pub(crate) type Color = [u8; 4];
pub(crate) const ACCENT: Color = [27, 161, 255, 255];

#[derive(Clone, Copy)]
pub(crate) struct Style {
    pub color: Color,
    pub line: f64,
    pub font: f64,
}

#[derive(Clone)]
pub(crate) enum Shape {
    Box(Rect, bool),
    Rect(Rect),
    Path(Arc<[Point]>, bool),
    Circle(Point, f64, f64),
    Arc(Point, f64, f64, f64),
    Text(Point, Arc<TextRun>, bool),
}

pub(crate) struct TextRun {
    glyphs: Vec<(usize, OutlinedGlyph)>,
    bounds: Rect,
    count: usize,
    points: usize,
}

impl TextRun {
    pub(crate) fn new(text: &str, size: f64) -> Result<Arc<Self>, String> {
        #[cfg(target_os = "linux")]
        type FontFile = crate::backend::linux::banner::FontFile;
        #[cfg(target_os = "macos")]
        type FontFile = ab_glyph::FontVec;

        // Avoid font discovery and rereading large system fonts for each mark.
        static FONTS: Mutex<Vec<FontFile>> = Mutex::new(Vec::new());
        let mut fonts = FONTS.lock().unwrap();
        #[cfg(target_os = "linux")]
        fn get(file: &FontFile) -> impl Font + '_ {
            file.font().expect("font files are validated at discovery")
        }
        #[cfg(target_os = "macos")]
        fn get(file: &FontFile) -> &FontFile {
            file
        }
        let covers = |file: &FontFile| {
            let font = get(file);
            text.chars()
                .all(|c| c.is_whitespace() || font.glyph_id(c).0 != 0)
        };
        let index = if let Some(index) = fonts.iter().position(covers) {
            index
        } else {
            #[cfg(target_os = "linux")]
            let file = crate::backend::linux::banner::find_font(text);
            #[cfg(target_os = "macos")]
            let file = crate::backend::macos::banner::annotation_font(text);
            let file = file.ok_or("no installed overlay font covers the label")?;
            if fonts.len() == 8 {
                fonts.remove(0);
            }
            fonts.push(file);
            fonts.len() - 1
        };
        let font = get(&fonts[index]);
        let scaled = font.as_scaled(PxScale::from(size as f32));
        let mut pen = ab_glyph::point(0.0, scaled.ascent());
        let mut prev = None;
        let mut glyphs = Vec::new();
        let mut points = 0;
        let mut count = 0;
        let mut bounds = Rect::new(0.0, 0.0, 0.0, f64::from(scaled.height()));
        for (index, ch) in text.chars().enumerate() {
            count = index + 1;
            if ch == '\n' {
                bounds.width = bounds.width.max(f64::from(pen.x));
                pen.x = 0.0;
                pen.y += scaled.height() + scaled.line_gap();
                prev = None;
                continue;
            }
            let mut glyph = scaled.scaled_glyph(ch);
            if let Some(prev) = prev {
                pen.x += scaled.kern(prev, glyph.id);
            }
            glyph.position = pen;
            pen.x += scaled.h_advance(glyph.id);
            prev = Some(glyph.id);
            if let Some(outline) = font.outline(glyph.id) {
                points += outline.curves.iter().map(|curve| match curve {
                    ab_glyph::OutlineCurve::Line(..) => 2,
                    ab_glyph::OutlineCurve::Quad(..) => 3,
                    ab_glyph::OutlineCurve::Cubic(..) => 4,
                }).sum::<usize>();
                let outlined = OutlinedGlyph::new(glyph, outline, scaled.scale_factor());
                let r = outlined.px_bounds();
                bounds = union(bounds, Rect::new(
                    f64::from(r.min.x), f64::from(r.min.y),
                    f64::from(r.width()), f64::from(r.height()),
                ));
                glyphs.push((index, outlined));
            }
        }
        bounds = union(bounds, Rect::new(0.0, 0.0, f64::from(pen.x), f64::from(pen.y - scaled.descent())));
        Ok(Arc::new(Self { glyphs, bounds, count, points }))
    }
}

pub(super) fn union(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    Rect::new(x, y, (a.x + a.width).max(b.x + b.width) - x, (a.y + a.height).max(b.y + b.height) - y)
}

pub(super) fn shifted(rect: Rect, (dx, dy): Point) -> Rect {
    Rect::new(rect.x + dx, rect.y + dy, rect.width, rect.height)
}

fn padded(rect: Rect, pad: f64) -> Rect {
    Rect::new(rect.x - pad, rect.y - pad, rect.width + 2.0 * pad, rect.height + 2.0 * pad)
}

fn points_bounds(points: &[Point]) -> Rect {
    let (x, y) = points[0];
    points.iter().skip(1).fold(Rect::new(x, y, 0.0, 0.0), |r, &(x, y)| {
        union(r, Rect::new(x, y, 0.0, 0.0))
    })
}

impl Shape {
    pub(super) fn bounds(&self, style: Style) -> Rect {
        let half = style.line / 2.0 + 1.0;
        match self {
            Self::Box(r, fill) => padded(*r, if *fill { 1.0 } else { half }),
            Self::Rect(r) => padded(*r, half),
            Self::Path(points, arrow) => padded(points_bounds(points), half + if *arrow {
                (style.line * 4.0).max(8.0)
            } else { 0.0 }),
            Self::Circle((x, y), rx, ry) => padded(Rect::new(x - rx, y - ry, 2.0 * rx, 2.0 * ry), half),
            Self::Arc(center, radius, start, sweep) => {
                let (x, y) = *center;
                let angle = |a: f64| (x + radius * a.cos(), y + radius * a.sin());
                let mut r = points_bounds(&[angle(*start), angle(start + sweep)]);
                for a in 0..4 {
                    let a = f64::from(a) * std::f64::consts::FRAC_PI_2;
                    if in_sweep(a, *start, *sweep) {
                        let (x, y) = angle(a);
                        r = union(r, Rect::new(x, y, 0.0, 0.0));
                    }
                }
                padded(r, half)
            }
            Self::Text(at, run, platter) => shifted(padded(run.bounds, if *platter {
                style.font * 0.35 + 1.0
            } else { 1.0 }), *at),
        }
    }

    pub(super) fn points(&self) -> usize {
        match self {
            Self::Path(p, _) => p.len(),
            Self::Text(_, run, _) => run.points,
            _ => 0,
        }
    }
}

fn in_sweep(a: f64, start: f64, sweep: f64) -> bool {
    ((a - start) * sweep.signum()).rem_euclid(std::f64::consts::TAU) <= sweep.abs()
}

pub(crate) struct Canvas(Pixels, Point);

impl Canvas {
    pub(crate) fn new(width: u32, height: u32) -> Result<Self, String> {
        Self::at(width, height, (0.0, 0.0))
    }

    pub(super) fn at(width: u32, height: u32, origin: Point) -> Result<Self, String> {
        if width == 0
            || height == 0
            || width > 16384
            || height > 16384
            || u64::from(width) * u64::from(height) > 16 * 1024 * 1024
        {
            return Err("overlay dimensions exceed the supported raster size".into());
        }
        Ok(Self(Pixels {
            width,
            height,
            rgba: vec![0; width as usize * height as usize * 4],
        }, origin))
    }

    pub(crate) fn finish(self) -> Pixels {
        self.0
    }

    fn plot(&mut self, x: i32, y: i32, color: Color, coverage: f64) {
        if x < 0 || y < 0 || x >= self.0.width as i32 || y >= self.0.height as i32 {
            return;
        }
        let a = (f64::from(color[3]) * coverage.clamp(0.0, 1.0)).round() as u32;
        if a == 0 {
            return;
        }
        let i = (y as usize * self.0.width as usize + x as usize) * 4;
        let old = u32::from(self.0.rgba[i + 3]) * (255 - a);
        let alpha = a * 255 + old;
        for (channel, new) in self.0.rgba[i..i + 3].iter_mut().zip(color) {
            *channel =
                ((u32::from(new) * a * 255 + u32::from(*channel) * old + alpha / 2) / alpha) as u8;
        }
        self.0.rgba[i + 3] = ((alpha + 127) / 255) as u8;
    }

    fn area(&mut self, rect: Rect, color: Color, coverage: impl Fn(f64, f64) -> f64) {
        let x0 = (rect.x.floor() as i32).max(0);
        let y0 = (rect.y.floor() as i32).max(0);
        let x1 = ((rect.x + rect.width).ceil() as i32).min(self.0.width as i32);
        let y1 = ((rect.y + rect.height).ceil() as i32).min(self.0.height as i32);
        for y in y0..y1 {
            for x in x0..x1 {
                self.plot(
                    x,
                    y,
                    color,
                    coverage(f64::from(x) + 0.5, f64::from(y) + 0.5),
                );
            }
        }
    }

    fn segment(&mut self, a: Point, b: Point, style: Style) {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let length2 = dx * dx + dy * dy;
        let radius = style.line / 2.0 + 0.5;
        let y0 = ((a.1.min(b.1) - radius).floor() as i32).max(0);
        let y1 = ((a.1.max(b.1) + radius).ceil() as i32).min(self.0.height as i32);
        for y in y0..y1 {
            let py = f64::from(y) + 0.5;
            let (lo, hi) = if dy.abs() < f64::EPSILON {
                (a.0, b.0)
            } else {
                let at = |y: f64| a.0 + dx * ((y - a.1) / dy).clamp(0.0, 1.0);
                (at(py - radius), at(py + radius))
            };
            let x0 = ((lo.min(hi) - radius).floor() as i32).max(0);
            let x1 = ((lo.max(hi) + radius).ceil() as i32).min(self.0.width as i32);
            for x in x0..x1 {
                let px = f64::from(x) + 0.5;
                let t = if length2 == 0.0 {
                    0.0
                } else {
                    (((px - a.0) * dx + (py - a.1) * dy) / length2).clamp(0.0, 1.0)
                };
                self.plot(
                    x,
                    y,
                    style.color,
                    radius - (px - a.0 - t * dx).hypot(py - a.1 - t * dy),
                );
            }
        }
    }

    fn draw(&mut self, shape: &Shape, style: Style, offset: Point, reveal: f64) {
        let _ = self.draw_checked(shape, style, offset, reveal, &|| Ok(()));
    }

    pub(super) fn draw_checked(
        &mut self,
        shape: &Shape,
        style: Style,
        origin: Point,
        reveal: f64,
        check: &impl Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        check()?;
        let offset = (origin.0 - self.1.0, origin.1 - self.1.1);
        let map = |p: Point| (p.0 + offset.0, p.1 + offset.1);
        match shape {
            Shape::Rect(r) => {
                if style.line > 0.0 {
                    let fill = Style { color: [style.color[0], style.color[1], style.color[2], style.color[3] / 4], ..style };
                    self.draw_checked(&Shape::Box(*r, true), fill, origin, reveal, check)?;
                }
                self.draw_checked(&Shape::Box(*r, style.line == 0.0), style, origin, reveal, check)?;
            }
            Shape::Box(r, true) => {
                let r = shifted(*r, offset);
                self.area(r, style.color, |x, y| {
                (x - r.x)
                    .min(y - r.y)
                    .min(r.x + r.width - x)
                    .min(r.y + r.height - y)
                    + 0.5
                });
            }
            Shape::Box(r, false) => {
                let r = shifted(*r, offset);
                let h = style.line / 2.0;
                let r2 = Rect::new(
                    r.x - h - 0.5,
                    r.y - h - 0.5,
                    r.width + 2.0 * h + 1.0,
                    r.height + 2.0 * h + 1.0,
                );
                let fill = |x: f64, y: f64| {
                    let edge = (x - r.x)
                        .min(y - r.y)
                        .min(r.x + r.width - x)
                        .min(r.y + r.height - y);
                    h + 0.5 - edge.abs()
                };
                let band = h + 0.5;
                self.area(
                    Rect::new(r2.x, r2.y, r2.width, 2.0 * band),
                    style.color,
                    fill,
                );
                if r.height > 0.0 {
                    self.area(
                        Rect::new(r2.x, r.y + r.height - band, r2.width, 2.0 * band),
                        style.color,
                        |x, y| {
                            if y >= r.y + band {
                                fill(x, y)
                            } else {
                                0.0
                            }
                        },
                    );
                    if r.height > 2.0 * band {
                        for x in [r2.x, r.x + r.width - band] {
                            self.area(
                                Rect::new(x, r.y + band, 2.0 * band, r.height - 2.0 * band),
                                style.color,
                                |x, y| {
                                    if y >= r.y + band && y < r.y + r.height - band {
                                        fill(x, y)
                                    } else {
                                        0.0
                                    }
                                },
                            );
                        }
                    }
                }
            }
            Shape::Path(points, arrow) => {
                let end = (points.len() - 1) as f64 * reveal;
                for (i, pair) in points.windows(2).enumerate() {
                    check()?;
                    let t = (end - i as f64).clamp(0.0, 1.0);
                    if t == 0.0 {
                        break;
                    }
                    let (a, b) = (map(pair[0]), map(pair[1]));
                    self.segment(a, (a.0 + (b.0-a.0)*t, a.1 + (b.1-a.1)*t), style);
                }
                if *arrow && reveal == 1.0 {
                    let (a, b) = (map(points[points.len() - 2]), map(points[points.len() - 1]));
                    let angle = (b.1 - a.1).atan2(b.0 - a.0);
                    let length = (style.line * 4.0).max(8.0);
                    for heading in [angle - 0.48, angle + 0.48] {
                        self.segment(
                            b,
                            (b.0 - heading.cos() * length, b.1 - heading.sin() * length),
                            style,
                        );
                    }
                }
            }
            Shape::Circle(center, rx, ry) => {
                let (x, y) = map(*center);
                let p = style.line / 2.0 + 0.5;
                self.area(
                    Rect::new(x - rx - p, y - ry - p, 2.0 * (rx + p), 2.0 * (ry + p)),
                    style.color,
                    |px, py| {
                        let distance = (((px - x) / rx).hypot((py - y) / ry) - 1.0) * rx.min(*ry);
                        p - if style.line == 0.0 {
                            distance
                        } else {
                            distance.abs()
                        }
                    },
                );
            }
            Shape::Arc(center, radius, start, sweep) => {
                let (x, y) = map(*center);
                let sweep = sweep * reveal;
                if sweep == 0.0 {
                    return Ok(());
                }
                let p = style.line / 2.0 + 0.5;
                self.area(shifted(shape.bounds(style), offset), style.color, |px, py| {
                    let (dx, dy) = (px - x, py - y);
                    if in_sweep(dy.atan2(dx), *start, sweep) {
                        p - (dx.hypot(dy) - radius).abs()
                    } else {
                        0.0
                    }
                });
            }
            Shape::Text(at, run, platter) => self.text(map(*at), run, *platter, style, reveal, check)?,
        }
        Ok(())
    }

    fn text(&mut self, (x, y): Point, run: &TextRun, platter: bool, style: Style, reveal: f64, check: &impl Fn() -> Result<(), String>) -> Result<(), String> {
        if platter {
            let mut color = [20, 22, 30, style.color[3]];
            if style.color[0].max(style.color[1]).max(style.color[2]) < 100 {
                color[..3].fill(245);
            }
            let radius = style.font * 0.35;
            let rect = shifted(padded(run.bounds, radius), (x, y));
            self.area(padded(rect, 1.0), color, |px, py| {
                // Zero-width and zero-height text runs can leave the two
                // mathematically equal endpoints a few ulps out of order.
                let nearest = |value: f64, lo: f64, hi: f64| value.clamp(lo, hi.max(lo));
                let nearest = (
                    nearest(px, rect.x + radius, rect.x + rect.width - radius),
                    nearest(py, rect.y + radius, rect.y + rect.height - radius),
                );
                radius + 0.5 - (px - nearest.0).hypot(py - nearest.1)
            });
        }
        let count = (run.count as f64 * reveal).ceil() as usize;
        for (_, glyph) in run.glyphs.iter().take_while(|(i, _)| *i < count) {
            check()?;
            let bounds = glyph.px_bounds();
            let left = (x + f64::from(bounds.min.x)).round() as i32;
            let top = (y + f64::from(bounds.min.y)).round() as i32;
            if left >= self.0.width as i32 || top >= self.0.height as i32
                || left.saturating_add(bounds.width() as i32) <= 0
                || top.saturating_add(bounds.height() as i32) <= 0
            {
                continue;
            }
            glyph.draw(|x, y, alpha| self.plot(left + x as i32, top + y as i32, style.color, alpha.into()));
        }
        Ok(())
    }
}

pub(super) const CURSOR_HOT: f64 = 24.0;
const CURSOR_COLOR: Color = [137, 55, 250, 255];
pub(super) fn cursor(
    ripples: impl Iterator<Item = f64>,
    trail: impl Iterator<Item = (Point, f64)>,
    dark: bool,
    held: bool,
    opacity: f64,
) -> Pixels {
    let h = CURSOR_HOT;
    let mut canvas = Canvas::new((2.0 * h + 1.0) as u32, (2.0 * h + 1.0) as u32).unwrap();
    let ink = if dark { [39, 29, 58, 255] } else { CURSOR_COLOR };
    let edge = if dark { [220, 192, 255, 255] } else { [255; 4] };
    let alpha = |mut color: Color, amount: f64| {
        color[3] = (255.0 * opacity * amount.clamp(0.0, 1.0)) as u8;
        color
    };
    let mut previous: Option<(Point, f64)> = None;
    for point @ ((px, py), _) in trail.chain(std::iter::once(((0.0, 0.0), 1.0))) {
        if let Some(((x, y), t)) = previous {
            canvas.segment((x + h, y + h), (px + h, py + h), Style {
                color: alpha(edge, t * 0.68), line: 2.0 + t * 2.0, font: 0.0,
            });
        }
        previous = Some(point);
    }
    for t in ripples {
        let r = 4.0 + t * 17.0;
        canvas.draw(&Shape::Circle((h, h), r, r), Style {
            color: alpha(CURSOR_COLOR, 1.0 - t), line: 2.0, font: 0.0,
        }, (0.0, 0.0), 1.0);
    }
    let size = if held { 1.13 } else { 1.0 };
    canvas.area(
        Rect::new(h - 1.0, h - 1.0, 16.0 * size, 19.0 * size),
        alpha(ink, 1.0),
        |x, y| {
            let (x, y) = ((x - h) / size, (y - h) / size);
            x.min(y * 0.76 - x).min(17.0 - y - 0.45 * x) + 0.5
        },
    );
    let stroke = Style { color: alpha(edge, 1.0), line: 1.5, font: 0.0 };
    canvas.segment((h, h), (h, h + 16.0 * size), stroke);
    canvas.segment((h, h), (h + 11.0 * size, h + 13.0 * size), stroke);
    canvas.finish()
}

#[cfg(target_os = "linux")]
pub(crate) fn argb(pixel: &[u8]) -> u32 {
    let a = u16::from(pixel[3]);
    let premultiply = |c| ((u16::from(c) * a + 127) / 255) as u8;
    u32::from_be_bytes([
        pixel[3],
        premultiply(pixel[0]),
        premultiply(pixel[1]),
        premultiply(pixel[2]),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_advance_platter_keeps_a_panel_without_panicking() {
        let run = TextRun { glyphs: Vec::new(), bounds: Rect::new(0.0, 0.0, 0.0, 4.0), count: 1, points: 0 };
        let mut canvas = Canvas::new(120, 25).unwrap();
        canvas.draw(&Shape::Text((100.0, 11.0), Arc::new(run), true),
            Style { color: [255; 4], line: 3.0, font: 4.0 }, (0.0, 0.0), 1.0);
        let pixels = canvas.finish();
        assert!(pixels.rgba[(12 * 120 + 100) * 4 + 3] > 0);
        assert_eq!(pixels.rgba[(12 * 120 + 97) * 4 + 3], 0);
    }
}
