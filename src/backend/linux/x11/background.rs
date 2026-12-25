//! The stacking check for X11 AT-SPI background actions. An occluder never
//! receives the action, but a password manager or security prompt blocks it.

use super::windows::Xserver;
use crate::backend::linux::{
    atspi::{AtspiRef, Bus},
    background::{not_sent, Outcome},
};
use crate::backend::{TakeoverError, TakeoverErrorKind as Kind, WindowInfo};
use crate::safety;

mod mpx;
mod seat;

pub(in crate::backend::linux) use mpx::{Mpx, DEFAULT_DRAG_DURATION};
pub(super) use seat::owned_pointer;
pub use seat::{run_child, SUBCOMMAND};

pub(in crate::backend::linux) fn verify_point(
    bus: &Bus,
    target: &WindowInfo<AtspiRef>,
    x: f64,
    y: f64,
) -> Outcome {
    let server = Xserver::connect().map_err(not_sent)?;
    let (x, y) = (x.floor(), y.floor());
    if !server.root_rect().map_err(not_sent)?.contains(x, y)
        || !(f64::from(i16::MIN)..=f64::from(i16::MAX)).contains(&x)
        || !(f64::from(i16::MIN)..=f64::from(i16::MAX)).contains(&y)
    {
        return Err(TakeoverError::new(
            Kind::Offscreen,
            "the point is outside the X11 screen",
        ));
    }
    let window = server
        .match_window(bus, &server.candidates(), target)
        .ok_or_else(|| not_sent("cannot identify the target X11 window at the point"))?;
    if server.window_pid(window) != Some(target.app.pid)
        || server
            .client_pid(window)
            .is_some_and(|pid| pid != target.app.pid)
    {
        return Err(TakeoverError::new(
            Kind::Obstructed,
            "the target X11 window changed owner",
        ));
    }
    if !server
        .window_rect(window)
        .is_some_and(|frame| frame.contains(x, y))
    {
        return Err(not_sent("the point is outside the target X11 client"));
    }
    if let Some(hit) = server.window_at(x as i16, y as i16).map_err(not_sent)? {
        if let Some(reason) = safety::forbidden_reason(&server.window_app(hit)) {
            return Err(TakeoverError::new(Kind::Obstructed, reason));
        }
    }
    Ok(())
}
