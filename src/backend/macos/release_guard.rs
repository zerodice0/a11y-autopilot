use std::io;

use serde_json::{json, Value};

pub(super) use crate::release_guard::forget;

pub(super) fn record(
    event: &super::synth::Event,
    route: super::synth::Route,
    at: Option<super::synth::CgPoint>,
) -> io::Result<Option<u64>> {
    crate::release_guard::record(|| {
        let payload = event.release_data().ok_or_else(|| io::Error::other("could not serialize the input release"))?;
        let (pid, number, ox, oy) = match route {
            super::synth::Route::Hid => (0, 0, 0.0, 0.0),
            super::synth::Route::Window(w) => (w.pid, w.number, w.origin.x, w.origin.y),
        };
        let point = at.map(|p| [p.x, p.y]);
        Ok(json!({"pid": pid, "number": number, "origin": [ox, oy], "at": point, "event": payload}))
    })
}

pub(super) fn move_release(id: u64, at: super::synth::CgPoint) -> io::Result<()> {
    crate::release_guard::move_release(id, [at.x, at.y])
}

pub(crate) fn release(mut msg: Value) -> Option<()> {
    use super::synth::{CgPoint, Event, Route, WindowRoute};
    let bytes: Vec<u8> = serde_json::from_value(msg["event"].take()).ok()?;
    let event = Event::from_release_data(&bytes)?;
    let point = |data: &Value| {
        Some(CgPoint {
            x: data[0].as_f64()?,
            y: data[1].as_f64()?,
        })
    };
    let at = point(&msg["at"]);
    let pid = msg["pid"].as_i64()? as i32;
    let route = if pid == 0 {
        if event.physical_input_held() {
            return None;
        }
        Route::Hid
    } else {
        let number = msg["number"].as_u64()? as u32;
        if super::background::current_window(number)?.pid != pid as u32 {
            return None;
        }
        Route::Window(WindowRoute {
            pid,
            number,
            origin: point(&msg["origin"])?,
            set_local: super::background::symbol(c"CGEventSetWindowLocation")?,
            set_field: super::background::symbol(c"SLEventSetIntegerValueField")?,
        })
    };
    event.post(route, at);
    if let Route::Window(window) = route {
        // Keep the sender alive across a WindowServer round trip: exiting
        // immediately after a PID post can lose the release in transit.
        let _ = super::background::current_window(window.number);
    }
    Some(())
}

