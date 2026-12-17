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
use std::time::Duration;

use core_foundation_sys::base::CFRelease;

use crate::keys::{Key, KeyCombo, Modifiers};

pub type CgEventRef = *mut c_void;
type CgEventSourceRef = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CgPoint {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CgSize {
    pub width: f64,
    pub height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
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
    fn CGEventKeyboardSetUnicodeString(event: CgEventRef, length: usize, string: *const u16);
    fn CGEventSetFlags(event: CgEventRef, flags: u64);
    fn CGEventSetIntegerValueField(event: CgEventRef, field: u32, value: i64);
    fn CGEventGetLocation(event: CgEventRef) -> CgPoint;
    fn CGEventPost(tap: u32, event: CgEventRef);
    fn CGPreflightPostEventAccess() -> bool;
    fn CGGetActiveDisplayList(max: u32, active: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayBounds(display: u32) -> CgRect;
}

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

/// `kCGEventSourceStatePrivate`.
const SOURCE_STATE_PRIVATE: i32 = -1;
/// `kCGHIDEventTap`.
const HID_EVENT_TAP: u32 = 0;

const MOUSE_MOVED: u32 = 5;
const LEFT_MOUSE_DOWN: u32 = 1;
const LEFT_MOUSE_UP: u32 = 2;
const LEFT_BUTTON: u32 = 0;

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
const CLICK_SETTLE: Duration = Duration::from_millis(20);
const CLICK_HOLD: Duration = Duration::from_millis(30);
/// Pause between two keys of a typed text.
const TYPE_PACE: Duration = Duration::from_millis(3);

/// Whether this process may post events (it has the Accessibility permission).
pub fn post_access_granted() -> bool {
    // SAFETY: plain permission query; it does not prompt.
    unsafe { CGPreflightPostEventAccess() }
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

/// Posts synthetic events. Owns the private event source they come from.
pub struct Synth {
    source: CgEventSourceRef,
}

// SAFETY: an event source is a plain CF object used by one thread at a time;
// a `Synth` is only ever used through `&mut` by the run that owns it.
unsafe impl Send for Synth {}

impl Synth {
    pub fn new() -> Result<Synth, String> {
        // SAFETY: plain call; a null result is handled.
        let source = unsafe { CGEventSourceCreate(SOURCE_STATE_PRIVATE) };
        if source.is_null() {
            return Err("cannot create an event source for synthetic input".to_string());
        }
        Ok(Synth { source })
    }

    /// Marks an event as this server's, posts it and releases it.
    ///
    /// # Safety
    /// `event` must be a valid event that the caller owns.
    unsafe fn post(&self, event: CgEventRef) {
        CGEventSetIntegerValueField(event, FIELD_SOURCE_USER_DATA, SYNTHETIC_MARK);
        CGEventPost(HID_EVENT_TAP, event);
        CFRelease(event.cast());
    }

    fn mouse(&self, kind: u32, at: CgPoint) -> Result<CgEventRef, String> {
        // SAFETY: valid source; a null result is handled.
        let event = unsafe { CGEventCreateMouseEvent(self.source, kind, at, LEFT_BUTTON) };
        if event.is_null() {
            Err("cannot create a pointer event".to_string())
        } else {
            Ok(event)
        }
    }

    /// Moves the pointer.
    pub fn move_to(&self, at: CgPoint) -> Result<(), String> {
        let event = self.mouse(MOUSE_MOVED, at)?;
        // SAFETY: the event is valid and owned here.
        unsafe { self.post(event) };
        Ok(())
    }

    /// Moves the pointer to `at` and clicks the left button once.
    pub fn click(&self, at: CgPoint) -> Result<(), String> {
        self.move_to(at)?;
        thread::sleep(CLICK_SETTLE);
        for (kind, pause) in [(LEFT_MOUSE_DOWN, CLICK_HOLD), (LEFT_MOUSE_UP, CLICK_SETTLE)] {
            let event = self.mouse(kind, at)?;
            // SAFETY: the event is valid and owned here.
            unsafe {
                CGEventSetIntegerValueField(event, FIELD_CLICK_STATE, 1);
                self.post(event);
            }
            thread::sleep(pause);
        }
        Ok(())
    }

    fn key_event(&self, code: u16, down: bool, flags: u64) -> Result<CgEventRef, String> {
        // SAFETY: valid source; a null result is handled.
        let event = unsafe { CGEventCreateKeyboardEvent(self.source, code, down) };
        if event.is_null() {
            return Err("cannot create a keyboard event".to_string());
        }
        // SAFETY: the event is valid.
        unsafe { CGEventSetFlags(event, flags) };
        Ok(event)
    }

    /// Presses a key combination: the modifiers ride on the flags of the key's
    /// down and up events.
    pub fn press(&self, combo: &KeyCombo) -> Result<(), String> {
        let (code, extra) = keycode(combo.key)
            .ok_or_else(|| format!("the key {} has no key code on this platform", combo.key))?;
        let flags = modifier_flags(combo.modifiers) | extra;
        for down in [true, false] {
            let event = self.key_event(code, down, flags)?;
            // SAFETY: the event is valid and owned here.
            unsafe { self.post(event) };
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    /// Types one character: as Return or Tab for those, otherwise as a key event
    /// that carries the character itself, which works for any layout and script.
    fn type_char(&self, c: char) -> Result<(), String> {
        match c {
            '\n' => return self.press(&KeyCombo::parse("return").expect("return is a key")),
            '\t' => return self.press(&KeyCombo::parse("tab").expect("tab is a key")),
            _ => {}
        }
        let mut buffer = [0u16; 2];
        let units = c.encode_utf16(&mut buffer);
        for down in [true, false] {
            let event = self.key_event(0, down, 0)?;
            // SAFETY: the event is valid and owned here; `units` outlives the call.
            unsafe {
                CGEventKeyboardSetUnicodeString(event, units.len(), units.as_ptr());
                self.post(event);
            }
        }
        thread::sleep(TYPE_PACE);
        Ok(())
    }

    pub fn type_text(&self, text: &str) -> Result<(), String> {
        text.chars().try_for_each(|c| self.type_char(c))
    }
}

impl Drop for Synth {
    fn drop(&mut self) {
        // SAFETY: balances the create call; the source is not used afterwards.
        unsafe { CFRelease(self.source.cast()) };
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
    fn events_can_be_built_and_carry_the_mark_without_being_posted() {
        let synth = Synth::new().expect("an event source");
        let event = synth.key_event(0, true, FLAG_COMMAND).expect("a key event");
        // SAFETY: the event is valid and owned here; it is released, never posted.
        unsafe {
            CGEventSetIntegerValueField(event, FIELD_SOURCE_USER_DATA, SYNTHETIC_MARK);
            #[link(name = "ApplicationServices", kind = "framework")]
            extern "C" {
                fn CGEventGetIntegerValueField(event: CgEventRef, field: u32) -> i64;
                fn CGEventGetFlags(event: CgEventRef) -> u64;
            }
            assert_eq!(
                CGEventGetIntegerValueField(event, FIELD_SOURCE_USER_DATA),
                SYNTHETIC_MARK
            );
            assert_eq!(CGEventGetFlags(event) & FLAG_COMMAND, FLAG_COMMAND);
            CFRelease(event.cast());
        }
    }
}
