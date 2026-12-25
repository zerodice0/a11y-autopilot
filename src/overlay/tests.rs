use super::*;
use crate::backend::{fake::FakeBackend, WindowState};

const READY: &str = "read_tiles() { IFS= read -r request && dd bs=1 count=4 >/dev/null 2>&1; }; printf 'ready\\n'";
const ANSWER_NEXT: &str = "read_tiles; printf 'ready\\n'; while IFS= read -r request; do :; done";
const REJECT_NEXT: &str = "read_tiles; printf 'error: fresh child rejected the command\\n'; while IFS= read -r request; do :; done";

fn shows(fault: &str, replacement: &str) -> (Result<(), String>, Result<(), String>) {
    let _children = crate::banner::child_process_guard();
    let backend = FakeBackend::new();
    let rect = Rect::new(10.0, 20.0, 1.0, 1.0);
    let element = backend.add_app_window("fixture", None, "fixture", "test");
    backend.with(|state| {
        state.window_states.insert(
            element,
            WindowState {
                frame: Some(rect),
                ..Default::default()
            },
        );
    });
    let window = backend
        .windows(&backend.apps().unwrap()[0])
        .unwrap()
        .remove(0);
    thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(1);
        scope.spawn(move || {
            let mut scripts = [fault, replacement].into_iter();
            let lifecycle = Arc::new(Lifecycle::new(Arc::default()));
            work(&backend, rx, &lifecycle, |lifecycle| {
                let script = scripts.next().ok_or("unexpected extra overlay child")?;
                let mut command = Command::new("/bin/sh");
                command.args(["-c", &format!("{READY}; {script}")]);
                Process::start_command(lifecycle, command, Duration::from_millis(400), false)
            });
        });
        let show = || {
            let shape = raster::Shape::Box(Rect::new(0.0, 0.0, 1.0, 1.0), true);
            let style = raster::Style { color: [255; 4], line: 0.0, font: 0.0 };
            let mark = scene::Mark::new("fill", vec![(shape, style)]);
            let (reply, receipt) = mpsc::channel();
            let budget = RenderBudget::new(&CancelToken::new());
            assert!(tx.send(Event::Edit(EditRequest {
                target: Target::Window(1, Box::new(window.clone())),
                rect: Some(rect),
                edit: Edit::Replace(vec![mark], Duration::from_secs(30)),
                animate: false,
                budget,
            }, reply)).is_ok());
            receipt.recv_timeout(Duration::from_secs(2)).unwrap().map(|_| ())
        };
        (show(), show())
    })
}

#[test]
fn overlay_show_recovers_after_child_exit() {
    let (first, next) = shows("read_tiles; exit 7", ANSWER_NEXT);
    assert!(
        first.is_err(),
        "a child exited without presenting: {first:?}"
    );
    assert_eq!(next, Ok(()), "the next annotation must start a fresh child");
}

#[test]
fn overlay_show_does_not_take_a_late_reply_as_the_next_reply() {
    let (first, next) = shows(
        "read_tiles; sleep 0.6; printf 'ready\\n'; IFS= read -r request",
        REJECT_NEXT,
    );
    assert!(first.unwrap_err().contains("did not respond"));
    assert_eq!(next.unwrap_err(), "fresh child rejected the command");
}

#[test]
fn overlay_show_times_out_on_an_incomplete_reply() {
    let (first, next) = shows(
        "read_tiles; printf 'rea'; sleep 0.6; printf 'dy\\n'; IFS= read -r request",
        ANSWER_NEXT,
    );
    assert!(first.unwrap_err().contains("did not respond"));
    assert_eq!(next, Ok(()));
}

#[test]
fn overlay_show_keeps_the_child_after_a_rejection() {
    let (first, next) = shows(
        "read_tiles; printf 'error: cannot show this mark\\n'; IFS= read -r request; printf 'ready\\n'; read_tiles; printf 'ready\\n'",
        REJECT_NEXT,
    );
    assert_eq!(first.unwrap_err(), "cannot show this mark");
    assert_eq!(next, Ok(()));
}

#[test]
fn capture_recovers_after_overlay_worker_exits() {
    let overlay = Overlay::new(Arc::new(FakeBackend::new()));
    let lifecycle = Arc::new(Lifecycle::new(overlay.worker.lock().unwrap().shared.clone()));
    let state = lifecycle.clone();
    let (tx, rx) = mpsc::sync_channel(1);
    let (report, child) = mpsc::channel();
    let thread = thread::spawn(move || {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf 'ready\\n'; read -r request"]);
        let process = Process::start_command(&state, command, Duration::from_secs(1), false).unwrap();
        state.drawing(process.pid);
        report.send(process.pid).unwrap();
        drop(rx);
        panic!("the overlay thread died during presentation");
    });
    let pid = child.recv_timeout(Duration::from_secs(2)).unwrap();
    overlay.worker.lock().unwrap().worker = Some(Worker { tx, lifecycle: lifecycle.clone(), thread });

    // The dead receiver cannot acknowledge hide. Capture still succeeds only
    // once even its previously mapped child is gone.
    drop(overlay.hide(None).expect("a reaped overlay cannot block capture"));
    assert!(!lifecycle.alive(pid));
    assert!(!owns_surface_pid(pid));
    let budget = RenderBudget::new(&CancelToken::new());
    let listed = overlay.edit(Target::Display("test".into()), None, Edit::List, false, &budget).unwrap();
    assert!(listed.marks.is_empty());
}

#[test]
fn capture_retires_a_worker_blocked_on_presentation() {
    let overlay = Overlay::new(Arc::new(FakeBackend::new()));
    let lifecycle = Arc::new(Lifecycle::new(overlay.worker.lock().unwrap().shared.clone()));
    let mut command = Command::new("/bin/sh");
    command.args(["-c", "printf 'ready\\n'; read -r request"]);
    let process = Process::start_command(&lifecycle, command, Duration::from_secs(1), false).unwrap();
    let pid = process.pid;
    lifecycle.drawing(pid);
    let (tx, rx) = mpsc::sync_channel(1);
    let (release, blocked) = mpsc::channel();
    let thread = thread::spawn(move || {
        let _ = blocked.recv_timeout(Duration::from_secs(3));
        drop((rx, process));
    });
    overlay.worker.lock().unwrap().worker = Some(Worker { tx, lifecycle: lifecycle.clone(), thread });

    let started = Instant::now();
    drop(overlay.hide(None).expect("capture must not wait for the painting worker"));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!lifecycle.alive(pid));
    assert!(lifecycle.retired());
    let _ = release.send(());
}
