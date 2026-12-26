//! The display variables of the user's desktop for a server started without them.
//!
//! A client that runs as a service can be up before the compositor. Its
//! environment then names no display, and neither does that of the server it
//! starts. The compositor publishes the variables to the systemd user manager,
//! which is asked for them here.
//!
//! The manager is reached over the session bus rather than its own socket, so a
//! server on an isolated bus never finds the user's desktop.

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;

use crate::backend::x11_logic::{session_kind, SessionKind};

/// What names the session. Adopted together: one of these left over from
/// another login must not be mixed with the adopted display.
const SESSION: [&str; 4] =
    ["XAUTHORITY", "XDG_CURRENT_DESKTOP", "XDG_SESSION_ID", "XDG_SESSION_TYPE"];
/// What only means something next to `WAYLAND_DISPLAY`.
const COMPOSITOR: [&str; 2] = ["UMBRIEL_SOCKET", "SWAYSOCK"];

/// Fills in the display variables if none is set and the desktop they name is
/// running. Changes the environment, so it must run before any thread starts.
pub fn adopt() {
    if session_kind() != SessionKind::Headless {
        return;
    }
    let adopted = select(&manager_environment(), wayland_is_up, x11_is_up);
    for (name, value) in &adopted {
        std::env::set_var(name, value);
    }
    if !adopted.is_empty() {
        eprintln!("no display was set; using the desktop of the systemd user session");
    }
}

/// `NAME=value` entries of the systemd user manager; empty when there is none.
fn manager_environment() -> Vec<String> {
    let output = Command::new("busctl")
        .args(["--user", "--json=short", "--auto-start=no", "--timeout=2", "get-property"])
        .args(["org.freedesktop.systemd1", "/org/freedesktop/systemd1"])
        .args(["org.freedesktop.systemd1.Manager", "Environment"])
        // The server's stdin carries the client's requests.
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    output
        .ok()
        .and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok())
        .and_then(|mut reply| serde_json::from_value(reply["data"].take()).ok())
        .unwrap_or_default()
}

/// The manager keeps the variables of a desktop that has ended, so a display
/// counts only when `wayland_up` or `x11_up` confirms it.
fn select(
    environment: &[String],
    wayland_up: impl Fn(&str) -> bool,
    x11_up: impl Fn(&str) -> bool,
) -> Vec<(&'static str, String)> {
    let get = |name: &'static str| {
        environment
            .iter()
            .filter_map(|entry| entry.split_once('='))
            .find(|(key, value)| *key == name && !value.trim().is_empty())
            .map(|(_, value)| (name, value.to_string()))
    };
    let mut adopted = Vec::new();
    if let Some(wayland) = get("WAYLAND_DISPLAY").filter(|(_, v)| wayland_up(v)) {
        adopted.push(wayland);
        adopted.extend(COMPOSITOR.into_iter().filter_map(get));
        // XWayland is not probed: connecting can start one that is not needed.
        adopted.extend(get("DISPLAY"));
    } else if let Some(display) = get("DISPLAY").filter(|(_, v)| x11_up(v)) {
        adopted.push(display);
    }
    if !adopted.is_empty() {
        adopted.extend(SESSION.into_iter().filter_map(get));
    }
    adopted
}

fn wayland_is_up(display: &str) -> bool {
    // An absolute WAYLAND_DISPLAY replaces the runtime directory when joined.
    std::env::var_os("XDG_RUNTIME_DIR")
        .is_some_and(|dir| UnixStream::connect(Path::new(&dir).join(display)).is_ok())
}

fn x11_is_up(display: &str) -> bool {
    x11_socket(display).is_some_and(|path| UnixStream::connect(path).is_ok())
}

/// The socket of a local display such as `:0` or `:0.0`.
fn x11_socket(display: &str) -> Option<String> {
    let number = display.strip_prefix(':')?.split('.').next()?;
    number.parse::<u16>().ok().map(|n| format!("/tmp/.X11-unix/X{n}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(environment: &[&str], wayland_up: bool, x11_up: bool) -> Vec<String> {
        let environment: Vec<String> = environment.iter().map(|e| e.to_string()).collect();
        select(&environment, |_| wayland_up, |_| x11_up)
            .into_iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect()
    }

    const UMBRIEL: [&str; 6] = [
        "PATH=/usr/bin",
        "DISPLAY=:0",
        "UMBRIEL_SOCKET=/run/user/1000/umbriel-wayland-0.sock",
        "WAYLAND_DISPLAY=wayland-0",
        "XDG_CURRENT_DESKTOP=umbriel",
        "XDG_SESSION_TYPE=wayland",
    ];

    #[test]
    fn a_running_wayland_desktop_is_adopted_with_its_compositor_socket() {
        assert_eq!(
            names(&UMBRIEL, true, false),
            [
                "WAYLAND_DISPLAY=wayland-0",
                "UMBRIEL_SOCKET=/run/user/1000/umbriel-wayland-0.sock",
                "DISPLAY=:0",
                "XDG_CURRENT_DESKTOP=umbriel",
                "XDG_SESSION_TYPE=wayland",
            ]
        );
    }

    #[test]
    fn a_display_alone_is_adopted_as_x11() {
        assert_eq!(
            names(&["DISPLAY=:0", "XAUTHORITY=/home/u/.Xauthority"], false, true),
            ["DISPLAY=:0", "XAUTHORITY=/home/u/.Xauthority"]
        );
    }

    #[test]
    fn a_wayland_desktop_that_ended_does_not_hide_a_running_x_server() {
        let adopted = names(&["WAYLAND_DISPLAY=wayland-0", "UMBRIEL_SOCKET=/s", "DISPLAY=:1"], false, true);
        assert_eq!(adopted, ["DISPLAY=:1"]);
    }

    #[test]
    fn nothing_is_adopted_without_a_running_display() {
        assert!(names(&UMBRIEL, false, false).is_empty());
        assert!(names(&["XDG_CURRENT_DESKTOP=gamescope", "WAYLAND_DISPLAY="], true, true).is_empty());
    }

    #[test]
    fn only_local_displays_have_a_socket() {
        assert_eq!(x11_socket(":0").as_deref(), Some("/tmp/.X11-unix/X0"));
        assert_eq!(x11_socket(":12.1").as_deref(), Some("/tmp/.X11-unix/X12"));
        assert_eq!(x11_socket("host:0"), None);
        assert_eq!(x11_socket(":../x"), None);
    }
}
