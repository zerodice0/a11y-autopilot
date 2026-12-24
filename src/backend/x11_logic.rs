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
    /// A Wayland session. Input goes through its compositor, because XTest only
    /// reaches X clients under XWayland.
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
    fn rows(&self) -> impl DoubleEndedIterator<Item = (u8, &[u32])> {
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
        self.unused_keycodes().next_back()
    }

    pub(crate) fn unused_keycodes(&self) -> impl DoubleEndedIterator<Item = u8> + '_ {
        self.rows()
            .filter(|(_, row)| row.iter().all(|&s| s == 0))
            .map(|(keycode, _)| keycode)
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

/// Clip in screen space and return whole pixels of the drawable. Fractional
/// request edges are rounded out before clipping.
#[cfg(any(target_os = "linux", test))]
pub(super) fn capture_area(bounds: Rect, region: Option<Rect>, root: Rect) -> Option<Rect> {
    let region = region.unwrap_or(bounds);
    if !region.is_usable() {
        return None;
    }
    let x = bounds.x.max(region.x.floor()).max(root.x);
    let y = bounds.y.max(region.y.floor()).max(root.y);
    let right = (bounds.x + bounds.width)
        .min((region.x + region.width).ceil())
        .min(root.x + root.width);
    let bottom = (bounds.y + bounds.height)
        .min((region.y + region.height).ceil())
        .min(root.y + root.height);
    (x < right && y < bottom).then(|| Rect::new(x, y, right - x, bottom - y))
}

/// One notch per 100 pixels, rounded to the nearest notch with a minimum of
/// one per nonzero axis. Validate the request before any input is sent.
#[cfg(any(target_os = "linux", test))]
pub(super) fn scroll_notches(delta: f64) -> Option<u16> {
    if delta == 0.0 {
        return Some(0);
    }
    let notches = (delta.abs() / 100.0).round().max(1.0);
    (delta.is_finite() && notches <= 273.0).then_some(notches as u16)
}

/// Decode the server's ZPixmap layout, omitting any bits outside the visual's
/// channel masks and the padding after every row.
#[cfg(any(target_os = "linux", test))]
pub(super) fn z_pixels(
    data: &[u8],
    (width, height): (u16, u16),
    (bpp, pad): (u8, u8),
    msb_first: bool,
    mut rgba_at: impl FnMut(u32) -> [u8; 4],
) -> Option<crate::image::Pixels> {
    if width == 0 || height == 0 || !matches!(bpp, 8 | 16 | 24 | 32) || !matches!(pad, 8 | 16 | 32)
    {
        return None;
    }
    let width = usize::from(width);
    let height = usize::from(height);
    let bytes = usize::from(bpp / 8);
    let pad = usize::from(pad / 8);
    let stride = (width * bytes).next_multiple_of(pad);
    let data = data.get(..stride * height)?;
    let mut rgba = Vec::with_capacity(width * height * 4);
    for row in data.chunks_exact(stride) {
        for pixel in row[..width * bytes].chunks_exact(bytes) {
            let mut word = [0; 4];
            let value = if msb_first {
                word[4 - bytes..].copy_from_slice(pixel);
                u32::from_be_bytes(word)
            } else {
                word[..bytes].copy_from_slice(pixel);
                u32::from_le_bytes(word)
            };
            rgba.extend_from_slice(&rgba_at(value));
        }
    }
    crate::image::Pixels::new(width as u32, height as u32, rgba)
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn true_color(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max = u64::from(mask >> shift);
    let value = u64::from((pixel & mask) >> shift);
    ((value * 255 + max / 2) / max) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padded_big_endian_rgb565_rows_have_no_gap_or_swapped_colors() {
        let bytes = [
            0xf8, 0x00, 0x00, 0x1f, 0x07, 0xe0, 0xff, 0xff, 0x00, 0x1f, 0x07, 0xe0, 0xf8, 0x00,
            0xff, 0xff,
        ];
        let image = z_pixels(&bytes, (3, 2), (16, 32), true, |p| {
            [
                true_color(p, 0xf800),
                true_color(p, 0x07e0),
                true_color(p, 0x001f),
                255,
            ]
        })
        .unwrap();
        assert_eq!(
            image.rgba,
            [
                255, 0, 0, 255, 0, 0, 255, 255, 0, 255, 0, 255, 0, 0, 255, 255, 0, 255, 0, 255,
                255, 0, 0, 255,
            ]
        );
    }

    #[test]
    fn window_and_region_clipping_preserve_the_pixel_origin() {
        let root = Rect::new(0.0, 0.0, 800.0, 600.0);
        let window = Rect::new(-40.0, 55.0, 70.0, 100.0);
        let region = Rect::new(-10.5, 65.5, 20.7, 30.7);
        assert_eq!(
            capture_area(window, Some(region), root),
            Some(Rect::new(0.0, 65.0, 11.0, 32.0))
        );
        assert_eq!(
            capture_area(window, None, root),
            Some(Rect::new(0.0, 55.0, 30.0, 100.0))
        );
    }

    #[test]
    fn tiny_scrolls_are_not_dropped_and_oversized_scrolls_are_not_truncated() {
        assert_eq!(scroll_notches(-0.1), Some(1));
        assert_eq!(scroll_notches(150.0), Some(2));
        assert_eq!(scroll_notches(27300.0), Some(273));
        assert_eq!(scroll_notches(27400.0), None);
        assert_eq!(scroll_notches(f64::INFINITY), None);
    }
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
