//! Windows of apps that never register with the accessibility bus (terminals,
//! Blender, media players, Java). The display server knows them, so they are
//! listed, captured and clicked by their pixels like any other window; they
//! only have no elements. Such a window is an [`AtspiRef`] under a bus name no
//! bus hands out, which lets references, frames and stale checks work unchanged.

use super::atspi::AtspiRef;
use crate::backend::Rect;

/// No D-Bus name can be this: a bus name needs a dot or a leading colon.
const NATIVE_BUS: &str = "native-window";

/// A window as the display server describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct NativeWindow {
    /// The display server's id: KWin's internal id, an X11 window id, ...
    pub id: String,
    pub pid: Option<u32>,
    pub title: String,
    /// Desktop file id or window class, for the app's name when the process
    /// tells none.
    pub app_id: Option<String>,
    pub frame: Rect,
    pub focused: bool,
    pub minimized: bool,
}

/// The element that stands for a native window.
pub fn element(id: &str) -> AtspiRef {
    AtspiRef::new(NATIVE_BUS, id)
}

/// The display server's id if `el` stands for a native window.
pub fn window_id(el: &AtspiRef) -> Option<&str> {
    (&*el.bus == NATIVE_BUS).then_some(&*el.path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_native_elements_have_a_window_id() {
        assert_eq!(window_id(&element("{1-2}")), Some("{1-2}"));
        assert_eq!(
            window_id(&AtspiRef::new(":1.5", "/org/a11y/atspi/accessible/1")),
            None
        );
    }
}
