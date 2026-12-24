//! A direct WindowServer request, never a Space switch or Dock injection.

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use core_foundation::array::CFArray;
use core_foundation::base::{CFType, TCFType};
use core_foundation::number::CFNumber;
use core_foundation_sys::array::CFArrayRef;

use super::{ax::AxElement, background};
use crate::backend::{BackendError, BackendResult, WindowInfo};

struct SpaceApi {
    connection: unsafe extern "C" fn() -> u32,
    active: unsafe extern "C" fn(u32) -> u64,
    kind: unsafe extern "C" fn(u32, u64) -> i32,
    copy: unsafe extern "C" fn(u32, i32, CFArrayRef) -> CFArrayRef,
    move_windows: unsafe extern "C" fn(u32, CFArrayRef, u64),
}

static API: LazyLock<Option<SpaceApi>> = LazyLock::new(|| {
    use background::symbol;
    Some(SpaceApi {
        connection: symbol(c"SLSMainConnectionID").or_else(|| symbol(c"CGSMainConnectionID"))?,
        active: symbol(c"SLSGetActiveSpace").or_else(|| symbol(c"CGSGetActiveSpace"))?,
        kind: symbol(c"SLSSpaceGetType")?,
        copy: symbol(c"SLSCopySpacesForWindows")?,
        move_windows: symbol(c"SLSMoveWindowsToManagedSpace")?,
    })
});

pub(super) fn bring_here(window: &WindowInfo<AxElement>) -> BackendResult<()> {
    super::require_trust()?;
    if let Some(reason) = crate::safety::forbidden_reason(&window.app) {
        return Err(BackendError::new(
            crate::backend::ErrorKind::Permission,
            reason,
        ));
    }
    let api = API.as_ref().ok_or_else(|| {
        BackendError::unsupported("WindowServer Space APIs are unavailable; use Mission Control")
    })?;
    let number = window
        .element
        .window_number()
        .ok_or_else(|| BackendError::failed("the target has no WindowServer id"))?;
    let owner =
        || background::current_window(number).filter(|w| w.pid == window.app.pid && w.layer == 0);
    if owner().is_none() {
        return Err(BackendError::failed(
            "the target is no longer an ordinary window of that process",
        ));
    }
    // SAFETY: a runtime-resolved WindowServer query with no arguments.
    let connection = unsafe { (api.connection)() };
    if connection == 0 {
        return Err(BackendError::failed("no WindowServer connection"));
    }
    // SAFETY: `connection` is this process's valid WindowServer connection.
    let current = || unsafe { (api.active)(connection) };
    let target = current();
    // SAFETY: the Space id came from WindowServer on this connection.
    if target == 0 || unsafe { (api.kind)(connection, target) } != 0 {
        return Err(BackendError::failed(
            "the active Space is unavailable, fullscreen, or system-managed",
        ));
    }
    let windows = CFArray::from_CFTypes(&[CFNumber::from(i64::from(number))]);
    let membership = || -> BackendResult<Vec<u64>> {
        // SAFETY: selector 7 queries all Spaces; the array contains one window id.
        let raw = unsafe { (api.copy)(connection, 7, windows.as_concrete_TypeRef()) };
        if raw.is_null() {
            return Err(BackendError::failed(
                "WindowServer did not return Space membership",
            ));
        }
        // SAFETY: Copy returns an owned CoreFoundation array.
        let spaces = unsafe { CFArray::<CFType>::wrap_under_create_rule(raw) };
        spaces
            .iter()
            .map(|space| {
                space
                    .downcast::<CFNumber>()
                    .and_then(|n| n.to_i64())
                    .and_then(|id| u64::try_from(id).ok())
                    .ok_or_else(|| {
                        BackendError::failed("invalid Space membership from WindowServer")
                    })
            })
            .collect()
    };
    let before = membership()?;
    if before.contains(&target) {
        return Ok(());
    }
    let front = background::native_front_pid().ok_or_else(|| {
        BackendError::failed("the user's front application cannot be established")
    })?;
    if owner().is_none() || current() != target || background::native_front_pid() != Some(front) {
        return Err(BackendError::failed(
            "the active Space, foreground app or target changed; no move was requested",
        ));
    }
    // SAFETY: these are the exact target id, current desktop and native void-returning ABI.
    unsafe { (api.move_windows)(connection, windows.as_concrete_TypeRef(), target) };
    let deadline = Instant::now() + Duration::from_millis(1200);
    loop {
        if current() != target || background::native_front_pid() != Some(front) || owner().is_none()
        {
            return Err(BackendError::failed("the Space, foreground or target changed after the move request; inspect before retrying"));
        }
        let observed = membership()?;
        if observed == [target] {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return if observed == before {
                Err(BackendError::unsupported(format!(
                    "WindowServer left window {number} on Space(s) {before:?}; try activate to go to the window's Space, or move it in Mission Control"
                )))
            } else {
                Err(BackendError::failed(format!(
                    "window {number} has unexpected Space memberships {observed:?} after the move request; inspect before retrying"
                )))
            };
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
