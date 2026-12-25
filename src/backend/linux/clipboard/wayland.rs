//! One data-control connection owns both the snapshot offer and the new source.

use std::collections::HashMap;
use std::os::fd::AsFd as _;
use std::sync::{mpsc, Arc};

use wayland_client::backend::ObjectId;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1 as ext_device, ext_data_control_manager_v1 as ext_manager,
    ext_data_control_offer_v1 as ext_offer, ext_data_control_source_v1 as ext_source,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1 as wlr_device, zwlr_data_control_manager_v1 as wlr_manager,
    zwlr_data_control_offer_v1 as wlr_offer, zwlr_data_control_source_v1 as wlr_source,
};

use super::*;

type Formats = HashMap<String, Arc<Vec<u8>>>;

#[derive(Clone)]
enum Offer {
    Ext(ext_offer::ExtDataControlOfferV1),
    Wlr(wlr_offer::ZwlrDataControlOfferV1),
}

impl Offer {
    fn id(&self) -> ObjectId {
        match self { Self::Ext(o) => o.id(), Self::Wlr(o) => o.id() }
    }

    fn close(self) {
        match self { Self::Ext(o) => o.destroy(), Self::Wlr(o) => o.destroy() }
    }

    fn receive(&self, mime: String, fd: std::os::fd::BorrowedFd<'_>) {
        match self { Self::Ext(o) => o.receive(mime, fd), Self::Wlr(o) => o.receive(mime, fd) }
    }
}

enum Device {
    Ext(ext_manager::ExtDataControlManagerV1, ext_device::ExtDataControlDeviceV1),
    Wlr(wlr_manager::ZwlrDataControlManagerV1, wlr_device::ZwlrDataControlDeviceV1),
}

struct Source {
    formats: Arc<Formats>,
}

struct Transfer {
    source: ObjectId,
    completed: Instant,
    request: u64,
    delivered: bool,
}

struct State {
    offers: HashMap<ObjectId, Vec<String>>,
    selection: Option<Offer>,
    generation: u64,
    current: Option<ObjectId>,
    finished: bool,
    activity: Activity,
    request: u64,
    armed_at: Option<u64>,
    tx: mpsc::Sender<Transfer>,
    rx: mpsc::Receiver<Transfer>,
    outstanding: usize,
}

impl State {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self { offers: HashMap::new(), selection: None, generation: 0, current: None, finished: false,
            activity: Activity::default(), request: 0, armed_at: None, tx, rx, outstanding: 0 }
    }

    fn selection(&mut self, id: Option<Offer>) {
        if let Some(previous) = self.selection.take() {
            self.offers.remove(&previous.id());
            previous.close();
        }
        self.selection = id;
        self.generation = self.generation.wrapping_add(1);
    }

    fn send(&mut self, source: ObjectId, data: &Source, mime: &str, fd: OwnedFd) {
        let Some(bytes) = data.formats.get(mime) else { return; };
        if self.outstanding >= 32 { return; }
        let request = self.request;
        self.request = self.request.wrapping_add(1);
        let bytes = bytes.clone();
        let tx = self.tx.clone();
        let actual = !protected(mime);
        self.outstanding += 1;
        if thread::Builder::new().name("clipboard-transfer".into()).spawn(move || {
            let delivered = send_pipe(fd, &bytes).is_ok() && actual;
            let _ = tx.send(Transfer { source, completed: Instant::now(), request, delivered });
        }).is_err() {
            self.outstanding -= 1;
        }
    }

    fn completed(&mut self) {
        for read in self.rx.try_iter() {
            self.outstanding -= 1;
            if read.delivered && self.armed_at.is_some_and(|armed| read.request >= armed)
                && self.current.as_ref() == Some(&read.source)
            {
                // Data-control reports send completion, not recipient PID.
                self.activity.uncertain = Some(self.activity.uncertain.map_or(read.completed, |old| old.max(read.completed)));
            }
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents,
             _: &Connection, _: &QueueHandle<Self>) {}
}
delegate_noop!(State: ignore wl_seat::WlSeat);
delegate_noop!(State: ignore ext_manager::ExtDataControlManagerV1);
delegate_noop!(State: ignore wlr_manager::ZwlrDataControlManagerV1);

macro_rules! dispatch {
    ($device:ident::$d:ident, $offer:ident::$o:ident, $source:ident::$s:ident, $variant:ident) => {
        impl Dispatch<$device::$d, ()> for State {
            fn event(state: &mut Self, _: &$device::$d, event: $device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
                match event {
                    $device::Event::DataOffer { id } => { state.offers.entry(id.id()).or_default(); }
                    $device::Event::Selection { id } => state.selection(id.map(Offer::$variant)),
                    $device::Event::PrimarySelection { id: Some(id) } => {
                        state.offers.remove(&id.id());
                        id.destroy();
                    }
                    $device::Event::Finished => state.finished = true,
                    _ => {}
                }
            }
            wayland_client::event_created_child!(State, $device::$d, [
                $device::EVT_DATA_OFFER_OPCODE => ($offer::$o, ()),
            ]);
        }
        impl Dispatch<$offer::$o, ()> for State {
            fn event(state: &mut Self, offer: &$offer::$o, event: $offer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
                if let $offer::Event::Offer { mime_type } = event {
                    state.offers.entry(offer.id()).or_default().push(mime_type);
                }
            }
        }
        impl Dispatch<$source::$s, Source> for State {
            fn event(state: &mut Self, source: &$source::$s, event: $source::Event, data: &Source, _: &Connection, _: &QueueHandle<Self>) {
                match event {
                    $source::Event::Send { mime_type, fd } => state.send(source.id(), data, &mime_type, fd),
                    $source::Event::Cancelled => {
                        if state.current.as_ref() == Some(&source.id()) { state.current = None; }
                        source.destroy();
                    }
                    _ => {}
                }
            }
        }
    }
}

dispatch!(ext_device::ExtDataControlDeviceV1, ext_offer::ExtDataControlOfferV1, ext_source::ExtDataControlSourceV1, Ext);
dispatch!(wlr_device::ZwlrDataControlDeviceV1, wlr_offer::ZwlrDataControlOfferV1, wlr_source::ZwlrDataControlSourceV1, Wlr);

pub(super) struct Wayland {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    device: Device,
    before: Option<(u64, Arc<Formats>)>,
}

impl Wayland {
    pub(super) fn connect() -> BackendResult<Self> {
        let conn = Connection::connect_to_env().map_err(io_error)?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn).map_err(io_error)?;
        let handle = queue.handle();
        let seats: Vec<_> = globals.contents().clone_list().into_iter()
            .filter(|g| g.interface == "wl_seat").collect();
        let [seat] = seats.as_slice() else {
            return Err(BackendError::unsupported("clipboard ownership requires exactly one Wayland seat"));
        };
        let seat = globals.registry().bind::<wl_seat::WlSeat, _, _>(seat.name, 1, &handle, ());
        let device = if let Ok(manager) = globals.bind::<ext_manager::ExtDataControlManagerV1, _, _>(&handle, 1..=1, ()) {
            let device = manager.get_data_device(&seat, &handle, ());
            Device::Ext(manager, device)
        } else {
            let manager: wlr_manager::ZwlrDataControlManagerV1 = globals.bind(&handle, 1..=2, ())
                .map_err(|_| BackendError::unsupported("the compositor does not expose ext-data-control or wlr-data-control"))?;
            let device = manager.get_data_device(&seat, &handle, ());
            Device::Wlr(manager, device)
        };
        let mut state = State::new();
        queue.roundtrip(&mut state).map_err(io_error)?;
        Ok(Self { conn, queue, state, device, before: None })
    }

    fn selection_changed() -> BackendError {
        BackendError::stale("the Wayland clipboard changed while saving it; nothing was replaced")
    }

    fn receive(&mut self, offer: &Offer, mime: String, deadline: Instant, limit: usize) -> BackendResult<Vec<u8>> {
        use std::os::fd::{AsFd, FromRawFd};
        let mut ends = [-1; 2];
        // SAFETY: pipe2 initializes both entries on success, transferring both fds.
        if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
            return Err(io_error(io::Error::last_os_error()));
        }
        // SAFETY: both descriptors were just allocated by pipe2.
        let mut reader = unsafe { std::fs::File::from_raw_fd(ends[0]) };
        let writer = unsafe { OwnedFd::from_raw_fd(ends[1]) };
        offer.receive(mime, writer.as_fd());
        self.queue.flush().map_err(io_error)?;
        drop(writer);
        let mut bytes = Vec::new();
        let mut chunk = [0; 16 * 1024];
        let generation = self.state.generation;
        loop {
            if Instant::now() >= deadline { return Err(timeout()); }
            self.pump(Duration::ZERO)?;
            if self.state.generation != generation { return Err(Self::selection_changed()); }
            if !ready(reader.as_raw_fd(), libc::POLLIN, TICK)? { continue; }
            match reader.read(&mut chunk) {
                Ok(0) => return Ok(bytes),
                Ok(n) if bytes.len().saturating_add(n) <= limit => bytes.extend_from_slice(&chunk[..n]),
                Ok(_) => return Err(too_large()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {},
                Err(e) => return Err(io_error(e)),
            }
        }
    }

    fn sync(&mut self) -> BackendResult<()> {
        self.queue.roundtrip(&mut self.state).map_err(io_error)?;
        self.state.completed();
        if self.state.finished { return Err(io_error("Wayland data control was revoked")); }
        Ok(())
    }

    fn own(&mut self, formats: Arc<Formats>) -> BackendResult<()> {
        let handle = self.queue.handle();
        self.state.armed_at = None;
        let nonempty = !formats.is_empty();
        let current = match &self.device {
            Device::Ext(manager, device) => {
                let source = nonempty.then(|| manager.create_data_source(&handle, Source { formats: formats.clone() }));
                if let Some(source) = &source {
                    for mime in formats.keys() { source.offer(mime.clone()); }
                }
                device.set_selection(source.as_ref());
                source.map(|s| s.id())
            }
            Device::Wlr(manager, device) => {
                let source = nonempty.then(|| manager.create_data_source(&handle, Source { formats: formats.clone() }));
                if let Some(source) = &source {
                    for mime in formats.keys() { source.offer(mime.clone()); }
                }
                device.set_selection(source.as_ref());
                source.map(|s| s.id())
            }
        };
        self.state.current = current;
        self.sync()?;
        if nonempty && self.state.current.is_none() {
            return Err(BackendError::stale("another application took clipboard ownership"));
        }
        Ok(())
    }
}

impl Provider for Wayland {
    fn snapshot(&mut self) -> BackendResult<()> {
        self.sync()?;
        let generation = self.state.generation;
        let mut before = Formats::new();
        if let Some(offer) = self.state.selection.clone() {
            let types = self.state.offers.get(&offer.id()).ok_or_else(|| io_error("the clipboard offer is incomplete"))?.clone();
            if types.iter().any(|name| protected(name)) { return Err(protected_error()); }
            let deadline = Instant::now() + SNAPSHOT_TIME;
            let mut remaining = LIMIT;
            for mime in types {
                if is_selection_metadata(&mime) || before.contains_key(&mime) { continue; }
                let data = self.receive(&offer, mime.clone(), deadline, remaining).map_err(|err| {
                    if err.kind == ErrorKind::Busy {
                        let name: String = mime.chars().take(160).collect();
                        BackendError::new(
                            ErrorKind::Busy,
                            format!("clipboard format {name:?} did not finish before the deadline; the clipboard was not replaced"),
                        )
                    } else {
                        err
                    }
                })?;
                remaining -= data.len();
                before.insert(mime, Arc::new(data));
            }
        }
        self.sync()?;
        if generation != self.state.generation { return Err(Self::selection_changed()); }
        self.before = Some((generation, Arc::new(before)));
        Ok(())
    }

    fn install(&mut self, text: Option<Vec<u8>>, html: Option<Vec<u8>>, pid: Option<u32>) -> BackendResult<()> {
        let mut data = Formats::new();
        if let Some(text) = text {
            let text = Arc::new(text);
            for mime in ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "TEXT"] {
                data.insert(mime.into(), text.clone());
            }
            if text.is_ascii() { data.insert("STRING".into(), text); }
        }
        if let Some(html) = html { data.insert("text/html".into(), Arc::new(html)); }
        if pid.is_some() {
            let secret = Arc::new(b"secret".to_vec());
            data.insert(HINT.into(), secret.clone());
            data.insert(TRANSIENT.into(), secret);
        }
        self.sync()?;
        if self.before.as_ref().is_some_and(|(g, _)| *g != self.state.generation) {
            return Err(Self::selection_changed());
        }
        self.own(Arc::new(data))
    }

    fn pump(&mut self, wait: Duration) -> BackendResult<()> {
        self.queue.dispatch_pending(&mut self.state).map_err(io_error)?;
        self.queue.flush().map_err(io_error)?;
        if let Some(read) = self.queue.prepare_read() {
            if ready(self.conn.as_fd().as_raw_fd(), libc::POLLIN, wait)? {
                match read.read() {
                    Ok(_) => {},
                    Err(wayland_client::backend::WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {},
                    Err(e) => return Err(io_error(e)),
                }
            }
        }
        self.queue.dispatch_pending(&mut self.state).map_err(io_error)?;
        self.state.completed();
        Ok(())
    }

    fn arm(&mut self) {
        self.state.armed_at = Some(self.state.request);
        self.state.activity = Activity::default();
    }

    fn owned(&mut self) -> BackendResult<bool> {
        Ok(!self.state.finished && self.state.current.is_some())
    }

    fn activity(&self) -> &Activity { &self.state.activity }

    fn restore(&mut self) -> BackendResult<bool> {
        self.sync()?;
        if !self.owned()? { return Ok(false); }
        let Some((_, data)) = &self.before else { return Ok(false); };
        self.own(data.clone())?;
        self.before = None;
        Ok(true)
    }
}
