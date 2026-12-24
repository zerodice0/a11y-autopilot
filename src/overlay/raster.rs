use ab_glyph::{Font, PxScale, ScaleFont};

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

pub(crate) enum Shape<'a> {
    Box(Rect, bool),
    Path(Vec<Point>, bool),
    Circle(Point, f64, f64),
    Text(Point, &'a str),
}

pub(crate) struct Canvas(Pixels);

impl Canvas {
    pub(crate) fn new(width: u32, height: u32) -> Result<Self, String> {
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
        }))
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

    pub(crate) fn draw(&mut self, shape: Shape<'_>, style: Style) -> Result<(), String> {
        match shape {
            Shape::Box(r, true) => self.area(r, style.color, |x, y| {
                (x - r.x)
                    .min(y - r.y)
                    .min(r.x + r.width - x)
                    .min(r.y + r.height - y)
                    + 0.5
            }),
            Shape::Box(r, false) => {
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
                for pair in points.windows(2) {
                    self.segment(pair[0], pair[1], style);
                }
                if arrow {
                    let (a, b) = (points[points.len() - 2], points[points.len() - 1]);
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
            Shape::Circle((x, y), rx, ry) => {
                let p = style.line / 2.0 + 0.5;
                self.area(
                    Rect::new(x - rx - p, y - ry - p, 2.0 * (rx + p), 2.0 * (ry + p)),
                    style.color,
                    |px, py| {
                        let distance = (((px - x) / rx).hypot((py - y) / ry) - 1.0) * rx.min(ry);
                        p - if style.line == 0.0 {
                            distance
                        } else {
                            distance.abs()
                        }
                    },
                );
            }
            Shape::Text(at, text) => self.text(at, text, style)?,
        }
        Ok(())
    }

    fn text(&mut self, (x, y): Point, text: &str, style: Style) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        let file = crate::backend::linux::banner::find_font(text);
        #[cfg(target_os = "linux")]
        let font = file.as_ref().and_then(|file| file.font());
        #[cfg(target_os = "macos")]
        let font = crate::backend::macos::banner::annotation_font(text);
        let font = font.ok_or("no installed overlay font covers the label")?;
        let scaled = font.as_scaled(PxScale::from(style.font as f32));
        let mut pen = ab_glyph::point(x as f32, y as f32 + scaled.ascent());
        let mut prev = None;
        for ch in text.chars() {
            if ch == '\n' {
                pen.x = x as f32;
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
            if let Some(glyph) = scaled.outline_glyph(glyph) {
                let bounds = glyph.px_bounds();
                glyph.draw(|x, y, alpha| {
                    self.plot(
                        bounds.min.x as i32 + x as i32,
                        bounds.min.y as i32 + y as i32,
                        style.color,
                        alpha.into(),
                    );
                });
            }
        }
        Ok(())
    }
}

pub(super) const CURSOR_HOT: f64 = 24.0;
const CURSOR_COLOR: Color = [137, 55, 250, 255];
pub(super) fn cursor(ripple: Option<f64>) -> Pixels {
    let h = CURSOR_HOT;
    let mut canvas = Canvas::new((2.0 * h + 1.0) as u32, (2.0 * h + 1.0) as u32).unwrap();
    if let Some(t) = ripple {
        let r = 4.0 + t * 17.0;
        let mut color = CURSOR_COLOR;
        color[3] = ((1.0 - t) * 255.0) as u8;
        let _ = canvas.draw(
            Shape::Circle((h, h), r, r),
            Style {
                color,
                line: 2.0,
                font: 0.0,
            },
        );
    }
    canvas.area(
        Rect::new(h - 1.0, h - 1.0, 16.0, 19.0),
        CURSOR_COLOR,
        |x, y| {
            let (x, y) = (x - h, y - h);
            x.min(y * 0.76 - x).min(17.0 - y - 0.45 * x) + 0.5
        },
    );
    canvas.segment(
        (h, h),
        (h, h + 16.0),
        Style {
            color: [255; 4],
            line: 1.5,
            font: 0.0,
        },
    );
    canvas.segment(
        (h, h),
        (h + 11.0, h + 13.0),
        Style {
            color: [255; 4],
            line: 1.5,
            font: 0.0,
        },
    );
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
