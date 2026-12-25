use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::SURFACE_PIDS;

const STOP_LIMIT: Duration = Duration::from_millis(120);
const REPAINT: Duration = Duration::from_millis(50);

#[derive(Default)]
pub(super) struct Shared {
    pub(super) captures: AtomicUsize,
    pub(super) next_mark: AtomicU64,
    removed: Mutex<Option<Instant>>,
}

impl Shared {
    pub(super) fn settled(&self) {
        let left = self.removed.lock().unwrap()
            .map_or(Duration::ZERO, |removed| REPAINT.saturating_sub(removed.elapsed()));
        if !left.is_zero() {
            thread::sleep(left);
        }
    }
}

/// A capture can retire a blocked worker without trusting it to drain its queue.
/// Only this slot owns the Child, so killing it cannot target a reused PID.
pub(super) struct Lifecycle {
    pub(super) shared: Arc<Shared>,
    retired: AtomicBool,
    child: Mutex<Option<Child>>,
}

impl Lifecycle {
    pub(super) fn new(shared: Arc<Shared>) -> Self {
        Self { shared, retired: AtomicBool::new(false), child: Mutex::default() }
    }

    pub(super) fn capturing(&self) -> bool {
        self.shared.captures.load(Ordering::SeqCst) != 0
    }

    pub(super) fn retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }

    pub(super) fn spawn(&self, mut command: Command) -> Result<(u32, ChildStdin, ChildStdout), String> {
        let mut slot = self.child.lock().unwrap();
        if self.retired() || self.capturing() || slot.is_some() {
            return Err("the overlay cannot start during a capture or while a child is shutting down".into());
        }
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()
            .map_err(|e| format!("cannot start the overlay process: {e}"))?;
        let id = child.id();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        SURFACE_PIDS.lock().unwrap().push(id);
        *slot = Some(child);
        Ok((id, stdin, stdout))
    }

    pub(super) fn child_is_gone(&self) -> bool {
        self.child.try_lock().is_ok_and(|slot| slot.is_none())
    }

    pub(super) fn alive(&self, pid: u32) -> bool {
        self.child.lock().unwrap().as_mut()
            .is_some_and(|child| child.id() == pid && matches!(child.try_wait(), Ok(None)))
    }

    pub(super) fn stop(&self, pid: Option<u32>) -> Result<(), String> {
        let mut slot = self.child.lock().unwrap();
        if let Some(child) = slot.as_mut().filter(|child| pid.is_none_or(|id| child.id() == id)) {
            let id = child.id();
            let deadline = Instant::now() + STOP_LIMIT;
            if !matches!(child.try_wait(), Ok(Some(_))) {
                // try_wait after kill also handles a concurrent natural exit.
                let _ = child.kill();
                loop {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        break;
                    }
                    if Instant::now() >= deadline {
                        return Err("cannot confirm the overlay process exited; capture was not taken".into());
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }
            *self.shared.removed.lock().unwrap() = Some(Instant::now());
            *slot = None;
            SURFACE_PIDS.lock().unwrap().retain(|&other| other != id);
        }
        Ok(())
    }

    pub(super) fn retire(&self) -> Result<(), String> {
        self.retired.store(true, Ordering::SeqCst);
        self.stop(None)
    }
}
