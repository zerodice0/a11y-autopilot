//! Resolve text to evdev keys without substituting a US layout.

use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::LazyLock;

#[derive(Clone, Copy)]
pub(super) struct Stroke {
    pub code: i32,
    modifiers: u8,
}

impl Stroke {
    pub(super) fn keys(self) -> &'static [i32] {
        match self.modifiers {
            1 => &[42],
            2 => &[100],
            3 => &[42, 100],
            _ => &[],
        }
    }
}

macro_rules! xkb {
    ($($name:ident($($arg:ty),*) -> $ret:ty;)+) => {
        struct Api { $($name: unsafe extern "C" fn($($arg),*) -> $ret,)+ }
        impl Api {
            fn load() -> Option<Self> {
                // SAFETY: symbol names and the library name are NUL-terminated; the resident
                // library implements these functions with the xkbcommon C ABI.
                unsafe {
                    let lib = libc::dlopen(c"libxkbcommon.so.0".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
                    if lib.is_null() { return None; }
                    $(let $name = libc::dlsym(lib, concat!(stringify!($name), "\0").as_ptr().cast());
                    if $name.is_null() { libc::dlclose(lib); return None; })+
                    Some(Self { $($name: std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) -> $ret>($name),)+ })
                }
            }
        }
    };
}

type Handle = *mut c_void;
xkb! {
    xkb_context_new(c_int) -> Handle;
    xkb_context_unref(Handle) -> ();
    xkb_keymap_new_from_string(Handle, *const c_char, c_int, c_int) -> Handle;
    xkb_keymap_unref(Handle) -> ();
    xkb_keymap_min_keycode(Handle) -> u32;
    xkb_keymap_max_keycode(Handle) -> u32;
    xkb_keymap_num_layouts(Handle) -> u32;
    xkb_state_new(Handle) -> Handle;
    xkb_state_unref(Handle) -> ();
    xkb_state_update_mask(Handle, u32, u32, u32, u32, u32, u32) -> u32;
    xkb_state_update_key(Handle, u32, c_int) -> u32;
    xkb_state_serialize_mods(Handle, u32) -> u32;
    xkb_state_key_get_utf32(Handle, u32) -> u32;
    xkb_state_key_get_one_sym(Handle, u32) -> u32;
}

pub(super) struct Layout(HashMap<char, Stroke>);

impl Layout {
    pub(super) fn open(modifiers: Option<[u32; 4]>) -> Result<Self, String> {
        Self::from_bytes(&super::outputs::keyboard_map()?, modifiers)
    }

    fn from_bytes(bytes: &[u8], modifiers: Option<[u32; 4]>) -> Result<Self, String> {
        if modifiers.is_some_and(|[pressed, latched, _, _]| pressed != 0 || latched != 0) {
            return Err("the Wayland seat has a pressed or latched keyboard modifier".into());
        }
        static API: LazyLock<Option<Api>> = LazyLock::new(Api::load);
        let api = API.as_ref().ok_or("libxkbcommon is unavailable")?;
        let keymap = CStr::from_bytes_with_nul(bytes).map_err(|_| "the compositor sent an invalid XKB keymap")?;
        // SAFETY: each xkbcommon object is checked before use and released once;
        // keymap and state each retain a reference to their dependencies.
        unsafe {
            let ctx = (api.xkb_context_new)(0);
            if ctx.is_null() { return Err("cannot create an XKB context".into()); }
            let map = (api.xkb_keymap_new_from_string)(ctx, keymap.as_ptr(), 1, 0);
            (api.xkb_context_unref)(ctx);
            if map.is_null() { return Err("cannot parse the compositor's XKB keymap".into()); }
            let state = (api.xkb_state_new)(map);
            if state.is_null() {
                (api.xkb_keymap_unref)(map);
                return Err("cannot create an XKB state".into());
            }
            let groups = (api.xkb_keymap_num_layouts)(map);
            let first = (api.xkb_keymap_min_keycode)(map).max(8);
            let last = (api.xkb_keymap_max_keycode)(map).min(775);
            let locked = modifiers.map_or(0, |[_, _, locked, _]| locked);
            let active_group = modifiers.map(|[_, _, _, group]| group);
            let first_group = active_group.unwrap_or(0);
            let last_group = active_group.map_or(groups, |group| group.saturating_add(1)).min(groups);
            let mut strokes = HashMap::new();
            let mut masks = Vec::with_capacity(last_group.saturating_sub(first_group) as usize);
            for modifiers in 0..4 {
                let stroke = Stroke { code: 0, modifiers };
                masks.clear();
                for group in first_group..last_group {
                    (api.xkb_state_update_mask)(state, 0, 0, locked, 0, 0, group);
                    let mut held = 0;
                    for code in stroke.keys() {
                        let key = (*code + 8) as u32;
                        let sym = (api.xkb_state_key_get_one_sym)(state, key);
                        let allowed = match code {
                            42 => matches!(sym, 0xffe1 | 0xffe2), // Shift_L/R
                            100 => sym == 0xfe03, // ISO_Level3_Shift, not Alt_R
                            _ => false,
                        };
                        if !allowed { break; }
                        (api.xkb_state_update_key)(state, key, 1);
                        held += 1;
                    }
                    let mask = (api.xkb_state_serialize_mods)(state, 1);
                    for code in stroke.keys()[..held].iter().rev() {
                        (api.xkb_state_update_key)(state, (*code + 8) as u32, 0);
                    }
                    if held != stroke.keys().len() { break; }
                    masks.push(mask);
                }
                // Without EIS state, only accept a stroke with the same
                // meaning in all possible groups.
                if masks.is_empty() || masks.len() != (last_group - first_group) as usize {
                    continue;
                }
                for key in first..=last {
                    (api.xkb_state_update_mask)(state, masks[0], 0, locked, 0, 0, first_group);
                    let Some(c) = char::from_u32((api.xkb_state_key_get_utf32)(state, key)).filter(|c| !c.is_control()) else { continue };
                    if masks.iter().enumerate().skip(1).all(|(offset, &mask)| {
                        (api.xkb_state_update_mask)(state, mask, 0, locked, 0, 0, first_group + offset as u32);
                        (api.xkb_state_key_get_utf32)(state, key) == u32::from(c)
                    }) {
                        strokes.entry(c).or_insert(Stroke { code: (key - 8) as i32, modifiers });
                    }
                }
            }
            (api.xkb_state_unref)(state);
            (api.xkb_keymap_unref)(map);
            Ok(Self(strokes))
        }
    }

    pub(super) fn stroke(&self, c: char) -> Option<Stroke> {
        let code = match c {
            '\t' => 15,
            '\r' | '\n' => 28,
            _ => return self.0.get(&c).copied(),
        };
        Some(Stroke { code, modifiers: 0 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_layout_resolves_altgr_without_guessing_a_group() {
        let map = c"xkb_keymap {
            xkb_keycodes { include \"evdev+aliases(qwerty)\" };
            xkb_types { include \"complete\" };
            xkb_compatibility { include \"complete\" };
            xkb_symbols { include \"pc+us+de:2+inet(evdev)\" };
        };".to_bytes_with_nul();
        let german = Layout::from_bytes(map, Some([0, 0, 0, 1])).unwrap();
        let at = german.stroke('@').unwrap();
        assert_eq!((at.code, at.keys()), (16, &[100][..]));
        assert_eq!(german.stroke('y').unwrap().code, 44);
        let unknown = Layout::from_bytes(map, None).unwrap();
        assert!(unknown.stroke('y').is_none(), "US and German put Y on different keys");
        assert!(unknown.stroke('한').is_none());
    }
}
