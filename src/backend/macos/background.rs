//! Per-process Quartz input with process-local AppKit focus. WindowServer's
//! foreground application and the real pointer are not used for delivery.

use std::cell::RefCell;
use std::ffi::CStr;
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant};

use core_foundation::array::CFArray;
use core_foundation::base::{CFType, TCFType};
use core_foundation_sys::array::CFArrayRef;
use core_foundation_sys::dictionary::{CFDictionaryGetValue, CFDictionaryRef};
use core_foundation_sys::string::CFStringRef;
use objc2_app_kit::NSScreenSaverWindowLevel;

use super::ax::{scalar, text, AxElement, Scalar};
use super::remote_screen::RemoteScreen;
use super::synth::{self, CgEventRef, CgPoint, CgRect, Route, Synth, WindowRoute};
use super::takeover::{self, check_focused_element, key_window, KeyWindow};
use crate::backend::takeover::{Button, ClickOpts, DragOpts, StopCheck, TextTransaction};
use crate::backend::{
    Backend, InputSession, Rect, TakeoverError, TakeoverErrorKind as Kind, WindowInfo,
};
use crate::keys::{Key, KeyCombo, Modifiers};
use crate::safety;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, window: u32) -> CFArrayRef;
    static kCGWindowNumber: CFStringRef;
    static kCGWindowOwnerPID: CFStringRef;
    static kCGWindowBounds: CFStringRef;
    static kCGWindowLayer: CFStringRef;
    static kCGWindowIsOnscreen: CFStringRef;
    fn CGRectMakeWithDictionaryRepresentation(dict: CFDictionaryRef, rect: *mut CgRect) -> bool;
    fn CGEventSourceCounterForEventType(state: i32, event: u32) -> u32;
}

type Psn = [u32; 2];
type PidToPsn = unsafe extern "C" fn(i32, *mut Psn) -> i32;
type PsnToPid = unsafe extern "C" fn(*const Psn, *mut i32) -> i32;
type FrontPsn = unsafe extern "C" fn(*mut Psn) -> i32;
type KeyboardPsn = unsafe extern "C" fn(*mut Psn, *mut u8) -> i32;
type PostRecord = unsafe extern "C" fn(*const Psn, *const u8) -> i32;
type SetFront = unsafe extern "C" fn(*const Psn, u32, u32) -> i32;
type FindPointerWindow =
    unsafe extern "C" fn(i32, i32, i32, i32, *mut CgPoint, *mut CgPoint, *mut u32, *mut i32) -> i32;
type ConnectionPid = unsafe extern "C" fn(i32, *mut i32) -> i32;
type WindowTags = unsafe extern "C" fn(u32, u32, *mut u32, usize) -> i32;

struct PointerHitApi {
    connection: unsafe extern "C" fn() -> i32,
    window_at: FindPointerWindow,
    owner_pid: ConnectionPid,
}

static POINTER_HIT: LazyLock<Option<PointerHitApi>> = LazyLock::new(|| {
    Some(PointerHitApi {
        connection: symbol(c"SLSMainConnectionID")?,
        window_at: symbol(c"SLSFindWindowAndOwner")?,
        owner_pid: symbol(c"SLSConnectionGetPID")?,
    })
});

struct Foreground {
    front: FrontPsn,
    to_pid: PsnToPid,
    keyboard: Option<KeyboardPsn>,
}

struct SkyLight {
    set_local: unsafe extern "C" fn(CgEventRef, CgPoint),
    set_field: unsafe extern "C" fn(CgEventRef, u32, i64),
    connection: unsafe extern "C" fn() -> u32,
    to_psn: PidToPsn,
    post_record: PostRecord,
    set_front: SetFront,
}

pub(super) fn symbol<T: Copy>(name: &CStr) -> Option<T> {
    // SAFETY: the framework path is static; its handle is intentionally kept
    // for the life of the process. Each caller supplies the symbol's exact ABI.
    static LOADED: LazyLock<bool> = LazyLock::new(|| unsafe {
        !libc::dlopen(
            c"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_GLOBAL,
        )
        .is_null()
    });
    if !*LOADED {
        return None;
    }
    // SAFETY: `name` is NUL-terminated; the symbols stay loaded.
    let raw = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    // SAFETY: all invocations use the named symbol's function-pointer type.
    (!raw.is_null()).then(|| unsafe { std::mem::transmute_copy(&raw) })
}

static FRONT: LazyLock<Option<Foreground>> = LazyLock::new(|| {
    Some(Foreground {
        front: symbol(c"_SLPSGetFrontProcess")?,
        to_pid: symbol(c"GetProcessPID")?,
        keyboard: symbol(c"SLPSGetKeyFocusProcess"),
    })
});

static SKY: LazyLock<Option<SkyLight>> = LazyLock::new(|| {
    Some(SkyLight {
        set_local: symbol(c"CGEventSetWindowLocation")?,
        set_field: symbol(c"SLEventSetIntegerValueField")?,
        connection: symbol(c"CGSMainConnectionID")?,
        to_psn: symbol(c"GetProcessForPID")?,
        post_record: symbol(c"SLPSPostEventRecordTo")?,
        set_front: symbol(c"_SLPSSetFrontProcessWithOptions")?,
    })
});

pub(super) fn native_front_pid() -> Option<u32> {
    let spi = FRONT.as_ref()?;
    let mut psn = [0; 2];
    let mut pid = 0;
    // SAFETY: both out-pointers are writable and have the expected size.
    (unsafe { (spi.front)(&mut psn) == 0 && (spi.to_pid)(&psn, &mut pid) == 0 } && pid > 0)
        .then_some(pid as u32)
}

pub(super) fn keyboard_pid() -> Option<u32> {
    let spi = FRONT.as_ref()?;
    let keyboard = spi.keyboard?;
    let mut psn = [0; 2];
    let mut status = 0;
    let mut pid = 0;
    // SAFETY: the keyboard query writes the PSN and one status byte.
    (unsafe { keyboard(&mut psn, &mut status) == 0 && (spi.to_pid)(&psn, &mut pid) == 0 }
        && pid > 0)
        .then_some(pid as u32)
}

pub(super) struct OnscreenWindow {
    pub number: u32,
    pub pid: u32,
    pub rect: Rect,
    pub layer: i32,
}

/// Front-to-back windows in the visible Spaces, without reading their titles.
pub(super) fn onscreen_windows() -> Option<Vec<OnscreenWindow>> {
    let windows = window_list(1, 0)?;
    Some(
        windows
            .iter()
            .filter_map(|window| window_info(&window))
            .collect(),
    )
}

/// Returns the window number and PID that receive the pointer event.
pub(super) fn pointer_window_at(mut at: CgPoint) -> Result<Option<(u32, u32)>, TakeoverError> {
    if let Some(api) = POINTER_HIT.as_ref() {
        let (mut number, mut owner, mut pid) = (0, 0, 0);
        let mut local = CgPoint::default();
        // SAFETY: these read-only WindowServer calls receive live out pointers.
        // The search starts at the front and follows the native hit regions,
        // including windows that are visually opaque but ignore mouse input.
        let status = unsafe {
            (api.window_at)(
                (api.connection)(),
                0,
                1,
                0,
                &mut at,
                &mut local,
                &mut number,
                &mut owner,
            )
        };
        if status == 0 {
            if number == 0 {
                return Ok(None);
            }
            if unsafe { (api.owner_pid)(owner, &mut pid) } == 0
                && pid > 0
                && !crate::overlay::owns_surface(pid)
            {
                return Ok(Some((number, pid as u32)));
            }
        }
    }
    // A rectangle or its compositing alpha does not prove that mouse input
    // passes through. Without native hit regions, skip only explicit tags.
    static GET_TAGS: LazyLock<Option<WindowTags>> = LazyLock::new(|| symbol(c"SLSGetWindowTags"));
    let tag_query = GET_TAGS.zip(SKY.as_ref()).map(|(get, sky)| {
        // SAFETY: the connection query has no inputs.
        (get, unsafe { (sky.connection)() })
    });
    let windows = window_list(1 | 16, 0)
        .ok_or_else(|| TakeoverError::failed("cannot read the WindowServer stacking order"))?;
    Ok(windows.iter().find_map(|entry| {
        let window = window_info(&entry).filter(|window| {
            window.rect.contains(at.x, at.y) && !crate::overlay::owns_surface(window.pid as i32)
        })?;
        let ignores = tag_query.is_some_and(|(get, connection)| {
            let mut tags = [0u32; 2];
            // SAFETY: the getter writes at most the two supplied 32-bit words.
            let status = unsafe { get(connection, window.number, tags.as_mut_ptr(), 64) };
            const IGNORE_FOR_EVENTS: u32 = 1 << 9;
            const OPAQUE_FOR_EVENTS: u32 = 1 << 10;
            status == 0 && tags[0] & (IGNORE_FOR_EVENTS | OPAQUE_FOR_EVENTS) == IGNORE_FOR_EVENTS
        });
        (!ignores).then_some((window.number, window.pid))
    }))
}

/// Activation may switch Spaces after the banner confirmed its first draw.
pub(super) fn banner_visible(pid: u32) -> bool {
    let displays = synth::display_bounds();
    if displays.is_empty() {
        return false;
    }
    let Some(windows) = window_list(1, 0) else {
        return false;
    };
    let mut covered = 0u32;
    for entry in windows.iter() {
        let dict = entry.as_CFTypeRef() as CFDictionaryRef;
        // SAFETY: both immutable keys and the dictionary from the snapshot are live.
        if !matches!(
            window_field(dict, unsafe { kCGWindowOwnerPID }).as_ref().and_then(scalar),
            Some(Scalar::Number(owner)) if owner == f64::from(pid)
        ) || !matches!(
            window_field(dict, unsafe { kCGWindowIsOnscreen })
                .as_ref()
                .and_then(scalar),
            Some(Scalar::Bool(true))
        ) {
            continue;
        }
        let Some(window) = window_info(&entry) else {
            continue;
        };
        if window.layer != NSScreenSaverWindowLevel as i32 {
            continue;
        }
        for (i, display) in displays.iter().enumerate() {
            let rect = window.rect;
            if (rect.x - display.origin.x).abs() <= 1.0
                && (rect.width - display.size.width).abs() <= 1.0
                && rect.y >= display.origin.y - 1.0
                && rect.y + rect.height <= display.origin.y + display.size.height + 1.0
                && rect.height > 0.0
            {
                covered |= 1 << i;
            }
        }
    }
    covered.count_ones() as usize == displays.len()
}

pub(super) fn current_window(number: u32) -> Option<OnscreenWindow> {
    // kCGWindowListOptionIncludingWindow names one window, regardless of Space.
    let windows = window_list(8, number)?;
    windows
        .iter()
        .next()
        .and_then(|window| window_info(&window))
}

fn window_list(flags: u32, number: u32) -> Option<CFArray<CFType>> {
    // SAFETY: these calls either list visible windows or name a single window.
    let raw = unsafe { CGWindowListCopyWindowInfo(flags, number) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: the Copy result is owned and contains window dictionaries.
    Some(unsafe { CFArray::wrap_under_create_rule(raw) })
}

fn window_field(dict: CFDictionaryRef, key: CFStringRef) -> Option<CFType> {
    // SAFETY: the snapshot keeps the borrowed property valid.
    let raw = unsafe { CFDictionaryGetValue(dict, key.cast()) };
    (!raw.is_null()).then(|| unsafe { CFType::wrap_under_get_rule(raw.cast()) })
}

fn window_info(entry: &CFType) -> Option<OnscreenWindow> {
    let dict = entry.as_CFTypeRef() as CFDictionaryRef;
    // SAFETY: these documented keys are immutable, process-lived CFStrings.
    let [id, owner, bounds, layer] = unsafe {
        [
            kCGWindowNumber,
            kCGWindowOwnerPID,
            kCGWindowBounds,
            kCGWindowLayer,
        ]
    };
    // SAFETY: the dictionary and key are valid for the duration of the lookup.
    let get = |key: CFStringRef| unsafe { CFDictionaryGetValue(dict, key.cast()) };
    let number = |key| {
        let raw = get(key);
        if raw.is_null() {
            return None;
        }
        // SAFETY: the list keeps its borrowed dictionary values alive.
        match scalar(&unsafe { CFType::wrap_under_get_rule(raw.cast()) }) {
            Some(Scalar::Number(n)) => Some(n),
            _ => None,
        }
    };
    let bounds: CFDictionaryRef = get(bounds).cast();
    let mut rect = CgRect::default();
    // SAFETY: the bounds value is a CGRect dictionary and `rect` is writable.
    if bounds.is_null() || !unsafe { CGRectMakeWithDictionaryRepresentation(bounds, &mut rect) } {
        return None;
    }
    Some(OnscreenWindow {
        number: number(id)? as u32,
        pid: number(owner)? as u32,
        rect: Rect::new(
            rect.origin.x,
            rect.origin.y,
            rect.size.width,
            rect.size.height,
        ),
        layer: number(layer)? as i32,
    })
}

fn unavailable(reason: impl Into<String>) -> TakeoverError {
    TakeoverError::new(Kind::BackgroundUnavailable, reason)
}

pub fn support() -> Result<(), TakeoverError> {
    if !synth::post_access_granted() || !super::ax::is_process_trusted() {
        return Err(unavailable(
            "grant Accessibility access to post background input",
        ));
    }
    if FRONT.is_none() || SKY.is_none() {
        return Err(unavailable(
            "the SkyLight window routing or focus symbols are unavailable on this macOS release",
        ));
    }
    Ok(())
}

fn focused_window(app: &AxElement) -> Option<AxElement> {
    app.element_attribute_exact("AXFocusedWindow")
        .ok()
        .flatten()
}

fn ax_bool(element: &AxElement, name: &str) -> Option<bool> {
    match element
        .attribute(name)
        .ok()
        .flatten()
        .as_ref()
        .and_then(scalar)
    {
        Some(Scalar::Bool(b)) => Some(b),
        Some(Scalar::Number(n)) => Some(n != 0.0),
        _ => None,
    }
}

fn check_password(app: &AxElement) -> Result<(), TakeoverError> {
    check_focused_element(app).map_err(|error| {
        if error.kind == Kind::Failed {
            unavailable(error.message)
        } else {
            error
        }
    })
}

fn key_record(number: u32, kind: u8) -> [u8; 248] {
    let mut record = [0; 248];
    record[4] = 248;
    record[8] = kind;
    record[0x20..0x30].fill(0xff);
    record[0x3a] = 0x10;
    record[0x3c..0x40].copy_from_slice(&number.to_le_bytes());
    record
}

impl SkyLight {
    fn psn(&self, pid: u32) -> Option<Psn> {
        let mut psn = [0; 2];
        // SAFETY: `psn` is writable and has the expected 8-byte size.
        (unsafe { (self.to_psn)(pid as i32, &mut psn) } == 0).then_some(psn)
    }

    fn restore_key(&self, psn: Psn, number: u32) -> bool {
        let records = [key_record(number, 1), key_record(number, 2)];
        // SAFETY: both records are the full 248-byte SkyLight record, and the
        // second record (release) is sent even if the first one is refused.
        let [down, up] = records.map(|record| unsafe { (self.post_record)(&psn, record.as_ptr()) });
        down == 0 && up == 0
    }

    fn restore_front(&self, pid: u32, window: Option<&AxElement>) -> Result<(), TakeoverError> {
        let psn = self.psn(pid).ok_or_else(|| {
            TakeoverError::failed("the user's previous app is no longer available")
        })?;
        let number = window.and_then(AxElement::window_number).unwrap_or(0);
        // SAFETY: the PSN identifies the user's previous app. kCPSNoWindows
        // restores its front status without bringing all its windows up.
        if unsafe { (self.set_front)(&psn, number, 0x400) } != 0 {
            return Err(TakeoverError::failed(
                "WindowServer refused to restore the user's previous app",
            ));
        }
        let app = AxElement::application(pid);
        app.set_timeout(0.15);
        let deadline = Instant::now() + Duration::from_millis(250);
        let mut requested_key = false;
        loop {
            if native_front_pid() == Some(pid) {
                let Some(window) = window else { return Ok(()) };
                if key_window(&app, window) == KeyWindow::Target
                    && keyboard_pid().is_none_or(|owner| owner == pid)
                {
                    return Ok(());
                }
                if !requested_key {
                    requested_key = true;
                    if number == 0 || !self.restore_key(psn, number) {
                        break;
                    }
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        Err(TakeoverError::failed(
            "the user's previous app or key window did not return",
        ))
    }
}

/// Input indicating the user may have chosen a new window or app, not text
/// typed into the current app. HID counters exclude process-routed input.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
    Monitored(u64),
    Hid([u32; 4]),
}

impl Choice {
    fn now() -> Self {
        if let Some(generation) = super::input::user_switch_generation() {
            return Self::Monitored(generation);
        }
        // SAFETY: these are the HID source and documented CGEvent types for
        // left, right and other button presses, and modifier changes.
        Self::Hid([1, 3, 25, 12].map(|kind| unsafe { CGEventSourceCounterForEventType(1, kind) }))
    }
}

struct MacBackground {
    window: WindowInfo<AxElement>,
    app: AxElement,
    pid: u32,
    number: u32,
    sky: &'static SkyLight,
    synth: Synth,
    chromium: bool,
    pending: RefCell<Option<Handback>>,
    notes: RefCell<Vec<String>>,
}

pub fn begin(window: &WindowInfo<AxElement>) -> Result<Box<dyn InputSession>, TakeoverError> {
    Ok(Box::new(session(window)?))
}

pub(super) fn in_key_window<T>(
    window: &WindowInfo<AxElement>,
    close_popup: bool,
    work: impl FnOnce() -> crate::backend::BackendResult<T>,
) -> crate::backend::BackendResult<T> {
    use crate::backend::BackendError;
    let to_backend = |e: TakeoverError| BackendError::failed(e.message);
    let session = session(window).map_err(to_backend)?;
    let mut result = None;
    session
        .run(&[], true, false, Menu::None, |_| {
            let choice = Choice::now();
            let before = if close_popup {
                session.menus()
            } else {
                Vec::new()
            };
            result = Some(work());
            if close_popup
                && before.is_empty()
                && !session.menus().is_empty()
                && (!session.close_menus(choice) || !session.menus().is_empty())
            {
                return Err(TakeoverError::failed(
                    "the popup may still be open after cancellation; inspect the target",
                ));
            }
            Ok(())
        })
        .map_err(to_backend)?;
    result.expect("the focus operation ran")
}

pub(super) fn menu_titles(menus: &[AxElement]) -> String {
    let mut titles = Vec::new();
    for menu in menus {
        let Ok((children, _)) = menu.element_list("AXChildren", 30) else {
            continue;
        };
        for child in children {
            if child.pid() != menu.pid() {
                continue;
            }
            let Ok(fields) = child.attributes(&["AXRole", "AXTitle", "AXDescription", "AXSubrole"])
            else {
                continue;
            };
            if matches!(text(&fields[0]).as_deref(), Some("AXMenuItem" | "AXOption"))
                && text(&fields[3]).as_deref() != Some("AXSecureTextField")
            {
                let label = fields[1..=2]
                    .iter()
                    .find_map(|v| super::non_empty(text(v)))
                    .or_else(|| super::non_empty(text(&child.attribute("AXValue").ok().flatten())));
                if let Some(label) = label {
                    titles.push(label);
                }
            }
        }
    }
    if titles.is_empty() {
        "no readable options".into()
    } else {
        titles.join(", ")
    }
}

pub(super) fn is_chromium(pid: u32) -> bool {
    super::apps::app_info(pid, String::new()).is_some_and(|app| chromium_app(&app))
}

fn chromium_app(app: &crate::backend::AppInfo) -> bool {
    [
        "com.google.Chrome",
        "com.microsoft.edgemac",
        "org.chromium.Chromium",
        "com.brave.Browser",
        "com.vivaldi.Vivaldi",
        "com.operasoftware.Opera",
    ]
    .iter()
    .any(|prefix| app.app_id().starts_with(prefix))
        || super::apps::bundle_path(app.pid).is_some_and(|bundle| {
            bundle
                .join("Contents/Frameworks/Electron Framework.framework")
                .is_dir()
        })
}

fn session(window: &WindowInfo<AxElement>) -> Result<MacBackground, TakeoverError> {
    support()?;
    if safety::forbidden_reason(&window.app).is_some() {
        return Err(TakeoverError::new(
            Kind::Obstructed,
            safety::FORBIDDEN_REASON,
        ));
    }
    let remote = RemoteScreen::for_app(&window.app);
    if window.app.process.eq_ignore_ascii_case("wish")
        || window.app.process.eq_ignore_ascii_case("tk")
    {
        return Err(unavailable(
            "this Tk app dispatches input at the real pointer; use takeover: true",
        ));
    }
    let sky = SKY
        .as_ref()
        .ok_or_else(|| unavailable("the SkyLight window route is unavailable"))?;
    let number = window
        .element
        .window_number()
        .ok_or_else(|| unavailable("the target does not have a WindowServer window number"))?;
    let app = AxElement::application(window.app.pid);
    app.set_timeout(0.15);
    let chromium = chromium_app(&window.app);
    let mut synth = Synth::new().map_err(unavailable)?;
    synth.remote = remote;
    let session = MacBackground {
        window: window.clone(),
        app,
        pid: window.app.pid,
        number,
        sky,
        synth,
        chromium,
        pending: RefCell::new(None),
        notes: RefCell::new(Vec::new()),
    };
    session.route()?;
    Ok(session)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Menu {
    None,
    CancelUnexpected,
    LeaveOpen,
}

struct Handback {
    front: u32,
    keyboard: Option<u32>,
    front_window: Option<AxElement>,
    target_key: Option<AxElement>,
    user_choice: Choice,
    keep_stack: bool,
    changed_key: bool,
    deactivate: Option<(WindowRoute, u32)>,
}

struct Delivery<'a> {
    session: &'a MacBackground,
    route: WindowRoute,
    bounds: Rect,
    displays: Vec<CgRect>,
    last_frame_check: Option<Instant>,
    handback: Option<Handback>,
    sent: bool,
}

fn verify_key_receiver(
    prior: WindowRoute,
    actual: WindowRoute,
    check_secure: impl FnOnce(WindowRoute) -> Result<(), TakeoverError>,
) -> Result<(), TakeoverError> {
    if actual.pid != prior.pid || actual.number != prior.number {
        return Err(unavailable("the key receiver changed while sending input"));
    }
    check_secure(actual)
}

impl MacBackground {
    fn menus(&self) -> Vec<AxElement> {
        super::MacBackend
            .open_menus(&self.window)
            .unwrap_or_default()
    }

    fn close_menus(&self, choice: Choice) -> bool {
        if Choice::now() != choice || synth::secure_input_enabled() {
            return false;
        }
        let menus = self.menus();
        if menus.is_empty() {
            return false;
        }
        if menus.iter().all(|menu| menu.perform("AXCancel").is_ok()) {
            return true;
        }
        // Escape must go only to the menu still holding the target app's
        // keyboard, never to the user's application.
        let Ok((route, _, _)) = self.route() else {
            return false;
        };
        let escape = KeyCombo {
            key: Key::Escape,
            modifiers: Modifiers::default(),
        };
        self.synth
            .press(
                Route::Window(route),
                &escape,
                Duration::ZERO,
                &mut || false,
                &mut |_| {
                    if keyboard_pid() == Some(self.pid)
                        && Choice::now() == choice
                        && !synth::secure_input_enabled()
                    {
                        Ok(())
                    } else {
                        Err(unavailable("the target menu no longer holds the keyboard"))
                    }
                },
            )
            .is_ok()
    }

    fn finish_menu(&self) -> Result<(), TakeoverError> {
        let Some(handback) = self.pending.borrow_mut().take() else {
            return Ok(());
        };
        if keyboard_pid() == Some(self.pid) {
            self.close_menus(handback.user_choice);
        }
        handback.restore(self)
    }

    fn role_at(&self, at: CgPoint, roles: &[&str]) -> bool {
        self.control_at(at, roles).is_some()
    }

    fn control_at(&self, at: CgPoint, roles: &[&str]) -> Option<AxElement> {
        let mut current = self
            .window
            .element
            .element_at(at.x, at.y)
            .ok()
            .flatten()
            .filter(|hit| hit != &self.window.element)
            .or_else(|| self.app.element_at(at.x, at.y).ok().flatten());
        for _ in 0..8 {
            let Some(element) = current else { break };
            if element.pid() != Some(self.pid) || element == self.window.element {
                break;
            }
            let role = text(&element.attribute("AXRole").ok().flatten());
            if role.as_deref().is_some_and(|role| roles.contains(&role)) {
                return Some(element);
            }
            current = element.element_attribute("AXParent").ok().flatten();
        }
        None
    }

    fn select_drag(&self, from: CgPoint, to: CgPoint) -> Result<bool, TakeoverError> {
        let roles = &["AXTextField", "AXTextArea"];
        let Some(start) = self.control_at(from, roles) else {
            return Ok(false);
        };
        if self.control_at(to, roles).as_ref() != Some(&start)
            || self.role_at(from, &["AXLink", "AXAttachment"])
            || self.role_at(to, &["AXLink", "AXAttachment"])
            || !super::value::native_text_target(&start, self.pid)
        {
            return Ok(false);
        }
        let Some(content) = start
            .attribute("AXValue")
            .ok()
            .flatten()
            .and_then(|v| super::value::display(&v))
        else {
            return Ok(false);
        };
        // AX gives a glyph range, not a caret's logical side for a bidi run.
        if content.chars().any(|c| matches!(c as u32, 0x0590..=0x08ff | 0xfb1d..=0xfdff | 0xfe70..=0xfefc | 0x10800..=0x10fff | 0x1e800..=0x1eeff)) {
            return Ok(false);
        }
        let caret = |point: CgPoint| {
            let parameter = super::ax::point_value(point.x, point.y)?;
            let range = start.parameterized("AXRangeForPosition", &parameter)?;
            let (offset, length) = super::ax::value_range(&range)?;
            let bounds = start.parameterized("AXBoundsForRange", &range)?;
            let [x, y, width, height] = super::ax::value_rect(&bounds)?;
            if height <= 0.0
                || point.y < y
                || point.y >= y + height
                || point.x < x - 2.0
                || point.x > x + width + 2.0
            {
                return None;
            }
            Some((
                offset,
                offset + if point.x > x + width / 2.0 { length } else { 0 },
            ))
        };
        let selection = || {
            start
                .attribute("AXSelectedTextRange")
                .ok()
                .flatten()
                .as_ref()
                .and_then(super::ax::value_range)
        };
        let (Some((glyph, a)), Some((_, b)), Some((old, count))) =
            (caret(from), caret(to), selection())
        else {
            return Ok(false);
        };
        if (old..old + count).contains(&glyph)
            || !start.settable("AXSelectedTextRange").unwrap_or(false)
        {
            return Ok(false);
        }
        let length = (a - b).abs();
        let offset = a.min(b);
        super::set_range(&start, offset, length).map_err(|e| TakeoverError::failed(e.message))?;
        if selection() != Some((offset, length)) {
            return Err(TakeoverError::failed(
                "the native text selection did not read back; inspect before retrying",
            ));
        }
        self.notes.borrow_mut().push(format!(
            "selected {length} UTF-16 units starting at {offset} without sending a pointer event"
        ));
        Ok(true)
    }

    fn attached_to_target(&self, element: &AxElement) -> bool {
        let mut current = Some(element.clone());
        for _ in 0..32 {
            let Some(el) = current else {
                break;
            };
            if el.pid() != Some(self.pid) {
                break;
            }
            if super::same_window(&el, &self.window.element) {
                return true;
            }
            current = el.element_attribute("AXParent").ok().flatten();
        }
        false
    }

    fn attached_focus(&self) -> bool {
        let focus = self
            .app
            .element_attribute("AXFocusedUIElement")
            .ok()
            .flatten();
        let key = focused_window(&self.app);
        key.into_iter().chain(focus).any(|mut item| {
            for _ in 0..32 {
                if super::same_window(&item, &self.window.element) {
                    break;
                }
                let role = text(&item.attribute("AXRole").ok().flatten());
                if matches!(role.as_deref(), Some("AXSheet" | "AXPopover")) {
                    return self.attached_to_target(&item);
                }
                let Some(parent) = item.element_attribute("AXParent").ok().flatten() else {
                    break;
                };
                item = parent;
            }
            false
        })
    }

    fn target_is_key(&self) -> bool {
        match key_window(&self.app, &self.window.element) {
            KeyWindow::Target => true,
            KeyWindow::Missing => {
                self.app
                    .element_list("AXWindows", 2)
                    .is_ok_and(|(windows, total)| {
                        total == 1
                            && windows
                                .first()
                                .is_some_and(|el| super::same_window(el, &self.window.element))
                    })
                    || self.attached_focus()
            }
            _ => self.attached_focus(),
        }
    }

    fn panel_service(&self, pid: u32) -> bool {
        if !self.attached_focus() {
            return false;
        }
        super::apps::app_info(pid, String::new()).is_some_and(|app| {
            app.process == "openAndSavePanelService"
                && app.app_id().ends_with("openAndSavePanelService")
                && safety::forbidden_reason(&app).is_none()
        })
    }

    fn secure_key_receiver(&self, route: WindowRoute) -> Result<(), TakeoverError> {
        if route.pid == self.pid as i32 {
            return takeover::check_secure_recipient(&self.app);
        }
        if crate::policy::has_secure_recipient::<AxElement>() {
            let service = AxElement::application(route.pid as u32);
            service.set_timeout(0.15);
            takeover::check_secure_recipient(&service)?;
        }
        Ok(())
    }

    fn key_receiver(&self, normal: WindowRoute) -> Result<WindowRoute, TakeoverError> {
        let Some(pid) = keyboard_pid().filter(|&pid| pid != self.pid) else {
            return Ok(normal);
        };
        if !self.panel_service(pid) {
            return Ok(normal);
        }
        let service = AxElement::application(pid);
        service.set_timeout(0.15);
        check_password(&service)?;
        let focused = focused_window(&service)
            .and_then(|w| w.window_number())
            .and_then(current_window)
            .filter(|w| w.pid == pid)
            .ok_or_else(|| {
                unavailable("the open/save panel service does not expose its focused window")
            })?;
        if !self
            .window
            .element
            .frame()
            .ok()
            .flatten()
            .is_some_and(|(x, y, w, h)| {
                let (fx, fy) = focused.rect.center();
                Rect::new(x, y, w, h).contains(fx, fy)
            })
        {
            return Err(unavailable(
                "the open/save service's focused panel cannot be attributed to this window",
            ));
        }
        Ok(WindowRoute {
            pid: pid as i32,
            number: focused.number,
            origin: CgPoint {
                x: focused.rect.x,
                y: focused.rect.y,
            },
            ..normal
        })
    }

    fn route(&self) -> Result<(WindowRoute, Rect, Vec<OnscreenWindow>), TakeoverError> {
        if synth::secure_input_blocked() {
            return Err(takeover::secure_input_error());
        }
        if ax_bool(&self.window.element, "AXMinimized") == Some(true) {
            return Err(unavailable(
                "restore the minimized target window before sending background input",
            ));
        }
        let windows = onscreen_windows()
            .ok_or_else(|| unavailable("cannot read the windows in the current Space"))?;
        let bounds = windows
            .iter()
            .find(|w| w.number == self.number && w.pid == self.pid)
            .ok_or_else(|| unavailable("the window is hidden, closed, or in another Space"))?
            .rect;
        if !bounds.is_usable() {
            return Err(unavailable("the target window has no usable bounds"));
        }
        let route = WindowRoute {
            pid: self.pid as i32,
            number: self.number,
            origin: CgPoint {
                x: bounds.x,
                y: bounds.y,
            },
            set_local: self.sky.set_local,
            set_field: self.sky.set_field,
        };
        Ok((route, bounds, windows))
    }

    fn run(
        &self,
        points: &[(f64, f64)],
        make_key: bool,
        keyboard: bool,
        menu: Menu,
        input: impl FnOnce(&mut Delivery<'_>) -> Result<(), TakeoverError>,
    ) -> Result<(), TakeoverError> {
        self.finish_menu()?;
        self.synth.remote.check(&self.window.element)?;
        let (route, bounds, windows) = self.route()?;
        let front = native_front_pid().ok_or_else(|| {
            unavailable("WindowServer did not identify the frontmost application")
        })?;
        let keyboard_owner = keyboard_pid();
        if front == self.pid
            && (keyboard_owner.is_some_and(|owner| owner != self.pid && !self.panel_service(owner))
                || !self.target_is_key())
        {
            return Err(unavailable(
                "the target app is frontmost but another window has the user's keyboard",
            ));
        }
        check_password(&self.app)?;
        let front_app = AxElement::application(front);
        front_app.set_timeout(0.15);
        // Direct key events go only to the checked receiver PID, not the front
        // app. An unresponsive front app must not veto that delivery.
        if front != self.pid && (!keyboard || menu != Menu::None) {
            let key_app = keyboard_owner
                .filter(|&pid| pid != front)
                .map(AxElement::application);
            if let Some(app) = &key_app {
                app.set_timeout(0.15);
            }
            check_password(key_app.as_ref().unwrap_or(&front_app))?;
        }
        let front_window = focused_window(&front_app);
        let front_number = front_window.as_ref().and_then(AxElement::window_number);
        let keep_stack = front_number.is_some_and(|number| {
            front != self.pid
                && windows
                    .iter()
                    .find(|w| w.layer == 0 && (w.pid == front || w.pid == self.pid))
                    .is_some_and(|w| w.number == number)
        });
        let target_key = focused_window(&self.app);
        let handback = Handback {
            front,
            keyboard: keyboard_owner,
            front_window,
            target_key,
            keep_stack,
            user_choice: Choice::now(),
            changed_key: false,
            deactivate: None,
        };
        let displays = if points.is_empty() {
            Vec::new()
        } else {
            synth::display_bounds()
        };
        let mut delivery = Delivery {
            session: self,
            route,
            bounds,
            displays,
            last_frame_check: None,
            handback: Some(handback),
            sent: false,
        };
        for &(x, y) in points {
            delivery.point(CgPoint { x, y })?;
        }
        let output = delivery
            .prepare(make_key, keyboard)
            .and_then(|()| input(&mut delivery));
        let restored = match menu {
            Menu::LeaveOpen if output.is_ok() && delivery.sent => {
                *self.pending.borrow_mut() = delivery.handback.take();
                Ok(())
            }
            Menu::CancelUnexpected if delivery.sent => {
                thread::sleep(Duration::from_millis(45));
                let keyboard_changed = delivery.handback.as_ref().is_some_and(|h| {
                    h.keyboard != Some(self.pid) && keyboard_pid() == Some(self.pid)
                });
                let new_popup = onscreen_windows().is_some_and(|after| {
                    after.iter().any(|w| {
                        w.pid == self.pid
                            && w.layer >= 100
                            && !windows.iter().any(|old| old.number == w.number)
                    })
                });
                if keyboard_changed || new_popup {
                    if let Some(handback) = &delivery.handback {
                        if handback.user_choice == Choice::now() {
                            let titles = menu_titles(&self.menus());
                            let closed = self.close_menus(handback.user_choice);
                            self.notes.borrow_mut().push(if closed {
                                format!("background input opened a menu and cancellation was sent; pass menu: [...] to choose from: {titles}")
                            } else {
                                format!("background input may have opened a menu that could not be cancelled safely; options: {titles}")
                            });
                        }
                    }
                }
                delivery.restore()
            }
            _ => delivery.finish(),
        };
        match (output, restored) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(e), Ok(()))
                if !(delivery.sent
                    && matches!(e.kind, Kind::BackgroundUnavailable | Kind::FocusLost)) =>
            {
                Err(e)
            }
            (Err(e), Ok(())) => Err(TakeoverError::failed(format!(
                "{}; some input may have been delivered, so inspect the target before retrying",
                e.message
            ))),
            (Ok(()), Err(e)) => Err(e),
            (Err(action), Err(cleanup)) => Err(TakeoverError::failed(format!(
                "{action}; restoration failed: {cleanup}"
            ))),
        }
    }

    fn drag_control(&self, at: CgPoint) -> Result<(), TakeoverError> {
        if self.role_at(
            at,
            &[
                "AXSlider",
                "AXScrollBar",
                "AXSplitter",
                "AXStepper",
                "AXValueIndicator",
            ],
        ) {
            return Ok(());
        }
        Err(unavailable("background drags and holds must start on a slider, scroll bar, splitter, stepper, or value indicator to avoid system drag and drop"))
    }
}

impl Delivery<'_> {
    fn point(&self, at: CgPoint) -> Result<(), TakeoverError> {
        if !self.bounds.contains(at.x, at.y) {
            return Err(unavailable(
                "the input point lies outside the target window",
            ));
        }
        if !synth::on_a_display(&self.displays, at.x, at.y) {
            return Err(unavailable("the input point is off screen"));
        }
        Ok(())
    }

    fn recheck(&self, keyboard: bool) -> Result<(), TakeoverError> {
        if synth::secure_input_blocked() {
            return Err(takeover::secure_input_error());
        }
        if native_front_pid() != self.handback.as_ref().map(|h| h.front) {
            return Err(TakeoverError::new(
                Kind::FocusLost,
                "the foreground app changed before background input could continue",
            ));
        }
        check_password(&self.session.app)?;
        if keyboard && !self.session.target_is_key() {
            return Err(unavailable(format!(
                "{} does not report the target window as its focused window",
                self.session.window.app.name
            )));
        }
        Ok(())
    }

    fn prepare(&mut self, make_key: bool, keyboard: bool) -> Result<(), TakeoverError> {
        self.recheck(false)?;
        if !make_key
            || self
                .handback
                .as_ref()
                .is_some_and(|h| h.front == self.session.pid)
        {
            return self.recheck(keyboard);
        }
        // SAFETY: the connection function has no arguments and returns the
        // calling process's WindowServer connection.
        let context = unsafe { (self.session.sky.connection)() };
        if context == 0 {
            return Err(unavailable(
                "no WindowServer connection is available for local window focus",
            ));
        }
        let session = self.session;
        let inactive = ax_bool(&session.app, "AXFrontmost") == Some(false);
        session
            .synth
            .set_application_active(self.route, context, true)?;
        if inactive {
            self.handback
                .as_mut()
                .expect("a delivery has not ended")
                .deactivate = Some((self.route, context));
            // Let AppKit complete the activation before queuing a shortcut.
            // Document apps can hold their save lock until this loop turns.
            let limit = Instant::now() + Duration::from_millis(250);
            while ax_bool(&session.app, "AXFrontmost") == Some(false) && Instant::now() < limit {
                self.recheck(false)?;
                thread::sleep(Duration::from_millis(10));
            }
        }
        if !session.attached_focus()
            && ((!keyboard && session.chromium) || !session.target_is_key())
        {
            self.recheck(false)?;
            self.handback
                .as_mut()
                .expect("a delivery has not ended")
                .changed_key = true;
            if session.chromium {
                // Chromium can interpret the AppKit primer outside its frame
                // as a title-bar press. Use the paired key-window records.
                let psn = session
                    .sky
                    .psn(session.pid)
                    .ok_or_else(|| unavailable("cannot identify the target to SkyLight"))?;
                if !session.sky.restore_key(psn, session.number) {
                    return Err(unavailable(
                        "SkyLight did not accept process-local focus for this window",
                    ));
                }
            } else {
                session
                    .synth
                    .make_key(self.route, context, &mut |_| self.recheck(false))?;
            }
        }
        let limit = Instant::now() + Duration::from_millis(250);
        loop {
            self.recheck(false)?;
            if session.target_is_key() {
                return Ok(());
            }
            if Instant::now() >= limit {
                return Err(unavailable(format!(
                    "{} would not make the target window key without activating it",
                    session.window.app.name
                )));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn before(&mut self, at: Option<CgPoint>) -> Result<(), TakeoverError> {
        self.recheck(at.is_none())?;
        if let Some(at) = at {
            self.point(at)?;
            let now = Instant::now();
            if self
                .last_frame_check
                .is_none_or(|last| now.duration_since(last) >= Duration::from_millis(40))
            {
                if !current_window(self.route.number).is_some_and(|window| {
                    window.pid == self.session.pid && window.rect == self.bounds
                }) {
                    return Err(unavailable(
                        "the target window moved, resized or closed; capture it again",
                    ));
                }
                self.last_frame_check = Some(now);
            }
        }
        self.sent = true;
        Ok(())
    }

    fn finish(&mut self) -> Result<(), TakeoverError> {
        if self.handback.is_some() && self.sent {
            // AppKit consumes the last event asynchronously and may activate
            // itself on mouse-up or on a key equivalent.
            thread::sleep(Duration::from_millis(45));
        }
        self.restore()
    }

    fn restore(&mut self) -> Result<(), TakeoverError> {
        self.handback
            .take()
            .map_or(Ok(()), |handback| handback.restore(self.session))
    }
}

impl Handback {
    fn restore(self, session: &MacBackground) -> Result<(), TakeoverError> {
        let front = native_front_pid();
        let user_chose = Choice::now() != self.user_choice;
        let displaced_keyboard = self.front != session.pid
            && front == Some(self.front)
            && self.keyboard == Some(self.front)
            && keyboard_pid() == Some(session.pid);
        let front_result = if !user_chose
            && ((front == Some(session.pid) && self.front != session.pid) || displaced_keyboard)
        {
            session
                .sky
                .restore_front(self.front, self.front_window.as_ref())
        } else {
            if front == Some(self.front) && self.keep_stack && !user_chose {
                if let Some(window) = &self.front_window {
                    let number = window.window_number();
                    let front_app = AxElement::application(self.front);
                    front_app.set_timeout(0.15);
                    if key_window(&front_app, window) == KeyWindow::Target
                        && onscreen_windows().is_some_and(|windows| {
                            windows
                                .iter()
                                .find(|w| {
                                    Some(w.number) == number || w.pid == session.pid && w.layer == 0
                                })
                                .is_some_and(|w| w.pid == session.pid)
                        })
                    {
                        let _ = window.perform("AXRaise");
                    }
                }
            }
            Ok(())
        };
        let key_result = front_result.and_then(|()| self.restore_target_key(session));
        // Balance the local activation even after the user chose another
        // window. This does not restore focus or touch the now-frontmost app.
        if let Some((route, context)) = self.deactivate.filter(|(route, _)| {
            current_window(route.number).is_some_and(|window| window.pid == session.pid)
                && native_front_pid().is_some_and(|pid| pid != session.pid)
        }) {
            let deactivate = session.synth.set_application_active(route, context, false);
            return key_result.and(deactivate);
        }
        key_result
    }

    fn restore_target_key(&self, session: &MacBackground) -> Result<(), TakeoverError> {
        let Some(previous) = self.target_key.as_ref() else {
            return Ok(());
        };
        let fail_restore =
            || TakeoverError::failed("cannot recover the target app's previous key window");
        let unchanged = || {
            Choice::now() == self.user_choice
                && native_front_pid() == Some(self.front)
                && self.front != session.pid
        };
        if !(self.changed_key || self.deactivate.is_some())
            || !unchanged()
            || key_window(&session.app, &session.window.element) != KeyWindow::Target
        {
            return Ok(());
        }
        let number = previous.window_number().ok_or_else(fail_restore)?;
        if number == session.number {
            return Ok(());
        }
        if session.chromium {
            let psn = session.sky.psn(session.pid).ok_or_else(fail_restore)?;
            if !session.sky.restore_key(psn, number) {
                return Err(fail_restore());
            }
        } else {
            // AppKit may ignore SkyLight's key-window records even when they
            // were accepted. Use the same window-local event as preparation.
            let bounds = current_window(number)
                .filter(|w| w.pid == session.pid && w.rect.is_usable())
                .ok_or_else(fail_restore)?
                .rect;
            // SAFETY: this returns the sender's WindowServer connection.
            let context = unsafe { (session.sky.connection)() };
            if context == 0 {
                return Err(fail_restore());
            }
            let route = WindowRoute {
                pid: session.pid as i32,
                number,
                origin: CgPoint {
                    x: bounds.x,
                    y: bounds.y,
                },
                set_local: session.sky.set_local,
                set_field: session.sky.set_field,
            };
            session.synth.make_key(route, context, &mut |_| {
                if !unchanged()
                    || !current_window(number)
                        .is_some_and(|w| w.pid == session.pid && w.rect == bounds)
                    || key_window(&session.app, &session.window.element) != KeyWindow::Target
                {
                    return Err(fail_restore());
                }
                if synth::secure_input_blocked() {
                    return Err(takeover::secure_input_error());
                }
                session.synth.remote.check(previous)
            })?;
        }
        let deadline = Instant::now() + Duration::from_millis(250);
        while unchanged() {
            if key_window(&session.app, previous) == KeyWindow::Target {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(fail_restore());
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }
}

impl Drop for Delivery<'_> {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

impl InputSession for MacBackground {
    fn click(
        &mut self,
        x: f64,
        y: f64,
        opts: &ClickOpts,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        synth::check_stop(stop)?;
        let at = CgPoint { x, y };
        let opens_native_menu = opts.button == Button::Right
            || opts.button == Button::Left
                && (opts.modifiers.ctrl || self.role_at(at, &["AXPopUpButton", "AXMenuButton"]));
        if opens_native_menu && !opts.opens_menu {
            return Err(unavailable("opening a menu takes the user's keyboard; pass menu: [...] on this step or use takeover: true"));
        }
        if opens_native_menu && (opts.count > 1 || !opts.hold.is_zero()) {
            return Err(unavailable("a held or repeated menu click can keep the user's keyboard; use a single click with menu: [...] or takeover: true"));
        }
        if !opts.hold.is_zero() {
            if self.chromium {
                return Err(unavailable(
                    "Chromium may ignore a background mouse hold; use takeover: true",
                ));
            }
            self.drag_control(at)?;
        }
        let keyboard = !opts.keys.is_empty();
        let menu = if opts.opens_menu {
            Menu::LeaveOpen
        } else {
            Menu::CancelUnexpected
        };
        self.run(
            &[(x, y)],
            keyboard || opts.button == Button::Left && !opts.modifiers.ctrl,
            keyboard,
            menu,
            |delivery| {
                self.synth.click(
                    Route::Window(delivery.route),
                    at,
                    opts,
                    false,
                    stop,
                    &mut |at| delivery.before(at),
                )
            },
        )
    }

    fn move_to(&mut self, x: f64, y: f64, _stop: &mut StopCheck<'_>) -> Result<(), TakeoverError> {
        let at = CgPoint { x, y };
        if self.chromium || self.role_at(at, &["AXWebArea"]) {
            return Err(unavailable(
                "WebKit and Chromium may ignore background hover; use takeover: true",
            ));
        }
        self.run(&[(x, y)], false, false, Menu::None, |delivery| {
            delivery.before(Some(at))?;
            self.synth.move_to(Route::Window(delivery.route), at)
        })
    }

    fn drag(
        &mut self,
        path: &[(f64, f64)],
        opts: &DragOpts,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        synth::check_stop(stop)?;
        let [(x, y), _, ..] = path else {
            return Err(TakeoverError::failed("a drag requires at least two points"));
        };
        if opts.button == Button::Right || opts.modifiers.ctrl {
            return Err(unavailable(
                "a secondary-button drag can start a context menu",
            ));
        }
        if self.synth.remote == RemoteScreen::ScreenSharing
            && (!opts.keys.is_empty() || opts.modifiers != Modifiers::default())
        {
            return Err(unavailable(
                "modified Screen Sharing gestures need takeover",
            ));
        }
        let from = CgPoint { x: *x, y: *y };
        let &(x, y) = path.last().expect("a drag has an end point");
        let to = CgPoint { x, y };
        let keyboard = !opts.keys.is_empty();
        if opts.button == Button::Left
            && !keyboard
            && opts.modifiers == Modifiers::default()
            && self.role_at(from, &["AXTextField", "AXTextArea"])
        {
            let mut selected = false;
            self.run(path, false, false, Menu::None, |delivery| {
                synth::check_stop(stop)?;
                delivery.recheck(false)?;
                selected = self.select_drag(from, to)?;
                Ok(())
            })?;
            if selected {
                return Ok(());
            }
        }
        let slider = self.control_at(from, &["AXSlider", "AXScrollBar"]);
        if self.chromium && slider.is_none() {
            return Err(unavailable(
                "Chromium background drags are limited to accessibility sliders and scroll bars",
            ));
        }
        if opts.button == Button::Left {
            self.drag_control(from)?;
        }
        let slider_value = |element: &AxElement| {
            element
                .attribute("AXValue")
                .ok()
                .flatten()
                .as_ref()
                .and_then(super::value::display)
        };
        let before = slider.as_ref().and_then(slider_value);
        self.run(
            path,
            keyboard || opts.button == Button::Left,
            keyboard,
            Menu::None,
            |delivery| {
                self.synth
                    .drag(Route::Window(delivery.route), path, opts, stop, &mut |at| {
                        delivery.before(at)
                    })
            },
        )?;
        if let Some(slider) = slider {
            if self.chromium {
                let _ = self.control_at(to, &["AXSlider", "AXScrollBar"]);
            }
            let after = slider_value(&slider);
            let along = slider.frame().ok().flatten().map_or(
                (to.x - from.x).hypot(to.y - from.y),
                |(_, _, w, h)| {
                    if w >= h {
                        (to.x - from.x).abs()
                    } else {
                        (to.y - from.y).abs()
                    }
                },
            );
            if after == before && along >= 1.0 {
                return Err(TakeoverError::failed(format!(
                    "the drag was sent, but the slider reads unchanged ({}); use AXIncrement/AXDecrement or arrow keys after inspecting it",
                    after.as_deref().unwrap_or("value unavailable")
                )));
            }
            self.notes.borrow_mut().push(format!(
                "slider after drag: {}",
                after.as_deref().unwrap_or("value unavailable")
            ));
        } else {
            self.notes
                .borrow_mut()
                .push("no accessibility value was read back for this drag".into());
        }
        Ok(())
    }

    fn scroll(
        &mut self,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        modifiers: Modifiers,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        self.run(&[(x, y)], false, false, Menu::None, |delivery| {
            self.synth.scroll(
                Route::Window(delivery.route),
                CgPoint { x, y },
                (dx, dy),
                modifiers,
                stop,
                &mut |at| delivery.before(at),
            )
        })
    }

    fn key(
        &mut self,
        combo: &KeyCombo,
        hold: Duration,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        synth::check_stop(stop)?;
        self.key_transaction(combo, hold, &mut |send| send(stop))
    }

    fn key_transaction(
        &mut self,
        combo: &KeyCombo,
        hold: Duration,
        run: &mut crate::backend::takeover::KeyTransaction<'_>,
    ) -> Result<(), TakeoverError> {
        if combo.key == Key::Escape
            && self.pending.borrow().is_some()
            && keyboard_pid() == Some(self.pid)
        {
            if synth::secure_input_blocked() {
                return Err(takeover::secure_input_error());
            }
            check_focused_element(&self.app)?;
            let (route, _, _) = self.route()?;
            return run(&mut |stop| {
                self.synth
                    .press(Route::Window(route), combo, hold, stop, &mut |_| {
                        self.secure_key_receiver(route)?;
                        if keyboard_pid() != Some(self.pid) {
                            return Err(unavailable("the menu no longer has the keyboard"));
                        }
                        Ok(())
                    })
            });
        }
        let may_open = matches!(combo.key, Key::Space | Key::Up | Key::Down)
            && self
                .app
                .element_attribute("AXFocusedUIElement")
                .ok()
                .flatten()
                .is_some_and(|el| {
                    matches!(
                        text(&el.attribute("AXRole").ok().flatten()).as_deref(),
                        Some("AXPopUpButton" | "AXMenuButton")
                    )
                });
        if may_open && !hold.is_zero() {
            return Err(unavailable(
                "holding that key may keep a popup open; use setValue or a menu path",
            ));
        }
        self.run(
            &[],
            true,
            true,
            if may_open {
                Menu::CancelUnexpected
            } else {
                Menu::None
            },
            |delivery| {
                let route = self.key_receiver(delivery.route)?;
                run(&mut |stop| {
                    self.synth
                        .press(Route::Window(route), combo, hold, stop, &mut |at| {
                            delivery.before(at)?;
                            let receiver = self.key_receiver(delivery.route)?;
                            verify_key_receiver(route, receiver, |actual| self.secure_key_receiver(actual))
                        })
                })
            },
        )
    }

    fn hold_keys(
        &mut self,
        combos: &[KeyCombo],
        hold: Duration,
        stop: &mut StopCheck<'_>,
    ) -> Result<(), TakeoverError> {
        self.hold_keys_transaction(combos, hold, &mut |send| send(stop))
    }

    fn hold_keys_transaction(
        &mut self,
        combos: &[KeyCombo],
        hold: Duration,
        run: &mut crate::backend::takeover::KeyTransaction<'_>,
    ) -> Result<(), TakeoverError> {
        if let [combo] = combos {
            return self.key_transaction(combo, hold, run);
        }
        if combos.iter().any(|combo| matches!(combo.key, Key::Space | Key::Up | Key::Down))
            && self.app.element_attribute("AXFocusedUIElement").ok().flatten().is_some_and(|el| {
                matches!(text(&el.attribute("AXRole").ok().flatten()).as_deref(),
                    Some("AXPopUpButton" | "AXMenuButton"))
            })
        {
            return Err(unavailable("holding those keys may keep a popup open; use a menu path or takeover"));
        }
        self.run(&[], true, true, Menu::CancelUnexpected, |delivery| {
            let route = self.key_receiver(delivery.route)?;
            run(&mut |stop| {
                self.synth.press_many(Route::Window(route), combos, hold, stop, &mut |at| {
                    delivery.before(at)?;
                    let receiver = self.key_receiver(delivery.route)?;
                    verify_key_receiver(route, receiver, |actual| self.secure_key_receiver(actual))
                })
            })
        })
    }

    fn check_text(&mut self, text: &str) -> Result<(), TakeoverError> {
        if self.chromium && text.chars().any(|c| c.len_utf16() > 1) {
            return Err(unavailable(
                "Chromium can receive supplementary Unicode keystrokes without inserting them; use takeover: true or accessibility text insertion",
            ));
        }
        Ok(())
    }

    fn type_text(&mut self, text: &str) -> Result<(), TakeoverError> {
        if text.is_empty() {
            return Ok(());
        }
        self.type_transaction(&mut |send| send(text))
    }

    fn type_transaction(&mut self, run: &mut TextTransaction<'_>) -> Result<(), TakeoverError> {
        self.run(&[], true, true, Menu::None, |delivery| {
            let route = self.key_receiver(delivery.route)?;
            run(&mut |text| {
                self.synth.type_text(Route::Window(route), text, &mut |at| {
                    delivery.before(at)?;
                    let receiver = self.key_receiver(delivery.route)?;
                    self.secure_key_receiver(receiver)?;
                    if receiver.pid != route.pid || receiver.number != route.number {
                        return Err(unavailable("the key receiver changed while sending text"));
                    }
                    Ok(())
                })
            })
        })
    }

    fn end(&mut self) -> Vec<String> {
        let mut notes = std::mem::take(self.notes.get_mut());
        if let Err(error) = self.finish_menu() {
            notes.push(error.message);
        }
        notes
    }
}

impl Drop for MacBackground {
    fn drop(&mut self) {
        let _ = self.finish_menu();
    }
}

#[cfg(test)]
mod key_receiver_tests {
    use super::*;

    #[test]
    fn held_chords_reject_secure_focus_loss_inside_the_same_window() {
        unsafe extern "C" fn ignore_location(_: CgEventRef, _: CgPoint) {}
        unsafe extern "C" fn ignore_field(_: CgEventRef, _: u32, _: i64) {}
        let route = WindowRoute {
            pid: 42, number: 7, origin: CgPoint { x: 0.0, y: 0.0 },
            set_local: ignore_location, set_field: ignore_field,
        };
        let mut sent = 0;
        for actual in [route, route] {
            let verified = verify_key_receiver(route, actual, |_| {
                if sent == 0 {
                    Ok(())
                } else {
                    Err(TakeoverError::new(Kind::SecureField, "the focused password field changed"))
                }
            });
            match verified {
                Ok(()) => sent += 1,
                Err(error) => assert_eq!(error.kind, Kind::SecureField),
            }
        }
        assert_eq!(sent, 1, "same-window focus loss must stop the next key");
    }
}
