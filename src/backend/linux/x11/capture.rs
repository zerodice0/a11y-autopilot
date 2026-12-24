use x11rb::connection::Connection;
use x11rb::protocol::composite::ConnectionExt as _;
use x11rb::protocol::xproto::{
    Colormap, ConnectionExt as _, Drawable, GetWindowAttributesReply, ImageFormat, ImageOrder,
    MapState, Pixmap, VisualClass, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use super::super::native;
use super::{windows::Xserver, x, AtspiRef, Bus};
use crate::backend::takeover::Rect;
use crate::backend::x11_logic::{capture_area, true_color, z_pixels};
use crate::backend::{
    BackendError, BackendResult, Capture, CaptureRequest, CaptureSample, CaptureStream,
    CaptureTarget,
};
use crate::image::Pixels;

struct NamedPixmap<'a>(&'a RustConnection, Pixmap);

impl Drop for NamedPixmap<'_> {
    fn drop(&mut self) {
        if let Ok(cookie) = self.0.free_pixmap(self.1) {
            cookie.ignore_error();
            let _ = self.0.flush();
        }
    }
}

fn redirected_pixmap(server: &Xserver, mut window: Window) -> Option<(Window, NamedPixmap<'_>)> {
    let conn = &server.conn;
    let version = conn.composite_query_version(0, 4).ok()?.reply().ok()?;
    if (version.major_version, version.minor_version) < (0, 2) {
        return None;
    }
    // Compositors redirect root children. A reparenting WM's client may be
    // part of its frame pixmap rather than have a separately redirected one.
    while window != server.root {
        let pixmap = conn.generate_id().ok()?;
        if conn
            .composite_name_window_pixmap(window, pixmap)
            .ok()?
            .check()
            .is_ok()
        {
            return Some((window, NamedPixmap(conn, pixmap)));
        }
        window = conn.query_tree(window).ok()?.reply().ok()?.parent;
    }
    None
}

fn attributes(server: &Xserver, window: Window) -> Result<GetWindowAttributesReply, String> {
    x(
        x(
            server.conn.get_window_attributes(window),
            "reading the X window",
        )?
        .reply(),
        "reading the X window",
    )
}

fn intersects(a: Rect, b: Rect) -> bool {
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
}

/// Reparenting WMs place the client inside a frame. Windows can obscure a
/// capture at any of those levels, including unmanaged popups above the frame.
fn obscured(server: &Xserver, mut window: Window, area: Rect) -> bool {
    while window != server.root {
        let Some(tree) = server
            .conn
            .query_tree(window)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return true;
        };
        let Some(siblings) = server
            .conn
            .query_tree(tree.parent)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return true;
        };
        if siblings
            .children
            .iter()
            .rev()
            .take_while(|&&sibling| sibling != window)
            .any(|&sibling| {
                attributes(server, sibling).is_ok_and(|a| {
                    a.map_state == MapState::VIEWABLE && a.class == WindowClass::INPUT_OUTPUT
                }) && server
                    .window_rect(sibling)
                    .is_some_and(|bounds| intersects(area, bounds))
            })
        {
            return true;
        }
        window = tree.parent;
    }
    false
}

fn palette(server: &Xserver, colormap: Colormap, indices: &[u32]) -> Result<Vec<[u8; 4]>, String> {
    let colors = x(
        x(
            server.conn.query_colors(colormap, indices),
            "reading the X colormap",
        )?
        .reply(),
        "reading the X colormap",
    )?;
    Ok(colors
        .colors
        .into_iter()
        .map(|c| {
            [
                (c.red / 257) as u8,
                (c.green / 257) as u8,
                (c.blue / 257) as u8,
                255,
            ]
        })
        .collect())
}

fn read_pixels(
    server: &Xserver,
    drawable: Drawable,
    window: &GetWindowAttributesReply,
    origin: (i16, i16),
    size: (u16, u16),
) -> Result<Pixels, String> {
    let reply = x(
        x(
            server.conn.get_image(
                ImageFormat::Z_PIXMAP,
                drawable,
                origin.0,
                origin.1,
                size.0,
                size.1,
                u32::MAX,
            ),
            "reading X pixels",
        )?
        .reply(),
        "reading X pixels",
    )?;
    let setup = server.conn.setup();
    let format = setup
        .pixmap_formats
        .iter()
        .find(|f| f.depth == reply.depth)
        .ok_or_else(|| format!("the X server has no image format for depth {}", reply.depth))?;
    let visual = setup.roots[server.screen]
        .allowed_depths
        .iter()
        .flat_map(|d| &d.visuals)
        .find(|visual| visual.visual_id == window.visual)
        .ok_or_else(|| format!("the X server does not identify visual {}", window.visual))?;
    let masks = [visual.red_mask, visual.green_mask, visual.blue_mask];
    let msb = setup.image_byte_order == ImageOrder::MSB_FIRST;
    let layout = (format.bits_per_pixel, format.scanline_pad);
    let pixels = if visual.class == VisualClass::TRUE_COLOR {
        z_pixels(&reply.data, size, layout, msb, |p| {
            [
                true_color(p, masks[0]),
                true_color(p, masks[1]),
                true_color(p, masks[2]),
                255,
            ]
        })
    } else if visual.class == VisualClass::DIRECT_COLOR && masks.iter().all(|&mask| mask != 0) {
        let shifts = masks.map(u32::trailing_zeros);
        let sizes = std::array::from_fn::<_, 3, _>(|i| (masks[i] >> shifts[i]) + 1);
        let n = sizes.into_iter().max().unwrap_or(0);
        let ramp: Vec<_> = (0..n)
            .map(|i| (0..3).fold(0, |p, c| p | ((i << shifts[c]) & masks[c])))
            .collect();
        let colors = palette(server, window.colormap, &ramp)?;
        z_pixels(&reply.data, size, layout, msb, |p| {
            let channel = |i| colors[((p & masks[i]) >> shifts[i]) as usize][i];
            [channel(0), channel(1), channel(2), 255]
        })
    } else {
        let indices: Vec<_> = (0..u32::from(visual.colormap_entries)).collect();
        let colors = palette(server, window.colormap, &indices)?;
        z_pixels(&reply.data, size, layout, msb, |p| {
            colors.get(p as usize).copied().unwrap_or([0, 0, 0, 255])
        })
    };
    pixels.ok_or_else(|| {
        format!(
            "unsupported or truncated X image (depth {}, {} bpp, {}-bit row padding)",
            reply.depth, layout.0, layout.1
        )
    })
}

pub fn capture(bus: &Bus, request: &CaptureRequest<'_, AtspiRef>) -> BackendResult<Capture> {
    let server = Xserver::connect().map_err(BackendError::failed)?;
    let client = resolve_client(&server, Some(bus), &request.target)?;
    sample(&server, client, request).map(|(capture, _)| capture)
}

pub fn stream<'a>(
    bus: Option<&Bus>,
    request: CaptureRequest<'a, AtspiRef>,
) -> BackendResult<CaptureStream<'a>> {
    let server = Xserver::connect().map_err(BackendError::failed)?;
    let client = resolve_client(&server, bus, &request.target)?;
    Ok(Box::new(move || {
        if let (Some(id), CaptureTarget::Window(window)) = (client, &request.target) {
            if server
                .window_pid(id)
                .is_some_and(|pid| window.app.pid != 0 && pid != window.app.pid)
            {
                return Err(BackendError::stale(
                    "the X window changed owners during recording",
                ));
            }
        }
        sample(&server, client, &request)
    }))
}

fn resolve_client(
    server: &Xserver,
    bus: Option<&Bus>,
    target: &CaptureTarget<'_, AtspiRef>,
) -> BackendResult<Option<Window>> {
    Ok(match target {
        CaptureTarget::Window(window) => {
            let client = if let Some(id) = native::window_id(&window.element) {
                server.native_id(id)?
            } else {
                server
                    .match_window(
                        bus.ok_or_else(|| {
                            BackendError::failed("accessibility bus is unavailable")
                        })?,
                        &server.candidates(),
                        window,
                    )
                    .ok_or_else(|| {
                        BackendError::failed(format!("no X window matches {:?}", window.title))
                    })?
            };
            Some(client)
        }
        CaptureTarget::Display(_) => None,
    })
}

fn sample(
    server: &Xserver,
    client: Option<Window>,
    request: &CaptureRequest<'_, AtspiRef>,
) -> BackendResult<CaptureSample> {
    let root_bounds = server.root_rect().map_err(BackendError::failed)?;
    let bounds = match request.target {
        CaptureTarget::Window(_) => {
            client
                .and_then(|id| server.window_rect(id))
                .ok_or_else(|| {
                    BackendError::stale("the X window no longer has a frame; list windows again")
                })?
        }
        CaptureTarget::Display(display) => display.bounds,
    };
    let area = capture_area(bounds, request.region, root_bounds).ok_or_else(|| {
        BackendError::failed("the requested capture area does not intersect the visible screen")
    })?;
    let size = (area.width as u16, area.height as u16);
    let pixels = if let Some((window, pixmap)) = client.and_then(|w| redirected_pixmap(server, w)) {
        let attributes = attributes(server, window).map_err(BackendError::failed)?;
        let geometry = x(server.conn.get_geometry(window), "reading the X window geometry")
            .and_then(|cookie| x(cookie.reply(), "reading the X window geometry"))
            .map_err(BackendError::failed)?;
        let source = if client == Some(window) { bounds } else {
            server.window_rect(window).ok_or_else(|| BackendError::stale("the X window frame is gone"))?
        };
        // Composite includes the redirected window's X border. Screen area
        // remains relative to the client's bounds, even if the frame was named.
        let offset = f64::from(geometry.border_width);
        let local = (area.x - source.x + offset, area.y - source.y + offset);
        if local.0 > f64::from(i16::MAX) || local.1 > f64::from(i16::MAX) {
            return Err(BackendError::failed("the capture origin is outside the X protocol coordinate range"));
        }
        read_pixels(server, pixmap.1, &attributes, (local.0 as i16, local.1 as i16), size)
    } else {
        if let Some(window) = client {
            if attributes(server, window).map_err(BackendError::failed)?.map_state != MapState::VIEWABLE {
                return Err(BackendError::failed("this X window is not visible; restore it before capturing"));
            }
            if obscured(server, window, area) {
                return Err(BackendError::failed("another window covers this area and the X server has no isolated pixels; inspect accessibility or capture the display instead"));
            }
        }
        if area.x > f64::from(i16::MAX) || area.y > f64::from(i16::MAX) {
            return Err(BackendError::failed("the capture origin is outside the X protocol coordinate range"));
        }
        let attributes = attributes(server, server.root).map_err(BackendError::failed)?;
        read_pixels(server, server.root, &attributes, (area.x as i16, area.y as i16), size)
    }.map_err(BackendError::failed)?;
    Ok((
        Capture {
            pixels,
            area: Some(area),
            note: None,
        },
        client.map(|_| bounds),
    ))
}
