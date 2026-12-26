//! AT-SPI2 client: plain D-Bus calls on the accessibility bus.
//!
//! Only the handful of methods the engine needs are spoken, with the blocking
//! zbus API. The accessibility bus address comes from the session bus
//! (`org.a11y.Bus.GetAddress`), which works the same on Wayland and X11.

mod events;
mod secure;
mod selection;
mod snapshot;
mod tools;

use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::io::ErrorKind as IoErrorKind;
use std::os::unix::fs::FileTypeExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use futures_lite::future::block_on;
use zbus::address::transport::{Transport, UnixSocket};
use zbus::blocking::Connection;
use zbus::connection::Builder;
use zbus::zvariant::{DynamicType, OwnedValue, Value};

use crate::backend::{BackendError, ErrorKind};

pub const REGISTRY_BUS: &str = "org.a11y.atspi.Registry";
pub const ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";

pub const IFACE_ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
pub const IFACE_ACTION: &str = "org.a11y.atspi.Action";
pub const IFACE_COMPONENT: &str = "org.a11y.atspi.Component";
pub const IFACE_EDITABLE_TEXT: &str = "org.a11y.atspi.EditableText";
pub const IFACE_TEXT: &str = "org.a11y.atspi.Text";
pub const IFACE_VALUE: &str = "org.a11y.atspi.Value";
const IFACE_APPLICATION: &str = "org.a11y.atspi.Application";
const CACHE_PATH: &str = "/org/a11y/atspi/cache";
const IFACE_CACHE: &str = "org.a11y.atspi.Cache";
const IFACE_PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// How long one D-Bus call may wait for an answer.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
const ENUM_TIMEOUT: Duration = Duration::from_millis(350);

/// `AtspiStateType` bit numbers (see at-spi2-core `atspi-constants.h`).
pub mod state {
    pub const CHECKED: u32 = 4;
    pub const DEFUNCT: u32 = 6;
    pub const ENABLED: u32 = 8;
    pub const FOCUSED: u32 = 12;
    pub const ICONIFIED: u32 = 15;
    pub const MULTI_LINE: u32 = 17;
    pub const SELECTED: u32 = 23;
    pub const SENSITIVE: u32 = 24;
    pub const SHOWING: u32 = 25;
    pub const STALE: u32 = 27;
    pub const TRANSIENT: u32 = 28;
    pub const VISIBLE: u32 = 30;
    pub const MANAGES_DESCENDANTS: u32 = 31;
    pub const INDETERMINATE: u32 = 32;
    pub const CHECKABLE: u32 = 41;

    pub fn has(words: &[u32], bit: u32) -> bool {
        words
            .get((bit / 32) as usize)
            .is_some_and(|w| w & (1 << (bit % 32)) != 0)
    }
}

/// One accessible object: the D-Bus name of its application and its object path.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AtspiRef {
    pub bus: Arc<str>,
    pub path: Arc<str>,
    pub(super) epoch: u64,
}

impl AtspiRef {
    pub fn new(bus: &str, path: &str) -> Self {
        Self {
            bus: bus.into(),
            path: path.into(),
            epoch: 0,
        }
    }

    fn on_bus(mut self, epoch: u64) -> Self {
        self.epoch = epoch;
        self
    }
}

/// Maps a zbus error to a backend error.
pub fn backend_error(e: &zbus::Error, context: &str) -> BackendError {
    let (kind, why) = match e {
        zbus::Error::MethodError(name, detail, _) => {
            let n = name.as_str();
            let kind = match n {
                "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.UnknownObject"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
                | "org.freedesktop.DBus.Error.Disconnected" => ErrorKind::Stale,
                "org.freedesktop.DBus.Error.UnknownMethod"
                | "org.freedesktop.DBus.Error.UnknownInterface"
                | "org.freedesktop.DBus.Error.UnknownProperty"
                | "org.freedesktop.DBus.Error.NotSupported"
                | "org.freedesktop.DBus.Error.InvalidArgs" => ErrorKind::Unsupported,
                "org.freedesktop.DBus.Error.NoReply"
                | "org.freedesktop.DBus.Error.Timeout"
                | "org.freedesktop.DBus.Error.TimedOut" => ErrorKind::Busy,
                "org.freedesktop.DBus.Error.AccessDenied" => ErrorKind::Permission,
                _ => ErrorKind::Failed,
            };
            (
                kind,
                format!(
                    "{n}{}",
                    detail
                        .as_ref()
                        .map(|d| format!(": {d}"))
                        .unwrap_or_default()
                ),
            )
        }
        zbus::Error::InputOutput(io) if io.kind() == std::io::ErrorKind::NotConnected => (
            ErrorKind::Stale,
            "the accessibility bus restarted; refresh the list of windows".to_string(),
        ),
        zbus::Error::InputOutput(io) if io.kind() == std::io::ErrorKind::TimedOut => (
            ErrorKind::Busy,
            "the app did not answer in time".to_string(),
        ),
        other => (ErrorKind::Failed, other.to_string()),
    };
    BackendError::new(kind, format!("{context}: {why}"))
}

/// A connection to the accessibility bus.
pub struct Bus {
    conn: Connection,
    epoch: u64,
    events: events::Events,
    action_cache: snapshot::ActionCache,
    snapshot_cache: snapshot::SnapshotCache,
    indexed_children_toolkit: Mutex<Option<(Arc<str>, bool)>>,
}

pub(super) fn popup_trigger(role: &str) -> bool {
    matches!(role, "toggle button" | "push button")
}

pub type BusResult<T> = Result<T, zbus::Error>;

type PasswordNode = (BusResult<String>, BusResult<Vec<AtspiRef>>);

fn enumeration_timeout() -> zbus::Error {
    std::io::Error::from(std::io::ErrorKind::TimedOut).into()
}

async fn before<T>(deadline: Instant, future: impl Future<Output = T>) -> Option<T> {
    if Instant::now() >= deadline {
        return None;
    }
    futures_lite::future::or(async { Some(future.await) }, async {
        async_io::Timer::at(deadline).await;
        None
    })
    .await
}

/// What `Accessible` says about an element on its own: enough to verify its
/// identity (name, role) and to derive its states.
struct Core {
    /// `None` when the object has no string `Name` property.
    name: Option<String>,
    role_name: String,
    words: Vec<u32>,
    /// Only fetched when asked for.
    interfaces: Option<zbus::Message>,
}

/// Actions of an element: the localized triples from `GetActions` and the
/// lower-case non-localized names by index (localized when the toolkit has none).
pub struct Actions {
    pub localized: Vec<(String, String, String)>,
    pub names: Vec<String>,
}

#[derive(Default)]
struct ReadyBatch {
    indices: VecDeque<usize>,
    queued: Vec<bool>,
    outer: Option<Waker>,
}

#[derive(Default)]
struct BatchQueue(Arc<Mutex<ReadyBatch>>);

impl Drop for BatchQueue {
    fn drop(&mut self) {
        // The outer waker may own the task polling this queue.
        self.0.lock().unwrap().outer = None;
    }
}

struct BatchWake {
    index: usize,
    batch: Weak<Mutex<ReadyBatch>>,
}

impl Wake for BatchWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let Some(batch) = self.batch.upgrade() else {
            return;
        };
        let outer = {
            let mut ready = batch.lock().unwrap();
            if ready.queued[self.index] {
                return;
            }
            let was_empty = ready.indices.is_empty();
            ready.queued[self.index] = true;
            ready.indices.push_back(self.index);
            if was_empty {
                ready.outer.clone()
            } else {
                None
            }
        };
        if let Some(waker) = outer {
            waker.wake();
        }
    }
}

/// Runs all futures concurrently on the calling thread; results keep their order.
async fn join_all<F: Future>(futs: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    join_batch(futs, None, || unreachable!("completed batch result")).await
}

async fn join_all_before<F: Future>(
    futs: impl IntoIterator<Item = F>,
    deadline: Instant,
    expired: impl FnMut() -> F::Output,
) -> Vec<F::Output> {
    join_batch(futs, Some(async_io::Timer::at(deadline)), expired).await
}

async fn join_batch<F: Future>(
    futs: impl IntoIterator<Item = F>,
    mut timer: Option<async_io::Timer>,
    mut expired: impl FnMut() -> F::Output,
) -> Vec<F::Output> {
    // One timer for the batch; on expiry the already collected slots survive.
    let batch = BatchQueue::default();
    let mut entries: Vec<_> = futs
        .into_iter()
        .enumerate()
        .map(|(index, fut)| {
            let waker = Waker::from(Arc::new(BatchWake {
                index,
                batch: Arc::downgrade(&batch.0),
            }));
            (Some(Box::pin(fut)), waker, None)
        })
        .collect();
    let mut remaining = entries.len();
    {
        let mut ready = batch.0.lock().unwrap();
        ready.indices.extend(0..remaining);
        ready.queued.resize(remaining, true);
    }
    poll_fn(|cx| {
        if timer
            .as_mut()
            .is_some_and(|timer| std::pin::Pin::new(timer).poll(cx).is_ready())
        {
            return Poll::Ready(());
        }
        let mut ready = batch.0.lock().unwrap();
        match ready.outer.as_mut() {
            Some(waker) => waker.clone_from(cx.waker()),
            None => ready.outer = Some(cx.waker().clone()),
        }
        // If a future wakes itself, poll it on the next turn, not in a loop here.
        for _ in 0..ready.indices.len() {
            let index = ready.indices.pop_front().expect("queued batch index");
            ready.queued[index] = false;
            drop(ready);
            let (fut, waker, result) = &mut entries[index];
            if let Some(pending) = fut.as_mut() {
                let mut cx = Context::from_waker(waker);
                if let Poll::Ready(value) = pending.as_mut().poll(&mut cx) {
                    *result = Some(value);
                    *fut = None;
                    remaining -= 1;
                    if remaining == 0 {
                        return Poll::Ready(());
                    }
                }
            }
            ready = batch.0.lock().unwrap();
        }
        if remaining == 0 {
            return Poll::Ready(());
        }
        let more = !ready.indices.is_empty();
        drop(ready);
        if more {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    })
    .await;
    entries
        .into_iter()
        .map(|(_, _, result)| result.unwrap_or_else(&mut expired))
        .collect()
}

#[cfg(test)]
#[test]
fn a_late_reply_does_not_discard_the_other_results() {
    let replies = block_on(join_all_before(
        (0..3).map(|n| async move {
            if n == 1 {
                std::future::pending().await
            } else {
                Some(n)
            }
        }),
        Instant::now() + Duration::from_millis(150),
        || None,
    ));
    assert_eq!(replies, [Some(0), None, Some(2)]);
}

/// Diagnose only a refused connection to a socket that is still on disk.
fn refused_filesystem_socket(error: &zbus::Error) -> bool {
    let zbus::Error::Connection(io, address) = error else {
        return false;
    };
    if io.kind() != IoErrorKind::ConnectionRefused {
        return false;
    }
    match address.transport() {
        Transport::Unix(unix) => match unix.path() {
            UnixSocket::File(path) => path.metadata().is_ok_and(|m| m.file_type().is_socket()),
            _ => false,
        },
        _ => false,
    }
}

async fn connect_address(address: &str) -> Result<zbus::Connection, BackendError> {
    let connect = async {
        Builder::address(address)?
            .method_timeout(CALL_TIMEOUT)
            .build()
            .await
    };
    connect.await.map_err(|e| {
        let advice = if refused_filesystem_socket(&e) {
            ". Another desktop session probably replaced this socket and has since ended. \
             Run `systemctl --user restart at-spi-dbus-bus.service`. \
             Running apps may need to be reopened."
        } else {
            ""
        };
        BackendError::failed(format!(
            "cannot connect to the accessibility bus at {address}: {e}{advice}"
        ))
    })
}

async fn connect_accessibility(session: &zbus::Connection) -> Result<zbus::Connection, BackendError> {
    let reply = session
        .call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.a11y.Bus"),
            "GetAddress",
            &(),
        )
        .await
        .map_err(|e| {
            backend_error(
                &e,
                "asking the session bus for the accessibility bus address",
            )
        })?;
    let body = reply.body();
    let address: &str = body.deserialize().map_err(|e| {
        BackendError::failed(format!("unexpected accessibility bus address reply: {e}"))
    })?;
    connect_address(address).await
}

/// Check the announced bus without enabling desktop accessibility.
pub(crate) async fn check_accessibility_bus(session: &zbus::Connection) -> Result<(), BackendError> {
    before(Instant::now() + CALL_TIMEOUT, connect_accessibility(session))
        .await
        .ok_or_else(|| {
            BackendError::new(ErrorKind::Busy, "timed out checking the accessibility bus")
        })?
        .map(drop)
}

impl Bus {
    /// Connects to the accessibility bus announced on the session bus.
    pub fn connect() -> Result<Bus, BackendError> {
        let connect_session = async {
            Builder::session()?
                .method_timeout(CALL_TIMEOUT)
                .build()
                .await
        };
        let session = block_on(connect_session).map_err(|e| {
            BackendError::failed(format!("cannot connect to the D-Bus session bus: {e}"))
        })?;
        let conn = block_on(connect_accessibility(&session))?.into();
        if let Err(error) = super::wake::enable_desktop() {
            eprintln!("a11y-autopilot: cannot enable desktop accessibility: {error}");
        }
        static NEXT_EPOCH: AtomicU64 = AtomicU64::new(1);
        Ok(Bus {
            conn,
            epoch: NEXT_EPOCH.fetch_add(1, Ordering::Relaxed),
            events: Default::default(),
            action_cache: Default::default(),
            snapshot_cache: Default::default(),
            indexed_children_toolkit: Default::default(),
        })
    }

    pub fn is_closed(&self) -> bool {
        self.conn.is_closed()
    }

    fn check_target(&self, target: &AtspiRef) -> BusResult<()> {
        // Unique names can be reissued by the next D-Bus instance. An old
        // window reference must never resolve to the new name's owner.
        if target.epoch != 0 && target.epoch != self.epoch {
            return Err(std::io::Error::from(std::io::ErrorKind::NotConnected).into());
        }
        Ok(())
    }

    fn call<B>(
        &self,
        target: &AtspiRef,
        iface: &str,
        method: &str,
        body: &B,
    ) -> BusResult<zbus::Message>
    where
        B: serde::Serialize + DynamicType,
    {
        self.check_target(target)?;
        self.conn
            .call_method(Some(&*target.bus), &*target.path, Some(iface), method, body)
    }

    /// The same call as a future, so that independent calls on this one
    /// connection can be in flight together.
    async fn call_async<B>(
        &self,
        target: &AtspiRef,
        iface: &str,
        method: &str,
        body: &B,
    ) -> BusResult<zbus::Message>
    where
        B: serde::Serialize + DynamicType,
    {
        self.check_target(target)?;
        self.conn
            .inner()
            .call_method(Some(&*target.bus), &*target.path, Some(iface), method, body)
            .await
    }

    pub fn get_property(
        &self,
        target: &AtspiRef,
        iface: &str,
        name: &str,
    ) -> BusResult<OwnedValue> {
        block_on(self.get_property_async(target, iface, name))
    }

    pub async fn get_property_async(
        &self,
        target: &AtspiRef,
        iface: &str,
        name: &str,
    ) -> BusResult<OwnedValue> {
        let reply = self
            .call_async(target, IFACE_PROPERTIES, "Get", &(iface, name))
            .await?;
        reply.body().deserialize::<OwnedValue>()
    }

    /// The `Name` property; an object without one yields `None`, a failing
    /// call an error.
    async fn name_async(&self, target: &AtspiRef) -> BusResult<Option<String>> {
        match self
            .get_property_async(target, IFACE_ACCESSIBLE, "Name")
            .await
        {
            Ok(v) => Ok(value_string(&v)),
            Err(zbus::Error::MethodError(name, _, _))
                if name.as_str() == "org.freedesktop.DBus.Error.UnknownProperty" =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    pub(super) fn name(&self, target: &AtspiRef) -> BusResult<Option<String>> {
        block_on(self.name_async(target))
    }

    /// Names of several objects, all asked at once. A failing object has an `Err`.
    pub fn names(&self, targets: &[AtspiRef]) -> Vec<BusResult<Option<String>>> {
        block_on(join_all(targets.iter().map(|t| self.name_async(t))))
    }

    /// For each application root: its `Name` and the process id of its bus
    /// name, all asked at once.
    pub fn app_probes(
        &self,
        roots: &[AtspiRef],
    ) -> Vec<(BusResult<Option<String>>, BusResult<u32>)> {
        let deadline = Instant::now() + ENUM_TIMEOUT;
        block_on(join_all_before(
            roots.iter().map(|root| {
                futures_lite::future::zip(self.name_async(root), self.process_id_async(&root.bus))
            }),
            deadline,
            || (Err(enumeration_timeout()), Err(enumeration_timeout())),
        ))
    }

    /// Resolve owners through the bus daemon without waiting for other apps.
    pub(super) fn app_roots(
        &self,
        wanted: impl Fn(u32) -> bool,
    ) -> BusResult<Vec<(AtspiRef, u32)>> {
        let registry = AtspiRef::new(REGISTRY_BUS, ROOT_PATH);
        let roots = self.children(&registry)?;
        let owners = block_on(join_all_before(
            roots.iter().map(|root| self.process_id_async(&root.bus)),
            Instant::now() + ENUM_TIMEOUT,
            || Err(enumeration_timeout()),
        ));
        let mut matched = Vec::new();
        for (root, owner) in roots.into_iter().zip(owners) {
            match owner {
                Ok(pid) if wanted(pid) => matched.push((root, pid)),
                Ok(_) => {}
                Err(zbus::Error::MethodError(name, _, _))
                    if name.as_str() == "org.freedesktop.DBus.Error.NameHasNoOwner" => {}
                Err(error) => return Err(error),
            }
        }
        Ok(matched)
    }

    async fn core_async(&self, target: &AtspiRef, interfaces: bool) -> BusResult<Core> {
        use futures_lite::future::zip;
        let (name_role, state_ifaces) = zip(
            zip(self.name_async(target), self.role_name_async(target)),
            zip(self.state_words_async(target), async {
                if interfaces {
                    Some(self.interface_reply(target).await)
                } else {
                    None
                }
            }),
        )
        .await;
        let (name, role_name) = name_role;
        let (words, interfaces) = state_ifaces;
        Ok(Core {
            name: name?,
            role_name: role_name?,
            words: words?,
            interfaces: interfaces.transpose()?,
        })
    }

    pub(super) fn password_scan_batch(
        &self,
        elements: &[AtspiRef],
        deadline: Instant,
    ) -> Vec<Option<PasswordNode>> {
        block_on(join_all_before(
            elements.iter().map(|element| async move {
                Some(
                    futures_lite::future::zip(
                        self.role_name_async(element),
                        self.children_async(element),
                    )
                    .await,
                )
            }),
            deadline,
            || None,
        ))
    }

    pub(super) fn state_before(&self, target: &AtspiRef, deadline: Instant) -> BusResult<Vec<u32>> {
        block_on(before(deadline, self.state_words_async(target)))
            .ok_or_else(enumeration_timeout)?
    }

    /// Role name and state words only, requested together.
    pub fn role_and_state(&self, target: &AtspiRef) -> BusResult<(String, Vec<u32>)> {
        block_on(self.role_and_state_async(target))
    }

    async fn role_and_state_async(&self, target: &AtspiRef) -> BusResult<(String, Vec<u32>)> {
        let (role_name, words) =
            futures_lite::future::zip(self.role_name_async(target), self.state_words_async(target))
                .await;
        Ok((role_name?, words?))
    }

    pub fn set_property(
        &self,
        target: &AtspiRef,
        iface: &str,
        name: &str,
        value: Value<'_>,
    ) -> BusResult<()> {
        self.call(target, IFACE_PROPERTIES, "Set", &(iface, name, value))?;
        Ok(())
    }

    /// Children as (bus name, path) references; null references are dropped.
    pub fn children(&self, target: &AtspiRef) -> BusResult<Vec<AtspiRef>> {
        block_on(self.children_async(target))
    }

    async fn children_async(&self, target: &AtspiRef) -> BusResult<Vec<AtspiRef>> {
        let reply = self
            .call_async(target, IFACE_ACCESSIBLE, "GetChildren", &())
            .await?;
        let body = reply.body();
        let list: Vec<(&str, zbus::zvariant::ObjectPath<'_>)> = body.deserialize()?;
        Ok(list
            .into_iter()
            .filter(|(bus, path)| !bus.is_empty() && path.as_str() != "/org/a11y/atspi/null")
            .map(|(bus, path)| AtspiRef::new(bus, path.as_str()).on_bus(self.epoch))
            .collect())
    }

    async fn role_name_async(&self, target: &AtspiRef) -> BusResult<String> {
        let mut role: String = self
            .call_async(target, IFACE_ACCESSIBLE, "GetRoleName", &())
            .await?
            .body()
            .deserialize()?;
        if role != secure::PASSWORD_ROLE && self.secure_role(target, &role).await? {
            role.clear();
            role.push_str(secure::PASSWORD_ROLE);
        }
        Ok(role)
    }

    async fn state_words_async(&self, target: &AtspiRef) -> BusResult<Vec<u32>> {
        self.call_async(target, IFACE_ACCESSIBLE, "GetState", &())
            .await?
            .body()
            .deserialize()
    }

    pub fn interfaces(&self, target: &AtspiRef) -> BusResult<Vec<String>> {
        self.call(target, IFACE_ACCESSIBLE, "GetInterfaces", &())?
            .body()
            .deserialize()
    }

    async fn interface_reply(&self, target: &AtspiRef) -> BusResult<zbus::Message> {
        self.call_async(target, IFACE_ACCESSIBLE, "GetInterfaces", &())
            .await
    }

    async fn action_triples(&self, target: &AtspiRef) -> BusResult<Vec<(String, String, String)>> {
        self.call_async(target, IFACE_ACTION, "GetActions", &())
            .await?
            .body()
            .deserialize()
    }

    /// The actions of an element: one `GetActions`, then every non-localized
    /// name asked at once. A name the toolkit does not give falls back to the
    /// localized one.
    pub async fn actions_async(&self, target: &AtspiRef) -> BusResult<Actions> {
        let localized = self.action_triples(target).await?;
        Ok(self.named_actions(target, localized).await)
    }

    async fn named_actions(
        &self,
        target: &AtspiRef,
        localized: Vec<(String, String, String)>,
    ) -> Actions {
        let plain = |i: i32| async move {
            self.call_async(target, IFACE_ACTION, "GetName", &(i,))
                .await
                .and_then(|m| m.body().deserialize::<String>())
        };
        let name = |i: usize, plain: BusResult<String>| {
            let mut name = plain
                .ok()
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| localized[i].0.clone());
            if name.is_ascii() {
                name.make_ascii_lowercase();
                name
            } else {
                name.to_lowercase()
            }
        };
        // Toolkit controls usually have just one or two actions. Avoid
        // creating a nested wake queue for each control in a large tree.
        let names = match localized.len() {
            0 => Vec::new(),
            1 => vec![name(0, plain(0).await)],
            2 => {
                let (first, second) = futures_lite::future::zip(plain(0), plain(1)).await;
                vec![name(0, first), name(1, second)]
            }
            len => join_all((0..len).map(|i| async move { name(i, plain(i as i32).await) })).await,
        };
        Actions { localized, names }
    }

    pub fn do_action(&self, target: &AtspiRef, index: i32) -> BusResult<bool> {
        self.call(target, IFACE_ACTION, "DoAction", &(index,))?
            .body()
            .deserialize()
    }

    pub async fn text_async(&self, target: &AtspiRef, start: i32, end: i32) -> BusResult<String> {
        self.call_async(target, IFACE_TEXT, "GetText", &(start, end))
            .await?
            .body()
            .deserialize()
    }

    pub fn set_text_contents(&self, target: &AtspiRef, text: &str) -> BusResult<bool> {
        self.call(target, IFACE_EDITABLE_TEXT, "SetTextContents", &(text,))?
            .body()
            .deserialize()
    }

    fn insert_text(
        &self,
        target: &AtspiRef,
        position: i32,
        text: &str,
        len: i32,
    ) -> BusResult<bool> {
        self.call(
            target,
            IFACE_EDITABLE_TEXT,
            "InsertText",
            &(position, text, len),
        )?
        .body()
        .deserialize()
    }

    pub fn grab_focus(&self, target: &AtspiRef) -> BusResult<bool> {
        self.call(target, IFACE_COMPONENT, "GrabFocus", &())?
            .body()
            .deserialize()
    }

    /// Screen coordinates (x, y, width, height).
    pub fn extents(&self, target: &AtspiRef) -> BusResult<(i32, i32, i32, i32)> {
        self.extents_at(target, 0)
    }

    /// Coordinates relative to the containing window.
    pub fn window_extents(&self, target: &AtspiRef) -> BusResult<(i32, i32, i32, i32)> {
        self.extents_at(target, 1)
    }

    fn extents_at(&self, target: &AtspiRef, coord: u32) -> BusResult<(i32, i32, i32, i32)> {
        self.call(target, IFACE_COMPONENT, "GetExtents", &(coord,))?
            .body()
            .deserialize()
    }

    /// The reply to `Cache.GetItems` of the application that owns `root`.
    ///
    /// Toolkits that serve the cache only to registered clients (GTK3) refuse
    /// it with an unknown method, object or interface error until the client
    /// has asked the application for its bus address, the standard
    /// registration. Only then is the request repeated once on this same
    /// connection; the address itself is neither used nor kept. Any other
    /// error, and a failed registration, leave the first error as it was.
    pub(crate) async fn cache_items_async(&self, root: &AtspiRef) -> BusResult<zbus::Message> {
        self.check_target(root)?;
        let items = || {
            self.conn.inner().call_method(
                Some(&*root.bus),
                CACHE_PATH,
                Some(IFACE_CACHE),
                "GetItems",
                &(),
            )
        };
        let err = match items().await {
            Ok(reply) => return Ok(reply),
            Err(e) => e,
        };
        let unregistered = matches!(
            &err,
            zbus::Error::MethodError(name, _, _)
                if matches!(
                    name.as_str(),
                    "org.freedesktop.DBus.Error.UnknownMethod"
                        | "org.freedesktop.DBus.Error.UnknownObject"
                        | "org.freedesktop.DBus.Error.UnknownInterface"
                )
        );
        if !unregistered {
            return Err(err);
        }
        let registered = self
            .conn
            .inner()
            .call_method(
                Some(&*root.bus),
                ROOT_PATH,
                Some(IFACE_APPLICATION),
                "GetApplicationBusAddress",
                &(),
            )
            .await;
        if registered.is_err() {
            return Err(err);
        }
        items().await
    }

    /// Process id of the owner of a bus name.
    async fn process_id_async(&self, bus_name: &str) -> BusResult<u32> {
        self.conn
            .inner()
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixProcessID",
                &(bus_name,),
            )
            .await?
            .body()
            .deserialize()
    }
}

pub fn value_string(v: &OwnedValue) -> Option<String> {
    v.downcast_ref::<&str>().ok().map(str::to_string)
}

pub fn value_i32(v: &OwnedValue) -> Option<i32> {
    v.downcast_ref::<i32>().ok()
}

pub fn value_f64(v: &OwnedValue) -> Option<f64> {
    v.downcast_ref::<f64>().ok()
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::thread;

    use super::super::test_peer::run;
    use super::state::*;
    use super::*;

    const RESTART_BUS: &str = "systemctl --user restart at-spi-dbus-bus.service";

    #[test]
    fn a_refused_accessibility_socket_has_recovery_advice() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("bus");
        drop(UnixListener::bind(&socket).unwrap());

        let error = run(connect_address(&format!("unix:path={}", socket.display()))).unwrap_err();
        assert!(error.message.contains("Connection refused"), "{error:?}");
        assert!(error.message.contains("probably replaced"), "{error:?}");
        assert!(error.message.contains(RESTART_BUS), "{error:?}");
        assert!(error.message.contains("may need to be reopened"), "{error:?}");
    }

    #[test]
    fn a_missing_accessibility_socket_does_not_get_recovery_advice() {
        let dir = tempfile::tempdir().unwrap();
        let address = format!("unix:path={}/bus", dir.path().display());

        let error = run(connect_address(&address)).unwrap_err();
        assert!(error.message.contains("No such file or directory"), "{error:?}");
        assert!(!error.message.contains(RESTART_BUS), "{error:?}");
    }

    #[test]
    fn a_regular_file_refuses_connections_but_is_not_a_stale_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bus");
        std::fs::File::create(&path).unwrap();

        let error = run(connect_address(&format!("unix:path={}", path.display()))).unwrap_err();
        assert!(error.message.contains("Connection refused"), "{error:?}");
        assert!(!error.message.contains(RESTART_BUS), "{error:?}");
    }

    #[test]
    fn a_healthy_accessibility_socket_completes_the_bus_handshake() {
        struct TestBus;

        #[zbus::interface(name = "org.freedesktop.DBus")]
        impl TestBus {
            fn hello(&self) -> &str {
                ":1.42"
            }
        }

        run(async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("bus");
            let listener = async_io::Async::<UnixListener>::bind(&socket).unwrap();
            let address = format!("unix:path={}", socket.display());
            let server = async {
                let (stream, _) = listener.accept().await.unwrap();
                Builder::async_io_unix_stream(stream.into_inner().unwrap())
                    .server(zbus::Guid::generate())
                    .unwrap()
                    .p2p()
                    .serve_at("/org/freedesktop/DBus", TestBus)
                    .unwrap()
                    .build()
                    .await
                    .unwrap()
            };
            let (_server, conn) = futures_lite::future::zip(server, connect_address(&address)).await;
            let conn = conn.unwrap();
            assert_eq!(conn.unique_name().unwrap().as_str(), ":1.42");
        });
    }

    #[test]
    fn batch_polls_only_woken_futures_and_keeps_input_order() {
        const COUNT: usize = 384;
        let (waits, wait_for) = mpsc::channel::<(Arc<AtomicBool>, Waker)>();
        let (finished, finish) = mpsc::channel();
        let wake_thread = thread::spawn(move || {
            let pending: Vec<_> = (0..COUNT)
                .map(|_| wait_for.recv_timeout(Duration::from_secs(5)).unwrap())
                .collect();
            for (index, (ready, waker)) in pending.into_iter().enumerate().rev() {
                ready.store(true, Ordering::Release);
                waker.wake();
                assert_eq!(finish.recv_timeout(Duration::from_secs(5)).unwrap(), index);
            }
        });

        let results = run(join_all((0..COUNT).map(|index| {
            let ready = Arc::new(AtomicBool::new(false));
            let mut first = true;
            let (waits, finished) = (&waits, &finished);
            poll_fn(move |cx| {
                if std::mem::take(&mut first) {
                    waits
                        .send((Arc::clone(&ready), cx.waker().clone()))
                        .unwrap();
                    return Poll::Pending;
                }
                assert!(ready.load(Ordering::Acquire), "polled before its own wake");
                finished.send(index).unwrap();
                Poll::Ready(index)
            })
        })));

        wake_thread.join().unwrap();
        assert!(results.into_iter().eq(0..COUNT));
    }

    #[test]
    fn state_bits_span_two_words() {
        let words = [1 << ENABLED | 1 << FOCUSED, 1 << (INDETERMINATE - 32)];
        assert!(has(&words, ENABLED));
        assert!(has(&words, FOCUSED));
        assert!(!has(&words, CHECKED));
        assert!(has(&words, INDETERMINATE));
        assert!(!has(&words, CHECKABLE));
        assert!(!has(&[], ENABLED));
    }
}
