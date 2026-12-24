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
//!
//! On both platforms the same commands also manage the browser relay's native
//! messaging host manifest, which tells Chrome it may start this program for the
//! a11y-autopilot extension.

use std::process::ExitCode;

mod browser;
#[cfg(target_os = "linux")]
pub(crate) mod java;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::private_portal_entry;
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
pub fn run(command: Command, allow_input: bool) -> ExitCode {
    let desktop = run_desktop(command, allow_input);
    println!();
    println!("Browser relay (Chrome extension):");
    let relay = browser::run(command);
    // The browser relay is optional, so `status` reports on it without failing for it;
    // the exit status of `status` stays about the desktop permissions. `install` and
    // `uninstall` do fail when they cannot do their part of the work.
    let relay_ok = relay || command == Command::Status;
    #[cfg(target_os = "linux")]
    let java_ok = command == Command::Install || java::run(command, false) == ExitCode::SUCCESS;
    #[cfg(not(target_os = "linux"))]
    let java_ok = true;
    if desktop == ExitCode::SUCCESS && relay_ok && java_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Manage only Linux's optional Swing/AWT bridge, without touching desktop or Chrome setup.
#[cfg(target_os = "linux")]
pub fn run_java(command: Command, all_apps: bool) -> ExitCode {
    java::run(command, all_apps)
}

fn run_desktop(command: Command, _allow_input: bool) -> ExitCode {
    #[cfg(target_os = "linux")]
    {
        linux::run(command, _allow_input)
    }
    #[cfg(target_os = "macos")]
    {
        macos::run(command)
    }
}
