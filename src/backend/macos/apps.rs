//! Running application discovery on macOS.
//!
//! Apps that own windows are found through the window server's window list;
//! names come from the process and its app bundle. No AppKit is involved, so
//! nothing depends on a main run loop being serviced.

use std::collections::HashSet;
use std::ffi::c_void;
use std::path::{Path, PathBuf};

use core_foundation::array::CFArray;
use core_foundation::base::{CFType, TCFType};
use core_foundation::bundle::CFBundle;
use core_foundation::string::CFString;
use core_foundation::url::CFURL;
use core_foundation_sys::array::CFArrayRef;
use core_foundation_sys::base::CFTypeRef;
use core_foundation_sys::bundle::CFBundleGetValueForInfoDictionaryKey;
use core_foundation_sys::dictionary::{CFDictionaryGetValue, CFDictionaryRef};

use super::ax::{scalar, Scalar};
use crate::backend::AppInfo;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFArrayRef;
}

/// One window of the window server's list.
struct ListedWindow {
    pid: u32,
    owner: String,
}

fn dictionary_value(dict: CFDictionaryRef, key: &str) -> Option<CFType> {
    let key = CFString::new(key);
    // SAFETY: `dict` is a valid dictionary and `key` a valid CFString.
    let raw = unsafe { CFDictionaryGetValue(dict, key.as_concrete_TypeRef().cast::<c_void>()) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: the dictionary owns the value; wrap under the get rule (retain).
    Some(unsafe { CFType::wrap_under_get_rule(raw as CFTypeRef) })
}

/// Normal (layer 0) windows of every app, including minimized and off-screen ones.
fn listed_windows() -> Vec<ListedWindow> {
    // kCGWindowListOptionAll, kCGNullWindowID
    // SAFETY: plain call; returns an owned array or null.
    let raw = unsafe { CGWindowListCopyWindowInfo(0, 0) };
    if raw.is_null() {
        return Vec::new();
    }
    // SAFETY: owned array from a Copy function.
    let list: CFArray<CFType> = unsafe { CFArray::wrap_under_create_rule(raw) };
    let mut out = Vec::new();
    for item in list.iter() {
        let dict = item.as_CFTypeRef() as CFDictionaryRef;
        let number = |key: &str| match dictionary_value(dict, key).as_ref().and_then(scalar) {
            Some(Scalar::Number(n)) => Some(n),
            _ => None,
        };
        if number("kCGWindowLayer") != Some(0.0) {
            continue;
        }
        let Some(pid) = number("kCGWindowOwnerPID") else {
            continue;
        };
        let owner = match dictionary_value(dict, "kCGWindowOwnerName")
            .as_ref()
            .and_then(scalar)
        {
            Some(Scalar::Text(s)) => s,
            _ => String::new(),
        };
        out.push(ListedWindow {
            pid: pid as u32,
            owner,
        });
    }
    out
}

fn executable_path(pid: u32) -> Option<PathBuf> {
    let mut buf = vec![0u8; 4096];
    // SAFETY: the buffer is valid for `buf.len()` bytes.
    let n = unsafe { libc::proc_pidpath(pid as i32, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    Some(PathBuf::from(String::from_utf8_lossy(&buf).into_owned()))
}

struct BundleInfo {
    identifier: Option<String>,
    names: Vec<String>,
}

/// The app bundle that contains `exe` (the nearest enclosing `*.app`).
fn bundle_info(exe: &Path) -> Option<BundleInfo> {
    let bundle_path = exe
        .ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))?;
    let bundle = CFBundle::new(CFURL::from_path(bundle_path, true)?)?;
    let value = |key: &str| -> Option<String> {
        let key = CFString::new(key);
        // SAFETY: valid bundle and key; the get-rule result is borrowed from the bundle.
        let raw = unsafe {
            CFBundleGetValueForInfoDictionaryKey(
                bundle.as_concrete_TypeRef(),
                key.as_concrete_TypeRef(),
            )
        };
        if raw.is_null() {
            return None;
        }
        // SAFETY: borrowed object, wrapped under the get rule (retain).
        let cf = unsafe { CFType::wrap_under_get_rule(raw) };
        match scalar(&cf) {
            Some(Scalar::Text(s)) if !s.is_empty() => Some(s),
            _ => None,
        }
    };
    let names = ["CFBundleDisplayName", "CFBundleName", "CFBundleExecutable"]
        .iter()
        .filter_map(|k| value(k))
        .collect();
    Some(BundleInfo {
        identifier: value("CFBundleIdentifier"),
        names,
    })
}

pub(super) fn app_info(pid: u32, owner: String) -> Option<AppInfo> {
    let exe = executable_path(pid)?;
    let process = exe.file_name()?.to_string_lossy().into_owned();
    let bundle = bundle_info(&exe);
    let name = if !owner.is_empty() {
        owner
    } else {
        bundle
            .as_ref()
            .and_then(|b| b.names.first().cloned())
            .unwrap_or_else(|| process.clone())
    };
    let mut aliases: Vec<String> = bundle.as_ref().map(|b| b.names.clone()).unwrap_or_default();
    aliases.retain(|a| *a != name && *a != process);
    aliases.dedup();
    Some(AppInfo {
        name,
        bundle_id: bundle.and_then(|b| b.identifier),
        process,
        pid,
        aliases,
        handle: String::new(),
    })
}

/// The app bundle (`*.app`) that holds the executable of `pid`.
pub(super) fn bundle_path(pid: u32) -> Option<PathBuf> {
    executable_path(pid)?
        .ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
        .map(Path::to_path_buf)
}

/// Apps that currently own at least one window, front-most first.
pub fn running_apps() -> Vec<AppInfo> {
    let mut seen = HashSet::new();
    let own = std::process::id();
    listed_windows()
        .into_iter()
        .filter(|w| w.pid != own && seen.insert(w.pid))
        .filter_map(|w| app_info(w.pid, w.owner))
        .collect()
}
