//! KWin scripting bridge for Wayland window metadata and guarded activation.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::time::Duration;

use async_io::Timer;
use futures_lite::future::{block_on, or};
use serde::Deserialize;
use zbus::{Connection, Message};

use super::AtspiRef;
use crate::backend::{DisplayInfo, Rect, WindowInfo};

const SERVICE: &str = "org.kde.KWin";
const SCRIPTING: &str = "org.kde.kwin.Scripting";
const PATH: &str = "/Scripting";
const CALLBACK: &str = "io.github.zerodice0.A11yAutopilot.KWin";
const WAIT: Duration = Duration::from_millis(1500);
static SCRIPTS: AtomicU64 = AtomicU64::new(0);

/// The KWin script returns elementary JS values, not Qt's D-Bus wrapper types.
const SNAPSHOT: &str = r#"
    function rect(r) { return [r.x, r.y, r.width, r.height]; }
    function id(w) { return w ? String(w.internalId) : null; }
    const outputs = workspace.screens;
    const active = workspace.activeWindow;
    const pointer = workspace.cursorPos;
    const currentActivity = workspace.currentActivity;
    const snapshot = {
        active: id(active), pointer: [pointer.x, pointer.y],
        displays: outputs.map((o) => ({
            name: o.name, bounds: rect(o.geometry), scale: o.devicePixelRatio
        })),
        windows: workspace.stackingOrder.filter((w) => !w.deleted).map((w) => ({
            id: id(w), pid: w.pid, caption: w.caption,
            app_id: w.desktopFileName, class: w.resourceClass, resource: w.resourceName,
            frame: rect(w.frameGeometry), buffer: rect(w.bufferGeometry),
            client: rect(w.clientGeometry), minimized: w.minimized,
            on_desktop: (w.onAllDesktops || !w.desktops.length ||
                w.desktops.includes(workspace.currentDesktopForScreen(w.output))) &&
                (!w.activities || !w.activities.length || w.activities.includes(currentActivity)),
            stack: w.stackingOrder,
            xwayland: String(w).includes("X11Window("),
            toplevel: !!(w.normalWindow || w.dialog)
        }))
    };
"#;

#[derive(Deserialize)]
pub struct Snapshot {
    pub active: Option<String>,
    pub pointer: Option<(f64, f64)>,
    pub(super) windows: Vec<Window>,
    pub(super) displays: Vec<Output>,
}

#[derive(Deserialize)]
pub(super) struct Output {
    name: String,
    bounds: [f64; 4],
    scale: f64,
}

#[derive(Deserialize)]
pub struct Window {
    pub id: String,
    pub pid: i32,
    pub caption: String,
    pub app_id: String,
    pub class: String,
    pub resource: String,
    pub(super) frame: [f64; 4],
    pub(super) buffer: [f64; 4],
    pub(super) client: [f64; 4],
    pub minimized: bool,
    pub(super) on_desktop: bool,
    pub(super) stack: i32,
    pub(super) xwayland: bool,
    #[serde(default)]
    pub(super) parent: String,
    #[serde(default)]
    pub(super) output: String,
    pub toplevel: bool,
}

fn rect([x, y, width, height]: [f64; 4]) -> Rect {
    Rect::new(x, y, width, height)
}

impl Window {
    pub fn frame(&self) -> Rect {
        rect(self.frame)
    }

    pub fn buffer(&self) -> Rect {
        rect(self.buffer)
    }

    pub fn client(&self) -> Rect {
        rect(self.client)
    }
}

impl Snapshot {
    pub fn active_window(&self) -> Option<&Window> {
        self.windows
            .iter()
            .find(|window| self.active.as_deref() == Some(window.id.as_str()))
    }

    pub fn window(&self, id: &str) -> Option<&Window> {
        self.windows.iter().find(|window| window.id == id)
    }

    pub fn at(&self, x: f64, y: f64) -> impl Iterator<Item = &Window> {
        self.windows.iter().filter(move |window| {
            window.on_desktop && !window.minimized && window.frame().contains(x, y)
        })
    }

    pub fn displays(&self) -> Vec<DisplayInfo> {
        self.displays
            .iter()
            .enumerate()
            .map(|(index, display)| DisplayInfo {
                id: display.name.clone(),
                name: display.name.clone(),
                bounds: rect(display.bounds),
                scale: display.scale,
                primary: index == 0,
            })
            .collect()
    }

    /// Prefer a unique title within the process. Do not guess between windows
    /// of one process, even when one of them happens to be active.
    pub fn pick(&self, target: &WindowInfo<AtspiRef>) -> crate::backend::BackendResult<&Window> {
        use crate::backend::BackendError;
        if let Some(id) = super::super::native::window_id(&target.element) {
            return self
                .window(id)
                .ok_or_else(|| BackendError::stale("the native Wayland window no longer exists"));
        }
        let mut owned = self
            .windows
            .iter()
            .filter(|window| window.toplevel && u32::try_from(window.pid) == Ok(target.app.pid));
        let first = owned.next().ok_or_else(|| {
            BackendError::failed(format!(
                "the compositor has no window for {} (pid {})",
                target.app.name, target.app.pid
            ))
        })?;
        if owned.clone().next().is_none() {
            return Ok(first);
        }
        let mut named = std::iter::once(first)
            .chain(owned)
            .filter(|window| !target.title.is_empty() && window.caption == target.title);
        match (named.next(), named.next()) {
            (Some(window), None) => Ok(window),
            _ => Err(BackendError::failed(format!(
                "the compositor cannot uniquely match {:?} to a window of {} (pid {})",
                target.title, target.app.name, target.app.pid
            ))),
        }
    }
}

struct Reply {
    owner: String,
    tx: SyncSender<String>,
}

#[zbus::interface(name = "io.github.zerodice0.A11yAutopilot.KWin")]
impl Reply {
    fn report(
        &self,
        json: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        if header
            .sender()
            .is_none_or(|sender| sender.as_str() != self.owner)
        {
            return Err(zbus::fdo::Error::AccessDenied(
                "not the KWin scripting service".into(),
            ));
        }
        self.tx
            .try_send(json)
            .map_err(|_| zbus::fdo::Error::Failed("KWin callback already closed".into()))
    }
}

async fn bounded<T>(what: &str, f: impl Future<Output = zbus::Result<T>>) -> Result<T, String> {
    or(
        async { f.await.map_err(|e| format!("KWin {what}: {e}")) },
        async {
            Timer::after(WAIT).await;
            Err(format!("KWin did not answer {what} in time"))
        },
    )
    .await
}

struct ScriptFile(PathBuf);

impl Drop for ScriptFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[derive(Clone)]
pub struct KWin {
    conn: Connection,
    owner: String,
}

impl KWin {
    pub fn connect() -> Result<Self, String> {
        block_on(async {
            let conn = bounded("session bus connection", Connection::session()).await?;
            let message = bounded(
                "service lookup",
                conn.call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus"),
                    "GetNameOwner",
                    &(SERVICE,),
                ),
            )
            .await?;
            let owner = message
                .body()
                .deserialize()
                .map_err(|e| format!("invalid KWin service owner: {e}"))?;
            Ok(Self { conn, owner })
        })
    }

    pub(super) fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn snapshot(&self) -> Result<Snapshot, String> {
        self.run("")
    }

    pub(super) fn input_method_may_grab(&self) -> bool {
        let properties = block_on(bounded(
            "input method state",
            self.conn.call_method(
                Some(self.owner.as_str()),
                "/VirtualKeyboard",
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &("org.kde.kwin.VirtualKeyboard",),
            ),
        ))
        .ok()
        .and_then(|reply| {
            reply
                .body()
                .deserialize::<HashMap<String, zbus::zvariant::OwnedValue>>()
                .ok()
        });
        let flag = |name| properties.as_ref()?.get(name)?.downcast_ref::<bool>().ok();
        // KWin can create a text context without an input method configured.
        let available = flag("available");
        available != Some(false) && flag("active").or(available).unwrap_or(true)
    }

    /// Runs on KWin's main thread after its EIS callback has finished dispatching.
    pub fn input_barrier(&self) -> Result<(), String> {
        block_on(bounded(
            "input synchronization",
            self.conn.call_method(
                Some(self.owner.as_str()),
                PATH,
                Some(SCRIPTING),
                "isScriptLoaded",
                &("a11y_autopilot_input_barrier",),
            ),
        ))?;
        Ok(())
    }

    pub fn pid(&self) -> Result<u32, String> {
        block_on(bounded(
            "process identity",
            self.conn.call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixProcessID",
                &(&self.owner,),
            ),
        ))?
        .body()
        .deserialize()
        .map_err(|e| format!("invalid compositor process identity: {e}"))
    }

    /// Activates only while the previously observed window is still in front.
    pub fn activate(&self, id: &str, if_active: Option<&str>) -> Result<Snapshot, String> {
        let id = serde_json::json!(id);
        let expected = serde_json::json!(if_active);
        let activate = format!(
            r#"
            const old = workspace.activeWindow;
            if ((old ? String(old.internalId) : null) === {expected}) {{
                const target = workspace.windowList().find((w) => String(w.internalId) === {id});
                if (target) {{
                    if (target.minimized) target.minimized = false;
                    workspace.activeWindow = target;
                }}
            }}
        "#
        );
        self.run(&activate)
    }

    pub fn bring_here(&self, target: &Window, expected: Option<&str>) -> Result<Snapshot, String> {
        let id = serde_json::json!(target.id);
        let pid = target.pid;
        let expected = serde_json::json!(expected);
        self.run(&format!(
            r#"
            {{
                const old = workspace.activeWindow;
                if ((old ? String(old.internalId) : null) === {expected}) {{
                    const target = workspace.windowList().find((w) =>
                        String(w.internalId) === {id} && w.pid === {pid});
                    if (target && (!target.activities || !target.activities.length ||
                        target.activities.includes(workspace.currentActivity))) {{
                        const desktop = workspace.currentDesktopForScreen(target.output);
                        if (desktop && !target.onAllDesktops && !target.desktops.includes(desktop)) {{
                            target.desktops = [desktop];
                        }}
                    }}
                }}
            }}
            "#,
        ))
    }

    fn run(&self, action: &str) -> Result<Snapshot, String> {
        block_on(self.run_async(action))
    }

    async fn run_async(&self, action: &str) -> Result<Snapshot, String> {
        let sequence = SCRIPTS.fetch_add(1, Ordering::Relaxed);
        let plugin = format!("a11y_autopilot_{}_{sequence}", std::process::id());
        let bus = self
            .conn
            .unique_name()
            .ok_or("the KWin session bus connection has no name")?;
        let callback = format!("/io/github/zerodice0/A11yAutopilot/{plugin}");
        let mut script = PathBuf::from(
            std::env::var_os("XDG_RUNTIME_DIR")
                .ok_or("XDG_RUNTIME_DIR is missing; cannot create the KWin script")?,
        );
        script.push(format!("{plugin}.js"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&script)
            .map_err(|e| format!("cannot create the KWin script {}: {e}", script.display()))?;
        let script = ScriptFile(script);
        writeln!(
            file,
            r#"{action}
            {SNAPSHOT}
            callDBus("{bus}", "{callback}", "{CALLBACK}", "Report", JSON.stringify(snapshot));
        "#
        )
        .map_err(|e| format!("cannot write the KWin script: {e}"))?;
        drop(file);
        let filename = script
            .0
            .to_str()
            .ok_or("the KWin script path is not UTF-8")?;
        let server = self.conn.object_server();
        let (tx, rx) = mpsc::sync_channel(1);
        bounded(
            "callback registration",
            server.at(
                callback.as_str(),
                Reply {
                    owner: self.owner.clone(),
                    tx,
                },
            ),
        )
        .await?;
        let outcome = self.load_and_run(filename, &plugin).await.and_then(|()| {
            rx.recv_timeout(WAIT).map_err(|_| "KWin did not return window geometry; check that its D-Bus scripting interface is available".into())
        });
        let unload = bounded(
            "script unload",
            self.conn.call_method(
                Some(self.owner.as_str()),
                PATH,
                Some(SCRIPTING),
                "unloadScript",
                &(&plugin,),
            ),
        )
        .await;
        let remove = bounded(
            "callback removal",
            server.remove::<Reply, _>(callback.as_str()),
        )
        .await;
        let snapshot = outcome?;
        unload?;
        remove?;
        serde_json::from_str(&snapshot)
            .map_err(|e| format!("cannot interpret KWin window geometry: {e}"))
    }

    async fn load_and_run(&self, filename: &str, plugin: &str) -> Result<(), String> {
        let owner = Some(self.owner.as_str());
        let message: Message = bounded(
            "script load",
            self.conn.call_method(
                owner,
                PATH,
                Some(SCRIPTING),
                "loadScript",
                &(filename, plugin),
            ),
        )
        .await?;
        let id: i32 = message
            .body()
            .deserialize()
            .map_err(|e| format!("invalid KWin script id: {e}"))?;
        if id < 0 {
            return Err("KWin did not load the window information script".into());
        }
        let path = format!("/Scripting/Script{id}");
        bounded(
            "script start",
            self.conn.call_method(
                owner,
                path.as_str(),
                Some("org.kde.kwin.Script"),
                "run",
                &(),
            ),
        )
        .await?;
        Ok(())
    }
}
