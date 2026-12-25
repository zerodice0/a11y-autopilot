//! Read cursor metadata without mapping a surface or capturing screen pixels.

use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use wayland_client::protocol::{wl_callback, wl_output, wl_pointer, wl_registry, wl_seat};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1 as source,
    ext_output_image_capture_source_manager_v1 as output_source,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_cursor_session_v1 as cursor, ext_image_copy_capture_manager_v1 as copy,
};

use super::wire::{self, Sync};
use crate::backend::DisplayInfo;

const BUDGET: Duration = Duration::from_millis(14);

struct Output {
    handle: wl_output::WlOutput,
    display: Option<DisplayInfo>,
    point: Option<(f64, f64)>,
}

#[derive(Default)]
struct State {
    outputs: Vec<(u32, Output)>,
    displays: Vec<DisplayInfo>,
    seat: Option<wl_seat::WlSeat>,
    source: Option<output_source::ExtOutputImageCaptureSourceManagerV1>,
    copy: Option<copy::ExtImageCopyCaptureManagerV1>,
    require_consistent_position: bool,
}

impl State {
    fn position(&self) -> Option<(f64, f64)> {
        let mut positions = self.outputs.iter().filter_map(|(_, output)| {
            let point = output.point?;
            output
                .display
                .as_ref()?
                .bounds
                .contains(point.0, point.1)
                .then_some(point)
        });
        let first = positions.next()?;
        if self.require_consistent_position && positions.any(|point| !super::same_point(first, point)) {
            // Sway can still report a cursor on the old output after entering
            // another one. Do not mistake their order for physical motion.
            return None;
        }
        Some(first)
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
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
                "wl_output" if version >= 4 => state.outputs.push((
                    name,
                    Output {
                        handle: registry.bind(name, 4, qh, name),
                        display: None,
                        point: None,
                    },
                )),
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(5), qh, ()))
                }
                "ext_output_image_capture_source_manager_v1" => {
                    state.source = Some(registry.bind(name, 1, qh, ()))
                }
                "ext_image_copy_capture_manager_v1" => {
                    state.copy = Some(registry.bind(name, 1, qh, ()))
                }
                _ => (),
            },
            wl_registry::Event::GlobalRemove { name } => {
                state.outputs.retain(|(global, _)| *global != name)
            }
            _ => (),
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            if let Some((_, output)) = state.outputs.iter_mut().find(|(id, _)| id == global) {
                output.display = state
                    .displays
                    .iter()
                    .find(|display| display.id == name)
                    .cloned();
            }
        }
    }
}

impl Dispatch<cursor::ExtImageCopyCaptureCursorSessionV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &cursor::ExtImageCopyCaptureCursorSessionV1,
        event: cursor::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((_, output)) = state.outputs.iter_mut().find(|(id, _)| id == global) else {
            return;
        };
        let Some(display) = &output.display else {
            return;
        };
        match event {
            cursor::Event::Position { x, y } => {
                // Cursor metadata is already in transformed buffer pixels,
                // unlike the pixel rows returned by wlr-screencopy.
                let point = (
                    display.bounds.x + f64::from(x) / display.scale,
                    display.bounds.y + f64::from(y) / display.scale,
                );
                output.point = Some(point);
            }
            cursor::Event::Leave => output.point = None,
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

delegate_noop!(State: ignore wl_seat::WlSeat);
delegate_noop!(State: ignore wl_pointer::WlPointer);
delegate_noop!(State: ignore source::ExtImageCaptureSourceV1);
delegate_noop!(State: ignore output_source::ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(State: ignore copy::ExtImageCopyCaptureManagerV1);

pub(super) struct Pointer {
    queue: EventQueue<State>,
    state: State,
}

impl Pointer {
    pub fn start(displays: Vec<DisplayInfo>) -> Result<Self, String> {
        let deadline = Instant::now() + BUDGET;
        let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let mut state = State {
            displays,
            ..State::default()
        };
        conn.display().get_registry(&qh, ());
        wire::roundtrip_before(&conn, &mut queue, &mut state, deadline)?;
        let source = state
            .source
            .as_ref()
            .ok_or("Wayland has no output capture source")?;
        let copy = state
            .copy
            .as_ref()
            .ok_or("Wayland has no cursor capture protocol")?;
        let seat = state
            .seat
            .as_ref()
            .ok_or("Wayland has no seat for cursor metadata")?;
        let pointer = seat.get_pointer(&qh, ());
        for (global, output) in &state.outputs {
            let capture = source.create_source(&output.handle, &qh, ());
            copy.create_pointer_cursor_session(&capture, &pointer, &qh, *global);
        }
        wire::roundtrip_before(&conn, &mut queue, &mut state, deadline)?;
        Ok(Self { queue, state })
    }

    pub(super) fn require_consistent_position(mut self) -> Self {
        self.state.require_consistent_position = true;
        self
    }

    pub(super) fn wait_for(&mut self, point: (f64, f64), deadline: Instant) -> bool {
        wire::dispatch(&mut self.queue, &mut self.state, |state| {
            state.position().is_some_and(|current| super::same_point(current, point))
        }, deadline, None).unwrap_or(false)
    }

    pub fn sample(&mut self) -> Result<Option<(f64, f64)>, String> {
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| e.to_string())?;
        // Drain the immediately available metadata without waiting for a frame.
        let deadline = Instant::now() + BUDGET;
        while Instant::now() < deadline {
            let Some(read) = self.queue.prepare_read() else {
                break;
            };
            let mut fd = libc::pollfd {
                fd: read.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: fd contains one live descriptor, and poll is nonblocking.
            if unsafe { libc::poll(&mut fd, 1, 0) } <= 0 {
                break;
            }
            read.read().map_err(|e| e.to_string())?;
            self.queue
                .dispatch_pending(&mut self.state)
                .map_err(|e| e.to_string())?;
        }
        Ok(self.state.position())
    }
}
