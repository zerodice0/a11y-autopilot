//! Browser relay: tabs of the user's own Chrome, reached through a Chrome
//! extension.
//!
//! Chrome 136 and later ignore `--remote-debugging-port` for the default
//! profile, and a profile the user is logged in to is what this is for, so the
//! relay goes through an extension that the user installs in that profile:
//!
//! ```text
//! MCP server ──┐                                        ┌─ chrome.debugger ── tab
//! MCP server ──┼─ unix socket ── native host ── stdio ──┤
//! (omp, pi)  ──┘   (user only)   (this binary,          └─ chrome.tabs
//!                                 started by Chrome)        (extension/)
//! ```
//!
//! * [`host`] is the process Chrome starts. It owns the relay socket and the
//!   [`hub`] that relays between the extension and the MCP servers.
//! * [`client`] connects MCP servers and the saved-plan CLI to the socket.
//!   [`tools`] are built on it. [`plan`] and [`run`] give `browser_run` the same
//!   items, steps and expectations as `desktop_run`, and [`ax`] reads and
//!   prints the page's accessibility tree the way `desktop_observe` does.
//! * [`policy`] keeps the tools away from tabs that must not be operated.
//! * [`frame`] and [`protocol`] are the wire format.
//!
//! Page input is sent with Chrome's debugger protocol, which delivers it to the
//! page itself. Nothing here touches the operating system's keyboard or mouse.

use std::path::PathBuf;

pub mod ax;
pub mod client;
#[cfg(test)]
mod fake;
pub mod frame;
pub mod host;
pub mod hub;
pub mod plan;
pub mod policy;
pub mod protocol;
pub mod run;
mod saved;
pub mod tools;

/// Where the relay socket is: `$A11Y_AUTOPILOT_RELAY_SOCKET` if set, otherwise
/// `~/.cache/a11y-autopilot/relay.sock`.
pub fn socket_path() -> PathBuf {
    if let Some(p) = std::env::var_os("A11Y_AUTOPILOT_RELAY_SOCKET") {
        return PathBuf::from(p);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    home.join(".cache")
        .join("a11y-autopilot")
        .join("relay.sock")
}
