use std::collections::{BTreeSet, HashMap};
use std::io::{BufWriter, Write};
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_output, wl_region, wl_registry, wl_shm, wl_shm_pool,
    wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::presentation_time::client::{
    wp_presentation as presentation, wp_presentation_feedback as feedback,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1 as xdg, zxdg_output_v1 as xout,
};
use wayland_protocols_plasma::dpms::client::{
    org_kde_kwin_dpms as dpms, org_kde_kwin_dpms_manager as power,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1 as shell, zwlr_layer_surface_v1 as layer,
};

use crate::backend::Rect;
use crate::image::Pixels;
use crate::overlay::{child::Surfaces, paint_log::PaintLog, raster::argb};

use super::wire::{self, Sync};

// KWin interprets this layer-shell namespace as a utility surface. Its
// open/close effects must not retain an animation of a removed annotation.
const NAMESPACE: &str = "utility";
const FENCE: u32 = u32::MAX;
const PAINT_TIMEOUT: Duration = Duration::from_millis(600);
const PRESENTED: u8 = 1;
const DISCARDED: u8 = 2;

#[derive(Clone, Default)]
struct Paint(Arc<AtomicU8>);

impl Paint {
    fn finish(&self, result: u8) {
        self.0.store(result, Ordering::Relaxed);
    }

    fn state(&self) -> u8 {
        self.0.load(Ordering::Relaxed)
    }
}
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
    logged: bool,
    dpms: Option<dpms::OrgKdeKwinDpms>,
    next_power: Option<bool>,
    asleep: bool,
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
    mapped: bool,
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
    presentation: Option<presentation::WpPresentation>,
    kwin: bool,
    power: Option<power::OrgKdeKwinDpmsManager>,
    xdg: Option<xdg::ZxdgOutputManagerV1>,
    outputs: HashMap<u32, Output>,
    layers: HashMap<Key, Layer>,
}

pub(in crate::backend::linux) struct Wayland {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    removed: BTreeSet<u32>,
    paint_log: Option<PaintLog>,
}

impl Wayland {
    pub(in crate::backend::linux) fn connect() -> Result<Self, String> {
        let mut wayland = Self::connect_before(Instant::now() + Duration::from_secs(2))?;
        wayland.paint_log = PaintLog::inherited()?;
        Ok(wayland)
    }

    fn connect_before(deadline: Instant) -> Result<Self, String> {
        let conn = Connection::connect_to_env()
            .map_err(|e| format!("cannot connect to Wayland for overlays: {e}"))?;
        let queue = conn.new_event_queue();
        conn.display().get_registry(&queue.handle(), ());
        let mut this = Self {
            conn,
            queue,
            state: State::default(),
            removed: BTreeSet::new(),
            paint_log: None,
        };
        this.sync_before(deadline)?;
        if this.state.shell.is_none() {
            return Err(
                "this Wayland compositor does not advertise wlr-layer-shell overlays".into(),
            );
        }
        this.sync_before(deadline)?;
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
            self.remove(key);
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
                mapped: false,
            },
        );
        Ok(())
    }

    fn attach(&mut self, key: Key, source: &Pixels, offset: (i32, i32), fence: Option<Paint>) -> Result<(), String> {
        let layer = self
            .state
            .layers
            .get_mut(&key)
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
        if key.0 != FENCE {
            if let Some(log) = &self.paint_log {
                let output = self.state.outputs.get_mut(&key.1).ok_or("the overlay output disconnected")?;
                if !output.logged {
                    // Write before committing, even if the process is killed
                    // before it can reply or the Wayland socket is flushed.
                    log.set(key.1, true)?;
                    output.logged = true;
                }
            }
        }
        layer.surface.attach(Some(&buffer), 0, 0);
        if let Some(fence) = fence {
            request_paint(self.state.presentation.as_ref(), &layer.surface, &qh, fence);
        }
        layer.surface.damage(0, 0, w as i32, h as i32);
        layer.surface.commit();
        layer.mapped = true;
        Ok(())
    }

    fn sync_before(&mut self, deadline: Instant) -> Result<(), String> {
        self.ensure_output_names();
        wire::roundtrip_before(&self.conn, &mut self.queue, &mut self.state, deadline)
    }

    fn remove(&mut self, key: Key) {
        if let Some(layer) = self.state.layers.remove(&key) {
            if layer.mapped && key.0 != FENCE {
                self.removed.insert(key.1);
            }
            layer.destroy();
        }
    }

    fn sync_power(&mut self, deadline: Instant) -> Result<(), String> {
        if let Some(manager) = &self.state.power {
            for (&id, output) in &mut self.state.outputs {
                if output.dpms.is_none() {
                    output.dpms = Some(manager.get(&output.proxy, &self.queue.handle(), id));
                }
            }
        }
        self.sync_before(deadline)
    }

    /// Request presentation only on affected outputs in the capture. A powered
    /// down output cannot present, so keep its fence pending until it wakes.
    fn painted(&mut self, outputs: &mut BTreeSet<u32>, area: Option<Rect>, deadline: Instant) -> Result<(), String> {
        outputs.retain(|id| self.state.outputs.contains_key(id));
        if !outputs.iter().any(|id| needs_paint(area, self.state.outputs[id].rect(), false)) {
            return Ok(());
        }
        self.sync_power(deadline)?;
        outputs.retain(|id| self.state.outputs.contains_key(id));
        let mut fences = Vec::new();
        for &id in outputs.iter() {
            let output = &self.state.outputs[&id];
            if needs_paint(area, output.rect(), output.asleep) {
                let key = (FENCE, id);
                self.layer(key, 0, 0, (1, 1))?;
                fences.push((key, Paint::default()));
            }
        }
        if fences.is_empty() {
            return Ok(());
        }
        let pixels = Pixels::new(1, 1, vec![0; 4]).unwrap();
        let result = (|| {
            if !wire::dispatch(&mut self.queue, &mut self.state, |s| {
                fences.iter().all(|(key, _)| !s.awake(key.1) || s.layers.get(key).is_none_or(|layer| layer.ready || layer.failed))
            }, deadline, None)? {
                return Err("the compositor did not configure the annotation paint fence".into());
            }
            for (key, signal) in &fences {
                if self.state.awake(key.1) {
                    self.attach(*key, &pixels, (0, 0), Some(signal.clone()))?;
                }
            }
            if !wire::dispatch(&mut self.queue, &mut self.state, |s| {
                fences.iter().all(|(key, signal)| !s.awake(key.1) || signal.state() != 0)
            }, deadline, None)? {
                return Err("the compositor did not confirm that the annotations disappeared".into());
            }
            if fences.iter().any(|(key, signal)| self.state.awake(key.1) && signal.state() == DISCARDED) {
                return Err("the compositor discarded the annotation paint fence".into());
            }
            Ok(())
        })();
        for (key, signal) in fences {
            if signal.state() == PRESENTED || !self.state.outputs.contains_key(&key.1) {
                outputs.remove(&key.1);
            }
            self.remove(key);
        }
        self.queue.flush().map_err(|e| e.to_string())?;
        result
    }
}

fn needs_paint(area: Option<Rect>, output: Rect, asleep: bool) -> bool {
    !asleep && area.is_none_or(|area| {
        !output.is_usable() || (area.x < output.x + output.width && output.x < area.x + area.width
            && area.y < output.y + output.height && output.y < area.y + area.height)
    })
}

impl State {
    fn awake(&self, id: u32) -> bool {
        self.outputs.get(&id).is_some_and(|output| !output.asleep)
    }
}

/// An exited child cannot acknowledge removal. Its journal contains only the
/// outputs on which it submitted a real buffer that may still need repainting.
pub(crate) fn confirm_exited(exited: &mut Vec<(u32, PaintLog)>, area: Option<Rect>) -> Result<(), String> {
    let mut surface = Wayland::connect_before(Instant::now() + PAINT_TIMEOUT)?;
    let layout: Vec<_> = surface.state.outputs.iter().map(|(&id, output)| (id, output.rect())).collect();
    settle_exited(exited, &layout, area, |exited, pending| {
        if surface.state.kwin {
            let snapshot = super::kwin::KWin::connect()?.snapshot()?;
            if snapshot.windows.iter().any(|w| exited.iter().any(|(pid, _)| i64::from(*pid) == i64::from(w.pid))) {
                return Err("KWin did not remove the exited annotation process from its scene".into());
            }
        }
        surface.painted(pending, area, Instant::now() + PAINT_TIMEOUT)
    })
}

fn settle_exited(
    exited: &mut Vec<(u32, PaintLog)>,
    layout: &[(u32, Rect)],
    area: Option<Rect>,
    confirm: impl FnOnce(&[(u32, PaintLog)], &mut BTreeSet<u32>) -> Result<(), String>,
) -> Result<(), String> {
    let mut outputs = BTreeSet::new();
    for (_, log) in exited.iter() {
        for &(id, rect) in layout {
            if needs_paint(area, rect, false) && log.contains(id)? {
                outputs.insert(id);
            }
        }
    }
    let mut pending = outputs.clone();
    let result = if pending.is_empty() { Ok(()) } else { confirm(exited, &mut pending) };
    let mut i = 0;
    while let Some((_, log)) = exited.get(i) {
        for &id in outputs.difference(&pending) {
            if log.contains(id)? {
                log.set(id, false)?;
            }
        }
        let still_pending = layout.iter().try_fold(false, |found, &(id, _)| {
            if found { Ok(true) } else { log.contains(id) }
        })?;
        if still_pending {
            i += 1;
        } else {
            exited.swap_remove(i);
        }
    }
    result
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
            self.remove(key);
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
            self.attach(key, pixels, offset, None)?;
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
                self.remove(key);
            }
            self.queue.flush().map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn sync(&mut self) -> Result<(), String> {
        self.sync_before(Instant::now() + Duration::from_secs(2))
    }

    fn sync_cleared(&mut self) -> Result<(), String> {
        self.sync_hidden(None)
    }

    fn sync_hidden(&mut self, area: Option<Rect>) -> Result<(), String> {
        if self.removed.is_empty() {
            return Ok(());
        }
        let mut pending = std::mem::take(&mut self.removed);
        let result = self.painted(&mut pending, area, Instant::now() + PAINT_TIMEOUT);
        self.removed = pending;
        if let Some(log) = &self.paint_log {
            for (&id, output) in &mut self.state.outputs {
                if output.logged && !self.removed.contains(&id)
                    && !self.state.layers.iter().any(|(key, layer)| key.1 == id && layer.mapped)
                {
                    log.set(id, false)?;
                    output.logged = false;
                }
            }
            if self.state.outputs.values().all(|output| !output.logged) {
                log.reset()?;
            }
        }
        result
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
                "wp_presentation" => s.presentation = Some(r.bind(name, 1, qh, ())),
                "org_kde_plasma_shell" => s.kwin = true,
                "org_kde_kwin_dpms_manager" => s.power = Some(r.bind(name, 1, qh, ())),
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
                            logged: false,
                            dpms: None,
                            next_power: None,
                            asleep: false,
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
                    if let Some(dpms) = o.dpms {
                        dpms.release();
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

impl Dispatch<dpms::OrgKdeKwinDpms, u32> for State {
    fn event(s: &mut Self, _: &dpms::OrgKdeKwinDpms, event: dpms::Event, id: &u32, _: &Connection, _: &QueueHandle<Self>) {
        if let Some(output) = s.outputs.get_mut(id) {
            match event {
                dpms::Event::Mode { mode } => {
                    output.next_power = match dpms::Mode::try_from(mode) {
                        Ok(dpms::Mode::On) => Some(false),
                        Ok(_) => Some(true),
                        Err(_) => None,
                    };
                }
                dpms::Event::Done => output.asleep = output.next_power.take().unwrap_or(output.asleep),
                _ => (),
            }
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

fn request_paint(
    presentation: Option<&presentation::WpPresentation>,
    surface: &wl_surface::WlSurface,
    queue: &QueueHandle<State>,
    paint: Paint,
) {
    if let Some(presentation) = presentation {
        presentation.feedback(surface, queue, paint);
    } else {
        surface.frame(queue, paint);
    }
}

impl Dispatch<feedback::WpPresentationFeedback, Paint> for State {
    fn event(
        _: &mut Self,
        _: &feedback::WpPresentationFeedback,
        event: feedback::Event,
        signal: &Paint,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            feedback::Event::Presented { .. } => signal.finish(PRESENTED),
            feedback::Event::Discarded => signal.finish(DISCARDED),
            _ => (),
        }
    }
}

impl Dispatch<wl_callback::WlCallback, Paint> for State {
    fn event(
        _: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        signal: &Paint,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        signal.finish(PRESENTED);
    }
}

delegate_noop!(State: ignore power::OrgKdeKwinDpmsManager);
delegate_noop!(State: ignore presentation::WpPresentation);
delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_region::WlRegion);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore shell::ZwlrLayerShellV1);
delegate_noop!(State: ignore xdg::ZxdgOutputManagerV1);

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn hide_without_a_mapped_layer_needs_no_compositor_response() {
        let (client, compositor) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let mut wayland = Wayland {
            queue: conn.new_event_queue(),
            conn,
            state: State::default(),
            removed: BTreeSet::new(),
            paint_log: None,
        };
        drop(compositor);
        wayland.sync_hidden(None).unwrap();
    }

    #[test]
    fn a_stalled_output_does_not_poison_later_captures() {
        let primary = Rect::new(0.0, 0.0, 800.0, 600.0);
        let secondary = Rect::new(800.0, 0.0, 800.0, 600.0);
        let untouched = Rect::new(1600.0, 0.0, 800.0, 600.0);
        let layout = [(11, primary), (12, secondary), (13, untouched)];
        let log = PaintLog::inherit(&mut std::process::Command::new("unused")).unwrap();
        log.set(11, true).unwrap();
        log.set(12, true).unwrap();
        let mut exited = vec![(271, log)];

        let error = settle_exited(&mut exited, &layout, None, |_, pending| {
            assert_eq!(*pending, BTreeSet::from([11, 12]));
            pending.remove(&11); // the secondary output never sends a frame
            Err("presentation timed out".into())
        }).unwrap_err();
        assert_eq!(error, "presentation timed out");

        settle_exited(&mut exited, &layout, Some(primary), |_, _| panic!("the primary already presented")).unwrap();
        assert_eq!(exited.len(), 1); // the stalled output was not forgotten
        settle_exited(&mut exited, &layout, Some(secondary), |_, pending| {
            assert_eq!(*pending, BTreeSet::from([12]));
            pending.clear(); // this time the secondary presented
            Ok(())
        }).unwrap();
        assert!(exited.is_empty());
    }
}
