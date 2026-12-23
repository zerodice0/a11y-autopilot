//! Isolated toplevel and output capture through Umbriel's image-copy protocol.

use std::io::Read;
use std::os::fd::AsFd;

use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_output, wl_registry, wl_shm, wl_shm_pool,
};
use wayland_client::{
    delegate_noop, event_created_child, Connection, Dispatch, QueueHandle, WEnum,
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
    let mut attempts = 0;
    loop {
        attempts += 1;
        match capture_once(target) {
            Err(Failure::Resized) if attempts < 4 => {}
            Err(Failure::Resized) => {
                return Err("the window kept changing its size while Umbriel copied it".into())
            }
            Err(Failure::Other(message)) => return Err(message),
            Ok(pixels) => return Ok(pixels),
        }
    }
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

fn capture_once(target: Target<'_>) -> Result<Pixels, Failure> {
    let conn = Connection::connect_to_env()
        .map_err(|e| format!("cannot connect to Umbriel for capture: {e}"))?;
    let mut queue = conn.new_event_queue();
    let handle = queue.handle();
    let mut state = State::default();
    conn.display().get_registry(&handle, ());
    wire::roundtrip(&conn, &mut queue, &mut state)?;
    wire::roundtrip(&conn, &mut queue, &mut state)?;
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
    wire::until(&mut queue, &mut state, |state| {
        state.constraints || state.stopped
    })?;
    if state.stopped {
        return Err("Umbriel denied or stopped capture of the requested source".into());
    }
    let format = state
        .format
        .ok_or("Umbriel did not offer a supported shared-memory capture format")?;
    let shm = state
        .shm
        .as_ref()
        .ok_or("Umbriel did not advertise Wayland shared memory")?;
    let (width, height) = state.size;
    let size = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(4))
        .filter(|size| *size > 0 && *size <= MAX_BYTES)
        .ok_or("Umbriel capture dimensions exceed the shared buffer limit")?;
    let mut file = wire::memfd(c"a11y-autopilot-capture")?;
    file.set_len(u64::from(size))
        .map_err(|e| format!("cannot allocate the Umbriel capture buffer: {e}"))?;
    let pool = shm.create_pool(file.as_fd(), size as i32, &handle, ());
    let buffer = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        (width * 4) as i32,
        format,
        &handle,
        (),
    );
    pool.destroy();
    let frame = session.create_frame(&handle, ());
    frame.attach_buffer(&buffer);
    frame.damage_buffer(0, 0, width as i32, height as i32);
    frame.capture();
    wire::until(&mut queue, &mut state, |state| {
        state.frame.is_some() || state.stopped
    })?;
    state
        .frame
        .ok_or("Umbriel stopped the capture before delivering a frame")??;
    if state.transform != Some(WEnum::Value(wl_output::Transform::Normal)) {
        return Err(format!(
            "Umbriel reported an unsupported capture transform: {:?}",
            state.transform
        )
        .into());
    }
    let mut rgba = vec![0; size as usize];
    file.read_exact(&mut rgba)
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
