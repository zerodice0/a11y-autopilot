//! Isolated toplevel and output capture through Umbriel's image-copy protocol.

use std::cell::RefCell;
use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_output, wl_registry, wl_shm, wl_shm_pool,
};
use wayland_client::{
    delegate_noop, event_created_child, Connection, Dispatch, EventQueue, QueueHandle, WEnum,
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1 as toplevel, ext_foreign_toplevel_list_v1 as list,
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_foreign_toplevel_image_capture_source_manager_v1 as toplevel_source,
    ext_image_capture_source_v1 as source,
    ext_output_image_capture_source_manager_v1 as output_source,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1 as frame, ext_image_copy_capture_manager_v1 as copy,
    ext_image_copy_capture_session_v1 as session,
};

use super::wire::{self, Sync};
use crate::backend::{DisplayInfo, Rect};
use crate::image::Pixels;

const MAX_BYTES: u32 = 256 * 1024 * 1024;

#[derive(Clone, Copy)]
pub enum Target<'a> {
    Window(&'a str),
    Display(&'a str),
}

#[derive(Default)]
struct State {
    list: Option<list::ExtForeignToplevelListV1>,
    window_source: Option<toplevel_source::ExtForeignToplevelImageCaptureSourceManagerV1>,
    output_source: Option<output_source::ExtOutputImageCaptureSourceManagerV1>,
    copy: Option<copy::ExtImageCopyCaptureManagerV1>,
    shm: Option<wl_shm::WlShm>,
    windows: Vec<(String, toplevel::ExtForeignToplevelHandleV1)>,
    outputs: Vec<(String, wl_output::WlOutput)>,
    format: Option<wl_shm::Format>,
    size: (u32, u32),
    constraints: bool,
    stopped: bool,
    transform: Option<WEnum<wl_output::Transform>>,
    timestamp: Option<(u32, u32, u32)>,
    frame: Option<Result<(), Failure>>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "ext_foreign_toplevel_list_v1" => state.list = Some(registry.bind(name, 1, queue, ())),
            "ext_foreign_toplevel_image_capture_source_manager_v1" => {
                state.window_source = Some(registry.bind(name, 1, queue, ()))
            }
            "ext_output_image_capture_source_manager_v1" => {
                state.output_source = Some(registry.bind(name, 1, queue, ()))
            }
            "ext_image_copy_capture_manager_v1" => {
                state.copy = Some(registry.bind(name, 1, queue, ()))
            }
            "wl_shm" => state.shm = Some(registry.bind(name, 1, queue, ())),
            "wl_output" if version >= 4 => {
                let _: wl_output::WlOutput = registry.bind(name, 4, queue, ());
            }
            _ => (),
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            state.outputs.push((name, proxy.clone()));
        }
    }
}

impl Dispatch<list::ExtForeignToplevelListV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &list::ExtForeignToplevelListV1,
        _: list::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(State, list::ExtForeignToplevelListV1, [
        list::EVT_TOPLEVEL_OPCODE => (toplevel::ExtForeignToplevelHandleV1, ())
    ]);
}

impl Dispatch<toplevel::ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &toplevel::ExtForeignToplevelHandleV1,
        event: toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            toplevel::Event::Identifier { identifier } => {
                state.windows.push((identifier, proxy.clone()))
            }
            toplevel::Event::Closed => state.windows.retain(|(_, window)| window != proxy),
            _ => (),
        }
    }
}

impl Dispatch<session::ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &session::ExtImageCopyCaptureSessionV1,
        event: session::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            session::Event::BufferSize { width, height } => state.size = (width, height),
            session::Event::ShmFormat {
                format:
                    WEnum::Value(
                        format @ (wl_shm::Format::Argb8888
                        | wl_shm::Format::Xrgb8888
                        | wl_shm::Format::Abgr8888
                        | wl_shm::Format::Xbgr8888),
                    ),
            } => {
                if state.format.is_none() {
                    state.format = Some(format);
                }
            }
            session::Event::Done => state.constraints = true,
            session::Event::Stopped => state.stopped = true,
            _ => (),
        }
    }
}

impl Dispatch<frame::ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &frame::ExtImageCopyCaptureFrameV1,
        event: frame::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            frame::Event::Transform { transform } => state.transform = Some(transform),
            frame::Event::PresentationTime {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                state.timestamp = Some((tv_sec_hi, tv_sec_lo, tv_nsec));
            }
            frame::Event::Ready => {
                state.frame = Some(Ok(()));
                proxy.destroy();
            }
            frame::Event::Failed { reason } => {
                state.frame = Some(Err(match reason {
                    WEnum::Value(frame::FailureReason::BufferConstraints) => Failure::Resized,
                    reason => format!("Umbriel did not copy the image: {reason:?}").into(),
                }));
                proxy.destroy();
            }
            _ => (),
        }
    }
}

impl Dispatch<wl_callback::WlCallback, Sync> for State {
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

delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore copy::ExtImageCopyCaptureManagerV1);
delegate_noop!(State: ignore output_source::ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(State: ignore source::ExtImageCaptureSourceV1);
delegate_noop!(State: ignore toplevel_source::ExtForeignToplevelImageCaptureSourceManagerV1);

pub fn capture(target: Target<'_>) -> Result<Pixels, String> {
    let mut stream = Stream::open(target, &|| false)?;
    stream.read_frame(&|| false, false)?;
    Ok(stream.last.take().expect("initial frame was received"))
}

pub(super) fn wait_for_presentation(
    id: &str,
    bounds: Rect,
    display: &DisplayInfo,
    point: (f64, f64),
    stop: &mut dyn FnMut() -> bool,
) -> Result<(), String> {
    let stop = RefCell::new(stop);
    let cancelled = &|| stop.borrow_mut()();
    // IPC gives layout coordinates, not the current animated scene placement.
    // Check the scene near the click against a separate capture of the target.
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut confirmed: Option<(Buffer, PresentationTime)> = None;
    loop {
        let (target, first_output) = match confirmed.take() {
            Some((target, timestamp)) => (target, Some(timestamp)),
            None => (
                probe_frame(Target::Window(id), deadline, cancelled)?.buffer,
                None,
            ),
        };
        let output = probe_frame(Target::Display(&display.id), deadline, cancelled)?;
        if let Some(timestamp) = output.timestamp {
            if target.has_presentation(&output.buffer, bounds, display, point)? {
                if first_output.is_some_and(|previous| timestamp > previous) {
                    return Ok(());
                }
                confirmed = Some((target, timestamp));
            }
        }
        if Instant::now() >= deadline {
            return Err("Umbriel did not show the target at the requested point".into());
        }
        std::thread::sleep(Duration::from_millis(16));
    }
}

type PresentationTime = (u32, u32, u32);

struct ProbeFrame {
    buffer: Buffer,
    timestamp: Option<PresentationTime>,
}

fn probe_frame(
    target: Target<'_>,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Result<ProbeFrame, String> {
    let mut stream = Stream::open(target, cancelled)?;
    let result = loop {
        stream.submit()?;
        match stream.receive_frame(deadline, cancelled) {
            Ok(true) => {
                break Ok(ProbeFrame {
                    buffer: stream.buffer.take().expect("submitted a buffer"),
                    timestamp: stream.state.timestamp,
                });
            }
            Ok(false) => break Err("Umbriel did not present a frame before the deadline".into()),
            Err(Failure::Resized) if Instant::now() < deadline => continue,
            Err(Failure::Resized) => break Err("Umbriel kept resizing before input".into()),
            Err(Failure::Other(message)) => break Err(message),
        }
    };
    stream.session.destroy();
    let _ = stream.queue.flush();
    result
}

enum Failure {
    /// The source changed its size after the buffer was made for it.
    Resized,
    Other(String),
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        Self::Other(message.into())
    }
}

pub struct Stream {
    queue: EventQueue<State>,
    state: State,
    session: session::ExtImageCopyCaptureSessionV1,
    buffer: Option<Buffer>,
    pending: bool,
    last: Option<Pixels>,
}

struct Buffer {
    file: File,
    proxy: wl_buffer::WlBuffer,
    width: u32,
    height: u32,
    format: wl_shm::Format,
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.proxy.destroy();
    }
}

impl Stream {
    pub fn open(target: Target<'_>, cancelled: &dyn Fn() -> bool) -> Result<Self, String> {
        connect(target, cancelled)
    }

    pub fn next(&mut self, cancelled: &dyn Fn() -> bool) -> Result<&Pixels, String> {
        self.read_frame(cancelled, true)
    }

    fn read_frame(
        &mut self,
        cancelled: &dyn Fn() -> bool,
        continuous: bool,
    ) -> Result<&Pixels, String> {
        for _ in 0..4 {
            if !self.pending {
                self.submit()?;
            }
            // An undamaged source may not produce a new frame. Keep one request
            // pending and sample the last completed image on the caller's clock.
            let timeout = if self.last.is_none() {
                Duration::from_secs(2)
            } else {
                Duration::ZERO
            };
            match self.receive_frame(Instant::now() + timeout, cancelled) {
                Ok(true) => {}
                Ok(false) => {
                    return self
                        .last
                        .as_ref()
                        .ok_or_else(|| "Umbriel did not return the initial frame in time".into());
                }
                Err(Failure::Resized) => continue,
                Err(Failure::Other(message)) => return Err(message),
            }
            self.last = Some(self.buffer.as_ref().expect("submitted a buffer").pixels()?);
            if continuous {
                self.submit()?;
                self.queue
                    .flush()
                    .map_err(|e| format!("cannot request the next Wayland frame: {e}"))?;
            }
            return Ok(self.last.as_ref().expect("frame was decoded"));
        }
        Err("the window kept changing its size while Umbriel copied it".into())
    }

    fn receive_frame(
        &mut self,
        deadline: Instant,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<bool, Failure> {
        let ready = wire::dispatch(
            &mut self.queue,
            &mut self.state,
            |s| s.frame.is_some() || s.stopped,
            deadline,
            Some(cancelled),
        )?;
        if self.state.stopped {
            return Err("Umbriel stopped capture of the requested source".into());
        }
        if !ready {
            return Ok(false);
        }
        self.pending = false;
        self.state
            .frame
            .take()
            .ok_or("Umbriel did not deliver a frame")??;
        if self.state.transform != Some(WEnum::Value(wl_output::Transform::Normal)) {
            return Err(format!(
                "Umbriel reported an unsupported capture transform: {:?}",
                self.state.transform
            )
            .into());
        }
        Ok(true)
    }

    fn submit(&mut self) -> Result<(), String> {
        let format = self
            .state
            .format
            .ok_or("Umbriel did not offer a supported shared-memory capture format")?;
        let (width, height) = self.state.size;
        let handle = self.queue.handle();
        if self
            .buffer
            .as_ref()
            .is_none_or(|b| (b.width, b.height, b.format) != (width, height, format))
        {
            let shm = self
                .state
                .shm
                .as_ref()
                .ok_or("Umbriel did not advertise Wayland shared memory")?;
            let size = width
                .checked_mul(height)
                .and_then(|n| n.checked_mul(4))
                .filter(|n| *n > 0 && *n <= MAX_BYTES)
                .ok_or("Umbriel capture dimensions exceed the shared buffer limit")?;
            let file = wire::memfd(c"a11y-autopilot-capture")?;
            file.set_len(u64::from(size))
                .map_err(|e| format!("cannot allocate the Umbriel capture buffer: {e}"))?;
            let pool = shm.create_pool(file.as_fd(), size as i32, &handle, ());
            let proxy = pool.create_buffer(
                0,
                width as i32,
                height as i32,
                (width * 4) as i32,
                format,
                &handle,
                (),
            );
            pool.destroy();
            self.buffer = Some(Buffer {
                file,
                proxy,
                width,
                height,
                format,
            });
        }
        let buffer = self.buffer.as_ref().expect("the capture buffer is ready");
        let frame = self.session.create_frame(&handle, ());
        self.state.transform = None;
        frame.attach_buffer(&buffer.proxy);
        frame.damage_buffer(0, 0, width as i32, height as i32);
        frame.capture();
        self.pending = true;
        Ok(())
    }
}

fn connect(target: Target<'_>, cancelled: &dyn Fn() -> bool) -> Result<Stream, String> {
    let conn = Connection::connect_to_env()
        .map_err(|e| format!("cannot connect to Umbriel for capture: {e}"))?;
    let mut queue = conn.new_event_queue();
    let handle = queue.handle();
    let mut state = State::default();
    conn.display().get_registry(&handle, ());
    wire::roundtrip_checked(&conn, &mut queue, &mut state, cancelled)?;
    wire::roundtrip_checked(&conn, &mut queue, &mut state, cancelled)?;
    let manager = state
        .copy
        .take()
        .ok_or("Umbriel did not advertise image-copy capture")?;
    let source = match target {
        Target::Window(id) => {
            let manager = state
                .window_source
                .as_ref()
                .ok_or("Umbriel did not advertise window capture")?;
            let (_, window) = state
                .windows
                .iter()
                .find(|(key, _)| key == id)
                .ok_or("the Umbriel window vanished or was not exposed to capture")?;
            manager.create_source(window, &handle, ())
        }
        Target::Display(id) => {
            let manager = state
                .output_source
                .as_ref()
                .ok_or("Umbriel did not advertise output capture")?;
            let (_, display) = state
                .outputs
                .iter()
                .find(|(name, _)| name == id)
                .ok_or("the Umbriel display vanished before capture")?;
            manager.create_source(display, &handle, ())
        }
    };
    let session = manager.create_session(&source, copy::Options::empty(), &handle, ());
    if !wire::dispatch(
        &mut queue,
        &mut state,
        |s| s.constraints || s.stopped,
        Instant::now() + Duration::from_secs(2),
        Some(cancelled),
    )? || state.stopped
    {
        return Err("Umbriel did not provide capture constraints for the requested source".into());
    }
    Ok(Stream {
        queue,
        state,
        session,
        buffer: None,
        pending: false,
        last: None,
    })
}

impl Buffer {
    fn has_presentation(
        &self,
        output: &Self,
        bounds: Rect,
        display: &DisplayInfo,
        point: (f64, f64),
    ) -> Result<bool, String> {
        let scale = display.scale;
        let aligns = |width: u32, height: u32, bounds: Rect| {
            (f64::from(width) - bounds.width * scale).abs() <= 1.0
                && (f64::from(height) - bounds.height * scale).abs() <= 1.0
        };
        if !aligns(self.width, self.height, bounds)
            || !aligns(output.width, output.height, display.bounds)
        {
            return Ok(false);
        }
        let ox = ((bounds.x - display.bounds.x) * scale).round() as i64;
        let oy = ((bounds.y - display.bounds.y) * scale).round() as i64;
        let x = ((point.0 - display.bounds.x) * scale).round() as i64 - ox;
        let y = ((point.1 - display.bounds.y) * scale).round() as i64 - oy;
        matches_presentation(
            (i64::from(self.width), i64::from(self.height)),
            (ox, oy),
            (x, y),
            |x, y| self.pixel_at(x, y),
            |x, y| output.pixel_at(x, y),
        )
    }
}

type PixelResult = Result<Option<[u8; 4]>, String>;

fn matches_presentation(
    (width, height): (i64, i64),
    (ox, oy): (i64, i64),
    (x, y): (i64, i64),
    target: impl Fn(i64, i64) -> PixelResult,
    output: impl Fn(i64, i64) -> PixelResult,
) -> Result<bool, String> {
    let Some(center) = target(x, y)? else {
        return Ok(false);
    };
    if center[3] != 255 || output(ox + x, oy + y)? != Some(center) {
        return Ok(false);
    }
    for dy in [-8, -4, 0, 4, 8] {
        for dx in [-8, -4, 0, 4, 8] {
            if let Some(color) = target(x + dx, y + dy)? {
                if color[3] != 255 || output(ox + x + dx, oy + y + dy)? != Some(color) {
                    return Ok(false);
                }
            }
        }
    }
    // A flat click point needs landmarks farther away. Score all edges, not
    // just matching ones: a horizontal stripe cannot disambiguate an x shift.
    let x0 = (x - 240).max(0);
    let x1 = (x + 240).min(width - 4);
    let y0 = (y - 48).max(0);
    let y1 = (y + 48).min(height - 4);
    let mut totals = [0; 2];
    let mut matched = [0; 2];
    for py in (y0..=y1).step_by(4) {
        for px in (x0..=x1).step_by(4) {
            let Some(a) = target(px, py)? else {
                continue;
            };
            for (axis, (dx, dy)) in [(3, 0), (0, 3)].into_iter().enumerate() {
                let b = target(px + dx, py + dy)?.expect("neighbor within bounds");
                if a[3] != 255
                    || b[3] != 255
                    || !a[..3].iter().zip(b).any(|(a, b)| a.abs_diff(b) >= 32)
                {
                    continue;
                }
                let (Some(visible_a), Some(visible_b)) = (
                    output(ox + px, oy + py)?,
                    output(ox + px + dx, oy + py + dy)?,
                ) else {
                    continue;
                };
                totals[axis] += 1;
                matched[axis] += usize::from(a == visible_a && b == visible_b);
            }
        }
    }
    Ok((0..2).all(|axis| matched[axis] >= 3 && matched[axis] * 100 >= totals[axis] * 95))
}

impl Buffer {
    fn pixel_at(&self, x: i64, y: i64) -> PixelResult {
        if x < 0 || y < 0 || x >= i64::from(self.width) || y >= i64::from(self.height) {
            return Ok(None);
        }
        let mut bytes = [0; 4];
        let offset = (y as u64 * u64::from(self.width) + x as u64) * 4;
        self.file
            .read_exact_at(&mut bytes, offset)
            .map_err(|e| format!("cannot inspect the Umbriel capture buffer: {e}"))?;
        let raw = u32::from_ne_bytes(bytes);
        let g = (raw >> 8) as u8;
        let (hi, lo) = ((raw >> 16) as u8, raw as u8);
        let a = match self.format {
            wl_shm::Format::Xrgb8888 | wl_shm::Format::Xbgr8888 => 255,
            _ => (raw >> 24) as u8,
        };
        let (r, b) = match self.format {
            wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888 => (hi, lo),
            _ => (lo, hi),
        };
        Ok(Some([r, g, b, a]))
    }

    fn pixels(&self) -> Result<Pixels, String> {
        let (width, height, format) = (self.width, self.height, self.format);
        let mut rgba = vec![0; width as usize * height as usize * 4];
        self.file
            .read_exact_at(&mut rgba, 0)
            .map_err(|e| format!("cannot read the Umbriel capture buffer: {e}"))?;
        for pixel in rgba.chunks_exact_mut(4) {
            let raw = u32::from_ne_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]);
            let alpha = if matches!(format, wl_shm::Format::Xrgb8888 | wl_shm::Format::Xbgr8888) {
                255
            } else {
                (raw >> 24) as u8
            };
            let (r, b) = if matches!(format, wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888) {
                ((raw >> 16) as u8, raw as u8)
            } else {
                (raw as u8, (raw >> 16) as u8)
            };
            let component = |c: u8| {
                if alpha == 0 || alpha == 255 {
                    c
                } else {
                    ((u16::from(c) * 255 + u16::from(alpha) / 2) / u16::from(alpha)).min(255) as u8
                }
            };
            pixel.copy_from_slice(&[
                component(r),
                component((raw >> 8) as u8),
                component(b),
                alpha,
            ]);
        }
        Pixels::new(width, height, rgba).ok_or_else(|| "invalid Umbriel image buffer".into())
    }
}

#[cfg(test)]
mod presentation_tests {
    use super::*;

    fn stripe(x: i64, y: i64) -> PixelResult {
        let v = if (19..=22).contains(&y) || ((25..=27).contains(&x) && y < 32) {
            20
        } else {
            230
        };
        Ok(Some([v, v, v, 255]))
    }

    #[test]
    fn accepts_a_visible_window_with_edges_in_both_directions() {
        assert!(matches_presentation((320, 100), (0, 0), (150, 50), stripe, stripe).unwrap());
    }

    #[test]
    fn rejects_a_horizontally_shifted_window_with_matching_horizontal_edges() {
        assert!(
            !matches_presentation((320, 100), (0, 0), (150, 50), stripe, |x, y| stripe(
                x + 4,
                y
            ))
            .unwrap()
        );
    }

    #[test]
    fn rejects_another_window_with_the_same_background_and_a_few_matching_edges() {
        assert!(
            !matches_presentation((320, 100), (0, 0), (150, 50), stripe, |x, y| {
                if x < 30 {
                    stripe(x, y)
                } else {
                    Ok(Some([230, 230, 230, 255]))
                }
            })
            .unwrap()
        );
    }
}
