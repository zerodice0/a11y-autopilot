use std::collections::HashMap;

use objc2::rc::{autoreleasepool, Retained};
use objc2::{msg_send, MainThreadMarker};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSImage, NSImageScaling, NSImageView, NSPanel,
    NSScreen, NSWorkspace,
};
use objc2_foundation::{NSData, NSPoint, NSRect, NSSize, NSString};

use super::make_panel;
use crate::backend::Rect;
use crate::image::Pixels;
use crate::overlay::child::{Repaint, Surfaces};

pub(super) struct Mac {
    mtm: MainThreadMarker,
    panels: HashMap<u32, (Retained<NSPanel>, Retained<NSImageView>)>,
    repaint: Repaint,
}

impl Mac {
    pub(super) fn new() -> Result<Self, String> {
        let mtm = MainThreadMarker::new().ok_or("macOS overlays need the main thread")?;
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        app.finishLaunching();
        Ok(Self {
            mtm,
            panels: HashMap::new(),
            repaint: Repaint::default(),
        })
    }
}

impl Surfaces for Mac {
    fn show(&mut self, id: u32, rect: Rect, pixels: &Pixels) -> Result<(), String> {
        autoreleasepool(|_| {
            let main = NSScreen::screens(self.mtm)
                .firstObject()
                .ok_or("no macOS overlay display")?;
            let main = main.frame();
            let top = main.origin.y + main.size.height;
            let rect = NSRect::new(
                NSPoint::new(rect.x, top - rect.y - rect.height),
                NSSize::new(rect.width, rect.height),
            );
            let png = pixels.to_png()?;
            let data = NSData::with_bytes(&png);
            let image = NSImage::initWithData(self.mtm.alloc::<NSImage>(), &data)
                .ok_or("cannot decode the overlay image")?;
            let (panel, view) = self.panels.entry(id).or_insert_with(|| {
                let panel = make_panel(self.mtm, rect);
                if id == crate::overlay::CURSOR {
                    // Tile repaints must not raise annotations over the cursor.
                    panel.setLevel(panel.level() + 1);
                }
                panel.setTitle(&NSString::from_str("a11y-autopilot overlay"));
                let view = NSImageView::initWithFrame(
                    self.mtm.alloc::<NSImageView>(),
                    NSRect::new(NSPoint::new(0.0, 0.0), rect.size),
                );
                view.setImageScaling(NSImageScaling::ScaleAxesIndependently);
                panel.setContentView(Some(&view));
                (panel, view)
            });
            if panel.frame() != rect {
                panel.setFrame_display(rect, false);
            }
            view.setImage(Some(&image));
            if !panel.isVisible() {
                panel.orderFrontRegardless();
            }
            panel.displayIfNeeded();
            Ok(())
        })
    }

    fn clear(&mut self, id: u32) -> Result<(), String> {
        autoreleasepool(|_| {
            if let Some((panel, _)) = self.panels.remove(&id) {
                panel.orderOut(None);
                panel.close();
                self.repaint.removed();
            }
        });
        Ok(())
    }

    fn sync(&mut self) -> Result<(), String> {
        use core_foundation_sys::runloop::{kCFRunLoopDefaultMode, CFRunLoopRunInMode};
        // Flush AppKit's window ordering before a parent screen capture starts.
        unsafe {
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.001, 0);
        }
        Ok(())
    }

    fn sync_hidden(&mut self, _: Option<Rect>) -> Result<(), String> {
        self.sync()?;
        self.repaint.wait();
        Ok(())
    }

    fn reduced_motion(&self) -> bool {
        let workspace = NSWorkspace::sharedWorkspace();
        // This accessor is available on every supported macOS release but is
        // not declared by the NSWorkspace bindings.
        unsafe { msg_send![&workspace, accessibilityDisplayShouldReduceMotion] }
    }
}
