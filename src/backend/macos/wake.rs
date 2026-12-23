//! Turns on accessibility for apps that leave it off until a client asks.

use std::collections::HashMap;
use std::mem::{size_of, MaybeUninit};
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;

use super::apps::{app_info, bundle_path};
use super::ax::{AxElement, AX_ERROR_NOT_IMPLEMENTED};
use crate::safety::forbidden_reason;

type ProcessStart = (u64, u64);

struct Attempt {
    start: ProcessStart,
    web_area: bool,
}

static ATTEMPTS: LazyLock<Mutex<HashMap<u32, Attempt>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

enum Wake {
    Manual,
    Enhanced { web_area: bool },
    Role,
}

impl Wake {
    fn web_area(&self) -> bool {
        !matches!(self, Self::Enhanced { web_area: false })
    }

    fn ask(self, element: &AxElement) -> bool {
        let attribute = match self {
            Self::Manual => "AXManualAccessibility",
            Self::Enhanced { .. } => "AXEnhancedUserInterface",
            // Gecko enables its own accessibility service on a role query.
            Self::Role => return matches!(element.attribute("AXRole"), Ok(Some(_))),
        };
        let result = element.set_attribute(attribute, &CFBoolean::true_value().as_CFType());
        // Chromium can handle the request before its AppKit superclass
        // returns AXError.notImplemented for the same attribute.
        result.is_ok()
            || (matches!(self, Self::Enhanced { .. }) && result == Err(AX_ERROR_NOT_IMPLEMENTED))
    }
}

fn process_start(pid: u32) -> Option<ProcessStart> {
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: PROC_PIDTBSDINFO writes at most `size` bytes into this buffer.
    let written = unsafe {
        libc::proc_pidinfo(
            i32::try_from(pid).ok()?,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: the kernel returned a complete proc_bsdinfo.
    let info = unsafe { info.assume_init() };
    Some((info.pbi_start_tvsec, info.pbi_start_tvusec))
}

fn wake_method(bundle: &Path) -> Option<Wake> {
    let frameworks = bundle.join("Contents/Frameworks");
    if frameworks.join("Electron Framework.framework").is_dir() {
        return Some(Wake::Manual);
    }
    if frameworks.join("FlutterMacOS.framework").is_dir() {
        return Some(Wake::Enhanced { web_area: false });
    }
    if bundle.join("Contents/MacOS/XUL").is_file() {
        return Some(Wake::Role);
    }
    for entry in frameworks.read_dir().ok()?.flatten() {
        let name = entry.file_name();
        if matches!(
            name.to_str(),
            Some(
                "Chromium Embedded Framework.framework"
                    | "Chromium Framework.framework"
                    | "Google Chrome Framework.framework"
                    | "Google Chrome Beta Framework.framework"
                    | "Google Chrome Dev Framework.framework"
                    | "Google Chrome Canary Framework.framework"
                    | "Google Chrome for Testing Framework.framework"
                    | "Brave Browser Framework.framework"
                    | "Microsoft Edge Framework.framework"
                    | "Vivaldi Framework.framework"
            )
        ) && entry.path().is_dir()
        {
            return Some(Wake::Enhanced { web_area: true });
        }
    }
    None
}

/// Asks an app to publish its accessibility tree. True when the app was asked
/// just now, so that its tree may still be growing. Chromium and current
/// Electron debounce the request for 2 s; macOS 27.2.1 probes first observed
/// Chrome and Electron renderer nodes in reads ending 2.08–2.31 s later.
pub fn wake_app(pid: u32) -> bool {
    let Some(start) = process_start(pid) else {
        return false;
    };
    if ATTEMPTS
        .lock()
        .unwrap()
        .get(&pid)
        .is_some_and(|attempt| attempt.start == start)
    {
        return false;
    }

    let Some(method) = bundle_path(pid).as_deref().and_then(wake_method) else {
        return false;
    };
    let Some(app) = app_info(pid, String::new()) else {
        return false;
    };
    if app.bundle_id.is_none() || forbidden_reason(&app).is_some() {
        return false;
    }

    let element = AxElement::application(pid);
    element.set_timeout(super::AX_TIMEOUT_SECONDS);
    {
        let mut attempts = ATTEMPTS.lock().unwrap();
        // Recheck in case the PID changed while resolving the bundle, or a
        // concurrent call already reserved the one write to this process.
        if attempts
            .get(&pid)
            .is_some_and(|attempt| attempt.start == start)
            || process_start(pid) != Some(start)
        {
            return false;
        }
        attempts.insert(
            pid,
            Attempt {
                start,
                web_area: method.web_area(),
            },
        );
    }
    method.ask(&element)
}

/// Whether the process asked by `wake_app` publishes renderer content as an
/// `AXWebArea`. Flutter publishes semantics nodes instead.
pub(super) fn waits_for_web_area(pid: u32) -> bool {
    let Some(start) = process_start(pid) else {
        return false;
    };
    ATTEMPTS
        .lock()
        .unwrap()
        .get(&pid)
        .is_some_and(|attempt| attempt.start == start && attempt.web_area)
}
