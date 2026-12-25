//! The guard owns both XTEST submission and release, so losing its parent cannot
//! leave a key down or race the sender's requests. The X server owns the seat:
//! removing a master while a suspended client still has XI2 events can kill it.

use std::io::{self, BufRead, IoSlice, Write};
use std::process::ExitCode;

use serde::{Deserialize, Serialize};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::{xinput as xi, xproto as xp, xtest};
use x11rb::protocol::{xinput::ConnectionExt as _, xproto::ConnectionExt as _};
use x11rb::wrapper::ConnectionExt as _;

use super::super::{keymap::{FenceOutcome, InputFence, PING_NOT_ADVERTISED}, windows::Xserver, x};
use crate::safety;

pub const SUBCOMMAND: &str = "x11-background-guard";
const POINTER_ROOT: u32 = 1;
const SEAT: &[u8] = b"a11y-autopilot background";
const POINTER: &[u8] = b"a11y-autopilot background pointer";
const KEYBOARD: &[u8] = b"a11y-autopilot background keyboard";
const TEST_POINTER: &[u8] = b"a11y-autopilot background XTEST pointer";
const TEST_KEYBOARD: &[u8] = b"a11y-autopilot background XTEST keyboard";
const STAMP: &[u8] = b"_A11Y_AUTOPILOT_X11_BACKGROUND_DEVICES_V1";

pub(super) type Point = (i16, i16);
pub(super) type Result<T, E = String> = std::result::Result<T, E>;

#[derive(Deserialize, Serialize)]
pub(super) struct Target {
    pub(super) window: u32,
    pub(super) pid: u32,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
pub(super) enum Hold {
    Key(u8),
    Button(u8),
}

#[derive(Deserialize, Serialize)]
pub(super) enum Command {
    Begin(Vec<Point>),
    Keyboard,
    AwaitKeyboard,
    Move(Point),
    Down(Hold, Point),
    Up(Hold),
    Tap { code: u8, shift: Option<u8>, at: Point, mapped_symbol: Option<u32> },
    End,
}

#[derive(Deserialize, Serialize)]
pub(super) enum Reply {
    Ready,
    Point(Point),
    Refused(String),
    Failed(String),
}

fn rpc<T, E: std::fmt::Display, C: std::fmt::Display>(
    request: std::result::Result<std::result::Result<T, E>, C>,
) -> Result<T> {
    x(request, "X11 background input").and_then(|r| x(r, "X11 background input"))
}

fn atomic<T>(server: &Xserver, action: impl FnOnce() -> Result<T>) -> Result<T> {
    rpc(server.conn.grab_server().map(|r| r.check()))?;
    let result = action();
    let released = rpc(server.conn.ungrab_server().map(|r| r.check()));
    result.and_then(|v| released.map(|()| v))
}

fn atom(server: &Xserver, name: &[u8]) -> Result<u32> {
    rpc(server.conn.intern_atom(false, name).map(|r| r.reply())).map(|r| r.atom)
}

fn wm_check(server: &Xserver) -> Result<()> {
    let check = atom(server, b"_NET_SUPPORTING_WM_CHECK")?;
    let (name, utf8) = (atom(server, b"_NET_WM_NAME")?, atom(server, b"UTF8_STRING")?);
    let property = |window| -> Result<u32> {
        rpc(server.conn.get_property(false, window, check, xp::AtomEnum::WINDOW, 0, 1)
            .map(|r| r.reply()))?.value32().and_then(|mut v| v.next())
            .filter(|&v| v > 1).ok_or_else(|| "the X11 window manager could not be verified".into())
    };
    let wm = property(server.root)?;
    if property(wm)? != wm || server.active_property().is_none() {
        return Err("the X11 window manager does not report an active window".into());
    }
    let name = rpc(server.conn.get_property(false, wm, name, utf8, 0, 64).map(|r| r.reply()))?;
    if name.value.is_empty() {
        return Err("the X11 window manager did not identify itself".into());
    }
    let name = String::from_utf8_lossy(&name.value);
    if name.to_ascii_lowercase().contains("kwin") {
        return Err("KWin X11 cannot safely add a separate input seat".into());
    }
    if !name.eq_ignore_ascii_case("openbox") {
        return Err(format!("the X11 window manager {name} has no verified isolated input seat"));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
struct Devices {
    pointer: u16,
    keyboard: u16,
    test_pointer: u8,
    test_keyboard: u8,
}

fn devices(server: &Xserver) -> Result<Option<Devices>> {
    let list = rpc(server.conn.xinput_xi_query_device(xi::Device::ALL).map(|r| r.reply()))?;
    background_devices(&list.infos)
}

fn background_devices(infos: &[xi::XIDeviceInfo]) -> Result<Option<Devices>> {
    let find = |name: &[u8], kind| -> Result<Option<&xi::XIDeviceInfo>> {
        let mut matches = infos.iter().filter(|d| d.name == name);
        let first = matches.next();
        if matches.next().is_some() || first.is_some_and(|d| !d.enabled || d.type_ != kind) {
            return Err("the X11 background input seat has ambiguous devices".into());
        }
        Ok(first)
    };
    match (find(POINTER, xi::DeviceType::MASTER_POINTER)?,
           find(KEYBOARD, xi::DeviceType::MASTER_KEYBOARD)?,
           find(TEST_POINTER, xi::DeviceType::SLAVE_POINTER)?,
           find(TEST_KEYBOARD, xi::DeviceType::SLAVE_KEYBOARD)?) {
        (None, None, None, None) => Ok(None),
        (Some(p), Some(k), Some(tp), Some(tk)) if
            p.attachment == k.deviceid && k.attachment == p.deviceid
            && tp.attachment == p.deviceid && tk.attachment == k.deviceid
            && tp.deviceid < 128 && tk.deviceid < 128
            && !infos.iter().any(|d| {
                (d.attachment == p.deviceid || d.attachment == k.deviceid)
                    && ![p.deviceid, k.deviceid, tp.deviceid, tk.deviceid].contains(&d.deviceid)
            }) => Ok(Some(Devices {
                pointer: p.deviceid, keyboard: k.deviceid,
                test_pointer: tp.deviceid as u8, test_keyboard: tk.deviceid as u8,
            })),
        _ => Err("the background X11 seat has changed or is attached to another device".into()),
    }
}

impl Devices {
    fn stamp(self) -> [u32; 4] {
        [
            self.pointer.into(),
            self.keyboard.into(),
            self.test_pointer.into(),
            self.test_keyboard.into(),
        ]
    }

    fn matches_stamp(self, server: &Xserver, stamp: u32) -> Result<bool> {
        let claimed = rpc(server.conn.get_property(false, server.root, stamp, xp::AtomEnum::CARDINAL, 0, 4)
            .map(|r| r.reply()))?;
        Ok(claimed.bytes_after == 0 && claimed.value32().is_some_and(|v| v.eq(self.stamp())))
    }
}

pub(in crate::backend::linux::x11) fn owned_pointer(
    server: &Xserver, infos: &[xi::XIDeviceInfo],
) -> Option<u16> {
    let pair = background_devices(infos).ok()??;
    let stamp = atom(server, STAMP).ok()?;
    pair.matches_stamp(server, stamp).ok()?.then_some(pair.pointer)
}

#[derive(PartialEq)]
struct Front {
    active: Option<u32>,
    focus: u32,
    revert_to: xp::InputFocus,
}

impl Front {
    fn read(server: &Xserver) -> Result<Self> {
        let active = server.active_window();
        let focus = rpc(server.conn.get_input_focus().map(|r| r.reply()))?;
        Ok(Self { active, focus: focus.focus, revert_to: focus.revert_to })
    }
}

struct Seat {
    server: Xserver,
    target: Target,
    devices: Devices,
    xtest: u8,
    event_base: u8,
    front: Option<Front>,
    held: Vec<Hold>,
    keyboard: InputFence,
    sent: bool,
    unsafe_focus: bool,
}

impl Seat {
    fn open(target: Target) -> Result<Self> {
        let server = Xserver::connect()?;
        let conn = &server.conn;
        let xi = x(conn.extension_information(xi::X11_EXTENSION_NAME), "checking XInput 2")?
            .ok_or("the X server has no XInput extension")?;
        let xtest = x(conn.extension_information(xtest::X11_EXTENSION_NAME), "checking XTEST")?
            .ok_or("the X server has no XTEST extension")?;
        let version = rpc(conn.xinput_xi_query_version(2, 0).map(|r| r.reply()))?;
        if version.major_version < 2 || xi.first_event == 0 {
            return Err("the X server does not support XInput 2".into());
        }
        server.check_xtest()?;
        let lease = atom(&server, b"_A11Y_AUTOPILOT_X11_BACKGROUND_OWNER")?;
        let stamp = atom(&server, STAMP)?;
        let owner = x(conn.generate_id(), "allocating X11 background seat lease")?;
        let pair = atomic(&server, || {
            wm_check(&server)?;
            if server.client_pid(target.window) != Some(target.pid)
                || safety::forbidden_reason(&server.window_app(target.window)).is_some()
            {
                return Err("the X11 target has no verified local process identity".into());
            }
            if rpc(conn.get_selection_owner(lease).map(|r| r.reply()))?.owner != 0 {
                return Err("another process owns the X11 background input seat".into());
            }
            rpc(conn.create_window(0, owner, server.root, 0, 0, 1, 1, 0, xp::WindowClass::INPUT_ONLY, 0,
                &xp::CreateWindowAux::new()).map(|r| r.check()))?;
            rpc(conn.set_selection_owner(owner, lease, x11rb::CURRENT_TIME).map(|r| r.check()))?;
            if let Some(pair) = devices(&server)? {
                if pair.matches_stamp(&server, stamp)? {
                    return Ok(pair);
                }
                return Err("the existing X11 background seat was not created by this backend".into());
            }
            let change = xi::HierarchyChange {
                len: (2 + SEAT.len().div_ceil(4)) as u16,
                data: xi::HierarchyChangeData::AddMaster(xi::HierarchyChangeDataAddMaster {
                    send_core: false, enable: true, name: SEAT.to_vec(),
                }),
            };
            rpc(conn.xinput_xi_change_hierarchy(&[change]).map(|r| r.check()))?;
            let pair = devices(&server)?.ok_or("the X server did not create the background seat")?;
            rpc(conn.change_property32(xp::PropMode::REPLACE, server.root, stamp, xp::AtomEnum::CARDINAL, &pair.stamp())
                .map(|r| r.check()))?;
            Ok(pair)
        })?;
        Ok(Self { server, target, devices: pair, xtest: xtest.major_opcode, event_base: xi.first_event,
            front: None, held: Vec::new(), keyboard: InputFence::default(), sent: false, unsafe_focus: false })
    }

    fn point_ok(&self, at: Point) -> Result<u32> {
        if !self.server.root_rect()?.contains(f64::from(at.0), f64::from(at.1)) {
            return Err("the point is outside the X11 screen".into());
        }
        let hit = self.server.window_at(at.0, at.1)?;
        if hit.and_then(|w| self.server.client_pid(w)) != Some(self.target.pid) {
            return Err("the X11 point is covered or belongs to another client".into());
        }
        let hit = hit.expect("verified client");
        // Accept the target and its child windows, or an override-redirect
        // popup belonging to this process. A second ordinary window is not
        // a recipient even when the application owns both windows.
        let mut cursor = hit;
        while cursor != self.server.root {
            if cursor == self.target.window { return Ok(hit); }
            let attrs = rpc(self.server.conn.get_window_attributes(cursor).map(|r| r.reply()))?;
            if attrs.override_redirect && self.server.client_pid(cursor) == Some(self.target.pid) {
                return Ok(hit);
            }
            cursor = rpc(self.server.conn.query_tree(cursor).map(|r| r.reply()))?.parent;
            if cursor == 0 { break; }
        }
        Err("the X11 point belongs to another window, not the requested target or its popup".into())
    }

    fn verify(&self) -> Result<()> {
        if self.unsafe_focus { return Err("background input changed the desktop focus earlier in this session".into()); }
        if self.server.client_pid(self.target.window) != Some(self.target.pid) {
            return Err("the target X11 window closed or changed owner".into());
        }
        if rpc(self.server.conn.get_window_attributes(self.target.window).map(|r| r.reply()))?.map_state != xp::MapState::VIEWABLE {
            return Err("the target X11 window is not visible".into());
        }
        if devices(&self.server)? != Some(self.devices) {
            return Err("the X11 background devices changed".into());
        }
        if let Some(front) = &self.front {
            if Front::read(&self.server)? != *front {
                return Err("the foreground window or core keyboard focus changed during background input".into());
            }
        }
        Ok(())
    }

    fn key_focus(&self) -> Result<()> {
        // An explicit XISetFocus(target) changes _NET_ACTIVE_WINDOW with
        // Openbox even on a non-core master. PointerRoot is per device and
        // makes the virtual keyboard follow its paired, verified pointer.
        let focus = rpc(self.server.conn.xinput_xi_get_focus(self.devices.keyboard).map(|r| r.reply()))?.focus;
        if focus != POINTER_ROOT {
            return Err("another X11 client changed the background keyboard focus".into());
        }
        Ok(())
    }

    fn pointer(&self) -> Result<(Point, u32)> {
        let mut window = self.server.root;
        loop {
            let p = rpc(self.server.conn.xinput_xi_query_pointer(window, self.devices.pointer).map(|r| r.reply()))?;
            if !p.same_screen { return Err("the X11 background pointer is on another screen".into()); }
            if p.child == 0 {
                return Ok((((p.root_x >> 16) as i16, (p.root_y >> 16) as i16), window));
            }
            window = p.child;
        }
    }

    fn keyboard_point(&self) -> Result<Point> {
        self.key_focus()?;
        if let Ok((at, _)) = self.pointer() {
            if self.point_ok(at).is_ok() { return Ok(at); }
        }
        let r = self.server.window_rect(self.target.window).ok_or("the X11 target has no geometry")?;
        let screen = self.server.root_rect()?;
        let (left, top) = (r.x.max(0.0), r.y.max(0.0));
        let (right, bottom) = ((r.x + r.width).min(screen.width), (r.y + r.height).min(screen.height));
        if right <= left || bottom <= top { return Err("the target has no visible point for the X11 background keyboard".into()); }
        for y in [0.5, 0.25, 0.75, 0.05, 0.95] {
            for x in [0.5, 0.25, 0.75, 0.05, 0.95] {
                let at = ((left+(right-left)*x) as i16, (top+(bottom-top)*y) as i16);
                if self.point_ok(at).is_ok() { return Ok(at); }
            }
        }
        Err("the target has no verified visible point for the X11 background keyboard".into())
    }

    fn fake(&self, kind: u8, detail: u8, device: u8, at: Option<Point>) -> Result<()> {
        // The XTEST core event form ignores deviceid. The XI1 event form
        // addresses the XTEST slave paired with our XI2 master. A motion
        // request appends exactly one XI1 DeviceValuator (XTEST 2.2).
        let mut bytes = [0u8; 68];
        let length = if at.is_some() { 68 } else { 36 };
        bytes[0] = self.xtest;
        bytes[1] = xtest::FAKE_INPUT_REQUEST;
        bytes[2..4].copy_from_slice(&((length / 4) as u16).to_ne_bytes());
        bytes[4] = self.event_base + kind - 1;
        bytes[5] = detail;
        bytes[35] = device;
        if let Some((x, y)) = at {
            bytes[35] |= 0x80;
            bytes[36] = self.event_base;
            bytes[37] = device;
            bytes[42] = 2;
            bytes[44..48].copy_from_slice(&i32::from(x).to_ne_bytes());
            bytes[48..52].copy_from_slice(&i32::from(y).to_ne_bytes());
        }
        rpc(self.server.conn.send_request_without_reply(&[IoSlice::new(&bytes[..length])], vec![]).map(|r| r.check()))
    }

    fn down(&mut self, held: Hold, at: Point) -> Result<()> {
        let hit = self.point_ok(at)?;
        if self.pointer()? != (at, hit) {
            return Err("the X11 background sprite did not reach the verified receiving window".into());
        }
        let (code, kind, dev) = match held {
            Hold::Key(code) => {
                self.key_focus()?;
                self.keyboard.note(self.target.window);
                (code, xp::KEY_PRESS_EVENT, self.devices.test_keyboard)
            }
            Hold::Button(code) => (code, xp::BUTTON_PRESS_EVENT, self.devices.test_pointer),
        };
        self.held.push(held);
        self.sent = true;
        self.fake(kind, code, dev, None)
    }

    fn up(&mut self, held: Hold) -> Result<()> {
        let Some(i) = self.held.iter().rposition(|v| *v == held) else { return Ok(()); };
        let (code, kind, dev) = match held {
            Hold::Key(code) => (code, xp::KEY_RELEASE_EVENT, self.devices.test_keyboard),
            Hold::Button(code) => (code, xp::BUTTON_RELEASE_EVENT, self.devices.test_pointer),
        };
        self.fake(kind, code, dev, None)?;
        self.held.remove(i);
        Ok(())
    }

    fn release(&mut self) -> Result<()> {
        if self.held.is_empty() { return Ok(()); }
        rpc(self.server.conn.grab_server().map(|r| r.check()))?;
        let result = (|| {
            // Do not post to an unrelated device if another X client removed
            // or reattached our devices.
            if devices(&self.server)? != Some(self.devices) {
                return Err("the X11 seat changed before held input could be released".into());
            }
            while let Some(&held) = self.held.last() { self.up(held)?; }
            Ok(())
        })();
        result.and(rpc(self.server.conn.ungrab_server().map(|r| r.check())))
    }

    fn restore_focus(&mut self) -> Result<()> {
        let Some(front) = self.front.take() else { return Ok(()); };
        if !self.sent { return Ok(()); }
        let now = Front::read(&self.server)?;
        if front == now { return Ok(()); }
        self.unsafe_focus = true;
        // Never undo an unrelated application switch. Only give back focus
        // taken by the action's own application.
        if now.active.and_then(|w| self.server.client_pid(w)) == Some(self.target.pid)
            || self.server.client_pid(now.focus) == Some(self.target.pid)
        {
            if let Some(active) = front.active { self.server.activate(active)?; }
            rpc(self.server.conn.set_input_focus(front.revert_to, front.focus, x11rb::CURRENT_TIME).map(|r| r.check()))?;
            if Front::read(&self.server)? != front { return Err("the X11 foreground focus could not be restored".into()); }
        }
        Err("the foreground window or core keyboard focus changed after X11 background input".into())
    }
}

// GrabServer is scoped to each preflight or event, never an IPC wait or a
// held duration. This is split from Seat so the connection can be borrowed
// without excluding mutation of the held-input journal.
fn execute(seat: &mut Seat, cmd: Command) -> Result<Reply> {
    if matches!(cmd, Command::End) {
        return seat.release().and(seat.restore_focus()).map(|()| Reply::Ready);
    }
    if let Command::Begin(points) = cmd {
        seat.sent = false;
        seat.front = None;
        wm_check(&seat.server)?;
        seat.verify()?;
        let front = Front::read(&seat.server)?;
        if front.active.and_then(|w| seat.server.client_pid(w)) == Some(seat.target.pid) {
            return Err("native X11 background input requires another application in the foreground".into());
        }
        // Scan the whole path without freezing the X server. Each point is
        // checked again atomically with actual dispatch.
        for at in points { seat.point_ok(at)?; }
        seat.front = Some(front);
        return Ok(Reply::Ready);
    }
    if matches!(cmd, Command::AwaitKeyboard) {
        return Ok(match seat.keyboard.wait(&seat.server, None) {
            Ok(FenceOutcome::NotAdvertised) => Reply::Failed(PING_NOT_ADVERTISED.into()),
            Ok(FenceOutcome::Idle | FenceOutcome::Acknowledged) => Reply::Ready,
            Err(reason) => Reply::Failed(reason),
        });
    }
    if matches!(cmd, Command::Keyboard) {
        seat.verify()?;
        return seat.keyboard_point().map(Reply::Point);
    }
    rpc(seat.server.conn.grab_server().map(|r| r.check()))?;
    let result = (|| {
        if matches!(cmd, Command::Up(_)) {
            if devices(&seat.server)? != Some(seat.devices) { return Err("the X11 seat changed while input was held".into()); }
        } else { seat.verify()?; }
        match cmd {
            Command::Begin(_) | Command::Keyboard | Command::AwaitKeyboard | Command::End => unreachable!(),
            Command::Move(at) => {
                let hit = seat.point_ok(at)?;
                if seat.pointer()? != (at, hit) {
                    // An untouched master can report the right coordinates
                    // while its sprite is still attached to the root window.
                    seat.sent = true;
                    seat.fake(xp::MOTION_NOTIFY_EVENT, 0, seat.devices.test_pointer, Some(at))?;
                    if seat.pointer()? != (at, hit) {
                        return Err("the X11 background sprite did not reach the verified receiving window".into());
                    }
                }
            }
            Command::Down(held, at) => seat.down(held, at)?,
            Command::Up(held) => seat.up(held)?,
            Command::Tap { code, shift, at, mapped_symbol } => {
                if let Some(sym) = mapped_symbol {
                    let mapping = rpc(seat.server.conn.get_keyboard_mapping(code, 1).map(|r| r.reply()))?;
                    if !mapping.keysyms.contains(&sym)
                        || mapping.keysyms.iter().any(|&s| s != sym && s != 0)
                    {
                        return Err("the temporary X11 text key changed before it was sent".into());
                    }
                }
                if let Some(shift) = shift { seat.down(Hold::Key(shift), at)?; }
                seat.down(Hold::Key(code), at)?;
                seat.up(Hold::Key(code))?;
                if let Some(shift) = shift { seat.up(Hold::Key(shift))?; }
            }
        }
        Ok(Reply::Ready)
    })();
    let released = rpc(seat.server.conn.ungrab_server().map(|r| r.check()));
    result.and_then(|v| released.map(|()| v))
}

fn respond(output: &mut impl Write, reply: &Reply) -> Result<()> {
    x(serde_json::to_writer(&mut *output, reply), "replying to the X11 sender")?;
    x(output.write_all(b"\n").and_then(|()| output.flush()), "replying to the X11 sender")
}

fn serve(mut input: impl BufRead, mut output: impl Write) -> Result<()> {
    let mut line = String::new();
    x(input.read_line(&mut line), "reading the X11 input target")?;
    let target = x(serde_json::from_str(&line), "reading the X11 input target")?;
    let mut seat = match Seat::open(target) {
        Ok(seat) => seat,
        Err(reason) => return respond(&mut output, &Reply::Refused(reason)),
    };
    let outcome = (|| {
        respond(&mut output, &Reply::Ready)?;
        for line in input.lines() {
            let line = x(line, "reading the X11 background command")?;
            let cmd = x(serde_json::from_str(&line), "decoding the X11 background command")?;
            let reply = match execute(&mut seat, cmd) {
                Ok(value) => value,
                Err(reason) if seat.sent => Reply::Failed(reason),
                Err(reason) => Reply::Refused(reason),
            };
            respond(&mut output, &reply)?;
        }
        Ok(())
    })();
    outcome.and(seat.release()).and(seat.restore_focus())
}

pub fn run_child() -> ExitCode {
    if let Err(reason) = serve(io::stdin().lock(), io::stdout().lock()) {
        eprintln!("{reason}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
