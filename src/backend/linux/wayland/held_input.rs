//! Own the virtual seat until releases reach the compositor, even on parent EOF.

use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, ExitCode};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use super::{umbriel, Hold, Input, Rect, RemoteDesktop, TakeoverError};

pub const SUBCOMMAND: &str = "wayland-held-input";
type Bounds = [f64; 4];

#[derive(Deserialize, Serialize)]
enum Event {
    Motion(f64, f64),
    Scroll(u32, i32),
    Press(Hold, bool),
    Close,
}

pub(super) struct HeldInput {
    child: Child,
    send: Option<ChildStdin>,
    receive: BufReader<ChildStdout>,
    pub(super) bounds: Vec<Rect>,
}

impl HeldInput {
    pub(super) fn start(mode: &str) -> Result<Self, TakeoverError> {
        let mut child = crate::release_guard::input_worker(SUBCOMMAND, mode)
            .map_err(|err| TakeoverError::unavailable(format!("cannot start the Wayland release helper: {err}")))?;
        let send = child.stdin.take();
        let receive = BufReader::new(child.stdout.take().expect("piped stdout"));
        let mut input = Self { child, send, receive, bounds: Vec::new() };
        let bounds = read::<Vec<Bounds>>(&mut input.receive).map_err(TakeoverError::unavailable)?;
        input.bounds = bounds.into_iter().map(|[x, y, w, h]| Rect::new(x, y, w, h)).collect();
        Ok(input)
    }

    fn request(&mut self, event: Event) -> Result<(), TakeoverError> {
        let send = self.send.as_mut().ok_or_else(|| TakeoverError::failed("the Wayland release helper has closed"))?;
        write(send, &event).map_err(|err| TakeoverError::failed(err.to_string()))?;
        read(&mut self.receive).map_err(TakeoverError::failed)
    }

    pub(super) fn send(&mut self, event: Hold, down: bool) -> Result<(), TakeoverError> {
        self.request(Event::Press(event, down))
    }

    pub(super) fn motion(&mut self, x: f64, y: f64) -> Result<(), TakeoverError> {
        self.request(Event::Motion(x, y))
    }

    pub(super) fn scroll(&mut self, axis: u32, ticks: i32) -> Result<(), TakeoverError> {
        self.request(Event::Scroll(axis, ticks))
    }

    pub(super) fn close(&mut self) -> bool {
        self.request(Event::Close).is_ok()
    }
}

impl Drop for HeldInput {
    fn drop(&mut self) {
        self.send.take();
        let _ = self.child.wait();
    }
}

fn write(out: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *out, message)?;
    out.write_all(b"\n")?;
    out.flush()
}

fn read<T: DeserializeOwned>(input: &mut impl BufRead) -> Result<T, String> {
    let mut line = String::new();
    input.read_line(&mut line).map_err(|err| err.to_string())?;
    if line.is_empty() {
        return Err("the Wayland release helper stopped".into());
    }
    serde_json::from_str::<Result<T, String>>(&line).map_err(|err| err.to_string())?
}

fn open(mode: Option<&str>) -> Result<(Input, Vec<Bounds>), String> {
    let pair = match mode {
        Some("kwin") => {
            let mut portal = RemoteDesktop::start().map_err(|err| err.message)?;
            if !portal.connect_eis().map_err(|err| err.message)? {
                return Err("the portal could not synchronize held Wayland input".into());
            }
            let rects = portal.streams.iter().map(|(_, rect)| *rect).collect::<Vec<_>>();
            (Input::Portal(portal), rects)
        }
        Some("umbriel") => {
            let input = umbriel::Input::start()?;
            let rects = input.displays.iter().map(|display| display.bounds).collect();
            (Input::Umbriel(Some(Box::new(input))), rects)
        }
        _ => return Err("unknown Wayland held-input route".into()),
    };
    Ok((pair.0, pair.1.into_iter().map(|r| [r.x, r.y, r.width, r.height]).collect()))
}

pub fn run_child(mode: Option<&str>) -> ExitCode {
    if !crate::release_guard::prepare_child() {
        return ExitCode::FAILURE;
    }
    let mut out = io::stdout().lock();
    let (mut input, bounds) = match open(mode) {
        Ok(opened) => opened,
        Err(error) => {
            let _ = write(&mut out, &Err::<Vec<Bounds>, _>(error));
            return ExitCode::FAILURE;
        }
    };
    if write(&mut out, &Ok::<_, String>(bounds)).is_err() {
        return ExitCode::FAILURE;
    }
    let mut held = Vec::new();
    let mut explicit_close = false;
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(event) = serde_json::from_str::<Event>(&line) else { break };
        let sent = match event {
            Event::Motion(x, y) => input.motion(x, y),
            Event::Scroll(axis, ticks) => input.scroll(axis, ticks),
            Event::Press(event, true) => {
                // Register the release before a press that can be dispatched even
                // if waiting for its compositor acknowledgement times out.
                if !held.contains(&event) {
                    held.push(event);
                }
                input.send(event, true)
            }
            Event::Press(event, false) => {
                let sent = input.send(event, false);
                if sent.is_ok() {
                    held.retain(|&down| down != event);
                }
                sent
            }
            Event::Close => {
                explicit_close = true;
                break;
            }
        };
        if write(&mut out, &sent.map_err(|err| err.message)).is_err() {
            break;
        }
    }
    let mut cleanup = Ok(());
    for event in held.into_iter().rev() {
        if let Err(error) = input.send(event, false) {
            cleanup = Err(error.message);
        }
    }
    if !input.close() && cleanup.is_ok() {
        cleanup = Err("the Wayland portal did not acknowledge closing the input session".into());
    }
    if explicit_close {
        let _ = write(&mut out, &cleanup);
    }
    if cleanup.is_ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
