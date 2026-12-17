//! The browser relay's part of `install`, `uninstall` and `status`.
//!
//! Chrome starts a native messaging host only if a manifest names it, and it
//! only lets the extensions listed in that manifest talk to it. `install`
//! writes the manifest for this program and the extension id that is fixed by
//! `extension/manifest.json`. The extension itself is loaded by the user at
//! `chrome://extensions`: Chrome has no command line for that.

use std::ffi::OsString;
use std::fmt::Display;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::json;

use super::Command;
use crate::browser::client::{Client, RelayError, INSTALL_HINT};
use crate::browser::protocol::{extension_origin, EXTENSION_ID, HOST_NAME};
use crate::browser::socket_path;
use crate::cancel::CancelToken;

/// Where Chrome looks for native messaging host manifests on macOS.
fn macos_hosts_dir(home: &Path) -> PathBuf {
    home.join("Library/Application Support/Google/Chrome/NativeMessagingHosts")
}

/// Where Chrome looks on Linux. The XDG base directory specification says to
/// ignore a relative `XDG_CONFIG_HOME`.
fn linux_hosts_dir(xdg_config_home: Option<OsString>, home: Option<&Path>) -> Option<PathBuf> {
    let config = xdg_config_home
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home.map(|h| h.join(".config")))?;
    Some(config.join("google-chrome/NativeMessagingHosts"))
}

/// The directory the manifest goes to: `$A11Y_AUTOPILOT_NATIVE_HOSTS_DIR` if set
/// (another Chromium based browser, or a test profile), otherwise the one of
/// Chrome for this user.
fn hosts_dir() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("A11Y_AUTOPILOT_NATIVE_HOSTS_DIR").filter(|d| !d.is_empty())
    {
        return Ok(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let unknown = "cannot tell where Chrome looks for native messaging hosts: HOME is not set";
    if cfg!(target_os = "macos") {
        Ok(macos_hosts_dir(home.as_deref().ok_or(unknown)?))
    } else {
        linux_hosts_dir(std::env::var_os("XDG_CONFIG_HOME"), home.as_deref()).ok_or(unknown.into())
    }
}

fn manifest_path() -> Result<PathBuf, String> {
    Ok(hosts_dir()?.join(format!("{HOST_NAME}.json")))
}

/// The manifest of the host program at `exe`.
fn manifest_json(exe: &str) -> String {
    let manifest = json!({
        "name": HOST_NAME,
        "description": "a11y-autopilot browser relay",
        "path": exe,
        "type": "stdio",
        "allowed_origins": [extension_origin()],
    });
    let mut text = serde_json::to_string_pretty(&manifest).expect("a manifest is JSON");
    text.push('\n');
    text
}

fn current_exe() -> Result<String, String> {
    std::env::current_exe()
        .map_err(|e| format!("cannot find the path of this program: {e}"))?
        .into_os_string()
        .into_string()
        .map_err(|path| format!("the path of this program is not valid UTF-8: {path:?}"))
}

/// The `extension` directory of the repository this program was built in, if
/// it sits above the program (`target/release/a11y-autopilot`).
fn find_extension_dir(exe: &Path) -> Option<PathBuf> {
    exe.ancestors()
        .skip(1)
        .take(4)
        .map(|dir| dir.join("extension"))
        .find(|dir| dir.join("manifest.json").is_file())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    Created,
    Updated,
    Unchanged,
}

/// Makes the file at `path` hold `contents`, touching it only when it differs.
fn write_if_changed(path: &Path, contents: &str) -> io::Result<Change> {
    let existed = match fs::read(path) {
        Ok(current) if current == contents.as_bytes() => return Ok(Change::Unchanged),
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e),
    };
    let dir = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the manifest path has no directory",
        )
    })?;
    fs::create_dir_all(dir)?;
    // Write beside the target and rename, so that Chrome never reads half a file.
    let staging = dir.join(format!(".{HOST_NAME}.json.tmp"));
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
fn remove_file(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// One line of the report: a label and what it says.
fn report(label: &str, text: impl Display) {
    println!("  {label:<15} {text}");
}

/// Runs the browser relay's part of a setup command. Returns whether nothing it
/// checks is missing.
pub fn run(command: Command) -> bool {
    let outcome = match command {
        Command::Install => install(),
        Command::Uninstall => uninstall(),
        Command::Status => status(),
    };
    match outcome {
        Ok(ok) => ok,
        Err(message) => {
            eprintln!("a11y-autopilot: {message}");
            false
        }
    }
}

fn install() -> Result<bool, String> {
    let exe = current_exe()?;
    let path = manifest_path()?;
    let change = write_if_changed(&path, &manifest_json(&exe))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    report(
        "host manifest",
        format_args!(
            "{} ({})",
            path.display(),
            match change {
                Change::Created => "created",
                Change::Updated => "updated",
                Change::Unchanged => "already up to date",
            }
        ),
    );
    report("host program", &exe);
    report("extension id", EXTENSION_ID);
    match find_extension_dir(Path::new(&exe)) {
        Some(dir) => println!(
            "Next, load the extension once: open chrome://extensions in Chrome, switch on Developer mode, \
             choose \"Load unpacked\" and select {}.",
            dir.display()
        ),
        None => println!(
            "Next, load the extension once: open chrome://extensions in Chrome, switch on Developer mode, \
             choose \"Load unpacked\" and select the `extension` directory of the a11y-autopilot repository."
        ),
    }
    Ok(true)
}

fn uninstall() -> Result<bool, String> {
    let path = manifest_path()?;
    let removed =
        remove_file(&path).map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
    report(
        "host manifest",
        format_args!(
            "{} ({})",
            path.display(),
            if removed { "removed" } else { "not present" }
        ),
    );
    println!("The extension stays in Chrome until you remove it at chrome://extensions.");
    Ok(true)
}

/// Whether an extension is connected to the relay now, in words.
fn relay_state() -> String {
    match Client::new(socket_path()).connect(&CancelToken::new()) {
        Ok(conn) => {
            let extension = &conn.hello["extension"];
            let text = |key: &str| extension.get(key).and_then(|v| v.as_str()).unwrap_or("?");
            format!(
                "connected (extension {}, {})",
                text("version"),
                text("browser")
            )
        }
        Err(RelayError::Unavailable(message)) => {
            let reason = message
                .strip_suffix(&format!(". {INSTALL_HINT}"))
                .unwrap_or(&message);
            format!("not connected: {reason}")
        }
        Err(other) => format!("not connected: {other:?}"),
    }
}

fn status() -> Result<bool, String> {
    let exe = current_exe()?;
    let path = manifest_path()?;
    let expected = manifest_json(&exe);

    report("extension id", EXTENSION_ID);
    let in_place = match fs::read_to_string(&path) {
        Ok(text) if text == expected => {
            report(
                "host manifest",
                format_args!("{} (up to date)", path.display()),
            );
            true
        }
        Ok(text) => {
            let program = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|v| v.get("path").and_then(|p| p.as_str()).map(str::to_string))
                .unwrap_or_else(|| "no path".to_string());
            report(
                "host manifest",
                format_args!(
                    "{} (differs from what `a11y-autopilot install` writes for this program; it names {program})",
                    path.display()
                ),
            );
            false
        }
        Err(e) => {
            let why = if e.kind() == io::ErrorKind::NotFound {
                "missing".to_string()
            } else {
                format!("unreadable: {e}")
            };
            report("host manifest", format_args!("{why} ({})", path.display()));
            false
        }
    };
    report("relay", relay_state());
    if in_place {
        println!("ready: Chrome can start the relay host. The extension connects when Chrome runs with it loaded.");
    } else {
        println!("not ready: run `a11y-autopilot install`.");
    }
    Ok(in_place)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_manifest_lets_exactly_one_extension_start_this_program() {
        let text = manifest_json("/opt/tools/a11y-autopilot");
        assert!(text.ends_with('\n'));
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["name"], "io.github.zerodice0.a11y_autopilot");
        assert_eq!(v["path"], "/opt/tools/a11y-autopilot");
        assert_eq!(v["type"], "stdio");
        assert_eq!(
            v["allowed_origins"],
            json!(["chrome-extension://djdflgmklcdpbbdgelhnkmjdncnpkfcb/"])
        );
    }

    #[test]
    fn chrome_reads_manifests_from_its_profile_directory() {
        assert_eq!(
            macos_hosts_dir(Path::new("/Users/me")),
            PathBuf::from(
                "/Users/me/Library/Application Support/Google/Chrome/NativeMessagingHosts"
            )
        );
        let os = |s: &str| Some(OsString::from(s));
        assert_eq!(
            linux_hosts_dir(None, Some(Path::new("/home/me"))),
            Some(PathBuf::from(
                "/home/me/.config/google-chrome/NativeMessagingHosts"
            ))
        );
        assert_eq!(
            linux_hosts_dir(os("/cfg"), Some(Path::new("/home/me"))),
            Some(PathBuf::from("/cfg/google-chrome/NativeMessagingHosts"))
        );
        // A relative XDG_CONFIG_HOME is ignored.
        assert_eq!(
            linux_hosts_dir(os("rel"), Some(Path::new("/home/me"))),
            Some(PathBuf::from(
                "/home/me/.config/google-chrome/NativeMessagingHosts"
            ))
        );
        assert_eq!(linux_hosts_dir(None, None), None);
    }

    #[test]
    fn installing_twice_changes_nothing_and_uninstalling_twice_is_harmless() {
        let dir = std::env::temp_dir().join(format!("a11y-nm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("hosts/io.example.json");
        let manifest = manifest_json("/opt/tools/a11y-autopilot");

        // The directory does not exist yet.
        assert_eq!(write_if_changed(&path, &manifest).unwrap(), Change::Created);
        assert_eq!(
            write_if_changed(&path, &manifest).unwrap(),
            Change::Unchanged
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), manifest);

        // Installing from another location rewrites the manifest in place.
        let moved = manifest_json("/usr/local/bin/a11y-autopilot");
        assert_eq!(write_if_changed(&path, &moved).unwrap(), Change::Updated);
        assert_eq!(fs::read_to_string(&path).unwrap(), moved);
        let files: Vec<_> = fs::read_dir(path.parent().unwrap()).unwrap().collect();
        assert_eq!(files.len(), 1, "no staging file is left behind");

        assert!(remove_file(&path).unwrap());
        assert!(!remove_file(&path).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_extension_directory_is_found_above_the_built_program() {
        let root = std::env::temp_dir().join(format!("a11y-ext-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("extension")).unwrap();
        fs::create_dir_all(root.join("target/release")).unwrap();
        fs::write(root.join("extension/manifest.json"), "{}").unwrap();
        assert_eq!(
            find_extension_dir(&root.join("target/release/a11y-autopilot")),
            Some(root.join("extension"))
        );
        assert_eq!(
            find_extension_dir(Path::new("/usr/local/bin/a11y-autopilot")),
            None
        );
        let _ = fs::remove_dir_all(&root);
    }
}
