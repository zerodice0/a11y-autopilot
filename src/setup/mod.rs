//! One-time setup commands: `install`, `uninstall` and `status`.
//!
//! The server needs no installation to run. What these commands manage is the
//! relationship between the server and the permission system of the desktop:
//!
//! * Linux: xdg-desktop-portal asks the user before it lets an unidentified
//!   program take a screenshot, and nobody is there to answer when an MCP
//!   client drives the server. `install` gives the server an application id
//!   (a desktop entry) and records the screenshot permission for that id, so
//!   the desktop has nothing left to ask.
//! * macOS: permissions belong to the app that launched the server, such as a
//!   terminal, and only the user can grant them in System Settings. The commands
//!   report what this process inherited and where the missing ones go.

use std::process::ExitCode;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Install,
    Uninstall,
    Status,
}

/// Runs a setup command and returns the process exit status: success when the
/// command finished and nothing it checks is missing.
pub fn run(command: Command) -> ExitCode {
    #[cfg(target_os = "linux")]
    {
        linux::run(command)
    }
    #[cfg(target_os = "macos")]
    {
        macos::run(command)
    }
}
