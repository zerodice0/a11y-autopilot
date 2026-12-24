use super::{native, wayland, x11, AtspiRef, LinuxBackend, NO_DISPLAY};
use crate::backend::x11_logic::{session_kind, SessionKind};
use crate::backend::{BackendError, BackendResult, CaptureRequest, CaptureStream, CaptureTarget};

pub(super) fn support() -> Result<(), String> {
    match session_kind() {
        SessionKind::X11 => Ok(()),
        SessionKind::Wayland => wayland::stream_support(),
        SessionKind::Headless => Err(NO_DISPLAY.into()),
    }
}

pub(super) fn open<'a>(
    backend: &LinuxBackend,
    request: CaptureRequest<'a, AtspiRef>,
    cancelled: &'a dyn Fn() -> bool,
) -> BackendResult<CaptureStream<'a>> {
    match session_kind() {
        SessionKind::X11 => {
            let bus = match request.target {
                CaptureTarget::Window(w) if native::window_id(&w.element).is_none() => {
                    Some(backend.bus()?)
                }
                _ => None,
            };
            x11::stream(bus.as_deref(), request)
        }
        SessionKind::Wayland => wayland::stream(request, cancelled),
        SessionKind::Headless => Err(BackendError::unsupported(NO_DISPLAY)),
    }
}
