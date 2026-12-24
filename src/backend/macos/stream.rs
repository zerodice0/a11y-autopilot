use objc2::rc::autoreleasepool;

use super::{ax::AxElement, capture};
use crate::backend::{BackendError, BackendResult, CaptureRequest, CaptureStream};

pub(super) fn open<'a>(
    request: CaptureRequest<'a, AxElement>,
    cancelled: &'a dyn Fn() -> bool,
) -> BackendResult<CaptureStream<'a>> {
    // CoreGraphics samples through the existing WindowServer connection. Use
    // the screenshot path so attached sheets and off-Space windows agree.
    Ok(Box::new(move || {
        if cancelled() {
            return Err(BackendError::failed("capture was cancelled"));
        }
        autoreleasepool(|_| capture::sample(&request))
    }))
}
