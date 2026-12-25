use std::collections::HashMap;

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    AtomEnum, ClipOrdering, ColormapAlloc, ConfigureWindowAux, ConnectionExt as _, CreateGCAux,
    CreateWindowAux, ImageFormat, ImageOrder, PropMode, Rectangle, StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::backend::Rect;
use crate::image::Pixels;
use crate::overlay::{
    child::{Repaint, Surfaces},
    raster::argb,
};

const NAME: &[u8] = b"a11y-autopilot overlay";

pub(super) struct X11 {
    conn: RustConnection,
    root: Window,
    colormap: u32,
    visual: u32,
    msb_first: bool,
    composite: bool,
    windows: HashMap<u32, (Window, u32, u16, u16)>,
    repaint: Repaint,
}

fn message(error: impl std::fmt::Display) -> String {
    format!("X11 overlay: {error}")
}

impl X11 {
    pub(super) fn connect() -> Result<Self, String> {
        let (conn, index) = super::super::x11::connect().map_err(message)?;
        let screen = &conn.setup().roots[index];
        let visual = screen
            .allowed_depths
            .iter()
            .find(|d| d.depth == 32)
            .and_then(|d| {
                d.visuals
                    .iter()
                    .find(|v| (v.red_mask, v.green_mask, v.blue_mask) == (0xff0000, 0xff00, 0xff))
            })
            .ok_or("X11 has no ARGB overlay visual")?
            .visual_id;
        let root = screen.root;
        let msb_first = conn.setup().image_byte_order == ImageOrder::MSB_FIRST;
        let atom = conn
            .intern_atom(true, format!("_NET_WM_CM_S{index}").as_bytes())
            .map_err(message)?
            .reply()
            .map_err(message)?
            .atom;
        let composite = atom != 0
            && conn
                .get_selection_owner(atom)
                .map_err(message)?
                .reply()
                .map_err(message)?
                .owner
                != 0;
        let colormap = conn.generate_id().map_err(message)?;
        conn.create_colormap(ColormapAlloc::NONE, colormap, root, visual)
            .map_err(message)?
            .check()
            .map_err(message)?;
        Ok(Self {
            conn,
            root,
            colormap,
            visual,
            msb_first,
            composite,
            windows: HashMap::new(),
            repaint: Repaint::default(),
        })
    }

    fn surface(
        &mut self,
        id: u32,
        (x, y): (i16, i16),
        (w, h): (u16, u16),
    ) -> Result<(Window, u32), String> {
        if let Some(&(window, pixmap, width, height)) = self.windows.get(&id) {
            if width == w && height == h {
                self.conn
                    .configure_window(
                        window,
                        &ConfigureWindowAux::new()
                            .x(i32::from(x))
                            .y(i32::from(y))
                            .stack_mode(StackMode::ABOVE),
                    )
                    .map_err(message)?;
                return Ok((window, pixmap));
            }
            self.clear(id)?;
        }
        let window = self.conn.generate_id().map_err(message)?;
        let pixmap = self.conn.generate_id().map_err(message)?;
        self.conn
            .create_window(
                32,
                window,
                self.root,
                x,
                y,
                w,
                h,
                0,
                WindowClass::INPUT_OUTPUT,
                self.visual,
                &CreateWindowAux::new()
                    .override_redirect(1)
                    .colormap(self.colormap)
                    .border_pixel(0)
                    .background_pixel(0),
            )
            .map_err(message)?
            .check()
            .map_err(message)?;
        self.windows.insert(id, (window, pixmap, w, h));
        self.conn
            .create_pixmap(32, pixmap, window, w, h)
            .map_err(message)?
            .check()
            .map_err(message)?;
        self.conn
            .change_property8(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                NAME,
            )
            .map_err(message)?;
        self.conn
            .shape_rectangles(
                shape::SO::SET,
                shape::SK::INPUT,
                ClipOrdering::UNSORTED,
                window,
                0,
                0,
                &[],
            )
            .map_err(message)?
            .check()
            .map_err(message)?;
        Ok((window, pixmap))
    }
}

impl Surfaces for X11 {
    fn show(&mut self, id: u32, rect: Rect, pixels: &Pixels) -> Result<(), String> {
        let x = i16::try_from(rect.x.round() as i64).map_err(message)?;
        let y = i16::try_from(rect.y.round() as i64).map_err(message)?;
        let w = u16::try_from(pixels.width).map_err(message)?;
        let h = u16::try_from(pixels.height).map_err(message)?;
        let (window, pixmap) = self.surface(id, (x, y), (w, h))?;
        let mut regions = Vec::new();
        let mut bytes = Vec::with_capacity(pixels.rgba.len());
        let stride = usize::from(w) * 4;
        for (y, row) in pixels.rgba.chunks_exact(stride).enumerate() {
            let mut start = None;
            for (x, pixel) in row.chunks_exact(4).enumerate() {
                let color = if self.composite {
                    argb(pixel)
                } else {
                    u32::from_be_bytes([255, pixel[0], pixel[1], pixel[2]])
                };
                bytes.extend_from_slice(&if self.msb_first {
                    color.to_be_bytes()
                } else {
                    color.to_le_bytes()
                });
                if !self.composite {
                    if pixel[3] >= 64 {
                        start.get_or_insert(x);
                    } else if let Some(start) = start.take() {
                        regions.push(Rectangle {
                            x: start as i16,
                            y: y as i16,
                            width: (x - start) as u16,
                            height: 1,
                        });
                    }
                }
            }
            if let Some(start) = start {
                regions.push(Rectangle {
                    x: start as i16,
                    y: y as i16,
                    width: w - start as u16,
                    height: 1,
                });
            }
        }
        let gc = self.conn.generate_id().map_err(message)?;
        self.conn
            .create_gc(gc, pixmap, &CreateGCAux::new())
            .map_err(message)?;
        let rows = ((self.conn.maximum_request_bytes().saturating_sub(128)) / stride).max(1);
        for (i, chunk) in bytes.chunks(rows * stride).enumerate() {
            self.conn
                .put_image(
                    ImageFormat::Z_PIXMAP,
                    pixmap,
                    gc,
                    w,
                    (chunk.len() / stride) as u16,
                    0,
                    (i * rows) as i16,
                    0,
                    32,
                    chunk,
                )
                .map_err(message)?;
        }
        self.conn.free_gc(gc).map_err(message)?;
        if !self.composite {
            let limit = ((self.conn.maximum_request_bytes().saturating_sub(128)) / 8).max(1);
            // Replace the old shape directly instead of unpainting the tile
            // between the old shape and the first chunk of the new one.
            for (i, chunk) in std::iter::once(regions.get(..limit).unwrap_or(&regions))
                .chain(regions.chunks(limit).skip(1))
                .enumerate()
            {
                self.conn
                    .shape_rectangles(
                        if i == 0 { shape::SO::SET } else { shape::SO::UNION },
                        shape::SK::BOUNDING,
                        ClipOrdering::UNSORTED,
                        window,
                        0,
                        0,
                        chunk,
                    )
                    .map_err(message)?;
            }
        }
        self.conn
            .change_window_attributes(
                window,
                &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                    .background_pixmap(pixmap),
            )
            .map_err(message)?;
        self.conn
            .clear_area(false, window, 0, 0, 0, 0)
            .map_err(message)?;
        self.conn.map_window(window).map_err(message)?;
        self.conn.flush().map_err(message)
    }

    fn clear(&mut self, id: u32) -> Result<(), String> {
        if let Some((window, pixmap, ..)) = self.windows.remove(&id) {
            self.conn.destroy_window(window).map_err(message)?;
            self.conn.free_pixmap(pixmap).map_err(message)?;
            self.conn.flush().map_err(message)?;
            self.repaint.removed();
        }
        Ok(())
    }

    fn sync(&mut self) -> Result<(), String> {
        self.conn
            .get_input_focus()
            .map_err(message)?
            .reply()
            .map_err(message)?;
        Ok(())
    }

    fn sync_hidden(&mut self, _: Option<Rect>) -> Result<(), String> {
        self.sync()?;
        self.repaint.wait();
        Ok(())
    }

    fn reduced_motion(&self) -> bool {
        crate::overlay::child::linux_reduced_motion()
    }
}
