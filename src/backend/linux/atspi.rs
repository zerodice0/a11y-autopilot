//! AT-SPI2 client: plain D-Bus calls on the accessibility bus.
//!
//! Only the handful of methods the engine needs are spoken, with the blocking
//! zbus API. The accessibility bus address comes from the session bus
//! (`org.a11y.Bus.GetAddress`), which works the same on Wayland and X11.

mod events;
mod snapshot;
mod tools;

use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use futures_lite::future::block_on;
use zbus::blocking::connection::Builder;
use zbus::blocking::Connection;
use zbus::zvariant::{DynamicType, OwnedObjectPath, OwnedValue, Value};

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
}

pub type BusResult<T> = Result<T, zbus::Error>;

/// What `Accessible` says about an element on its own: enough to verify its
/// identity (name, role) and to derive its states.
pub struct Core {
    /// `None` when the object has no string `Name` property.
    pub name: Option<String>,
    pub role_name: String,
    pub words: Vec<u32>,
    /// Only fetched when asked for.
    pub interfaces: Option<Vec<String>>,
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
        .map(|(_, _, result)| result.expect("completed batch result"))
        .collect()
}

impl Bus {
    /// Connects to the accessibility bus announced on the session bus.
    pub fn connect() -> Result<Bus, BackendError> {
        let session = Builder::session()
            .and_then(|b| b.method_timeout(CALL_TIMEOUT).build())
            .map_err(|e| {
                BackendError::failed(format!("cannot connect to the D-Bus session bus: {e}"))
            })?;
        let reply = session
            .call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.a11y.Bus"),
                "GetAddress",
                &(),
            )
            .map_err(|e| {
                backend_error(
                    &e,
                    "asking the session bus for the accessibility bus address",
                )
            })?;
        let address: String = reply.body().deserialize().map_err(|e| {
            BackendError::failed(format!("unexpected accessibility bus address reply: {e}"))
        })?;
        let conn = Builder::address(address.as_str())
            .and_then(|b| b.method_timeout(CALL_TIMEOUT).build())
            .map_err(|e| {
                BackendError::failed(format!(
                    "cannot connect to the accessibility bus at {address}: {e}"
                ))
            })?;
        if let Err(error) = super::wake::enable_desktop() {
            eprintln!("a11y-autopilot: cannot enable desktop accessibility: {error}");
        }
        static NEXT_EPOCH: AtomicU64 = AtomicU64::new(1);
        Ok(Bus {
            conn,
            epoch: NEXT_EPOCH.fetch_add(1, Ordering::Relaxed),
            events: Default::default(),
            action_cache: Default::default(),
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
        block_on(join_all(roots.iter().map(|root| async move {
            futures_lite::future::zip(self.name_async(root), self.process_id_async(&root.bus)).await
        })))
    }

    async fn core_async(&self, target: &AtspiRef, interfaces: bool) -> BusResult<Core> {
        use futures_lite::future::zip;
        let (name_role, state_ifaces) = zip(
            zip(self.name_async(target), self.role_name_async(target)),
            zip(self.state_words_async(target), async {
                if interfaces {
                    Some(self.interfaces_async(target).await)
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

    /// Role name and state words only, requested together.
    pub fn role_and_state(&self, target: &AtspiRef) -> BusResult<(String, Vec<u32>)> {
        let (role_name, words) = block_on(futures_lite::future::zip(
            self.role_name_async(target),
            self.state_words_async(target),
        ));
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
        let list: Vec<(String, OwnedObjectPath)> = reply.body().deserialize()?;
        Ok(list
            .into_iter()
            .filter(|(bus, path)| !bus.is_empty() && path.as_str() != "/org/a11y/atspi/null")
            .map(|(bus, path)| AtspiRef::new(&bus, path.as_str()).on_bus(self.epoch))
            .collect())
    }

    async fn role_name_async(&self, target: &AtspiRef) -> BusResult<String> {
        self.call_async(target, IFACE_ACCESSIBLE, "GetRoleName", &())
            .await?
            .body()
            .deserialize()
    }

    async fn state_words_async(&self, target: &AtspiRef) -> BusResult<Vec<u32>> {
        self.call_async(target, IFACE_ACCESSIBLE, "GetState", &())
            .await?
            .body()
            .deserialize()
    }

    pub fn interfaces(&self, target: &AtspiRef) -> BusResult<Vec<String>> {
        block_on(self.interfaces_async(target))
    }

    async fn interfaces_async(&self, target: &AtspiRef) -> BusResult<Vec<String>> {
        self.call_async(target, IFACE_ACCESSIBLE, "GetInterfaces", &())
            .await?
            .body()
            .deserialize()
    }

    /// The actions of an element: one `GetActions`, then every non-localized
    /// name asked at once. A name the toolkit does not give falls back to the
    /// localized one.
    pub async fn actions_async(&self, target: &AtspiRef) -> BusResult<Actions> {
        let localized: Vec<(String, String, String)> = self
            .call_async(target, IFACE_ACTION, "GetActions", &())
            .await?
            .body()
            .deserialize()?;
        let plain = join_all((0..localized.len()).map(|i| async move {
            self.call_async(target, IFACE_ACTION, "GetName", &(i as i32,))
                .await
                .and_then(|m| m.body().deserialize::<String>())
        }))
        .await;
        let names = plain
            .into_iter()
            .zip(&localized)
            .map(|(plain, (localized, _, _))| {
                plain
                    .ok()
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| localized.clone())
                    .to_lowercase()
            })
            .collect();
        Ok(Actions { localized, names })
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
    pub(crate) fn cache_items(&self, root: &AtspiRef) -> BusResult<zbus::Message> {
        self.check_target(root)?;
        let items = || {
            self.conn.call_method(
                Some(&*root.bus),
                CACHE_PATH,
                Some(IFACE_CACHE),
                "GetItems",
                &(),
            )
        };
        let err = match items() {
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
        let registered = self.conn.call_method(
            Some(&*root.bus),
            ROOT_PATH,
            Some(IFACE_APPLICATION),
            "GetApplicationBusAddress",
            &(),
        );
        if registered.is_err() {
            return Err(err);
        }
        items()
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
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::thread;

    use super::super::test_peer::run;
    use super::state::*;
    use super::*;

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
