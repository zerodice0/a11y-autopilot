//! Owned scratch rows may outlive a `type` call. All writes are serialized by
//! an X server grab, including the last owner's restoration of a shared row.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;

use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt as _, PropMode, Window};
use x11rb::wrapper::ConnectionExt as _;

use super::{atom, checked, x, KeyMap, Xserver};
use crate::lock::InputLock;

const PROPERTY: &[u8] = b"_A11Y_AUTOPILOT_TEMPORARY_KEYCODES";
const MAX_WORDS: u32 = 65_536;

pub(super) fn lock() -> io::Result<File> {
    // KWin XWayland can interleave guardians despite their X grabs. Use a
    // separate lock because the sender still holds the main input lock.
    let path = InputLock::default_path().with_extension("x11-keymap.lock");
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    loop {
        // SAFETY: The descriptor is owned by `file` until the caller drops it.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(file);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Claim {
    pub owner: Window,
    pub code: u8,
    pub symbol: u32,
    pub released: bool,
}

pub(super) struct Leases {
    root: Window,
    property: Atom,
    pub claims: Vec<Claim>,
}

impl Leases {
    pub fn read(server: &Xserver) -> Result<Self, String> {
        // The core keymap is shared even by clients on different X screens.
        let root = server.conn.setup().roots[0].root;
        let property = atom(server, PROPERTY)?;
        let context = "reading temporary X11 keycode ownership";
        let reply = x(
            x(
                server
                    .conn
                    .get_property(false, root, property, AtomEnum::CARDINAL, 0, MAX_WORDS),
                context,
            )?
            .reply(),
            context,
        )?;
        let mut claims = Vec::new();
        if reply.type_ != 0 {
            if reply.bytes_after != 0 || reply.format != 32 || reply.value_len % 4 != 0 {
                return Err("invalid X11 keycode ownership records".into());
            }
            let mut values = reply.value32().expect("validated property format");
            while let Some(owner) = values.next() {
                let code = u8::try_from(values.next().expect("four fields per claim"))
                    .map_err(|_| "invalid claimed X11 keycode")?;
                let symbol = values.next().expect("four fields per claim");
                let released = values.next().expect("four fields per claim") != 0;
                claims.push(Claim {
                    owner,
                    code,
                    symbol,
                    released,
                });
            }
        }
        Ok(Self {
            root,
            property,
            claims,
        })
    }

    pub fn write(&self, server: &Xserver) -> Result<(), String> {
        let context = "writing temporary X11 keycode ownership";
        if self.claims.is_empty() {
            return checked(
                server.conn.delete_property(self.root, self.property),
                context,
            );
        }
        if self.claims.len() > (MAX_WORDS as usize) / 4 {
            return Err("too many outstanding X11 text batches".into());
        }
        let values: Vec<_> = self
            .claims
            .iter()
            .flat_map(|c| [c.owner, c.code.into(), c.symbol, c.released.into()])
            .collect();
        checked(
            server.conn.change_property32(
                PropMode::REPLACE,
                self.root,
                self.property,
                AtomEnum::CARDINAL,
                &values,
            ),
            context,
        )
    }

    pub fn mask(&self, map: &mut KeyMap) {
        for claim in &self.claims {
            if let Some(row) = row_range(map, claim.code) {
                if map.keysyms[row.clone()]
                    .iter()
                    .all(|&sym| sym == 0 || sym == claim.symbol)
                {
                    map.keysyms[row].fill(0);
                }
            }
        }
    }

    pub fn owns_code(&self, code: u8) -> bool {
        self.claims.iter().any(|c| c.code == code)
    }

    /// Only a finished emitter can be shared. A matching keysym is never
    /// changed in place; each owner contributes its own retention deadline.
    pub fn shared_code(&self, map: &KeyMap, symbol: u32) -> Option<u8> {
        self.claims.iter().find_map(|c| {
            (c.symbol == symbol
                && self
                    .claims
                    .iter()
                    .filter(|other| other.code == c.code)
                    .all(|other| other.released)
                && matches_row(map, c.code, symbol))
            .then_some(c.code)
        })
    }
}

pub(super) fn matches_row(map: &KeyMap, code: u8, symbol: u32) -> bool {
    row_range(map, code).is_some_and(|range| {
        let row = &map.keysyms[range];
        row.contains(&symbol) && row.iter().all(|&sym| sym == 0 || sym == symbol)
    })
}

pub(super) fn row_range(map: &KeyMap, code: u8) -> Option<std::ops::Range<usize>> {
    let start = usize::from(code.checked_sub(map.min_keycode)?) * map.keysyms_per_keycode;
    let end = start + map.keysyms_per_keycode;
    (end <= map.keysyms.len()).then_some(start..end)
}
