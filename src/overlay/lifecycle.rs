use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::SURFACE_PIDS;
#[cfg(target_os = "linux")]
use super::paint_log::PaintLog;
use crate::backend::Rect;

const STOP_LIMIT: Duration = Duration::from_millis(120);
const REPAINT: Duration = Duration::from_millis(50);

#[derive(Default)]
enum Repaint {
    #[default]
    None,
    Legacy(Instant),
    #[cfg(target_os = "linux")]
    Wayland(Vec<(u32, PaintLog)>),
}

#[derive(Default)]
pub(super) struct Shared {
    pub(super) captures: AtomicUsize,
    pub(super) next_mark: AtomicU64,
    removed: Mutex<Repaint>,
}

impl Shared {
    #[cfg(target_os = "linux")]
    pub(super) fn pending_wayland_paint(&self) -> bool {
        matches!(&*self.removed.lock().unwrap(), Repaint::Wayland(_))
    }

    pub(super) fn settled(&self, _area: Option<Rect>) -> Result<(), String> {
        let mut removed = self.removed.lock().unwrap();
        let left = match &mut *removed {
            Repaint::None => return Ok(()),
            Repaint::Legacy(removed) => REPAINT.saturating_sub(removed.elapsed()),
            #[cfg(target_os = "linux")]
            Repaint::Wayland(exited) => {
                // A reaped process does not prove that Wayland has repainted.
                // Leave this pending on failure, so the next capture can retry.
                crate::backend::linux::confirm_overlay_exit(exited, _area)?;
                if !exited.is_empty() {
                    return Ok(());
                }
                Duration::ZERO
            }
        };
        *removed = Repaint::None;
        if !left.is_zero() {
            thread::sleep(left);
        }
        Ok(())
    }
}

struct SurfaceChild {
    process: Child,
    drew: bool,
    #[cfg(target_os = "linux")]
    paint_log: Option<PaintLog>,
}

/// A capture can retire a blocked worker without trusting it to drain its queue.
/// Only this slot owns the Child, so killing it cannot target a reused PID.
pub(super) struct Lifecycle {
    pub(super) shared: Arc<Shared>,
    retired: AtomicBool,
    child: Mutex<Option<SurfaceChild>>,
}

#[cfg(target_os = "linux")]
fn note_wayland_exit(removed: &mut Repaint, pid: u32, paint_log: PaintLog) {
    if !paint_log.untouched() {
        if let Repaint::Wayland(exited) = removed {
            exited.push((pid, paint_log));
        } else {
            *removed = Repaint::Wayland(vec![(pid, paint_log)]);
        }
    }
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

    pub(super) fn spawn(&self, mut command: Command, _wayland: bool) -> Result<(u32, ChildStdin, ChildStdout), String> {
        let mut slot = self.child.lock().unwrap();
        if self.retired() || self.capturing() || slot.is_some() {
            return Err("the overlay cannot start during a capture or while a child is shutting down".into());
        }
        #[cfg(target_os = "linux")]
        let paint_log = _wayland.then(|| PaintLog::inherit(&mut command)).transpose()
            .map_err(|e| format!("cannot create the overlay output journal: {e}"))?;
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()
            .map_err(|e| format!("cannot start the overlay process: {e}"))?;
        let id = child.id();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        SURFACE_PIDS.lock().unwrap().push(id);
        *slot = Some(SurfaceChild {
            process: child,
            drew: false,
            #[cfg(target_os = "linux")]
            paint_log,
        });
        Ok((id, stdin, stdout))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn pending_wayland_paint(&self) -> bool {
        self.child.lock().unwrap().as_ref()
            .and_then(|child| child.paint_log.as_ref())
            .is_some_and(|log| !log.untouched())
    }

    pub(super) fn child_is_gone(&self) -> bool {
        self.child.try_lock().is_ok_and(|slot| slot.is_none())
    }

    pub(super) fn drawing(&self, pid: u32) {
        if let Some(child) = self.child.lock().unwrap().as_mut().filter(|child| child.process.id() == pid) {
            child.drew = true;
        }
    }

    pub(super) fn alive(&self, pid: u32) -> bool {
        self.child.lock().unwrap().as_mut()
            .is_some_and(|child| child.process.id() == pid && matches!(child.process.try_wait(), Ok(None)))
    }

    pub(super) fn stop(&self, pid: Option<u32>) -> Result<(), String> {
        let mut slot = self.child.lock().unwrap();
        if let Some(child) = slot.as_mut().filter(|child| pid.is_none_or(|id| child.process.id() == id)) {
            let id = child.process.id();
            let deadline = Instant::now() + STOP_LIMIT;
            if !matches!(child.process.try_wait(), Ok(Some(_))) {
                // try_wait after kill also handles a concurrent natural exit.
                let _ = child.process.kill();
                loop {
                    if matches!(child.process.try_wait(), Ok(Some(_))) {
                        break;
                    }
                    if Instant::now() >= deadline {
                        return Err("cannot confirm the overlay process exited; capture was not taken".into());
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }
            #[cfg(target_os = "linux")]
            let paint_log = child.paint_log.take();
            #[cfg(not(target_os = "linux"))]
            let legacy = true;
            #[cfg(target_os = "linux")]
            let legacy = paint_log.is_none();
            if legacy && child.drew {
                *self.shared.removed.lock().unwrap() = Repaint::Legacy(Instant::now());
            }
            #[cfg(target_os = "linux")]
            if let Some(paint_log) = paint_log {
                note_wayland_exit(&mut self.shared.removed.lock().unwrap(), id, paint_log);
            }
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
