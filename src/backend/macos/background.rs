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

use super::ax::{scalar, text, AxElement, Scalar};
use super::synth::{self, CgEventRef, CgPoint, CgRect, Route, Synth, WindowRoute};
use super::takeover::{self, check_focused_element, key_window, KeyWindow};
use crate::backend::takeover::{Button, ClickOpts, DragOpts, StopCheck};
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

fn symbol<T: Copy>(name: &CStr) -> Option<T> {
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

fn current_window(number: u32) -> Option<OnscreenWindow> {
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
    support()?;
    if safety::forbidden_reason(&window.app).is_some() {
        return Err(TakeoverError::new(
            Kind::Obstructed,
            safety::FORBIDDEN_REASON,
        ));
    }
    if matches!(
        window.app.app_id(),
        "com.apple.ScreenSharing" | "com.apple.ScreenContinuity" | "com.apple.iphonemirroring"
    ) {
        return Err(unavailable(
            "remote-screen apps need takeover to sample the real pointer and keyboard",
        ));
    }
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
    let id = window.app.app_id();
    let chromium = [
        "com.google.Chrome",
        "com.microsoft.edgemac",
        "org.chromium.Chromium",
        "com.brave.Browser",
        "com.vivaldi.Vivaldi",
        "com.operasoftware.Opera",
    ]
    .iter()
    .any(|prefix| id.starts_with(prefix))
        || super::apps::bundle_path(window.app.pid).is_some_and(|bundle| {
            bundle
                .join("Contents/Frameworks/Electron Framework.framework")
                .is_dir()
        });
    let session = MacBackground {
        window: window.clone(),
        app,
        pid: window.app.pid,
        number,
        sky,
        synth: Synth::new().map_err(unavailable)?,
        chromium,
        pending: RefCell::new(None),
        notes: RefCell::new(Vec::new()),
    };
    session.route()?;
    Ok(Box::new(session))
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
                return true;
            }
            current = element.element_attribute("AXParent").ok().flatten();
        }
        false
    }

    fn route(&self) -> Result<(WindowRoute, Rect, Vec<OnscreenWindow>), TakeoverError> {
        if synth::secure_input_enabled() {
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
        let (route, bounds, windows) = self.route()?;
        let front = native_front_pid().ok_or_else(|| {
            unavailable("WindowServer did not identify the frontmost application")
        })?;
        let keyboard_owner = keyboard_pid();
        if front == self.pid
            && (keyboard_owner.is_some_and(|owner| owner != self.pid)
                || key_window(&self.app, &self.window.element) != KeyWindow::Target)
        {
            return Err(unavailable(
                "the target app is frontmost but another window has the user's keyboard",
            ));
        }
        check_password(&self.app)?;
        let front_app = AxElement::application(front);
        front_app.set_timeout(0.15);
        let key_app = keyboard_owner
            .filter(|&pid| pid != front)
            .map(AxElement::application);
        if let Some(app) = &key_app {
            app.set_timeout(0.15);
        }
        if front != self.pid {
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
                            let closed = self.close_menus(handback.user_choice);
                            self.notes.borrow_mut().push(if closed {
                                "a background click opened a menu; cancellation was sent. Pass menu: [...] to choose an item.".into()
                            } else {
                                "a background click may have opened a menu that could not be cancelled safely.".into()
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
        if synth::secure_input_enabled() {
            return Err(takeover::secure_input_error());
        }
        if native_front_pid() != self.handback.as_ref().map(|h| h.front) {
            return Err(TakeoverError::new(
                Kind::FocusLost,
                "the foreground app changed before background input could continue",
            ));
        }
        check_password(&self.session.app)?;
        if keyboard
            && key_window(&self.session.app, &self.session.window.element) != KeyWindow::Target
        {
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
        if (!keyboard && session.chromium)
            || key_window(&session.app, &session.window.element) != KeyWindow::Target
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
                session.synth.make_key(self.route, context)?;
            }
        }
        let limit = Instant::now() + Duration::from_millis(250);
        loop {
            self.recheck(false)?;
            if key_window(&session.app, &session.window.element) == KeyWindow::Target {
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
        if (front == Some(session.pid) && self.front != session.pid) || displaced_keyboard {
            if user_chose {
                return Ok(());
            }
            session
                .sky
                .restore_front(self.front, self.front_window.as_ref())?;
        } else if front == Some(self.front) && self.keep_stack && !user_chose {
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
        if (self.changed_key || self.deactivate.is_some())
            && !user_chose
            && native_front_pid() != Some(session.pid)
        {
            if let Some(previous_key) = self.target_key.as_ref().and_then(AxElement::window_number)
            {
                if previous_key != session.number
                    && key_window(&session.app, &session.window.element) == KeyWindow::Target
                {
                    let psn = session.sky.psn(session.pid).ok_or_else(|| {
                        TakeoverError::failed("cannot recover the target app's previous key window")
                    })?;
                    if !session.sky.restore_key(psn, previous_key) {
                        return Err(TakeoverError::failed(
                            "cannot recover the target app's previous key window",
                        ));
                    }
                }
            }
            if let Some((route, context)) = self.deactivate {
                session
                    .synth
                    .set_application_active(route, context, false)?;
            }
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
                self.synth
                    .click(Route::Window(delivery.route), at, opts, stop, &mut |at| {
                        delivery.before(at)
                    })
            },
        )
    }

    fn move_to(&mut self, x: f64, y: f64) -> Result<(), TakeoverError> {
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
        if self.chromium {
            return Err(unavailable(
                "Chromium does not reliably take background drags; use takeover: true",
            ));
        }
        self.drag_control(CgPoint { x: *x, y: *y })?;
        let keyboard = !opts.keys.is_empty();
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
        )
    }

    fn scroll(
        &mut self,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        modifiers: Modifiers,
    ) -> Result<(), TakeoverError> {
        self.run(&[(x, y)], false, false, Menu::None, |delivery| {
            self.synth.scroll(
                Route::Window(delivery.route),
                CgPoint { x, y },
                dx,
                dy,
                modifiers,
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
        if combo.key == Key::Escape
            && self.pending.borrow().is_some()
            && keyboard_pid() == Some(self.pid)
        {
            if synth::secure_input_enabled() {
                return Err(takeover::secure_input_error());
            }
            check_focused_element(&self.app)?;
            let (route, _, _) = self.route()?;
            return self
                .synth
                .press(Route::Window(route), combo, hold, stop, &mut |_| {
                    if keyboard_pid() != Some(self.pid) {
                        return Err(unavailable("the menu no longer has the keyboard"));
                    }
                    Ok(())
                });
        }
        self.run(&[], true, true, Menu::None, |delivery| {
            self.synth.press(
                Route::Window(delivery.route),
                combo,
                hold,
                stop,
                &mut |at| delivery.before(at),
            )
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
        self.run(&[], true, true, Menu::None, |delivery| {
            self.synth
                .type_text(Route::Window(delivery.route), text, &mut |at| {
                    delivery.before(at)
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
