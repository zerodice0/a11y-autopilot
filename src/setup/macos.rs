//! `install`, `uninstall` and `status` on macOS.
//!
//! macOS grants privacy permissions to the app that launched a process, and a
//! process cannot grant them to itself. So there is nothing to install: these
//! commands check what this process inherited and say where the missing
//! permissions go. They never trigger a permission prompt.

use std::process::ExitCode;

use super::Command;
use crate::backend::macos::permissions;

pub fn run(command: Command) -> ExitCode {
    match command {
        Command::Install | Command::Status => report(),
        Command::Uninstall => {
            println!(
                "Nothing to remove: on macOS the permissions belong to the app that launches this \
                 server and are managed in System Settings > Privacy & Security."
            );
            ExitCode::SUCCESS
        }
    }
}

fn report() -> ExitCode {
    let launcher = launching_app();
    match &launcher {
        Some(app) => {
            println!("Permissions inherited from the app that launched this process ({app}):")
        }
        None => println!("Permissions inherited from the app that launched this process:"),
    }
    let permissions = permissions();
    for permission in &permissions {
        println!(
            "  {:<8} {}: needed for {}",
            if permission.granted {
                "granted"
            } else {
                "missing"
            },
            permission.name,
            permission.needed_for
        );
    }

    let missing: Vec<&str> = permissions
        .iter()
        .filter(|p| !p.granted)
        .map(|p| p.name)
        .collect();
    if missing.is_empty() {
        return ExitCode::SUCCESS;
    }
    println!();
    println!(
        "To grant {}, open System Settings > Privacy & Security, choose the permission and switch on {}. \
         macOS may ask you to quit and reopen that app before the permission applies; then run \
         `a11y-autopilot status` again from it.",
        if missing.len() == 1 { "the missing permission" } else { "the missing permissions" },
        launcher.as_deref().unwrap_or("the app that launched this process (the terminal or the application that runs your MCP client)"),
    );
    ExitCode::FAILURE
}

/// Name of the app that launched this process: the first one up the chain of
/// parent processes that lives in an app bundle. macOS attributes the
/// permissions of a process to that app as a rule.
fn launching_app() -> Option<String> {
    // SAFETY: plain query with no arguments.
    let mut pid = unsafe { libc::getppid() };
    for _ in 0..32 {
        if pid <= 1 {
            return None;
        }
        if let Some(name) = executable_path(pid)
            .as_deref()
            .and_then(app_name)
            .map(str::to_string)
        {
            return Some(name);
        }
        pid = parent_pid(pid)?;
    }
    None
}

/// `Ghostty` for `/Applications/Ghostty.app/Contents/MacOS/ghostty`. The
/// outermost bundle wins: a helper app inside another app belongs to it.
fn app_name(executable: &str) -> Option<&str> {
    let end = executable.find(".app/")?;
    let start = executable[..end].rfind('/').map_or(0, |slash| slash + 1);
    Some(&executable[start..end]).filter(|name| !name.is_empty())
}

fn executable_path(pid: i32) -> Option<String> {
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer is as long as the length passed.
    let length =
        unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    if length <= 0 {
        return None;
    }
    buffer.truncate(length as usize);
    String::from_utf8(buffer).ok()
}

/// The parent of a process. The short flavor of the BSD info is the one that
/// the system also answers for processes of other users, such as `login`, which
/// sits between a terminal and its shell.
fn parent_pid(pid: i32) -> Option<i32> {
    // SAFETY: a zeroed plain-old-data struct; the call fills at most `size` bytes of it.
    let mut info: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdshortinfo>() as libc::c_int;
    let filled = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            std::ptr::addr_of_mut!(info).cast(),
            size,
        )
    };
    (filled == size).then_some(info.pbsi_ppid as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_app_is_the_outermost_bundle_of_the_executable() {
        assert_eq!(
            app_name("/System/Applications/Utilities/Terminal.app/Contents/MacOS/Terminal"),
            Some("Terminal")
        );
        // A helper app inside another app belongs to the outer one.
        assert_eq!(
            app_name("/Applications/Visual Studio Code.app/Contents/Frameworks/Code Helper (Renderer).app/Contents/MacOS/Code Helper (Renderer)"),
            Some("Visual Studio Code")
        );
        assert_eq!(app_name("/opt/homebrew/bin/zsh"), None);
        assert_eq!(app_name("/Users/me/.app/tool"), None);
    }
}
