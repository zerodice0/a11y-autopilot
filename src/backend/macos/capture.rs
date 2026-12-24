//! Isolated window and display capture through the window server.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::LazyLock;

use core_foundation::array::CFArray;
use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::string::CFString;
use core_foundation_sys::array::CFArrayRef;
use core_foundation_sys::dictionary::{CFDictionaryGetValue, CFDictionaryRef};
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_foundation::{NSArray, NSString};

use super::{
    apps,
    ax::{self, AxElement},
    flag,
    synth::{CgPoint, CgRect, CgSize},
};
use crate::backend::{
    BackendError, BackendResult, Capture, CaptureRequest, CaptureSample, CaptureTarget,
    DisplayInfo, ErrorKind, Rect,
};
use crate::image::Pixels;

impl From<Rect> for CgRect {
    fn from(rect: Rect) -> Self {
        Self {
            origin: CgPoint {
                x: rect.x,
                y: rect.y,
            },
            size: CgSize {
                width: rect.width,
                height: rect.height,
            },
        }
    }
}

impl From<CgRect> for Rect {
    fn from(rect: CgRect) -> Self {
        Self::new(
            rect.origin.x,
            rect.origin.y,
            rect.size.width,
            rect.size.height,
        )
    }
}

type CgImage = *mut c_void;
type WindowCapture = unsafe extern "C" fn(CgRect, u32, u32, u32) -> CgImage;
type WindowGroupCapture = unsafe extern "C" fn(CgRect, CFArrayRef, u32) -> CgImage;
type DisplayCapture = unsafe extern "C" fn(u32, CgRect) -> CgImage;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
    fn CGMainDisplayID() -> u32;
    fn CGGetActiveDisplayList(max: u32, ids: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayBounds(display: u32) -> CgRect;
    fn CGDisplayPixelsWide(display: u32) -> usize;
    fn CGImageGetWidth(image: CgImage) -> usize;
    fn CGImageGetHeight(image: CgImage) -> usize;
    fn CGImageRelease(image: CgImage);
    static kCGColorSpaceSRGB: *const c_void;
    fn CGColorSpaceCreateWithName(name: *const c_void) -> *mut c_void;
    fn CGColorSpaceRelease(space: *mut c_void);
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: *mut c_void,
        bitmap_info: u32,
    ) -> *mut c_void;
    fn CGContextSetBlendMode(context: *mut c_void, mode: i32);
    fn CGContextSetInterpolationQuality(context: *mut c_void, quality: i32);
    fn CGContextDrawImage(context: *mut c_void, rect: CgRect, image: CgImage);
    fn CGContextRelease(context: *mut c_void);
}

fn window_capture() -> Option<WindowCapture> {
    // SAFETY: CoreGraphics is loaded; the dynamically resolved symbol has this C signature.
    static SYMBOL: LazyLock<Option<WindowCapture>> = LazyLock::new(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_DEFAULT, c"CGWindowListCreateImage".as_ptr());
        (!sym.is_null()).then(|| std::mem::transmute::<*mut c_void, WindowCapture>(sym))
    });
    *SYMBOL
}

fn window_group_capture() -> Option<WindowGroupCapture> {
    // SAFETY: CoreGraphics is loaded; the dynamically resolved symbol has this C signature.
    unsafe {
        let sym = libc::dlsym(
            libc::RTLD_DEFAULT,
            c"CGWindowListCreateImageFromArray".as_ptr(),
        );
        (!sym.is_null()).then(|| std::mem::transmute::<*mut c_void, WindowGroupCapture>(sym))
    }
}

fn display_capture() -> Option<DisplayCapture> {
    // SAFETY: CoreGraphics is loaded; the dynamically resolved symbol has this C signature.
    static SYMBOL: LazyLock<Option<DisplayCapture>> = LazyLock::new(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_DEFAULT, c"CGDisplayCreateImageForRect".as_ptr());
        (!sym.is_null()).then(|| std::mem::transmute::<*mut c_void, DisplayCapture>(sym))
    });
    *SYMBOL
}

pub fn support() -> Result<(), String> {
    if !screen_recording_granted() {
        Err("enable Screen Recording for the app that launched this server (System Settings > Privacy & Security > Screen & System Audio Recording)".into())
    } else if window_capture().is_none() || display_capture().is_none() {
        Err("this macOS version no longer provides the CoreGraphics screen capture APIs".into())
    } else {
        Ok(())
    }
}

/// Nonprompting Screen Recording permission check.
pub fn screen_recording_granted() -> bool {
    // SAFETY: plain permission query; it does not prompt.
    unsafe { CGPreflightScreenCaptureAccess() }
}

pub fn screen_locked() -> Option<bool> {
    // SAFETY: Copy returns an owned dictionary or null; it retains its entries until released.
    unsafe {
        let raw = CGSessionCopyCurrentDictionary();
        if raw.is_null() {
            return None;
        }
        let session = CFType::wrap_under_create_rule(raw.cast());
        let key = CFString::new("CGSSessionScreenIsLocked");
        let value = CFDictionaryGetValue(raw, key.as_CFTypeRef());
        let locked = !value.is_null()
            && CFType::wrap_under_get_rule(value)
                .downcast::<CFBoolean>()
                .is_some_and(bool::from);
        drop(session);
        Some(locked)
    }
}

fn screen_metadata() -> HashMap<u32, (String, f64)> {
    // NSScreen returns a snapshot and these selectors only read display metadata;
    // no NSApplication, view, window, or event loop is involved.
    autoreleasepool(|_| {
        let mut info = HashMap::new();
        // SAFETY: documented AppKit/Foundation selectors. No objects leave this thread.
        unsafe {
            let screens: Retained<NSArray<AnyObject>> = msg_send![class!(NSScreen), screens];
            let key = NSString::from_str("NSScreenNumber");
            for screen in &screens {
                let descriptions: Retained<AnyObject> = msg_send![&screen, deviceDescription];
                let number: Option<Retained<AnyObject>> =
                    msg_send![&descriptions, objectForKey: &*key];
                if let Some(number) = number {
                    let id: u32 = msg_send![&number, unsignedIntValue];
                    let name: Retained<NSString> = msg_send![&screen, localizedName];
                    let scale: f64 = msg_send![&screen, backingScaleFactor];
                    info.insert(id, (name.to_string(), scale));
                }
            }
        }
        info
    })
}

pub fn displays() -> BackendResult<Vec<DisplayInfo>> {
    let mut count = 0;
    // SAFETY: null id array asks for the display count only.
    if unsafe { CGGetActiveDisplayList(0, ptr::null_mut(), &mut count) } != 0 {
        return Err(BackendError::failed("could not list active displays"));
    }
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut ids = vec![0; count as usize];
    // SAFETY: the buffer holds `count` display ids.
    if unsafe { CGGetActiveDisplayList(count, ids.as_mut_ptr(), &mut count) } != 0 {
        return Err(BackendError::failed(
            "could not read the active display ids",
        ));
    }
    let mut names = screen_metadata();
    // SAFETY: only reads the primary display id.
    let primary_id = unsafe { CGMainDisplayID() };
    Ok(ids
        .into_iter()
        .take(count as usize)
        .filter_map(|id| {
            // SAFETY: id from the display server; disconnected ids produce an empty rectangle.
            let bounds: Rect = unsafe { CGDisplayBounds(id) }.into();
            if !bounds.is_usable() {
                return None;
            }
            let (name, scale) = names.remove(&id).unwrap_or_else(|| {
                // AppKit can omit displays as the layout changes; retain the CoreGraphics geometry.
                // SAFETY: the display server accepts the display id.
                let pixels = unsafe { CGDisplayPixelsWide(id) };
                (
                    format!("Display {id}"),
                    (pixels as f64 / bounds.width).max(1.0),
                )
            });
            Some(DisplayInfo {
                id: id.to_string(),
                name,
                bounds,
                scale,
                primary: id == primary_id,
            })
        })
        .collect())
}

/// Clip a requested region before asking the window server for integral points.
fn capture_area(bounds: Rect, region: Option<Rect>) -> BackendResult<Rect> {
    let rect = if let Some(region) = region {
        let left = region.x.floor().max(bounds.x);
        let top = region.y.floor().max(bounds.y);
        let right = (region.x + region.width)
            .ceil()
            .min(bounds.x + bounds.width);
        let bottom = (region.y + region.height)
            .ceil()
            .min(bounds.y + bounds.height);
        Rect::new(left, top, right - left, bottom - top)
    } else {
        bounds
    };
    if rect.is_usable() {
        Ok(rect)
    } else {
        Err(BackendError::failed(
            "the capture region lies outside its target",
        ))
    }
}

fn rect_for(el: &AxElement) -> Option<Rect> {
    el.frame()
        .ok()
        .flatten()
        .map(|(x, y, width, height)| Rect::new(x, y, width, height))
}

fn attached_sheets(window: &AxElement) -> Vec<AxElement> {
    if let Ok((sheets, _)) = window.element_list("AXSheets", 32) {
        if !sheets.is_empty() {
            return sheets;
        }
    }
    window
        .element_list("AXChildren", 256)
        .map(|(children, _)| {
            let is_sheet =
                super::ordered_queries(&children, (children.len() / 24).min(8), |child| {
                    ax::text(&child.attribute("AXRole").ok().flatten()).as_deref()
                        == Some("AXSheet")
                });
            children
                .into_iter()
                .zip(is_sheet)
                .filter_map(|(child, is_sheet)| is_sheet.then_some(child))
                .collect()
        })
        .unwrap_or_default()
}

fn window_image(
    element: &AxElement,
    number: u32,
    bounds: Rect,
    area: Rect,
    native: bool,
) -> BackendResult<(CgImage, Option<String>)> {
    let capture = window_capture().ok_or_else(|| {
        BackendError::unsupported(
            "this macOS version no longer provides window capture through CoreGraphics",
        )
    })?;
    // kCGWindowImageBoundsIgnoreFraming plus either BestResolution or NominalResolution.
    let options = 1 | if native { 1 << 3 } else { 1 << 4 };
    let sheets = attached_sheets(element);
    let mut ids = Vec::new();
    let mut clipped = false;
    let mut separate_sheet_missing = false;
    for sheet in sheets {
        if sheet.pid() != element.pid() {
            separate_sheet_missing = true;
            continue;
        }
        if let Some(rect) = rect_for(&sheet) {
            clipped |= rect.x < bounds.x
                || rect.y < bounds.y
                || rect.x + rect.width > bounds.x + bounds.width
                || rect.y + rect.height > bounds.y + bounds.height;
        }
        match sheet.window_number() {
            Some(id) if id != number && !ids.contains(&(id as usize)) => ids.push(id as usize),
            None => separate_sheet_missing = true,
            _ => {}
        }
    }
    let mut result = ptr::null_mut();
    if !ids.is_empty() {
        if let Some(capture) = window_group_capture() {
            ids.push(number as usize);
            // This API takes CGWindowID values in an array with no CF object callbacks.
            let ids = CFArray::from_copyable(&ids);
            // SAFETY: valid function pointer, integral capture area and window id array.
            result = unsafe { capture(area.into(), ids.as_concrete_TypeRef(), options) };
        }
        separate_sheet_missing |= result.is_null();
    }
    if result.is_null() {
        // kCGWindowListOptionIncludingWindow: no unrelated windows, menus or shadows.
        // SAFETY: valid function pointer, capture rectangle, window id and flags.
        result = unsafe { capture(area.into(), 1 << 3, number, options) };
    }
    let note = if separate_sheet_missing {
        Some("macOS did not expose every attached sheet as a capturable window; the capture may omit a sheet.")
    } else if clipped {
        Some("The attached sheet extends beyond its window; the capture is cut at the window's edge.")
    } else {
        None
    };
    Ok((result, note.map(str::to_string)))
}

pub fn capture(request: &CaptureRequest<'_, AxElement>) -> BackendResult<Capture> {
    sample(request).map(|(capture, _)| capture)
}

pub(super) fn sample(request: &CaptureRequest<'_, AxElement>) -> BackendResult<CaptureSample> {
    if !screen_recording_granted() {
        return Err(BackendError::new(ErrorKind::Permission,
            "enable Screen Recording for the app that launched this server (System Settings > Privacy & Security > Screen & System Audio Recording)"));
    }
    let native = |area: Rect| {
        request.region.is_some()
            || (f64::from(request.max_size.0) > area.width
                && f64::from(request.max_size.1) > area.height)
    };
    let (raw, area, use_native, note, window) = match request.target {
        CaptureTarget::Window(window) => {
            let geometry = window
                .element
                .attributes(&["AXPosition", "AXSize", "AXMinimized"])
                .map_err(|err| ax::backend_error(err, "reading the window's frame"))?;
            if flag(&geometry[2]) == Some(true) {
                return Err(BackendError::failed(
                    "the window is minimized; restore it before capturing",
                ));
            }
            let number = window.element.window_number().ok_or_else(|| {
                BackendError::failed("cannot determine the window server id of this window")
            })?;
            let bounds = ax::frame_from_attributes(&geometry)
                .map(|(x, y, width, height)| Rect::new(x, y, width, height))
                .ok_or_else(|| BackendError::failed("cannot determine the window's frame"))?;
            let area = capture_area(bounds, request.region)?;
            let use_native = native(area);
            let (raw, mut note) = window_image(&window.element, number, bounds, area, use_native)?;
            let onscreen = apps::window_on_screen(number);
            if raw.is_null() && !onscreen {
                return Err(BackendError::failed("the window is hidden or on another Space and could not be captured there; show it on the current Space first"));
            }
            if !onscreen {
                // The window server keeps the contents of windows it does not show.
                const OFF_SCREEN: &str =
                    "The window is hidden or on another Space; this is what it showed last.";
                note = Some(match note {
                    Some(note) => format!("{OFF_SCREEN} {note}"),
                    None => OFF_SCREEN.to_string(),
                });
            }
            (raw, area, use_native, note, Some(bounds))
        }
        CaptureTarget::Display(display) => {
            let id: u32 = display
                .id
                .parse()
                .map_err(|_| BackendError::failed("invalid macOS display id"))?;
            // SAFETY: reads the live bounds; no display returns an empty rectangle.
            let bounds: Rect = unsafe { CGDisplayBounds(id) }.into();
            if bounds != display.bounds {
                return Err(BackendError::stale(
                    "the display moved, resized, or disconnected; list displays again",
                ));
            }
            let area = capture_area(bounds, request.region)?;
            let local = Rect::new(
                area.x - bounds.x,
                area.y - bounds.y,
                area.width,
                area.height,
            );
            let capture = display_capture().ok_or_else(|| {
                BackendError::unsupported(
                    "this macOS version no longer provides display capture through CoreGraphics",
                )
            })?;
            // SAFETY: valid display id and rectangle in display-local coordinates.
            (
                unsafe { capture(id, local.into()) },
                area,
                native(area),
                None,
                None,
            )
        }
    };
    if raw.is_null() {
        return Err(BackendError::failed("the window server could not capture this target; check that it is still on screen and that screen capture is permitted"));
    }
    let image = OwnedImage(raw);
    let pixels = to_rgba(&image, (!use_native).then_some(area), request.max_size)?;
    Ok((
        Capture {
            pixels,
            area: Some(area),
            note,
        },
        window,
    ))
}

struct OwnedImage(CgImage);

impl Drop for OwnedImage {
    fn drop(&mut self) {
        // SAFETY: balances the capture function's create rule.
        unsafe { CGImageRelease(self.0) }
    }
}

fn to_rgba(
    image: &OwnedImage,
    nominal: Option<Rect>,
    max_size: (u32, u32),
) -> BackendResult<Pixels> {
    // SAFETY: image is owned; CoreGraphics writes only to the exact-size RGBA buffer.
    unsafe {
        let (mut width, mut height) = (CGImageGetWidth(image.0), CGImageGetHeight(image.0));
        if let Some(area) = nominal {
            width = width.min(area.width.round() as usize);
            height = height.min(area.height.round() as usize);
        }
        let scale = (f64::from(max_size.0.max(1)) / width as f64)
            .min(f64::from(max_size.1.max(1)) / height as f64);
        if scale < 1.0 {
            width = (width as f64 * scale).round().max(1.0) as usize;
            height = (height as f64 * scale).round().max(1.0) as usize;
        }
        let size = width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .filter(|&n| n > 0)
            .ok_or_else(|| BackendError::failed("the screenshot has invalid pixel dimensions"))?;
        let mut rgba = vec![0u8; size];
        let space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        if space.is_null() {
            return Err(BackendError::failed(
                "cannot create the screenshot color space",
            ));
        }
        // kCGBitmapByteOrder32Big | kCGImageAlphaPremultipliedLast gives RGBA bytes.
        let context = CGBitmapContextCreate(
            rgba.as_mut_ptr().cast(),
            width,
            height,
            8,
            width * 4,
            space,
            0x4001,
        );
        CGColorSpaceRelease(space);
        if context.is_null() {
            return Err(BackendError::failed(
                "cannot create the screenshot's RGBA buffer",
            ));
        }
        CGContextSetBlendMode(context, 17); // kCGBlendModeCopy
                                            // Resize in the color conversion instead of allocating a native RGBA
                                            // buffer and making a separate scaling pass over it.
        if scale < 1.0 {
            CGContextSetInterpolationQuality(context, 4); // kCGInterpolationMedium
        }
        CGContextDrawImage(
            context,
            Rect::new(0.0, 0.0, width as f64, height as f64).into(),
            image.0,
        );
        CGContextRelease(context);
        for px in rgba.chunks_exact_mut(4) {
            let alpha = u16::from(px[3]);
            if alpha > 0 && alpha < 255 {
                for channel in &mut px[..3] {
                    *channel = ((u16::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
                }
            }
        }
        Pixels::new(width as u32, height as u32, rgba)
            .ok_or_else(|| BackendError::failed("invalid screenshot buffer"))
    }
}

#[cfg(test)]
mod tests {
    use super::capture_area;
    use crate::backend::Rect;

    #[test]
    fn zoom_clips_integral_capture_to_negative_origin_display() {
        let display = Rect::new(-1200.0, -120.0, 1200.0, 1920.0);
        let region = Rect::new(-1210.5, 1790.3, 20.1, 30.0);
        assert_eq!(
            capture_area(display, Some(region)).unwrap(),
            Rect::new(-1200.0, 1790.0, 10.0, 10.0)
        );
        assert!(capture_area(display, Some(Rect::new(10.0, 0.0, 30.0, 30.0))).is_err());
    }
}
