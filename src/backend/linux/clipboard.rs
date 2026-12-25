//! Focus-free Wayland clipboard and X11 CLIPBOARD selection ownership.

use std::collections::HashMap;
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use wl_clipboard_rs::{copy, paste};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::{xproto::*, Event};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{atom_manager, COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE};

use crate::backend::x11_logic::{session_kind, SessionKind};
use crate::backend::{BackendError, BackendResult, ErrorKind, PasteClipboard, PasteStatus};

const DEADLINE: Duration = Duration::from_secs(4);
const NO_DISPLAY: &str = "the clipboard requires a Wayland or X11 display";

atom_manager! {
    Atoms: AtomsCookie {
        CLIPBOARD,
        TARGETS,
        INCR,
        UTF8_STRING,
        TEXT,
        UTF8_PLAIN: b"text/plain;charset=utf-8",
        PLAIN: b"text/plain",
        HTML: b"text/html",
        TRANSFER: b"_A11Y_AUTOPILOT_CLIPBOARD",
    }
}

pub fn support() -> Result<(), String> {
    match session_kind() {
        SessionKind::Wayland => {
            match paste::get_mime_types(paste::ClipboardType::Regular, paste::Seat::Unspecified) {
                Ok(_) | Err(paste::Error::ClipboardEmpty) => Ok(()),
                Err(e) => Err(wayland_paste_error(e).message),
            }
        }
        SessionKind::X11 => super::x11::connect()
            .map(|_| ())
            .map_err(|e| format!("cannot connect to the X11 clipboard: {e}")),
        SessionKind::Headless => Err(NO_DISPLAY.to_string()),
    }
}

pub fn read(html: bool) -> BackendResult<Option<String>> {
    match session_kind() {
        SessionKind::Wayland => wayland_read(html),
        SessionKind::X11 => x11_read(html),
        SessionKind::Headless => Err(BackendError::unsupported(NO_DISPLAY)),
    }
}

pub fn write(text: &str, html: Option<&str>) -> BackendResult<()> {
    match session_kind() {
        SessionKind::Wayland => wayland_write(Some(text), html, None),
        SessionKind::X11 => x11_claim(Some(text), html, None, None).map(|_| ()),
        SessionKind::Headless => Err(BackendError::unsupported(NO_DISPLAY)),
    }
}

enum Ownership {
    Wayland(String),
    X11 { owner: Window, read: Arc<AtomicU8> },
}

struct Temporary {
    text: Option<String>,
    html: Option<String>,
    ownership: Ownership,
}

impl PasteClipboard for Temporary {
    fn arm(&self) {
        if let Ownership::X11 { read, .. } = &self.ownership {
            read.store(1, Ordering::Release);
        }
    }

    fn finish(self: Box<Self>) -> BackendResult<PasteStatus> {
        let text = self.text.as_deref();
        let html = self.html.as_deref();
        match &self.ownership {
            Ownership::Wayland(marker) => {
                let restored = match paste::get_mime_types(paste::ClipboardType::Regular, paste::Seat::Unspecified) {
                    Ok(types) => types.contains(marker),
                    Err(paste::Error::ClipboardEmpty) => false,
                    Err(e) => return Err(wayland_paste_error(e)),
                };
                if restored {
                    wayland_write(text, html, None)?;
                }
                // wl-clipboard-rs serves requests on its own thread without a
                // per-transfer callback. Do not infer consumption from delivery.
                Ok(PasteStatus { requested: false, restored })
            }
            Ownership::X11 { owner, read } => {
                let restored = x11_claim(text, html, Some(*owner), None)?.is_some();
                Ok(PasteStatus { requested: read.load(Ordering::Acquire) == 2, restored })
            }
        }
    }
}

pub(super) fn begin(text: Option<&str>, html: Option<&str>) -> BackendResult<Box<dyn PasteClipboard>> {
    let (text_before, html_before, ownership) = match session_kind() {
        SessionKind::Wayland => {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let marker = format!("application/x-a11y-paste-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
            let text_before = wayland_read(false)?;
            let html_before = wayland_read(true)?;
            wayland_write(text, html, Some(&marker))?;
            (text_before, html_before, Ownership::Wayland(marker))
        }
        SessionKind::X11 => {
            let (conn, win, atoms) = x11_window()?;
            let prior = selection_owner(&conn, &atoms)?;
            let text_before = x11_read(false)?;
            let html_before = x11_read(true)?;
            // Keep the connection alive until after the conditional claim.
            let read = Arc::new(AtomicU8::new(0));
            let owner = x11_claim(text, html, Some(prior), Some(read.clone()))?
                .ok_or_else(|| xerr("the clipboard changed while saving its contents"))?;
            let _ = conn.destroy_window(win);
            (text_before, html_before, Ownership::X11 { owner, read })
        }
        SessionKind::Headless => return Err(BackendError::unsupported(NO_DISPLAY)),
    };
    Ok(Box::new(Temporary { text: text_before, html: html_before, ownership }))
}

fn wayland_write(text: Option<&str>, html: Option<&str>, marker: Option<&str>) -> BackendResult<()> {
    let mut formats = Vec::with_capacity(3);
    if let Some(text) = text {
        formats.push(copy::MimeSource { source: copy::Source::Bytes(text.as_bytes().into()), mime_type: copy::MimeType::Text });
    }
    if let Some(html) = html {
        formats.push(copy::MimeSource { source: copy::Source::Bytes(html.as_bytes().into()), mime_type: copy::MimeType::Specific("text/html".into()) });
    }
    if let Some(marker) = marker {
        formats.push(copy::MimeSource { source: copy::Source::Bytes(Box::new([])), mime_type: copy::MimeType::Specific(marker.into()) });
    }
    let result = if formats.is_empty() {
        copy::clear(copy::ClipboardType::Regular, copy::Seat::All)
    } else {
        copy::Options::new().copy_multi(formats)
    };
    result.map_err(|e| match e {
        copy::Error::MissingProtocol { .. } | copy::Error::NoSeats => BackendError::unsupported(format!("Wayland clipboard is unavailable: {e}; the compositor must expose ext-data-control-v1 or wlr-data-control")),
        _ => BackendError::failed(format!("cannot claim the Wayland clipboard: {e}")),
    })
}

fn wayland_paste_error(error: paste::Error) -> BackendError {
    match error {
        paste::Error::MissingProtocol { .. } | paste::Error::NoSeats => BackendError::unsupported(format!("Wayland clipboard is unavailable: {error}; the compositor must expose ext-data-control-v1 or wlr-data-control")),
        _ => BackendError::failed(format!("reading the Wayland clipboard: {error}")),
    }
}

fn wait_fd(fd: RawFd, until: Instant) -> BackendResult<()> {
    while let Some(remaining) = until.checked_duration_since(Instant::now()) {
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: pollfd is one initialized pollfd and remains live for the call.
        let ready = unsafe { libc::poll(&mut pollfd, 1, remaining.as_millis().max(1) as i32) };
        if ready > 0 {
            return Ok(());
        }
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(BackendError::failed(format!(
                    "waiting for clipboard data: {error}"
                )));
            }
        }
    }
    Err(BackendError::new(
        ErrorKind::Busy,
        "the clipboard owner did not send all of its data before the deadline",
    ))
}

fn decode_text(bytes: Vec<u8>, latin1: bool) -> BackendResult<Option<String>> {
    match String::from_utf8(bytes) {
        Ok(text) => Ok(Some(text)),
        Err(e) if latin1 => Ok(Some(e.into_bytes().into_iter().map(char::from).collect())),
        Err(_) => Err(BackendError::failed(
            "the clipboard owner returned invalid UTF-8 text",
        )),
    }
}

fn wayland_read(html: bool) -> BackendResult<Option<String>> {
    let until = Instant::now() + DEADLINE;
    let (mut reader, mime) = match paste::get_contents(
        paste::ClipboardType::Regular,
        paste::Seat::Unspecified,
        if html {
            paste::MimeType::Specific("text/html")
        } else {
            paste::MimeType::Text
        },
    ) {
        Ok(result) => result,
        Err(paste::Error::ClipboardEmpty | paste::Error::NoMimeType | paste::Error::NoSeats) => {
            return Ok(None)
        }
        Err(e) => return Err(wayland_paste_error(e)),
    };
    let mut chunk = [0; 16 * 1024];
    let mut bytes = Vec::new();
    loop {
        wait_fd(reader.as_fd().as_raw_fd(), until)?;
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(BackendError::failed(format!(
                    "reading the Wayland clipboard transfer: {e}"
                )))
            }
        }
    }
    decode_text(bytes, mime == "STRING")
}

fn xerr(e: impl std::fmt::Display) -> BackendError {
    BackendError::failed(format!("X11 clipboard: {e}"))
}

fn x11_window() -> BackendResult<(RustConnection, Window, Atoms)> {
    let (conn, screen) = super::x11::connect().map_err(xerr)?;
    let window = conn.generate_id().map_err(xerr)?;
    let atoms = Atoms::new(&conn).map_err(xerr)?;
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        window,
        conn.setup().roots[screen].root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )
    .map_err(xerr)?
    .check()
    .map_err(xerr)?;
    let atoms = atoms.reply().map_err(xerr)?;
    Ok((conn, window, atoms))
}

fn next_event(conn: &RustConnection, until: Instant) -> BackendResult<Event> {
    loop {
        if Instant::now() >= until {
            return Err(BackendError::new(
                ErrorKind::Busy,
                "the X11 clipboard owner did not finish the transfer before the deadline",
            ));
        }
        if let Some(event) = conn.poll_for_event().map_err(xerr)? {
            return Ok(event);
        }
        wait_fd(conn.stream().as_raw_fd(), until)?;
    }
}

fn x11_convert(
    conn: &RustConnection,
    win: Window,
    atoms: &Atoms,
    target: Atom,
    until: Instant,
) -> BackendResult<Option<GetPropertyReply>> {
    conn.convert_selection(win, atoms.CLIPBOARD, target, atoms.TRANSFER, CURRENT_TIME)
        .map_err(xerr)?;
    conn.flush().map_err(xerr)?;
    loop {
        let Event::SelectionNotify(event) = next_event(conn, until)? else {
            continue;
        };
        if event.requestor == win && event.selection == atoms.CLIPBOARD && event.target == target {
            return if event.property == NONE {
                Ok(None)
            } else if event.property == atoms.TRANSFER {
                conn.get_property(true, win, atoms.TRANSFER, AtomEnum::ANY, 0, u32::MAX)
                    .map_err(xerr)?
                    .reply()
                    .map(Some)
                    .map_err(xerr)
            } else {
                Err(xerr("the clipboard owner named an unexpected property"))
            };
        }
    }
}

fn x11_incremental(
    conn: &RustConnection,
    win: Window,
    atoms: &Atoms,
    until: Instant,
) -> BackendResult<(Atom, Vec<u8>)> {
    let mut bytes = Vec::new();
    let mut actual_type = NONE;
    loop {
        let Event::PropertyNotify(event) = next_event(conn, until)? else {
            continue;
        };
        if event.window != win || event.atom != atoms.TRANSFER || event.state != Property::NEW_VALUE
        {
            continue;
        }
        let chunk = conn
            .get_property(true, win, atoms.TRANSFER, AtomEnum::ANY, 0, u32::MAX)
            .map_err(xerr)?
            .reply()
            .map_err(xerr)?;
        if chunk.format != 8
            || chunk.type_ == NONE
            || chunk.bytes_after != 0
            || (actual_type != NONE && chunk.type_ != actual_type)
        {
            return Err(xerr("the INCR clipboard owner sent an invalid text chunk"));
        }
        actual_type = chunk.type_;
        if chunk.value.is_empty() {
            return Ok((actual_type, bytes));
        }
        bytes.extend(chunk.value);
    }
}

fn x11_read(html: bool) -> BackendResult<Option<String>> {
    let until = Instant::now() + DEADLINE;
    let (conn, win, atoms) = x11_window()?;
    if conn
        .get_selection_owner(atoms.CLIPBOARD)
        .map_err(xerr)?
        .reply()
        .map_err(xerr)?
        .owner
        == NONE
    {
        return Ok(None);
    }
    let targets = x11_convert(&conn, win, &atoms, atoms.TARGETS, until)?;
    let legacy = u32::from(AtomEnum::STRING);
    let choices = [
        atoms.UTF8_STRING,
        atoms.UTF8_PLAIN,
        atoms.PLAIN,
        atoms.TEXT,
        legacy,
    ];
    let offered: Option<Vec<_>> = targets
        .as_ref()
        .and_then(GetPropertyReply::value32)
        .map(Iterator::collect);
    let choices = if html {
        std::slice::from_ref(&atoms.HTML)
    } else {
        &choices[..]
    };
    for &target in choices {
        if offered
            .as_ref()
            .is_some_and(|offered| !offered.contains(&target))
        {
            continue;
        }
        let Some(first) = x11_convert(&conn, win, &atoms, target, until)? else {
            continue;
        };
        let (actual_type, bytes) = if first.type_ == atoms.INCR {
            if first.format != 32 || first.value_len != 1 {
                return Err(xerr("the clipboard owner sent an invalid INCR header"));
            }
            x11_incremental(&conn, win, &atoms, until)?
        } else if first.format == 8 && first.bytes_after == 0 && first.type_ != NONE {
            (first.type_, first.value)
        } else {
            return Err(xerr("the clipboard owner sent an invalid text property"));
        };
        if html && actual_type != atoms.HTML {
            return Err(xerr(
                "the clipboard owner did not return the requested HTML format",
            ));
        }
        return if actual_type == legacy {
            Ok(Some(bytes.into_iter().map(char::from).collect()))
        } else {
            decode_text(bytes, false)
        };
    }
    Ok(None)
}

struct Transfer {
    target: Atom,
    offset: usize,
    until: Instant,
}

fn selection_owner(conn: &RustConnection, atoms: &Atoms) -> BackendResult<Window> {
    Ok(conn.get_selection_owner(atoms.CLIPBOARD).map_err(xerr)?.reply().map_err(xerr)?.owner)
}

fn x11_claim(
    text: Option<&str>,
    html: Option<&str>,
    expected: Option<Window>,
    read: Option<Arc<AtomicU8>>,
) -> BackendResult<Option<Window>> {
    let (conn, win, atoms) = x11_window()?;
    let claimed_window = if text.is_some() || html.is_some() { win } else { NONE };
    u32::try_from(text.map_or(0, str::len).max(html.map_or(0, str::len)))
        .map_err(|_| xerr("a format exceeds the X11 clipboard size limit"))?;
    // Prepare the serving thread before claiming; failure to start changes no selection.
    let (ready, reply) = std::sync::mpsc::sync_channel(1);
    let text = text.map(str::to_owned);
    let html = html.map(str::to_owned);
    thread::Builder::new()
        .name("x11-clipboard".into())
        .spawn(move || {
            let claimed = (|| {
                if expected.is_some() {
                    conn.grab_server().map_err(xerr)?.check().map_err(xerr)?;
                }
                let result = (|| {
                    if let Some(expected) = expected {
                        if selection_owner(&conn, &atoms)? != expected {
                            return Ok(None);
                        }
                    }
                    conn.set_selection_owner(claimed_window, atoms.CLIPBOARD, CURRENT_TIME)
                        .map_err(xerr)?.check().map_err(xerr)?;
                    if selection_owner(&conn, &atoms)? != claimed_window {
                        return Err(xerr("another application took clipboard ownership"));
                    }
                    Ok(Some(claimed_window))
                })();
                if expected.is_some() {
                    conn.ungrab_server().map_err(xerr)?.check().map_err(xerr)?;
                }
                result
            })();
            let serving = matches!(&claimed, Ok(Some(owner)) if *owner == win);
            if ready.send(claimed).is_ok() && serving {
                serve_x11(
                    &conn,
                    win,
                    &atoms,
                    text.as_deref().map(str::as_bytes),
                    html.as_deref().map(str::as_bytes),
                    read.as_deref(),
                );
            }
        })
        .map_err(xerr)?;
    reply.recv().map_err(xerr)?
}

fn serve_x11(
    conn: &RustConnection, win: Window, atoms: &Atoms,
    text: Option<&[u8]>, html: Option<&[u8]>, read: Option<&AtomicU8>,
) {
    // Keep individual requests comfortably below the negotiated server limit.
    let chunk_size = conn
        .maximum_request_bytes()
        .saturating_sub(64)
        .clamp(1, 64 * 1024);
    let mut transfers = HashMap::<(Window, Atom), Transfer>::new();
    let legacy = u32::from(AtomEnum::STRING);
    let mut targets = vec![atoms.TARGETS];
    if let Some(text) = text {
        targets.extend([atoms.UTF8_STRING, atoms.UTF8_PLAIN, atoms.PLAIN, atoms.TEXT]);
        if text.is_ascii() {
            targets.push(legacy);
        }
    }
    if html.is_some() {
        targets.push(atoms.HTML);
    }
    let bytes_for = |target| {
        if target == atoms.HTML {
            html.unwrap_or_default()
        } else {
            text.unwrap_or_default()
        }
    };
    while let Ok(event) = conn.wait_for_event() {
        let now = Instant::now();
        transfers.retain(|_, transfer| transfer.until > now);
        match event {
            Event::SelectionClear(event)
                if event.owner == win && event.selection == atoms.CLIPBOARD =>
            {
                break
            }
            Event::SelectionRequest(event)
                if event.owner == win && event.selection == atoms.CLIPBOARD =>
            {
                let prop = if event.property == NONE {
                    event.target
                } else {
                    event.property
                };
                let target = if event.target == atoms.TEXT {
                    atoms.UTF8_STRING
                } else {
                    event.target
                };
                let data = bytes_for(target);
                let result = if target == atoms.TARGETS {
                    conn.change_property32(
                        PropMode::REPLACE,
                        event.requestor,
                        prop,
                        AtomEnum::ATOM,
                        &targets,
                    )
                    .map(|cookie| cookie.ignore_error())
                } else if !targets.contains(&target) {
                    let _ = reject_x11(conn, event, NONE);
                    continue;
                } else if data.len() <= chunk_size {
                    conn.change_property8(PropMode::REPLACE, event.requestor, prop, target, data)
                        .map(|cookie| cookie.ignore_error())
                } else {
                    let watching = conn
                        .change_window_attributes(
                            event.requestor,
                            &ChangeWindowAttributesAux::new()
                                .event_mask(EventMask::PROPERTY_CHANGE),
                        )
                        .ok()
                        .is_some_and(|cookie| cookie.check().is_ok());
                    if !watching {
                        let _ = reject_x11(conn, event, NONE);
                        continue;
                    }
                    transfers.insert(
                        (event.requestor, prop),
                        Transfer {
                            target,
                            offset: 0,
                            until: now + DEADLINE,
                        },
                    );
                    conn.change_property32(
                        PropMode::REPLACE,
                        event.requestor,
                        prop,
                        atoms.INCR,
                        &[data.len() as u32],
                    )
                    .map(|cookie| cookie.ignore_error())
                };
                if result.is_err() || reject_x11(conn, event, prop).is_err() {
                    break;
                }
                if target != atoms.TARGETS {
                    if let Some(read) = read {
                        let _ = read.compare_exchange(1, 2, Ordering::AcqRel, Ordering::Relaxed);
                    }
                }
            }
            Event::PropertyNotify(event) if event.state == Property::DELETE => {
                let key = (event.window, event.atom);
                if let Some(transfer) = transfers.get_mut(&key) {
                    let data = bytes_for(transfer.target);
                    let end = (transfer.offset + chunk_size).min(data.len());
                    let bytes = &data[transfer.offset..end];
                    if conn
                        .change_property8(
                            PropMode::REPLACE,
                            event.window,
                            event.atom,
                            transfer.target,
                            bytes,
                        )
                        .map(|cookie| cookie.ignore_error())
                        .is_err()
                        || conn.flush().is_err()
                    {
                        break;
                    }
                    if bytes.is_empty() {
                        transfers.remove(&key);
                    } else {
                        transfer.offset = end;
                    }
                }
            }
            _ => {}
        }
    }
}

fn reject_x11(
    conn: &RustConnection,
    request: SelectionRequestEvent,
    property: Atom,
) -> Result<(), x11rb::errors::ConnectionError> {
    conn.send_event(
        false,
        request.requestor,
        EventMask::NO_EVENT,
        SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property,
        },
    )?
    .ignore_error();
    conn.flush()
}
