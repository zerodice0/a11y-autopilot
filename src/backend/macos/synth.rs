//! Synthetic keyboard and pointer events (CGEvent).
//!
//! Events are posted at the HID level, so they take the same way through the
//! system as the user's own and reach the app in front. They come from a
//! private event source: the user's physical modifier keys do not leak into
//! them, and they do not change the system's idea of which keys are down.
//!
//! Every event carries [`SYNTHETIC_MARK`] in its source user data. The user
//! input guard (`input.rs`) watches the same event stream and must not take
//! these events for the user's; the mark is how it tells them apart.

use std::ffi::c_void;
use std::thread;
use std::time::{Duration, Instant};

use super::banner::KeyboardLayout;
use super::remote_screen::RemoteScreen;
use crate::backend::takeover::{
    Button, ClickOpts, DragOpts, GestureKey, StopCheck, TakeoverError, TakeoverErrorKind,
};

use core_foundation_sys::base::CFRelease;

use crate::keys::{Key, KeyCombo, Modifiers};

pub type CgEventRef = *mut c_void;
type CgEventSourceRef = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CgPoint {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CgSize {
    pub width: f64,
    pub height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CgRect {
    pub origin: CgPoint,
    pub size: CgSize,
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventSourceCreate(state_id: i32) -> CgEventSourceRef;
    fn CGEventCreate(source: CgEventSourceRef) -> CgEventRef;
    fn CGEventCreateKeyboardEvent(
        source: CgEventSourceRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CgEventRef;
    fn CGEventCreateMouseEvent(
        source: CgEventSourceRef,
        kind: u32,
        position: CgPoint,
        button: u32,
    ) -> CgEventRef;
    fn CGEventCreateScrollWheelEvent2(
        source: CgEventSourceRef,
        units: u32,
        wheel_count: u32,
        vertical: i32,
        horizontal: i32,
        third: i32,
    ) -> CgEventRef;
    fn CGEventSourceSetLocalEventsSuppressionInterval(source: CgEventSourceRef, seconds: f64);
    fn CGEventSourceSetLocalEventsFilterDuringSuppressionState(
        source: CgEventSourceRef,
        filter: u32,
        state: u32,
    );
    fn CGEventKeyboardSetUnicodeString(event: CgEventRef, length: usize, string: *const u16);
    fn CGEventSetFlags(event: CgEventRef, flags: u64);
    fn CGEventSetIntegerValueField(event: CgEventRef, field: u32, value: i64);
    fn CGEventSetDoubleValueField(event: CgEventRef, field: u32, value: f64);
    fn CGEventSetType(event: CgEventRef, kind: u32);
    fn CGEventSetTimestamp(event: CgEventRef, timestamp: u64);
    fn CGEventSetLocation(event: CgEventRef, location: CgPoint);
    fn CGEventGetLocation(event: CgEventRef) -> CgPoint;
    fn CGEventGetType(event: CgEventRef) -> u32;
    fn CGEventGetFlags(event: CgEventRef) -> u64;
    fn CGEventGetIntegerValueField(event: CgEventRef, field: u32) -> i64;
    fn CGEventCreateData(allocator: *const c_void, event: CgEventRef) -> *const c_void;
    fn CGEventCreateFromData(allocator: *const c_void, data: *const c_void) -> CgEventRef;
    fn CGEventSourceKeyState(state: i32, key: u16) -> bool;
    fn CGEventSourceFlagsState(state: i32) -> u64;
    fn CGEventSourceButtonState(state: i32, button: u32) -> bool;
    fn CGEventPost(tap: u32, event: CgEventRef);
    fn CGEventPostToPid(pid: i32, event: CgEventRef);
    fn CGPreflightPostEventAccess() -> bool;
    fn CGWarpMouseCursorPosition(at: CgPoint) -> i32;
    fn CGGetActiveDisplayList(max: u32, active: *mut u32, count: *mut u32) -> i32;
    pub(super) fn CGDisplayBounds(display: u32) -> CgRect;
}

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

extern "C" {
    fn clock_gettime_nsec_np(clock: libc::clockid_t) -> u64;
}

/// `kCGEventSourceStatePrivate`.
const SOURCE_STATE_PRIVATE: i32 = -1;
/// `kCGHIDEventTap`.
const HID_EVENT_TAP: u32 = 0;

const MOUSE_MOVED: u32 = 5;
const FIELD_EVENT_NUMBER: u32 = 0;
const FIELD_PRESSURE: u32 = 2;
const FIELD_BUTTON: u32 = 3;
const FIELD_DELTA_X: u32 = 4;
const FIELD_DELTA_Y: u32 = 5;
const FIELD_SUBTYPE: u32 = 7;
const FIELD_TARGET_PID: u32 = 40;
const FIELD_WINDOW: u32 = 51;
const FIELD_WINDOW_UNDER_POINTER: u32 = 91;
const FIELD_WINDOW_THAT_HANDLES_POINTER: u32 = 92;

/// `kCGMouseEventClickState`.
const FIELD_CLICK_STATE: u32 = 1;
/// `kCGEventSourceUnixProcessID`: set by the system to the process that posted the event.
pub const FIELD_SOURCE_PID: u32 = 41;
/// `kCGEventSourceUserData`.
pub const FIELD_SOURCE_USER_DATA: u32 = 42;

/// What this server writes into the source user data of every event it posts
/// ("A11YAP" and a version).
pub const SYNTHETIC_MARK: i64 = 0x4131_3159_4150_0001;

/// Whether an event was posted by this server rather than typed or clicked by
/// the user: it carries the mark, or the system recorded this process as its
/// source.
pub fn is_synthetic(user_data: i64, source_pid: i64, own_pid: i64) -> bool {
    user_data == SYNTHETIC_MARK || source_pid == own_pid
}

const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CONTROL: u64 = 0x0004_0000;
const FLAG_ALTERNATE: u64 = 0x0008_0000;
const FLAG_COMMAND: u64 = 0x0010_0000;
const FLAG_NUMERIC_PAD: u64 = 0x0020_0000;
const FLAG_SECONDARY_FN: u64 = 0x0080_0000;

/// Pause between the parts of one click, so that apps see a click and not a jump.
const POINTER_SETTLE: Duration = Duration::from_millis(20);
const CLICK_HOLD: Duration = Duration::from_millis(30);
const QUICK_CLICK_HOLD: Duration = Duration::from_millis(10);
const CLICK_GAP: Duration = Duration::from_millis(65);
const KEY_HOLD: Duration = Duration::from_millis(10);
const TYPE_PACE: Duration = Duration::from_millis(5);
const UNICODE_PACE: Duration = Duration::from_millis(1);
const DRAG_TICK: Duration = Duration::from_millis(16);
const DRAG_DROP_SETTLE: Duration = Duration::from_millis(50);
const STOP_TICK: Duration = Duration::from_millis(20);

pub(crate) fn default_drag_duration(path: &[(f64, f64)], hid: bool) -> Duration {
    let length: f64 = path.windows(2)
        .map(|p| (p[1].0 - p[0].0).hypot(p[1].1 - p[0].1))
        .sum();
    drag_duration_for_length(length, hid)
}

fn drag_duration_for_length(length: f64, hid: bool) -> Duration {
    // Give a native drag's source and destination time even on short paths.
    let minimum = if hid { 0.30 } else { 0.10 };
    Duration::from_secs_f64((length / 900.0).clamp(minimum, 1.0))
}

#[derive(Clone, Copy)]
pub(super) enum Route {
    Hid,
    Window(WindowRoute),
}

#[derive(Clone, Copy)]
pub(super) struct WindowRoute {
    pub pid: i32,
    pub number: u32,
    pub origin: CgPoint,
    pub set_local: unsafe extern "C" fn(CgEventRef, CgPoint),
    pub set_field: unsafe extern "C" fn(CgEventRef, u32, i64),
}

pub(super) type Before<'a> = dyn FnMut(Option<CgPoint>) -> Result<(), TakeoverError> + 'a;

/// Whether this process may post events (it has the Accessibility permission).
pub fn post_access_granted() -> bool {
    // SAFETY: plain permission query; it does not prompt.
    unsafe { CGPreflightPostEventAccess() }
}

thread_local! {
    static SECURE_INPUT_NOTICE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn secure_input_blocked() -> bool {
    if !secure_input_enabled() {
        return false;
    }
    if crate::policy::Policy::server().allow_secure_input {
        SECURE_INPUT_NOTICE.set(true);
        false
    } else {
        true
    }
}

pub(super) fn take_secure_input_notice() -> bool {
    SECURE_INPUT_NOTICE.replace(false)
}

pub(super) fn input_held() -> bool {
    const MODIFIERS: u64 = (1 << 17) | (1 << 18) | (1 << 19) | (1 << 20) | (1 << 23);
    // SAFETY: the HID source is read-only and separate from our private events.
    unsafe {
        CGEventSourceFlagsState(1) & MODIFIERS != 0
            || (0..128).any(|key| CGEventSourceKeyState(1, key))
            || (0..32).any(|button| CGEventSourceButtonState(1, button))
    }
}

/// Whether some app has switched on secure event input (a password is being
/// typed, or an app's "Secure Keyboard Entry" is on). While it is on, keystrokes
/// are withheld from event taps: the user's Esc Esc could not be seen.
pub fn secure_input_enabled() -> bool {
    // SAFETY: plain query with no arguments.
    unsafe { IsSecureEventInputEnabled() != 0 }
}

/// The pointer position, in global screen points.
pub fn cursor_position() -> Option<CgPoint> {
    // SAFETY: an event made from no source carries the current state; it is released below.
    unsafe {
        let event = CGEventCreate(std::ptr::null_mut());
        if event.is_null() {
            return None;
        }
        let at = CGEventGetLocation(event);
        CFRelease(event.cast());
        Some(at)
    }
}

/// Restores the user's pointer without dispatching an input event.
pub(super) fn restore_cursor(at: CgPoint) -> Result<(), i32> {
    // SAFETY: the position was read from Quartz before takeover began.
    let status = unsafe { CGWarpMouseCursorPosition(at) };
    if status == 0 {
        Ok(())
    } else {
        Err(status)
    }
}

/// The bounds of every active display, in global screen points.
pub fn display_bounds() -> Vec<CgRect> {
    let mut ids = [0u32; 32];
    let mut count = 0u32;
    // SAFETY: `ids` has room for the 32 displays that are asked for.
    let rc = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if rc != 0 {
        return Vec::new();
    }
    ids[..count as usize]
        .iter()
        // SAFETY: ids come from the system's list of active displays.
        .map(|&id| unsafe { CGDisplayBounds(id) })
        .collect()
}

/// Whether a point lies on one of the displays.
pub fn on_a_display(displays: &[CgRect], x: f64, y: f64) -> bool {
    displays.iter().any(|d| {
        x >= d.origin.x
            && x < d.origin.x + d.size.width
            && y >= d.origin.y
            && y < d.origin.y + d.size.height
    })
}

/// Virtual key code (ANSI layout) of a character key.
fn char_keycode(c: char) -> Option<u16> {
    Some(match c {
        'a' => 0,
        's' => 1,
        'd' => 2,
        'f' => 3,
        'h' => 4,
        'g' => 5,
        'z' => 6,
        'x' => 7,
        'c' => 8,
        'v' => 9,
        'b' => 11,
        'q' => 12,
        'w' => 13,
        'e' => 14,
        'r' => 15,
        'y' => 16,
        't' => 17,
        '1' => 18,
        '2' => 19,
        '3' => 20,
        '4' => 21,
        '6' => 22,
        '5' => 23,
        '=' => 24,
        '9' => 25,
        '7' => 26,
        '-' => 27,
        '8' => 28,
        '0' => 29,
        ']' => 30,
        'o' => 31,
        'u' => 32,
        '[' => 33,
        'i' => 34,
        'p' => 35,
        'l' => 37,
        'j' => 38,
        '\'' => 39,
        'k' => 40,
        ';' => 41,
        '\\' => 42,
        ',' => 43,
        '/' => 44,
        'n' => 45,
        'm' => 46,
        '.' => 47,
        '`' => 50,
        _ => return None,
    })
}

fn function_keycode(n: u8) -> Option<u16> {
    Some(match n {
        1 => 122,
        2 => 120,
        3 => 99,
        4 => 118,
        5 => 96,
        6 => 97,
        7 => 98,
        8 => 100,
        9 => 101,
        10 => 109,
        11 => 103,
        12 => 111,
        13 => 105,
        14 => 107,
        15 => 113,
        16 => 106,
        17 => 64,
        18 => 79,
        19 => 80,
        20 => 90,
        _ => return None,
    })
}

/// The key code of a key and the flags a real press of it carries besides the
/// modifiers (arrows and the keys of the block above them set the numeric pad
/// or function bit).
pub fn keycode(key: Key) -> Option<(u16, u64)> {
    Some(match key {
        Key::Char(c) => (char_keycode(c)?, 0),
        Key::Return => (36, 0),
        Key::Tab => (48, 0),
        Key::Space => (49, 0),
        Key::Backspace => (51, 0),
        Key::Escape => (53, 0),
        Key::ForwardDelete => (117, FLAG_SECONDARY_FN),
        Key::Left => (123, FLAG_SECONDARY_FN | FLAG_NUMERIC_PAD),
        Key::Right => (124, FLAG_SECONDARY_FN | FLAG_NUMERIC_PAD),
        Key::Down => (125, FLAG_SECONDARY_FN | FLAG_NUMERIC_PAD),
        Key::Up => (126, FLAG_SECONDARY_FN | FLAG_NUMERIC_PAD),
        Key::Home => (115, FLAG_SECONDARY_FN),
        Key::End => (119, FLAG_SECONDARY_FN),
        Key::PageUp => (116, FLAG_SECONDARY_FN),
        Key::PageDown => (121, FLAG_SECONDARY_FN),
        Key::F(n) => (function_keycode(n)?, FLAG_SECONDARY_FN),
    })
}

fn modifier_flags(m: Modifiers) -> u64 {
    let mut flags = 0;
    if m.shift {
        flags |= FLAG_SHIFT;
    }
    if m.ctrl {
        flags |= FLAG_CONTROL;
    }
    if m.alt {
        flags |= FLAG_ALTERNATE;
    }
    if m.meta {
        flags |= FLAG_COMMAND;
    }
    flags
}

/// One owned event. A matching release can be allocated before pressing.
pub(super) struct Event(CgEventRef);

impl Event {
    fn new(raw: CgEventRef, kind: &str) -> Result<Self, TakeoverError> {
        if raw.is_null() {
            Err(TakeoverError::failed(format!(
                "cannot create a {kind} event"
            )))
        } else {
            Ok(Self(raw))
        }
    }

    fn flags(&self, flags: u64) {
        // SAFETY: the event is valid for the call.
        unsafe { CGEventSetFlags(self.0, flags) }
    }

    fn field(&self, field: u32, value: i64) {
        // SAFETY: the event is valid for the call.
        unsafe { CGEventSetIntegerValueField(self.0, field, value) }
    }

    fn at(&self, at: CgPoint) {
        // SAFETY: the event is valid and `at` has Quartz's point ABI.
        unsafe { CGEventSetLocation(self.0, at) }
    }

    pub(super) fn release_data(&self) -> Option<Vec<u8>> {
        use core_foundation::{base::TCFType, data::CFData};
        // SAFETY: the event is live, and a null allocator selects the default.
        let raw = unsafe { CGEventCreateData(std::ptr::null(), self.0) };
        if raw.is_null() {
            return None;
        }
        // SAFETY: the Create result is owned and has type CFData.
        let data = unsafe { CFData::wrap_under_create_rule(raw.cast()) };
        Some(data.bytes().to_vec())
    }

    pub(super) fn from_release_data(bytes: &[u8]) -> Option<Self> {
        use core_foundation::{base::TCFType, data::CFData};
        let data = CFData::from_buffer(bytes);
        // SAFETY: immutable CFData stays alive until the Create call returns.
        let raw = unsafe { CGEventCreateFromData(std::ptr::null(), data.as_CFTypeRef().cast()) };
        let event = Self::new(raw, "release").ok()?;
        // SAFETY: `event` owns a valid CGEvent. Accept only button/key releases,
        // including a known modifier's flagsChanged with its flag cleared.
        let release = unsafe {
            match CGEventGetType(event.0) {
                2 | 4 | 11 | 26 => true,
                12 => {
                    let mask = match CGEventGetIntegerValueField(event.0, 9) {
                        55 => FLAG_COMMAND,
                        56 => FLAG_SHIFT,
                        58 => FLAG_ALTERNATE,
                        59 => FLAG_CONTROL,
                        _ => return None,
                    };
                    CGEventGetFlags(event.0) & mask == 0
                }
                _ => false,
            }
        };
        release.then_some(event)
    }

    pub(super) fn physical_input_held(&self) -> bool {
        // SAFETY: 1 is the hardware HID source state. Field 9 holds the virtual key code.
        unsafe {
            match CGEventGetType(self.0) {
                11 | 12 => CGEventSourceKeyState(1, CGEventGetIntegerValueField(self.0, 9) as u16),
                2 | 4 | 26 => CGEventSourceButtonState(
                    1,
                    CGEventGetIntegerValueField(self.0, FIELD_BUTTON) as u32,
                ),
                _ => true,
            }
        }
    }

    pub(super) fn post(&self, route: Route, at: Option<CgPoint>) -> u64 {
        self.field(FIELD_SOURCE_USER_DATA, SYNTHETIC_MARK);
        if let Some(at) = at {
            self.at(at);
        }
        // SAFETY: the event is live and Quartz timestamps use system uptime.
        let timestamp = unsafe { clock_gettime_nsec_np(libc::CLOCK_UPTIME_RAW) };
        unsafe { CGEventSetTimestamp(self.0, timestamp) };
        // SAFETY: the event remains alive throughout the synchronous post and
        // the SkyLight functions were resolved with the stated signatures.
        unsafe {
            match route {
                Route::Hid => CGEventPost(HID_EVENT_TAP, self.0),
                Route::Window(w) => {
                    (w.set_field)(self.0, FIELD_TARGET_PID, i64::from(w.pid));
                    if let Some(at) = at {
                        let local = CgPoint {
                            x: at.x - w.origin.x,
                            y: at.y - w.origin.y,
                        };
                        (w.set_local)(self.0, local);
                        for field in [
                            FIELD_WINDOW,
                            FIELD_WINDOW_UNDER_POINTER,
                            FIELD_WINDOW_THAT_HANDLES_POINTER,
                        ] {
                            (w.set_field)(self.0, field, i64::from(w.number));
                        }
                    }
                    CGEventPostToPid(w.pid, self.0);
                }
            }
        }
        timestamp
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: balances the create call.
        unsafe { CFRelease(self.0.cast()) }
    }
}

/// Releases pressed input even if a later event cannot be created or sent.
/// The release uses the same route and, for drags, the last dispatched point.
struct Held {
    release: Option<Event>,
    route: Route,
    at: Option<CgPoint>,
    registration: Option<u64>,
}

impl Held {
    fn press(
        down: Event,
        release: Event,
        route: Route,
        at: Option<CgPoint>,
        before: &mut Before<'_>,
    ) -> Result<Self, TakeoverError> {
        let registration = super::release_guard::record(&release, route, at).map_err(|e| {
            TakeoverError::failed(format!("could not guard the input release: {e}"))
        })?;
        if let Err(error) = before(at) {
            if let Some(id) = registration {
                super::release_guard::forget(id);
            }
            return Err(error);
        }
        down.post(route, at);
        Ok(Self {
            release: Some(release),
            route,
            at,
            registration,
        })
    }

    fn release(&mut self) -> Option<u64> {
        let timestamp = self.release.take()?.post(self.route, self.at);
        if let Some(id) = self.registration.take() {
            super::release_guard::forget(id);
        }
        Some(timestamp)
    }

    fn finish(mut self) -> u64 {
        self.release().expect("one release per press")
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.release();
    }
}

/// Held extras are released in reverse order (including during unwinding).
struct HeldKeys(Vec<Held>);

impl Drop for HeldKeys {
    fn drop(&mut self) {
        while self.0.pop().is_some() {}
    }
}

#[derive(Clone, Copy)]
struct Mouse {
    button: Button,
    flags: u64,
    state: u8,
    number: i64,
}

impl Mouse {
    fn kinds(self) -> (u32, u32, u32, u32) {
        match self.button {
            Button::Left => (0, 1, 2, 6),
            Button::Right => (1, 3, 4, 7),
            Button::Middle => (2, 25, 26, 27),
        }
    }
}

pub(super) fn check_stop(stop: &mut StopCheck<'_>) -> Result<(), TakeoverError> {
    if stop() {
        Err(TakeoverError::new(
            TakeoverErrorKind::Stopped,
            "input stopped",
        ))
    } else {
        Ok(())
    }
}

fn pace(duration: Duration, stop: &mut StopCheck<'_>) -> Result<(), TakeoverError> {
    pace_until(Instant::now() + duration, stop)
}

fn pace_until(until: Instant, stop: &mut StopCheck<'_>) -> Result<(), TakeoverError> {
    loop {
        check_stop(stop)?;
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        thread::sleep(left.min(STOP_TICK));
    }
}

fn wait_for_pointer(at: CgPoint, stop: &mut StopCheck<'_>) -> Result<(), TakeoverError> {
    let deadline = Instant::now() + POINTER_SETTLE;
    loop {
        check_stop(stop)?;
        if cursor_position()
            .is_some_and(|cursor| (cursor.x - at.x).abs() <= 1.0 && (cursor.y - at.y).abs() <= 1.0)
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(TakeoverError::new(
                TakeoverErrorKind::FocusLost,
                "the pointer did not reach the requested point",
            ));
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// Session tap receipts confirm dispatch, not that the target handled the event.
fn wait_for_session(
    timestamp: u64,
    limit: Duration,
    saw: fn(u64) -> bool,
    stop: &mut StopCheck<'_>,
) -> Result<(), TakeoverError> {
    let deadline = Instant::now() + limit;
    loop {
        check_stop(stop)?;
        if saw(timestamp) {
            return Ok(());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        thread::sleep(left.min(Duration::from_millis(1)));
    }
}

fn click_states(count: u8) -> Result<std::ops::RangeInclusive<u8>, TakeoverError> {
    if !(1..=3).contains(&count) {
        return Err(TakeoverError::failed("click count must be between 1 and 3"));
    }
    Ok(1..=count)
}

/// At most 40 wheel events. The signed Quartz axes point left and up.
fn wheel_steps(dx: f64, dy: f64) -> Result<impl Iterator<Item = (i32, i32)>, TakeoverError> {
    let axis = |delta: f64| {
        if !delta.is_finite() || delta.abs() > f64::from(i32::MAX) {
            return Err(TakeoverError::failed(
                "scroll delta is outside the Quartz pixel range",
            ));
        }
        let magnitude = if delta == 0.0 {
            0.0
        } else {
            delta.abs().round().max(1.0)
        };
        Ok(-(magnitude.copysign(delta) as i32))
    };
    let (x, y) = (axis(dx)?, axis(dy)?);
    let count = x.unsigned_abs().max(y.unsigned_abs()).div_ceil(30).min(40);
    let share =
        move |total: i32, n: u32| (i64::from(total) * i64::from(n) / i64::from(count)) as i32;
    Ok((0..count).map(move |i| (share(x, i + 1) - share(x, i), share(y, i + 1) - share(y, i))))
}

fn interpolate(from: CgPoint, to: CgPoint, step: u32, steps: u32) -> CgPoint {
    if step == steps {
        return to;
    }
    let t = f64::from(step) / f64::from(steps);
    CgPoint {
        x: from.x + (to.x - from.x) * t,
        y: from.y + (to.y - from.y) * t,
    }
}

fn mapped_key(
    key: Key,
    modifiers: Modifiers,
    layout: Option<&KeyboardLayout>,
) -> Option<(u16, u64)> {
    let flags = modifier_flags(modifiers);
    if let (Key::Char(c), Some(layout)) = (key, layout) {
        if let Some((code, extra)) = layout.find(c, modifiers) {
            return Some((code, flags | extra));
        }
    }
    keycode(key).map(|(code, extra)| (code, flags | extra))
}

struct Source(CgEventSourceRef);

impl Source {
    fn new(state: i32) -> Result<Self, String> {
        // SAFETY: all source states here are documented Quartz constants.
        let source = unsafe { CGEventSourceCreate(state) };
        if source.is_null() {
            return Err("cannot create an event source for synthetic input".into());
        }
        // SAFETY: the source is valid. Let local mouse and keyboard events
        // pass while our events are posted, so the user can stop the run.
        unsafe {
            CGEventSourceSetLocalEventsSuppressionInterval(source, 0.0);
            for state in [0, 1] {
                CGEventSourceSetLocalEventsFilterDuringSuppressionState(source, 7, state);
            }
        }
        Ok(Self(source))
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        // SAFETY: balances the create call.
        unsafe { CFRelease(self.0.cast()) };
    }
}

enum GestureHeld {
    Key(GestureKey, u64, Held),
    Button(Mouse, Held),
}

/// Posts synthetic events from a private source.
pub struct Synth {
    gesture: Vec<GestureHeld>,
    gesture_source: Option<Source>,
    source: Source,
    pub(super) remote: RemoteScreen,
}

// SAFETY: the CF source stays alive in Synth and is only used on the input
// session's owning thread.
unsafe impl Send for Synth {}

impl Synth {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            gesture: Vec::new(),
            gesture_source: None,
            source: Source::new(SOURCE_STATE_PRIVATE)?,
            remote: RemoteScreen::None,
        })
    }

    fn mouse(
        &self,
        kind: u32,
        at: CgPoint,
        mouse: Mouse,
        source: CgEventSourceRef,
    ) -> Result<Event, TakeoverError> {
        let button = mouse.kinds().0;
        // SAFETY: the event source is kept alive by this Synth.
        let event = Event::new(
            unsafe { CGEventCreateMouseEvent(source, kind, at, button) },
            "pointer",
        )?;
        event.flags(mouse.flags);
        event.field(FIELD_EVENT_NUMBER, mouse.number);
        event.field(FIELD_CLICK_STATE, i64::from(mouse.state));
        event.field(FIELD_BUTTON, i64::from(button));
        if kind == mouse.kinds().1 || kind == mouse.kinds().3 {
            // SAFETY: the live mouse event accepts pressure in [0,1].
            unsafe { CGEventSetDoubleValueField(event.0, FIELD_PRESSURE, 1.0) };
        }
        Ok(event)
    }

    pub(super) fn move_to(&self, route: Route, at: CgPoint) -> Result<(), TakeoverError> {
        let mouse = Mouse {
            button: Button::Left,
            flags: 0,
            state: 0,
            number: 0,
        };
        let event = self.mouse(MOUSE_MOVED, at, mouse, self.source.0)?;
        if matches!(route, Route::Window(_)) {
            event.field(FIELD_SUBTYPE, 3);
        }
        event.post(route, Some(at));
        Ok(())
    }

    fn position_pointer(
        &self,
        route: Route,
        at: CgPoint,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        self.move_to(route, at)?;
        match route {
            Route::Hid => wait_for_pointer(at, stop),
            // A PID-directed move does not move the global pointer. Quartz
            // cannot confirm the local move with the global position.
            Route::Window(_) => pace(POINTER_SETTLE, stop),
        }
    }

    fn button_press(
        &self,
        route: Route,
        at: CgPoint,
        mouse: Mouse,
        source: CgEventSourceRef,
        before: &mut Before<'_>,
    ) -> Result<Held, TakeoverError> {
        let (_, down, up, _) = mouse.kinds();
        let down = self.mouse(down, at, mouse, source)?;
        let up = self.mouse(up, at, mouse, source)?;
        if matches!(route, Route::Window(_)) {
            for event in [&down, &up] {
                event.field(FIELD_SUBTYPE, 3);
            }
        }
        Held::press(down, up, route, Some(at), before)
    }

    /// AppKit's process-local activation, followed if needed by a press outside
    /// the target window. These events do not activate it in WindowServer.
    pub(super) fn set_application_active(
        &self,
        w: WindowRoute,
        context: u32,
        active: bool,
    ) -> Result<(), TakeoverError> {
        // SAFETY: the private source stays alive.
        let event = Event::new(unsafe { CGEventCreate(self.source.0) }, "window activation")?;
        // SAFETY: type 13 is AppKitDefined and each field is for that event.
        unsafe {
            CGEventSetType(event.0, 13);
            (w.set_field)(event.0, FIELD_WINDOW, i64::from(w.number));
            (w.set_field)(event.0, 52, i64::from(context));
            (w.set_field)(event.0, 83, if active { 1 } else { 2 });
        }
        event.flags(0xc0000);
        event.post(Route::Window(w), None);
        Ok(())
    }

    pub(super) fn make_key(
        &self,
        w: WindowRoute,
        context: u32,
        before: &mut Before<'_>,
    ) -> Result<(), TakeoverError> {
        let route = Route::Window(w);
        let at = CgPoint {
            x: w.origin.x - 1.0,
            y: w.origin.y - 1.0,
        };
        let mouse = Mouse {
            button: Button::Left,
            flags: 0,
            state: 1,
            number: 1,
        };
        let down = self.mouse(1, at, mouse, self.source.0)?;
        let up = self.mouse(2, at, Mouse { number: 2, ..mouse }, self.source.0)?;
        for event in [&down, &up] {
            event.field(FIELD_SUBTYPE, 3);
            // SAFETY: both events are live and use the sender's window context.
            unsafe { (w.set_field)(event.0, 52, i64::from(context)) };
        }
        drop(Held::press(down, up, route, Some(at), before)?);
        Ok(())
    }

    pub(super) fn click(
        &self,
        route: Route,
        at: CgPoint,
        opts: &ClickOpts,
        confirmed_window: bool,
        stop: &mut StopCheck<'_>,
        before: &mut Before<'_>,
    ) -> Result<(), TakeoverError> {
        let counts = click_states(opts.count)?;
        if opts.count > 1 && !opts.hold.is_zero() {
            return Err(TakeoverError::failed(
                "a hold cannot be combined with multiple clicks",
            ));
        }
        check_stop(stop)?;
        let _keys = self.hold_keys(route, &opts.keys, opts.modifiers, stop, before)?;
        before(Some(at))?;
        self.position_pointer(route, at, stop)?;
        // The guard checks the top window again just before the press.
        let watched_left_click = confirmed_window
            && matches!(route, Route::Hid)
            && opts.button == Button::Left
            && opts.keys.is_empty()
            && opts.modifiers.is_empty()
            && !opts.opens_menu
            && super::input::watches_synthetic();
        let fast = watched_left_click && opts.count == 1 && opts.hold.is_zero();
        for state in counts {
            let mouse = Mouse {
                button: opts.button,
                flags: modifier_flags(opts.modifiers),
                state,
                number: i64::from(state),
            };
            let held = self.button_press(route, at, mouse, self.source.0, before)?;
            if fast {
                pace(QUICK_CLICK_HOLD, stop)?;
                return wait_for_session(
                    held.finish(),
                    POINTER_SETTLE,
                    super::input::saw_release,
                    stop,
                );
            }
            pace(opts.hold.max(CLICK_HOLD), stop)?;
            if state < opts.count && watched_left_click {
                // Keep the old gap if the Quartz tap misses the first release.
                wait_for_session(held.finish(), CLICK_GAP, super::input::saw_release, stop)?;
            } else {
                drop(held);
                let delay = if state == opts.count { POINTER_SETTLE } else { CLICK_GAP };
                pace(delay, stop)?;
            }
        }
        Ok(())
    }

    pub(super) fn drag(
        &self,
        route: Route,
        path: &[(f64, f64)],
        opts: &DragOpts,
        stop: &mut StopCheck<'_>,
        before: &mut Before<'_>,
    ) -> Result<(), TakeoverError> {
        let [first, rest @ ..] = path else {
            return Err(TakeoverError::failed("a drag requires at least two points"));
        };
        if rest.is_empty() {
            return Err(TakeoverError::failed("a drag requires at least two points"));
        }
        let point = |&(x, y): &(f64, f64)| CgPoint { x, y };
        let distance = |a: CgPoint, b: CgPoint| (b.x - a.x).hypot(b.y - a.y);
        let length: f64 = path
            .windows(2)
            .map(|p| distance(point(&p[0]), point(&p[1])))
            .sum();
        let default_hid = opts.duration.is_zero() && matches!(route, Route::Hid);
        let duration = if opts.duration.is_zero() {
            drag_duration_for_length(length, default_hid)
        } else {
            opts.duration
        };
        let first = point(first);
        // A HID drag needs combined-session state to keep the button down.
        let drag_source = matches!(route, Route::Hid)
            .then(|| Source::new(0))
            .transpose()
            .map_err(TakeoverError::failed)?;
        let route_source = drag_source.as_ref().unwrap_or(&self.source).0;
        let mouse = Mouse {
            button: opts.button,
            flags: modifier_flags(opts.modifiers),
            state: 1,
            number: 1,
        };
        check_stop(stop)?;
        let _keys = self.hold_keys(route, &opts.keys, opts.modifiers, stop, before)?;
        before(Some(first))?;
        self.position_pointer(route, first, stop)?;
        let mut held = self.button_press(route, first, mouse, route_source, before)?;
        pace(CLICK_HOLD, stop)?;
        let mut last_post = default_hid.then(Instant::now);
        let mut check_lead = Duration::ZERO;
        let mut from = first;
        let mut last = first;
        let mut primed = false;
        for to in rest.iter().map(point) {
            let span = distance(from, to);
            if span == 0.0 {
                continue;
            }
            let segment = duration.mul_f64(span / length);
            let steps = (segment.as_secs_f64() / DRAG_TICK.as_secs_f64())
                .ceil()
                .max(1.0) as u32;
            let interval = segment / steps;
            let mut move_button = |at: CgPoint, gap: Option<Duration>, stop: &mut StopCheck<'_>| {
                let deadline = last_post.zip(gap).map(|(post, gap)| post + gap);
                if let Some(gap) = gap {
                    if let Some(deadline) = deadline {
                        // Let the checks and guarded-release bookkeeping count
                        // toward this event's minimum gap, never toward later gaps.
                        pace_until(deadline - check_lead.min(gap), stop)?;
                    } else {
                        pace(gap, stop)?;
                    }
                }
                let checked = default_hid.then(Instant::now);
                before(Some(at))?;
                if let Some(checked) = checked {
                    // Budget conservatively. If the check finishes early,
                    // recheck after the remaining wait, next to the actual post.
                    check_lead = checked.elapsed() / 2;
                    if let Some(deadline) = deadline.filter(|&time| time > Instant::now()) {
                        pace_until(deadline, stop)?;
                        before(Some(at))?;
                    }
                    check_stop(stop)?;
                }
                let event = self.mouse(mouse.kinds().3, at, mouse, route_source)?;
                event.field(FIELD_DELTA_X, (at.x - last.x).round() as i64);
                event.field(FIELD_DELTA_Y, (at.y - last.y).round() as i64);
                if matches!(route, Route::Window(_)) {
                    event.field(FIELD_SUBTYPE, 3);
                }
                event.post(route, Some(at));
                if let Some(post) = &mut last_post {
                    *post = Instant::now();
                }
                held.at = Some(at);
                if let Some(id) = held.registration {
                    super::release_guard::move_release(id, at).map_err(|e| {
                        TakeoverError::failed(format!(
                            "could not update the guarded drag release: {e}"
                        ))
                    })?;
                }
                last = at;
                Ok::<(), TakeoverError>(())
            };
            if !primed && span / f64::from(steps) > 2.0 {
                let scale = 2.0 / span;
                move_button(
                    CgPoint {
                        x: from.x + scale * (to.x - from.x),
                        y: from.y + scale * (to.y - from.y),
                    },
                    None,
                    stop,
                )?;
            }
            primed = true;
            for step in 1..=steps {
                move_button(interpolate(from, to, step, steps), Some(interval), stop)?;
            }
            from = to;
        }
        if default_hid && primed {
            pace(DRAG_DROP_SETTLE, stop)?;
            before(Some(last))?;
        }
        drop(held);
        pace(POINTER_SETTLE, stop)
    }

    pub(super) fn scroll(
        &self,
        route: Route,
        at: CgPoint,
        delta: (f64, f64),
        modifiers: Modifiers,
        stop: &mut StopCheck<'_>,
        before: &mut Before<'_>,
    ) -> Result<(), TakeoverError> {
        let steps = wheel_steps(delta.0, delta.1)?;
        before(Some(at))?;
        self.position_pointer(route, at, stop)?;
        let watched = matches!(route, Route::Hid) && super::input::watches_synthetic();
        for (x, y) in steps {
            before(Some(at))?;
            if matches!(route, Route::Hid)
                && !cursor_position().is_some_and(|cursor| {
                    (cursor.x - at.x).abs() <= 2.0 && (cursor.y - at.y).abs() <= 2.0
                })
            {
                return Err(TakeoverError::new(
                    TakeoverErrorKind::FocusLost,
                    "the pointer left the scroll point; no further wheel events were sent",
                ));
            }
            let timestamp = self.scroll_event(x, y, modifiers)?.post(route, Some(at));
            if watched {
                wait_for_session(timestamp, DRAG_TICK, super::input::saw_scroll, stop)?;
            } else {
                pace(DRAG_TICK, stop)?;
            }
        }
        Ok(())
    }

    fn scroll_event(&self, x: i32, y: i32, modifiers: Modifiers) -> Result<Event, TakeoverError> {
        // SAFETY: the source is valid, unit 0 is pixels, and both axes
        // are supplied in Quartz order (vertical first).
        let raw = unsafe { CGEventCreateScrollWheelEvent2(self.source.0, 0, 2, y, x, 0) };
        let event = Event::new(raw, "scroll wheel")?;
        event.flags(modifier_flags(modifiers) | self.gesture_flags());
        Ok(event)
    }

    fn key_event(&self, code: u16, down: bool, flags: u64) -> Result<Event, TakeoverError> {
        // SAFETY: the private event source is kept alive by `Synth`.
        let event = Event::new(
            unsafe { CGEventCreateKeyboardEvent(self.source.0, code, down) },
            "keyboard",
        )?;
        event.flags(flags);
        Ok(event)
    }

    fn key_pair(&self, code: u16, flags: u64) -> Result<(Event, Event), TakeoverError> {
        Ok((
            self.key_event(code, true, flags)?,
            self.key_event(code, false, flags)?,
        ))
    }

    fn remote_key(
        &self,
        key: Key,
        mods: Modifiers,
        layout: Option<&KeyboardLayout>,
    ) -> Result<(u16, u64), TakeoverError> {
        if let Key::Char(c) = key {
            if self.remote != RemoteScreen::None {
                return layout
                    .and_then(|layout| layout.find(c, mods))
                    .map(|(code, extra)| (code, modifier_flags(mods) | extra))
                    .ok_or_else(|| {
                        TakeoverError::failed(format!(
                            "the current keyboard layout cannot type {c:?} on this remote screen"
                        ))
                    });
            }
        }
        mapped_key(key, mods, layout)
            .ok_or_else(|| TakeoverError::failed(format!("no key code for {key}")))
    }

    fn screen_sharing_modifiers(&self, route: Route, flags: u64) -> Result<(), TakeoverError> {
        if self.remote != RemoteScreen::ScreenSharing || matches!(route, Route::Hid) {
            return Ok(());
        }
        let mods = FLAG_SHIFT | FLAG_CONTROL | FLAG_ALTERNATE | FLAG_COMMAND;
        // SAFETY: 1 queries flags from the hardware HID state.
        if flags & mods != 0 || unsafe { CGEventSourceFlagsState(1) } & (mods | (1 << 16)) != 0 {
            return Err(TakeoverError::new(
                TakeoverErrorKind::BackgroundUnavailable,
                "Screen Sharing reads physical modifiers and Caps Lock; this key needs takeover",
            ));
        }
        Ok(())
    }

    fn hold_keys(
        &self,
        route: Route,
        keys: &[Key],
        modifiers: Modifiers,
        stop: &mut StopCheck<'_>,
        before: &mut Before<'_>,
    ) -> Result<HeldKeys, TakeoverError> {
        let mut held = HeldKeys(Vec::new());
        if keys.is_empty() {
            return Ok(held);
        }
        let layout = read_layout(keys.iter().copied())?;
        let mut pairs = Vec::with_capacity(keys.len());
        for &key in keys {
            let (code, flags) = self.remote_key(key, modifiers, layout.as_ref())?;
            self.screen_sharing_modifiers(route, flags)?;
            pairs.push((self.key_pair(code, flags)?, flags));
        }
        held.0.reserve_exact(pairs.len());
        for ((down, up), flags) in pairs {
            check_stop(stop)?;
            self.screen_sharing_modifiers(route, flags)?;
            held.0.push(Held::press(down, up, route, None, before)?);
        }
        Ok(held)
    }

    pub(super) fn press_many(
        &self,
        route: Route,
        combos: &[KeyCombo],
        hold: Duration,
        stop: &mut StopCheck<'_>,
        before: &mut Before<'_>,
    ) -> Result<(), TakeoverError> {
        let layout = read_layout(combos.iter().map(|combo| combo.key))?;
        let mut events = Vec::with_capacity(combos.len());
        for combo in combos {
            let (code, flags) = self.remote_key(combo.key, combo.modifiers, layout.as_ref())?;
            self.screen_sharing_modifiers(route, flags)?;
            if !events.iter().any(|&(known, _, _)| known == code) {
                events.push((code, flags, self.key_pair(code, flags)?));
            }
        }
        let mut held = HeldKeys(Vec::with_capacity(events.len()));
        for (_, flags, (down, up)) in events {
            check_stop(stop)?;
            self.screen_sharing_modifiers(route, flags)?;
            held.0.push(Held::press(down, up, route, None, before)?);
        }
        pace(hold.max(KEY_HOLD), stop)?;
        drop(held);
        pace(TYPE_PACE, stop)
    }

    fn gesture_flags(&self) -> u64 {
        self.gesture.iter().fold(0, |flags, event| match event {
            GestureHeld::Key(_, mask, _) => flags | mask,
            GestureHeld::Button(_, _) => flags,
        })
    }

    pub(super) fn gesture_key(
        &mut self,
        key: GestureKey,
        down: bool,
        before: &mut Before<'_>,
    ) -> Result<(), TakeoverError> {
        if !down {
            if let Some(index) = self.gesture.iter().position(|held| matches!(held, GestureHeld::Key(name, _, _) if *name == key)) {
                self.gesture_lift(index);
            }
            return Ok(());
        }
        let (modifier, ordinary) = key.parts();
        let mask = modifier_flags(modifier);
        let flags = self.gesture_flags() | mask;
        let (press, release) = if let Some(key) = ordinary {
            let layout = read_layout(std::iter::once(key))?;
            let (code, mapped) = self.remote_key(key, Modifiers::default(), layout.as_ref())?;
            self.key_pair(code, mapped | flags)?
        } else {
            let code = if modifier.shift { 56 } else if modifier.ctrl { 59 } else if modifier.alt { 58 } else { 55 };
            let press = self.key_event(code, true, flags)?;
            let release = self.key_event(code, false, flags & !mask)?;
            // SAFETY: flagsChanged is the Quartz key event for modifier transitions.
            unsafe {
                CGEventSetType(press.0, 12);
                CGEventSetType(release.0, 12);
            }
            (press, release)
        };
        if release.physical_input_held() {
            return Err(TakeoverError::failed("the user is already holding that key"));
        }
        let held = Held::press(press, release, Route::Hid, None, before)?;
        self.gesture.push(GestureHeld::Key(key, mask, held));
        Ok(())
    }

    pub(super) fn gesture_button(
        &mut self,
        button: Button,
        down: bool,
        at: Option<CgPoint>,
        before: &mut Before<'_>,
    ) -> Result<(), TakeoverError> {
        if !down {
            if let Some(index) = self.gesture.iter().position(|held| matches!(held, GestureHeld::Button(mouse, _) if mouse.button == button)) {
                self.gesture_lift(index);
            }
            return Ok(());
        }
        let at = at.ok_or_else(|| TakeoverError::failed("the pointer position could not be verified"))?;
        // SAFETY: 1 queries the hardware HID state; these are Quartz button numbers.
        let code = match button { Button::Left => 0, Button::Right => 1, Button::Middle => 2 };
        if unsafe { CGEventSourceButtonState(1, code) } {
            return Err(TakeoverError::failed("the user is already holding that button"));
        }
        if self.gesture_source.is_none() {
            self.gesture_source = Some(Source::new(0).map_err(TakeoverError::failed)?);
        }
        let source = self.gesture_source.as_ref().expect("gesture source").0;
        let mouse = Mouse { button, flags: self.gesture_flags(), state: 1, number: i64::from(match button {
            Button::Left => 1,
            Button::Right => 2,
            Button::Middle => 3,
        }) };
        let held = self.button_press(Route::Hid, at, mouse, source, before)?;
        self.gesture.push(GestureHeld::Button(mouse, held));
        Ok(())
    }

    pub(super) fn gesture_move(
        &mut self,
        at: CgPoint,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        check_stop(stop)?;
        let flags = self.gesture_flags();
        let mut dragged = false;
        for index in 0..self.gesture.len() {
            let GestureHeld::Button(mut mouse, ref held) = self.gesture[index] else { continue; };
            let previous = held.at.unwrap_or(at);
            mouse.flags = flags;
            let source = self.gesture_source.as_ref().expect("gesture source").0;
            let event = self.mouse(mouse.kinds().3, at, mouse, source)?;
            event.field(FIELD_DELTA_X, (at.x - previous.x).round() as i64);
            event.field(FIELD_DELTA_Y, (at.y - previous.y).round() as i64);
            if let GestureHeld::Button(_, held) = &mut self.gesture[index] {
                if let Some(id) = held.registration {
                    super::release_guard::move_release(id, at).map_err(|err| {
                        TakeoverError::failed(format!("could not guard the new gesture point: {err}"))
                    })?;
                }
                held.at = Some(at);
            }
            event.post(Route::Hid, Some(at));
            dragged = true;
        }
        if !dragged {
            let mouse = Mouse { button: Button::Left, flags, state: 0, number: 0 };
            self.mouse(MOUSE_MOVED, at, mouse, self.source.0)?.post(Route::Hid, Some(at));
        }
        wait_for_pointer(at, stop)
    }

    fn gesture_lift(&mut self, index: usize) {
        let mut held = match self.gesture.remove(index) {
            GestureHeld::Button(_, held) | GestureHeld::Key(_, _, held) => held,
        };
        if let Some(event) = &held.release {
            event.flags(self.gesture_flags());
        }
        held.release();
    }

    pub(super) fn gesture_release(&mut self) {
        while let Some(index) = self.gesture.len().checked_sub(1) {
            self.gesture_lift(index);
        }
        self.gesture_source = None;
    }

    pub(super) fn press(
        &self,
        route: Route,
        combo: &KeyCombo,
        hold: Duration,
        stop: &mut StopCheck<'_>,
        before: &mut Before<'_>,
    ) -> Result<(), TakeoverError> {
        let layout = read_layout(std::iter::once(combo.key))?;
        let (code, flags) = self.remote_key(combo.key, combo.modifiers, layout.as_ref())?;
        self.screen_sharing_modifiers(route, flags)?;
        let (down, up) = self.key_pair(code, flags)?;
        check_stop(stop)?;
        let held = Held::press(down, up, route, None, before)?;
        let minimum = if self.remote == RemoteScreen::Mirroring {
            Duration::from_millis(35)
        } else {
            KEY_HOLD
        };
        pace(hold.max(minimum), stop)?;
        drop(held);
        pace(TYPE_PACE, stop)
    }

    pub(super) fn type_text(
        &self,
        route: Route,
        text: &str,
        before: &mut Before<'_>,
    ) -> Result<(), TakeoverError> {
        if self.remote != RemoteScreen::None {
            let layout = KeyboardLayout::read().map_err(TakeoverError::failed)?;
            let mut keys = Vec::new();
            for c in text.chars() {
                let key = match c {
                    '\r' | '\n' => Key::Return,
                    '\t' => Key::Tab,
                    ' ' => Key::Space,
                    c => Key::Char(c),
                };
                let (code, flags) = self.remote_key(key, Modifiers::default(), layout.as_ref())?;
                self.screen_sharing_modifiers(route, flags)?;
                keys.push((code, flags));
            }
            for (index, (code, flags)) in keys.into_iter().enumerate() {
                self.screen_sharing_modifiers(route, flags).map_err(|e| {
                    if index == 0 {
                        e
                    } else {
                        TakeoverError::failed(format!("some remote text was sent; {}", e.message))
                    }
                })?;
                let (down, up) = self.key_pair(code, flags)?;
                let held = Held::press(down, up, route, None, before)?;
                let delay = if self.remote == RemoteScreen::Mirroring {
                    Duration::from_millis(35)
                } else {
                    KEY_HOLD
                };
                thread::sleep(delay);
                drop(held);
                thread::sleep(delay);
            }
            return Ok(());
        }
        for character in text.chars() {
            let (code, unicode) = match character {
                '\r' | '\n' => (36, false),
                '\t' => (48, false),
                ' ' => (49, true),
                _ => (0, true),
            };
            let (down, up) = self.key_pair(code, 0)?;
            if unicode {
                let mut buffer = [0u16; 2];
                let units = character.encode_utf16(&mut buffer);
                for event in [&down, &up] {
                    // SAFETY: both events and initialized UTF-16 units are live.
                    unsafe {
                        CGEventKeyboardSetUnicodeString(event.0, units.len(), units.as_ptr())
                    };
                }
            }
            let held = Held::press(down, up, route, None, before)?;
            // A Unicode payload needs no physical-key settling period.
            let pace = if code == 0 && matches!(route, Route::Hid) {
                UNICODE_PACE
            } else {
                TYPE_PACE
            };
            thread::sleep(pace);
            drop(held);
            thread::sleep(pace);
        }
        Ok(())
    }
}

fn read_layout(keys: impl Iterator<Item = Key>) -> Result<Option<KeyboardLayout>, TakeoverError> {
    if keys.into_iter().any(|key| matches!(key, Key::Char(_))) {
        KeyboardLayout::read().map_err(TakeoverError::failed)
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_events_are_recognized_by_their_mark_or_their_source_process() {
        assert!(is_synthetic(SYNTHETIC_MARK, 0, 100));
        assert!(is_synthetic(0, 100, 100));
        assert!(is_synthetic(SYNTHETIC_MARK, 100, 100));
        assert!(!is_synthetic(0, 0, 100), "a key from the keyboard");
        assert!(!is_synthetic(0, 555, 100), "an event of another process");
        assert!(!is_synthetic(7, 0, 100));
    }

    #[test]
    fn every_key_of_the_vocabulary_has_a_distinct_key_code() {
        let mut codes = std::collections::HashSet::new();
        let mut keys = vec![
            Key::Return,
            Key::Escape,
            Key::Tab,
            Key::Space,
            Key::Backspace,
            Key::ForwardDelete,
            Key::Left,
            Key::Right,
            Key::Up,
            Key::Down,
            Key::Home,
            Key::End,
            Key::PageUp,
            Key::PageDown,
        ];
        keys.extend((1..=20).map(Key::F));
        keys.extend(
            "abcdefghijklmnopqrstuvwxyz0123456789`-=[]\\;',./"
                .chars()
                .map(Key::Char),
        );
        for key in keys {
            let (code, _) = keycode(key).unwrap_or_else(|| panic!("no key code for {key}"));
            assert!(codes.insert(code), "{key} reuses key code {code}");
        }
        assert_eq!(keycode(Key::Char('é')), None);
        assert_eq!(keycode(Key::F(21)), None);
    }

    #[test]
    fn well_known_key_codes() {
        assert_eq!(keycode(Key::Return), Some((36, 0)));
        assert_eq!(keycode(Key::Escape), Some((53, 0)));
        assert_eq!(keycode(Key::Char('a')), Some((0, 0)));
        assert_eq!(keycode(Key::Char('g')), Some((5, 0)));
        assert_eq!(keycode(Key::Char('z')), Some((6, 0)));
        assert_eq!(keycode(Key::Space), Some((49, 0)));
        assert_eq!(keycode(Key::Left).map(|k| k.0), Some(123));
        assert_ne!(keycode(Key::Left).unwrap().1 & FLAG_NUMERIC_PAD, 0);
        assert_eq!(keycode(Key::F(5)).map(|k| k.0), Some(96));
    }

    #[test]
    fn modifiers_become_flags() {
        let combo = KeyCombo::parse("cmd+shift+g").unwrap();
        assert_eq!(modifier_flags(combo.modifiers), FLAG_COMMAND | FLAG_SHIFT);
        let all = KeyCombo::parse("ctrl+alt+cmd+shift+a").unwrap();
        assert_eq!(
            modifier_flags(all.modifiers),
            FLAG_CONTROL | FLAG_ALTERNATE | FLAG_COMMAND | FLAG_SHIFT
        );
        assert_eq!(modifier_flags(Modifiers::default()), 0);
    }

    #[test]
    fn wheel_event_keeps_gesture_modifiers() {
        let mut synth = Synth::new().expect("event source");
        let shift = GestureKey::parse("shift").unwrap();
        synth.gesture.push(GestureHeld::Key(shift, FLAG_SHIFT, Held {
            release: None, route: Route::Hid, at: None, registration: None,
        }));
        let scroll = synth.scroll_event(0, 2, Modifiers { ctrl: true, ..Modifiers::default() }).unwrap();
        // SAFETY: the event is local and was never posted.
        assert_eq!(unsafe { CGEventGetFlags(scroll.0) }, FLAG_SHIFT | FLAG_CONTROL);
        synth.gesture.clear();
        let scroll = synth.scroll_event(0, 2, Modifiers::default()).unwrap();
        // SAFETY: the event is local and was never posted.
        assert_eq!(unsafe { CGEventGetFlags(scroll.0) }, 0);
    }

    #[test]
    fn displays_may_have_negative_coordinates() {
        let rect = |x, y, w, h| CgRect {
            origin: CgPoint { x, y },
            size: CgSize {
                width: w,
                height: h,
            },
        };
        // A main display with another one above it and one to the right.
        let displays = [
            rect(0.0, 0.0, 1728.0, 1117.0),
            rect(-192.0, -1080.0, 1920.0, 1080.0),
            rect(1728.0, -708.0, 2560.0, 1440.0),
        ];
        assert!(on_a_display(&displays, 10.0, 10.0));
        assert!(on_a_display(&displays, -100.0, -500.0));
        assert!(on_a_display(&displays, 3000.0, -300.0));
        assert!(!on_a_display(&displays, -300.0, 10.0));
        assert!(!on_a_display(&displays, 1727.9, -1081.0));
        assert!(!on_a_display(&[], 0.0, 0.0));
    }

    #[test]
    fn double_and_triple_click_keep_the_same_state_on_each_press_and_release() {
        assert_eq!(click_states(1).unwrap().collect::<Vec<_>>(), [1]);
        assert_eq!(click_states(3).unwrap().collect::<Vec<_>>(), [1, 2, 3]);
        assert!(click_states(0).is_err());
        assert!(click_states(4).is_err());
    }

    #[test]
    fn a_session_receipt_does_not_override_user_intervention() {
        let error = wait_for_session(42, Duration::ZERO, |stamp| stamp == 42, &mut || true)
            .unwrap_err();
        assert_eq!(error.kind, TakeoverErrorKind::Stopped);
    }

    #[test]
    fn wheel_steps_keep_both_axes_and_never_lose_small_deltas() {
        let steps: Vec<_> = wheel_steps(0.3, -121.0).unwrap().collect();
        assert_eq!(steps, [(0, 24), (0, 24), (0, 24), (0, 24), (-1, 25)]);
        let large: Vec<_> = wheel_steps(0.0, 10_001.0).unwrap().collect();
        assert_eq!(large.len(), 40);
        assert_eq!(large.iter().map(|&(_, y)| y).sum::<i32>(), -10_001);
        assert!(wheel_steps(f64::INFINITY, 0.0).is_err());
    }

    #[test]
    fn interpolation_does_not_skip_waypoints_or_round_off_the_release() {
        let start = CgPoint { x: -5.0, y: 4.0 };
        let corner = CgPoint { x: 5.0, y: 4.0 };
        let end = CgPoint { x: 5.0, y: 13.0 };
        assert_eq!(interpolate(start, corner, 1, 2), CgPoint { x: 0.0, y: 4.0 });
        assert_eq!(interpolate(start, corner, 2, 2), corner);
        assert_eq!(interpolate(corner, end, 1, 2), CgPoint { x: 5.0, y: 8.5 });
        assert_eq!(interpolate(corner, end, 2, 2), end);
    }

    #[test]
    fn events_can_be_built_and_carry_the_mark_without_being_posted() {
        let synth = Synth::new().expect("an event source");
        let event = synth.key_event(0, true, FLAG_COMMAND).expect("a key event");
        // SAFETY: the event is valid and owned here; it is released, never posted.
        unsafe {
            CGEventSetIntegerValueField(event.0, FIELD_SOURCE_USER_DATA, SYNTHETIC_MARK);
            #[link(name = "ApplicationServices", kind = "framework")]
            extern "C" {
                fn CGEventGetIntegerValueField(event: CgEventRef, field: u32) -> i64;
                fn CGEventGetFlags(event: CgEventRef) -> u64;
            }
            assert_eq!(
                CGEventGetIntegerValueField(event.0, FIELD_SOURCE_USER_DATA),
                SYNTHETIC_MARK
            );
            assert_eq!(CGEventGetFlags(event.0) & FLAG_COMMAND, FLAG_COMMAND);
        }
    }
}
