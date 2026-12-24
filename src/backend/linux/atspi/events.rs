//! Bounded AT-SPI change tracking on the connection used for live reads.

use std::collections::{HashSet, VecDeque};
use std::future::poll_fn;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, TryLockError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use futures_lite::future::{block_on, zip};
use futures_lite::stream::Stream;
use zbus::message::Type;
use zbus::names::UniqueName;
use zbus::{Connection, MatchRule, Message, MessageStream, Task};

use super::{AtspiRef, Bus, IFACE_APPLICATION, ROOT_PATH};
use crate::backend::{Change, Position};

const OBJECT_EVENTS: &str = "org.a11y.atspi.Event.Object";
const MAX_APPS: usize = 16;
const MAX_CHANGES: usize = 4096;
const DRAIN_BATCH: usize = 64;

#[derive(Default)]
pub(super) struct Events {
    apps: Mutex<Apps>,
    // Only first-time followers take this lock. `changes` never waits for D-Bus.
    subscribing: Mutex<()>,
    counter: Arc<AtomicU64>,
}

#[derive(Default)]
struct Apps {
    followed: VecDeque<Followed>,
    refused: HashSet<Arc<str>>,
}

impl Apps {
    fn get(&mut self, bus: &str) -> Option<&Followed> {
        let index = self.followed.iter().position(|app| &*app.bus == bus)?;
        if index + 1 < self.followed.len() {
            let app = self.followed.remove(index)?;
            self.followed.push_back(app);
        }
        self.followed.back()
    }

    fn make_room(&mut self) {
        if self.followed.len() == MAX_APPS {
            // The stream's drop unregisters the match rule.
            self.followed.pop_front();
        }
    }
}

impl Events {
    /// The outer option distinguishes an unknown app from a known refusal.
    fn existing_position(&self, bus: &str) -> Option<Option<Position>> {
        let mut apps = self.apps.lock().unwrap();
        if apps.refused.contains(bus) {
            Some(None)
        } else {
            apps.get(bus).map(Followed::position)
        }
    }
}

impl Bus {
    pub fn follow(&self, window: &AtspiRef) -> Option<Position> {
        self.check_target(window).ok()?;
        if let Some(position) = self.events.existing_position(&window.bus) {
            return position;
        }
        let _subscribing = self.events.subscribing.lock().unwrap();
        if let Some(position) = self.events.existing_position(&window.bus) {
            return position;
        }
        let stream = self.subscribe_to_events(&window.bus);
        let mut apps = self.events.apps.lock().unwrap();
        let Some(stream) = stream else {
            apps.refused.insert(Arc::clone(&window.bus));
            return None;
        };
        let app = Followed::spawn(
            self.conn.inner(),
            stream,
            Arc::clone(&window.bus),
            Arc::clone(&self.events.counter),
            window.epoch,
        );
        let position = app.position();
        apps.followed.push_back(app);
        position
    }

    pub fn changes(
        &self,
        window: &AtspiRef,
        since: Position,
    ) -> Option<(Vec<Change<AtspiRef>>, Position)> {
        self.check_target(window).ok()?;
        self.events
            .apps
            .lock()
            .unwrap()
            .get(&window.bus)?
            .changes(since)
    }

    pub fn event_cursor(&self, window: &AtspiRef) -> Option<u64> {
        self.check_target(window).ok()?;
        let drain = self
            .events
            .apps
            .lock()
            .unwrap()
            .get(&window.bus)?
            .drain
            .clone();
        let data = drain.lock().unwrap();
        data.stream.as_ref()?;
        Some(data.sequence)
    }

    pub fn wait_for_event(&self, window: &AtspiRef, cursor: u64, limit: Duration) -> bool {
        if self.check_target(window).is_err() {
            return false;
        }
        let Some((drain, ready)) = self
            .events
            .apps
            .lock()
            .unwrap()
            .get(&window.bus)
            .map(|app| (app.drain.clone(), app.ready.clone()))
        else {
            return false;
        };
        let data = drain.lock().unwrap();
        if data.stream.is_none() {
            return false;
        }
        drop(
            ready
                .wait_timeout_while(data, limit, |data| {
                    data.stream.is_some() && data.sequence == cursor
                })
                .unwrap(),
        );
        true
    }

    fn subscribe_to_events(&self, bus: &str) -> Option<MessageStream> {
        let sender = UniqueName::try_from(bus).ok()?;
        let root = AtspiRef::new(bus, ROOT_PATH);
        let (toolkit, version) = block_on(zip(
            self.get_property_async(&root, IFACE_APPLICATION, "ToolkitName"),
            self.get_property_async(&root, IFACE_APPLICATION, "Version"),
        ));
        if !reliable_toolkit(
            toolkit.ok()?.downcast_ref::<&str>().ok()?,
            version.ok()?.downcast_ref::<&str>().ok()?,
        ) {
            return None;
        }
        // GTK's bridge emits these signals after this client handshake. A
        // registry subscription would turn on extra signals for all apps.
        self.call(&root, IFACE_APPLICATION, "GetApplicationBusAddress", &())
            .ok()?;
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(sender)
            .ok()?
            .interface(OBJECT_EVENTS)
            .ok()?
            .build();
        self.events.apps.lock().unwrap().make_room();
        block_on(MessageStream::for_match_rule(rule, self.conn.inner(), None)).ok()
    }
}

/// GTK 3 reports every removal and nearly every name change. It does not report
/// all additions (`gtk_box_pack_start` is silent), which the engine finds by
/// comparing child counts. Other toolkits are unverified, so their windows are
/// read again for every run.
fn reliable_toolkit(name: &str, version: &str) -> bool {
    name.eq_ignore_ascii_case("gtk") && version.starts_with("3.")
}

fn next_position(counter: &AtomicU64) -> Position {
    Position(counter.fetch_add(1, Ordering::Relaxed) + 1)
}

struct Log {
    position: Position,
    covered_from: Position,
    entries: Vec<(Position, Change<AtspiRef>)>,
}

impl Log {
    fn new(position: Position) -> Self {
        Self {
            position,
            covered_from: position,
            entries: Vec::new(),
        }
    }

    fn record(&mut self, position: Position, event: Event) {
        self.position = position;
        if let Event::Change(change) = event {
            if let Some((last, _)) = self.entries.last_mut().filter(|entry| entry.1 == change) {
                // A reader may already have consumed the preceding occurrence.
                *last = position;
                return;
            }
            if self.entries.len() < MAX_CHANGES {
                self.entries.push((position, change));
                return;
            }
        }
        self.covered_from = position;
        self.entries.clear();
    }

    fn changes(&self, since: Position) -> Option<(Vec<Change<AtspiRef>>, Position)> {
        if since < self.covered_from || since > self.position {
            return None;
        }
        let start = self
            .entries
            .partition_point(|(position, _)| *position <= since);
        let changes = match &self.entries[start..] {
            [] => Vec::new(),
            [(_, change)] => vec![change.clone()],
            entries => {
                let mut seen = HashSet::new();
                entries
                    .iter()
                    .map(|(_, change)| change)
                    .filter(|change| seen.insert(*change))
                    .cloned()
                    .collect()
            }
        };
        Some((changes, self.position))
    }
}

struct Followed {
    bus: Arc<str>,
    counter: Arc<AtomicU64>,
    drain: Arc<Mutex<Drain>>,
    ready: Arc<Condvar>,
    _task: Task<()>,
}

impl Followed {
    fn spawn(
        conn: &Connection,
        stream: MessageStream,
        bus: Arc<str>,
        counter: Arc<AtomicU64>,
        epoch: u64,
    ) -> Self {
        let drain = Arc::new(Mutex::new(Drain {
            stream: Some(stream),
            epoch,
            waiter: None,
            log: Log::new(next_position(&counter)),
            sequence: 0,
        }));
        let ready = Arc::new(Condvar::new());
        let task_ready = Arc::clone(&ready);
        let task_drain = Arc::downgrade(&drain);
        let task_bus = Arc::clone(&bus);
        let task_counter = Arc::clone(&counter);
        let task = conn.executor().spawn(
            poll_fn(move |cx| {
                let Some(drain) = task_drain.upgrade() else {
                    return Poll::Ready(());
                };
                let mut drain = match drain.try_lock() {
                    Ok(drain) => drain,
                    Err(TryLockError::WouldBlock) => {
                        // Yield the executor instead of blocking its socket reader.
                        cx.waker().wake_by_ref();
                        return Poll::Pending;
                    }
                    Err(TryLockError::Poisoned(_)) => return Poll::Ready(()),
                };
                match drain.waiter.as_mut() {
                    Some(waker) => waker.clone_from(cx.waker()),
                    None => drain.waiter = Some(cx.waker().clone()),
                }
                let sequence = drain.sequence;
                let result = drain.poll(&task_bus, &task_counter, DRAIN_BATCH);
                if drain.sequence != sequence || result.is_ready() {
                    task_ready.notify_all();
                }
                result
            }),
            "AT-SPI object events",
        );
        Self {
            bus,
            counter,
            drain,
            ready,
            _task: task,
        }
    }

    fn with_log<T>(&self, read: impl FnOnce(&Log) -> Option<T>) -> Option<T> {
        let mut drain = self.drain.lock().unwrap();
        // The socket reader has already queued signals sent before any reply
        // the caller has received. Poll the queue here rather than waiting for
        // the background task to catch up.
        let sequence = drain.sequence;
        let result = drain.poll(&self.bus, &self.counter, usize::MAX);
        if drain.sequence != sequence || result.is_ready() {
            self.ready.notify_all();
        }
        drain.stream.as_ref()?;
        read(&drain.log)
    }

    fn position(&self) -> Option<Position> {
        self.with_log(|log| Some(log.position))
    }

    fn changes(&self, since: Position) -> Option<(Vec<Change<AtspiRef>>, Position)> {
        self.with_log(|log| log.changes(since))
    }
}

struct Drain {
    stream: Option<MessageStream>,
    epoch: u64,
    // The caller must not replace the executor task's registered waker with
    // its own. Before the task first polls it has already been scheduled.
    waiter: Option<Waker>,
    log: Log,
    sequence: u64,
}

impl Drain {
    fn poll(&mut self, bus: &Arc<str>, counter: &AtomicU64, limit: usize) -> Poll<()> {
        let Some(stream) = self.stream.as_mut() else {
            return Poll::Ready(());
        };
        let mut cx = Context::from_waker(self.waiter.as_ref().unwrap_or(Waker::noop()));
        for _ in 0..limit {
            match Pin::new(&mut *stream).poll_next(&mut cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Ok(message))) => {
                    self.sequence = self.sequence.wrapping_add(1);
                    if let Some(mut event) = parse_event(bus, &message) {
                        if let Event::Change(Change::Identity(el) | Change::Children(el)) =
                            &mut event
                        {
                            el.epoch = self.epoch;
                        }
                        self.log.record(next_position(counter), event);
                    }
                }
                Poll::Ready(Some(Err(_)) | None) => {
                    self.stream = None;
                    self.waiter = None;
                    self.log.entries.clear();
                    return Poll::Ready(());
                }
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Change(Change<AtspiRef>),
    Restart,
}

fn parse_event(bus: &Arc<str>, message: &Message) -> Option<Event> {
    use Change::{Children, Identity};

    let header = message.header();
    if header.message_type() != Type::Signal || header.interface()?.as_str() != OBJECT_EVENTS {
        return None;
    }
    let element = || {
        Some(AtspiRef {
            bus: Arc::clone(bus),
            path: header.path()?.as_str().into(),
            epoch: 0,
        })
    };
    match header.member()?.as_str() {
        "ChildrenChanged" => return Some(Event::Change(Children(element()?))),
        "PropertyChange" => {}
        _ => return None,
    }
    // Both AT-SPI body layouts start with the detail string. Do not decode
    // the variant, which may contain application content.
    let body = message.body();
    let Ok(detail) = body.deserialize_unchecked::<&str>() else {
        return Some(Event::Restart);
    };
    match detail {
        "accessible-name" | "accessible-role" => Some(Event::Change(Identity(element()?))),
        // The event does not identify the old and new parents.
        "accessible-parent" => Some(Event::Restart),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use zbus::zvariant::{ObjectPath, Value};

    use super::*;
    use crate::backend::linux::test_peer::{run, serving};

    const TEST_BUS: &str = ":1.42";

    fn modern_body(
        detail: &str,
    ) -> (
        &str,
        i32,
        i32,
        Value<'static>,
        HashMap<&str, Value<'static>>,
    ) {
        (detail, 0, 0, Value::from(0u32), HashMap::new())
    }

    #[test]
    fn only_gtk_3_is_followed() {
        assert!(reliable_toolkit("GTK", "3.24.1"));
        assert!(!reliable_toolkit("gtk", "4.18.0"));
        assert!(!reliable_toolkit("gtk", "30.0"));
        assert!(!reliable_toolkit("Qt", "3.0"));
    }

    #[test]
    fn change_log_deduplicates_without_losing_new_occurrences() {
        let element = AtspiRef::new(TEST_BUS, ROOT_PATH);
        let children = Change::Children(element.clone());
        let identity = Change::Identity(element);
        let mut log = Log::new(Position(1));
        log.record(Position(2), Event::Change(children.clone()));
        log.record(Position(3), Event::Change(children.clone()));
        assert_eq!(log.entries.len(), 1);
        assert_eq!(
            log.changes(Position(2)),
            Some((vec![children.clone()], Position(3)))
        );

        log.record(Position(5), Event::Change(identity.clone()));
        log.record(Position(8), Event::Change(children.clone()));
        assert_eq!(
            log.changes(Position(1)),
            Some((vec![children.clone(), identity], Position(8)))
        );
        assert_eq!(
            log.changes(Position(5)),
            Some((vec![children], Position(8)))
        );
        assert_eq!(log.changes(Position(8)), Some((vec![], Position(8))));
        assert_eq!(log.changes(Position(9)), None);
    }

    #[test]
    fn overflow_and_restart_invalidate_old_positions() {
        let mut log = Log::new(Position(1));
        for i in 0..=MAX_CHANGES {
            let element = AtspiRef::new(TEST_BUS, &format!("/e{i}"));
            log.record(
                Position(i as u64 + 2),
                Event::Change(Change::Identity(element)),
            );
        }
        assert_eq!(log.changes(Position(1)), None);
        assert_eq!(log.changes(log.position), Some((vec![], log.position)));

        let prior = log.position;
        let restarted = Position(prior.0 + 1);
        let element = AtspiRef::new(TEST_BUS, ROOT_PATH);
        log.record(restarted, Event::Restart);
        log.record(
            Position(restarted.0 + 1),
            Event::Change(Change::Children(element.clone())),
        );
        assert_eq!(log.changes(prior), None);
        assert_eq!(
            log.changes(restarted),
            Some((vec![Change::Children(element)], log.position))
        );
    }

    #[test]
    fn object_events_accept_both_atspi_body_layouts() {
        let element = AtspiRef::new(TEST_BUS, ROOT_PATH);
        for (member, detail, expected) in [
            (
                "ChildrenChanged",
                "add",
                Some(Event::Change(Change::Children(element.clone()))),
            ),
            (
                "ChildrenChanged",
                "remove",
                Some(Event::Change(Change::Children(element.clone()))),
            ),
            (
                "PropertyChange",
                "accessible-name",
                Some(Event::Change(Change::Identity(element.clone()))),
            ),
            (
                "PropertyChange",
                "accessible-role",
                Some(Event::Change(Change::Identity(element.clone()))),
            ),
            ("PropertyChange", "accessible-parent", Some(Event::Restart)),
            ("PropertyChange", "accessible-value", None),
            ("StateChanged", "checked", None),
            ("TextChanged", "insert", None),
        ] {
            let builder = || Message::signal(ROOT_PATH, OBJECT_EVENTS, member).unwrap();
            let modern = builder().build(&modern_body(detail)).unwrap();
            let legacy = builder()
                .build(&(
                    detail,
                    0i32,
                    0i32,
                    Value::from(0u32),
                    (TEST_BUS, ObjectPath::try_from(ROOT_PATH).unwrap()),
                ))
                .unwrap();
            assert_eq!(parse_event(&element.bus, &modern), expected);
            assert_eq!(parse_event(&element.bus, &legacy), expected);
        }
    }

    struct SignalBurst;

    #[zbus::interface(name = "org.example.SignalBurst")]
    impl SignalBurst {
        async fn burst(
            &self,
            count: u32,
            #[zbus(connection)] conn: &Connection,
        ) -> zbus::fdo::Result<u32> {
            for index in 0..count {
                conn.emit_signal(
                    None::<&str>,
                    format!("/element{index}").as_str(),
                    OBJECT_EVENTS,
                    "PropertyChange",
                    &modern_body("accessible-name"),
                )
                .await?;
            }
            Ok(count)
        }
    }

    #[test]
    fn changes_include_the_signals_before_a_reply_without_polling_the_caller() {
        run(async {
            const COUNT: u32 = 384;
            let (_server, client) = serving(|b| b.serve_at("/burst", SignalBurst)).await;
            let bus = Bus {
                conn: client.clone().into(),
                epoch: 0,
                events: Events::default(),
                action_cache: Default::default(),
                snapshot_cache: Default::default(),
                indexed_children_toolkit: Default::default(),
            };
            let window = AtspiRef::new(TEST_BUS, ROOT_PATH);
            assert_eq!(bus.changes(&window, Position(0)), None);

            // A peer has no D-Bus daemon or sender header, but uses the same
            // socket reader and drain as a matched application stream.
            let app = Followed::spawn(
                &client,
                MessageStream::from(&client),
                Arc::clone(&window.bus),
                Arc::clone(&bus.events.counter),
                window.epoch,
            );
            let mut since = app.position().unwrap();
            bus.events.apps.lock().unwrap().followed.push_back(app);
            for _ in 0..2 {
                let reply = client
                    .call_method(
                        None::<&str>,
                        "/burst",
                        Some("org.example.SignalBurst"),
                        "Burst",
                        &(COUNT,),
                    )
                    .await
                    .unwrap();
                assert_eq!(reply.body().deserialize::<u32>().unwrap(), COUNT);
                let (changes, position) = bus.changes(&window, since).unwrap();
                assert!(changes.into_iter().eq((0..COUNT).map(|index| {
                    Change::Identity(AtspiRef::new(TEST_BUS, &format!("/element{index}")))
                })));
                assert!(position > since);
                since = position;
            }
        });
    }
}
