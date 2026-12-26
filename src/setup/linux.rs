//! `install`, `uninstall` and `status` on Linux.
//!
//! xdg-desktop-portal identifies a program by its application id. These
//! commands give the server one ([`APP_ID`]): a desktop entry of that name,
//! which the portal insists on before it accepts the id, and a stored
//! permission that lets the id take screenshots without asking anyone.

use std::ffi::OsString;
use std::fmt::Display;
use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use async_io::Timer;
use futures_lite::future::{block_on, or};
use zbus::Connection;

use super::Command;
use crate::backend::linux::permission_store::{self, Access};
use crate::backend::linux::portal::{self, Registration};
use crate::backend::linux::{check_accessibility_bus, APP_ID};

/// How long one D-Bus exchange may take before the command gives up on it.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// Added to a portal call that got no answer: while a confirmation prompt waits
/// for the user, the portal does not answer anyone.
const PORTAL_STUCK: &str =
    " (the portal may be waiting for an answer to a confirmation prompt, or be stuck; \
     `systemctl --user restart xdg-desktop-portal` starts it afresh)";

pub fn run(command: Command, allow_input: bool) -> ExitCode {
    let outcome = match command {
        Command::Install => install(allow_input),
        Command::Uninstall => uninstall(),
        Command::Status => status(),
    };
    match outcome {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(message) => {
            eprintln!("a11y-autopilot: {message}");
            ExitCode::FAILURE
        }
    }
}

/// One line of the report: a label and what it says.
fn report(label: &str, text: impl Display) {
    println!("{label:<15} {text}");
}

/// Runs a D-Bus exchange to completion, but for no longer than [`CALL_TIMEOUT`]:
/// a portal that is stuck must not hang the command. `on_timeout` is appended
/// to the message when nobody answered.
fn timed<T>(
    what: &str,
    on_timeout: &str,
    exchange: impl Future<Output = zbus::Result<T>>,
) -> Result<T, String> {
    block_on(or(
        async { exchange.await.map_err(|e| format!("{what}: {e}")) },
        async {
            Timer::after(CALL_TIMEOUT).await;
            Err(format!(
                "{what}: no answer within {} s{on_timeout}",
                CALL_TIMEOUT.as_secs()
            ))
        },
    ))
}

fn connect() -> Result<Connection, String> {
    timed(
        "connecting to the D-Bus session bus",
        "",
        Connection::session(),
    )
}

/// Asks the portal to accept [`APP_ID`] for this connection.
fn register(conn: &Connection) -> Result<Registration, String> {
    timed(
        "registering with the portal",
        PORTAL_STUCK,
        portal::register_app_id(conn),
    )
}

fn describe_registration(registration: &Result<Registration, String>) -> String {
    match registration {
        Ok(Registration::Registered) => "accepts the application id".to_string(),
        Ok(Registration::Unavailable) => {
            "has no Registry interface (an older xdg-desktop-portal); this server skips registration"
                .to_string()
        }
        Ok(Registration::Refused(reason)) => format!("refuses the application id: {reason}"),
        Err(e) => e.clone(),
    }
}

/// The user data directory the portal reads desktop entries from.
fn data_home_from(xdg_data_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    // The XDG base directory specification says to ignore a relative value.
    let absolute = |value: Option<OsString>| value.map(PathBuf::from).filter(|p| p.is_absolute());
    absolute(xdg_data_home).or_else(|| absolute(home).map(|h| h.join(".local/share")))
}

fn desktop_entry_path() -> Result<PathBuf, String> {
    let data_home = data_home_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
        .ok_or("cannot tell where desktop entries go: XDG_DATA_HOME and HOME are both unset")?;
    Ok(data_home
        .join("applications")
        .join(format!("{APP_ID}.desktop")))
}

/// Path of this program, as the desktop entry will launch it.
fn current_exe() -> Result<String, String> {
    std::env::current_exe()
        .map_err(|e| format!("cannot find the path of this program: {e}"))?
        .into_os_string()
        .into_string()
        .map_err(|path| format!("the path of this program is not valid UTF-8: {path:?}"))
}

/// Quotes a program path for the `Exec` key of a desktop entry (Desktop Entry
/// Specification, "The Exec key").
fn exec_value(program: &str) -> Result<String, String> {
    if program.contains(['\n', '\r']) {
        return Err(
            "the path of this program contains a line break, which a desktop entry cannot hold"
                .to_string(),
        );
    }
    const RESERVED: [char; 18] = [
        ' ', '\t', '"', '\'', '\\', '>', '<', '~', '|', '&', ';', '$', '*', '?', '#', '(', ')', '`',
    ];
    if !program.contains(RESERVED) {
        return Ok(program.to_string());
    }
    // A quoted argument puts a backslash before `"`, `` ` ``, `$` and `\`, and the
    // file format then doubles every backslash of the value, so a literal backslash
    // ends up as four.
    let mut quoted = String::from('"');
    for c in program.chars() {
        match c {
            '"' | '`' | '$' => {
                quoted.push_str("\\\\");
                quoted.push(c);
            }
            '\\' => quoted.push_str("\\\\\\\\"),
            _ => quoted.push(c),
        }
    }
    quoted.push('"');
    Ok(quoted)
}

/// The desktop entry for the program at `exe`. The portal accepts the
/// application id only if an entry of that name exists and its `Exec` program
/// exists too.
fn desktop_entry(exe: &str) -> Result<String, String> {
    let exec = exec_value(exe)?;
    Ok(format!(
        "[Desktop Entry]\n\
         # Written by `a11y-autopilot install`; `a11y-autopilot uninstall` removes it.\n\
         # xdg-desktop-portal needs a desktop entry to accept the application id of this server.\n\
         Type=Application\n\
         Name=a11y-autopilot\n\
         Comment=MCP server that operates desktop applications through accessibility APIs\n\
         Exec={exec}\n\
         Terminal=false\n\
         NoDisplay=true\n\
         X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2\n"
    ))
}

pub(crate) fn private_portal_entry(data: &Path) -> Result<(), String> {
    let path = data.join("applications").join(format!("{APP_ID}.desktop"));
    write_desktop_entry(&path, &desktop_entry(&current_exe()?)?)
        .map(|_| ())
        .map_err(|e| format!("cannot write the private portal desktop entry: {e}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    Created,
    Updated,
    Unchanged,
}

/// Makes the file at `path` hold `contents`, touching it only when it differs.
fn write_desktop_entry(path: &Path, contents: &str) -> io::Result<Change> {
    let existed = match fs::read(path) {
        Ok(current) if current == contents.as_bytes() => return Ok(Change::Unchanged),
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e),
    };
    let dir = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the desktop entry path has no directory",
        )
    })?;
    fs::create_dir_all(dir)?;
    // Write beside the target and rename, so the portal never reads half a file.
    let staging = dir.join(format!(".{APP_ID}.desktop.tmp"));
    fs::write(&staging, contents)?;
    if let Err(e) = fs::rename(&staging, path) {
        let _ = fs::remove_file(&staging);
        return Err(e);
    }
    Ok(if existed {
        Change::Updated
    } else {
        Change::Created
    })
}

/// Deletes the file at `path`; `false` when there was none.
fn remove_desktop_entry(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn describe_access(access: &Access) -> String {
    let meaning = match access {
        Access::Allowed => "screenshots allowed without asking",
        Access::Denied => "screenshots refused",
        Access::Ask => "the desktop asks every time",
        Access::Unset => return "none stored; the desktop asks the user".to_string(),
        Access::Other(_) => "not a value this program knows",
    };
    format!("{} ({meaning})", access.stored_value().unwrap_or_default())
}

/// Said when the portal refuses the application id although the desktop entry
/// exists.
const REFUSED_DESPITE_ENTRY: &str =
    "The portal needs the program named in the Exec line of the entry to exist, and it reads \
     desktop entries only from the data directories of its own environment.";

fn install(allow_input: bool) -> Result<bool, String> {
    let exe = current_exe()?;
    let contents = desktop_entry(&exe)?;
    let path = desktop_entry_path()?;
    // Connect first: with no session bus the permission cannot be stored, and
    // then nothing should be left half done.
    let conn = connect()?;

    let change = write_desktop_entry(&path, &contents)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    let verb = match change {
        Change::Created => "created",
        Change::Updated => "updated",
        Change::Unchanged => "already up to date",
    };
    report("desktop entry", format_args!("{} ({verb})", path.display()));

    timed(
        "storing the screenshot permission",
        "",
        permission_store::allow(&conn, APP_ID),
    )?;
    report(
        "permission",
        format_args!("screenshots allowed for {APP_ID}"),
    );

    if allow_input {
        timed(
            "storing the KDE remote desktop permission",
            "",
            permission_store::allow_input(&conn, APP_ID),
        )?;
        report(
            "input",
            "KDE keyboard and pointer control allowed without asking",
        );
    } else {
        report(
            "input",
            "no new grant; approve the desktop prompt on first use",
        );
    }

    // The portal has the last word on whether it accepts the id.
    let registration = register(&conn);
    report("portal", describe_registration(&registration));
    match registration {
        Ok(Registration::Registered) => {
            println!("Screenshots no longer need a confirmation prompt.");
            Ok(true)
        }
        // Nothing to register with, so nothing more to do.
        Ok(Registration::Unavailable) => Ok(true),
        Ok(Registration::Refused(_)) => {
            println!("{REFUSED_DESPITE_ENTRY}");
            Ok(false)
        }
        Err(_) => Ok(false),
    }
}

fn uninstall() -> Result<bool, String> {
    let path = desktop_entry_path()?;
    // Connect first so that a missing session bus leaves everything as it was.
    let conn = connect()?;

    let removed = remove_desktop_entry(&path)
        .map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
    report(
        "desktop entry",
        format_args!(
            "{} ({})",
            path.display(),
            if removed { "removed" } else { "not present" }
        ),
    );

    let stored = timed(
        "reading the stored permission",
        "",
        permission_store::access(&conn, APP_ID),
    )?;
    if stored == Access::Unset {
        report("permission", "none stored");
    } else {
        timed(
            "removing the stored permission",
            "",
            permission_store::forget(&conn, APP_ID),
        )?;
        report(
            "permission",
            format_args!(
                "removed (it was {})",
                stored.stored_value().unwrap_or_default()
            ),
        );
    }
    timed(
        "removing the KDE remote desktop permission",
        "",
        permission_store::forget_input(&conn, APP_ID),
    )?;
    portal::forget_input_token()?;
    report(
        "input",
        "KDE input permission and local restore token removed",
    );
    Ok(true)
}

fn status() -> Result<bool, String> {
    let exe = current_exe()?;
    let expected = desktop_entry(&exe)?;
    let path = desktop_entry_path()?;

    report("application id", APP_ID);
    let entry_present = match fs::read_to_string(&path) {
        Ok(text) if text == expected => {
            report(
                "desktop entry",
                format_args!("{} (up to date)", path.display()),
            );
            true
        }
        Ok(text) => {
            let exec = text
                .lines()
                .find(|l| l.starts_with("Exec="))
                .unwrap_or("no Exec line");
            report(
                "desktop entry",
                format_args!(
                    "{} (differs from what `a11y-autopilot install` writes for this program; it has {exec})",
                    path.display()
                ),
            );
            true
        }
        Err(e) => {
            let why = if e.kind() == io::ErrorKind::NotFound {
                "missing".to_string()
            } else {
                format!("unreadable: {e}")
            };
            report("desktop entry", format_args!("{why} ({})", path.display()));
            false
        }
    };

    let conn = match connect() {
        Ok(conn) => conn,
        Err(e) => {
            report("accessibility bus", format_args!("not ready: {e}"));
            println!("not ready: the stored permission and the portal could not be checked.");
            return Ok(false);
        }
    };
    let accessibility_ready = match block_on(check_accessibility_bus(&conn)) {
        Ok(()) => {
            report("accessibility bus", "ready");
            true
        }
        Err(e) => {
            report("accessibility bus", format_args!("not ready: {}", e.message));
            false
        }
    };
    let access = timed(
        "reading the stored permission",
        "",
        permission_store::access(&conn, APP_ID),
    );
    match &access {
        Ok(access) => report("permission", describe_access(access)),
        Err(e) => report("permission", e),
    }
    match timed(
        "reading the KDE remote desktop permission",
        "",
        permission_store::input_access(&conn, APP_ID),
    ) {
        Ok(Access::Allowed) => report(
            "input",
            "KDE keyboard and pointer control allowed without asking",
        ),
        Ok(_) => report("input", "not pre-authorized; the desktop may ask the user"),
        Err(e) => report("input", e),
    }
    let registration = register(&conn);
    report("portal", describe_registration(&registration));

    let screenshots_ready = match &registration {
        // Nothing to register with: the setup has no effect on this portal.
        Ok(Registration::Unavailable) => true,
        Ok(Registration::Registered) => entry_present && access == Ok(Access::Allowed),
        _ => false,
    };
    if !screenshots_ready {
        if entry_present && matches!(registration, Ok(Registration::Refused(_))) {
            println!("{REFUSED_DESPITE_ENTRY}");
        }
        println!("not ready: run `a11y-autopilot install`.");
    } else if accessibility_ready {
        println!("ready: screenshots need no confirmation prompt.");
    }
    Ok(screenshots_ready && accessibility_ready)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_desktop_entry_hides_itself_and_runs_this_program() {
        let entry = desktop_entry("/opt/tools/a11y-autopilot").unwrap();
        let lines: Vec<&str> = entry.lines().collect();
        assert_eq!(lines[0], "[Desktop Entry]");
        for wanted in [
            "Type=Application",
            "Exec=/opt/tools/a11y-autopilot",
            "NoDisplay=true",
        ] {
            assert!(lines.contains(&wanted), "{wanted} missing in\n{entry}");
        }
        assert!(entry.ends_with('\n'));
    }

    #[test]
    fn exec_paths_are_quoted_the_way_the_desktop_entry_format_demands() {
        assert_eq!(exec_value("/usr/bin/tool").unwrap(), "/usr/bin/tool");
        assert_eq!(
            exec_value("/home/me/My Tools/tool").unwrap(),
            "\"/home/me/My Tools/tool\""
        );
        // `$` needs a backslash when quoted, and the file format doubles it.
        assert_eq!(exec_value("/opt/$x/tool").unwrap(), "\"/opt/\\\\$x/tool\"");
        // A literal backslash is four backslashes in the file.
        assert_eq!(exec_value("/opt/a\\b").unwrap(), "\"/opt/a\\\\\\\\b\"");
        assert!(exec_value("/opt/a\nb").is_err());
    }

    #[test]
    fn a_relative_data_home_is_ignored() {
        let os = |s: &str| Some(OsString::from(s));
        assert_eq!(
            data_home_from(os("/data"), os("/home/me")),
            Some(PathBuf::from("/data"))
        );
        assert_eq!(
            data_home_from(os("relative/dir"), os("/home/me")),
            Some(PathBuf::from("/home/me/.local/share"))
        );
        assert_eq!(
            data_home_from(os(""), os("/home/me")),
            Some(PathBuf::from("/home/me/.local/share"))
        );
        assert_eq!(data_home_from(None, None), None);
    }

    #[test]
    fn installing_twice_changes_nothing_and_uninstalling_twice_is_harmless() {
        let dir = std::env::temp_dir().join(format!("a11y-autopilot-setup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("share/applications/app.desktop");
        let entry = desktop_entry("/opt/tools/a11y-autopilot").unwrap();

        // The applications directory does not exist yet.
        assert_eq!(write_desktop_entry(&path, &entry).unwrap(), Change::Created);
        assert_eq!(
            write_desktop_entry(&path, &entry).unwrap(),
            Change::Unchanged
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), entry);

        // Installing from another location rewrites the entry in place.
        let moved = desktop_entry("/usr/local/bin/a11y-autopilot").unwrap();
        assert_eq!(write_desktop_entry(&path, &moved).unwrap(), Change::Updated);
        assert_eq!(fs::read_to_string(&path).unwrap(), moved);
        let files: Vec<_> = fs::read_dir(path.parent().unwrap()).unwrap().collect();
        assert_eq!(files.len(), 1, "no staging file is left behind");

        assert!(remove_desktop_entry(&path).unwrap());
        assert!(!remove_desktop_entry(&path).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }
}
