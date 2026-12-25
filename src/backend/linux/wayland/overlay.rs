use std::collections::HashMap;
use std::io::{BufWriter, Write};
use std::os::fd::AsFd;

use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_output, wl_region, wl_registry, wl_shm, wl_shm_pool,
    wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1 as xdg, zxdg_output_v1 as xout,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1 as shell, zwlr_layer_surface_v1 as layer,
};

use crate::backend::Rect;
use crate::image::Pixels;
use crate::overlay::{
    child::{Repaint, Surfaces},
    raster::argb,
};

use super::wire::{self, Sync};

const NAMESPACE: &str = "a11y-autopilot-overlay";
type Key = (u32, u32);

struct Output {
    proxy: wl_output::WlOutput,
    logical: Option<xout::ZxdgOutputV1>,
    position: (i32, i32),
    geometry: (i32, i32),
    size: (i32, i32),
    mode: (i32, i32),
    scale: i32,
    rotated: bool,
}

impl Output {
    fn rect(&self) -> Rect {
        let ((x, y), (w, h)) = if self.size.0 > 0 && self.size.1 > 0 {
            (self.position, self.size)
        } else {
            let (mut w, mut h) = self.mode;
            if self.rotated {
                std::mem::swap(&mut w, &mut h);
            }
            (
                self.geometry,
                (w / self.scale.max(1), h / self.scale.max(1)),
            )
        };
        Rect::new(x.into(), y.into(), w.into(), h.into())
    }
}

struct Layer {
    proxy: layer::ZwlrLayerSurfaceV1,
    surface: wl_surface::WlSurface,
    ready: bool,
    failed: bool,
    size: (u32, u32),
}

impl Layer {
    fn destroy(self) {
        self.proxy.destroy();
        self.surface.destroy();
    }
}

#[derive(Default)]
struct State {
    compositor: Option<wl_compositor::WlCompositor>,
    shell: Option<shell::ZwlrLayerShellV1>,
    shm: Option<wl_shm::WlShm>,
    xdg: Option<xdg::ZxdgOutputManagerV1>,
    outputs: HashMap<u32, Output>,
    layers: HashMap<Key, Layer>,
}

pub(in crate::backend::linux) struct Wayland {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    repaint: Repaint,
}

impl Wayland {
    pub(in crate::backend::linux) fn connect() -> Result<Self, String> {
        let conn = Connection::connect_to_env()
            .map_err(|e| format!("cannot connect to Wayland for overlays: {e}"))?;
        let queue = conn.new_event_queue();
        conn.display().get_registry(&queue.handle(), ());
        let mut this = Self {
            conn,
            queue,
            state: State::default(),
            repaint: Repaint::default(),
        };
        this.sync()?;
        if this.state.shell.is_none() {
            return Err(
                "this Wayland compositor does not advertise wlr-layer-shell overlays".into(),
            );
        }
        this.sync()?;
        Ok(this)
    }

    fn ensure_output_names(&mut self) {
        if let Some(xdg) = self.state.xdg.as_ref() {
            for (&id, output) in &mut self.state.outputs {
                if output.logical.is_none() {
                    output.logical =
                        Some(xdg.get_xdg_output(&output.proxy, &self.queue.handle(), id));
                }
            }
        }
    }

    fn layer(&mut self, key: Key, x: i32, y: i32, size: (u32, u32)) -> Result<(), String> {
        if self
            .state
            .layers
            .get(&key)
            .is_some_and(|layer| layer.failed || layer.size != size)
        {
            self.state.layers.remove(&key).unwrap().destroy();
        }
        if let Some(layer) = self.state.layers.get(&key) {
            layer.proxy.set_margin(y, 0, 0, x);
            return Ok(());
        }
        let c = self
            .state
            .compositor
            .as_ref()
            .ok_or("Wayland has no wl_compositor for overlays")?;
        let shell = self
            .state
            .shell
            .as_ref()
            .ok_or("Wayland has no layer shell for overlays")?;
        let output = self
            .state
            .outputs
            .get(&key.1)
            .ok_or("the overlay output disconnected")?;
        let qh = self.queue.handle();
        let input = c.create_region(&qh, ());
        let surface = c.create_surface(&qh, ());
        surface.set_input_region(Some(&input));
        input.destroy();
        let proxy = shell.get_layer_surface(
            &surface,
            Some(&output.proxy),
            shell::Layer::Overlay,
            NAMESPACE.into(),
            &qh,
            key,
        );
        proxy.set_size(size.0, size.1);
        proxy.set_anchor(layer::Anchor::Top | layer::Anchor::Left);
        proxy.set_margin(y, 0, 0, x);
        proxy.set_exclusive_zone(-1);
        proxy.set_keyboard_interactivity(layer::KeyboardInteractivity::None);
        surface.commit();
        self.state.layers.insert(
            key,
            Layer {
                proxy,
                surface,
                ready: false,
                failed: false,
                size,
            },
        );
        Ok(())
    }

    fn attach(&mut self, key: Key, source: &Pixels, offset: (i32, i32)) -> Result<(), String> {
        let layer = self
            .state
            .layers
            .get(&key)
            .ok_or("the overlay output disconnected")?;
        if layer.failed {
            return Err("the compositor refused the overlay's configured size".into());
        }
        let (w, h) = layer.size;
        let shm = self
            .state
            .shm
            .as_ref()
            .ok_or("Wayland has no wl_shm for overlays")?;
        let mut file = BufWriter::new(wire::memfd(c"a11y-autopilot-overlay")?);
        let mut row = Vec::with_capacity(w as usize * 4);
        for y in 0..h as i32 {
            row.clear();
            for x in 0..w as i32 {
                let px = x + offset.0;
                let py = y + offset.1;
                let val = if px >= 0
                    && py >= 0
                    && (px as u32) < source.width
                    && (py as u32) < source.height
                {
                    let i = (py as usize * source.width as usize + px as usize) * 4;
                    argb(&source.rgba[i..i + 4])
                } else {
                    0
                };
                row.extend_from_slice(&val.to_ne_bytes());
            }
            file.write_all(&row).map_err(|e| e.to_string())?;
        }
        file.flush().map_err(|e| e.to_string())?;
        let qh = self.queue.handle();
        let pool = shm.create_pool(file.get_ref().as_fd(), (w * h * 4) as i32, &qh, ());
        let buffer = pool.create_buffer(
            0,
            w as i32,
            h as i32,
            (w * 4) as i32,
            wl_shm::Format::Argb8888,
            &qh,
            (),
        );
        pool.destroy();
        layer.surface.attach(Some(&buffer), 0, 0);
        layer.surface.damage(0, 0, w as i32, h as i32);
        layer.surface.commit();
        Ok(())
    }
}

impl Surfaces for Wayland {
    fn show(&mut self, id: u32, rect: Rect, pixels: &Pixels) -> Result<(), String> {
        self.sync()?;
        let origin = (rect.x.round() as i32, rect.y.round() as i32);
        let placements: Vec<_> = self
            .state
            .outputs
            .iter()
            .filter_map(|(&output, o)| {
                let r = o.rect();
                let ox = r.x as i32;
                let oy = r.y as i32;
                let x = ox.max(origin.0);
                let y = oy.max(origin.1);
                let w = (ox + r.width as i32).min(origin.0 + pixels.width as i32) - x;
                let h = (oy + r.height as i32).min(origin.1 + pixels.height as i32) - y;
                (w > 0 && h > 0).then_some((
                    (id, output),
                    x - ox,
                    y - oy,
                    (w as u32, h as u32),
                    (x - origin.0, y - origin.1),
                ))
            })
            .collect();
        let stale: Vec<_> = self
            .state
            .layers
            .keys()
            .copied()
            .filter(|key| key.0 == id && !placements.iter().any(|place| place.0 == *key))
            .collect();
        for key in stale {
            self.state.layers.remove(&key).unwrap().destroy();
        }
        // A partially off-screen window may have tiles which intersect no output.
        if placements.is_empty() {
            return Ok(());
        }
        for &(key, x, y, size, _) in &placements {
            self.layer(key, x, y, size)?;
        }
        if placements.iter().any(|p| !self.state.layers[&p.0].ready) {
            wire::until(&mut self.queue, &mut self.state, |s| {
                placements.iter().all(|p| {
                    s.layers
                        .get(&p.0)
                        .is_none_or(|layer| layer.ready || layer.failed)
                })
            })?;
        }
        for (key, _, _, _, offset) in placements {
            self.attach(key, pixels, offset)?;
        }
        self.queue.flush().map_err(|e| e.to_string())
    }

    fn clear(&mut self, id: u32) -> Result<(), String> {
        let keys: Vec<_> = self
            .state
            .layers
            .keys()
            .copied()
            .filter(|key| key.0 == id)
            .collect();
        if !keys.is_empty() {
            for key in keys {
                self.state.layers.remove(&key).unwrap().destroy();
            }
            self.queue.flush().map_err(|e| e.to_string())?;
            self.repaint.removed();
        }
        Ok(())
    }

    fn sync(&mut self) -> Result<(), String> {
        self.ensure_output_names();
        wire::roundtrip(&self.conn, &mut self.queue, &mut self.state)
    }

    fn sync_hidden(&mut self) -> Result<(), String> {
        self.sync()?;
        self.repaint.wait();
        Ok(())
    }

    fn reduced_motion(&self) -> bool {
        crate::overlay::child::linux_reduced_motion()
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        s: &mut Self,
        r: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" => s.compositor = Some(r.bind(name, 1, qh, ())),
                "zwlr_layer_shell_v1" => s.shell = Some(r.bind(name, 1, qh, ())),
                "wl_shm" => s.shm = Some(r.bind(name, 1, qh, ())),
                "zxdg_output_manager_v1" => s.xdg = Some(r.bind(name, version.min(2), qh, ())),
                "wl_output" => {
                    let proxy = r.bind(name, version.min(3), qh, name);
                    s.outputs.insert(
                        name,
                        Output {
                            proxy,
                            logical: None,
                            position: (0, 0),
                            geometry: (0, 0),
                            size: (0, 0),
                            mode: (0, 0),
                            scale: 1,
                            rotated: false,
                        },
                    );
                }
                _ => (),
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(o) = s.outputs.remove(&name) {
                    if let Some(logical) = o.logical {
                        logical.destroy();
                    }
                    if o.proxy.version() >= 3 {
                        o.proxy.release();
                    }
                    let keys: Vec<_> = s
                        .layers
                        .keys()
                        .copied()
                        .filter(|key| key.1 == name)
                        .collect();
                    for key in keys {
                        s.layers.remove(&key).unwrap().destroy();
                    }
                }
            }
            _ => (),
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for State {
    fn event(
        s: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(o) = s.outputs.get_mut(id) else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                x, y, transform, ..
            } => {
                o.geometry = (x, y);
                o.rotated = matches!(
                    transform,
                    WEnum::Value(
                        wl_output::Transform::_90
                            | wl_output::Transform::_270
                            | wl_output::Transform::Flipped90
                            | wl_output::Transform::Flipped270
                    )
                );
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => o.mode = (width, height),
            wl_output::Event::Scale { factor } => o.scale = factor,
            _ => (),
        }
    }
}

impl Dispatch<xout::ZxdgOutputV1, u32> for State {
    fn event(
        s: &mut Self,
        _: &xout::ZxdgOutputV1,
        event: xout::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(o) = s.outputs.get_mut(id) else {
            return;
        };
        match event {
            xout::Event::LogicalPosition { x, y } => o.position = (x, y),
            xout::Event::LogicalSize { width, height } => o.size = (width, height),
            _ => (),
        }
    }
}

impl Dispatch<layer::ZwlrLayerSurfaceV1, Key> for State {
    fn event(
        s: &mut Self,
        proxy: &layer::ZwlrLayerSurfaceV1,
        event: layer::Event,
        key: &Key,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(l) = s.layers.get_mut(key).filter(|l| &l.proxy == proxy) else {
            return;
        };
        match event {
            layer::Event::Configure {
                serial,
                width,
                height,
            } => {
                proxy.ack_configure(serial);
                l.ready = true;
                l.failed = (width != 0 && width != l.size.0) || (height != 0 && height != l.size.1);
            }
            layer::Event::Closed => l.failed = true,
            _ => (),
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(
        _: &mut Self,
        b: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            b.destroy();
        }
    }
}

impl Dispatch<wl_callback::WlCallback, Sync> for State {
    fn event(
        _: &mut Self,
        proxy: &wl_callback::WlCallback,
        event: wl_callback::Event,
        signal: &Sync,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        wire::done(proxy, event, signal);
    }
}

delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_region::WlRegion);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore shell::ZwlrLayerShellV1);
delegate_noop!(State: ignore xdg::ZxdgOutputManagerV1);
