//! Optional libei sender for a portal-authorized RemoteDesktop session.

use std::ffi::{c_char, c_int, c_void};
use std::io;
use std::os::fd::{IntoRawFd, OwnedFd};
use std::ptr::NonNull;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

macro_rules! handles {
    ($($name:ident),+ $(,)?) => { $(
        #[repr(C)]
        struct $name { _opaque: [u8; 0] }
    )+ };
}
handles!(Context, Device, Event, Seat, Region, Ping);

macro_rules! libei {
    ($($name:ident($($arg:ty),*) $(-> $ret:ty)?;)+) => {
        struct Api { $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)+ }
        impl Api {
            fn load() -> Option<Self> {
                // SAFETY: the library and symbol strings are NUL terminated.
                unsafe {
                    let lib = libc::dlopen(c"libei.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
                    if lib.is_null() { return None; }
                    $(let $name = libc::dlsym(lib, concat!(stringify!($name), "\0").as_ptr().cast());
                    if $name.is_null() {
                        libc::dlclose(lib);
                        return None;
                    })+
                    // Keep the successfully loaded library resident for the process lifetime.
                    Some(Self { $($name: std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) $(-> $ret)?>($name),)+ })
                }
            }
        }
    };
}

libei! {
    ei_new_sender(*mut c_void) -> *mut Context;
    ei_unref(*mut Context) -> *mut Context;
    ei_configure_name(*mut Context, *const c_char);
    ei_setup_backend_fd(*mut Context, c_int) -> c_int;
    ei_setup_backend_socket(*mut Context, *const c_char) -> c_int;
    ei_get_fd(*mut Context) -> c_int;
    ei_dispatch(*mut Context);
    ei_get_event(*mut Context) -> *mut Event;
    ei_event_unref(*mut Event) -> *mut Event;
    ei_event_get_type(*mut Event) -> c_int;
    ei_event_get_seat(*mut Event) -> *mut Seat;
    ei_event_get_device(*mut Event) -> *mut Device;
    ei_event_keyboard_get_xkb_mods_depressed(*mut Event) -> u32;
    ei_event_keyboard_get_xkb_mods_latched(*mut Event) -> u32;
    ei_event_keyboard_get_xkb_mods_locked(*mut Event) -> u32;
    ei_event_keyboard_get_xkb_group(*mut Event) -> u32;
    ei_event_pong_get_ping(*mut Event) -> *mut Ping;
    ei_ping_get_id(*mut Ping) -> u64;
    ei_new_ping(*mut Context) -> *mut Ping;
    ei_ping(*mut Ping);
    ei_ping_unref(*mut Ping) -> *mut Ping;
    ei_seat_has_capability(*mut Seat, c_int) -> bool;
    ei_device_has_capability(*mut Device, c_int) -> bool;
    ei_device_ref(*mut Device) -> *mut Device;
    ei_device_unref(*mut Device) -> *mut Device;
    ei_device_get_region_at(*mut Device, f64, f64) -> *mut Region;
    ei_device_start_emulating(*mut Device, u32);
    ei_device_frame(*mut Device, u64);
    ei_now(*mut Context) -> u64;
    ei_device_pointer_motion_absolute(*mut Device, f64, f64);
    ei_device_button_button(*mut Device, u32, bool);
    ei_device_scroll_discrete(*mut Device, i32, i32);
    ei_device_keyboard_key(*mut Device, u32, bool);
}

type Text = unsafe extern "C" fn(*mut Device, *const c_char, usize);

fn text_api() -> Option<Text> {
    static TEXT_API: LazyLock<Option<Text>> = LazyLock::new(|| {
        api()?;
        // SAFETY: the resident libei defines this signature in version 1.6 or later.
        unsafe {
            let handle = libc::dlopen(c"libei.so.1".as_ptr(), libc::RTLD_NOLOAD | libc::RTLD_NOW);
            if handle.is_null() {
                return None;
            }
            let ptr = libc::dlsym(handle, c"ei_device_text_utf8_with_length".as_ptr());
            libc::dlclose(handle);
            (!ptr.is_null()).then(|| std::mem::transmute::<*mut c_void, Text>(ptr))
        }
    });
    *TEXT_API
}

// ei_seat_bind_capabilities is variadic, terminated by a zero capability.
type Bind = unsafe extern "C" fn(*mut Seat, ...);

const ABSOLUTE: c_int = 1 << 1;
const KEYBOARD: c_int = 1 << 2;
const SCROLL: c_int = 1 << 4;
const BUTTON: c_int = 1 << 5;
const TEXT: c_int = 1 << 6;
const BASE: [c_int; 4] = [ABSOLUTE, KEYBOARD, SCROLL, BUTTON];
const DISCONNECT: c_int = 2;
const SEAT_ADDED: c_int = 3;
const DEVICE_REMOVED: c_int = 6;
const DEVICE_PAUSED: c_int = 7;
const DEVICE_RESUMED: c_int = 8;
const KEYBOARD_MODIFIERS: c_int = 9;
const PONG: c_int = 90;
const WAIT: Duration = Duration::from_millis(500);

fn api() -> Option<&'static (Api, Bind)> {
    static LIBRARY: LazyLock<Option<(Api, Bind)>> = LazyLock::new(|| {
        let api = Api::load()?;
        // SAFETY: Api::load retained the handle; the symbol has the libei C ABI.
        let bind = unsafe {
            let lib = libc::dlopen(c"libei.so.1".as_ptr(), libc::RTLD_NOLOAD | libc::RTLD_NOW);
            if lib.is_null() {
                return None;
            }
            let bind = libc::dlsym(lib, c"ei_seat_bind_capabilities".as_ptr());
            libc::dlclose(lib);
            if bind.is_null() {
                return None;
            }
            std::mem::transmute::<*mut c_void, Bind>(bind)
        };
        Some((api, bind))
    });
    LIBRARY.as_ref()
}

pub fn available() -> bool {
    api().is_some()
}

pub fn text_available() -> bool {
    text_api().is_some()
}

pub struct Sender {
    api: &'static Api,
    context: NonNull<Context>,
    bind: Bind,
    devices: Vec<NonNull<Device>>,
    pong: Option<u64>,
    wants_text: bool,
    disconnected: bool,
    sequence: u32,
    modifiers: Option<(NonNull<Device>, [u32; 4])>,
}

// SAFETY: the context is exclusively owned and libei needs serialization, not a fixed thread.
unsafe impl Send for Sender {}

impl Sender {
    pub fn new(fd: OwnedFd) -> Result<Self, String> {
        Self::connect(|api, context| {
            // SAFETY: the live context takes ownership of the descriptor.
            unsafe { (api.ei_setup_backend_fd)(context, fd.into_raw_fd()) }
        })
    }

    pub fn from_env() -> Result<Self, String> {
        Self::connect(|api, context| {
            // SAFETY: a NULL path asks libei to use the configured LIBEI_SOCKET.
            unsafe { (api.ei_setup_backend_socket)(context, std::ptr::null()) }
        })
    }

    fn connect(setup: impl FnOnce(&Api, *mut Context) -> c_int) -> Result<Self, String> {
        let (api, bind) = api().ok_or("libei is not installed")?;
        // SAFETY: creates a new owned context with no user data.
        let context = NonNull::new(unsafe { (api.ei_new_sender)(std::ptr::null_mut()) })
            .ok_or("cannot allocate an EIS sender")?;
        let mut sender = Self {
            api,
            context,
            bind: *bind,
            devices: Vec::new(),
            pong: None,
            wants_text: false,
            disconnected: false,
            sequence: 0,
            modifiers: None,
        };
        // SAFETY: the context is live and the name is NUL terminated.
        unsafe { (api.ei_configure_name)(context.as_ptr(), c"a11y-autopilot".as_ptr()) };
        let result = setup(api, context.as_ptr());
        if result < 0 {
            return Err(format!(
                "cannot connect to EIS: {}",
                io::Error::from_raw_os_error(-result)
            ));
        }
        sender.wait_for("the authorized EIS devices", |sender| {
            BASE.iter().all(|&cap| sender.device(cap).is_some())
                && (!sender.wants_text || sender.device(TEXT).is_some())
        })?;
        Ok(sender)
    }

    fn wait_for(&mut self, what: &str, ready: impl Fn(&Self) -> bool) -> Result<(), String> {
        let deadline = Instant::now() + WAIT;
        loop {
            self.dispatch()?;
            if ready(self) {
                return Ok(());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!(
                    "the Wayland compositor did not acknowledge {what} in time"
                ));
            }
            // SAFETY: context and returned descriptor live for the duration of poll.
            let mut fd = libc::pollfd {
                fd: unsafe { (self.api.ei_get_fd)(self.context.as_ptr()) },
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut fd, 1, left.as_millis().max(1) as c_int) } < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error.to_string());
                }
            }
        }
    }

    fn sync(&mut self) -> Result<(), String> {
        let api = self.api;
        // SAFETY: the ping is owned until unref; the context is live.
        let id = unsafe {
            let ping = NonNull::new((api.ei_new_ping)(self.context.as_ptr()))
                .ok_or("cannot allocate an EIS round trip")?;
            let id = (api.ei_ping_get_id)(ping.as_ptr());
            (api.ei_ping)(ping.as_ptr());
            (api.ei_ping_unref)(ping.as_ptr());
            id
        };
        self.wait_for("the EIS event", |sender| sender.pong == Some(id))
    }

    fn dispatch(&mut self) -> Result<(), String> {
        let api = self.api;
        // SAFETY: all events and transient references belong to this live context.
        unsafe {
            (api.ei_dispatch)(self.context.as_ptr());
            loop {
                let event = (api.ei_get_event)(self.context.as_ptr());
                if event.is_null() {
                    break;
                }
                match (api.ei_event_get_type)(event) {
                    DISCONNECT => self.disconnected = true,
                    PONG => {
                        self.pong = Some((api.ei_ping_get_id)((api.ei_event_pong_get_ping)(event)))
                    }
                    SEAT_ADDED => {
                        let seat = (api.ei_event_get_seat)(event);
                        self.wants_text |= text_api().is_some() && (api.ei_seat_has_capability)(seat, TEXT);
                        for cap in BASE.into_iter().chain(self.wants_text.then_some(TEXT)) {
                            if (api.ei_seat_has_capability)(seat, cap) {
                                (self.bind)(seat, cap, 0 as c_int);
                            }
                        }
                    }
                    KEYBOARD_MODIFIERS => {
                        if let Some(device) = NonNull::new((api.ei_event_get_device)(event)) {
                            self.modifiers = Some((device, [
                                (api.ei_event_keyboard_get_xkb_mods_depressed)(event),
                                (api.ei_event_keyboard_get_xkb_mods_latched)(event),
                                (api.ei_event_keyboard_get_xkb_mods_locked)(event),
                                (api.ei_event_keyboard_get_xkb_group)(event),
                            ]));
                        }
                    }
                    state @ (DEVICE_PAUSED | DEVICE_REMOVED | DEVICE_RESUMED) => {
                        if let Some(device) = NonNull::new((api.ei_event_get_device)(event)) {
                            let pos = self.devices.iter().position(|d| *d == device);
                            if state == DEVICE_RESUMED && pos.is_none() {
                                self.sequence = self.sequence.wrapping_add(1);
                                (api.ei_device_ref)(device.as_ptr());
                                self.devices.push(device);
                                (api.ei_device_start_emulating)(device.as_ptr(), self.sequence);
                            } else if state != DEVICE_RESUMED {
                                if self.modifiers.is_some_and(|(keyboard, _)| keyboard == device) {
                                    self.modifiers = None;
                                }
                                if let Some(pos) = pos {
                                    self.devices.swap_remove(pos);
                                    (api.ei_device_unref)(device.as_ptr());
                                }
                            }
                        }
                    }
                    _ => (),
                }
                (api.ei_event_unref)(event);
            }
        }
        if self.disconnected {
            Err("the Wayland EIS connection closed".into())
        } else {
            Ok(())
        }
    }

    fn device(&self, cap: c_int) -> Option<NonNull<Device>> {
        self.devices.iter().copied().find(|d| {
            // SAFETY: self.devices owns a reference for each resumed device.
            unsafe { (self.api.ei_device_has_capability)(d.as_ptr(), cap) }
        })
    }

    fn send(
        &mut self,
        device: NonNull<Device>,
        event: impl FnOnce(&Api, *mut Device),
    ) -> Result<(), String> {
        event(self.api, device.as_ptr());
        // SAFETY: both handles are live and this device is emulating.
        unsafe {
            (self.api.ei_device_frame)(device.as_ptr(), (self.api.ei_now)(self.context.as_ptr()));
        }
        self.sync()
    }

    fn send_to(&mut self, cap: c_int, event: impl FnOnce(&Api, *mut Device)) -> Result<(), String> {
        self.dispatch()?;
        let device = self
            .device(cap)
            .ok_or("the required Wayland EIS device is not available")?;
        self.send(device, event)
    }

    pub fn keyboard_modifiers(&mut self) -> Result<Option<[u32; 4]>, String> {
        self.sync()?;
        Ok(self.modifiers.and_then(|(device, state)| {
            (self.device(KEYBOARD) == Some(device)).then_some(state)
        }))
    }

    pub fn has_text(&mut self) -> Result<bool, String> {
        self.dispatch()?;
        Ok(self.device(TEXT).is_some())
    }

    pub fn text(&mut self, text: &str) -> Result<(), String> {
        let send = text_api().ok_or("the installed libei has no text support")?;
        // libei expects a trailing NUL even when a byte length is supplied.
        let text = std::ffi::CString::new(text).map_err(|_| "the text contains a NUL")?;
        self.send_to(TEXT, |_, d| {
            // SAFETY: the text and resumed device are valid for this call.
            unsafe { send(d, text.as_ptr(), text.as_bytes().len()) }
        })
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        self.devices.iter().any(|device| {
            // SAFETY: each pointer is owned by this sender and these calls are read-only.
            unsafe {
                (self.api.ei_device_has_capability)(device.as_ptr(), ABSOLUTE)
                    && !(self.api.ei_device_get_region_at)(device.as_ptr(), x, y).is_null()
            }
        })
    }

    pub fn motion(&mut self, x: f64, y: f64) -> Result<(), String> {
        self.dispatch()?;
        let d = self
            .devices
            .iter()
            .copied()
            .find(|d| {
                // SAFETY: devices are live; only absolute devices have usable regions.
                unsafe {
                    (self.api.ei_device_has_capability)(d.as_ptr(), ABSOLUTE)
                        && !(self.api.ei_device_get_region_at)(d.as_ptr(), x, y).is_null()
                }
            })
            .ok_or("the point is outside the authorized Wayland EIS regions")?;
        self.send(d, |api, d| unsafe {
            (api.ei_device_pointer_motion_absolute)(d, x, y)
        })
    }

    pub fn button(&mut self, code: i32, down: bool) -> Result<(), String> {
        self.send_to(BUTTON, |api, d| unsafe {
            (api.ei_device_button_button)(d, code as u32, down)
        })
    }

    pub fn key(&mut self, code: i32, down: bool) -> Result<(), String> {
        self.send_to(KEYBOARD, |api, d| unsafe {
            (api.ei_device_keyboard_key)(d, code as u32, down)
        })
    }

    pub fn scroll(&mut self, axis: u32, ticks: i32) -> Result<(), String> {
        let ticks = ticks.saturating_mul(120);
        let (x, y) = if axis == 0 { (0, ticks) } else { (ticks, 0) };
        self.send_to(SCROLL, |api, d| unsafe {
            (api.ei_device_scroll_discrete)(d, x, y)
        })
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        // SAFETY: these owned references are each released once.
        unsafe {
            for d in self.devices.drain(..) {
                (self.api.ei_device_unref)(d.as_ptr());
            }
            (self.api.ei_unref)(self.context.as_ptr());
        }
    }
}
