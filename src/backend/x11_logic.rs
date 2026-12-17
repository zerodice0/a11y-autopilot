//! The parts of the X11 takeover that need no X server: which kind of session
//! this is, key names to keysyms, finding a key code in the keyboard mapping and
//! picking the X window of an accessible window.
//!
//! They are plain functions of their arguments, so they are tested on any host.
//! The Linux backend (`linux/x11.rs`) puts them to work.

use super::takeover::Rect;
use crate::keys::Key;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionKind {
    /// An X11 display is reachable and no Wayland compositor is in the way.
    X11,
    /// A Wayland session: its compositor accepts no synthetic input from here,
    /// and XTest only reaches X clients under XWayland.
    Wayland,
    /// Neither a Wayland nor an X11 display is set.
    Headless,
}

/// The kind of session from the environment variables `WAYLAND_DISPLAY` and
/// `DISPLAY`. Empty values count as unset. A set `WAYLAND_DISPLAY` wins: under a
/// Wayland compositor `DISPLAY` only names XWayland.
pub fn session_kind_from(wayland_display: Option<&str>, display: Option<&str>) -> SessionKind {
    let set = |v: Option<&str>| v.is_some_and(|s| !s.trim().is_empty());
    if set(wayland_display) {
        SessionKind::Wayland
    } else if set(display) {
        SessionKind::X11
    } else {
        SessionKind::Headless
    }
}

pub fn session_kind() -> SessionKind {
    session_kind_from(
        std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
        std::env::var("DISPLAY").ok().as_deref(),
    )
}

pub const KEYSYM_SHIFT_L: u32 = 0xffe1;
pub const KEYSYM_CONTROL_L: u32 = 0xffe3;
pub const KEYSYM_ALT_L: u32 = 0xffe9;
pub const KEYSYM_SUPER_L: u32 = 0xffeb;
pub const KEYSYM_RETURN: u32 = 0xff0d;
pub const KEYSYM_TAB: u32 = 0xff09;
pub const KEYSYM_SPACE: u32 = 0x0020;

/// The keysym of a key of the shared vocabulary.
pub fn keysym(key: Key) -> u32 {
    match key {
        // Latin-1 keysyms are their code points; every key of the vocabulary is ASCII.
        Key::Char(c) => c as u32,
        Key::Return => KEYSYM_RETURN,
        Key::Escape => 0xff1b,
        Key::Tab => KEYSYM_TAB,
        Key::Space => KEYSYM_SPACE,
        Key::Backspace => 0xff08,
        Key::ForwardDelete => 0xffff,
        Key::Left => 0xff51,
        Key::Up => 0xff52,
        Key::Right => 0xff53,
        Key::Down => 0xff54,
        Key::Home => 0xff50,
        Key::End => 0xff57,
        Key::PageUp => 0xff55,
        Key::PageDown => 0xff56,
        Key::F(n) => 0xffbd + u32::from(n),
    }
}

/// The keysym that types a character: the character's code point for Latin-1,
/// the Unicode keysym range otherwise.
pub fn char_keysym(c: char) -> u32 {
    let cp = c as u32;
    if (0x20..=0x7e).contains(&cp) || (0xa0..=0xff).contains(&cp) {
        cp
    } else {
        0x0100_0000 | cp
    }
}

/// The keyboard mapping of the X server: the keysyms of every key code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyMap {
    pub min_keycode: u8,
    pub keysyms_per_keycode: usize,
    /// `keysyms_per_keycode` keysyms for each key code from `min_keycode` on;
    /// 0 is no symbol.
    pub keysyms: Vec<u32>,
}

/// How a keysym is typed: the key code and whether Shift is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyStroke {
    pub keycode: u8,
    pub shift: bool,
}

impl KeyMap {
    fn rows(&self) -> impl Iterator<Item = (u8, &[u32])> {
        self.keysyms
            .chunks(self.keysyms_per_keycode.max(1))
            .enumerate()
            .map(|(i, row)| (self.min_keycode.wrapping_add(i as u8), row))
    }

    /// The key that types `keysym`: unshifted if any key does, else shifted.
    pub fn lookup(&self, keysym: u32) -> Option<KeyStroke> {
        if keysym == 0 {
            return None;
        }
        let unshifted = self
            .rows()
            .find(|(_, row)| row.first() == Some(&keysym))
            .map(|(keycode, _)| KeyStroke {
                keycode,
                shift: false,
            });
        unshifted.or_else(|| {
            self.rows()
                .find(|(_, row)| row.get(1) == Some(&keysym))
                .map(|(keycode, _)| KeyStroke {
                    keycode,
                    shift: true,
                })
        })
    }

    /// A key code that has no symbol at all, to borrow for a character the layout
    /// cannot type. The highest one, as it is the least likely to matter.
    pub fn unused_keycode(&self) -> Option<u8> {
        self.rows()
            .filter(|(_, row)| row.iter().all(|&s| s == 0))
            .map(|(keycode, _)| keycode)
            .last()
    }
}

/// An X window that may be the one of an accessible window.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowCandidate {
    pub id: u32,
    /// `_NET_WM_PID`, when the window says.
    pub pid: Option<u32>,
    pub title: String,
    /// Where the window is, in screen coordinates.
    pub rect: Option<Rect>,
}

fn distance(a: &Rect, b: &Rect) -> f64 {
    (a.x - b.x).abs() + (a.y - b.y).abs() + (a.width - b.width).abs() + (a.height - b.height).abs()
}

/// Picks the X window of an accessible window of process `pid` with `title`
/// and, when known, the screen `rect` the accessibility API reports for it.
///
/// Windows of that process come first; where several remain, the one with the
/// same title, then the one closest in position and size.
pub fn pick_window(
    candidates: &[WindowCandidate],
    pid: u32,
    title: &str,
    rect: Option<&Rect>,
) -> Option<u32> {
    let of_process: Vec<&WindowCandidate> =
        candidates.iter().filter(|c| c.pid == Some(pid)).collect();
    // Windows that do not name their process are only considered when none does.
    let pool: Vec<&WindowCandidate> = if of_process.is_empty() {
        candidates.iter().filter(|c| c.pid.is_none()).collect()
    } else {
        of_process
    };
    let same_title: Vec<&WindowCandidate> = pool
        .iter()
        .copied()
        .filter(|c| !title.is_empty() && c.title == title)
        .collect();
    let finalists = if same_title.is_empty() {
        pool
    } else {
        same_title
    };
    match (finalists.as_slice(), rect) {
        ([], _) => None,
        ([only], _) => Some(only.id),
        (many, Some(rect)) => many
            .iter()
            .filter_map(|c| c.rect.as_ref().map(|r| (c.id, distance(r, rect))))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(id, _)| id)
            .or_else(|| many.first().map(|c| c.id)),
        (many, None) => many.first().map(|c| c.id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wayland_display_wins_over_xwayland() {
        assert_eq!(
            session_kind_from(Some("wayland-0"), Some(":0")),
            SessionKind::Wayland
        );
        assert_eq!(
            session_kind_from(Some("wayland-0"), None),
            SessionKind::Wayland
        );
        assert_eq!(session_kind_from(None, Some(":99")), SessionKind::X11);
        assert_eq!(session_kind_from(Some(""), Some(":0")), SessionKind::X11);
        assert_eq!(session_kind_from(Some("  "), Some(":0")), SessionKind::X11);
        assert_eq!(session_kind_from(None, None), SessionKind::Headless);
        assert_eq!(session_kind_from(Some(""), Some("")), SessionKind::Headless);
    }

    #[test]
    fn keysyms_follow_the_x11_names() {
        assert_eq!(keysym(Key::Char('a')), 0x61);
        assert_eq!(keysym(Key::Char('7')), 0x37);
        assert_eq!(keysym(Key::Char('`')), 0x60);
        assert_eq!(keysym(Key::Return), 0xff0d);
        assert_eq!(keysym(Key::Escape), 0xff1b);
        assert_eq!(keysym(Key::Backspace), 0xff08);
        assert_eq!(keysym(Key::ForwardDelete), 0xffff);
        assert_eq!(keysym(Key::Left), 0xff51);
        assert_eq!(keysym(Key::Down), 0xff54);
        assert_eq!(keysym(Key::PageUp), 0xff55);
        assert_eq!(keysym(Key::PageDown), 0xff56);
        assert_eq!(keysym(Key::F(1)), 0xffbe);
        assert_eq!(keysym(Key::F(12)), 0xffc9);
        assert_eq!(keysym(Key::F(20)), 0xffd1);
        assert_eq!(keysym(Key::Space), 0x20);
    }

    #[test]
    fn characters_become_latin1_or_unicode_keysyms() {
        assert_eq!(char_keysym('a'), 0x61);
        assert_eq!(char_keysym('~'), 0x7e);
        assert_eq!(char_keysym('é'), 0xe9);
        assert_eq!(char_keysym('한'), 0x0100_0000 | 0xd55c);
        assert_eq!(char_keysym('😀'), 0x0100_0000 | 0x1f600);
        // The range between DEL and the first Latin-1 symbol is not a keysym of its own.
        assert_eq!(char_keysym('\u{7f}'), 0x0100_007f);
    }

    fn map() -> KeyMap {
        // Keys 8..=13 with two columns (unshifted, shifted); 11 has nothing, 13 has nothing.
        KeyMap {
            min_keycode: 8,
            keysyms_per_keycode: 2,
            keysyms: vec![
                0x61, 0x41, // 8: a A
                0x62, 0x42, // 9: b B
                0x31, 0x21, // 10: 1 !
                0, 0, // 11: unused
                0xff0d, 0, // 12: Return
                0, 0, // 13: unused
            ],
        }
    }

    #[test]
    fn a_keysym_is_found_unshifted_before_shifted() {
        let m = map();
        assert_eq!(
            m.lookup(0x61),
            Some(KeyStroke {
                keycode: 8,
                shift: false
            })
        );
        assert_eq!(
            m.lookup(0x41),
            Some(KeyStroke {
                keycode: 8,
                shift: true
            })
        );
        assert_eq!(
            m.lookup(0x21),
            Some(KeyStroke {
                keycode: 10,
                shift: true
            })
        );
        assert_eq!(
            m.lookup(0xff0d),
            Some(KeyStroke {
                keycode: 12,
                shift: false
            })
        );
        assert_eq!(m.lookup(0x63), None);
        assert_eq!(m.lookup(0), None, "no symbol is not a key");
        // A symbol on an unshifted column wins over the same symbol on a shifted one.
        let both = KeyMap {
            min_keycode: 8,
            keysyms_per_keycode: 2,
            keysyms: vec![0x41, 0x61, 0x61, 0x41],
        };
        assert_eq!(
            both.lookup(0x61),
            Some(KeyStroke {
                keycode: 9,
                shift: false
            })
        );
    }

    #[test]
    fn the_highest_unused_key_code_is_borrowed_for_other_characters() {
        let m = map();
        assert_eq!(m.unused_keycode(), Some(13));
        let full = KeyMap {
            min_keycode: 8,
            keysyms_per_keycode: 2,
            keysyms: vec![1, 2, 3, 4],
        };
        assert_eq!(full.unused_keycode(), None);
        let empty = KeyMap {
            min_keycode: 8,
            keysyms_per_keycode: 0,
            keysyms: vec![],
        };
        assert_eq!(empty.lookup(0x61), None);
        assert_eq!(empty.unused_keycode(), None);
    }

    fn candidate(id: u32, pid: Option<u32>, title: &str, rect: Option<Rect>) -> WindowCandidate {
        WindowCandidate {
            id,
            pid,
            title: title.into(),
            rect,
        }
    }

    #[test]
    fn the_window_of_the_process_with_the_same_title_is_picked() {
        let c = [
            candidate(1, Some(10), "Other", None),
            candidate(2, Some(20), "Fixture", None),
            candidate(3, Some(20), "Dialog", None),
            candidate(4, Some(30), "Fixture", None),
        ];
        assert_eq!(pick_window(&c, 20, "Fixture", None), Some(2));
        assert_eq!(pick_window(&c, 20, "Dialog", None), Some(3));
        // No window of that title: the process's first window.
        assert_eq!(pick_window(&c, 20, "Renamed", None), Some(2));
        assert_eq!(pick_window(&c, 99, "Fixture", None), None);
    }

    #[test]
    fn ties_are_broken_by_position_and_size() {
        let r = |x, y, w, h| Some(Rect::new(x, y, w, h));
        let c = [
            candidate(1, Some(20), "Doc", r(0.0, 0.0, 800.0, 600.0)),
            candidate(2, Some(20), "Doc", r(100.0, 100.0, 800.0, 600.0)),
            candidate(3, Some(20), "Doc", None),
        ];
        let wanted = Rect::new(98.0, 103.0, 800.0, 600.0);
        assert_eq!(pick_window(&c, 20, "Doc", Some(&wanted)), Some(2));
        assert_eq!(pick_window(&c, 20, "Doc", None), Some(1));
    }

    #[test]
    fn windows_that_do_not_name_their_process_are_a_last_resort() {
        let c = [
            candidate(1, None, "Fixture", None),
            candidate(2, Some(30), "Fixture", None),
        ];
        assert_eq!(pick_window(&c, 20, "Fixture", None), Some(1));
        assert_eq!(pick_window(&c, 30, "Fixture", None), Some(2));
        assert_eq!(pick_window(&[], 20, "Fixture", None), None);
    }
}
