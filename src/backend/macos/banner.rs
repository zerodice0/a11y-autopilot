//! The takeover banner window on macOS: what the `banner` subcommand shows.
//!
//! One strip across the top of every screen, below the menu bar and the notch,
//! on every Space and above full screen windows. The strips ignore the mouse,
//! so clicks go through them, and they never take the keyboard focus. The app is
//! an accessory app: no Dock icon, never frontmost.

use std::io::{Read, Write};
use std::process::{Command, ExitCode, Stdio};

use crate::keys::Modifiers;
use core_foundation_sys::base::{CFRelease, CFTypeRef};
use core_foundation_sys::data::{CFDataGetBytePtr, CFDataGetTypeID, CFDataRef};
use core_foundation_sys::string::CFStringRef;

use objc2::rc::Retained;
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSFont, NSPanel,
    NSScreen, NSScreenSaverWindowLevel, NSTextAlignment, NSTextField, NSWindowCollectionBehavior,
    NSWindowStyleMask,
};
use objc2_foundation::{NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};

use crate::backend::takeover::BANNER_TEXT;
use crate::banner::READY_LINE;

/// Height of the strip, in points.
const STRIP_HEIGHT: f64 = 28.0;

/// The strip for one screen: the top of the area below the menu bar and the notch.
fn strip_rect(screen: &NSScreen) -> NSRect {
    let frame = screen.frame();
    let visible = screen.visibleFrame();
    let mut top = visible.origin.y + visible.size.height;
    // The notch of a camera housing sits above the safe area (macOS 12 and later).
    if screen.respondsToSelector(objc2::sel!(safeAreaInsets)) {
        let inset = screen.safeAreaInsets().top;
        top = top.min(frame.origin.y + frame.size.height - inset);
    }
    NSRect::new(
        NSPoint::new(frame.origin.x, top - STRIP_HEIGHT),
        NSSize::new(frame.size.width, STRIP_HEIGHT),
    )
}

fn make_strip(mtm: MainThreadMarker, screen: &NSScreen) -> Retained<NSPanel> {
    let rect = strip_rect(screen);
    let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        mtm.alloc::<NSPanel>(),
        rect,
        style,
        NSBackingStoreType::Buffered,
        false,
    );
    // SAFETY: the panel is kept alive by the caller for as long as the app runs;
    // the default (release when closed) would free it behind our back.
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    // A floating panel would reset the level, so the level comes after.
    panel.setFloatingPanel(true);
    panel.setLevel(NSScreenSaverWindowLevel);
    panel.setIgnoresMouseEvents(true);
    panel.setBecomesKeyOnlyIfNeeded(true);
    panel.setHidesOnDeactivate(false);
    panel.setCanHide(false);
    panel.setHasShadow(false);
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));

    // The label draws the whole strip: the colored background and the text,
    // centered in both directions.
    let label = NSTextField::labelWithString(&NSString::from_str(BANNER_TEXT), mtm);
    label.setDrawsBackground(true);
    label.setBackgroundColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
        0.84, 0.22, 0.08, 0.96,
    )));
    label.setTextColor(Some(&NSColor::whiteColor()));
    label.setFont(Some(&NSFont::boldSystemFontOfSize(13.0)));
    label.setAlignment(NSTextAlignment::Center);
    panel.setContentView(Some(&label));
    panel
}

/// Shows the banner until stdin is closed. Returns only on failure.
pub fn run() -> ExitCode {
    if std::env::args_os().nth(2).as_deref() == Some(std::ffi::OsStr::new(KEYBOARD_LAYOUT)) {
        return match write_keyboard_layout() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        };
    }
    let Some(mtm) = MainThreadMarker::new() else {
        println!("error: the banner must run on the main thread");
        return ExitCode::FAILURE;
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let screens = NSScreen::screens(mtm);
    if screens.is_empty() {
        println!("error: there is no screen to show the banner on");
        return ExitCode::FAILURE;
    }
    let strips: Vec<Retained<NSPanel>> = screens
        .iter()
        .map(|screen| make_strip(mtm, &screen))
        .collect();

    app.finishLaunching();
    for strip in &strips {
        strip.orderFrontRegardless();
        strip.display();
    }
    println!("{READY_LINE}");
    let _ = std::io::stdout().flush();

    // The banner lives as long as its parent keeps our stdin open; end of file
    // (also when the parent dies) ends the process, windows and all.
    std::thread::spawn(|| {
        let mut buffer = [0u8; 64];
        let mut stdin = std::io::stdin().lock();
        loop {
            match stdin.read(&mut buffer) {
                Ok(0) | Err(_) => std::process::exit(0),
                Ok(_) => {}
            }
        }
    });
    app.run();
    ExitCode::SUCCESS
}

// Text Input Sources must run on the main thread. The internal banner command
// already provides a main-thread helper; this mode never creates windows.
const KEYBOARD_LAYOUT: &str = "--keyboard-layout";
const LAYERS: [u32; 5] = [0, 2, 8, 10, 1];
const KEY_CODES: usize = 128;

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    fn TISCopyCurrentKeyboardLayoutInputSource() -> CFTypeRef;
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> CFTypeRef;
    fn TISGetInputSourceProperty(source: CFTypeRef, key: CFStringRef) -> CFTypeRef;
    static kTISPropertyUnicodeKeyLayoutData: CFStringRef;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const u8,
        code: u16,
        action: u16,
        modifiers: u32,
        keyboard_type: u32,
        options: u32,
        dead_state: *mut u32,
        capacity: usize,
        length: *mut usize,
        characters: *mut u16,
    ) -> i32;
}

fn write_keyboard_layout() -> std::io::Result<()> {
    // SAFETY: this branch runs before AppKit on the main thread of the
    // command. Every source owns a retain and its layout data is borrowed.
    unsafe {
        for source in [
            TISCopyCurrentKeyboardLayoutInputSource as unsafe extern "C" fn() -> CFTypeRef,
            TISCopyCurrentASCIICapableKeyboardLayoutInputSource,
        ] {
            let source = source();
            if source.is_null() {
                continue;
            }
            let data = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
            if !data.is_null() && core_foundation_sys::base::CFGetTypeID(data) == CFDataGetTypeID()
            {
                let layout = CFDataGetBytePtr(data as CFDataRef);
                let keyboard = u32::from(LMGetKbdType());
                let mut table = [0u8; LAYERS.len() * KEY_CODES * 4];
                for (layer, modifiers) in LAYERS.into_iter().enumerate() {
                    for code in 0..KEY_CODES {
                        let mut dead = 0;
                        let mut len = 0;
                        let mut units = [0; 4];
                        let status = UCKeyTranslate(
                            layout,
                            code as u16,
                            0,
                            modifiers,
                            keyboard,
                            0,
                            &mut dead,
                            units.len(),
                            &mut len,
                            units.as_mut_ptr(),
                        );
                        if status == 0 && dead == 0 && len > 0 && len <= units.len() {
                            let mut decoded = char::decode_utf16(units[..len].iter().copied());
                            if let (Some(Ok(c)), None) = (decoded.next(), decoded.next()) {
                                let start = (layer * KEY_CODES + code) * 4;
                                table[start..start + 4]
                                    .copy_from_slice(&u32::from(c).to_le_bytes());
                            }
                        }
                    }
                }
                CFRelease(source);
                return std::io::stdout().lock().write_all(&table);
            }
            CFRelease(source);
        }
    }
    // Neither the active source nor its ASCII-capable layout has key data.
    Ok(())
}

pub(super) struct KeyboardLayout {
    table: [[u32; KEY_CODES]; LAYERS.len()],
}

impl KeyboardLayout {
    pub(super) fn read() -> Result<Option<Self>, String> {
        let exe = std::env::current_exe()
            .map_err(|e| format!("cannot locate the keyboard layout helper: {e}"))?;
        let out = Command::new(exe)
            .args([crate::banner::SUBCOMMAND, KEYBOARD_LAYOUT])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot read the active keyboard layout: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "the keyboard layout helper exited with {}",
                out.status
            ));
        }
        if out.stdout.is_empty() {
            return Ok(None);
        }
        if out.stdout.len() != LAYERS.len() * KEY_CODES * 4 {
            return Err("the keyboard layout helper returned an incomplete table".into());
        }
        let mut table = [[0; KEY_CODES]; LAYERS.len()];
        for (slot, bytes) in table.iter_mut().flatten().zip(out.stdout.chunks_exact(4)) {
            *slot = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        }
        Ok(Some(Self { table }))
    }

    pub(super) fn find(&self, character: char, modifiers: Modifiers) -> Option<(u16, u64)> {
        let lookup = |layer: usize| {
            self.table[layer]
                .iter()
                .enumerate()
                .find_map(|(code, &value)| {
                    // Use the main keyboard, not keypad copies of digits/operators.
                    let keypad = matches!(code, 65 | 67 | 69 | 71 | 75 | 76 | 78 | 81..=92);
                    (!keypad && value == u32::from(character)).then_some(code as u16)
                })
        };
        if modifiers.meta {
            return lookup(4).or_else(|| lookup(0)).map(|code| (code, 0));
        }
        if let Some(code) = lookup(0) {
            return Some((code, 0));
        }
        if (modifiers.ctrl || modifiers.alt) && !modifiers.shift {
            return None;
        }
        [
            (1, 0x0002_0000, !modifiers.ctrl || modifiers.shift),
            (2, 0x0008_0000, !modifiers.ctrl),
            (
                3,
                0x000a_0000,
                !modifiers.ctrl || (modifiers.alt && modifiers.shift),
            ),
        ]
        .into_iter()
        .find_map(|(layer, flags, allowed)| {
            allowed
                .then(|| lookup(layer))
                .flatten()
                .map(|code| (code, flags))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_layer_and_keypad_do_not_choose_the_wrong_shortcut() {
        let mut table = [[0; KEY_CODES]; LAYERS.len()];
        table[0][0] = u32::from('q');
        table[0][12] = u32::from('a');
        table[4][0] = u32::from('a');
        table[0][83] = u32::from('1');
        table[1][18] = u32::from('1');
        let layout = KeyboardLayout { table };
        assert_eq!(
            layout.find(
                'a',
                Modifiers {
                    meta: true,
                    ..Modifiers::default()
                }
            ),
            Some((0, 0))
        );
        assert_eq!(layout.find('a', Modifiers::default()), Some((12, 0)));
        assert_eq!(
            layout.find('1', Modifiers::default()),
            Some((18, 0x0002_0000))
        );
        assert_eq!(
            layout.find(
                '1',
                Modifiers {
                    ctrl: true,
                    ..Modifiers::default()
                }
            ),
            None
        );
    }
}
