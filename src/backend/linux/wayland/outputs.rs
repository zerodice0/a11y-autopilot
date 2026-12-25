//! Logical output geometry and wlroots full-output captures.

use std::io::{Read, Seek};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;

use async_io::Async;
use wayland_client::backend::WaylandError;

use wayland_client::protocol::{wl_buffer, wl_callback, wl_keyboard, wl_output, wl_registry, wl_seat, wl_shm, wl_shm_pool};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle, WEnum};
use wl_output::Transform;
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1 as manager, zxdg_output_v1 as xdg};
use wayland_protocols_wlr::screencopy::v1::client::{zwlr_screencopy_frame_v1 as frame, zwlr_screencopy_manager_v1 as copy};

use super::wire::{self, Sync};
use crate::backend::{DisplayInfo, Rect};
use crate::image::Pixels;

const MAX_BYTES: u32 = 256 * 1024 * 1024;

#[derive(Default)]
struct Output {
    global: u32,
    name: String,
    description: String,
    origin: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
    mode: Option<(i32, i32)>,
    scale: i32,
    transform: Option<Transform>,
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
            let (w, h) = if self.transform.is_some_and(swaps_axes) { (h, w) } else { (w, h) };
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
    layer_shell: bool,
    monitor_layout: bool,
    topology_changed: bool,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    keymap: Option<Result<Vec<u8>, String>>,
    offer: Option<(wl_shm::Format, u32, u32, u32)>,
    offers_done: bool,
    y_invert: Option<bool>,
    copied: Option<bool>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(state: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        let wl_registry::Event::Global { name, interface, version } = event else {
            if let wl_registry::Event::GlobalRemove { name } = event {
                state.topology_changed |= state.monitor_layout
                    && state.outputs.iter().any(|(_, output)| output.global == name);
            }
            return;
        };
        match interface.as_str() {
            "wl_output" if version >= 2 => {
                state.topology_changed |= state.monitor_layout;
                let output = registry.bind(name, version.min(4), qh, state.outputs.len());
                state.outputs.push((output, Output { global: name, ..Output::default() }));
            }
            "zxdg_output_manager_v1" => state.manager = Some(registry.bind(name, version.min(3), qh, ())),
            "zwlr_screencopy_manager_v1" => state.copy = Some(registry.bind(name, version.min(3), qh, ())),
            "ext_output_image_capture_source_manager_v1" => state.ext_source = true,
            "ext_image_copy_capture_manager_v1" => state.ext_copy = true,
            "zwlr_layer_shell_v1" => state.layer_shell = true,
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
            wl_output::Event::Geometry { transform, .. } => {
                let current = transform.into_result().ok();
                state.topology_changed |= state.monitor_layout && output.transform != current;
                output.transform = current;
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
                // Wayland can send the same memfd again with a shared offset.
                // Read the keymap without seeking or changing the client's offset.
                std::fs::File::from(fd).read_exact_at(&mut data, 0).map(|()| data)
                    .map_err(|e| format!("cannot read the Wayland XKB keymap: {e}"))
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
            frame::Event::Flags { flags: WEnum::Value(flags) } => state.y_invert = Some(flags.contains(frame::Flags::YInvert)),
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
    display_state()?.displays()
}

pub(super) fn takeover_layout() -> Result<(Vec<DisplayInfo>, bool), String> {
    let state = display_state()?;
    Ok((state.displays()?, state.layer_shell))
}

fn display_state() -> Result<State, String> {
    layout_queue().map(|(state, _)| state)
}

fn layout_queue() -> Result<(State, EventQueue<State>), String> {
    let (conn, mut queue, mut state) = connect()?;
    if state.manager.is_none() {
        return Err("the compositor does not expose logical output geometry via xdg-output".into());
    }
    read_output_names(&conn, &mut queue, &mut state)?;
    Ok((state, queue))
}

impl State {
    fn displays(&self) -> Result<Vec<DisplayInfo>, String> {
        let mut displays: Vec<_> = self.outputs.iter().filter_map(|(_, output)| output.geometry()).collect();
        if displays.is_empty() || displays.len() != self.outputs.len() {
            return Err("Wayland did not report complete, named monitor geometry".into());
        }
        // xdg-output does not identify a primary. Use a stable fallback, preferring the origin.
        displays.sort_by(|a, b| b.bounds.contains(0.0, 0.0).cmp(&a.bounds.contains(0.0, 0.0)).then_with(|| a.id.cmp(&b.id)));
        displays[0].primary = true;
        Ok(displays)
    }
}

pub(in crate::backend::linux) struct OutputWatch {
    state: State,
    queue: EventQueue<State>,
    fd: Async<OwnedFd>,
}

impl OutputWatch {
    pub fn open() -> Result<(Vec<DisplayInfo>, Self), String> {
        let (mut state, queue) = layout_queue()?;
        let layout = state.displays()?;
        let fd = queue.as_fd().try_clone_to_owned().and_then(Async::new)
            .map_err(|error| error.to_string())?;
        state.monitor_layout = true;
        Ok((layout, Self { state, queue, fd }))
    }

    /// Return on the first topology change or when the monitor disconnects.
    pub async fn changed(mut self, before: &[DisplayInfo]) {
        loop {
            let Ok(events) = self.queue.dispatch_pending(&mut self.state) else { return };
            if self.state.topology_changed
                || (events != 0 && !self.state.displays().is_ok_and(|current| current == before))
            {
                return;
            }
            if self.fd.readable().await.is_err() {
                return;
            }
            let Some(read) = self.queue.prepare_read() else { continue };
            match read.read() {
                Ok(_) => (),
                Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => (),
                Err(_) => return,
            }
        }
    }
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

pub(super) fn displays_for_capture(id: &str) -> Result<(Vec<DisplayInfo>, Option<CaptureProtocol>), String> {
    let state = display_state()?;
    let ext = state.ext_source && state.ext_copy;
    // The existing ext capture reader rejects transformed frames. When
    // both protocols are offered, use screencopy's transform-aware path.
    let transformed = state.outputs.iter().any(|(_, output)| {
        output.name == id && output.transform.is_some_and(|t| t != Transform::Normal)
    });
    let protocol = if state.copy.is_some() && (transformed || !ext) {
        Some(CaptureProtocol::Wlr)
    } else {
        ext.then_some(CaptureProtocol::Ext)
    };
    Ok((state.displays()?, protocol))
}

fn read_output_names(conn: &Connection, queue: &mut EventQueue<State>, state: &mut State) -> Result<(), String> {
    // wl_output.name is sent after binding; old compositors send it via xdg-output.
    if let Some(manager) = &state.manager {
        for (index, (output, _)) in state.outputs.iter().enumerate() {
            manager.get_xdg_output(output, &queue.handle(), index);
        }
    }
    wire::roundtrip(conn, queue, state)
}

pub(super) fn screencopy(id: &str) -> Result<Pixels, String> {
    use wayland_client::Proxy;
    let (conn, mut queue, mut state) = connect()?;
    read_output_names(&conn, &mut queue, &mut state)?;
    let output_index = state.outputs.iter().position(|(_, output)| output.name == id)
        .ok_or("the Wayland output disappeared before capture")?;
    let (output, geometry) = &state.outputs[output_index];
    let transform = geometry.transform.ok_or("wlroots did not report a known output transform")?;
    let mode = geometry.mode.ok_or("wlroots did not report the current output mode")?;
    let copy = state.copy.as_ref().ok_or("the compositor does not expose wlroots screencopy")?;
    let handle = queue.handle();
    let frame = copy.capture_output(0, output, &handle, copy.version() >= 3);
    wire::until(&mut queue, &mut state, |s| s.offers_done || s.copied.is_some())?;
    let (format, width, height, stride) = state.offer.ok_or("wlroots returned no shared-memory capture format")?;
    // Full-output screencopy on wlroots copies native mode pixels, not the
    // transformed display. Reject a different size instead of guessing.
    if (i32::try_from(width).ok(), i32::try_from(height).ok()) != (Some(mode.0), Some(mode.1)) {
        return Err("wlroots screenshot buffer does not match the current output mode".into());
    }
    let size = stride.checked_mul(height).filter(|n| *n > 0 && *n <= MAX_BYTES && width > 0 && width <= stride / 4).ok_or("wlroots capture dimensions exceed the shared buffer limit")?;
    if !matches!(format, wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888 | wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888) {
        return Err(format!("wlroots returned an unsupported shared-memory capture format: {format:?}"));
    }
    let shm = state.shm.as_ref().ok_or("the compositor does not expose Wayland shared memory")?;
    let file = wire::memfd(c"a11y-autopilot-screencopy")?;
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
    wire::roundtrip(&conn, &mut queue, &mut state)?;
    let output = &state.outputs[output_index].1;
    if output.transform != Some(transform) || output.mode != Some(mode) {
        return Err("the Wayland output orientation or mode changed during screencopy".into());
    }
    let y_invert = state.y_invert.ok_or("wlroots did not report the screenshot row orientation")?;
    let rgb = matches!(format, wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888);
    decode_rows(file, width, height, stride, rgb, y_invert, transform)
}

fn swaps_axes(transform: Transform) -> bool {
    matches!(transform, Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270)
}

fn decode_rows<R: Read + Seek>(
    mut file: R,
    width: u32,
    height: u32,
    stride: u32,
    rgb: bool,
    y_invert: bool,
    transform: Transform,
) -> Result<Pixels, String> {
    let (w, h) = (width as usize, height as usize);
    let (out_w, out_h) = if swaps_axes(transform) { (height, width) } else { (width, height) };
    let map: fn(usize, usize, usize, usize) -> (usize, usize) = match transform {
        Transform::Normal => |x, y, _, _| (x, y),
        Transform::_90 => |x, y, _, h| (h - 1 - y, x),
        Transform::_180 => |x, y, w, h| (w - 1 - x, h - 1 - y),
        Transform::_270 => |x, y, w, _| (y, w - 1 - x),
        Transform::Flipped => |x, y, w, _| (w - 1 - x, y),
        Transform::Flipped90 => |x, y, _, _| (y, x),
        Transform::Flipped180 => |x, y, _, h| (x, h - 1 - y),
        Transform::Flipped270 => |x, y, w, h| (h - 1 - y, w - 1 - x),
        _ => return Err("wlroots returned an unsupported output transform".into()),
    };
    let read_row = |file: &mut R, y: usize, row: &mut [u8]| -> std::io::Result<()> {
        let source = if y_invert { h - 1 - y } else { y };
        file.seek(std::io::SeekFrom::Start(source as u64 * u64::from(stride)))?;
        file.read_exact(row)
    };
    let rgba_pixel = |pixel: &[u8]| {
        let raw = u32::from_ne_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]);
        let (high, green, low) = ((raw >> 16) as u8, (raw >> 8) as u8, raw as u8);
        [if rgb { high } else { low }, green, if rgb { low } else { high }, 255]
    };
    let mut rgba = vec![0; w * h * 4];
    if transform == Transform::Normal {
        for (y, row) in rgba.chunks_exact_mut(w * 4).enumerate() {
            read_row(&mut file, y, row).map_err(|e| e.to_string())?;
            for pixel in row.chunks_exact_mut(4) {
                let decoded = rgba_pixel(pixel);
                pixel.copy_from_slice(&decoded);
            }
        }
    } else {
        let mut row = vec![0; w * 4];
        for y in 0..h {
            read_row(&mut file, y, &mut row).map_err(|e| e.to_string())?;
            for (x, pixel) in row.chunks_exact(4).enumerate() {
                let (ox, oy) = map(x, y, w, h);
                let offset = (oy * out_w as usize + ox) * 4;
                rgba[offset..offset + 4].copy_from_slice(&rgba_pixel(pixel));
            }
        }
    }
    Pixels::new(out_w, out_h, rgba).ok_or_else(|| "invalid wlroots screenshot buffer".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screencopy_rotates_and_reflects_an_asymmetric_buffer_after_correcting_row_order() {
        // Bottom-up rows, a padded stride, and a different red value at every pixel.
        let buffer: Vec<_> = [4u32, 5, 6, 0, 1, 2, 3, 0].into_iter()
            .flat_map(|red| ((red << 16) | 0x100).to_ne_bytes()).collect();
        for (transform, dims, expected) in [
            (Transform::Normal, (3, 2), [1, 2, 3, 4, 5, 6]),
            (Transform::_90, (2, 3), [4, 1, 5, 2, 6, 3]),
            (Transform::_180, (3, 2), [6, 5, 4, 3, 2, 1]),
            (Transform::_270, (2, 3), [3, 6, 2, 5, 1, 4]),
            (Transform::Flipped, (3, 2), [3, 2, 1, 6, 5, 4]),
            (Transform::Flipped90, (2, 3), [1, 4, 2, 5, 3, 6]),
            (Transform::Flipped180, (3, 2), [4, 5, 6, 1, 2, 3]),
            (Transform::Flipped270, (2, 3), [6, 3, 5, 2, 4, 1]),
        ] {
            let capture = decode_rows(std::io::Cursor::new(&buffer), 3, 2, 16, true, true, transform).unwrap();
            assert_eq!((capture.width, capture.height), dims, "{transform:?}");
            assert_eq!(capture.rgba.chunks_exact(4).map(|pixel| pixel[0]).collect::<Vec<_>>(), expected, "{transform:?}");
        }
    }
}
