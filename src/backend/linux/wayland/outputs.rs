//! Logical output geometry and wlroots full-output captures.

use std::io::{Read, Seek};
use std::os::fd::AsFd;

use wayland_client::protocol::{wl_buffer, wl_callback, wl_keyboard, wl_output, wl_registry, wl_seat, wl_shm, wl_shm_pool};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle, WEnum};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1 as manager, zxdg_output_v1 as xdg};
use wayland_protocols_wlr::screencopy::v1::client::{zwlr_screencopy_frame_v1 as frame, zwlr_screencopy_manager_v1 as copy};

use super::wire::{self, Sync};
use crate::backend::{DisplayInfo, Rect};
use crate::image::Pixels;

const MAX_BYTES: u32 = 256 * 1024 * 1024;

#[derive(Default)]
struct Output {
    name: String,
    description: String,
    origin: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
    mode: Option<(i32, i32)>,
    scale: i32,
    rotated: bool,
}

impl Output {
    fn geometry(&self) -> Option<DisplayInfo> {
        let (x, y) = self.origin?;
        let (width, height) = self.size?;
        let bounds = Rect::new(x.into(), y.into(), width.into(), height.into());
        if self.name.is_empty() || !bounds.is_usable() {
            return None;
        }
        let scale = self.mode.map_or(f64::from(self.scale.max(1)), |(w, h)| {
            let (w, h) = if self.rotated { (h, w) } else { (w, h) };
            // Logical dimensions may be rounded independently on a fractional scale.
            (f64::from(w) / bounds.width + f64::from(h) / bounds.height) / 2.0
        });
        Some(DisplayInfo {
            id: self.name.clone(),
            name: if self.description.is_empty() { self.name.clone() } else { self.description.clone() },
            bounds,
            scale,
            primary: false,
        })
    }
}

#[derive(Default)]
struct State {
    outputs: Vec<(wl_output::WlOutput, Output)>,
    manager: Option<manager::ZxdgOutputManagerV1>,
    copy: Option<copy::ZwlrScreencopyManagerV1>,
    ext_source: bool,
    ext_copy: bool,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    keymap: Option<Result<Vec<u8>, String>>,
    offer: Option<(wl_shm::Format, u32, u32, u32)>,
    offers_done: bool,
    y_invert: bool,
    copied: Option<bool>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(state: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        let wl_registry::Event::Global { name, interface, version } = event else { return };
        match interface.as_str() {
            "wl_output" if version >= 2 => {
                let output = registry.bind(name, version.min(4), qh, state.outputs.len());
                state.outputs.push((output, Output::default()));
            }
            "zxdg_output_manager_v1" => state.manager = Some(registry.bind(name, version.min(3), qh, ())),
            "zwlr_screencopy_manager_v1" => state.copy = Some(registry.bind(name, version.min(3), qh, ())),
            "ext_output_image_capture_source_manager_v1" => state.ext_source = true,
            "ext_image_copy_capture_manager_v1" => state.ext_copy = true,
            "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
            "wl_seat" if state.seat.is_none() => state.seat = Some(registry.bind(name, version.min(7), qh, ())),
            _ => (),
        }
    }
}

impl Dispatch<wl_output::WlOutput, usize> for State {
    fn event(state: &mut Self, _: &wl_output::WlOutput, event: wl_output::Event, index: &usize, _: &Connection, _: &QueueHandle<Self>) {
        let output = &mut state.outputs[*index].1;
        match event {
            wl_output::Event::Name { name } => output.name = name,
            wl_output::Event::Description { description } => output.description = description,
            wl_output::Event::Scale { factor } => output.scale = factor,
            wl_output::Event::Mode { flags: WEnum::Value(flags), width, height, .. }
                if flags.contains(wl_output::Mode::Current) && width > 0 && height > 0 => output.mode = Some((width, height)),
            wl_output::Event::Geometry { transform: WEnum::Value(transform), .. } => {
                use wl_output::Transform as T;
                output.rotated = matches!(transform, T::_90 | T::_270 | T::Flipped90 | T::Flipped270);
            }
            _ => (),
        }
    }
}

impl Dispatch<xdg::ZxdgOutputV1, usize> for State {
    fn event(state: &mut Self, _: &xdg::ZxdgOutputV1, event: xdg::Event, index: &usize, _: &Connection, _: &QueueHandle<Self>) {
        let output = &mut state.outputs[*index].1;
        match event {
            xdg::Event::LogicalPosition { x, y } => output.origin = Some((x, y)),
            xdg::Event::LogicalSize { width, height } => output.size = Some((width, height)),
            xdg::Event::Name { name } => output.name = name,
            xdg::Event::Description { description } => output.description = description,
            _ => (),
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(state: &mut Self, _: &wl_keyboard::WlKeyboard, event: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_keyboard::Event::Keymap { format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1), fd, size } = event {
            const MAX_KEYMAP: u32 = 4 * 1024 * 1024;
            state.keymap = Some(if size == 0 || size > MAX_KEYMAP {
                Err("the Wayland XKB keymap exceeded the size limit".into())
            } else {
                let mut data = vec![0; size as usize];
                std::fs::File::from(fd).read_exact(&mut data).map(|()| data).map_err(|e| format!("cannot read the Wayland XKB keymap: {e}"))
            });
        }
    }
}

impl Dispatch<frame::ZwlrScreencopyFrameV1, bool> for State {
    fn event(state: &mut Self, _: &frame::ZwlrScreencopyFrameV1, event: frame::Event, waits_for_done: &bool, _: &Connection, _: &QueueHandle<Self>) {
        match event {
            frame::Event::Buffer { format: WEnum::Value(format), width, height, stride } => {
                state.offer = Some((format, width, height, stride));
                state.offers_done = !waits_for_done;
            }
            frame::Event::BufferDone => state.offers_done = true,
            frame::Event::Flags { flags: WEnum::Value(flags) } => state.y_invert = flags.contains(frame::Flags::YInvert),
            frame::Event::Ready { .. } => state.copied = Some(true),
            frame::Event::Failed => state.copied = Some(false),
            _ => (),
        }
    }
}

impl Dispatch<wl_callback::WlCallback, Sync> for State {
    fn event(_: &mut Self, proxy: &wl_callback::WlCallback, event: wl_callback::Event, done: &Sync, _: &Connection, _: &QueueHandle<Self>) {
        wire::done(proxy, event, done);
    }
}

delegate_noop!(State: ignore wl_seat::WlSeat);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore manager::ZxdgOutputManagerV1);
delegate_noop!(State: ignore copy::ZwlrScreencopyManagerV1);

fn connect() -> Result<(Connection, EventQueue<State>, State), String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("cannot connect to Wayland: {e}"))?;
    let mut queue = conn.new_event_queue();
    let mut state = State::default();
    conn.display().get_registry(&queue.handle(), ());
    wire::roundtrip(&conn, &mut queue, &mut state)?;
    Ok((conn, queue, state))
}

pub(super) fn displays() -> Result<Vec<DisplayInfo>, String> {
    let (conn, mut queue, mut state) = connect()?;
    let manager = state.manager.as_ref().ok_or("the compositor does not expose logical output geometry via xdg-output")?;
    for (index, (output, _)) in state.outputs.iter().enumerate() {
        manager.get_xdg_output(output, &queue.handle(), index);
    }
    wire::roundtrip(&conn, &mut queue, &mut state)?;
    let mut displays: Vec<_> = state.outputs.iter().filter_map(|(_, output)| output.geometry()).collect();
    if displays.is_empty() || displays.len() != state.outputs.len() {
        return Err("Wayland did not report complete, named monitor geometry".into());
    }
    // xdg-output does not identify a primary. Use a stable fallback, preferring the origin.
    displays.sort_by(|a, b| b.bounds.contains(0.0, 0.0).cmp(&a.bounds.contains(0.0, 0.0)).then_with(|| a.id.cmp(&b.id)));
    displays[0].primary = true;
    Ok(displays)
}

pub(super) fn keyboard_map() -> Result<Vec<u8>, String> {
    let (conn, mut queue, mut state) = connect()?;
    let _keyboard = state.seat.as_ref().ok_or("the compositor does not expose a Wayland seat")?.get_keyboard(&queue.handle(), ());
    wire::roundtrip(&conn, &mut queue, &mut state)?;
    state.keymap.ok_or("the Wayland seat did not publish its keyboard layout")?
}

pub(super) enum CaptureProtocol {
    Ext,
    Wlr,
}

pub(super) fn capture_protocol() -> Result<Option<CaptureProtocol>, String> {
    let (_, _, state) = connect()?;
    Ok(if state.ext_source && state.ext_copy {
        Some(CaptureProtocol::Ext)
    } else if state.copy.is_some() {
        Some(CaptureProtocol::Wlr)
    } else {
        None
    })
}

pub(super) fn screencopy(id: &str) -> Result<Pixels, String> {
    use wayland_client::Proxy;
    let (conn, mut queue, mut state) = connect()?;
    // wl_output.name is sent after binding; old compositors send it via xdg-output.
    if let Some(manager) = &state.manager {
        for (index, (output, _)) in state.outputs.iter().enumerate() {
            manager.get_xdg_output(output, &queue.handle(), index);
        }
    }
    wire::roundtrip(&conn, &mut queue, &mut state)?;
    let (output, _) = state.outputs.iter().find(|(_, output)| output.name == id).ok_or("the Wayland output disappeared before capture")?;
    let copy = state.copy.as_ref().ok_or("the compositor does not expose wlroots screencopy")?;
    let handle = queue.handle();
    let frame = copy.capture_output(0, output, &handle, copy.version() >= 3);
    wire::until(&mut queue, &mut state, |s| s.offers_done || s.copied.is_some())?;
    let (format, width, height, stride) = state.offer.ok_or("wlroots returned no shared-memory capture format")?;
    let size = stride.checked_mul(height).filter(|n| *n > 0 && *n <= MAX_BYTES && width > 0 && width <= stride / 4).ok_or("wlroots capture dimensions exceed the shared buffer limit")?;
    if !matches!(format, wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888 | wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888) {
        return Err(format!("wlroots returned an unsupported shared-memory capture format: {format:?}"));
    }
    let shm = state.shm.as_ref().ok_or("the compositor does not expose Wayland shared memory")?;
    let mut file = wire::memfd(c"a11y-autopilot-screencopy")?;
    file.set_len(u64::from(size)).map_err(|e| e.to_string())?;
    let pool = shm.create_pool(file.as_fd(), size as i32, &handle, ());
    let buffer = pool.create_buffer(0, width as i32, height as i32, stride as i32, format, &handle, ());
    pool.destroy();
    frame.copy(&buffer);
    wire::until(&mut queue, &mut state, |s| s.copied.is_some())?;
    if state.copied != Some(true) {
        return Err("the compositor refused the wlroots screencopy".into());
    }
    frame.destroy();
    buffer.destroy();
    let mut rgba = vec![0; (width * height * 4) as usize];
    for row in 0..height {
        let source = if state.y_invert { height - row - 1 } else { row };
        let size = (width * 4) as usize;
        let dest = &mut rgba[row as usize * size..(row as usize + 1) * size];
        file.seek(std::io::SeekFrom::Start(u64::from(source) * u64::from(stride))).map_err(|e| e.to_string())?;
        file.read_exact(dest).map_err(|e| e.to_string())?;
        for pixel in dest.chunks_exact_mut(4) {
            let raw = u32::from_ne_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]);
            let (high, green, low) = ((raw >> 16) as u8, (raw >> 8) as u8, raw as u8);
            let rgb = matches!(format, wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888);
            pixel.copy_from_slice(&[if rgb { high } else { low }, green, if rgb { low } else { high }, 255]);
        }
    }
    Pixels::new(width, height, rgba).ok_or_else(|| "invalid wlroots screenshot buffer".into())
}
