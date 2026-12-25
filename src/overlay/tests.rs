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
            work(&backend, rx, 0, || {
                let script = scripts.next().ok_or("unexpected extra overlay child")?;
                let mut command = Command::new("/bin/sh");
                command.args(["-c", &format!("{READY}; {script}")]);
                Process::start_command(command, Duration::from_millis(400))
            });
        });
        let show = || {
            let shape = raster::Shape::Box(Rect::new(0.0, 0.0, 1.0, 1.0), true);
            let style = raster::Style { color: [255; 4], line: 0.0, font: 0.0 };
            let mark = scene::Mark::new("fill", vec![(shape, style)]);
            request(&tx, |reply| {
                Event::Edit(EditRequest {
                    target: Target::Window(1, Box::new(window.clone())),
                    rect: Some(rect),
                    edit: Edit::Replace(vec![mark], Duration::from_secs(30)),
                    animate: false,
                }, reply)
            }).map(|_| ())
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
