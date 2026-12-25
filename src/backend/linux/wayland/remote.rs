//! Portal-owned input session and its monitor coordinate spaces.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, LazyLock};
use std::thread;

use super::*;
use crate::backend::linux::wayland::{ei, portal_layout, OutputWatch};
use crate::backend::{DisplayInfo, Rect, TakeoverError};

const REMOTE: &str = "org.freedesktop.portal.RemoteDesktop";
const SCREENCAST: &str = "org.freedesktop.portal.ScreenCast";
const SESSION_IFACE: &str = "org.freedesktop.portal.Session";
const DEVICES: u32 = 3; // keyboard and pointer
const CALL_WAIT: Duration = Duration::from_secs(2);
const PROMPT_WAIT: Duration = Duration::from_secs(30);
const CLEANUP_WAIT: Duration = Duration::from_millis(500);
const REUSE_WINDOW: Duration = Duration::from_secs(3);
const TOKEN_MAX: u64 = 1024;
type Options<'a> = HashMap<&'static str, Value<'a>>;
type Results = HashMap<String, OwnedValue>;

fn unavailable(message: impl Into<String>) -> TakeoverError {
    TakeoverError::unavailable(message)
}

async fn timed<T>(wait: Duration, f: impl Future<Output = T>) -> Option<T> {
    or(async { Some(f.await) }, async {
        Timer::after(wait).await;
        None
    })
    .await
}

async fn checked<T>(
    wait: Duration,
    what: &str,
    f: impl Future<Output = zbus::Result<T>>,
) -> Result<T, TakeoverError> {
    timed(wait, f)
        .await
        .ok_or_else(|| unavailable(format!("the Wayland portal did not answer {what}")))?
        .map_err(|e| unavailable(format!("the Wayland portal failed {what}: {e}")))
}

async fn available(conn: &Connection) -> Result<(), TakeoverError> {
    let prop = conn.call_method(
        Some(PORTAL_BUS),
        PORTAL_PATH,
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &(REMOTE, "AvailableDeviceTypes"),
    );
    let reply = match timed(CALL_WAIT, prop).await {
        Some(Ok(reply)) => reply,
        Some(Err(e)) => {
            return Err(unavailable(format!(
                "xdg-desktop-portal did not expose RemoteDesktop.AvailableDeviceTypes ({e}); \
                 install or select a portal backend that provides RemoteDesktop keyboard and pointer input"
            )))
        }
        None => return Err(unavailable("xdg-desktop-portal did not answer the RemoteDesktop capability query")),
    };
    let devices = reply
        .body()
        .deserialize::<OwnedValue>()
        .ok()
        .and_then(|v| v.downcast_ref::<u32>().ok());
    if devices.is_some_and(|types| types & DEVICES == DEVICES) {
        Ok(())
    } else {
        Err(unavailable(
            "the RemoteDesktop portal does not provide both keyboard and pointer input",
        ))
    }
}

/// Queries capabilities without opening a session or asking permission.
pub fn input_support() -> Result<(), TakeoverError> {
    block_on(async {
        let conn = checked(
            CALL_WAIT,
            "the session bus connection",
            Connection::session(),
        )
        .await?;
        available(&conn).await
    })
}

pub fn eis_support() -> Result<(), String> {
    if !ei::text_available() {
        return Err("Wayland seat activity monitoring on KWin needs libei 1.6".into());
    }
    eis_support_generic()
}

pub fn eis_support_generic() -> Result<(), String> {
    if !ei::available() {
        return Err("Wayland seat activity monitoring with the portal needs libei".into());
    }
    block_on(async {
        let conn = checked(
            CALL_WAIT,
            "the session bus connection",
            Connection::session(),
        )
        .await
        .map_err(|e| e.message)?;
        let reply = checked(
            CALL_WAIT,
            "the RemoteDesktop API version",
            conn.call_method(
                Some(PORTAL_BUS),
                PORTAL_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(REMOTE, "version"),
            ),
        )
        .await
        .map_err(|e| e.message)?;
        let version: OwnedValue = reply.body().deserialize().map_err(|e| e.to_string())?;
        if version
            .downcast_ref::<u32>()
            .is_ok_and(|version| version >= 2)
        {
            Ok(())
        } else {
            Err("the RemoteDesktop portal does not support synchronized EIS input".into())
        }
    })
}

fn token_path() -> Result<PathBuf, String> {
    let absolute = |var| {
        std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    if crate::private::in_worker() {
        return absolute("XDG_RUNTIME_DIR")
            .map(|dir| dir.join("state/a11y-autopilot/remote-desktop-token"))
            .ok_or_else(|| "the private desktop runtime directory is missing".into());
    }
    absolute("XDG_STATE_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".local/state")))
        .map(|state| state.join("a11y-autopilot/remote-desktop-token"))
        .ok_or_else(|| {
            "set XDG_STATE_HOME or HOME to an absolute path for the input restore token".into()
        })
}

fn read_token() -> Result<Option<String>, String> {
    let path = token_path()?;
    let f = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "cannot open the input restore token {}: {e}",
                path.display()
            ))
        }
    };
    let metadata = f
        .metadata()
        .map_err(|e| format!("cannot inspect the input restore token: {e}"))?;
    if !metadata.is_file()
        || metadata.permissions().mode() & 0o777 != 0o600
        || metadata.len() > TOKEN_MAX
    {
        return Err(format!(
            "{} must be a private regular file (mode 0600); remove it to authorize input again",
            path.display()
        ));
    }
    let mut token = String::new();
    f.take(TOKEN_MAX + 1)
        .read_to_string(&mut token)
        .map_err(|e| format!("cannot read the input restore token: {e}"))?;
    if token.is_empty() || token.len() as u64 > TOKEN_MAX || token.chars().any(char::is_control) {
        return Err(format!(
            "{} does not contain a valid input restore token; remove it to authorize input again",
            path.display()
        ));
    }
    Ok(Some(token))
}

fn save_token(token: &str) -> Result<(), String> {
    let path = token_path()?;
    let parent = path
        .parent()
        .ok_or("the input restore token has no parent directory")?;
    fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    let staging = parent.join(request_token());
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staging)
        .map_err(|e| {
            format!(
                "cannot create an input restore token in {}: {e}",
                parent.display()
            )
        })?;
    if let Err(e) = file
        .write_all(token.as_bytes())
        .and_then(|_| fs::rename(&staging, &path))
    {
        let _ = fs::remove_file(staging);
        return Err(format!(
            "cannot save the input restore token {}: {e}",
            path.display()
        ));
    }
    Ok(())
}

/// Removes the local credential for restoring a prior portal grant.
pub fn forget_input_token() -> Result<(), String> {
    let path = token_path()?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "cannot remove the input restore token {}: {e}",
            path.display()
        )),
    }
}

fn request_token() -> String {
    format!(
        "a11y_{}_{}_{}",
        std::process::id(),
        REQUESTS.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    )
}

fn request_path(
    conn: &Connection,
    kind: &str,
    token: &str,
) -> Result<OwnedObjectPath, TakeoverError> {
    let name = conn
        .unique_name()
        .ok_or_else(|| unavailable("the portal session bus has no unique client name"))?;
    let sender = name.as_str().trim_start_matches(':').replace('.', "_");
    OwnedObjectPath::try_from(format!(
        "/org/freedesktop/portal/desktop/{kind}/{sender}/{token}"
    ))
    .map_err(|e| unavailable(format!("cannot construct the portal {kind} path: {e}")))
}

async fn close(conn: &Connection, owner: &str, path: &OwnedObjectPath, iface: &str) -> bool {
    matches!(
        timed(
            CLEANUP_WAIT,
            conn.call_method(Some(owner), path.as_str(), Some(iface), "Close", &())
        )
        .await,
        Some(Ok(_))
    )
}

/// Waits for one request's response and withdraws a request that never completes.
/// The handle is predicted so a method reply that does not arrive can be withdrawn too.
async fn request<'a, B>(
    conn: &Connection,
    owner: &str,
    iface: &str,
    method: &str,
    wait: Duration,
    body: impl FnOnce(&'a str) -> B,
    token: &'a str,
) -> Result<Results, TakeoverError>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    let predicted = request_path(conn, "request", token)?;
    let rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(owner)
        .and_then(|b| b.interface(REQUEST_IFACE))
        .and_then(|b| b.member("Response"))
        .map_err(|e| unavailable(format!("cannot subscribe to input portal responses: {e}")))?
        .build();
    let mut replies = checked(
        CALL_WAIT,
        "the input response subscription",
        MessageStream::for_match_rule(rule, conn, None),
    )
    .await?;
    let mut handle = predicted;
    let outcome = timed(wait, async {
        let msg = conn
            .call_method(Some(owner), PORTAL_PATH, Some(iface), method, &body(token))
            .await?;
        handle = msg.body().deserialize()?;
        while let Some(reply) = replies.next().await {
            let reply = reply?;
            if reply
                .header()
                .path()
                .is_some_and(|p| p.as_str() == handle.as_str())
            {
                return reply.body().deserialize::<(u32, Results)>();
            }
        }
        Err(zbus::Error::Failure(
            "the bus closed while waiting for the permission response".into(),
        ))
    })
    .await;
    match outcome {
        Some(Ok((0, results))) => Ok(results),
        Some(Ok((code, _))) => Err(unavailable(format!(
            "the Wayland portal refused {method} (response {code}); approve keyboard, pointer and screen sharing \
             in the desktop permission dialog, or run `a11y-autopilot install --allow-input` on KDE"
        ))),
        Some(Err(e)) => {
            close(conn, owner, &handle, REQUEST_IFACE).await;
            Err(unavailable(format!("the Wayland portal failed {method}: {e}")))
        }
        None => {
            close(conn, owner, &handle, REQUEST_IFACE).await;
            Err(unavailable(if method == "Start" {
                "the Wayland portal did not answer within 30 s; a permission dialog may have been on screen and the request was closed. \
                 Retry and allow keyboard, pointer and screen sharing (choose to remember permission if desired), \
                 or run `a11y-autopilot install --allow-input` on KDE to avoid the prompt".into()
            } else {
                format!("the Wayland portal did not answer {method} in time; the request was closed")
            }))
        }
    }
}

struct Watch {
    valid: Arc<AtomicBool>,
    layout: Vec<DisplayInfo>,
    _task: zbus::Task<()>,
}

static IDLE: Mutex<Option<(RemoteDesktop, Instant)>> = Mutex::new(None);
static IDLE_CHANGED: Condvar = Condvar::new();
static REAPER: LazyLock<bool> = LazyLock::new(|| {
    thread::Builder::new().name("wayland-remote-idle".into()).spawn(|| {
        let mut slot = IDLE.lock().unwrap();
        loop {
            let Some((remote, until)) = slot.as_ref() else {
                slot = IDLE_CHANGED.wait(slot).unwrap();
                continue;
            };
            let left = until.saturating_duration_since(Instant::now());
            if !left.is_zero() && remote.cacheable() {
                slot = IDLE_CHANGED.wait_timeout(slot, left).unwrap().0;
                continue;
            }
            let expired = slot.take();
            drop(slot);
            drop(expired);
            slot = IDLE.lock().unwrap();
        }
    }).is_ok()
});

pub struct RemoteDesktop {
    conn: Connection,
    owner: String,
    session: Option<OwnedObjectPath>,
    ei: Option<ei::Sender>,
    registered: bool,
    watch: Option<Watch>,
    faulted: bool,
    // Presses accepted by the active transport that still need a release.
    held: Vec<(bool, i32)>,
    /// PipeWire node identifiers are used for coordinates; no video is read.
    pub streams: Vec<(u32, Rect)>,
}

fn rect_from_stream(props: &Results) -> Option<Rect> {
    let (x, y): (i32, i32) = props.get("position")?.try_clone().ok()?.try_into().ok()?;
    let (width, height): (i32, i32) = props.get("size")?.try_clone().ok()?.try_into().ok()?;
    let rect = Rect::new(x.into(), y.into(), width.into(), height.into());
    rect.is_usable().then_some(rect)
}

impl RemoteDesktop {
    /// Starts the portal session. The input session contract has no cancellation
    /// hook at this stage, so the permission dialog may block for up to 30 s.
    pub fn start() -> Result<Self, TakeoverError> {
        let cached = IDLE.lock().unwrap().take();
        if let Some((remote, until)) = cached {
            if Instant::now() < until
                && remote.cacheable()
                && remote.watch.as_ref().is_some_and(|watch| {
                    portal_layout().is_ok_and(|current| current == watch.layout)
                })
                && Instant::now() < until
                && remote.cacheable()
            {
                return Ok(remote);
            }
        }
        block_on(async {
            let cached = session_slot().take();
            let reused = match cached {
                Some(session) => {
                    let owner = timed(CALL_WAIT, portal_owner(&session.conn)).await.flatten();
                    (owner.as_deref() == Some(session.portal.as_str())).then_some(session)
                }
                None => None,
            };
            let (conn, owner, registered) = match reused {
                Some(session) => (session.conn, session.portal, true),
                None => {
                    let conn = checked(
                        CALL_WAIT,
                        "the session bus connection",
                        Connection::session(),
                    ).await?;
                    let (registration, owner) =
                        checked(CALL_WAIT, "application id registration", register(&conn)).await?;
                    if let Registration::Refused(reason) = registration {
                        return Err(unavailable(format!("the Wayland portal refused the application id ({reason}); run `a11y-autopilot install` and retry")));
                    }
                    let owner = match owner {
                        Some(owner) => owner,
                        None => timed(CALL_WAIT, portal_owner(&conn))
                            .await
                            .flatten()
                            .ok_or_else(|| unavailable("the Wayland portal is not running"))?,
                    };
                    (conn, owner, registration == Registration::Registered)
                }
            };
            available(&conn).await?;
            let session_token = request_token();
            let session = request_path(&conn, "session", &session_token)?;
            let mut remote = Self {
                conn,
                owner,
                session: Some(session),
                ei: None,
                registered: false,
                watch: None,
                faulted: false,
                held: Vec::new(),
                streams: Vec::new(),
            };
            match remote.configure(&session_token).await {
                Ok(()) => {
                    remote.registered = registered;
                    Ok(remote)
                }
                Err(e) => {
                    remote.close_async().await;
                    Err(e)
                }
            }
        })
    }

    async fn configure(&mut self, session_token: &str) -> Result<(), TakeoverError> {
        let mut result = request(
            &self.conn,
            &self.owner,
            REMOTE,
            "CreateSession",
            CALL_WAIT,
            |token| {
                (Options::from([
                    ("handle_token", Value::from(token)),
                    ("session_handle_token", Value::from(session_token)),
                ]),)
            },
            &request_token(),
        )
        .await?;
        let handle = result
            .remove("session_handle")
            .and_then(|v| {
                if let Ok(path) = v.downcast_ref::<&str>() {
                    OwnedObjectPath::try_from(path.to_owned()).ok()
                } else {
                    v.try_into().ok()
                }
            })
            .ok_or_else(|| unavailable("the Wayland portal returned no input session handle"))?;
        self.session = Some(handle);
        // Observe revocation and output changes before Start can open the share.
        // An unsupported watcher leaves this as an ordinary one-shot session.
        self.watch = self.start_watch().await.ok();
        let session = self.session.as_ref().expect("input session was created");
        let restore_token = read_token().map_err(unavailable)?;
        request(
            &self.conn,
            &self.owner,
            REMOTE,
            "SelectDevices",
            CALL_WAIT,
            |token| {
                let mut opts = Options::from([
                    ("handle_token", Value::from(token)),
                    ("types", Value::from(DEVICES)),
                    ("persist_mode", Value::from(2u32)),
                ]);
                if let Some(restore_token) = restore_token.as_deref() {
                    opts.insert("restore_token", Value::from(restore_token));
                }
                (session, opts)
            },
            &request_token(),
        )
        .await?;
        request(
            &self.conn,
            &self.owner,
            SCREENCAST,
            "SelectSources",
            CALL_WAIT,
            |token| {
                (
                    session,
                    Options::from([
                        ("handle_token", Value::from(token)),
                        ("types", Value::from(1u32)),
                        ("multiple", Value::from(true)),
                    ]),
                )
            },
            &request_token(),
        )
        .await?;
        let mut response = request(
            &self.conn,
            &self.owner,
            REMOTE,
            "Start",
            PROMPT_WAIT,
            |token| {
                (
                    session,
                    "",
                    Options::from([("handle_token", Value::from(token))]),
                )
            },
            &request_token(),
        )
        .await?;
        if let Some(token) = response
            .get("restore_token")
            .and_then(|v| v.downcast_ref::<&str>().ok())
        {
            save_token(token).map_err(unavailable)?;
        } else if restore_token.is_some() {
            forget_input_token().map_err(unavailable)?;
        }
        let devices = response
            .get("devices")
            .and_then(|v| v.downcast_ref::<u32>().ok());
        if !devices.is_some_and(|mask| mask & DEVICES == DEVICES) {
            return Err(unavailable("the portal did not grant both keyboard and pointer input; enable both devices in the desktop permission dialog"));
        }
        let streams: Vec<(u32, Results)> = response.remove("streams").and_then(|v| v.try_into().ok())
            .ok_or_else(|| unavailable("the portal did not grant monitor streams for absolute pointer input; allow screen sharing too"))?;
        self.streams = streams
            .into_iter()
            .filter_map(|(id, props)| Some((id, rect_from_stream(&props)?)))
            .collect();
        if self.streams.is_empty() {
            return Err(unavailable("the screen-cast portal returned no monitor positions and sizes for absolute pointer input"));
        }
        Ok(())
    }

    async fn start_watch(&self) -> Result<Watch, TakeoverError> {
        let rule = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(self.owner.as_str())
            .and_then(|builder| builder.path(self.path().expect("session was created").as_str()))
            .and_then(|builder| builder.interface(SESSION_IFACE))
            .and_then(|builder| builder.member("Closed"))
            .map_err(|error| unavailable(error.to_string()))?
            .build();
        let mut signals = checked(
            CALL_WAIT, "the portal session monitor", MessageStream::for_match_rule(rule, &self.conn, None),
        ).await?;
        let (layout, outputs) = OutputWatch::open().map_err(unavailable)?;
        let valid = Arc::new(AtomicBool::new(true));
        let task_valid = Arc::clone(&valid);
        let watched_layout = layout.clone();
        let owner_rule = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(DBUS_BUS)
            .and_then(|builder| builder.interface(DBUS_BUS))
            .and_then(|builder| builder.member("NameOwnerChanged"))
            .map_err(|error| unavailable(error.to_string()))?
            .build();
        let mut owner_changes = checked(
            CALL_WAIT, "the portal owner monitor", MessageStream::for_match_rule(owner_rule, &self.conn, None),
        ).await?;
        let owner = self.owner.clone();
        let task = self.conn.executor().spawn(async move {
            let portal_lost = async {
                while let Some(Ok(message)) = owner_changes.next().await {
                    let body = message.body();
                    if body.deserialize::<(&str, &str, &str)>().is_ok_and(|(name, previous, current)| {
                        // The frontend can keep exporting its session after its
                        // implementation exits, without sending Session.Closed.
                        !previous.is_empty() && previous != current
                            && (name == owner || name.starts_with("org.freedesktop.impl.portal.desktop."))
                    }) {
                        break;
                    }
                }
            };
            or(or(async { let _ = signals.next().await; }, portal_lost), outputs.changed(&watched_layout)).await;
            // Serialize notification with the reaper's check to avoid a lost wakeup.
            let _slot = IDLE.lock().unwrap();
            task_valid.store(false, Ordering::Release);
            IDLE_CHANGED.notify_one();
        }, "wayland-remote-watch");
        Ok(Watch { valid, layout, _task: task })
    }

    fn cacheable(&self) -> bool {
        self.session.is_some() && !self.faulted && self.held.is_empty()
            && self.watch.as_ref().is_some_and(|watch| watch.valid.load(Ordering::Acquire))
    }

    pub fn finish(mut self) -> bool {
        if self.cacheable() && *REAPER {
            let old = IDLE.lock().unwrap().replace((self, Instant::now() + REUSE_WINDOW));
            IDLE_CHANGED.notify_one();
            drop(old);
            true
        } else {
            self.close()
        }
    }

    pub fn check_live(&self) -> Result<(), TakeoverError> {
        if self.watch.as_ref().is_some_and(|watch| !watch.valid.load(Ordering::Acquire)) {
            return Err(TakeoverError::failed("the Wayland portal closed or the display layout changed; start a new request"));
        }
        Ok(())
    }

    /// Enable acknowledged input for the idle guard when the portal supports EIS.
    pub fn connect_eis(&mut self) -> Result<bool, TakeoverError> {
        if self.ei.is_none() && !ei::text_available() {
            return Ok(false);
        }
        self.connect_eis_generic()
    }

    pub fn connect_eis_generic(&mut self) -> Result<bool, TakeoverError> {
        self.check_live()?;
        if self.ei.is_none() && ei::available() {
            let reply = block_on(timed(
                CALL_WAIT,
                self.conn.call_method(
                    Some(self.owner.as_str()),
                    PORTAL_PATH,
                    Some(REMOTE),
                    "ConnectToEIS",
                    &(self.path()?, Options::new()),
                ),
            ));
            match reply {
                Some(Ok(reply)) => {
                    let sender = reply
                        .body()
                        .deserialize::<zbus::zvariant::OwnedFd>()
                        .map_err(|e| format!("the portal returned no EIS socket: {e}"))
                        .and_then(|fd| ei::Sender::new(OwnedFd::from(fd)));
                    match sender {
                        Ok(sender) => self.ei = Some(sender),
                        Err(error) => {
                            self.close();
                            return Err(TakeoverError::failed(error));
                        }
                    }
                }
                Some(Err(_)) => return Ok(false),
                None => {
                    self.close();
                    return Err(TakeoverError::failed(
                        "the Wayland portal did not answer ConnectToEIS",
                    ));
                }
            }
        }
        Ok(self.ei.is_some())
    }

    pub fn has_committed_text(&mut self) -> Result<bool, TakeoverError> {
        self.connect_eis()?;
        match &mut self.ei {
            Some(ei) => ei.has_text().map_err(TakeoverError::failed),
            None => Ok(false),
        }
    }

    pub fn keyboard_modifiers(&mut self) -> Result<Option<[u32; 4]>, TakeoverError> {
        match &mut self.ei {
            Some(ei) => ei.keyboard_modifiers().map_err(TakeoverError::failed),
            None => Ok(None),
        }
    }

    pub fn commit_text(&mut self, text: &str) -> Result<(), TakeoverError> {
        self.check_live()?;
        let result = self.ei
            .as_mut()
            .ok_or_else(|| TakeoverError::failed("the Wayland EIS text device is unavailable"))?
            .text(text)
            .map_err(TakeoverError::failed);
        self.faulted |= result.is_err();
        result
    }

    async fn close_async(&mut self) -> bool {
        self.watch.take();
        self.ei.take();
        let Some(session) = self.session.take() else { return true };
        let closed = close(&self.conn, &self.owner, &session, SESSION_IFACE).await;
        if !closed {
            // Drop the portal's owning connection if explicit closure failed.
            let _ = timed(CLEANUP_WAIT, self.conn.clone().close()).await;
        }
        // Only the application registration survives. Input devices and screen
        // sharing end at the same boundary, even when the next call is waiting.
        if closed && self.registered {
            *session_slot() = Some(Session { conn: self.conn.clone(), portal: self.owner.clone() });
        }
        closed
    }

    pub fn close(&mut self) -> bool {
        block_on(self.close_async())
    }

    pub(in crate::backend::linux) fn has_gnome_sharing_indicator(&self) -> bool {
        let Some(session) = self.session.as_ref().filter(|_| !self.streams.is_empty()) else {
            return false;
        };
        block_on(timed(CALL_WAIT, async {
            use zbus::fdo::DBusProxy;
            use zbus::names::BusName;

            let dbus = DBusProxy::new(&self.conn).await.ok()?;
            dbus.get_name_owner(BusName::from_static_str("org.gnome.Shell").ok()?).await.ok()?;
            // Resolve the running portal implementation without activating it.
            // Its copy of this particular session proves which backend is in use.
            let owner = dbus.get_name_owner(
                BusName::from_static_str("org.freedesktop.impl.portal.desktop.gnome").ok()?,
            ).await.ok()?;
            self.conn.call_method(
                Some(owner.as_str()),
                session,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.freedesktop.impl.portal.Session", "version"),
            ).await.ok()
        })).flatten().is_some()
    }

    /// Open the authorized PipeWire graph; the socket cannot see unshared nodes.
    pub fn screencast_socket(&self) -> Result<OwnedFd, TakeoverError> {
        self.check_live()?;
        block_on(async {
            let reply = checked(
                CALL_WAIT,
                "OpenPipeWireRemote",
                self.conn.call_method(
                    Some(self.owner.as_str()),
                    PORTAL_PATH,
                    Some(SCREENCAST),
                    "OpenPipeWireRemote",
                    &(self.path()?, Options::new()),
                ),
            )
            .await?;
            reply
                .body()
                .deserialize::<zbus::zvariant::OwnedFd>()
                .map(OwnedFd::from)
                .map_err(|e| unavailable(format!("the portal returned no PipeWire socket: {e}")))
        })
    }

    fn notify<B: serde::Serialize + zbus::zvariant::DynamicType>(
        &self,
        method: &str,
        body: B,
    ) -> Result<(), TakeoverError> {
        block_on(timed(
            CALL_WAIT,
            self.conn.call_method(
                Some(self.owner.as_str()),
                PORTAL_PATH,
                Some(REMOTE),
                method,
                &body,
            ),
        ))
        .ok_or_else(|| {
            TakeoverError::failed(format!("the Wayland portal did not answer {method}"))
        })?
        .map_err(|e| TakeoverError::failed(format!("the Wayland portal rejected {method}: {e}")))?;
        Ok(())
    }

    fn path(&self) -> Result<&OwnedObjectPath, TakeoverError> {
        self.session
            .as_ref()
            .ok_or_else(|| TakeoverError::failed("the Wayland input session has ended"))
    }

    pub fn motion(&mut self, x: f64, y: f64) -> Result<(), TakeoverError> {
        self.check_live()?;
        if let Some(ei) = &mut self.ei {
            let result = ei.motion(x, y).map_err(TakeoverError::failed);
            self.faulted |= result.is_err();
            return result;
        }
        let (node, bounds) = self
            .streams
            .iter()
            .find(|(_, bounds)| bounds.contains(x, y))
            .ok_or_else(|| {
                TakeoverError::new(
                    crate::backend::TakeoverErrorKind::Offscreen,
                    "the point is not on a monitor shared with the Wayland input portal",
                )
            })?;
        let result = self.notify(
            "NotifyPointerMotionAbsolute",
            (self.path()?, Options::new(), *node, x - bounds.x, y - bounds.y),
        );
        self.faulted |= result.is_err();
        result
    }

    pub fn button(&mut self, code: i32, down: bool) -> Result<(), TakeoverError> {
        self.transition(false, code, down)
    }

    pub fn keycode(&mut self, code: i32, down: bool) -> Result<(), TakeoverError> {
        self.transition(true, code, down)
    }

    fn transition(&mut self, key: bool, code: i32, down: bool) -> Result<(), TakeoverError> {
        if down {
            self.check_live()?;
        }
        // Releases must still be attempted after a layout change.
        let result = match &mut self.ei {
            Some(ei) if key => ei.key(code, down).map_err(TakeoverError::failed),
            Some(ei) => ei.button(code, down).map_err(TakeoverError::failed),
            None => self.notify(
                if key { "NotifyKeyboardKeycode" } else { "NotifyPointerButton" },
                (self.path()?, Options::new(), code, u32::from(down)),
            ),
        };
        if result.is_err() {
            self.faulted = true;
        } else if down {
            if !self.held.contains(&(key, code)) {
                self.held.push((key, code));
            }
        } else if let Some(index) = self.held.iter().position(|&event| event == (key, code)) {
            self.held.swap_remove(index);
        }
        result
    }

    pub fn scroll(&mut self, axis: u32, steps: i32) -> Result<(), TakeoverError> {
        self.check_live()?;
        let result = match &mut self.ei {
            Some(ei) => ei.scroll(axis, steps).map_err(TakeoverError::failed),
            None => self.notify("NotifyPointerAxisDiscrete", (self.path()?, Options::new(), axis, steps)),
        };
        self.faulted |= result.is_err();
        result
    }
}

impl Drop for RemoteDesktop {
    fn drop(&mut self) {
        self.close();
    }
}
