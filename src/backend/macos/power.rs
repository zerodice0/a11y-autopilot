use core_foundation::base::TCFType;
use core_foundation::string::CFString;
use core_foundation_sys::string::CFStringRef;

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOPMAssertionCreateWithName(
        kind: CFStringRef,
        level: u32,
        name: CFStringRef,
        id: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayIsAsleep(display: u32) -> u32;
}

pub(super) fn display_asleep() -> Option<bool> {
    // SAFETY: the primary display id is supplied by CoreGraphics.
    unsafe {
        let id = CGMainDisplayID();
        (id != 0).then(|| CGDisplayIsAsleep(id) != 0)
    }
}

pub(super) struct DisplayHold(u32);

impl DisplayHold {
    pub fn acquire() -> Option<Self> {
        let kind = CFString::new("PreventUserIdleDisplaySleep");
        let name = CFString::new("a11y-autopilot is operating the desktop");
        let mut id = 0;
        // SAFETY: both strings are alive and the out parameter is writable.
        let result = unsafe {
            IOPMAssertionCreateWithName(
                kind.as_concrete_TypeRef(),
                255,
                name.as_concrete_TypeRef(),
                &mut id,
            )
        };
        (result == 0).then(|| Self(id))
    }
}

impl Drop for DisplayHold {
    fn drop(&mut self) {
        // SAFETY: this is our own assertion id, returned by IOKit.
        unsafe { IOPMAssertionRelease(self.0) };
    }
}
