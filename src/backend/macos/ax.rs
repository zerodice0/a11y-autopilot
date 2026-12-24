//! Thin, safe wrapper over the macOS Accessibility (AX) C API.

use std::ffi::c_void;
use std::hash::{Hash, Hasher};
use std::ptr;

use core_foundation::array::CFArray;
use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_foundation::url::CFURL;
use core_foundation_sys::array::CFArrayRef;
use core_foundation_sys::base::{
    CFEqual, CFGetTypeID, CFHash, CFIndex, CFRelease, CFRetain, CFTypeID, CFTypeRef,
};
use core_foundation_sys::string::CFStringRef;

use crate::backend::{BackendError, ErrorKind};

pub(super) mod events;

pub type AxError = i32;

pub const AX_ERROR_FAILURE: AxError = -25200;
pub const AX_ERROR_ILLEGAL_ARGUMENT: AxError = -25201;
pub const AX_ERROR_INVALID_UI_ELEMENT: AxError = -25202;
pub const AX_ERROR_CANNOT_COMPLETE: AxError = -25204;
pub const AX_ERROR_ATTRIBUTE_UNSUPPORTED: AxError = -25205;
pub const AX_ERROR_ACTION_UNSUPPORTED: AxError = -25206;
pub const AX_ERROR_NOT_IMPLEMENTED: AxError = -25208;
pub const AX_ERROR_API_DISABLED: AxError = -25211;
pub const AX_ERROR_NO_VALUE: AxError = -25212;

/// `kAXValueTypeCGPoint`, `kAXValueTypeCGSize`, `kAXValueTypeCFRange`, `kAXValueTypeAXError`.
const AX_VALUE_TYPE_CG_POINT: u32 = 1;
const AX_VALUE_TYPE_CG_SIZE: u32 = 2;
const AX_VALUE_TYPE_CG_RECT: u32 = 3;
const AX_VALUE_TYPE_CF_RANGE: u32 = 4;
const AX_VALUE_TYPE_AX_ERROR: u32 = 5;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    fn AXUIElementCreateSystemWide() -> CFTypeRef;
    fn AXUIElementCopyAttributeValue(
        element: CFTypeRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> AxError;
    fn AXUIElementCopyParameterizedAttributeValue(
        element: CFTypeRef,
        attribute: CFStringRef,
        parameter: CFTypeRef,
        value: *mut CFTypeRef,
    ) -> AxError;
    fn AXUIElementCopyMultipleAttributeValues(
        element: CFTypeRef,
        attributes: CFArrayRef,
        options: u32,
        values: *mut CFArrayRef,
    ) -> AxError;
    fn AXUIElementCopyAttributeValues(
        element: CFTypeRef,
        attribute: CFStringRef,
        index: CFIndex,
        max_values: CFIndex,
        values: *mut CFArrayRef,
    ) -> AxError;
    fn AXUIElementGetAttributeValueCount(
        element: CFTypeRef,
        attribute: CFStringRef,
        count: *mut CFIndex,
    ) -> AxError;
    fn AXUIElementGetTypeID() -> CFTypeID;
    fn AXUIElementCopyAttributeNames(element: CFTypeRef, names: *mut CFArrayRef) -> AxError;
    fn AXUIElementCopyActionNames(element: CFTypeRef, names: *mut CFArrayRef) -> AxError;
    fn AXUIElementPerformAction(element: CFTypeRef, action: CFStringRef) -> AxError;
    fn AXUIElementIsAttributeSettable(
        element: CFTypeRef,
        attribute: CFStringRef,
        settable: *mut u8,
    ) -> AxError;
    fn AXUIElementSetAttributeValue(
        element: CFTypeRef,
        attribute: CFStringRef,
        value: CFTypeRef,
    ) -> AxError;
    fn AXUIElementGetPid(element: CFTypeRef, pid: *mut i32) -> AxError;
    fn AXUIElementSetMessagingTimeout(element: CFTypeRef, timeout_seconds: f32) -> AxError;
    fn AXValueGetTypeID() -> CFTypeID;
    fn AXValueGetType(value: CFTypeRef) -> u32;
    fn AXValueCreate(kind: u32, value: *const c_void) -> CFTypeRef;
    fn AXValueGetValue(value: CFTypeRef, kind: u32, out: *mut c_void) -> u8;
    fn AXUIElementCopyElementAtPosition(
        element: CFTypeRef,
        x: f32,
        y: f32,
        out: *mut CFTypeRef,
    ) -> AxError;
    /// Private but long stable: the CGWindowID behind a window element.
    fn _AXUIElementGetWindow(element: CFTypeRef, window: *mut u32) -> AxError;
}

pub fn is_process_trusted() -> bool {
    // SAFETY: plain query with no arguments.
    unsafe { AXIsProcessTrusted() != 0 }
}

/// Maps an AX error code to a backend error.
pub fn backend_error(code: AxError, context: &str) -> BackendError {
    let (kind, why) = match code {
        AX_ERROR_INVALID_UI_ELEMENT => (ErrorKind::Stale, "the element no longer exists"),
        AX_ERROR_ATTRIBUTE_UNSUPPORTED | AX_ERROR_ACTION_UNSUPPORTED | AX_ERROR_NOT_IMPLEMENTED => {
            (ErrorKind::Unsupported, "not supported by this element")
        }
        AX_ERROR_API_DISABLED => (
            ErrorKind::Permission,
            "Accessibility access is not granted to the app that launched this server (System Settings > Privacy & Security > Accessibility)",
        ),
        AX_ERROR_CANNOT_COMPLETE => (ErrorKind::Busy, "the app did not answer (busy, hung, or the call timed out)"),
        AX_ERROR_ILLEGAL_ARGUMENT => (ErrorKind::Failed, "the app rejected the argument"),
        AX_ERROR_NO_VALUE => (ErrorKind::Failed, "the element has no value for it"),
        AX_ERROR_FAILURE => (ErrorKind::Failed, "the app reported a failure"),
        _ => (ErrorKind::Failed, "unexpected AX error"),
    };
    BackendError::new(kind, format!("{context}: {why} (AXError {code})"))
}

/// An owned `AXUIElementRef`. Equality and hashing follow `CFEqual`/`CFHash`,
/// which identify the same UI element across separate reads.
pub struct AxElement(CFTypeRef);

// SAFETY: AXUIElementRef is an immutable CF object; the AX API may be called
// from any thread.
unsafe impl Send for AxElement {}
unsafe impl Sync for AxElement {}

impl AxElement {
    /// Retains a borrowed reference (get rule).
    ///
    /// # Safety
    /// `raw` must be a valid CF object.
    unsafe fn from_borrowed(raw: CFTypeRef) -> Self {
        CFRetain(raw);
        Self(raw)
    }

    pub fn application(pid: u32) -> Self {
        // SAFETY: returns an owned reference (never null for a valid call).
        let raw = unsafe { AXUIElementCreateApplication(pid as i32) };
        Self(raw)
    }

    pub fn system_wide() -> Self {
        // SAFETY: returns an owned reference.
        Self(unsafe { AXUIElementCreateSystemWide() })
    }

    pub fn pid(&self) -> Option<u32> {
        let mut pid: i32 = 0;
        // SAFETY: `self.0` is a valid element, `pid` a valid out pointer.
        let err = unsafe { AXUIElementGetPid(self.0, &mut pid) };
        (err == 0).then_some(pid as u32)
    }

    /// Bounds how long a call to this element's app may block.
    pub fn set_timeout(&self, seconds: f32) {
        // SAFETY: valid element.
        unsafe { AXUIElementSetMessagingTimeout(self.0, seconds) };
    }

    /// The CGWindowID of a window element.
    pub fn window_number(&self) -> Option<u32> {
        let mut id: u32 = 0;
        // SAFETY: valid element and out pointer.
        let err = unsafe { _AXUIElementGetWindow(self.0, &mut id) };
        (err == 0 && id != 0).then_some(id)
    }

    /// Reads one attribute. `Ok(None)` means the element has no such value.
    pub fn attribute(&self, name: &str) -> Result<Option<CFType>, AxError> {
        let key = CFString::new(name);
        let mut out: CFTypeRef = ptr::null();
        // SAFETY: valid element, key and out pointer.
        let err =
            unsafe { AXUIElementCopyAttributeValue(self.0, key.as_concrete_TypeRef(), &mut out) };
        match err {
            0 if !out.is_null() => {
                // SAFETY: the Copy function returned an owned reference.
                Ok(Some(unsafe { CFType::wrap_under_create_rule(out) }))
            }
            0 | AX_ERROR_NO_VALUE | AX_ERROR_ATTRIBUTE_UNSUPPORTED | AX_ERROR_NOT_IMPLEMENTED => {
                Ok(None)
            }
            e => Err(e),
        }
    }

    pub fn parameterized(&self, name: &str, parameter: &CFType) -> Option<CFType> {
        let name = CFString::new(name);
        let mut out = ptr::null();
        // SAFETY: the input objects and output pointer are valid for the call.
        let error = unsafe {
            AXUIElementCopyParameterizedAttributeValue(
                self.0,
                name.as_concrete_TypeRef(),
                parameter.as_CFTypeRef(),
                &mut out,
            )
        };
        // SAFETY: the API returns an owned CF value on success.
        (error == 0 && !out.is_null()).then(|| unsafe { CFType::wrap_under_create_rule(out) })
    }

    /// Reads several attributes in one round trip. Attributes the element does
    /// not have come back as `None`.
    pub fn attributes(&self, names: &[&str]) -> Result<Vec<Option<CFType>>, AxError> {
        let array = attribute_keys(names);
        self.attributes_prepared(&array)
    }

    pub(super) fn attributes_prepared(
        &self,
        array: &CFArray<CFString>,
    ) -> Result<Vec<Option<CFType>>, AxError> {
        let count = array.len() as usize;
        let mut out: CFArrayRef = ptr::null();
        // SAFETY: valid element, array and out pointer; options 0 reports
        // per-attribute failures as AXValue error objects instead of stopping.
        let err = unsafe {
            AXUIElementCopyMultipleAttributeValues(self.0, array.as_concrete_TypeRef(), 0, &mut out)
        };
        if err != 0 {
            return Err(err);
        }
        if out.is_null() {
            return Ok(vec![None; count]);
        }
        // SAFETY: owned array returned by the Copy function.
        let values: CFArray<CFType> = unsafe { CFArray::wrap_under_create_rule(out) };
        let mut result: Vec<_> = values
            .iter()
            .take(count)
            .map(|item| (!is_ax_error_value(&item)).then(|| (*item).clone()))
            .collect();
        result.resize_with(count, || None);
        Ok(result)
    }

    /// Up to `limit` elements of a list attribute such as `AXChildren`, plus the
    /// total number of elements.
    pub fn element_list(
        &self,
        name: &str,
        limit: usize,
    ) -> Result<(Vec<AxElement>, usize), AxError> {
        let key = CFString::new(name);
        let mut total: CFIndex = 0;
        if limit == 0 {
            // SAFETY: valid element, key and out pointer.
            let err = unsafe {
                AXUIElementGetAttributeValueCount(self.0, key.as_concrete_TypeRef(), &mut total)
            };
            return match err {
                0 => Ok((Vec::new(), total.max(0) as usize)),
                AX_ERROR_NO_VALUE | AX_ERROR_ATTRIBUTE_UNSUPPORTED | AX_ERROR_NOT_IMPLEMENTED => {
                    Ok((Vec::new(), 0))
                }
                e => Err(e),
            };
        }
        let mut out: CFArrayRef = ptr::null();
        // Ask for one more than `limit` to learn whether the list was cut.
        // SAFETY: valid element, key and out pointer.
        let err = unsafe {
            AXUIElementCopyAttributeValues(
                self.0,
                key.as_concrete_TypeRef(),
                0,
                (limit + 1) as CFIndex,
                &mut out,
            )
        };
        match err {
            0 => {}
            // Asking an empty list for elements from index 0 is reported as an illegal argument.
            AX_ERROR_ILLEGAL_ARGUMENT
            | AX_ERROR_NO_VALUE
            | AX_ERROR_ATTRIBUTE_UNSUPPORTED
            | AX_ERROR_NOT_IMPLEMENTED => return Ok((Vec::new(), 0)),
            e => return Err(e),
        }
        if out.is_null() {
            return Ok((Vec::new(), 0));
        }
        // SAFETY: owned array returned by the Copy function.
        let values: CFArray<CFType> = unsafe { CFArray::wrap_under_create_rule(out) };
        let fetched = values.len() as usize;
        let items: Vec<AxElement> = values
            .iter()
            .take(limit)
            .filter_map(|item| Self::from_cf(&item))
            .collect();
        if fetched <= limit {
            return Ok((items, fetched));
        }
        // SAFETY: valid element, key and out pointer.
        let err = unsafe {
            AXUIElementGetAttributeValueCount(self.0, key.as_concrete_TypeRef(), &mut total)
        };
        let total = if err == 0 {
            (total.max(0) as usize).max(fetched)
        } else {
            fetched
        };
        Ok((items, total))
    }

    /// The frame of the element in global screen points (x, y, width, height), or
    /// `None` when it has no position or size.
    pub fn frame(&self) -> Result<Option<(f64, f64, f64, f64)>, AxError> {
        Ok(frame_from_attributes(
            &self.attributes(&["AXPosition", "AXSize"])?,
        ))
    }

    /// The deepest element at a screen position. Ask the system-wide element
    /// for the element in front across all apps.
    pub fn element_at(&self, x: f64, y: f64) -> Result<Option<AxElement>, AxError> {
        let mut out: CFTypeRef = ptr::null();
        // SAFETY: valid element and out pointer; the coordinates are floats in the API.
        let err = unsafe { AXUIElementCopyElementAtPosition(self.0, x as f32, y as f32, &mut out) };
        match err {
            0 if !out.is_null() => Ok(Some(AxElement(out))),
            0 | AX_ERROR_NO_VALUE | AX_ERROR_ATTRIBUTE_UNSUPPORTED => Ok(None),
            e => Err(e),
        }
    }

    /// Retains a CF value if it holds an AX element.
    pub fn from_cf(cf: &CFType) -> Option<Self> {
        let raw = cf.as_CFTypeRef();
        // SAFETY: valid CF object. The new reference is retained before `cf` drops.
        unsafe { (CFGetTypeID(raw) == AXUIElementGetTypeID()).then(|| Self::from_borrowed(raw)) }
    }

    /// Reads a single element valued attribute (e.g. `AXFocusedApplication`).
    pub fn element_attribute(&self, name: &str) -> Result<Option<AxElement>, AxError> {
        Ok(self.attribute(name)?.as_ref().and_then(Self::from_cf))
    }

    /// Like [`element_attribute`](Self::element_attribute), but an element that
    /// does not have the attribute at all is an error (`AX_ERROR_ATTRIBUTE_UNSUPPORTED`
    /// or `AX_ERROR_NOT_IMPLEMENTED`), so that `Ok(None)` means that it has the
    /// attribute and no value for it (no focused window, say).
    pub fn element_attribute_exact(&self, name: &str) -> Result<Option<AxElement>, AxError> {
        let key = CFString::new(name);
        let mut out: CFTypeRef = ptr::null();
        // SAFETY: valid element, key and out pointer.
        let err =
            unsafe { AXUIElementCopyAttributeValue(self.0, key.as_concrete_TypeRef(), &mut out) };
        match err {
            0 if !out.is_null() => {
                // SAFETY: the Copy function returned an owned CF reference.
                let value = unsafe { CFType::wrap_under_create_rule(out) };
                Ok(Self::from_cf(&value))
            }
            0 | AX_ERROR_NO_VALUE => Ok(None),
            e => Err(e),
        }
    }

    pub fn attribute_names(&self) -> Result<Vec<String>, AxError> {
        self.copy_names(AXUIElementCopyAttributeNames)
    }

    pub fn action_names(&self) -> Result<Vec<String>, AxError> {
        self.copy_names(AXUIElementCopyActionNames)
    }

    fn copy_names(
        &self,
        copy: unsafe extern "C" fn(CFTypeRef, *mut CFArrayRef) -> AxError,
    ) -> Result<Vec<String>, AxError> {
        let mut out: CFArrayRef = ptr::null();
        // SAFETY: both copy functions take a valid element and an out pointer.
        let err = unsafe { copy(self.0, &mut out) };
        if err != 0 {
            return Err(err);
        }
        if out.is_null() {
            return Ok(Vec::new());
        }
        // SAFETY: owned array returned by the Copy function.
        let values: CFArray<CFType> = unsafe { CFArray::wrap_under_create_rule(out) };
        Ok(values
            .iter()
            .filter_map(|item| (*item).downcast::<CFString>().map(|s| s.to_string()))
            .collect())
    }

    pub fn perform(&self, action: &str) -> Result<(), AxError> {
        let name = CFString::new(action);
        // SAFETY: valid element and action string.
        let err = unsafe { AXUIElementPerformAction(self.0, name.as_concrete_TypeRef()) };
        if err == 0 {
            Ok(())
        } else {
            Err(err)
        }
    }

    pub fn settable(&self, name: &str) -> Result<bool, AxError> {
        let key = CFString::new(name);
        let mut settable = 0;
        // SAFETY: the attribute name and output byte outlive the call.
        match unsafe {
            AXUIElementIsAttributeSettable(self.0, key.as_concrete_TypeRef(), &mut settable)
        } {
            0 => Ok(settable != 0),
            AX_ERROR_ATTRIBUTE_UNSUPPORTED | AX_ERROR_NOT_IMPLEMENTED => Ok(false),
            e => Err(e),
        }
    }

    pub fn set_attribute(&self, name: &str, value: &CFType) -> Result<(), AxError> {
        let key = CFString::new(name);
        // SAFETY: valid element, key and value.
        let err = unsafe {
            AXUIElementSetAttributeValue(self.0, key.as_concrete_TypeRef(), value.as_CFTypeRef())
        };
        if err == 0 {
            Ok(())
        } else {
            Err(err)
        }
    }
}

impl Clone for AxElement {
    fn clone(&self) -> Self {
        // SAFETY: `self.0` is a valid CF object.
        unsafe { Self::from_borrowed(self.0) }
    }
}

impl Drop for AxElement {
    fn drop(&mut self) {
        // SAFETY: balances the retain or create that made this value.
        unsafe { CFRelease(self.0) };
    }
}

impl PartialEq for AxElement {
    fn eq(&self, other: &Self) -> bool {
        // SAFETY: both are valid CF objects.
        unsafe { CFEqual(self.0, other.0) != 0 }
    }
}

impl Eq for AxElement {}

impl Hash for AxElement {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // SAFETY: valid CF object.
        state.write_usize(unsafe { CFHash(self.0) });
    }
}

impl std::fmt::Debug for AxElement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AxElement({:p})", self.0)
    }
}

pub(super) fn attribute_keys(names: &[&str]) -> CFArray<CFString> {
    let keys: Vec<CFString> = names.iter().map(|name| CFString::new(name)).collect();
    CFArray::from_CFTypes(&keys)
}

pub(super) fn point_value(x: f64, y: f64) -> Option<CFType> {
    let point = [x, y];
    // SAFETY: this array has the layout of a CGPoint; AXValueCreate copies it.
    let raw = unsafe { AXValueCreate(AX_VALUE_TYPE_CG_POINT, point.as_ptr().cast()) };
    (!raw.is_null()).then(|| unsafe { CFType::wrap_under_create_rule(raw) })
}

pub(super) fn value_range(value: &CFType) -> Option<(isize, isize)> {
    let mut bounds = [0isize; 2];
    // SAFETY: a CFRange consists of two CFIndex values in this exact order.
    let raw = value.as_CFTypeRef();
    (unsafe {
        CFGetTypeID(raw) == AXValueGetTypeID()
            && AXValueGetValue(raw, AX_VALUE_TYPE_CF_RANGE, bounds.as_mut_ptr().cast()) != 0
    })
    .then_some((bounds[0], bounds[1]))
}

pub(super) fn value_rect(value: &CFType) -> Option<[f64; 4]> {
    let mut bounds = [0.0; 4];
    // SAFETY: CGRect consists of two points; the array fits all four doubles.
    let raw = value.as_CFTypeRef();
    (unsafe {
        CFGetTypeID(raw) == AXValueGetTypeID()
            && AXValueGetValue(raw, AX_VALUE_TYPE_CG_RECT, bounds.as_mut_ptr().cast()) != 0
    })
    .then_some(bounds)
}

pub fn frame_from_attributes(values: &[Option<CFType>]) -> Option<(f64, f64, f64, f64)> {
    let (x, y) = ax_value_pair(values.first()?.as_ref()?, AX_VALUE_TYPE_CG_POINT)?;
    let (width, height) = ax_value_pair(values.get(1)?.as_ref()?, AX_VALUE_TYPE_CG_SIZE)?;
    Some((x, y, width, height))
}

/// The two numbers of an `AXValue` that holds a point or a size.
fn ax_value_pair(v: &CFType, kind: u32) -> Option<(f64, f64)> {
    // SAFETY: type queries on a valid CF object; the out buffer has room for two doubles,
    // the layout of CGPoint and CGSize.
    unsafe {
        let raw = v.as_CFTypeRef();
        if CFGetTypeID(raw) != AXValueGetTypeID() || AXValueGetType(raw) != kind {
            return None;
        }
        let mut out = [0f64; 2];
        (AXValueGetValue(raw, kind, out.as_mut_ptr().cast()) != 0).then_some((out[0], out[1]))
    }
}

fn is_ax_error_value(v: &CFType) -> bool {
    // SAFETY: type queries on a valid CF object.
    unsafe {
        let raw = v.as_CFTypeRef();
        CFGetTypeID(raw) == AXValueGetTypeID() && AXValueGetType(raw) == AX_VALUE_TYPE_AX_ERROR
    }
}

/// An attribute value reduced to what the backend uses.
#[derive(Debug, Clone, PartialEq)]
pub enum Scalar {
    Text(String),
    Number(f64),
    Bool(bool),
}

pub fn scalar(v: &CFType) -> Option<Scalar> {
    if let Some(s) = v.downcast::<CFString>() {
        return Some(Scalar::Text(s.to_string()));
    }
    if let Some(b) = v.downcast::<CFBoolean>() {
        return Some(Scalar::Bool(b.into()));
    }
    if let Some(n) = v.downcast::<CFNumber>() {
        return n.to_f64().map(Scalar::Number);
    }
    None
}

pub fn text(v: &Option<CFType>) -> Option<String> {
    match v.as_ref().and_then(scalar) {
        Some(Scalar::Text(s)) => Some(s),
        _ => None,
    }
}

#[repr(C)]
struct CfRange {
    location: isize,
    length: isize,
}

/// Display text for attributes that are not accessibility elements.
pub fn attribute_text(v: &CFType) -> Option<String> {
    if let Some(scalar) = scalar(v) {
        return Some(match scalar {
            Scalar::Text(s) => s,
            Scalar::Number(n) => n.to_string(),
            Scalar::Bool(b) => b.to_string(),
        });
    }
    if let Some(url) = v.downcast::<CFURL>() {
        return Some(url.get_string().to_string());
    }
    let raw = v.as_CFTypeRef();
    // SAFETY: a valid CF object and an output buffer matching CFRange's layout.
    unsafe {
        if CFGetTypeID(raw) == AXValueGetTypeID() && AXValueGetType(raw) == AX_VALUE_TYPE_CF_RANGE {
            let mut range = CfRange {
                location: 0,
                length: 0,
            };
            if AXValueGetValue(
                raw,
                AX_VALUE_TYPE_CF_RANGE,
                (&mut range as *mut CfRange).cast(),
            ) != 0
            {
                return Some(format!("{}+{}", range.location, range.length));
            }
        }
    }
    None
}

/// An `AXValue` holding a `CFRange` (UTF-16 units), as `AXSelectedTextRange` takes.
pub fn range_value(location: isize, length: isize) -> Option<CFType> {
    let range = CfRange { location, length };
    // SAFETY: `range` matches the layout of CFRange; the result is an owned AXValue.
    let raw = unsafe { AXValueCreate(AX_VALUE_TYPE_CF_RANGE, (&range as *const CfRange).cast()) };
    if raw.is_null() {
        None
    } else {
        // SAFETY: AXValueCreate follows the create rule.
        Some(unsafe { CFType::wrap_under_create_rule(raw) })
    }
}
