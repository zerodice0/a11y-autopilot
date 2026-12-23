//! Plain-text access to the general pasteboard.

use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
use objc2_foundation::NSString;

use crate::backend::{BackendError, BackendResult};

pub fn read() -> BackendResult<Option<String>> {
    autoreleasepool(|_| Ok(read_from(&NSPasteboard::generalPasteboard())))
}

pub fn write(text: &str) -> BackendResult<()> {
    autoreleasepool(|_| write_to(&NSPasteboard::generalPasteboard(), text))
}

pub(super) fn read_from(board: &NSPasteboard) -> Option<String> {
    // SAFETY: AppKit exports this initialized pasteboard type constant.
    board
        .stringForType(unsafe { NSPasteboardTypeString })
        .map(|value| value.to_string())
}

pub(super) fn write_to(board: &NSPasteboard, text: &str) -> BackendResult<()> {
    let text = NSString::from_str(text);
    board.clearContents();
    // SAFETY: AppKit exports this initialized pasteboard type constant.
    if board.setString_forType(&text, unsafe { NSPasteboardTypeString }) {
        Ok(())
    } else {
        Err(BackendError::failed(
            "could not write text to the macOS pasteboard",
        ))
    }
}
