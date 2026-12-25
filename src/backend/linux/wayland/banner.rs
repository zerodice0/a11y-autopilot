//! A non-interactive overlay on every Wayland output.

use std::io::Write;
use std::os::fd::{AsFd, AsRawFd};

use ab_glyph::FontRef;
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_output, wl_region, wl_registry, wl_shm, wl_shm_pool,
    wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1 as shell, zwlr_layer_surface_v1 as layer,
};

use super::super::banner::{
    answer, banner_font, ready, render_text, wait_command, BACKGROUND, STRIP_HEIGHT,
};
use super::umbriel::BANNER_NAMESPACE;
use super::wire::{self, Sync};

type Buffer = (u32, Vec<(u8, u8, u8)>);

#[derive(Default)]
struct Desktop {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    shell: Option<shell::ZwlrLayerShellV1>,
    outputs: Vec<(u32, wl_output::WlOutput)>,
    strips: Vec<Strip>,
    text: Option<Buffer>,
    error: Option<String>,
}

struct Strip {
    global: u32,
    layer: layer::ZwlrLayerSurfaceV1,
    surface: wl_surface::WlSurface,
    presented: bool,
}

impl Desktop {
    fn add_strips(&mut self, qh: &QueueHandle<Self>) -> Result<(), String> {
        let compositor = self
            .compositor
            .as_ref()
            .ok_or("the Wayland compositor does not advertise wl_compositor")?;
        let shell = self.shell.as_ref().ok_or(
            "this Wayland compositor has no wlr-layer-shell overlay for the takeover banner",
        )?;
        let input = compositor.create_region(qh, ());
        for (global, output) in &self.outputs {
            if self.strips.iter().any(|strip| strip.global == *global) {
                continue;
            }
            let surface = compositor.create_surface(qh, ());
            surface.set_input_region(Some(&input));
            let layer = shell.get_layer_surface(
                &surface,
                Some(output),
                shell::Layer::Overlay,
                BANNER_NAMESPACE.into(),
                qh,
                *global,
            );
            layer.set_size(0, u32::from(STRIP_HEIGHT));
            layer.set_anchor(layer::Anchor::Top | layer::Anchor::Left | layer::Anchor::Right);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(layer::KeyboardInteractivity::None);
            surface.commit();
            self.strips.push(Strip {
                global: *global,
                layer,
                surface,
                presented: false,
            });
        }
        input.destroy();
        Ok(())
    }

    fn paint(
        &mut self,
        global: u32,
        width: u32,
        height: u32,
        qh: &QueueHandle<Self>,
    ) -> Result<(), String> {
        let strip = self
            .strips
            .iter_mut()
            .find(|s| s.global == global)
            .ok_or("the takeover strip's output went away")?;
        let height = if height == 0 {
            u32::from(STRIP_HEIGHT)
        } else {
            height
        };
        if width == 0 || width > 32768 || height > 1024 {
            return Err("the Wayland output supplied invalid takeover banner dimensions".into());
        }
        let shm = self
            .shm
            .as_ref()
            .ok_or("the Wayland compositor does not advertise wl_shm")?;
        let mut bytes = Vec::with_capacity((width * height * 4) as usize);
        let text_width = self.text.as_ref().map_or(0, |(w, _)| *w);
        let left = width.saturating_sub(text_width) / 2;
        for y in 0..height {
            for x in 0..width {
                let (r, g, b) = self
                    .text
                    .as_ref()
                    .and_then(|(w, image)| {
                        let col = x.checked_sub(left)?;
                        if col >= *w {
                            return None;
                        }
                        image.get((y * *w + col) as usize).copied()
                    })
                    .unwrap_or(BACKGROUND);
                bytes.extend_from_slice(&u32::from_be_bytes([255, r, g, b]).to_ne_bytes());
            }
        }
        let mut file = wire::memfd(c"a11y-autopilot-banner")?;
        file.write_all(&bytes)
            .map_err(|e| format!("cannot write the Wayland takeover banner: {e}"))?;
        let pool = shm.create_pool(file.as_fd(), bytes.len() as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            (width * 4) as i32,
            wl_shm::Format::Xrgb8888,
            qh,
            (),
        );
        pool.destroy();
        strip.surface.attach(Some(&buffer), 0, 0);
        strip.surface.damage(0, 0, width as i32, height as i32);
        if !strip.presented {
            strip.surface.frame(qh, global);
        }
        strip.surface.commit();
        Ok(())
    }
}

fn prepare_font() -> Result<Buffer, String> {
    let (text, file) = banner_font().ok_or("no installed font can draw the takeover message")?;
    let font: FontRef<'_> = file.font().ok_or("cannot open the takeover message font")?;
    Ok(render_text(&font, text, u32::from(STRIP_HEIGHT)))
}

fn prepare() -> Result<(Connection, EventQueue<Desktop>, Desktop), String> {
    let conn = Connection::connect_to_env()
        .map_err(|e| format!("cannot connect to Wayland for the takeover banner: {e}"))?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut desktop = Desktop::default();
    wire::roundtrip(&conn, &mut queue, &mut desktop)?;
    if desktop.shell.is_none() {
        return Err("this Wayland compositor has no wlr-layer-shell overlay for the takeover banner".into());
    }
    desktop.text = Some(prepare_font()?);
    Ok((conn, queue, desktop))
}

fn show_strips(queue: &mut EventQueue<Desktop>, desktop: &mut Desktop) -> Result<(), String> {
    if desktop.outputs.is_empty() {
        return Err("there are no Wayland outputs for the takeover banner".into());
    }
    loop {
        desktop.add_strips(&queue.handle())?;
        // An output can appear while the previous set is presenting frames.
        wire::until(queue, desktop, |desktop| {
            desktop.error.is_some()
                || desktop.outputs.len() != desktop.strips.len()
                || desktop.strips.iter().all(|strip| strip.presented)
        })?;
        if let Some(error) = desktop.error.take() {
            return Err(error);
        }
        if desktop.outputs.len() == desktop.strips.len() {
            return Ok(());
        }
    }
}

pub(in crate::backend::linux) fn show() -> Result<(), String> {
    let (_conn, mut queue, mut desktop) = prepare()?;
    show_strips(&mut queue, &mut desktop)?;
    let qh = queue.handle();
    ready();
    loop {
        queue
            .blocking_dispatch(&mut desktop)
            .map_err(|e| format!("Wayland takeover banner stopped: {e}"))?;
        if let Some(error) = desktop.error.take() {
            return Err(error);
        }
        desktop.add_strips(&qh)?;
        queue
            .flush()
            .map_err(|e| format!("cannot update the Wayland takeover banner: {e}"))?;
    }
}

pub(in crate::backend::linux) fn worker() -> Result<(), String> {
    let (conn, mut queue, mut desktop) = prepare()?;
    answer("idle");
    let mut showing = false;
    let mut command = String::new();
    loop {
        queue
            .dispatch_pending(&mut desktop)
            .map_err(|e| format!("dispatching banner events: {e}"))?;
        if showing {
            if let Some(error) = desktop.error.take() {
                return Err(error);
            }
            desktop.add_strips(&queue.handle())?;
        }
        queue
            .flush()
            .map_err(|e| format!("flushing banner requests: {e}"))?;
        let Some(read) = queue.prepare_read() else {
            continue;
        };
        if !wait_command(read.connection_fd().as_raw_fd())? {
            read.read()
                .map_err(|e| format!("reading banner events: {e}"))?;
            continue;
        }
        drop(read);
        command.clear();
        if std::io::stdin()
            .read_line(&mut command)
            .map_err(|e| format!("reading a banner command: {e}"))?
            == 0
        {
            return Ok(());
        }
        match command.trim() {
            "show" if !showing => {
                desktop.error = None;
                show_strips(&mut queue, &mut desktop)?;
                showing = true;
                answer(crate::banner::READY_LINE);
            }
            "hide" if showing => {
                for strip in desktop.strips.drain(..) {
                    strip.layer.destroy();
                    strip.surface.destroy();
                }
                wire::roundtrip(&conn, &mut queue, &mut desktop)?;
                showing = false;
                answer("hidden");
            }
            _ => return Err("unexpected banner command".into()),
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Desktop {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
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
                "wl_compositor" => state.compositor = Some(registry.bind(name, 1, qh, ())),
                "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
                "zwlr_layer_shell_v1" => state.shell = Some(registry.bind(name, 1, qh, ())),
                "wl_output" => state
                    .outputs
                    .push((name, registry.bind(name, version.min(3), qh, ()))),
                _ => (),
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(index) = state.outputs.iter().position(|o| o.0 == name) {
                    let (_, output) = state.outputs.swap_remove(index);
                    if output.version() >= 3 {
                        output.release();
                    }
                }
                if let Some(index) = state.strips.iter().position(|strip| strip.global == name) {
                    let strip = state.strips.swap_remove(index);
                    strip.layer.destroy();
                    strip.surface.destroy();
                }
                if state.outputs.is_empty() {
                    state.error = Some("all Wayland takeover banner outputs went away".into());
                }
            }
            _ => (),
        }
    }
}

impl Dispatch<layer::ZwlrLayerSurfaceV1, u32> for Desktop {
    fn event(
        state: &mut Self,
        layer: &layer::ZwlrLayerSurfaceV1,
        event: layer::Event,
        global: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            layer::Event::Configure {
                serial,
                width,
                height,
            } if state.strips.iter().any(|strip| &strip.layer == layer) => {
                layer.ack_configure(serial);
                if let Err(error) = state.paint(*global, width, height, qh) {
                    state.error = Some(error);
                }
            }
            layer::Event::Closed if state.strips.iter().any(|strip| &strip.layer == layer) => {
                state.error = Some("the Wayland compositor closed a takeover banner".into());
            }
            _ => (),
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for Desktop {
    fn event(
        _: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            buffer.destroy();
        }
    }
}

impl Dispatch<wl_callback::WlCallback, u32> for Desktop {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(strip) = state
            .strips
            .iter_mut()
            .find(|strip| strip.global == *global)
        {
            strip.presented = true;
        }
    }
}

impl Dispatch<wl_callback::WlCallback, Sync> for Desktop {
    fn event(
        _: &mut Self,
        proxy: &wl_callback::WlCallback,
        event: wl_callback::Event,
        done: &Sync,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        wire::done(proxy, event, done);
    }
}

delegate_noop!(Desktop: ignore wl_compositor::WlCompositor);
delegate_noop!(Desktop: ignore wl_output::WlOutput);
delegate_noop!(Desktop: ignore wl_region::WlRegion);
delegate_noop!(Desktop: ignore wl_shm::WlShm);
delegate_noop!(Desktop: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Desktop: ignore wl_surface::WlSurface);
delegate_noop!(Desktop: ignore shell::ZwlrLayerShellV1);
