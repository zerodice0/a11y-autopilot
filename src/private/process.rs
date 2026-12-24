//! Supervises the virtual display and keeps all its services on private buses.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use async_io::Timer;
use futures_lite::future::{block_on, or};
use serde_json::json;
use zbus::blocking::connection::Builder;

use super::{SUPERVISOR, WORKER};
use crate::backend::linux::{permission_store, APP_ID};

const WAIT: Duration = Duration::from_secs(4);
const BUS_TIMEOUT: Duration = Duration::from_secs(2);
static STOP: AtomicBool = AtomicBool::new(false);
type Env = BTreeMap<OsString, OsString>;

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn stopping() -> bool {
    STOP.load(Ordering::Relaxed)
}

fn signal_setup() -> io::Result<()> {
    unsafe {
        if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) == -1 {
            return Err(io::Error::last_os_error());
        }
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = stop as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
            if libc::sigaction(signal, &action, std::ptr::null_mut()) == -1 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Display {
    KWin,
    Umbriel,
    Xvfb,
}

impl Display {
    fn name(self) -> &'static str {
        match self {
            Self::KWin => "kwin_wayland",
            Self::Umbriel => "umbriel",
            Self::Xvfb => "Xvfb",
        }
    }

    fn session(self) -> &'static str {
        match self {
            Self::Xvfb => "x11",
            _ => "wayland",
        }
    }

    fn desktop(self) -> &'static str {
        match self {
            Self::KWin => "KDE",
            Self::Umbriel => "umbriel",
            Self::Xvfb => "Openbox",
        }
    }
}

pub(super) fn arm_parent_death(command: &mut Command) {
    let parent = std::process::id() as libc::pid_t;
    // Linux sends this signal when the spawning thread exits, so each caller
    // must spawn from a thread that owns the child's complete lifetime.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(io::Error::from_raw_os_error(libc::ECHILD));
            }
            Ok(())
        });
    }
}

/// Reaps descendants and the runtime even if the supervisor itself is killed.
#[doc(hidden)]
pub fn guard_session(generation: u64) -> ExitCode {
    report_startup(setup_guardian(generation))
}

fn setup_guardian(generation: u64) -> Result<(), String> {
    signal_setup().map_err(|e| format!("cannot arm private desktop cleanup: {e}"))?;
    let root =
        new_runtime().map_err(|e| format!("cannot create a private runtime directory: {e}"))?;
    let result = run_supervisor(generation, &root);
    // After an unclean exit, D-Bus services and apps can outlive their
    // immediate parents. The guardian is their next subreaper.
    reap_children(Duration::from_millis(150));
    for display in [Display::KWin, Display::Umbriel, Display::Xvfb] {
        remove_runtime(&root.join(display.name()));
    }
    let _ = fs::remove_dir(&root);
    result
}

fn run_supervisor(generation: u64, root: &Path) -> Result<(), String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("cannot find the MCP executable: {e}"))?;
    let mut command = Command::new(exe);
    command
        .arg(SUPERVISOR)
        .arg(generation.to_string())
        .arg(root);
    arm_parent_death(&mut command);
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot start the private desktop supervisor: {e}"))?;
    wait_for_stop(&mut child)?;
    if stopping() && child.try_wait().is_ok_and(|s| s.is_none()) {
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        // Let the supervisor's normal Xvfb, D-Bus and runtime teardown finish.
        let deadline = Instant::now() + Duration::from_secs(2);
        while child.try_wait().is_ok_and(|s| s.is_none()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
    }
    Ok(())
}

/// Runs a compositor and its worker under the guardian.
#[doc(hidden)]
pub fn supervise(generation: u64, root: &Path) -> ExitCode {
    report_startup(
        signal_setup()
            .map_err(|e| format!("cannot arm private desktop cleanup: {e}"))
            .and_then(|()| run(generation, root)),
    )
}

fn report_startup(result: Result<(), String>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) if !stopping() => {
            // The controller's initialize request is waiting in stdin until a
            // compositor is ready. No child has written to stdout on this path.
            println!(
                "{}",
                json!({"jsonrpc":"2.0","id":0,"error":{"code":-32000,"message":message}})
            );
            ExitCode::FAILURE
        }
        Err(_) => ExitCode::SUCCESS,
    }
}

fn run(generation: u64, root: &Path) -> Result<(), String> {
    let original = std::env::vars_os().collect::<Env>();
    let mut reasons = Vec::new();
    for display in [Display::KWin, Display::Umbriel, Display::Xvfb] {
        if stopping() {
            return Ok(());
        }
        match Realm::start(display, root, &original) {
            Ok(desktop) => return desktop.serve(generation, &original),
            Err(e) => reasons.push(format!("{}: {e}", display.name())),
        }
    }
    Err(format!(
        "no private compositor could start ({})",
        reasons.join("; ")
    ))
}

struct Realm {
    runtime: PathBuf,
    env: Env,
    xvfb: Option<XvfbServer>,
}

impl Realm {
    fn start(display: Display, root: &Path, original: &Env) -> Result<Self, String> {
        let program = executable(display.name(), original)
            .ok_or_else(|| "executable not found on PATH".to_string())?;
        let bus = executable("dbus-daemon", original).ok_or("dbus-daemon is required")?;
        let runtime = root.join(display.name());
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&runtime)
            .map_err(|e| format!("cannot create the compositor runtime directory: {e}"))?;
        let mut realm = Self {
            runtime,
            env: original.clone(),
            xvfb: None,
        };
        realm
            .configure(display)
            .map_err(|e| format!("cannot configure the private runtime: {e}"))?;
        let address = bus_address(&realm.runtime.join("bus"));
        realm.set("DBUS_SESSION_BUS_ADDRESS", &address);
        let mut daemon = realm.spawn(
            bus,
            [
                "--session",
                "--nofork",
                "--nopidfile",
                "--address",
                &address,
            ],
            "bus",
        )?;
        realm.until(&mut daemon, "bus", || {
            socket(&realm.runtime.join("bus")).then_some(())
        })?;
        match display {
            Display::KWin => realm.kwin(program)?,
            Display::Umbriel => realm.umbriel(program)?,
            Display::Xvfb => realm.xvfb(program)?,
        }
        let conn = Builder::address(address.as_str())
            .and_then(|b| b.method_timeout(BUS_TIMEOUT).build())
            .map_err(|e| format!("cannot connect to the private D-Bus daemon: {e}"))?;
        realm.update_bus(&conn)?;
        if matches!(display, Display::KWin) {
            // These grants cannot reach the host: the destination is a new
            // session bus whose PermissionStore uses the temporary data home.
            let conn = conn.inner();
            block_on(or(
                async {
                    permission_store::allow(conn, APP_ID).await?;
                    permission_store::allow_input(conn, APP_ID).await
                },
                async {
                    Timer::after(BUS_TIMEOUT).await;
                    Err(zbus::Error::Failure(
                        "private PermissionStore did not answer".into(),
                    ))
                },
            ))
            .map_err(|e| format!("cannot grant input to the private KDE portal: {e}"))?;
        }
        Ok(realm)
    }

    fn set(&mut self, key: &str, value: impl AsRef<OsStr>) {
        self.env.insert(key.into(), value.as_ref().to_owned());
    }

    fn configure(&mut self, display: Display) -> io::Result<()> {
        for key in [
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "WAYLAND_SOCKET",
            "XAUTHORITY",
            "XAUTHLOCALHOSTNAME",
            "AT_SPI_BUS_ADDRESS",
            "NO_AT_BRIDGE",
            "DBUS_SESSION_BUS_PID",
            "DBUS_STARTER_ADDRESS",
            "DBUS_STARTER_BUS_TYPE",
            "XDG_SESSION_ID",
            "XDG_SEAT",
            "XDG_VTNR",
            "XDG_ACTIVATION_TOKEN",
            "DESKTOP_STARTUP_ID",
            "SESSION_MANAGER",
            "PIPEWIRE_REMOTE",
            "PIPEWIRE_RUNTIME_DIR",
            "PULSE_SERVER",
            "UMBRIEL_SOCKET",
            "LIBEI_SOCKET",
            "QT_QPA_PLATFORM",
            "GDK_BACKEND",
            "A11Y_AUTOPILOT_NATIVE_HOSTS_DIR",
            "A11Y_AUTOPILOT_RELAY_SOCKET",
            "WAYLAND_DEBUG",
        ] {
            self.env.remove(OsStr::new(key));
        }
        self.set("XDG_RUNTIME_DIR", self.runtime.clone());
        self.set("A11Y_AUTOPILOT_LOCK_FILE", self.runtime.join("input.lock"));
        self.set("XDG_SESSION_TYPE", display.session());
        self.set("XDG_CURRENT_DESKTOP", display.desktop());
        self.set("XDG_SESSION_DESKTOP", display.desktop());
        self.set("ATSPI_DBUS_IMPLEMENTATION", "dbus-daemon");
        self.set("GTK_A11Y", "atspi");
        let data = self.runtime.join("data");
        let config = self.runtime.join("config");
        for (key, dir) in [
            ("XDG_DATA_HOME", &data),
            ("XDG_CONFIG_HOME", &config),
            ("XDG_STATE_HOME", &self.runtime.join("state")),
            ("XDG_CACHE_HOME", &self.runtime.join("cache")),
        ] {
            fs::create_dir(dir)?;
            self.set(key, dir);
        }
        // Prevent user portal preferences from choosing a different backend.
        if matches!(display, Display::KWin) {
            fs::create_dir(config.join("xdg-desktop-portal"))?;
            fs::write(
                config.join("xdg-desktop-portal/kde-portals.conf"),
                "[preferred]\ndefault=kde\n",
            )?;
            // A system kwinrc can autostart plasma-keyboard and expose its
            // invisible service windows forever, even on a virtual seat.
            fs::write(
                config.join("kwinrc"),
                "[Wayland]\nInputMethod=\nVirtualKeyboardEnabled=false\n",
            )?;
            crate::setup::private_portal_entry(&data).map_err(io::Error::other)?;
        }
        Ok(())
    }

    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        command.env_clear().envs(&self.env);
        arm_parent_death(&mut command);
        command
    }

    fn spawn<I, S>(&self, program: impl AsRef<OsStr>, args: I, log: &str) -> Result<Child, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let output = File::create(self.runtime.join(format!("{log}.log")))
            .map_err(|e| format!("cannot open the private {log} log: {e}"))?;
        let error = output
            .try_clone()
            .map_err(|e| format!("cannot duplicate the {log} log: {e}"))?;
        self.command(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(output)
            .stderr(error)
            .spawn()
            .map_err(|e| format!("cannot start {log}: {e}"))
    }

    fn until<T>(
        &self,
        child: &mut Child,
        label: &str,
        mut ready: impl FnMut() -> Option<T>,
    ) -> Result<T, String> {
        let deadline = Instant::now() + WAIT;
        loop {
            if stopping() {
                return Err("startup cancelled".into());
            }
            if let Some(status) = child
                .try_wait()
                .map_err(|e| format!("cannot check {label}: {e}"))?
            {
                return Err(self.log_error(label, &format!("exited with {status}")));
            }
            if let Some(value) = ready() {
                return Ok(value);
            }
            if Instant::now() >= deadline {
                return Err(self.log_error(label, "did not become ready"));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn log_error(&self, label: &str, message: &str) -> String {
        let mut log = String::new();
        if let Ok(file) = File::open(self.runtime.join(format!("{label}.log"))) {
            let _ = file.take(4096).read_to_string(&mut log);
        }
        match log.lines().rev().find(|s| !s.trim().is_empty()) {
            Some(line) => format!("{label} {message}: {line}"),
            None => format!("{label} {message}"),
        }
    }

    fn kwin(&mut self, program: PathBuf) -> Result<(), String> {
        let pipewire = executable("pipewire", &self.env)
            .ok_or("pipewire is required for the private KDE input portal")?;
        self.spawn(pipewire, None::<&OsStr>, "pipewire")?;
        let ready = self.runtime.join("xwayland-ready");
        let entry = self.runtime.join("ready");
        OpenOptions::new().create_new(true).write(true).mode(0o700).open(&entry)
            .and_then(|mut file| {
                use std::io::Write;
                file.write_all(b"#!/bin/sh\nprintf '%s\\n%s\\n' \"$DISPLAY\" \"$XAUTHORITY\" > \"$XDG_RUNTIME_DIR/xwayland-ready.tmp\"\nmv -- \"$XDG_RUNTIME_DIR/xwayland-ready.tmp\" \"$XDG_RUNTIME_DIR/xwayland-ready\"\nexec sleep infinity\n")
            })
            .map_err(|e| format!("cannot write the private KWin readiness hook: {e}"))?;
        let mut child = self.spawn(
            program,
            [
                OsStr::new("--virtual"),
                OsStr::new("--width"),
                OsStr::new("1920"),
                OsStr::new("--height"),
                OsStr::new("1200"),
                OsStr::new("--socket"),
                OsStr::new("wayland-private"),
                OsStr::new("--xwayland"),
                OsStr::new("--no-lockscreen"),
                OsStr::new("--no-kactivities"),
                OsStr::new("--exit-with-session"),
                entry.as_os_str(),
            ],
            "kwin",
        )?;
        let xwayland = self.until(&mut child, "kwin", || {
            if !socket(&self.runtime.join("wayland-private")) {
                return None;
            }
            let contents = fs::read_to_string(&ready).ok()?;
            let mut lines = contents.lines();
            let display = lines.next()?;
            let auth = lines.next().unwrap_or_default();
            display
                .starts_with(':')
                .then(|| (display.to_owned(), auth.to_owned()))
        })?;
        self.set("WAYLAND_DISPLAY", "wayland-private");
        self.set("DISPLAY", xwayland.0);
        if !xwayland.1.is_empty() {
            self.set("XAUTHORITY", xwayland.1);
        }
        Ok(())
    }

    fn umbriel(&mut self, program: PathBuf) -> Result<(), String> {
        self.set("WLR_BACKENDS", "headless");
        self.set("WLR_HEADLESS_OUTPUTS", "1");
        self.set("WLR_RENDERER_ALLOW_SOFTWARE", "1");
        let config = self.runtime.join("umbriel.toml");
        fs::write(
            &config,
            "[general]\nshow_cheatsheet = false\n[output.HEADLESS-1]\nmode = \"1920x1200\"\n",
        )
        .map_err(|e| format!("cannot write the private Umbriel configuration: {e}"))?;
        let mut child = self.spawn(program, [OsStr::new("-c"), config.as_os_str()], "umbriel")?;
        let wayland = self.until(&mut child, "umbriel", || {
            fs::read_dir(&self.runtime)
                .ok()?
                .flatten()
                .find_map(|entry| {
                    let name = entry.file_name();
                    let s = name.to_str()?;
                    (s.starts_with("wayland-")
                        && socket(&entry.path())
                        && socket(&self.runtime.join(format!("umbriel-{s}.sock"))))
                    .then_some(name)
                })
        })?;
        self.set("WAYLAND_DISPLAY", wayland);
        Ok(())
    }

    fn xvfb(&mut self, program: PathBuf) -> Result<(), String> {
        let xauth = executable("xauth", &self.env)
            .ok_or("Xvfb requires xauth to isolate its X11 socket")?;
        let wm = executable("openbox", &self.env)
            .ok_or("Xvfb requires Openbox for managed windows and activation")?;
        let auth = self.runtime.join("Xauthority");
        let mut random = [0; 16];
        File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut random))
            .map_err(|e| format!("cannot generate an isolated X11 cookie: {e}"))?;
        let cookie = random
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let add_cookie = |display: &str| {
            self.command(&xauth)
                .arg("-f")
                .arg(&auth)
                .args(["add", display, ".", &cookie])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|e| format!("cannot register the private X11 cookie: {e}"))?
                .success()
                .then_some(())
                .ok_or_else(|| "xauth refused the private cookie".to_string())
        };
        for number in 100..=255 {
            let lock = PathBuf::from(format!("/tmp/.X{number}-lock"));
            let socket = PathBuf::from(format!("/tmp/.X11-unix/X{number}"));
            if display_taken(&lock, &socket) {
                continue;
            }
            let display = format!(":{number}");
            add_cookie(&display)?;
            let mut server = self.start_xvfb(&program, &display, &auth, lock, socket)?;
            let pid = server.child.id();
            let ready = self.until(&mut server.child, "Xvfb", || {
                owned_x11_files(pid, &server.lock, &server.socket)
            });
            match ready {
                Ok(files) => {
                    server.files = Some(files);
                    self.xvfb = Some(server);
                    self.set("DISPLAY", display);
                    self.set("XAUTHORITY", auth);
                    self.spawn(wm, None::<&OsStr>, "openbox")?;
                    return Ok(());
                }
                Err(_)
                    if server.child.try_wait().is_ok_and(|s| s.is_some())
                        && (display_taken(&server.lock, &server.socket)
                            || fs::read_to_string(self.runtime.join("Xvfb.log"))
                                .is_ok_and(|log| log.contains("Server is already active"))) => {}
                Err(e) => return Err(e),
            }
        }
        Err("no free X11 display from :100 to :255".into())
    }

    fn start_xvfb(
        &self,
        program: &Path,
        display: &str,
        auth: &Path,
        lock: PathBuf,
        socket: PathBuf,
    ) -> Result<XvfbServer, String> {
        let log = File::create(self.runtime.join("Xvfb.log"))
            .map_err(|e| format!("cannot open the Xvfb log: {e}"))?;
        let mut command = self.command(program);
        command
            .args([
                display,
                "-screen",
                "0",
                "1920x1200x24",
                "-nolisten",
                "tcp",
                "-noreset",
                "-auth",
            ])
            .arg(auth)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        let child = command
            .spawn()
            .map_err(|e| format!("cannot start Xvfb: {e}"))?;
        Ok(XvfbServer {
            child,
            lock,
            socket,
            files: None,
        })
    }

    fn update_bus(&self, bus: &zbus::blocking::Connection) -> Result<(), String> {
        let values = ["WAYLAND_DISPLAY", "DISPLAY", "XAUTHORITY"]
            .into_iter()
            .filter_map(|k| Some((k, self.env.get(OsStr::new(k))?.to_str()?)))
            .collect::<BTreeMap<_, _>>();
        bus.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "UpdateActivationEnvironment",
            &(values,),
        )
        .map(|_| ())
        .map_err(|e| format!("cannot update the private D-Bus activation environment: {e}"))
    }

    fn serve(&self, generation: u64, original: &Env) -> Result<(), String> {
        let exe =
            std::env::current_exe().map_err(|e| format!("cannot find the MCP executable: {e}"))?;
        let mut command = self.command(exe);
        for key in [
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
        ] {
            if let Some(value) = original.get(OsStr::new(key)) {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        let mut worker = command
            .arg(WORKER)
            .arg(generation.to_string())
            .spawn()
            .map_err(|e| format!("cannot launch the private MCP server: {e}"))?;
        wait_for_stop(&mut worker)
    }
}

fn wait_for_stop(child: &mut Child) -> Result<(), String> {
    while !stopping() {
        if child
            .try_wait()
            .map_err(|e| format!("cannot check private desktop child: {e}"))?
            .is_some()
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn executable(program: &str, env: &Env) -> Option<PathBuf> {
    let path = env.get(OsStr::new("PATH"))?;
    std::env::split_paths(path)
        .map(|p| p.join(program))
        .find(|p| {
            p.is_file()
                && CString::new(p.as_os_str().as_bytes())
                    .is_ok_and(|s| unsafe { libc::access(s.as_ptr(), libc::X_OK) == 0 })
        })
}

fn new_runtime() -> io::Result<PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
    let root = runtime_dir
        .as_deref()
        .map(Path::new)
        .filter(|p| {
            p.is_absolute()
                && p.as_os_str().len() <= 48
                && p.as_os_str()
                    .as_bytes()
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || b"/_.-".contains(b))
        })
        .unwrap_or(Path::new("/var/tmp"));
    let mut name =
        CString::new(root.join("a11y-p.XXXXXX").as_os_str().as_bytes())?.into_bytes_with_nul();
    let ptr = unsafe { libc::mkdtemp(name.as_mut_ptr().cast()) };
    if ptr.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(OsString::from_vec(unsafe { CStr::from_ptr(ptr) }.to_bytes().to_vec()).into())
}

fn socket(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.file_type().is_socket())
}

fn display_taken(lock: &Path, socket: &Path) -> bool {
    // Also skip servers started by another tool without an X11 lock file.
    [lock, socket]
        .iter()
        .any(|path| fs::symlink_metadata(path).is_ok())
        || fs::read_to_string("/proc/net/unix").is_ok_and(|table| {
            let name = socket.as_os_str().as_encoded_bytes();
            table.lines().any(|line| {
                line.split_ascii_whitespace()
                    .last()
                    .and_then(|last| last.as_bytes().strip_prefix(b"@"))
                    == Some(name)
            })
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileId(u64, u64);

impl From<fs::Metadata> for FileId {
    fn from(meta: fs::Metadata) -> Self {
        Self(meta.dev(), meta.ino())
    }
}

fn owned_lock(pid: u32, path: &Path) -> Option<FileId> {
    let lock = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = lock.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut contents = String::new();
    lock.take(32).read_to_string(&mut contents).ok()?;
    (contents.trim().parse::<u32>() == Ok(pid)).then(|| meta.into())
}

fn socket_id(path: &Path) -> Option<FileId> {
    let meta = fs::symlink_metadata(path).ok()?;
    meta.file_type().is_socket().then(|| meta.into())
}

fn owned_x11_files(pid: u32, lock: &Path, socket: &Path) -> Option<(FileId, FileId)> {
    Some((owned_lock(pid, lock)?, socket_id(socket)?))
}

struct XvfbServer {
    child: Child,
    lock: PathBuf,
    socket: PathBuf,
    files: Option<(FileId, FileId)>,
}

impl Drop for XvfbServer {
    fn drop(&mut self) {
        let pid = self.child.id();
        if !self.child.try_wait().is_ok_and(|s| s.is_some()) {
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                if self.child.try_wait().is_ok_and(|s| s.is_some()) {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            let _ = self.child.kill();
            if self.child.wait().is_err() {
                return;
            }
        }
        // On an unclean exit only remove entries still belonging to this child.
        if let Some((lock, socket)) = self.files {
            if owned_lock(pid, &self.lock) == Some(lock) {
                if socket_id(&self.socket) == Some(socket) {
                    let _ = fs::remove_file(&self.socket);
                }
                let _ = fs::remove_file(&self.lock);
            }
        }
    }
}

fn bus_address(path: &Path) -> String {
    use std::fmt::Write;
    let mut address = String::from("unix:path=");
    for b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"_-/.*".contains(b) {
            address.push(char::from(*b));
        } else {
            let _ = write!(address, "%{b:02x}");
        }
    }
    address
}

impl Drop for Realm {
    fn drop(&mut self) {
        drop(self.xvfb.take());
        reap_children(Duration::ZERO);
        remove_runtime(&self.runtime);
    }
}

fn reap_children(grace: Duration) {
    // Killing all direct children causes any detached grandchildren to
    // reparent here, not to init. Reap until no descendant remains.
    let children = format!("/proc/self/task/{}/children", std::process::id());
    let deadline = Instant::now() + grace;
    loop {
        if let Ok(list) = fs::read_to_string(&children) {
            let signal = if Instant::now() < deadline {
                libc::SIGTERM
            } else {
                libc::SIGKILL
            };
            for pid in list
                .split_whitespace()
                .filter_map(|p| p.parse::<libc::pid_t>().ok())
            {
                unsafe { libc::kill(pid, signal) };
            }
        }
        loop {
            let status = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
            if status == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
                return;
            }
            if status <= 0 {
                break;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn remove_runtime(runtime: &Path) {
    // The documents portal can leave a FUSE mount behind.
    let doc = runtime.join("doc");
    if let Ok(path) = CString::new(doc.as_os_str().as_bytes()) {
        unsafe { libc::umount2(path.as_ptr(), libc::MNT_DETACH) };
    }
    if !is_mount(&doc) {
        let _ = fs::remove_dir_all(runtime);
    }
}

fn is_mount(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(parent) = path.parent() else {
        return true;
    };
    match (path.metadata(), parent.metadata()) {
        (Ok(child), Ok(parent)) => child.dev() != parent.dev(),
        (Err(e), _) if e.kind() == io::ErrorKind::NotFound => false,
        _ => true,
    }
}
