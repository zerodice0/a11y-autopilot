//! Plain and rich access to the general pasteboard.

use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeHTML, NSPasteboardTypeString};
use objc2_foundation::NSString;

use crate::backend::{BackendError, BackendResult, PasteClipboard, PasteStatus};

pub fn read() -> BackendResult<Option<String>> {
    autoreleasepool(|_| Ok(read_from(&NSPasteboard::generalPasteboard())))
}

pub fn write(text: &str) -> BackendResult<()> {
    autoreleasepool(|_| write_to(&NSPasteboard::generalPasteboard(), text))
}

pub fn read_html() -> BackendResult<Option<String>> {
    autoreleasepool(|_| Ok(read_html_from(&NSPasteboard::generalPasteboard())))
}

pub fn write_rich(text: &str, html: &str) -> BackendResult<()> {
    autoreleasepool(|_| write_rich_to(&NSPasteboard::generalPasteboard(), text, html))
}

struct Temporary {
    generation: isize,
    text: Option<String>,
    html: Option<String>,
}

impl PasteClipboard for Temporary {
    fn finish(self: Box<Self>) -> BackendResult<PasteStatus> {
        autoreleasepool(|_| {
            let board = NSPasteboard::generalPasteboard();
            let restored = board.changeCount() == self.generation;
            if restored {
                replace(&board, self.text.as_deref(), self.html.as_deref())?;
            }
            // AppKit does not report which process read an eager pasteboard item.
            Ok(PasteStatus { requested: false, restored })
        })
    }
}

pub(super) fn begin(text: Option<&str>, html: Option<&str>) -> BackendResult<Box<dyn PasteClipboard>> {
    autoreleasepool(|_| {
        let board = NSPasteboard::generalPasteboard();
        let before = board.changeCount();
        let mut original = Temporary {
            generation: before,
            text: read_from(&board),
            html: read_html_from(&board),
        };
        if board.changeCount() != before {
            return Err(BackendError::failed("the clipboard changed while saving its contents"));
        }
        original.generation = board.clearContents();
        if let Err(e) = put_formats(&board, text, html) {
            Box::new(original).finish()?;
            return Err(e);
        }
        Ok(Box::new(original) as Box<dyn PasteClipboard>)
    })
}

fn replace(board: &NSPasteboard, text: Option<&str>, html: Option<&str>) -> BackendResult<()> {
    board.clearContents();
    put_formats(board, text, html)
}

fn put_formats(board: &NSPasteboard, text: Option<&str>, html: Option<&str>) -> BackendResult<()> {
    // SAFETY: AppKit exports these initialized pasteboard type constants.
    if text.is_some_and(|s| !board.setString_forType(&NSString::from_str(s), unsafe { NSPasteboardTypeString }))
        || html.is_some_and(|s| !board.setString_forType(&NSString::from_str(s), unsafe { NSPasteboardTypeHTML }))
    {
        return Err(BackendError::failed("could not write the requested pasteboard formats"));
    }
    Ok(())
}

fn read_html_from(board: &NSPasteboard) -> Option<String> {
    // SAFETY: AppKit exports this initialized pasteboard type constant.
    board
        .stringForType(unsafe { NSPasteboardTypeHTML })
        .map(|value| value.to_string())
}

fn write_rich_to(board: &NSPasteboard, text: &str, html: &str) -> BackendResult<()> {
    write_to(board, text)?;
    // SAFETY: AppKit exports this initialized pasteboard type constant.
    if board.setString_forType(&NSString::from_str(html), unsafe { NSPasteboardTypeHTML }) {
        Ok(())
    } else {
        Err(BackendError::failed(
            "the pasteboard accepted plain text but not HTML",
        ))
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rich_clipboard_retains_plain_and_html_representations() {
        autoreleasepool(|_| {
            let board = NSPasteboard::pasteboardWithUniqueName();
            write_rich_to(&board, "한글", "<strong>한글</strong>").unwrap();
            assert_eq!(read_from(&board).as_deref(), Some("한글"));
            assert_eq!(
                read_html_from(&board).as_deref(),
                Some("<strong>한글</strong>")
            );
            // SAFETY: this is the named test pasteboard; the call invalidates no Rust borrow.
            let _: () = unsafe { objc2::msg_send![&*board, releaseGlobally] };
        });
    }
}
