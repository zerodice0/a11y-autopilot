//! AX notifications can wake a settle wait, but are not a cache barrier.

use std::cell::{Cell, RefCell};
use std::ptr;
use std::time::Duration;

use core_foundation::base::TCFType;
use core_foundation::string::CFString;
use core_foundation_sys::base::{CFRelease, CFRetain, CFTypeRef};
use core_foundation_sys::runloop::{
    kCFRunLoopDefaultMode, CFRunLoopAddSource, CFRunLoopGetCurrent, CFRunLoopRef,
    CFRunLoopRemoveSource, CFRunLoopRunInMode, CFRunLoopSourceRef,
};
use core_foundation_sys::string::CFStringRef;

use super::{AxElement, AxError};

type Callback = unsafe extern "C" fn(CFTypeRef, CFTypeRef, CFStringRef, *mut std::ffi::c_void);

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXObserverCreate(pid: i32, callback: Callback, observer: *mut CFTypeRef) -> AxError;
    fn AXObserverGetRunLoopSource(observer: CFTypeRef) -> CFRunLoopSourceRef;
    fn AXObserverAddNotification(
        observer: CFTypeRef,
        element: CFTypeRef,
        notification: CFStringRef,
        context: *mut std::ffi::c_void,
    ) -> AxError;
    fn AXObserverRemoveNotification(
        observer: CFTypeRef,
        element: CFTypeRef,
        notification: CFStringRef,
    ) -> AxError;
}

unsafe extern "C" fn notified(
    _: CFTypeRef,
    _: CFTypeRef,
    _: CFStringRef,
    context: *mut std::ffi::c_void,
) {
    // The source only runs on its owner's thread, where the retained box
    // outlives it. Do not call AX from inside its own notification callback.
    let generation = unsafe { &*context.cast::<Cell<u64>>() };
    generation.set(generation.get().wrapping_add(1));
}

struct Observer {
    window: AxElement,
    raw: CFTypeRef,
    source: CFRunLoopSourceRef,
    run_loop: CFRunLoopRef,
    generation: Box<Cell<u64>>,
    target: Option<AxElement>,
    value_registered: bool,
    window_notifications: bool,
}

impl Observer {
    fn new(window: &AxElement) -> Option<Self> {
        let pid = window.pid()?;
        let mut raw = ptr::null();
        // SAFETY: valid callback and out pointer; the create result is owned.
        if unsafe { AXObserverCreate(pid as i32, notified, &mut raw) } != 0 || raw.is_null() {
            return None;
        }
        // SAFETY: raw is a live observer and owns its source. Retain the
        // current loop so dropping thread-local state can remove that source.
        let (source, run_loop) = unsafe {
            let source = AXObserverGetRunLoopSource(raw);
            let run_loop = CFRunLoopGetCurrent();
            CFRetain(run_loop.cast());
            CFRunLoopAddSource(run_loop, source, kCFRunLoopDefaultMode);
            (source, run_loop)
        };
        let mut observer = Self {
            window: window.clone(),
            raw,
            source,
            run_loop,
            generation: Box::new(Cell::new(0)),
            target: None,
            value_registered: false,
            window_notifications: false,
        };
        let app = AxElement::application(pid);
        let focus = observer.add(&app, "AXFocusedUIElementChanged");
        let layout = observer.add(window, "AXLayoutChanged");
        observer.window_notifications = focus || layout;
        Some(observer)
    }

    fn add(&self, el: &AxElement, name: &str) -> bool {
        let name = CFString::new(name);
        let context = ptr::from_ref(self.generation.as_ref()).cast_mut().cast();
        // SAFETY: the observer and boxed callback context outlive its source.
        unsafe {
            AXObserverAddNotification(self.raw, el.0, name.as_concrete_TypeRef(), context) == 0
        }
    }

    fn watch_value(&mut self, target: Option<AxElement>) {
        if self.target == target {
            return;
        }
        if self.value_registered {
            if let Some(old) = &self.target {
                let name = CFString::new("AXValueChanged");
                // SAFETY: all three references are live on this thread.
                unsafe {
                    AXObserverRemoveNotification(self.raw, old.0, name.as_concrete_TypeRef())
                };
            }
        }
        self.value_registered = target
            .as_ref()
            .is_some_and(|el| el.pid() == self.window.pid() && self.add(el, "AXValueChanged"));
        self.target = target;
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        // SAFETY: remove the source before dropping its callback context.
        unsafe {
            CFRunLoopRemoveSource(self.run_loop, self.source, kCFRunLoopDefaultMode);
            CFRelease(self.raw);
            CFRelease(self.run_loop.cast());
        }
    }
}

#[derive(Default)]
struct Pending {
    armed: bool,
    last_read: Option<AxElement>,
    observer: Option<Observer>,
}

thread_local! {
    static WATCH: RefCell<Pending> = RefCell::new(Pending::default());
}

pub(in crate::backend::macos) fn cursor(window: &AxElement) -> u64 {
    WATCH.with_borrow_mut(|watch| {
        watch.armed = true;
        watch.last_read = None;
        watch
            .observer
            .as_ref()
            .filter(|obs| &obs.window == window)
            .map_or(0, |obs| obs.generation.get())
    })
}

pub(in crate::backend::macos) fn did_read(el: &AxElement) {
    WATCH.with_borrow_mut(|watch| {
        if watch.armed && watch.last_read.as_ref() != Some(el) {
            watch.last_read = Some(el.clone());
        }
    });
}

pub(in crate::backend::macos) fn wait(window: &AxElement, cursor: u64, limit: Duration) -> bool {
    WATCH.with_borrow_mut(|watch| {
        watch.armed = false;
        let target = watch.last_read.take();
        if watch
            .observer
            .as_ref()
            .is_none_or(|obs| &obs.window != window)
        {
            watch.observer = Observer::new(window);
        }
        let Some(observer) = watch.observer.as_mut() else {
            return false;
        };
        observer.watch_value(target);
        if !observer.value_registered && !observer.window_notifications {
            return false;
        }
        if observer.generation.get() == cursor {
            // A late or missing notification only costs this short wait; the
            // caller always polls the real condition again afterwards.
            unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, limit.as_secs_f64(), 1) };
        }
        true
    })
}
