//! Temporary X keycodes are global. A server round trip does not prove that
//! a client has translated queued keycodes using the corresponding keymap.

use std::collections::BTreeSet;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, Window, WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::protocol::{ErrorKind, Event};

use super::{guard, windows::Xserver, x};
use crate::backend::takeover::TakeoverError;
use crate::backend::x11_logic::{char_keysym, KeyMap, KeyStroke, KEYSYM_RETURN, KEYSYM_TAB};

mod leases;
use leases::{matches_row, Claim, Leases};

pub const SUBCOMMAND: &str = "x11-keymap-guard";
const ACK_WAIT: Duration = Duration::from_millis(1500);
const RETENTION: Duration = Duration::from_secs(10);

pub(super) fn symbol(c: char) -> u32 {
    match c {
        '\r' | '\n' => KEYSYM_RETURN,
        '\t' => KEYSYM_TAB,
        _ => char_keysym(c),
    }
}

fn checked_map(server: &Xserver) -> Result<KeyMap, String> {
    with_grab(server, || {
        let mut map = server.keymap()?;
        Leases::read(server)?.mask(&mut map);
        Ok(map)
    })
}

/// Stop before a character would require reusing a keycode in this batch.
fn span<'a>(
    text: &'a str,
    layout: Option<&KeyMap>,
    mut slots: usize,
    shared: impl Fn(u32) -> bool,
    needed: &mut Vec<u32>,
) -> &'a str {
    needed.clear();
    for (i, ch) in text.char_indices() {
        let sym = symbol(ch);
        if layout.is_some_and(|map| map.lookup(sym).is_some()) || needed.contains(&sym) {
            continue;
        }
        if !shared(sym) {
            if slots == 0 {
                return &text[..i];
            }
            slots -= 1;
        }
        needed.push(sym);
    }
    text
}

pub(super) enum Stroke {
    PrepareMap,
    Key(KeyStroke, Option<(Window, u32)>),
}

type StrokeResult = Result<(), TakeoverError>;

pub(super) struct Prepared {
    map: KeyMap,
    use_layout: bool,
    retained: Option<Retained>,
}

struct Retained {
    target: Window,
    symbols: Vec<u32>,
}

impl Prepared {
    pub fn new(server: &Xserver, text: &str, use_layout: bool) -> Result<Self, TakeoverError> {
        let map = checked_map(server).map_err(TakeoverError::failed)?;
        let needs_mapping = |sym| !use_layout || map.lookup(sym).is_none();
        let mut retained = None;
        if text.chars().map(symbol).any(needs_mapping) {
            let target = keyboard_target(server)?;
            if !Protocols::read(server, target)
                .map_err(TakeoverError::failed)?
                .supports_ping
            {
                let symbols: BTreeSet<_> = text
                    .chars()
                    .map(symbol)
                    .filter(|&sym| needs_mapping(sym))
                    .collect();
                if symbols.len() > usize::from(u8::MAX) {
                    return Err(TakeoverError::failed(format!(
                        "the X11 target without _NET_WM_PING needs {} temporary keycodes, more than an X11 keyboard can have; nothing was sent",
                        symbols.len()
                    )));
                }
                retained = Some(Retained {
                    target,
                    symbols: symbols.into_iter().collect(),
                });
            }
        }
        Ok(Self { map, use_layout, retained })
    }

    pub fn run(
        &self,
        server: &Xserver,
        feed: &guard::Feed,
        send: impl FnOnce(&Batch<'_>) -> StrokeResult,
    ) -> StrokeResult {
        match &self.retained {
            Some(plan) => with_mapping(server, feed, plan.target, &plan.symbols, true, |codes| {
                send(&Batch {
                    plan: self,
                    borrowed: Some((plan, codes)),
                })
            }),
            None => send(&Batch {
                plan: self,
                borrowed: None,
            }),
        }
    }
}

pub(super) struct Batch<'a> {
    plan: &'a Prepared,
    borrowed: Option<(&'a Retained, &'a [u8])>,
}

impl Batch<'_> {
    pub fn type_piece(
        &self,
        server: &Xserver,
        feed: &guard::Feed,
        text: &str,
        mut send: impl FnMut(Stroke, &KeyMap) -> StrokeResult,
    ) -> StrokeResult {
        let layout = self.plan.use_layout.then_some(&self.plan.map);
        if let Some((plan, codes)) = self.borrowed {
            if keyboard_target(server)? != plan.target {
                return Err(TakeoverError::failed(
                    "the X11 text recipient changed during a prepared step",
                ));
            }
            return send_batch(
                text,
                &self.plan.map,
                layout,
                plan.target,
                &plan.symbols,
                codes,
                &mut send,
            );
        }
        send_fenced(server, feed, text, &self.plan.map, layout, send)
    }
}

fn keyboard_target(server: &Xserver) -> Result<Window, TakeoverError> {
    server
        .keyboard_window()
        .map_err(TakeoverError::failed)?
        .ok_or_else(|| TakeoverError::failed("no X11 window owns the keyboard focus"))
}

fn send_fenced(
    server: &Xserver,
    feed: &guard::Feed,
    mut text: &str,
    map: &KeyMap,
    layout: Option<&KeyMap>,
    mut send: impl FnMut(Stroke, &KeyMap) -> StrokeResult,
) -> StrokeResult {
    let mut needed = Vec::new();
    let mut budget = None;
    while let Some(ch) = text.chars().next() {
        if let Some(key) = layout.and_then(|map| map.lookup(symbol(ch))) {
            send(Stroke::Key(key, None), map)?;
            text = &text[ch.len_utf8()..];
            continue;
        }
        if budget.is_none() {
            budget = Some(
                with_grab(server, || {
                    let map = server.keymap()?;
                    let leases = Leases::read(server)?;
                    let modifiers = modifier_keys(server)?;
                    let pressed = pressed_keys(server)?;
                    let available = map
                        .unused_keycodes()
                        .filter(|&code| {
                            usable(&modifiers, &pressed, code) && !leases.owns_code(code)
                        })
                        .count();
                    Ok((available, map, leases, modifiers, pressed))
                })
                .map_err(TakeoverError::failed)?,
            );
        }
        let (available, fresh, leases, modifiers, pressed) =
            budget.as_ref().expect("mapping budget");
        let batch = span(
            text,
            layout,
            *available,
            |sym| {
                leases
                    .shared_code(fresh, sym)
                    .is_some_and(|code| usable(modifiers, pressed, code))
            },
            &mut needed,
        );
        if batch.is_empty() {
            return Err(TakeoverError::failed(
                "no free key code to type this character",
            ));
        }
        send(Stroke::PrepareMap, map)?;
        let target = keyboard_target(server)?;
        with_mapping(server, feed, target, &needed, false, |codes| {
            send_batch(batch, map, layout, target, &needed, codes, &mut send)
        })?;
        text = &text[batch.len()..];
    }
    Ok(())
}

fn send_batch(
    text: &str,
    map: &KeyMap,
    layout: Option<&KeyMap>,
    target: Window,
    symbols: &[u32],
    codes: &[u8],
    send: &mut impl FnMut(Stroke, &KeyMap) -> StrokeResult,
) -> StrokeResult {
    for ch in text.chars() {
        let sym = symbol(ch);
        if let Some(key) = layout.and_then(|map| map.lookup(sym)) {
            send(Stroke::Key(key, None), map)?;
        } else {
            let index = symbols
                .iter()
                .position(|value| *value == sym)
                .ok_or_else(|| {
                    TakeoverError::failed("the text was not part of the prepared X11 batch")
                })?;
            let key = KeyStroke {
                keycode: codes[index],
                shift: false,
            };
            send(Stroke::Key(key, Some((target, sym))), map)?;
        }
    }
    Ok(())
}

fn capacity_error(available: usize, needed: usize, retained: bool) -> TakeoverError {
    let route = if retained {
        " without _NET_WM_PING"
    } else {
        ""
    };
    TakeoverError::failed(format!(
        "the X11 target{route} needs {needed} temporary keycodes, but only {available} are available; nothing was sent"
    ))
}

pub(super) fn tap_mapped(
    server: &Xserver,
    feed: &guard::Feed,
    keycode: u8,
    target: Window,
    expected: u32,
) -> Result<(), TakeoverError> {
    guard::fake_checked(
        server,
        feed,
        xproto::KEY_PRESS_EVENT,
        keycode,
        (0, 0),
        |sender| {
            if sender.keyboard_window().map_err(TakeoverError::failed)? != Some(target) {
                return Err(TakeoverError::failed(
                    "the X11 text recipient changed before a mapped key was sent",
                ));
            }
            let reply = x(
                sender.conn.get_keyboard_mapping(keycode, 1),
                "checking an X11 text key",
            )
            .and_then(|reply| x(reply.reply(), "checking an X11 text key"))
            .map_err(TakeoverError::failed)?;
            if !reply.keysyms.contains(&expected)
                || reply.keysyms.iter().any(|&sym| sym != 0 && sym != expected)
            {
                return Err(TakeoverError::failed(
                    "the temporary X11 key was changed; no key was sent",
                ));
            }
            Ok(())
        },
    )?;
    guard::fake(server, feed, xproto::KEY_RELEASE_EVENT, keycode, (0, 0))
        .map_err(TakeoverError::failed)
}

#[derive(Serialize, Deserialize)]
struct Request {
    target: Window,
    marker: Window,
    symbols: Vec<u32>,
    retain: bool,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Ready(Vec<u8>),
    Finished,
    Deferred,
    Refused(String),
}

struct Marker<'a> {
    server: &'a Xserver,
    feed: &'a guard::Feed,
    id: Window,
}

impl Drop for Marker<'_> {
    fn drop(&mut self) {
        let _ = guard::with_sender(self.server, self.feed, |server| {
            checked(
                server.conn.destroy_window(self.id),
                "ending the X11 text batch",
            )
        });
    }
}

/// The marker belongs to the real event sender. On a crash the X server
/// destroys it only after processing that connection's queued requests.
pub(super) fn with_mapping(
    server: &Xserver,
    feed: &guard::Feed,
    target: Window,
    symbols: &[u32],
    retain: bool,
    send: impl FnOnce(&[u8]) -> Result<(), TakeoverError>,
) -> Result<(), TakeoverError> {
    let marker = Marker {
        server,
        feed,
        id: guard::with_sender(server, feed, create_marker).map_err(TakeoverError::failed)?,
    };
    let exe = std::env::current_exe().map_err(|e| TakeoverError::failed(e.to_string()))?;
    let mut child = Command::new(exe)
        .arg(SUBCOMMAND)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| TakeoverError::failed(e.to_string()))?;
    let mut output = BufReader::new(child.stdout.take().expect("piped stdout"));
    let configured = (|| -> Result<Reply, TakeoverError> {
        let mut input = child.stdin.take().expect("piped stdin");
        serde_json::to_writer(
            &mut input,
            &Request {
                target,
                marker: marker.id,
                symbols: symbols.to_vec(),
                retain,
            },
        )
        .map_err(|e| TakeoverError::failed(e.to_string()))?;
        input
            .write_all(b"\n")
            .map_err(|e| TakeoverError::failed(e.to_string()))?;
        drop(input);
        read_reply(&mut output).map_err(TakeoverError::failed)
    })();
    let (result, finish) = match configured {
        Ok(Reply::Ready(codes)) if codes.len() == symbols.len() => (send(&codes), true),
        Ok(Reply::Refused(reason)) => (Err(TakeoverError::failed(reason)), false),
        Ok(_) => (
            Err(TakeoverError::failed(
                "the X11 keymap guard returned an invalid batch",
            )),
            false,
        ),
        Err(error) => (Err(error), false),
    };
    drop(marker);
    if !finish {
        reap(child);
        return result;
    }
    let cleared = match read_reply(&mut output) {
        Ok(Reply::Finished) => {
            let _ = child.wait();
            Ok(())
        }
        Ok(Reply::Deferred) if retain => {
            reap(child);
            Ok(())
        }
        reply => {
            reap(child);
            let reason = match reply {
                Ok(Reply::Refused(reason)) | Err(reason) => reason,
                _ => "the X11 keymap guard did not finish the batch".into(),
            };
            Err(TakeoverError::failed(reason))
        }
    };
    result.and(cleared)
}

fn reap(mut child: Child) {
    // A hung client is allowed to resume later; a waiter must not force a reset.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

fn read_reply(output: &mut impl BufRead) -> Result<Reply, String> {
    let mut line = String::new();
    x(
        output.read_line(&mut line),
        "reading the X11 keymap guard reply",
    )?;
    x(
        serde_json::from_str(&line),
        "decoding the X11 keymap guard reply",
    )
}

fn reply(value: Reply) -> Result<(), String> {
    let mut output = io::stdout().lock();
    x(
        serde_json::to_writer(&mut output, &value),
        "writing the X11 keymap reply",
    )?;
    x(
        output.write_all(b"\n").and_then(|()| output.flush()),
        "writing the X11 keymap reply",
    )
}

pub fn run_child() -> ExitCode {
    let mut input = String::new();
    let result = x(
        io::stdin().read_line(&mut input),
        "reading the X11 mapping request",
    )
    .and_then(|_| {
        x(
            serde_json::from_str::<Request>(&input),
            "decoding the X11 mapping request",
        )
    })
    .and_then(hold_mapping);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = reply(Reply::Refused(error));
            ExitCode::FAILURE
        }
    }
}

fn hold_mapping(request: Request) -> Result<(), String> {
    let server = Xserver::connect()?;
    // The subprocess cannot claim an unrelated window as its sender marker.
    // SAFETY: getppid has no memory preconditions.
    let parent = unsafe { libc::getppid() } as u32;
    if request.symbols.is_empty()
        || request.symbols.len() > usize::from(u8::MAX)
        || request.symbols.contains(&0)
        || server.client_pid(request.marker) != Some(parent)
    {
        return Err("invalid X11 keyboard mapping request".into());
    }
    let mut client = Client::new(&server, request.target, Some(request.marker))?;
    if !request.retain && !client.protocols.supports_ping {
        return Err(
            "the new X11 recipient does not support _NET_WM_PING; nothing was sent to it".into(),
        );
    }
    let mut mapping = Mapping::install(&server, &request.symbols, request.retain)?;
    if !request.retain {
        match client.ping(Some(ACK_WAIT)) {
            Ok(true) => (),
            Ok(false) => {
                mapping.restore()?;
                return Err(
                    "the X11 target did not confirm the keyboard mapping; nothing was sent".into(),
                );
            }
            Err(error) => {
                mapping.restore()?;
                return Err(error);
            }
        }
    }
    // Once Ready might have reached the sender, do not clear blindly on any
    // error. Even a broken reply pipe may be the result of the sender dying.
    let _ = reply(Reply::Ready(mapping.codes.clone()));
    client.wait_marker()?;
    let released = mapping.release_held();
    if request.retain {
        let released = released.and_then(|()| mapping.mark_released());
        let _ = match &released {
            Ok(()) => reply(Reply::Deferred),
            Err(error) => reply(Reply::Refused(error.clone())),
        };
        let waited = client.wait_client(Some(RETENTION), false);
        let restored = mapping.restore();
        return waited.and(restored).and(released);
    }
    if !client.ping(Some(ACK_WAIT))? {
        let _ = reply(Reply::Refused("the X11 target has not drained the text batch; its temporary keymap will be restored when it responds or closes".into()));
        client.wait_client(None, true)?;
        return mapping.restore();
    }
    mapping.restore()?;
    released?;
    reply(Reply::Finished)
}

struct Mapping<'a> {
    server: &'a Xserver,
    owner: Window,
    codes: Vec<u8>,
    symbols: &'a [u32],
    width: u8,
}

impl<'a> Mapping<'a> {
    fn install(server: &'a Xserver, symbols: &'a [u32], retain: bool) -> Result<Self, String> {
        let owner = create_marker(server)?;
        with_grab(server, || {
            let map = server.keymap()?;
            let modifiers = modifier_keys(server)?;
            let mut leases = Leases::read(server)?;
            let pressed = pressed_keys(server)?;
            let usable = |code| usable(&modifiers, &pressed, code);
            let mut spare = map
                .unused_keycodes()
                .rev()
                .filter(|&code| usable(code) && !leases.owns_code(code));
            let mut changed = Vec::new();
            let mut new_symbols = Vec::new();
            let mut codes = Vec::new();
            let mut available = 0;
            for &symbol in symbols {
                match leases
                    .shared_code(&map, symbol)
                    .filter(|&code| usable(code))
                {
                    Some(code) => codes.push(code),
                    None => {
                        if let Some(code) = spare.next() {
                            changed.push(code);
                            new_symbols.push(symbol);
                            codes.push(code);
                        } else {
                            continue;
                        }
                    }
                }
                available += 1;
            }
            if available < symbols.len() {
                return Err(capacity_error(available, symbols.len(), retain).message);
            }
            let mut m = Self {
                server,
                owner,
                codes,
                symbols,
                width: u8::try_from(map.keysyms_per_keycode)
                    .map_err(|_| "invalid X11 keyboard map width")?,
            };
            leases
                .claims
                .extend(m.codes.iter().zip(symbols).map(|(&code, &symbol)| Claim {
                    owner,
                    code,
                    symbol,
                    released: false,
                }));
            leases.write(server)?;
            if let Err(error) = m.change(&changed, &new_symbols) {
                m.restore_grabbed()?;
                return Err(error);
            }
            Ok(m)
        })
    }

    fn mark_released(&self) -> Result<(), String> {
        with_grab(self.server, || {
            let mut leases = Leases::read(self.server)?;
            for claim in leases.claims.iter_mut().filter(|c| c.owner == self.owner) {
                claim.released = true;
            }
            leases.write(self.server)
        })
    }

    fn change(&self, codes: &[u8], symbols: &[u32]) -> Result<(), String> {
        if codes.is_empty() {
            return Ok(());
        }
        let mut cells = [0; 255];
        let cells = &mut cells[..usize::from(self.width)];
        let mut checks = Vec::with_capacity(codes.len());
        for (&code, &symbol) in codes.iter().zip(symbols) {
            cells.fill(symbol);
            checks.push(x(
                self.server
                    .conn
                    .change_keyboard_mapping(1, code, self.width, cells),
                "changing the X11 keymap",
            )?);
        }
        x(
            x(
                self.server.conn.get_input_focus(),
                "synchronizing the X11 keymap",
            )?
            .reply(),
            "synchronizing the X11 keymap",
        )?;
        for cookie in checks {
            x(cookie.check(), "changing the X11 keymap")?;
        }
        Ok(())
    }

    fn restore_grabbed(&mut self) -> Result<(), String> {
        let map = self.server.keymap()?;
        let width = map.keysyms_per_keycode;
        let mut changed = false;
        self.width = u8::try_from(width).map_err(|_| "invalid X11 keyboard map width")?;
        let mut leases = Leases::read(self.server)?;
        leases.claims.retain(|c| c.owner != self.owner);
        let mut candidates = Vec::new();
        for (&code, &symbol) in self.codes.iter().zip(self.symbols) {
            if leases.owns_code(code) {
                continue;
            }
            if matches_row(&map, code, symbol) {
                candidates.push(code);
            } else if leases::row_range(&map, code)
                .is_some_and(|row| map.keysyms[row].iter().any(|&s| s != 0))
            {
                changed = true;
            }
        }
        let restored = self.change(&candidates, &vec![0; candidates.len()]);
        leases.write(self.server)?;
        restored?;
        if changed {
            return Err(
                "another X11 client changed a temporary key mapping; it was not overwritten".into(),
            );
        }
        Ok(())
    }

    fn restore(&mut self) -> Result<(), String> {
        with_grab(self.server, || self.restore_grabbed())
    }

    fn release_held(&self) -> Result<(), String> {
        let pressed = pressed_keys(self.server)?;
        if !self.codes.iter().any(|&code| key_pressed(&pressed, code)) {
            return Ok(());
        }
        with_grab(self.server, || {
            let pressed = pressed_keys(self.server)?;
            let map = self.server.keymap()?;
            for (&code, &symbol) in self.codes.iter().zip(self.symbols) {
                if key_pressed(&pressed, code) && matches_row(&map, code, symbol) {
                    checked(
                        self.server.conn.xtest_fake_input(
                            xproto::KEY_RELEASE_EVENT,
                            code,
                            0,
                            self.server.root,
                            0,
                            0,
                            0,
                        ),
                        "releasing a borrowed X11 key",
                    )?;
                }
            }
            Ok(())
        })
    }
}

struct Client<'a> {
    server: &'a Xserver,
    target: Window,
    marker: Option<Window>,
    protocols: Protocols,
    nonce: u32,
    marker_gone: bool,
    target_gone: bool,
}

/// Await the target application's X event queue, not merely the X server's
/// acknowledgment of its input requests. Start only if more keys will be sent.
#[derive(Default)]
pub(super) struct InputFence {
    target: Option<Window>,
    receiver: Option<Xserver>,
}

pub(super) const PING_NOT_ADVERTISED: &str =
    "the previous X11 input recipient does not support _NET_WM_PING; remaining input was not sent";

pub(super) enum FenceOutcome {
    Idle,
    Acknowledged,
    NotAdvertised,
}

impl InputFence {
    pub(super) fn note(&mut self, window: Window) {
        self.target = Some(window);
    }

    pub(super) fn skip_unadvertised(&mut self) {
        self.target = None;
    }

    pub(super) fn wait(
        &mut self, sender: &Xserver, feed: Option<&guard::Feed>,
    ) -> Result<FenceOutcome, String> {
        let Some(target) = self.target else { return Ok(FenceOutcome::Idle); };
        let outcome = self.acknowledge(target, sender, feed);
        // A dialog closed by its own Return or Escape has consumed that key.
        // The caller checks the new recipient and its password state again.
        if outcome.is_err() && window_gone(sender, target) {
            self.target = None;
            return Ok(FenceOutcome::Acknowledged);
        }
        outcome
    }

    fn acknowledge(
        &mut self, target: Window, sender: &Xserver, feed: Option<&guard::Feed>,
    ) -> Result<FenceOutcome, String> {
        if self.receiver.is_none() {
            self.receiver = Some(Xserver::connect()?);
        }
        let mut client = Client::new(self.receiver.as_ref().expect("X11 ping receiver"), target, None)?;
        if !client.protocols.supports_ping {
            return if client.protocols.unadvertised_ping_verified {
                Ok(FenceOutcome::NotAdvertised)
            } else {
                Err(PING_NOT_ADVERTISED.into())
            };
        }
        // The watcher consumes all events on the XTEST connection. Subscribe
        // for the reply on a separate connection, but send on the XTEST one.
        let mut submit = |sender: &Xserver| client.request_ping(sender);
        let sent = match feed {
            Some(feed) => guard::with_sender(sender, feed, submit),
            None => submit(sender),
        };
        sent.map_err(|err| format!("cannot confirm the preceding X11 keyboard input: {err}; remaining input was not sent"))?;
        if !client.wait_client(Some(ACK_WAIT), true)? {
            return Err("the X11 app did not acknowledge preceding keyboard input; remaining input was not sent".into());
        }
        self.target = None;
        Ok(FenceOutcome::Acknowledged)
    }
}

fn window_gone(server: &Xserver, window: Window) -> bool {
    server.conn.get_window_attributes(window).is_ok_and(|request| {
        matches!(request.reply(), Err(ReplyError::X11Error(e)) if e.error_kind == ErrorKind::Window)
    })
}

struct Protocols {
    atom: Atom,
    ping: Atom,
    supports_ping: bool,
    unadvertised_ping_verified: bool,
}

pub(super) fn supports_ping(server: &Xserver, window: Window) -> Result<bool, String> {
    Protocols::read(server, window).map(|protocols| protocols.supports_ping)
}

impl Protocols {
    fn read(server: &Xserver, target: Window) -> Result<Self, String> {
        let protocols = atom(server, b"WM_PROTOCOLS")?;
        let ping = atom(server, b"_NET_WM_PING")?;
        let methods = x(
            x(
                server
                    .conn
                    .get_property(false, target, protocols, AtomEnum::ATOM, 0, 64),
                "reading X11 client protocols",
            )?
            .reply(),
            "reading X11 client protocols",
        )?;
        let supports_ping = methods
            .value32()
            .is_some_and(|mut methods| methods.any(|method| method == ping));
        // An incomplete or malformed property does not prove that PING was
        // unadvertised and must not enable unsynchronized takeover.
        let unadvertised_ping_verified = methods.type_ == u32::from(AtomEnum::NONE)
            || (methods.type_ == u32::from(AtomEnum::ATOM)
                && methods.format == 32 && methods.bytes_after == 0);
        Ok(Self {
            atom: protocols,
            ping,
            supports_ping,
            unadvertised_ping_verified,
        })
    }
}

impl<'a> Client<'a> {
    fn new(server: &'a Xserver, target: Window, marker: Option<Window>) -> Result<Self, String> {
        let protocols = Protocols::read(server, target)?;
        checked(
            server.conn.change_window_attributes(
                server.root,
                &xproto::ChangeWindowAttributesAux::new()
                    .event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
            ),
            "watching X11 text acknowledgements",
        )?;
        for window in std::iter::once(target).chain(marker) {
            checked(
                server.conn.change_window_attributes(
                    window,
                    &xproto::ChangeWindowAttributesAux::new()
                        .event_mask(EventMask::STRUCTURE_NOTIFY),
                ),
                "watching the X11 text connection",
            )?;
        }
        // Connection-owned XIDs distinguish overlapping pings from a window manager.
        let nonce = x(
            server.conn.generate_id(),
            "reserving an X11 acknowledgement token",
        )?;
        Ok(Self {
            server,
            target,
            marker,
            protocols,
            nonce,
            marker_gone: false,
            target_gone: false,
        })
    }

    fn wait_marker(&mut self) -> Result<(), String> {
        while !self.marker_gone {
            let event = x(
                self.server.conn.wait_for_event(),
                "waiting for the X11 text sender",
            )?;
            self.watch_marker(&event);
        }
        Ok(())
    }

    fn watch_marker(&mut self, event: &Event) {
        if let Event::DestroyNotify(ev) = event {
            self.marker_gone |= Some(ev.window) == self.marker;
            self.target_gone |= ev.window == self.target;
        }
    }

    fn request_ping(&mut self, sender: &Xserver) -> Result<(), ReplyError> {
        self.nonce = self.nonce.wrapping_add(1).max(1);
        let message = ClientMessageEvent::new(
            32,
            self.target,
            self.protocols.atom,
            [self.protocols.ping, self.nonce, self.target, 0, 0],
        );
        sender.conn.send_event(false, self.target, EventMask::NO_EVENT, message)?.check()
    }

    fn ping(&mut self, timeout: Option<Duration>) -> Result<bool, String> {
        match self.request_ping(self.server) {
            Ok(()) => self.wait_client(timeout, true),
            Err(ReplyError::X11Error(e))
                if e.error_kind == ErrorKind::Window && self.marker_gone =>
            {
                Ok(true)
            }
            Err(error) => Err(format!("cannot check the X11 text client: {error}")),
        }
    }

    fn wait_client(
        &mut self,
        timeout: Option<Duration>,
        expect_pong: bool,
    ) -> Result<bool, String> {
        let conn = &self.server.conn;
        let deadline = timeout.map(|time| Instant::now() + time);
        loop {
            if self.target_gone {
                return if self.marker_gone {
                    Ok(true)
                } else {
                    Err("the X11 text target closed before typing".into())
                };
            }
            let remaining = match deadline {
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(false);
                    }
                    left.as_millis().max(1) as i32
                }
                None => -1,
            };
            if let Some(event) = x(conn.poll_for_event(), "waiting for the X11 text client")? {
                self.watch_marker(&event);
                if expect_pong
                    && matches!(event, Event::ClientMessage(ev)
                    if ev.type_ == self.protocols.atom
                        && ev.format == 32
                        && ev.data.as_data32()[..3] == [self.protocols.ping, self.nonce, self.target])
                {
                    return Ok(true);
                }
                continue;
            }
            let mut fd = libc::pollfd {
                fd: conn.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: fd points to a live pollfd for the full call.
            if unsafe { libc::poll(&mut fd, 1, remaining) } < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error.to_string());
                }
            }
        }
    }
}

fn atom(server: &Xserver, name: &[u8]) -> Result<Atom, String> {
    Ok(x(
        x(
            server.conn.intern_atom(false, name),
            "looking up the X11 text protocol",
        )?
        .reply(),
        "looking up the X11 text protocol",
    )?
    .atom)
}

fn modifier_keys(server: &Xserver) -> Result<Vec<u8>, String> {
    let reply = x(
        server.conn.get_modifier_mapping(),
        "checking X11 modifier keycodes",
    )?;
    Ok(x(reply.reply(), "checking X11 modifier keycodes")?.keycodes)
}

fn pressed_keys(server: &Xserver) -> Result<[u8; 32], String> {
    let context = "checking pressed X11 keys";
    Ok(x(x(server.conn.query_keymap(), context)?.reply(), context)?.keys)
}

fn key_pressed(keys: &[u8; 32], code: u8) -> bool {
    keys[usize::from(code / 8)] & (1 << (code % 8)) != 0
}

fn usable(modifiers: &[u8], pressed: &[u8; 32], code: u8) -> bool {
    !modifiers.contains(&code) && !key_pressed(pressed, code)
}

fn create_marker(server: &Xserver) -> Result<Window, String> {
    let id = x(server.conn.generate_id(), "reserving an X11 keymap marker")?;
    checked(
        server.conn.create_window(
            0,
            id,
            server.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &xproto::CreateWindowAux::new(),
        ),
        "creating the X11 keymap marker",
    )?;
    Ok(id)
}

fn with_grab<T>(server: &Xserver, action: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let _lease_lock = x(leases::lock(), "locking temporary X11 keycodes")?;
    checked(
        server.conn.grab_server(),
        "locking the temporary X11 keymap",
    )?;
    let result = action();
    let release = checked(
        server.conn.ungrab_server(),
        "unlocking the temporary X11 keymap",
    );
    result.and_then(|value| release.map(|()| value))
}

fn checked<C: Connection>(
    cookie: Result<x11rb::cookie::VoidCookie<'_, C>, x11rb::errors::ConnectionError>,
    context: &str,
) -> Result<(), String> {
    x(x(cookie, context)?.check(), context)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_distinct_unmapped_symbol_needs_one_slot_until_the_client_drains() {
        let map = KeyMap {
            min_keycode: 8,
            keysyms_per_keycode: 1,
            keysyms: vec![b'a'.into(), 0, 0],
        };
        let mut symbols = Vec::new();
        let text = "한a한😀a글한";
        let batch = span(text, Some(&map), 2, |_| false, &mut symbols);
        assert_eq!(batch, "한a한😀a");
        assert_eq!(symbols, [symbol('한'), symbol('😀')]);
        assert_eq!(
            span(&text[batch.len()..], Some(&map), 2, |_| false, &mut symbols),
            "글한"
        );
        assert_eq!(symbols, [symbol('글'), symbol('한')]);
        let already_mapped = |sym| sym == symbol('한');
        assert_eq!(
            span("한한글", None, 0, already_mapped, &mut symbols),
            "한한"
        );
        assert_eq!(symbols, [symbol('한')]);
    }
}
