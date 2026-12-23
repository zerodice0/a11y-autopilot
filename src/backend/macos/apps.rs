//! Running application discovery on macOS.
//!
//! Window server owners include unbundled processes. NSWorkspace adds apps
//! without ordinary windows, including menu bar apps and dialog agents.

use std::collections::HashSet;
use std::ffi::c_void;
use std::path::{Path, PathBuf};

use core_foundation::array::CFArray;
use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::bundle::CFBundle;
use core_foundation::string::CFString;
use core_foundation::url::CFURL;
use core_foundation_sys::array::CFArrayRef;
use core_foundation_sys::base::CFTypeRef;
use core_foundation_sys::bundle::CFBundleGetValueForInfoDictionaryKey;
use core_foundation_sys::dictionary::{CFDictionaryGetValue, CFDictionaryRef};
use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace};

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

fn window_list(option: u32, number: u32) -> Option<CFArray<CFType>> {
    // SAFETY: plain call; returns an owned array or null.
    let raw = unsafe { CGWindowListCopyWindowInfo(option, number) };
    // SAFETY: owned array from a Copy function.
    (!raw.is_null()).then(|| unsafe { CFArray::wrap_under_create_rule(raw) })
}

pub(super) fn window_on_screen(number: u32) -> bool {
    // kCGWindowListOptionIncludingWindow
    window_list(1 << 3, number).is_some_and(|list| {
        list.iter().any(|item| {
            let dict = item.as_CFTypeRef() as CFDictionaryRef;
            dictionary_value(dict, "kCGWindowIsOnscreen")
                .and_then(|v| v.downcast::<CFBoolean>())
                .is_some_and(bool::from)
        })
    })
}

pub(super) fn has_normal_window(pid: u32) -> bool {
    // kCGWindowListOptionOnScreenOnly
    window_list(1, 0).is_some_and(|list| {
        list.iter().any(|item| {
            let dict = item.as_CFTypeRef() as CFDictionaryRef;
            number_value(dict, "kCGWindowOwnerPID") == Some(f64::from(pid))
                && number_value(dict, "kCGWindowLayer") == Some(0.0)
        })
    })
}

fn number_value(dict: CFDictionaryRef, key: &str) -> Option<f64> {
    match dictionary_value(dict, key).as_ref().and_then(scalar) {
        Some(Scalar::Number(n)) => Some(n),
        _ => None,
    }
}

/// Owners of ordinary windows and of visible panels, once per PID.
fn listed_windows() -> Vec<ListedWindow> {
    let Some(list) = window_list(0, 0) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in list.iter() {
        let dict = item.as_CFTypeRef() as CFDictionaryRef;
        let Some(pid) = number_value(dict, "kCGWindowOwnerPID").map(|v| v as u32) else {
            continue;
        };
        if pid == 0 || pid == std::process::id() || seen.contains(&pid) {
            continue;
        }
        if number_value(dict, "kCGWindowLayer") != Some(0.0)
            && !dictionary_value(dict, "kCGWindowIsOnscreen")
                .and_then(|v| v.downcast::<CFBoolean>())
                .is_some_and(bool::from)
        {
            continue;
        }
        seen.insert(pid);
        let owner = match dictionary_value(dict, "kCGWindowOwnerName")
            .as_ref()
            .and_then(scalar)
        {
            Some(Scalar::Text(s)) => s,
            _ => String::new(),
        };
        out.push(ListedWindow { pid, owner });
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
    let mut names: Vec<_> = ["CFBundleDisplayName", "CFBundleName", "CFBundleExecutable"]
        .iter()
        .filter_map(|k| value(k))
        .collect();
    names.extend(
        bundle_path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned()),
    );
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

pub(super) fn running_info(app: &NSRunningApplication) -> Option<AppInfo> {
    let pid = u32::try_from(app.processIdentifier()).ok()?;
    if pid == 0 {
        return None;
    }
    let name = app
        .localizedName()
        .map(|s| s.to_string())
        .unwrap_or_default();
    let id = app.bundleIdentifier().map(|s| s.to_string());
    if let Some(mut info) = app_info(pid, name.clone()) {
        if id.is_some() {
            info.bundle_id = id;
        }
        return Some(info);
    }
    // System agents may be discoverable through Launch Services even when
    // proc_pidpath is unavailable to this user.
    let path = app.executableURL()?.path()?.to_string();
    let process = Path::new(&path).file_name()?.to_string_lossy().into_owned();
    Some(AppInfo {
        name: if name.is_empty() {
            process.clone()
        } else {
            name
        },
        bundle_id: id,
        process,
        pid,
        aliases: Vec::new(),
        handle: String::new(),
    })
}

/// Windows' owners first in stacking order, then running interactive apps.
pub fn running_apps() -> Vec<AppInfo> {
    autoreleasepool(|_| {
        let mut seen = HashSet::new();
        let mut result: Vec<_> = listed_windows()
            .into_iter()
            .filter_map(|w| app_info(w.pid, w.owner))
            .inspect(|app| {
                seen.insert(app.pid);
            })
            .collect();
        for app in &NSWorkspace::sharedWorkspace().runningApplications() {
            let pid = app.processIdentifier() as u32;
            if seen.contains(&pid) || pid == std::process::id() {
                continue;
            }
            let agent = app.bundleIdentifier().is_some_and(|id| {
                let id = id.to_string();
                id.eq_ignore_ascii_case("com.apple.UserNotificationCenter")
                    || id.eq_ignore_ascii_case("com.apple.coreservices.uiagent")
            });
            if app.activationPolicy() != NSApplicationActivationPolicy::Prohibited || agent {
                result.extend(running_info(&app));
            }
        }
        result
    })
}
