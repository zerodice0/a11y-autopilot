//! Focus-free Wayland clipboard and X11 CLIPBOARD selection ownership.

use std::collections::HashMap;
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::thread;
use std::time::{Duration, Instant};

use wl_clipboard_rs::{copy, paste};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::{xproto::*, Event};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{atom_manager, COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE};

use crate::backend::x11_logic::{session_kind, SessionKind};
use crate::backend::{BackendError, BackendResult, ErrorKind};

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
        SessionKind::Wayland => {
            let options = copy::Options::new();
            let text = copy::Source::Bytes(text.as_bytes().into());
            let result = if let Some(html) = html {
                options.copy_multi(vec![
                    copy::MimeSource {
                        source: text,
                        mime_type: copy::MimeType::Text,
                    },
                    copy::MimeSource {
                        source: copy::Source::Bytes(html.as_bytes().into()),
                        mime_type: copy::MimeType::Specific("text/html".into()),
                    },
                ])
            } else {
                options.copy(text, copy::MimeType::Text)
            };
            result.map_err(|e| match e {
                copy::Error::MissingProtocol { .. } | copy::Error::NoSeats => BackendError::unsupported(format!("Wayland clipboard is unavailable: {e}; the compositor must expose ext-data-control-v1 or wlr-data-control")),
                _ => BackendError::failed(format!("cannot claim the Wayland clipboard: {e}")),
            })
        }
        SessionKind::X11 => x11_write(text, html),
        SessionKind::Headless => Err(BackendError::unsupported(NO_DISPLAY)),
    }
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

fn x11_write(text: &str, html: Option<&str>) -> BackendResult<()> {
    let (conn, win, atoms) = x11_window()?;
    u32::try_from(text.len().max(html.map_or(0, str::len)))
        .map_err(|_| xerr("a format exceeds the X11 clipboard size limit"))?;
    // Prepare the serving thread before claiming; failure to start changes no selection.
    let (ready, reply) = std::sync::mpsc::sync_channel(1);
    let text = text.to_owned();
    let html = html.map(str::to_owned);
    thread::Builder::new()
        .name("x11-clipboard".into())
        .spawn(move || {
            let claimed = (|| {
                conn.set_selection_owner(win, atoms.CLIPBOARD, CURRENT_TIME)
                    .map_err(xerr)?
                    .check()
                    .map_err(xerr)?;
                if conn
                    .get_selection_owner(atoms.CLIPBOARD)
                    .map_err(xerr)?
                    .reply()
                    .map_err(xerr)?
                    .owner
                    != win
                {
                    return Err(xerr("another application took clipboard ownership"));
                }
                Ok(())
            })();
            let serving = claimed.is_ok();
            if ready.send(claimed).is_ok() && serving {
                serve_x11(
                    &conn,
                    win,
                    &atoms,
                    text.as_bytes(),
                    html.as_deref().map(str::as_bytes),
                );
            }
        })
        .map_err(xerr)?;
    reply.recv().map_err(xerr)?
}

fn serve_x11(conn: &RustConnection, win: Window, atoms: &Atoms, text: &[u8], html: Option<&[u8]>) {
    // Keep individual requests comfortably below the negotiated server limit.
    let chunk_size = conn
        .maximum_request_bytes()
        .saturating_sub(64)
        .clamp(1, 64 * 1024);
    let mut transfers = HashMap::<(Window, Atom), Transfer>::new();
    let is_ascii = text.is_ascii();
    let legacy = u32::from(AtomEnum::STRING);
    let mut targets = vec![
        atoms.TARGETS,
        atoms.UTF8_STRING,
        atoms.UTF8_PLAIN,
        atoms.PLAIN,
        atoms.TEXT,
    ];
    if is_ascii {
        targets.push(legacy);
    }
    if html.is_some() {
        targets.push(atoms.HTML);
    }
    let bytes_for = |target| {
        if target == atoms.HTML {
            html.unwrap_or_default()
        } else {
            text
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
