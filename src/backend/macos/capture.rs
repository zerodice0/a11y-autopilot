//! Window screenshots on macOS.
//!
//! The window server renders a single window by its CGWindowID, so the window
//! does not have to be visible or in front. `CGWindowListCreateImage` is looked
//! up at run time: when a future macOS removes it the server keeps working and
//! reports that screenshots are unavailable instead of failing to load.

use std::ffi::{c_void, CStr};
use std::ptr;

use core_foundation::base::TCFType;
use core_foundation::string::CFString;
use core_foundation_sys::base::CFRelease;
use core_foundation_sys::data::{
    CFDataCreateMutable, CFDataGetBytePtr, CFDataGetLength, CFMutableDataRef,
};
use core_foundation_sys::string::CFStringRef;

use crate::backend::{BackendError, BackendResult, ErrorKind};

#[repr(C)]
#[derive(Clone, Copy)]
struct CgPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CgSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CgRect {
    origin: CgPoint,
    size: CgSize,
}

type CgImageRef = *mut c_void;
type CreateImageFn = unsafe extern "C" fn(CgRect, u32, u32, u32) -> CgImageRef;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGImageRelease(image: CgImageRef);
}

#[link(name = "ImageIO", kind = "framework")]
extern "C" {
    fn CGImageDestinationCreateWithData(
        data: CFMutableDataRef,
        uti: CFStringRef,
        count: usize,
        options: *const c_void,
    ) -> *mut c_void;
    fn CGImageDestinationAddImage(dest: *mut c_void, image: CgImageRef, properties: *const c_void);
    fn CGImageDestinationFinalize(dest: *mut c_void) -> bool;
}

/// kCGWindowListOptionIncludingWindow
const INCLUDING_WINDOW: u32 = 1 << 3;
/// kCGWindowImageBoundsIgnoreFraming: no drop shadow around the window.
const BOUNDS_IGNORE_FRAMING: u32 = 1;
/// kCGWindowImageNominalResolution: one pixel per point, keeps images small.
const NOMINAL_RESOLUTION: u32 = 1 << 4;

fn create_image_fn() -> Option<CreateImageFn> {
    let name: &CStr = c"CGWindowListCreateImage";
    // SAFETY: looking a symbol up in the already loaded images.
    let sym = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    if sym.is_null() {
        None
    } else {
        // SAFETY: the symbol has this C signature.
        Some(unsafe { std::mem::transmute::<*mut c_void, CreateImageFn>(sym) })
    }
}

/// Whether this process may capture the screen. Only asks; never shows the
/// permission prompt.
pub fn screen_recording_granted() -> bool {
    // SAFETY: plain permission query; it does not prompt.
    unsafe { CGPreflightScreenCaptureAccess() }
}

/// Captures one window as PNG.
pub fn capture_window(window_number: u32) -> BackendResult<Vec<u8>> {
    if !screen_recording_granted() {
        return Err(BackendError::new(
            ErrorKind::Permission,
            "Screen Recording access is not granted to the app that launched this server \
             (System Settings > Privacy & Security > Screen & System Audio Recording)",
        ));
    }
    let create = create_image_fn().ok_or_else(|| {
        BackendError::unsupported("this macOS version no longer provides CGWindowListCreateImage; window screenshots are unavailable")
    })?;
    let null_rect = CgRect {
        origin: CgPoint {
            x: f64::INFINITY,
            y: f64::INFINITY,
        },
        size: CgSize {
            width: 0.0,
            height: 0.0,
        },
    };
    // SAFETY: valid function pointer and arguments.
    let image = unsafe {
        create(
            null_rect,
            INCLUDING_WINDOW,
            window_number,
            BOUNDS_IGNORE_FRAMING | NOMINAL_RESOLUTION,
        )
    };
    if image.is_null() {
        return Err(BackendError::failed(
            "the window could not be captured (it may be minimized or on another Space)",
        ));
    }
    let png = encode_png(image);
    // SAFETY: balances the create call above.
    unsafe { CGImageRelease(image) };
    png
}

fn encode_png(image: CgImageRef) -> BackendResult<Vec<u8>> {
    let uti = CFString::new("public.png");
    // SAFETY: standard ImageIO encode into a mutable CFData; every created
    // object is released before returning.
    unsafe {
        let data = CFDataCreateMutable(ptr::null(), 0);
        if data.is_null() {
            return Err(BackendError::failed(
                "out of memory while encoding the screenshot",
            ));
        }
        let dest =
            CGImageDestinationCreateWithData(data, uti.as_concrete_TypeRef(), 1, ptr::null());
        if dest.is_null() {
            CFRelease(data.cast());
            return Err(BackendError::failed("cannot create a PNG encoder"));
        }
        CGImageDestinationAddImage(dest, image, ptr::null());
        let finished = CGImageDestinationFinalize(dest);
        CFRelease(dest.cast());
        let bytes = if finished {
            let len = CFDataGetLength(data).max(0) as usize;
            let ptr = CFDataGetBytePtr(data);
            Some(std::slice::from_raw_parts(ptr, len).to_vec())
        } else {
            None
        };
        CFRelease(data.cast());
        bytes.ok_or_else(|| BackendError::failed("PNG encoding failed"))
    }
}
