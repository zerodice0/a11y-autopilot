//! The takeover banner window on macOS: what the `banner` subcommand shows.
//!
//! One strip across the top of every screen, below the menu bar and the notch,
//! on every Space and above full screen windows. The strips ignore the mouse,
//! so clicks go through them, and they never take the keyboard focus. The app is
//! an accessory app: no Dock icon, never frontmost.

use std::io::{Read, Write};
use std::process::ExitCode;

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
