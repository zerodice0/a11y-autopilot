//! Human input detection while a plan runs.
//!
//! A listen-only event tap observes key presses and pointer activity. It never
//! modifies or blocks events. The tap lives exactly as long as one plan runs:
//! it is created when the run starts and torn down when the run ends, so
//! nothing is observed in between.
//!
//! * Keyboard or pointer input while the target app is frontmost: the user is working in
//!   the app that is being automated, so the run stops (`UserIntervened`).
//! * Esc pressed twice within one second, in any app: the run stops (`UserAbort`).
//!
//! The tap attributes input to WindowServer's frontmost app when it is seen.
//! Accessibility is not queried in the callback; on systems without the
//! WindowServer query, the guard checks unclassified events when polled.
//!
//! The events of a takeover (`synth.rs`) pass through the same event stream.
//! They carry a mark, and the callback ignores them: only the user's own keys
//! and clicks count, so a synthetic Esc is not an abort and a synthetic click in
//! the target app is not an intervention.
//!
//! Limits: macOS withholds keystrokes from event taps while Secure Event Input
//! is on (a password field has focus, or "Secure Keyboard Entry" of a terminal),
//! so typing in such a field cannot be seen.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Once};
use std::thread;
use std::time::{Duration, Instant};

use core_foundation_sys::base::{kCFAllocatorDefault, CFRelease, CFRetain};
use core_foundation_sys::mach_port::{
    CFMachPortCreateRunLoopSource, CFMachPortInvalidate, CFMachPortRef,
};
use core_foundation_sys::runloop::{
    kCFRunLoopCommonModes, kCFRunLoopDefaultMode, CFRunLoopAddSource, CFRunLoopGetCurrent,
    CFRunLoopRef, CFRunLoopRemoveSource, CFRunLoopRunInMode, CFRunLoopStop,
};

use super::ax::AxElement;
use super::synth;
use crate::backend::{InputGuard, Interruption};

type EventRef = *mut c_void;
type TapProxy = *mut c_void;
type TapCallback = extern "C" fn(TapProxy, u32, EventRef, *mut c_void) -> EventRef;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGPreflightListenEventAccess() -> bool;
    fn CGEventGetTimestamp(event: EventRef) -> u64;
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: TapCallback,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventGetIntegerValueField(event: EventRef, field: u32) -> i64;
    fn CGEventGetFlags(event: EventRef) -> u64;
}

const SESSION_EVENT_TAP: u32 = 1;
const HEAD_INSERT: u32 = 0;
const LISTEN_ONLY: u32 = 1;

const LEFT_MOUSE_DOWN: u32 = 1;
const LEFT_MOUSE_UP: u32 = 2;
const RIGHT_MOUSE_DOWN: u32 = 3;
const RIGHT_MOUSE_UP: u32 = 4;
const MOUSE_MOVED: u32 = 5;
const LEFT_MOUSE_DRAGGED: u32 = 6;
const RIGHT_MOUSE_DRAGGED: u32 = 7;
const KEY_DOWN: u32 = 10;
const KEY_UP: u32 = 11;
const FLAGS_CHANGED: u32 = 12;
const SCROLL_WHEEL: u32 = 22;
const OTHER_MOUSE_DOWN: u32 = 25;
const OTHER_MOUSE_UP: u32 = 26;
const OTHER_MOUSE_DRAGGED: u32 = 27;
const TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

const KEYBOARD_EVENT_AUTOREPEAT: u32 = 8;
const KEYBOARD_EVENT_KEYCODE: u32 = 9;
const KEYCODE_ESCAPE: i64 = 53;
const CONTROL_OR_COMMAND: u64 = 0x0014_0000;

static MONITORS: AtomicUsize = AtomicUsize::new(0);
static USER_CHOICES: AtomicU64 = AtomicU64::new(0);
static SYNTHETIC_RELEASE: AtomicU64 = AtomicU64::new(0);
static SYNTHETIC_SCROLL: AtomicU64 = AtomicU64::new(0);

pub(super) fn watches_synthetic() -> bool {
    MONITORS.load(Ordering::Acquire) != 0
}

pub(super) fn saw_release(timestamp: u64) -> bool {
    SYNTHETIC_RELEASE.load(Ordering::Acquire) == timestamp
}

pub(super) fn saw_scroll(timestamp: u64) -> bool {
    SYNTHETIC_SCROLL.load(Ordering::Acquire) == timestamp
}

/// Window/app switches can follow a real click or shortcut, but input posted
/// by the server must not make restoration look like it would undo a choice.
pub(super) fn user_switch_generation() -> Option<u64> {
    (MONITORS.load(Ordering::Acquire) != 0).then(|| USER_CHOICES.load(Ordering::Acquire))
}

/// Two Esc presses closer than this abort the run.
const ESC_WINDOW: Duration = Duration::from_secs(1);
/// The run loop of the tap thread is polled this often for the stop request.
const LOOP_SLICE_SECONDS: f64 = 0.05;
/// The system may disable a tap again right after it is re-enabled (secure
/// input); re-enabling is retried at most this often.
const REENABLE_MIN_GAP: Duration = Duration::from_millis(200);

/// State written by the tap callback and read by the guard.
struct Shared {
    started: Instant,
    /// Key presses and pointer input seen while the target was in front.
    events: AtomicU64,
    unclassified: AtomicU64,
    target_pid: Option<u32>,
    /// Double-Esc gestures seen so far.
    aborts: AtomicU64,
    /// Time of the previous Esc press in nanoseconds since `started` (+1; 0 = none).
    last_esc: AtomicU64,
    /// The tap port, for re-enabling it after the system disabled it.
    tap: AtomicPtr<c_void>,
    /// Nanoseconds since `started` of the last re-enable (+1; 0 = never).
    last_reenable: AtomicU64,
    /// Includes motions and releases anywhere while buttons or keys may stay down.
    held: AtomicBool,
    /// Asks the tap thread to shut down.
    stop: AtomicBool,
    last_key_or_click: AtomicU64,
}

impl Shared {
    fn new(target_pid: Option<u32>) -> Self {
        Self {
            started: Instant::now(),
            events: AtomicU64::new(0),
            unclassified: AtomicU64::new(0),
            target_pid,
            aborts: AtomicU64::new(0),
            last_esc: AtomicU64::new(0),
            tap: AtomicPtr::new(std::ptr::null_mut()),
            last_reenable: AtomicU64::new(0),
            held: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            last_key_or_click: AtomicU64::new(0),
        }
    }

    /// A key went down, `now` after the monitor started. Auto-repeat events of a
    /// held key do not count as a second press.
    fn key_down(&self, keycode: i64, autorepeat: i64, now: Duration, front: Option<u32>) {
        self.human_event(front);
        if keycode != KEYCODE_ESCAPE || autorepeat != 0 {
            return;
        }
        let now = now.as_nanos() as u64 + 1;
        let previous = self.last_esc.swap(now, Ordering::SeqCst);
        if previous != 0 && now.saturating_sub(previous) <= ESC_WINDOW.as_nanos() as u64 {
            self.aborts.fetch_add(1, Ordering::SeqCst);
            // The third press starts a new gesture instead of aborting again.
            self.last_esc.store(0, Ordering::SeqCst);
        }
    }

    fn native_front(&self) -> Option<u32> {
        self.target_pid
            .and_then(|_| super::background::native_front_pid())
    }

    fn mark_activity(&self) {
        self.last_key_or_click.store(self.started.elapsed().as_nanos() as u64, Ordering::Release);
    }

    fn human_event(&self, front: Option<u32>) {
        if self.held.load(Ordering::Relaxed) || self.target_pid.is_none() || front == self.target_pid {
            self.events.fetch_add(1, Ordering::SeqCst);
        } else if front.is_none() {
            self.unclassified.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Re-enables the tap after the system switched it off, unless that was
    /// just done (a tap that is disabled again at once is not worth a busy loop).
    fn reenable(&self, now: Duration) {
        let tap = self.tap.load(Ordering::SeqCst);
        if tap.is_null() {
            return;
        }
        let now = now.as_nanos() as u64 + 1;
        let previous = self.last_reenable.load(Ordering::SeqCst);
        if previous != 0 && now.saturating_sub(previous) < REENABLE_MIN_GAP.as_nanos() as u64 {
            return;
        }
        self.last_reenable.store(now, Ordering::SeqCst);
        // SAFETY: the tap port stays valid until the tap thread tears it down,
        // which only happens after `stop` is set and this callback can no longer run.
        unsafe { CGEventTapEnable(tap.cast(), true) };
    }
}

/// Whether the event belongs to this server, including process-routed input.
///
/// # Safety
/// `event` must be valid for the duration of the call.
unsafe fn posted_by_this_server(event: EventRef) -> bool {
    synth::is_synthetic(
        CGEventGetIntegerValueField(event, synth::FIELD_SOURCE_USER_DATA),
        CGEventGetIntegerValueField(event, synth::FIELD_SOURCE_PID),
        i64::from(std::process::id()),
    )
}

/// A marker alone is enough to ignore synthetic input, but only this process
/// can acknowledge dispatch of an event it is currently waiting on.
///
/// # Safety
/// `event` must be valid for the duration of the call.
unsafe fn acknowledge(event: EventRef, receipt: &AtomicU64) -> bool {
    if CGEventGetIntegerValueField(event, synth::FIELD_SOURCE_USER_DATA) != synth::SYNTHETIC_MARK
        || CGEventGetIntegerValueField(event, synth::FIELD_SOURCE_PID) != i64::from(std::process::id())
    {
        return false;
    }
    receipt.store(CGEventGetTimestamp(event), Ordering::Release);
    true
}

extern "C" fn tap_callback(
    _proxy: TapProxy,
    kind: u32,
    event: EventRef,
    info: *mut c_void,
) -> EventRef {
    // SAFETY: `info` points into the `Arc<Shared>` that the tap thread keeps
    // alive until the tap has been torn down.
    let shared = unsafe { &*(info as *const Shared) };
    match kind {
        KEY_DOWN => {
            // SAFETY: `event` is valid for the duration of the callback.
            let (autorepeat, keycode, flags, ours) = unsafe {
                (
                    CGEventGetIntegerValueField(event, KEYBOARD_EVENT_AUTOREPEAT),
                    CGEventGetIntegerValueField(event, KEYBOARD_EVENT_KEYCODE),
                    CGEventGetFlags(event),
                    posted_by_this_server(event),
                )
            };
            if !ours {
                shared.mark_activity();
                if flags & CONTROL_OR_COMMAND != 0 {
                    USER_CHOICES.fetch_add(1, Ordering::Release);
                }
                shared.key_down(
                    keycode,
                    autorepeat,
                    shared.started.elapsed(),
                    shared.native_front(),
                );
            }
        }
        LEFT_MOUSE_DOWN | RIGHT_MOUSE_DOWN | OTHER_MOUSE_DOWN => {
            // SAFETY: `event` is valid for the duration of the callback.
            if !unsafe { posted_by_this_server(event) } {
                shared.mark_activity();
                USER_CHOICES.fetch_add(1, Ordering::Release);
                shared.human_event(shared.native_front());
            }
        }
        LEFT_MOUSE_UP => {
            // SAFETY: the event stays valid for the tap callback.
            if !unsafe { acknowledge(event, &SYNTHETIC_RELEASE) }
                && shared.held.load(Ordering::Relaxed)
                && !unsafe { posted_by_this_server(event) }
            {
                shared.human_event(None);
            }
        }
        KEY_UP | RIGHT_MOUSE_UP | OTHER_MOUSE_UP => {
            if shared.held.load(Ordering::Relaxed) && !unsafe { posted_by_this_server(event) } {
                shared.human_event(None);
            }
        }
        FLAGS_CHANGED => {
            // SAFETY: `event` is valid for the duration of the callback.
            if !unsafe { posted_by_this_server(event) } {
                shared.mark_activity();
                USER_CHOICES.fetch_add(1, Ordering::Release);
                if shared.held.load(Ordering::Relaxed) {
                    shared.human_event(None);
                }
            }
        }
        SCROLL_WHEEL => {
            // SAFETY: the event is still borrowed by the tap.
            if !unsafe { acknowledge(event, &SYNTHETIC_SCROLL) || posted_by_this_server(event) } {
                shared.human_event(shared.native_front());
            }
        }
        MOUSE_MOVED | LEFT_MOUSE_DRAGGED | RIGHT_MOUSE_DRAGGED | OTHER_MOUSE_DRAGGED => {
            // SAFETY: `event` is valid for the duration of the callback.
            if !unsafe { posted_by_this_server(event) } {
                shared.human_event(shared.native_front());
            }
        }
        TAP_DISABLED_BY_TIMEOUT | TAP_DISABLED_BY_USER_INPUT => {
            shared.reenable(shared.started.elapsed())
        }
        _ => {}
    }
    event
}

/// Whether this process may observe keyboard and mouse input. Only asks; never
/// shows the permission prompt.
pub fn input_monitoring_granted() -> bool {
    // SAFETY: plain permission query; it does not prompt.
    unsafe { CGPreflightListenEventAccess() }
}

/// An event tap that exists for the duration of one run.
struct TapSession {
    shared: Arc<Shared>,
    /// The tap thread's run loop, woken up when the session ends. It carries one
    /// retain taken by the tap thread so that it outlives that thread; the
    /// session releases it.
    run_loop: usize,
}

impl TapSession {
    /// A session without a tap, for tests.
    #[cfg(test)]
    fn untapped(target_pid: Option<u32>) -> TapSession {
        TapSession {
            shared: Arc::new(Shared::new(target_pid)),
            run_loop: 0,
        }
    }

    /// Creates the tap on its own thread with its own run loop.
    fn start(target_pid: Option<u32>) -> Result<TapSession, String> {
        if !input_monitoring_granted() {
            return Err(
                "Input Monitoring access is not granted to the app that launched this server \
                        (System Settings > Privacy & Security > Input Monitoring)"
                    .to_string(),
            );
        }
        let shared = Arc::new(Shared::new(target_pid));
        let thread_shared = Arc::clone(&shared);
        let (tx, rx) = mpsc::channel::<Result<usize, String>>();
        thread::Builder::new()
            .name("input-tap".into())
            .spawn(move || run_tap_thread(thread_shared, tx))
            .map_err(|e| format!("cannot start the input monitor thread: {e}"))?;
        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(run_loop)) => {
                MONITORS.fetch_add(1, Ordering::Release);
                Ok(TapSession { shared, run_loop })
            }
            Ok(Err(e)) => Err(e),
            Err(_) => {
                shared.stop.store(true, Ordering::SeqCst);
                Err("the input monitor thread did not start".to_string())
            }
        }
    }
}

impl Drop for TapSession {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if self.run_loop != 0 {
            MONITORS.fetch_sub(1, Ordering::Release);
            // SAFETY: the tap thread retained the run loop for this session, so the
            // object is alive even if the thread has already exited; stopping a
            // finished loop is harmless.
            unsafe {
                CFRunLoopStop(self.run_loop as CFRunLoopRef);
                CFRelease(self.run_loop as *const c_void);
            }
        }
    }
}

/// Body of the tap thread: create the tap, serve events until asked to stop,
/// then take everything down again.
fn run_tap_thread(shared: Arc<Shared>, ready: mpsc::Sender<Result<usize, String>>) {
    let mask: u64 = (1 << KEY_DOWN)
        | (1 << KEY_UP)
        | (1 << FLAGS_CHANGED)
        | (1 << LEFT_MOUSE_DOWN)
        | (1 << LEFT_MOUSE_UP)
        | (1 << RIGHT_MOUSE_DOWN)
        | (1 << RIGHT_MOUSE_UP)
        | (1 << OTHER_MOUSE_DOWN)
        | (1 << OTHER_MOUSE_UP)
        | (1 << MOUSE_MOVED)
        | (1 << LEFT_MOUSE_DRAGGED)
        | (1 << RIGHT_MOUSE_DRAGGED)
        | (1 << OTHER_MOUSE_DRAGGED)
        | (1 << SCROLL_WHEEL);
    // SAFETY: valid callback; `shared` (held by this thread) outlives the tap.
    let tap = unsafe {
        CGEventTapCreate(
            SESSION_EVENT_TAP,
            HEAD_INSERT,
            LISTEN_ONLY,
            mask,
            tap_callback,
            Arc::as_ptr(&shared) as *mut c_void,
        )
    };
    if tap.is_null() {
        let _ = ready.send(Err(
            "the system refused to create the input event tap".to_string()
        ));
        return;
    }
    shared.tap.store(tap.cast(), Ordering::SeqCst);
    // SAFETY: valid port; the run loop retains the source while it is added.
    let (run_loop, source) = unsafe {
        let source = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, tap, 0);
        let run_loop = CFRunLoopGetCurrent();
        CFRetain(run_loop as *const c_void);
        CFRunLoopAddSource(run_loop, source, kCFRunLoopCommonModes);
        (run_loop, source)
    };
    let _ = ready.send(Ok(run_loop as usize));

    while !shared.stop.load(Ordering::SeqCst) {
        // SAFETY: runs this thread's own loop for a short slice; `CFRunLoopStop`
        // from the owner ends the slice early.
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, LOOP_SLICE_SECONDS, 0) };
    }

    // SAFETY: tears down exactly what was created above, in reverse order.
    unsafe {
        CGEventTapEnable(tap, false);
        shared.tap.store(std::ptr::null_mut(), Ordering::SeqCst);
        CFRunLoopRemoveSource(run_loop, source, kCFRunLoopCommonModes);
        CFMachPortInvalidate(tap);
        CFRelease(source.cast());
        CFRelease(tap.cast());
    }
}

/// Makes the process known to the Process Manager. Without it the system-wide
/// AX element refuses to say which app is frontmost ("cannot complete"), because
/// the AX server cannot attribute the query to an application. This is the
/// whole of what `GetCurrentProcess` is used for here.
pub(super) fn register_process() {
    static REGISTERED: Once = Once::new();
    REGISTERED.call_once(|| {
        // SAFETY: looking a symbol up in the already loaded images.
        let sym = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"GetCurrentProcess".as_ptr()) };
        if sym.is_null() {
            return;
        }
        // SAFETY: `GetCurrentProcess(ProcessSerialNumber *)` takes two u32 words.
        let get_current_process: unsafe extern "C" fn(*mut [u32; 2]) -> i32 =
            unsafe { std::mem::transmute(sym) };
        let mut psn = [0u32; 2];
        // SAFETY: valid out pointer.
        unsafe { get_current_process(&mut psn) };
    });
}

/// The pid of the frontmost app, from the system-wide AX element.
pub(super) fn frontmost_pid() -> Option<u32> {
    super::background::native_front_pid().or_else(ax_frontmost_pid)
}

fn ax_frontmost_pid() -> Option<u32> {
    register_process();
    let system = AxElement::system_wide();
    system.set_timeout(0.25);
    system
        .element_attribute("AXFocusedApplication")
        .ok()??
        .pid()
}

struct EventTapGuard {
    /// `None`: input in any app is an intervention.
    target_pid: Option<u32>,
    session: TapSession,
    seen_events: u64,
    seen_unclassified: u64,
    seen_aborts: u64,
    frontmost: fn() -> Option<u32>,
    warnings: Vec<String>,
}

impl EventTapGuard {
    fn new(session: TapSession, frontmost: fn() -> Option<u32>) -> Self {
        let target_pid = session.shared.target_pid;
        // Typing in the target app can only be recognized if the frontmost app is known.
        let warnings = if target_pid.is_some() && frontmost().is_none() {
            vec!["the frontmost app cannot be determined, so typing or clicking in the target app will not stop this run (a double Esc still does)"
                .to_string()]
        } else {
            Vec::new()
        };
        Self {
            target_pid,
            seen_events: session.shared.events.load(Ordering::SeqCst),
            seen_unclassified: session.shared.unclassified.load(Ordering::SeqCst),
            seen_aborts: session.shared.aborts.load(Ordering::SeqCst),
            session,
            frontmost,
            warnings,
        }
    }
}

impl InputGuard for EventTapGuard {
    fn can_watch_held(&self) -> bool {
        self.warnings.is_empty() && !synth::secure_input_enabled()
    }

    fn set_held(&mut self, held: bool) {
        self.session.shared.held.store(held, Ordering::Relaxed);
    }

    fn poll(&mut self) -> Option<Interruption> {
        let shared = &self.session.shared;
        if shared.aborts.load(Ordering::SeqCst) != self.seen_aborts {
            return Some(Interruption::UserAbort);
        }
        if shared.events.load(Ordering::SeqCst) != self.seen_events {
            return Some(Interruption::UserIntervened);
        }
        let unclassified = shared.unclassified.load(Ordering::SeqCst);
        if unclassified != self.seen_unclassified {
            self.seen_unclassified = unclassified;
            if (self.frontmost)() == self.target_pid {
                return Some(Interruption::UserIntervened);
            }
        }
        None
    }

    fn warnings(&self) -> Vec<String> {
        self.warnings.clone()
    }
}

/// Used when the tap cannot be created: the run proceeds and says so.
struct UnavailableGuard {
    reason: String,
}

impl InputGuard for UnavailableGuard {
    fn poll(&mut self) -> Option<Interruption> {
        None
    }

    fn warnings(&self) -> Vec<String> {
        vec![format!(
            "user input is not being watched, so typing or clicking in the target app will not stop this run: {}",
            self.reason
        )]
    }
}

/// Starts watching for human input while a plan runs against `target_pid`.
pub fn guard_for(target_pid: Option<u32>) -> Box<dyn InputGuard> {
    // Resolve the native query before the event-tap callback first needs it.
    let _ = frontmost_pid();
    match TapSession::start(target_pid) {
        Ok(session) => Box::new(EventTapGuard::new(session, frontmost_pid)),
        Err(reason) => Box::new(UnavailableGuard { reason }),
    }
}

pub(super) fn idle_check(quiet: Duration) -> Result<crate::backend::IdleCheck, String> {
    let unavailable = "macOS Secure Event Input prevents observing the user's keyboard activity";
    if synth::secure_input_enabled() {
        return Err(unavailable.into());
    }
    let tap = TapSession::start(None)?;
    Ok(crate::backend::IdleCheck::new(move || {
        if synth::secure_input_enabled() {
            return Err(unavailable.into());
        }
        if tap.shared.tap.load(Ordering::Acquire).is_null() {
            return Err("the macOS activity monitor stopped".into());
        }
        let elapsed = tap.shared.started.elapsed();
        let activity = Duration::from_nanos(tap.shared.last_key_or_click.load(Ordering::Acquire));
        Ok(elapsed.saturating_sub(activity) >= quiet && !synth::input_held())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn two_escapes_within_a_second_abort() {
        let s = Shared::new(None);
        s.key_down(KEYCODE_ESCAPE, 0, at(100), None);
        assert_eq!(s.aborts.load(Ordering::SeqCst), 0);
        s.key_down(KEYCODE_ESCAPE, 0, at(900), None);
        assert_eq!(s.aborts.load(Ordering::SeqCst), 1);
        // A third press starts over instead of aborting again.
        s.key_down(KEYCODE_ESCAPE, 0, at(1000), None);
        assert_eq!(s.aborts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn slow_repeated_and_other_keys_do_not_abort() {
        let s = Shared::new(None);
        s.key_down(KEYCODE_ESCAPE, 0, at(0), None);
        s.key_down(KEYCODE_ESCAPE, 0, at(1500), None);
        assert_eq!(
            s.aborts.load(Ordering::SeqCst),
            0,
            "more than a second apart"
        );

        let s = Shared::new(None);
        s.key_down(KEYCODE_ESCAPE, 0, at(0), None);
        s.key_down(KEYCODE_ESCAPE, 1, at(100), None);
        s.key_down(KEYCODE_ESCAPE, 1, at(200), None);
        assert_eq!(
            s.aborts.load(Ordering::SeqCst),
            0,
            "auto-repeat is one long press"
        );

        let s = Shared::new(None);
        s.key_down(KEYCODE_ESCAPE, 0, at(0), None);
        s.key_down(0, 0, at(100), None);
        s.key_down(KEYCODE_ESCAPE, 0, at(200), None);
        assert_eq!(
            s.aborts.load(Ordering::SeqCst),
            1,
            "other keys in between do not reset the gesture"
        );
        assert_eq!(s.events.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn input_in_the_target_app_intervenes_but_input_elsewhere_does_not() {
        let session = TapSession::untapped(Some(42));
        let shared = Arc::clone(&session.shared);
        shared.human_event(Some(42)); // before the run
        let mut guard = EventTapGuard::new(session, || Some(42));
        assert_eq!(guard.poll(), None, "events from before the run are ignored");
        shared.human_event(Some(7));
        assert_eq!(
            guard.poll(),
            None,
            "the other app was frontmost at dispatch"
        );
        shared.key_down(0, 0, at(5), Some(42));
        assert_eq!(guard.poll(), Some(Interruption::UserIntervened));
    }

    #[test]
    fn a_double_escape_stops_a_run_whatever_app_is_in_front() {
        let session = TapSession::untapped(Some(42));
        let shared = Arc::clone(&session.shared);
        let mut guard = EventTapGuard::new(session, || Some(7));
        shared.key_down(KEYCODE_ESCAPE, 0, at(0), Some(7));
        shared.key_down(KEYCODE_ESCAPE, 0, at(300), Some(7));
        assert_eq!(guard.poll(), Some(Interruption::UserAbort));
    }

    #[test]
    fn an_unknown_frontmost_app_is_reported_as_a_warning() {
        let guard = EventTapGuard::new(TapSession::untapped(Some(42)), || None);
        assert_eq!(guard.warnings().len(), 1);
        let guard = EventTapGuard::new(TapSession::untapped(Some(42)), || Some(1));
        assert!(guard.warnings().is_empty());
    }

    /// The guard relies on the system handing the mark of a synthetic event on to
    /// event taps. This posts one pointer move to where the pointer already is and
    /// looks for it, with its mark, in a tap of its own.
    #[test]
    #[ignore = "posts a pointer event to the real desktop and needs Input Monitoring"]
    fn a_posted_event_reaches_an_event_tap_with_its_mark() {
        use std::sync::atomic::AtomicU32;

        const MOUSE_MOVED: u32 = 5;
        static MARKED: AtomicU32 = AtomicU32::new(0);
        static FROM_THIS_PROCESS: AtomicU32 = AtomicU32::new(0);

        extern "C" fn callback(
            _proxy: TapProxy,
            kind: u32,
            event: EventRef,
            _info: *mut c_void,
        ) -> EventRef {
            if kind == MOUSE_MOVED {
                // SAFETY: `event` is valid for the duration of the callback.
                let (data, pid) = unsafe {
                    (
                        CGEventGetIntegerValueField(event, synth::FIELD_SOURCE_USER_DATA),
                        CGEventGetIntegerValueField(event, synth::FIELD_SOURCE_PID),
                    )
                };
                if data == synth::SYNTHETIC_MARK {
                    MARKED.fetch_add(1, Ordering::SeqCst);
                }
                if pid == i64::from(std::process::id()) {
                    FROM_THIS_PROCESS.fetch_add(1, Ordering::SeqCst);
                }
            }
            event
        }

        // SAFETY: valid callback; no user info is used.
        let tap = unsafe {
            CGEventTapCreate(
                SESSION_EVENT_TAP,
                HEAD_INSERT,
                LISTEN_ONLY,
                1 << MOUSE_MOVED,
                callback,
                std::ptr::null_mut(),
            )
        };
        assert!(
            !tap.is_null(),
            "Input Monitoring access is needed for this test"
        );
        // SAFETY: valid port; everything created here is removed and released below.
        let (run_loop, source) = unsafe {
            let source = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, tap, 0);
            let run_loop = CFRunLoopGetCurrent();
            CFRunLoopAddSource(run_loop, source, kCFRunLoopCommonModes);
            (run_loop, source)
        };

        let synth = synth::Synth::new().expect("an event source");
        let at = synth::cursor_position().expect("the pointer position");
        synth
            .move_to(synth::Route::Hid, at)
            .expect("post a pointer move");
        for _ in 0..40 {
            // SAFETY: runs this thread's loop for a short slice.
            unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.05, 0) };
            if MARKED.load(Ordering::SeqCst) > 0 {
                break;
            }
        }

        // SAFETY: tears down what was created above.
        unsafe {
            CGEventTapEnable(tap, false);
            CFRunLoopRemoveSource(run_loop, source, kCFRunLoopCommonModes);
            CFMachPortInvalidate(tap);
            CFRelease(source.cast());
            CFRelease(tap.cast());
        }
        let marked = MARKED.load(Ordering::SeqCst);
        let own = FROM_THIS_PROCESS.load(Ordering::SeqCst);
        eprintln!("seen by the tap: {marked} with the mark, {own} from this process");
        assert!(
            marked > 0,
            "the mark did not survive the way to an event tap"
        );
    }

    #[test]
    fn reenabling_is_rate_limited_and_skipped_without_a_tap() {
        let s = Shared::new(None);
        // No tap port yet: nothing to re-enable, and no timestamp is recorded.
        s.reenable(at(10));
        assert_eq!(s.last_reenable.load(Ordering::SeqCst), 0);
    }
}
