//! X11 clipboard snapshots and ownership. XFixes detects same-owner copies.

use std::collections::HashMap;
use std::sync::Arc;

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::res::{ClientIdMask, ClientIdSpec, ConnectionExt as _};
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::{xproto::*, Event};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{atom_manager, COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE};

use super::*;

atom_manager! {
    Atoms: AtomsCookie {
        CLIPBOARD, TARGETS, INCR, MULTIPLE, TIMESTAMP, SAVE_TARGETS, DELETE, ATOM_PAIR,
        UTF8_STRING, TEXT, UTF8_PLAIN: b"text/plain;charset=utf-8", PLAIN: b"text/plain",
        HTML: b"text/html", TRANSFER: b"_A11Y_AUTOPILOT_CLIPBOARD",
        HINT: b"x-kde-passwordManagerHint", TRANSIENT: b"application/x-a11y-autopilot-transient",
    }
}

#[derive(Clone)]
struct Data {
    kind: Atom,
    format: u8,
    bytes: Arc<Vec<u8>>,
}

struct Transfer {
    data: Data,
    offset: usize,
    until: Instant,
    requestor: Window,
    armed: bool,
}

pub(super) struct X11 {
    conn: RustConnection,
    window: Window,
    atoms: Atoms,
    has_xfixes: bool,
    // Counts every XFixes owner transition, including another copy by the same app.
    generation: u64,
    before: Option<Saved>,
    active: HashMap<Atom, Data>,
    owns: bool,
    armed: bool,
    activity: Activity,
    target: Option<u32>,
    transfers: HashMap<(Window, Atom), Transfer>,
    chunk: usize,
}

type Saved = (Window, u64, HashMap<Atom, Data>);

impl X11 {
    pub(super) fn connect() -> BackendResult<Self> {
        let (conn, screen) = super::super::x11::connect().map_err(io_error)?;
        let window = conn.generate_id().map_err(io_error)?;
        let atoms = Atoms::new(&conn).map_err(io_error)?;
        let root = conn.setup().roots[screen].root;
        conn.create_window(COPY_DEPTH_FROM_PARENT, window, root, 0, 0, 1, 1, 0,
            WindowClass::INPUT_ONLY, 0, &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        ).map_err(io_error)?.check().map_err(io_error)?;
        let atoms = atoms.reply().map_err(io_error)?;
        let has_xfixes = conn.xfixes_query_version(2, 0).ok().and_then(|c| c.reply().ok())
            .is_some_and(|version| version.major_version >= 2);
        if has_xfixes {
            conn.xfixes_select_selection_input(window, atoms.CLIPBOARD,
                SelectionEventMask::SET_SELECTION_OWNER | SelectionEventMask::SELECTION_WINDOW_DESTROY | SelectionEventMask::SELECTION_CLIENT_CLOSE,
            ).map_err(io_error)?.check().map_err(io_error)?;
        }
        let chunk = conn.maximum_request_bytes().saturating_sub(64).clamp(4, 64 * 1024) & !3;
        Ok(Self { conn, window, atoms, has_xfixes, generation: 0, before: None, active: HashMap::new(), owns: false,
            armed: false, activity: Activity::default(), target: None, transfers: HashMap::new(), chunk })
    }

    fn owner(&self) -> BackendResult<Window> {
        Ok(self.conn.get_selection_owner(self.atoms.CLIPBOARD).map_err(io_error)?.reply().map_err(io_error)?.owner)
    }

    fn next_event(&mut self, until: Instant) -> BackendResult<Event> {
        loop {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() { return Err(timeout()); }
            if let Some(event) = self.conn.poll_for_event().map_err(io_error)? {
                return Ok(event);
            }
            ready(self.conn.stream().as_raw_fd(), libc::POLLIN, remaining)?;
        }
    }

    fn event(&mut self, event: Event) -> BackendResult<()> {
        match event {
            Event::XfixesSelectionNotify(event) if event.selection == self.atoms.CLIPBOARD => {
                self.generation = self.generation.wrapping_add(1);
                if event.owner != self.window { self.owns = false; }
            }
            Event::SelectionClear(event) if event.selection == self.atoms.CLIPBOARD => {
                self.owns = false;
            }
            Event::SelectionRequest(event) if event.selection == self.atoms.CLIPBOARD => self.request(event)?,
            Event::PropertyNotify(event) if event.state == Property::DELETE => self.reserve_next(event.window, event.atom)?,
            _ => {}
        }
        Ok(())
    }

    fn drain(&mut self) -> BackendResult<()> {
        while let Some(event) = self.conn.poll_for_event().map_err(io_error)? {
            self.event(event)?;
        }
        Ok(())
    }

    fn property(&self, limit: usize) -> BackendResult<GetPropertyReply> {
        let size = u32::try_from(limit.div_ceil(4)).map_err(|_| too_large())?;
        let property = self.conn.get_property(true, self.window, self.atoms.TRANSFER, AtomEnum::ANY, 0, size)
            .map_err(io_error)?.reply().map_err(io_error)?;
        if property.bytes_after != 0 || property.value.len() > limit {
            return Err(too_large());
        }
        Ok(property)
    }

    fn convert(&mut self, target: Atom, limit: usize, until: Instant, expected: Option<(Window, u64)>) -> BackendResult<Option<Data>> {
        let request = |this: &Self| {
            this.conn.convert_selection(this.window, this.atoms.CLIPBOARD, target, this.atoms.TRANSFER, CURRENT_TIME)
                .map_err(io_error)?;
            this.conn.flush().map_err(io_error)
        };
        if let Some(expected) = expected {
            // Bind the conversion to the owner whose advertised types we checked,
            // without keeping the server grabbed while that owner answers.
            self.conn.grab_server().map_err(io_error)?.check().map_err(io_error)?;
            let result = (|| {
                let owner = self.owner()?;
                self.drain()?;
                if expected != (owner, self.generation) { return Err(Self::replaced()); }
                request(self)
            })();
            self.conn.ungrab_server().map_err(io_error)?.check().map_err(io_error)?;
            result?;
        } else {
            request(self)?;
        }
        let first = loop {
            match self.next_event(until)? {
                Event::SelectionNotify(e) if e.requestor == self.window && e.selection == self.atoms.CLIPBOARD && e.target == target => {
                    if e.property == NONE { return Ok(None); }
                    if e.property != self.atoms.TRANSFER { return Err(io_error("unexpected selection property")); }
                    break self.property(limit.max(4))?;
                }
                event => self.event(event)?,
            }
        };
        if first.type_ != self.atoms.INCR {
            if first.value.len() > limit { return Err(too_large()); }
            if !matches!(first.format, 8 | 16 | 32) || first.type_ == NONE {
                return Err(io_error("invalid selection property"));
            }
            return Ok(Some(Data { kind: first.type_, format: first.format, bytes: Arc::new(first.value) }));
        }
        let announced = first.value32().and_then(|mut i| i.next()).ok_or_else(|| io_error("invalid INCR header"))?;
        if announced as usize > limit { return Err(too_large()); }
        let mut bytes = Vec::new();
        let mut metadata = None;
        loop {
            match self.next_event(until)? {
                Event::PropertyNotify(e) if e.window == self.window && e.atom == self.atoms.TRANSFER && e.state == Property::NEW_VALUE => {
                    let data = self.property(limit.saturating_sub(bytes.len()))?;
                    // The property notice for the INCR header can already be queued.
                    if data.type_ == NONE { continue; }
                    let meta = (data.type_, data.format);
                    if !matches!(data.format, 8 | 16 | 32) || *metadata.get_or_insert(meta) != meta {
                        return Err(io_error("inconsistent INCR selection data"));
                    }
                    if data.value.is_empty() {
                        return Ok(Some(Data { kind: data.type_, format: data.format, bytes: Arc::new(bytes) }));
                    }
                    bytes.extend(data.value);
                }
                event => self.event(event)?,
            }
        }
    }

    fn targets(&mut self, until: Instant) -> BackendResult<Option<Vec<Atom>>> {
        let Some(data) = self.convert(self.atoms.TARGETS, 64 * 1024, until, None)? else { return Ok(None) };
        if data.kind != u32::from(AtomEnum::ATOM) || data.format != 32 {
            return Err(io_error("clipboard owner returned an invalid TARGETS list"));
        }
        Ok(Some(data.bytes.chunks_exact(4).map(|s| u32::from_ne_bytes(s.try_into().unwrap())).collect()))
    }

    fn replaced() -> BackendError {
        BackendError::stale("the X11 clipboard changed while saving it; nothing was replaced")
    }

    fn claim(&mut self, expected: Option<(Window, u64)>, nonempty: bool) -> BackendResult<bool> {
        // No other client can copy between the consistency check and the claim.
        self.conn.grab_server().map_err(io_error)?.check().map_err(io_error)?;
        let result = (|| {
            let owner = self.owner()?;
            self.drain()?;
            if expected.is_some_and(|expected| expected != (owner, self.generation)) {
                return Ok(false);
            }
            if self.target.is_some() && self.before.is_some() && !self.owns {
                return Ok(false);
            }
            let window = if nonempty { self.window } else { NONE };
            self.conn.set_selection_owner(window, self.atoms.CLIPBOARD, CURRENT_TIME)
                .map_err(io_error)?.check().map_err(io_error)?;
            if self.owner()? != window { return Err(io_error("X11 refused clipboard ownership")); }
            self.owns = nonempty;
            Ok(true)
        })();
        self.conn.ungrab_server().map_err(io_error)?.check().map_err(io_error)?;
        result
    }

    fn served(&mut self, requestor: Window, armed: bool) {
        let Some(target) = self.target.filter(|_| armed && self.armed) else { return; };
        let spec = ClientIdSpec { client: requestor, mask: ClientIdMask::LOCAL_CLIENT_PID };
        let pid = self.conn.res_query_client_ids(&[spec]).ok().and_then(|c| c.reply().ok())
            .and_then(|r| r.ids.into_iter().find_map(|id| id.value.first().copied())).filter(|pid| *pid != 0);
        match pid {
            Some(pid) if pid == target => self.activity.exact = true,
            Some(_) => {},
            None => { self.activity.uncertain = Some(Instant::now()); }
        }
    }

    fn request(&mut self, req: SelectionRequestEvent) -> BackendResult<()> {
        let property = if req.property == NONE { req.target } else { req.property };
        let mut completed = false;
        let okay = self.owns && if req.target == self.atoms.MULTIPLE {
            let pairs = self.conn.get_property(false, req.requestor, property, AtomEnum::ANY, 0, 16 * 1024)
                .map_err(io_error)?.reply();
            if let Ok(pairs) = pairs {
                let pairs = pairs.value32().filter(|_| pairs.bytes_after == 0);
                if let Some(pairs) = pairs {
                    let mut pairs: Vec<_> = pairs.collect();
                    for pair in pairs.chunks_exact_mut(2) {
                        if pair[0] == self.atoms.MULTIPLE || pair[1] == NONE || pair[1] == property {
                            pair[1] = NONE;
                        } else {
                            let (ok, data) = self.reply(req.requestor, pair[1], pair[0])?;
                            completed |= data;
                            if !ok { pair[1] = NONE; }
                        }
                    }
                    self.conn.change_property32(PropMode::REPLACE, req.requestor, property, self.atoms.ATOM_PAIR, &pairs)
                        .map_err(io_error)?.check().is_ok()
                } else { false }
            } else { false }
        } else {
            let (ok, data) = self.reply(req.requestor, property, req.target)?;
            completed = data;
            ok
        };
        let delivered = self.conn.send_event(false, req.requestor, EventMask::NO_EVENT, SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT, sequence: 0, time: req.time,
            requestor: req.requestor, selection: req.selection, target: req.target,
            property: if okay { property } else { NONE },
        }).map_err(io_error)?.check().is_ok();
        if delivered && completed { self.served(req.requestor, self.armed); }
        Ok(())
    }

    fn reply(&mut self, window: Window, prop: Atom, target: Atom) -> BackendResult<(bool, bool)> {
        if target == self.atoms.TARGETS {
            let targets: Vec<_> = [self.atoms.TARGETS, self.atoms.MULTIPLE].into_iter().chain(self.active.keys().copied()).collect();
            let ok = self.conn.change_property32(PropMode::REPLACE, window, prop, AtomEnum::ATOM, &targets)
                .map_err(io_error)?.check().is_ok();
            return Ok((ok, false));
        }
        let Some(data) = self.active.get(&target) else { return Ok((false, false)); };
        let actual_data = !matches!(target, t if t == self.atoms.HINT || t == self.atoms.TRANSIENT);
        if data.bytes.len() <= self.chunk {
            let ok = put(&self.conn, window, prop, data, &data.bytes)?;
            return Ok((ok, ok && actual_data));
        }
        if self.conn.change_window_attributes(window, &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE))
            .map_err(io_error)?.check().is_err()
        {
            return Ok((false, false));
        }
        let ok = self.conn.change_property32(PropMode::REPLACE, window, prop, self.atoms.INCR, &[data.bytes.len() as u32])
            .map_err(io_error)?.check().is_ok();
        if ok {
            self.transfers.insert((window, prop), Transfer { data: data.clone(), offset: 0, until: Instant::now() + SNAPSHOT_TIME,
                requestor: window, armed: self.armed && actual_data });
        }
        Ok((ok, false))
    }

    fn reserve_next(&mut self, window: Window, prop: Atom) -> BackendResult<()> {
        let key = (window, prop);
        let Some(transfer) = self.transfers.get_mut(&key) else { return Ok(()) };
        let end = (transfer.offset + self.chunk).min(transfer.data.bytes.len());
        let slice = &transfer.data.bytes[transfer.offset..end];
        let sent = put(&self.conn, window, prop, &transfer.data, slice)?;
        let completed = slice.is_empty() && sent;
        if !sent || completed {
            let transfer = self.transfers.remove(&key).unwrap();
            if completed { self.served(transfer.requestor, transfer.armed); }
        } else {
            transfer.offset = end;
        }
        Ok(())
    }
}

fn put(conn: &RustConnection, window: Window, prop: Atom, data: &Data, bytes: &[u8]) -> BackendResult<bool> {
    let count = bytes.len() / (usize::from(data.format) / 8);
    Ok(conn.change_property(PropMode::REPLACE, window, prop, data.kind, data.format, count as u32, bytes)
        .map_err(io_error)?.check().is_ok())
}

impl Provider for X11 {
    fn snapshot(&mut self) -> BackendResult<()> {
        if !self.has_xfixes {
            return Err(BackendError::unsupported("clipboard paste requires XFixes selection notifications"));
        }
        let owner = self.owner()?;
        self.drain()?;
        let generation = self.generation;
        let mut snapshot = HashMap::new();
        if owner != NONE {
            let until = Instant::now() + SNAPSHOT_TIME;
            let targets = self.targets(until)?.ok_or_else(|| io_error("clipboard owner did not list its formats"))?;
            // Check every name for a protected hint before requesting any values.
            let names: Vec<_> = targets.iter().map(|&t| self.conn.get_atom_name(t).map_err(io_error)).collect::<Result<_, _>>()?;
            for name in names {
                let name = name.reply().map_err(io_error)?.name;
                if protected(&String::from_utf8_lossy(&name)) { return Err(protected_error()); }
            }
            let mut remaining = LIMIT;
            for target in targets {
                if target == self.atoms.TARGETS || target == self.atoms.MULTIPLE || target == self.atoms.TIMESTAMP
                    || target == self.atoms.SAVE_TARGETS || target == self.atoms.DELETE || snapshot.contains_key(&target)
                { continue; }
                let data = self.convert(target, remaining, until, Some((owner, generation)))?
                    .ok_or_else(|| io_error("clipboard owner would not provide one of its advertised formats"))?;
                remaining -= data.bytes.len();
                snapshot.insert(target, data);
                if self.generation != generation { return Err(Self::replaced()); }
            }
            if self.owner()? != owner { return Err(Self::replaced()); }
        }
        self.before = Some((owner, generation, snapshot));
        Ok(())
    }

    fn install(&mut self, text: Option<Vec<u8>>, html: Option<Vec<u8>>, pid: Option<u32>) -> BackendResult<()> {
        let mut data = HashMap::new();
        if let Some(text) = text {
            let bytes = Arc::new(text);
            for target in [self.atoms.UTF8_STRING, self.atoms.UTF8_PLAIN, self.atoms.PLAIN, self.atoms.TEXT] {
                let kind = if target == self.atoms.TEXT { self.atoms.UTF8_STRING } else { target };
                data.insert(target, Data { kind, format: 8, bytes: bytes.clone() });
            }
            if bytes.is_ascii() {
                let kind = AtomEnum::STRING.into();
                data.insert(kind, Data { kind, format: 8, bytes });
            }
        }
        if let Some(html) = html {
            data.insert(self.atoms.HTML, Data { kind: self.atoms.HTML, format: 8, bytes: Arc::new(html) });
        }
        if pid.is_some() {
            for kind in [self.atoms.HINT, self.atoms.TRANSIENT] {
                data.insert(kind, Data { kind, format: 8, bytes: Arc::new(b"secret".to_vec()) });
            }
        }
        let expected = self.before.as_ref().map(|(owner, generation, _)| (*owner, *generation));
        if !self.claim(expected, true)? { return Err(Self::replaced()); }
        self.target = pid;
        self.active = data;
        Ok(())
    }

    fn pump(&mut self, wait: Duration) -> BackendResult<()> {
        self.drain()?;
        if ready(self.conn.stream().as_raw_fd(), libc::POLLIN, wait)? { self.drain()?; }
        let now = Instant::now();
        self.transfers.retain(|_, transfer| transfer.until > now);
        Ok(())
    }

    fn arm(&mut self) {
        self.armed = true;
        self.activity = Activity::default();
    }

    fn owned(&mut self) -> BackendResult<bool> {
        Ok(self.owns && self.owner()? == self.window)
    }

    fn activity(&self) -> &Activity { &self.activity }

    fn restore(&mut self) -> BackendResult<bool> {
        if !self.owned()? { return Ok(false); }
        let Some((_, _, data)) = self.before.as_ref() else { return Ok(false); };
        let nonempty = !data.is_empty();
        // Drain the notification from our claim before checking its generation.
        self.drain()?;
        let generation = self.generation;
        if !self.claim(Some((self.window, generation)), nonempty)? { return Ok(false); }
        let (_, _, data): Saved = self.before.take().unwrap();
        self.active = data;
        self.armed = false;
        self.target = None;
        Ok(true)
    }
}

pub(super) fn read(html: bool) -> BackendResult<Option<String>> {
    let mut x = X11::connect()?;
    if x.owner()? == NONE { return Ok(None); }
    let until = Instant::now() + SNAPSHOT_TIME;
    let offered = x.targets(until)?;
    let text = [x.atoms.UTF8_STRING, x.atoms.UTF8_PLAIN, x.atoms.PLAIN, x.atoms.TEXT, AtomEnum::STRING.into()];
    let html_atom = x.atoms.HTML;
    let choices = if html { std::slice::from_ref(&html_atom) } else { &text };
    for &target in choices {
        if offered.as_ref().is_some_and(|offered| !offered.contains(&target)) { continue; }
        if let Some(data) = x.convert(target, LIMIT, until, None)? {
            if data.format != 8 { return Err(io_error("the clipboard did not provide text bytes")); }
            let bytes = Arc::try_unwrap(data.bytes).unwrap_or_else(|bytes| bytes.as_ref().clone());
            return decode(bytes, data.kind == u32::from(AtomEnum::STRING));
        }
    }
    Ok(None)
}
