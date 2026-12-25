//! Wake a live window scan on top-level window changes without retaining window data.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use wayland_client::protocol::{wl_callback, wl_registry};
use wayland_client::{event_created_child, Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1 as handle, ext_foreign_toplevel_list_v1 as list,
};
use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window_management as plasma;
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1 as wlr_handle, zwlr_foreign_toplevel_manager_v1 as wlr,
};

use super::wire::{self, Sync};
use crate::backend::WindowWatch;

#[derive(Default)]
struct State {
    subscribed: bool,
    changed: bool,
    stopped: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event,
        _: &(), _: &Connection, queue: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global { name, interface, version } = event else { return };
        if state.subscribed { return; }
        match interface.as_str() {
            "org_kde_plasma_window_management" => {
                // Starting with v17, stacking changes no longer carry an entire ID list.
                registry.bind::<plasma::OrgKdePlasmaWindowManagement, _, _>(name, version.min(17), queue, ());
            }
            "ext_foreign_toplevel_list_v1" => {
                registry.bind::<list::ExtForeignToplevelListV1, _, _>(name, 1, queue, ());
            }
            "zwlr_foreign_toplevel_manager_v1" => {
                registry.bind::<wlr::ZwlrForeignToplevelManagerV1, _, _>(name, 1, queue, ());
            }
            _ => return,
        }
        state.subscribed = true;
    }
}

impl Dispatch<plasma::OrgKdePlasmaWindowManagement, ()> for State {
    fn event(
        state: &mut Self, _: &plasma::OrgKdePlasmaWindowManagement, event: plasma::Event,
        _: &(), _: &Connection, _: &QueueHandle<Self>,
    ) {
        state.changed |= matches!(event,
            plasma::Event::Window { .. } | plasma::Event::WindowWithUuid { .. } |
            plasma::Event::StackingOrderChanged { .. } | plasma::Event::StackingOrderUuidChanged { .. } |
            plasma::Event::StackingOrderChanged2);
    }
}

impl Dispatch<list::ExtForeignToplevelListV1, ()> for State {
    event_created_child!(State, list::ExtForeignToplevelListV1, [
        list::EVT_TOPLEVEL_OPCODE => (handle::ExtForeignToplevelHandleV1, ())
    ]);

    fn event(
        state: &mut Self, _: &list::ExtForeignToplevelListV1, event: list::Event,
        _: &(), _: &Connection, _: &QueueHandle<Self>,
    ) {
        state.stopped |= matches!(event, list::Event::Finished);
    }
}

impl Dispatch<handle::ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self, window: &handle::ExtForeignToplevelHandleV1, event: handle::Event,
        _: &(), _: &Connection, _: &QueueHandle<Self>,
    ) {
        match event {
            handle::Event::Done => state.changed = true,
            handle::Event::Closed => {
                state.changed = true;
                window.destroy();
            }
            _ => (),
        }
    }
}

impl Dispatch<wlr::ZwlrForeignToplevelManagerV1, ()> for State {
    event_created_child!(State, wlr::ZwlrForeignToplevelManagerV1, [
        wlr::EVT_TOPLEVEL_OPCODE => (wlr_handle::ZwlrForeignToplevelHandleV1, ())
    ]);

    fn event(
        state: &mut Self, _: &wlr::ZwlrForeignToplevelManagerV1, event: wlr::Event,
        _: &(), _: &Connection, _: &QueueHandle<Self>,
    ) {
        state.stopped |= matches!(event, wlr::Event::Finished);
    }
}

impl Dispatch<wlr_handle::ZwlrForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self, window: &wlr_handle::ZwlrForeignToplevelHandleV1, event: wlr_handle::Event,
        _: &(), _: &Connection, _: &QueueHandle<Self>,
    ) {
        match event {
            wlr_handle::Event::Done => state.changed = true,
            wlr_handle::Event::Closed => {
                state.changed = true;
                window.destroy();
            }
            _ => (),
        }
    }
}

impl Dispatch<wl_callback::WlCallback, Sync> for State {
    fn event(
        _: &mut Self, proxy: &wl_callback::WlCallback, event: wl_callback::Event,
        sync: &Sync, _: &Connection, _: &QueueHandle<Self>,
    ) {
        wire::done(proxy, event, sync);
    }
}

struct Watch {
    queue: EventQueue<State>,
    state: State,
}

pub(in crate::backend::linux) fn watch_windows() -> Option<Box<dyn WindowWatch>> {
    let conn = Connection::connect_to_env().ok()?;
    let mut queue = conn.new_event_queue();
    conn.display().get_registry(&queue.handle(), ());
    let mut state = State::default();
    let deadline = Instant::now() + Duration::from_millis(20);
    wire::roundtrip_before(&conn, &mut queue, &mut state, deadline).ok()?;
    if !state.subscribed { return None; }
    wire::roundtrip_before(&conn, &mut queue, &mut state, deadline).ok()?;
    state.changed = false;
    (!state.stopped).then(|| Box::new(Watch { queue, state }) as Box<dyn WindowWatch>)
}

impl WindowWatch for Watch {
    fn wait(&mut self, deadline: Instant, cancelled: &mut dyn FnMut() -> bool) -> bool {
        let cancelled = RefCell::new(cancelled);
        let result = wire::dispatch(
            &mut self.queue, &mut self.state, |state| state.changed || state.stopped,
            deadline, Some(&|| cancelled.borrow_mut()()),
        );
        self.state.changed = false;
        result.is_ok() && !self.state.stopped
    }
}
