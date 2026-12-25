//! Watch seat activity only between our own input transactions.

use std::io;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use wayland_client::backend::WaylandError;
use wayland_client::protocol::{wl_callback, wl_registry, wl_seat};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1 as notification, ext_idle_notifier_v1 as notifier,
};

use super::wire::{self, Sync};

const BUDGET: Duration = Duration::from_millis(20);

#[derive(Default)]
struct State {
    manager: Option<notifier::ExtIdleNotifierV1>,
    seat: Option<wl_seat::WlSeat>,
    resumed: bool,
    idled: bool,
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
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "ext_idle_notifier_v1" => {
                    state.manager = Some(registry.bind(name, version.min(2), qh, ()))
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, 1, qh, ()))
                }
                _ => (),
            }
        }
    }
}

impl Dispatch<notification::ExtIdleNotificationV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &notification::ExtIdleNotificationV1,
        event: notification::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            notification::Event::Idled => state.idled = true,
            notification::Event::Resumed => {
                state.resumed = true;
                state.idled = false;
            }
            _ => (),
        }
    }
}

impl Dispatch<wl_callback::WlCallback, Sync> for State {
    fn event(
        _: &mut Self,
        callback: &wl_callback::WlCallback,
        event: wl_callback::Event,
        signal: &Sync,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        wire::done(callback, event, signal);
    }
}

delegate_noop!(State: ignore wl_seat::WlSeat);
delegate_noop!(State: ignore notifier::ExtIdleNotifierV1);

pub(super) struct Idle {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    notification: Option<notification::ExtIdleNotificationV1>,
}

impl Idle {
    pub fn open() -> Result<Self, String> {
        let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
        let queue = conn.new_event_queue();
        conn.display().get_registry(&queue.handle(), ());
        let mut idle = Self {
            conn,
            queue,
            state: State::default(),
            notification: None,
        };
        idle.sync(Duration::from_millis(150))?;
        if idle.state.manager.is_none() || idle.state.seat.is_none() {
            return Err("the Wayland compositor does not offer seat idle notifications".into());
        }
        Ok(idle)
    }

    fn sync(&mut self, budget: Duration) -> Result<(), String> {
        wire::roundtrip_before(
            &self.conn,
            &mut self.queue,
            &mut self.state,
            Instant::now() + budget,
        )
    }

    pub fn active(&self) -> bool {
        self.notification.is_some()
    }

    pub fn resume(&mut self) -> Result<(), String> {
        self.subscribe(0)
    }

    pub(super) fn subscribe(&mut self, quiet_ms: u32) -> Result<(), String> {
        if self.active() {
            return Ok(());
        }
        let manager = self
            .state
            .manager
            .as_ref()
            .expect("an idle manager was discovered");
        let seat = self
            .state
            .seat
            .as_ref()
            .expect("a Wayland seat was discovered");
        let qh = self.queue.handle();
        self.state.resumed = false;
        self.state.idled = false;
        self.notification = Some(if manager.version() >= 2 {
            manager.get_input_idle_notification(quiet_ms, seat, &qh, ())
        } else {
            manager.get_idle_notification(quiet_ms, seat, &qh, ())
        });
        self.queue.flush().map_err(|e| e.to_string())
    }

    pub(super) fn is_idle(&mut self) -> Result<bool, String> {
        // Read through a fresh compositor barrier, especially after acquiring
        // the input lock, so a queued Resumed event invalidates older evidence.
        self.sync(BUDGET)?;
        Ok(self.state.idled)
    }

    pub fn suspend(&mut self) -> Result<bool, String> {
        // Read any activity already sent by the compositor before destroying
        // the proxy; events for a destroyed proxy would be discarded.
        self.sync(BUDGET)?;
        if std::mem::take(&mut self.state.resumed) {
            return Ok(true);
        }
        if let Some(notification) = self.notification.take() {
            notification.destroy();
            // The subscription must be gone before input on another connection.
            self.sync(BUDGET)?;
        }
        Ok(false)
    }

    pub fn poll(&mut self) -> Result<bool, String> {
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| e.to_string())?;
        let deadline = Instant::now() + BUDGET;
        while !self.state.resumed && Instant::now() < deadline {
            let Some(read) = self.queue.prepare_read() else {
                break;
            };
            let mut fd = libc::pollfd {
                fd: read.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: fd points to one live descriptor and poll does not block.
            if unsafe { libc::poll(&mut fd, 1, 0) } <= 0 {
                break;
            }
            match read.read() {
                Ok(_) => (),
                Err(WaylandError::Io(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    break;
                }
                Err(e) => return Err(e.to_string()),
            }
            self.queue
                .dispatch_pending(&mut self.state)
                .map_err(|e| e.to_string())?;
        }
        Ok(std::mem::take(&mut self.state.resumed))
    }
}
