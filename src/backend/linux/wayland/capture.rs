//! Native Wayland screenshots and KWin's portal fallback.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use async_io::{Async, Timer};
use futures_lite::future::{block_on, or};
use futures_lite::AsyncReadExt;
use zbus::zvariant::{Fd, OwnedValue, Value};
use zbus::Connection;

use super::{kwin, portal, umbriel, umbriel_capture, AtspiRef, SCREENSHOT_WAIT};
use crate::backend::{
    BackendError, BackendResult, Capture, CaptureRequest, CaptureTarget, DisplayInfo, Rect,
};
use crate::image::Pixels;

const SERVICE: &str = "org.kde.KWin.ScreenShot2";
const PATH: &str = "/org/kde/KWin/ScreenShot2";
const MAX_BYTES: usize = 256 * 1024 * 1024;

fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let left = a.x.max(b.x);
    let top = a.y.max(b.y);
    let right = (a.x + a.width).min(b.x + b.width);
    let bottom = (a.y + a.height).min(b.y + b.height);
    let area = Rect::new(left, top, right - left, bottom - top);
    area.is_usable().then_some(area)
}

fn crop(image: &Pixels, source: Rect, area: Rect) -> BackendResult<(Pixels, Rect)> {
    let area = intersect(source, area)
        .ok_or_else(|| BackendError::failed("the requested screenshot region is not visible"))?;
    let sx = f64::from(image.width) / source.width;
    let sy = f64::from(image.height) / source.height;
    let x = ((area.x - source.x) * sx).floor() as i64;
    let y = ((area.y - source.y) * sy).floor() as i64;
    let right = ((area.x + area.width - source.x) * sx)
        .ceil()
        .min(f64::from(image.width)) as i64;
    let bottom = ((area.y + area.height - source.y) * sy)
        .ceil()
        .min(f64::from(image.height)) as i64;
    let pixels = image
        .crop(x, y, right - x, bottom - y)
        .ok_or_else(|| BackendError::failed("the requested screenshot region has no pixels"))?;
    Ok((
        pixels,
        Rect::new(
            source.x + x as f64 / sx,
            source.y + y as f64 / sy,
            (right - x) as f64 / sx,
            (bottom - y) as f64 / sy,
        ),
    ))
}

fn workspace_bounds(displays: &[DisplayInfo]) -> Option<Rect> {
    let mut bounds = displays.first()?.bounds;
    for other in displays.iter().skip(1).map(|display| display.bounds) {
        let left = bounds.x.min(other.x);
        let top = bounds.y.min(other.y);
        let right = (bounds.x + bounds.width).max(other.x + other.width);
        let bottom = (bounds.y + bounds.height).max(other.y + other.height);
        bounds = Rect::new(left, top, right - left, bottom - top);
    }
    Some(bounds)
}

pub fn capture(request: &CaptureRequest<'_, AtspiRef>) -> BackendResult<Capture> {
    if umbriel::session() {
        return capture_umbriel(request);
    }
    let desktop = super::snapshot();
    let mut native_error = None;
    let mut target = match request.target {
        CaptureTarget::Display(display) => Some(display.bounds),
        CaptureTarget::Window(_) => None,
    };
    if let Ok(desktop) = &desktop {
        let source = match request.target {
            CaptureTarget::Display(display) => Source::Display(display),
            CaptureTarget::Window(window) => {
                let window = desktop.pick(window)?;
                target = Some(window.frame());
                Source::Window(window)
            }
        };
        let bounds = target
            .filter(Rect::is_usable)
            .ok_or_else(|| BackendError::failed("the target has no visible screenshot area"))?;
        let area = match request.region {
            Some(region) => intersect(region, bounds).ok_or_else(|| {
                BackendError::failed("the screenshot region is outside the target")
            })?,
            None => bounds,
        };
        match native_capture(source, bounds, area, request.region.is_some()) {
            Ok(capture) => return Ok(capture),
            Err(e) => native_error = Some(e),
        }
    }

    let png = portal::capture_screen(SCREENSHOT_WAIT).map_err(|mut e| {
        if let Some(error) = &native_error {
            e.message = format!("{error}; the screenshot portal also failed: {}", e.message);
        }
        e
    })?;
    let pixels = Pixels::from_png(&png).map_err(BackendError::failed)?;
    if desktop.is_ok() {
        let displays = desktop
            .as_ref()
            .map_or_else(|_| Vec::new(), kwin::Snapshot::displays);
        if let Some(workspace) = workspace_bounds(&displays).filter(|workspace| {
            let sx = f64::from(pixels.width) / workspace.width;
            let sy = f64::from(pixels.height) / workspace.height;
            (sx - sy).abs() * workspace.width.min(workspace.height) < 1.0
        }) {
            if let Some(target) = target {
                let area = match request.region {
                    Some(region) => intersect(region, target).ok_or_else(|| {
                        BackendError::failed("the screenshot region is outside the target")
                    })?,
                    None => target,
                };
                let (pixels, area) = crop(&pixels, workspace, area)?;
                return Ok(Capture {
                    pixels, area: Some(area),
                    note: Some(match request.target {
                        CaptureTarget::Window(_) => "Cropped from the portal's desktop screenshot. Windows above the target are visible, and hidden parts cannot be captured alone.".into(),
                        CaptureTarget::Display(_) => "Cropped from the portal's desktop screenshot.".into(),
                    }),
                });
            }
        }
    }
    if request.region.is_some() {
        return Err(BackendError::unsupported("the screenshot portal did not provide a desktop image that can be mapped to the requested region"));
    }
    Ok(Capture {
        pixels, area: None,
        note: Some("Full-screen portal screenshot: the compositor did not provide geometry that maps the image to the desktop or isolates the target window.".into()),
    })
}

fn capture_umbriel(request: &CaptureRequest<'_, AtspiRef>) -> BackendResult<Capture> {
    let (pixels, bounds, scale) = match request.target {
        CaptureTarget::Display(display) => (
            umbriel_capture::capture(umbriel_capture::Target::Display(&display.id))
                .map_err(BackendError::failed)?,
            display.bounds,
            Some(display.scale),
        ),
        CaptureTarget::Window(window) => {
            let desktop = umbriel::snapshot().map_err(BackendError::failed)?;
            let window = desktop.pick(window)?;
            let bounds = window.frame();
            let pixels = umbriel_capture::capture(umbriel_capture::Target::Window(&window.id))
                .map_err(BackendError::failed)?;
            let current = umbriel::snapshot().map_err(BackendError::failed)?;
            let current = current
                .window(&window.id)
                .ok_or_else(|| BackendError::stale("the Umbriel window vanished during capture"))?;
            let scale = if current.frame() == bounds && current.output == window.output {
                umbriel::displays()
                    .map_err(BackendError::failed)?
                    .into_iter()
                    .find(|d| d.id == window.output)
                    .map(|d| d.scale)
            } else {
                None
            };
            (pixels, bounds, scale)
        }
    };
    // Capture contains only the client surfaces. The protocol sends dimensions
    // but not the origin of a client shadow/subsurface outside window geometry.
    // Never issue a coordinate token if the published dimensions disagree.
    let mapped = bounds.is_usable()
        && scale.is_some_and(|scale| {
            (f64::from(pixels.width) - bounds.width * scale).abs() <= 1.0
                && (f64::from(pixels.height) - bounds.height * scale).abs() <= 1.0
        });
    if !mapped {
        if request.region.is_some() {
            return Err(BackendError::unsupported(
                "Umbriel did not give a capture with a verified origin for the requested region",
            ));
        }
        return Ok(Capture {
            pixels, area: None,
            note: Some("Umbriel captured the source without a verified screen origin; the image cannot be used as an input frame.".into()),
        });
    }
    let (pixels, area) = if let Some(region) = request.region {
        crop(&pixels, bounds, region)?
    } else {
        (pixels, bounds)
    };
    Ok(Capture {
        pixels,
        area: Some(area),
        note: None,
    })
}

enum Source<'a> {
    Window(&'a kwin::Window),
    Display(&'a DisplayInfo),
}

fn native_capture(
    source: Source<'_>,
    bounds: Rect,
    area: Rect,
    region: bool,
) -> Result<Capture, String> {
    block_on(or(
        async {
            let conn = Connection::session()
                .await
                .map_err(|e| format!("cannot connect to KWin ScreenShot2: {e}"))?;
            let (reader, writer) = UnixStream::pair()
                .map_err(|e| format!("cannot open a KWin screenshot stream: {e}"))?;
            let mut reader = Async::new(reader)
                .map_err(|e| format!("cannot read the KWin screenshot stream: {e}"))?;
            let fd = Fd::from(&writer);
            let options = HashMap::from([
                ("include-decoration", Value::from(true)),
                ("include-shadow", Value::from(false)),
                ("native-resolution", Value::from(true)),
            ]);
            let dest = Some(SERVICE);
            let iface = Some(SERVICE);
            let (reply, mapped) = match source {
                Source::Window(window) => (
                    conn.call_method(
                        dest,
                        PATH,
                        iface,
                        "CaptureWindow",
                        &(&window.id, options, fd),
                    )
                    .await,
                    bounds,
                ),
                Source::Display(_) if region => {
                    let x = area.x.floor();
                    let y = area.y.floor();
                    let width = (area.x + area.width).ceil() - x;
                    let height = (area.y + area.height).ceil() - y;
                    (
                        conn.call_method(
                            dest,
                            PATH,
                            iface,
                            "CaptureArea",
                            &(x as i32, y as i32, width as u32, height as u32, options, fd),
                        )
                        .await,
                        Rect::new(x, y, width, height),
                    )
                }
                Source::Display(display) => (
                    conn.call_method(
                        dest,
                        PATH,
                        iface,
                        "CaptureScreen",
                        &(&display.id, options, fd),
                    )
                    .await,
                    bounds,
                ),
            };
            drop(writer);
            let metadata: HashMap<String, OwnedValue> = reply
                .map_err(|e| format!("KWin ScreenShot2 refused the screenshot: {e}"))?
                .body()
                .deserialize()
                .map_err(|e| format!("cannot decode KWin ScreenShot2 metadata: {e}"))?;
            let field = |name: &str| {
                metadata
                    .get(name)
                    .and_then(|v| v.downcast_ref::<u32>().ok())
                    .ok_or_else(|| format!("KWin ScreenShot2 did not send {name}"))
            };
            let (width, height, stride, format) = (
                field("width")?,
                field("height")?,
                field("stride")? as usize,
                field("format")?,
            );
            let size = stride
                .checked_mul(height as usize)
                .filter(|&n| n <= MAX_BYTES)
                .ok_or("KWin screenshot exceeds the maximum supported size")?;
            if width == 0 || height == 0 || stride < width as usize * 4 {
                return Err("KWin ScreenShot2 returned invalid image dimensions".into());
            }
            let mut raw = vec![0; size];
            reader
                .read_exact(&mut raw)
                .await
                .map_err(|e| format!("KWin returned an incomplete screenshot: {e}"))?;
            let pixels = unpack(raw, width, height, stride, format)?;
            let (pixels, mapped) = if region {
                crop(&pixels, mapped, area).map_err(|e| e.message)?
            } else {
                (pixels, mapped)
            };
            Ok(Capture {
                pixels,
                area: Some(mapped),
                note: None,
            })
        },
        async {
            Timer::after(Duration::from_secs(4)).await;
            Err("KWin ScreenShot2 did not return the screenshot in time".into())
        },
    ))
}

/// ScreenShot2 returns QImage bytes. RGBA8888 is byte ordered; ARGB32 is a
/// native-endian integer and needs unpremultiplication for the PNG encoder.
fn unpack(
    mut raw: Vec<u8>,
    width: u32,
    height: u32,
    stride: usize,
    format: u32,
) -> Result<Pixels, String> {
    let line = width as usize * 4;
    for y in 0..height as usize {
        if stride != line {
            raw.copy_within(y * stride..y * stride + line, y * line);
        }
        for pixel in raw[y * line..(y + 1) * line].chunks_exact_mut(4) {
            let [r, g, b, alpha] = match format {
                4..=6 => {
                    let [a, r, g, b] =
                        u32::from_ne_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]).to_be_bytes();
                    [r, g, b, if format == 4 { 255 } else { a }]
                }
                16..=18 => [
                    pixel[0],
                    pixel[1],
                    pixel[2],
                    if format == 16 { 255 } else { pixel[3] },
                ],
                _ => {
                    return Err(format!(
                        "KWin ScreenShot2 returned unsupported QImage format {format}"
                    ))
                }
            };
            let channel = |value| {
                if matches!(format, 6 | 18) && (1..=254).contains(&alpha) {
                    ((u32::from(value) * 255 + u32::from(alpha) / 2) / u32::from(alpha)).min(255)
                        as u8
                } else {
                    value
                }
            };
            pixel.copy_from_slice(&[channel(r), channel(g), channel(b), alpha]);
        }
    }
    raw.truncate(line * height as usize);
    Pixels::new(width, height, raw).ok_or_else(|| "KWin returned invalid screenshot bytes".into())
}
