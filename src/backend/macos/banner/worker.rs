//! Keep the AppKit connection and hidden panels ready between takeovers.

use std::ffi::c_void;
use std::io::{BufRead, Write};
use std::process::ExitCode;
use std::ptr;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use core_foundation_sys::runloop::{
    kCFRunLoopDefaultMode, CFRunLoopAddSource, CFRunLoopGetCurrent, CFRunLoopRef,
    CFRunLoopRunInMode, CFRunLoopSourceContext, CFRunLoopSourceCreate, CFRunLoopSourceRef,
    CFRunLoopSourceSignal, CFRunLoopWakeUp,
};
use objc2::rc::{autoreleasepool, Retained};
use objc2::{msg_send, MainThreadMarker};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSPanel, NSScreen, NSScreenSaverWindowLevel,
    NSWorkspace,
};
use objc2_foundation::{NSObjectProtocol, NSRect, NSString};

use super::{make_strip, strip_rect};
use crate::backend::macos::apps::{self, WindowVisibility};
use crate::banner::READY_LINE;

const FAST_CONFIRM: Duration = Duration::from_millis(500);
const SHOW_CONFIRM: Duration = Duration::from_millis(1250);

struct Panel {
    rect: NSRect,
    screen: Arc<str>,
    window: Retained<NSPanel>,
}

struct PanelId {
    screen: Arc<str>,
    number: u32,
}

fn screen_name(screen: &NSScreen) -> Arc<str> {
    if !screen.respondsToSelector(objc2::sel!(localizedName)) {
        return "unnamed screen".into();
    }
    // SAFETY: the selector is available and returns the documented NSString.
    let name: Retained<NSString> = unsafe { msg_send![screen, localizedName] };
    name.to_string().into()
}

fn visibility_error(
    show: bool,
    panels: &[PanelId],
    states: Option<&[Option<WindowVisibility>]>,
) -> String {
    let front = autoreleasepool(|_| {
        NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .map(|app| {
                let pid = app.processIdentifier();
                let name = app.bundleIdentifier().or_else(|| app.localizedName());
                name.map_or_else(
                    || format!("pid {pid}"),
                    |name| format!("{name:?} (pid {pid})"),
                )
            })
            .unwrap_or_else(|| "unknown".into())
    });
    let panels = panels
        .iter()
        .enumerate()
        .map(|(i, panel)| {
            let status = match states.map(|states| states[i]) {
                None => "WindowServer snapshot unavailable".into(),
                Some(None) => "not returned by WindowServer".into(),
                Some(Some(state)) => {
                    let onscreen = match state.onscreen {
                        Some(true) => "true",
                        Some(false) => "false",
                        None => "unknown",
                    };
                    let level = state
                        .level
                        .map_or_else(|| "unknown".into(), |level| level.to_string());
                    format!("onscreen={onscreen}, level={level}")
                }
            };
            format!("{:?} window {}: {status}", panel.screen, panel.number)
        })
        .collect::<Vec<_>>()
        .join("; ");
    let message = if show {
        "WindowServer did not show a screen-saver-level banner on every screen"
    } else {
        "WindowServer did not hide all banner panels"
    };
    format!("{message}; front app: {front}; {panels}")
}

struct Wake {
    run_loop: CFRunLoopRef,
    source: CFRunLoopSourceRef,
}

// The signal and wake APIs support cross-thread calls. The source is kept
// attached to the main run loop until the worker process exits.
unsafe impl Send for Wake {}

impl Wake {
    fn signal(&self) {
        // SAFETY: both objects stay live until the worker exits.
        unsafe {
            CFRunLoopSourceSignal(self.source);
            CFRunLoopWakeUp(self.run_loop);
        }
    }
}

extern "C" fn wake_only(_: *const c_void) {}

fn refresh(mtm: MainThreadMarker, panels: &mut Vec<Panel>) -> Result<(), String> {
    let screens = NSScreen::screens(mtm);
    if screens.is_empty() {
        return Err("there is no screen to show the banner on".into());
    }
    if panels.len() != screens.len()
        || !screens
            .iter()
            .zip(panels.iter())
            .all(|(screen, panel)| strip_rect(&screen) == panel.rect)
    {
        for panel in panels.iter() {
            panel.window.orderOut(None);
        }
        *panels = screens
            .iter()
            .map(|screen| Panel {
                rect: strip_rect(&screen),
                screen: screen_name(&screen),
                window: make_strip(mtm, &screen),
            })
            .collect();
    }
    Ok(())
}

struct Request {
    show: bool,
    reply: mpsc::SyncSender<Result<Vec<PanelId>, String>>,
}

fn change_panels(
    mtm: MainThreadMarker,
    panels: &mut Vec<Panel>,
    show: bool,
) -> Result<Vec<PanelId>, String> {
    if show {
        refresh(mtm, panels)?;
    }
    panels
        .iter()
        .map(|panel| {
            if show {
                panel.window.orderFrontRegardless();
                panel.window.display();
            } else {
                panel.window.orderOut(None);
            }
            u32::try_from(panel.window.windowNumber())
                .ok()
                .filter(|id| *id != 0)
                .map(|number| PanelId {
                    screen: panel.screen.clone(),
                    number,
                })
                .ok_or_else(|| {
                    format!(
                        "WindowServer has not assigned a banner window for {:?}",
                        panel.screen
                    )
                })
        })
        .collect()
}

fn set_visible(show: bool, requests: &mpsc::Sender<Request>, wake: &Wake) -> Result<(), String> {
    let (reply, done) = mpsc::sync_channel(1);
    requests
        .send(Request { show, reply })
        .map_err(|_| "the banner's main thread ended".to_owned())?;
    wake.signal();
    let panels = done
        .recv_timeout(Duration::from_secs(2))
        .map_err(|_| "AppKit did not update the banner".to_owned())??;
    let ids = panels.iter().map(|panel| panel.number);
    let level = NSScreenSaverWindowLevel as i32;
    let started = Instant::now();
    let limit = if show { SHOW_CONFIRM } else { FAST_CONFIRM };
    loop {
        if apps::windows_have_visibility(ids.clone(), level, show) {
            return Ok(());
        }
        let elapsed = started.elapsed();
        if elapsed >= limit {
            let states = apps::window_visibility(ids);
            // A Space transition can finish between the last poll and this snapshot.
            if show
                && states.as_ref().is_some_and(|states| {
                    states.iter().all(|state| {
                        state.is_some_and(|s| {
                            s.onscreen == Some(true) && s.level == Some(f64::from(level))
                        })
                    })
                })
            {
                return Ok(());
            }
            return Err(visibility_error(show, &panels, states.as_deref()));
        }
        // Check promptly normally, then back off while waiting for a Space.
        let interval = if elapsed < FAST_CONFIRM { 2 } else { 12 };
        thread::sleep(Duration::from_millis(interval).min(limit - elapsed));
    }
}

fn listen(reusable: bool, requests: mpsc::Sender<Request>, wake: Wake) -> std::io::Result<()> {
    let mut stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    if reusable {
        writeln!(stdout, "idle")?;
    } else {
        match set_visible(true, &requests, &wake) {
            Ok(()) => writeln!(stdout, "{READY_LINE}")?,
            Err(error) => {
                writeln!(stdout, "error: {error}")?;
                return stdout.flush();
            }
        }
    }
    stdout.flush()?;
    let mut line = String::new();
    loop {
        line.clear();
        if stdin.read_line(&mut line)? == 0 {
            return Ok(());
        }
        if !reusable {
            continue;
        }
        let (visible, ack) = match line.trim_end() {
            "show" => (true, READY_LINE),
            "hide" => (false, "hidden"),
            _ => {
                writeln!(stdout, "error: unknown banner command")?;
                return stdout.flush();
            }
        };
        match set_visible(visible, &requests, &wake) {
            Ok(()) => writeln!(stdout, "{ack}")?,
            Err(error) => {
                writeln!(stdout, "error: {error}")?;
                return stdout.flush();
            }
        }
        stdout.flush()?;
    }
}

pub(super) fn run(reusable: bool) -> ExitCode {
    let Some(mtm) = MainThreadMarker::new() else {
        println!("error: the banner must run on the main thread");
        return ExitCode::FAILURE;
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let mut panels = Vec::new();
    if let Err(error) = refresh(mtm, &mut panels) {
        println!("error: {error}");
        return ExitCode::FAILURE;
    }
    app.finishLaunching();
    let mut context = CFRunLoopSourceContext {
        version: 0,
        info: ptr::null_mut(),
        retain: None,
        release: None,
        copyDescription: None,
        equal: None,
        hash: None,
        schedule: None,
        cancel: None,
        perform: wake_only,
    };
    // SAFETY: the source copies its context and is kept for the entire
    // worker lifetime. Only this thread runs the main loop and uses AppKit.
    let wake = unsafe {
        let run_loop = CFRunLoopGetCurrent();
        let source = CFRunLoopSourceCreate(ptr::null(), 0, &mut context);
        if source.is_null() {
            println!("error: cannot create the banner run loop source");
            return ExitCode::FAILURE;
        }
        CFRunLoopAddSource(run_loop, source, kCFRunLoopDefaultMode);
        Wake { run_loop, source }
    };
    let (requests, incoming) = mpsc::channel();
    thread::spawn(move || {
        // Closing stdin is the lifetime signal even while a banner is visible.
        std::process::exit(i32::from(listen(reusable, requests, wake).is_err()));
    });
    loop {
        autoreleasepool(|_| {
            // SAFETY: the source wakes this mode after enqueueing a command.
            unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 600.0, 1) };
            while let Ok(request) = incoming.try_recv() {
                let result = change_panels(mtm, &mut panels, request.show);
                let _ = request.reply.send(result);
            }
        });
    }
}
