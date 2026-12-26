//! XDG desktop entry discovery and detached application launch.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use zbus::address::transport::{Transport, UnixSocket};
use zbus::blocking::connection::Builder;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, Value};

use super::{noctalia::Noctalia, process_names, wake::JavaLaunch};
use crate::backend::x11_logic::{session_kind, SessionKind};
use crate::backend::{
    AppInfo, BackendError, BackendResult, ErrorKind, InstalledApp, OpenRequest, Opened,
};
use crate::safety;

struct Entry {
    app: InstalledApp,
    exec: Vec<String>,
    icon: Option<String>,
    directory: Option<String>,
    dbus: bool,
    chromium: bool,
}

fn home_path(env_key: &str, default: &str) -> Option<PathBuf> {
    env::var_os(env_key)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(default))
        })
}

fn xdg_paths(home: (&str, &str), dirs: (&str, &str)) -> Vec<PathBuf> {
    let paths = env::var_os(dirs.0)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| dirs.1.into());
    home_path(home.0, home.1)
        .into_iter()
        .chain(env::split_paths(&paths).filter(|p| p.is_absolute()))
        .collect()
}

fn data_dirs() -> Vec<PathBuf> {
    xdg_paths(
        ("XDG_DATA_HOME", ".local/share"),
        ("XDG_DATA_DIRS", "/usr/local/share:/usr/share"),
    )
}

fn config_dirs() -> Vec<PathBuf> {
    xdg_paths(
        ("XDG_CONFIG_HOME", ".config"),
        ("XDG_CONFIG_DIRS", "/etc/xdg"),
    )
}

fn desktops() -> Vec<String> {
    env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn group<'a>(contents: &'a str, name: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> + 'a {
    contents
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .skip_while(move |line| {
            line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) != Some(name)
        })
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            Some((key.trim_end(), value))
        })
}

fn unescape(value: &str) -> Option<String> {
    let mut result = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        result.push(if c == '\\' {
            match chars.next()? {
                '\\' => '\\',
                's' => ' ',
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                ';' => ';',
                _ => return None,
            }
        } else {
            c
        });
    }
    Some(result)
}

fn parse_exec(value: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut arg = String::new();
    let mut started = false;
    let mut quoted = false;
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            '\\' => {
                let next = chars.next()?;
                if quoted && !matches!(next, '"' | '\\' | '$' | '`') {
                    arg.push('\\');
                }
                arg.push(next);
                started = true;
            }
            c if c.is_ascii_whitespace() && !quoted => {
                if started {
                    args.push(std::mem::take(&mut arg));
                    started = false;
                }
            }
            c => {
                arg.push(c);
                started = true;
            }
        }
    }
    if quoted {
        return None;
    }
    if started {
        args.push(arg);
    }
    (!args.first()?.is_empty()).then_some(args)
}

fn executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn resolve_program(program: &str) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.is_absolute() {
        return executable(path).then(|| path.to_owned());
    }
    if program.contains('/') || program.is_empty() {
        return None;
    }
    env::split_paths(&env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|path| executable(path))
}

fn program_index(args: &[String]) -> Option<usize> {
    if Path::new(args.first()?).file_name() != Some(OsStr::new("env")) {
        return Some(0);
    }
    // Desktop entries often prefix the executable with env assignments. Match its real executable.
    let mut idx = 1;
    while let Some(arg) = args.get(idx) {
        match arg.as_str() {
            "--" => return (idx + 1 < args.len()).then_some(idx + 1),
            "-u" | "--unset" | "-C" | "--chdir" => idx += 2,
            "-i" | "--ignore-environment" | "-" => idx += 1,
            arg if arg.starts_with("--unset=") || arg.starts_with("--chdir=") => idx += 1,
            arg if !arg.starts_with('-') && arg.contains('=') => idx += 1,
            arg if !arg.starts_with('-') => return Some(idx),
            _ => return None,
        }
    }
    None
}

fn electron_binary(name: &str) -> bool {
    name.strip_prefix("electron").is_some_and(|suffix| {
        suffix
            .bytes()
            .all(|c| c.is_ascii_digit() || c == b'-' || c == b'.')
    })
}

fn chromium_files(path: &Path) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    if dir == Path::new("/usr/bin") || dir == Path::new("/bin") {
        return false;
    }
    [
        "chrome_100_percent.pak",
        "chrome_200_percent.pak",
        "resources.pak",
        "resources/app.asar",
        "app.asar",
    ]
    .iter()
    .any(|f| dir.join(f).is_file())
        || fs::read_dir(dir).is_ok_and(|files| {
            files.filter_map(Result::ok).any(|entry| {
                entry.file_name().to_str().is_some_and(electron_binary) && executable(&entry.path())
            })
        })
}

fn script_exec(path: &Path) -> Option<Vec<String>> {
    // Only inspect small shell wrappers, not binaries or arbitrary application data.
    if path.metadata().ok()?.len() > 32 * 1024 {
        return None;
    }
    let contents = fs::read_to_string(path).ok()?;
    if !contents.starts_with("#!") {
        return None;
    }
    let mut variables = BTreeMap::new();
    for line in contents.lines().map(str::trim_start) {
        if let Some((key, value)) = line.split_once('=') {
            if !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                if let Some(literal) =
                    parse_exec(value).and_then(|mut args| (args.len() == 1).then(|| args.remove(0)))
                {
                    if !literal.contains(['$', '`']) {
                        variables.insert(key, literal);
                    }
                }
            }
        }
        if let Some(command) = line.strip_prefix("exec ") {
            let mut args = parse_exec(command.trim_start())?;
            if !args.iter().any(|arg| arg == "$@" || arg == "${@}") {
                continue;
            }
            let idx = program_index(&args)?;
            // Arch's electron launcher uses /usr/lib/${name}/electron. Resolve
            // literal variables, never evaluate shell expressions in an entry.
            for (key, value) in &variables {
                args[idx] = args[idx].replace(&format!("${{{key}}}"), value);
            }
            if let Some(suffix) = args[idx]
                .strip_prefix("$HERE/")
                .or_else(|| args[idx].strip_prefix("${HERE}/"))
            {
                args[idx] = path.parent()?.join(suffix).to_str()?.to_string();
            }
            return Some(args);
        }
    }
    None
}

fn chromium(args: &[String]) -> bool {
    let Some(program) = program_index(args).and_then(|i| resolve_program(&args[i])) else {
        return false;
    };
    let mut path = fs::canonicalize(&program).unwrap_or(program);
    for _ in 0..4 {
        if let Some(wrapper) = script_exec(&path) {
            let next = program_index(&wrapper).and_then(|i| resolve_program(&wrapper[i]));
            if let Some(next) = next {
                path = fs::canonicalize(&next).unwrap_or(next);
                continue;
            }
            return chromium_files(&path);
        }
        // A wrapper that drops its arguments must not receive a flag it cannot forward.
        let is_script = fs::File::open(&path)
            .ok()
            .and_then(|mut file| {
                use std::io::Read;
                let mut magic = [0; 2];
                file.read_exact(&mut magic).ok().map(|()| magic == *b"#!")
            })
            .unwrap_or(false);
        return !is_script && chromium_files(&path);
    }
    false
}

fn java_launcher(path: &str) -> bool {
    matches!(
        Path::new(path).file_name().and_then(OsStr::to_str),
        Some("java" | "jconsole")
    )
}

pub(crate) fn shares_java_launch_group(launcher: u32, candidate: &AppInfo) -> bool {
    let (Ok(launcher), Ok(pid)) = (i32::try_from(launcher), i32::try_from(candidate.pid)) else {
        return false;
    };
    if launcher <= 1 || pid <= 1 || !java_launcher(&candidate.process) {
        return false;
    }
    // Detached JVMs can outlive their shell launcher but still belong to the
    // private group assigned at spawn. Group IDs are not reused while it exists.
    unsafe { libc::getpgid(pid) == launcher && libc::getsid(pid) == libc::getsid(0) }
}

fn java_script(path: &Path, depth: u8) -> bool {
    if depth == 0
        || !path
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= 32 * 1024)
    {
        return false;
    }
    let Ok(script) = fs::read_to_string(path) else {
        return false;
    };
    let Some(shebang) = script.lines().next().and_then(|s| s.strip_prefix("#!")) else {
        return false;
    };
    if !shebang.split_whitespace().any(|word| {
        matches!(
            Path::new(word).file_name().and_then(OsStr::to_str),
            Some("sh" | "bash" | "dash" | "ksh" | "zsh")
        )
    }) {
        return false;
    }

    let mut java_variables = HashSet::new();
    for line in script.lines().map(str::trim) {
        if line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            if !key.is_empty()
                && key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                && java_launcher(value.trim_matches(['"', '\'']))
            {
                java_variables.insert(key);
            }
        }
        let Some(args) = parse_exec(line) else {
            continue;
        };
        let args = if matches!(args.first().map(String::as_str), Some("exec" | "nohup")) {
            &args[1..]
        } else {
            &args
        };
        let Some(command) = program_index(args).and_then(|i| args.get(i)) else {
            continue;
        };
        let command = command.trim_matches('\'');
        let variable = command
            .strip_prefix("${")
            .and_then(|var| var.strip_suffix('}'))
            .or_else(|| command.strip_prefix('$'));
        if java_launcher(command) || variable.is_some_and(|var| java_variables.contains(var)) {
            return true;
        }
        // Follow literal shell wrapper paths and the script-relative form used by
        // Ghidra. Never evaluate a command substitution or execute a probe.
        let relative = ["${SCRIPT_DIR}/", "$SCRIPT_DIR/", "${HERE}/", "$HERE/"]
            .iter()
            .find_map(|prefix| command.strip_prefix(prefix));
        let target = match relative {
            Some(relative) if !relative.contains(['$', '`']) => {
                path.parent().map(|p| p.join(relative))
            }
            _ if !command.contains(['$', '`']) => resolve_program(command),
            _ => None,
        };
        if let Some(target) = target.and_then(|p| p.canonicalize().ok()) {
            if target != path && java_script(&target, depth - 1) {
                return true;
            }
        }
    }
    false
}

fn java_app(args: &[String]) -> bool {
    program_index(args).is_some_and(|i| {
        let path = &args[i];
        java_launcher(path)
            || resolve_program(path)
                .and_then(|p| p.canonicalize().ok())
                .is_some_and(|p| p.to_str().is_some_and(java_launcher) || java_script(&p, 4))
    })
}

fn java_command_args(command: &mut Command, args: &[String], java: &JavaLaunch) {
    let index = program_index(args).unwrap_or(0);
    if index == 0 {
        command
            .envs(java.environment(|key| env::var_os(key)))
            .args(&args[1..]);
        return;
    }
    // `env` can clear or replace inherited values. Merge with the environment
    // that the inner executable actually receives, not the MCP server's.
    let overrides = java.environment(|key| {
        let mut value = env::var_os(key);
        let mut args = args[1..index].iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "-i" | "--ignore-environment" | "-" => value = None,
                "-u" | "--unset" if args.next().is_some_and(|name| name == key) => value = None,
                "-u" | "--unset" => (),
                "-C" | "--chdir" => {
                    args.next();
                }
                s if s.strip_prefix("--unset=") == Some(key) => value = None,
                s => {
                    if let Some((name, assigned)) = s.split_once('=') {
                        if key == name {
                            value = Some(assigned.into());
                        }
                    }
                }
            }
        }
        value
    });
    command
        .args(&args[1..index])
        .args(overrides.map(|(key, value)| {
            let mut assignment = std::ffi::OsString::from(key);
            assignment.push("=");
            assignment.push(value);
            assignment
        }))
        .args(&args[index..]);
}

fn active_locales() -> Vec<String> {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .find_map(|v| env::var(v).ok().filter(|s| !s.is_empty()))
        .unwrap_or_default();
    let (base, modifier) = locale
        .split_once('@')
        .map_or((locale.as_str(), None), |(a, b)| (a, Some(b)));
    let base = base.split('.').next().unwrap_or_default();
    let language = base.split('_').next().unwrap_or_default();
    let mut variants = Vec::new();
    if let Some(m) = modifier {
        variants.push(format!("{base}@{m}"));
    }
    if base != language {
        variants.push(base.to_string());
    }
    if let Some(m) = modifier {
        variants.push(format!("{language}@{m}"));
    }
    variants.push(language.to_string());
    variants
}

fn parse_entry(
    path: &Path,
    id: &str,
    contents: &str,
    desktops: &[String],
    locales: &[String],
    visible: bool,
) -> Option<Entry> {
    let data: BTreeMap<_, _> = group(contents, "Desktop Entry").collect();
    let value = |key| data.get(key).copied();
    let yes = |key| value(key) == Some("true");
    let text = |key| value(key).and_then(unescape);
    if value("Type") != Some("Application") || yes("Hidden") || (visible && yes("NoDisplay")) {
        return None;
    }
    if visible
        && (value("OnlyShowIn").is_some_and(|list| {
            !list
                .split(';')
                .any(|d| desktops.iter().any(|ours| ours == d))
        }) || value("NotShowIn").is_some_and(|list| {
            list.split(';')
                .any(|d| desktops.iter().any(|ours| ours == d))
        }))
    {
        return None;
    }
    if let Some(try_exec) = text("TryExec") {
        resolve_program(&try_exec)?;
    }
    let default_name = text("Name").filter(|name| !name.is_empty())?;
    let name = locales
        .iter()
        .find_map(|locale| {
            data.get(format!("Name[{locale}]").as_str())
                .and_then(|name| unescape(name))
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| default_name.clone());
    let dbus = yes("DBusActivatable");
    let exec = text("Exec")
        .as_deref()
        .and_then(parse_exec)
        .unwrap_or_default();
    if !dbus && exec.is_empty() {
        return None;
    }
    let mut aliases: Vec<_> = data
        .iter()
        .filter(|(k, _)| k.starts_with("Name[") && k.ends_with(']'))
        .filter_map(|(_, value)| unescape(value))
        .collect();
    aliases.push(default_name);
    if let Some(wmclass) = text("StartupWMClass") {
        aliases.push(wmclass);
    }
    if let Some(program) = program_index(&exec).map(|idx| &exec[idx]) {
        if let Some(exe) = Path::new(program).file_name() {
            aliases.push(exe.to_string_lossy().into_owned());
        }
    }
    aliases.retain(|alias| !alias.is_empty() && *alias != name);
    aliases.sort_unstable();
    aliases.dedup();
    Some(Entry {
        app: InstalledApp {
            id: id.to_string(),
            name,
            path: path.to_str()?.to_string(),
            aliases,
            pid: None,
        },
        exec,
        icon: text("Icon"),
        directory: text("Path").filter(|s| !s.is_empty()),
        dbus,
        chromium: false,
    })
}

fn directory_entries(base: &Path, root: &Path, entries: &mut BTreeMap<String, PathBuf>) {
    let Ok(dir) = fs::read_dir(root) else {
        return;
    };
    for file in dir.filter_map(Result::ok) {
        let path = file.path();
        if file.file_type().is_ok_and(|kind| kind.is_dir()) {
            directory_entries(base, &path, entries);
        } else if path.extension() == Some(OsStr::new("desktop")) {
            let Some(id) = path
                .strip_prefix(base)
                .ok()
                .and_then(Path::to_str)
                .and_then(|p| p.strip_suffix(".desktop"))
            else {
                continue;
            };
            let id = id.replace('/', "-");
            if let Some(previous) = entries.get_mut(&id) {
                // Same desktop-id within one directory is undefined by the spec; make it deterministic.
                if path < *previous {
                    *previous = path;
                }
            } else {
                entries.insert(id, path);
            }
        }
    }
}

fn entry_paths(dirs: &[PathBuf]) -> BTreeMap<String, PathBuf> {
    let mut all = BTreeMap::new();
    for dir in dirs {
        let base = dir.join("applications");
        let mut paths = BTreeMap::new();
        directory_entries(&base, &base, &mut paths);
        for (id, path) in paths {
            all.entry(id).or_insert(path);
        }
    }
    all
}

fn read_entry(id: &str, path: &Path, visible: bool) -> Option<Entry> {
    let contents = fs::read_to_string(path).ok()?;
    parse_entry(path, id, &contents, &desktops(), &active_locales(), visible)
}

/// Names for display-server IDs, from desktop entries (including NoDisplay apps).
pub(super) fn native_names<'a>(
    ids: impl Iterator<Item = &'a str>,
) -> BTreeMap<String, InstalledApp> {
    let ids: HashSet<&str> = ids.collect();
    if ids.is_empty() {
        return BTreeMap::new();
    }
    entry_paths(&data_dirs())
        .into_iter()
        .filter_map(|(id, path)| {
            let reported = ids.iter().find(|s| {
                s.strip_suffix(".desktop")
                    .unwrap_or(s)
                    .eq_ignore_ascii_case(&id)
            })?;
            let entry = read_entry(&id, &path, false)?;
            Some(((*reported).to_string(), entry.app))
        })
        .collect()
}

pub fn installed_apps(running: &[AppInfo]) -> BackendResult<Vec<InstalledApp>> {
    let desktops = desktops();
    let locales = active_locales();
    let mut apps = Vec::new();
    for (id, path) in entry_paths(&data_dirs()) {
        let Ok(contents) = fs::read_to_string(&path) else {
            continue;
        };
        let Some(mut entry) = parse_entry(&path, &id, &contents, &desktops, &locales, true) else {
            continue;
        };
        let process = program_index(&entry.exec)
            .and_then(|idx| Path::new(&entry.exec[idx]).file_name())
            .and_then(OsStr::to_str);
        let mut matches = running.iter().filter(|app| {
            app.matches_exact(&entry.app.id)
                || app.matches_exact(&entry.app.name)
                || entry.app.aliases.iter().any(|name| {
                    // Shared interpreters such as `python` or `electron` do not identify an app.
                    (Some(name.as_str()) != process
                        || !matches!(
                            name.as_str(),
                            "java" | "bash" | "sh" | "node" | "flatpak" | "snap" | "wine"
                        ) && !electron_binary(name)
                            && !name.starts_with("python"))
                        && app.matches_exact(name)
                })
        });
        entry.app.pid = matches
            .next()
            .filter(|_| matches.next().is_none())
            .map(|app| app.pid);
        apps.push(entry.app);
    }
    Ok(apps)
}

struct Item<'a> {
    local: Option<Cow<'a, str>>,
    uri: String,
}

fn file_url_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let slash = rest.find('/')?;
    let authority = &rest[..slash];
    if !(authority.is_empty() || authority.eq_ignore_ascii_case("localhost")) {
        return None;
    }
    let path = rest[slash..].split(['?', '#']).next()?;
    let mut bytes = path.bytes();
    let mut out = Vec::with_capacity(path.len());
    while let Some(b) = bytes.next() {
        let b = if b == b'%' {
            let a = char::from(bytes.next()?).to_digit(16)?;
            let b = char::from(bytes.next()?).to_digit(16)?;
            (a * 16 + b) as u8
        } else {
            b
        };
        if b == 0 {
            return None;
        }
        out.push(b);
    }
    String::from_utf8(out).ok()
}

impl<'a> Item<'a> {
    fn new(item: &'a str) -> BackendResult<Self> {
        if item.as_bytes().contains(&0) {
            return Err(BackendError::failed(
                "a file or URL cannot contain a NUL character",
            ));
        }
        if item.starts_with('/') {
            let mut uri = String::from("file://");
            for b in item.bytes() {
                if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
                    uri.push(char::from(b));
                } else {
                    use std::fmt::Write;
                    write!(&mut uri, "%{b:02X}").expect("writing to a String");
                }
            }
            return Ok(Self {
                local: Some(Cow::Borrowed(item)),
                uri,
            });
        }
        let valid = item.split_once(':').is_some_and(|(scheme, _)| {
            scheme
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic)
                && scheme
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
        });
        if !valid {
            return Err(BackendError::failed(
                "the item must be an absolute path or a URL",
            ));
        }
        Ok(Self {
            local: file_url_path(item).map(Cow::Owned),
            uri: item.to_string(),
        })
    }
}

fn launch_argv(entry: &Entry, item: Option<&Item<'_>>) -> BackendResult<Vec<String>> {
    let mut argv = Vec::with_capacity(entry.exec.len() + 2);
    let mut opened = false;
    let mut flag_added = !entry.chromium
        || entry.exec.iter().any(|arg| {
            arg == "--force-renderer-accessibility"
                || arg.starts_with("--force-renderer-accessibility=")
        });
    let program = program_index(&entry.exec).unwrap_or(0);
    for (index, arg) in entry.exec.iter().enumerate() {
        if index > program && !flag_added && (arg == "--" || arg.contains('%')) {
            argv.push("--force-renderer-accessibility".to_string());
            flag_added = true;
        }
        match arg.as_str() {
            "%f" | "%F" => {
                if let Some(file) = item.and_then(|i| i.local.as_deref()) {
                    argv.push(file.to_string());
                    opened = true;
                }
            }
            "%u" | "%U" => {
                if let Some(item) = item {
                    argv.push(item.uri.clone());
                    opened = true;
                }
            }
            "%i" => {
                if let Some(icon) = &entry.icon {
                    argv.push("--icon".to_string());
                    argv.push(icon.clone());
                }
            }
            "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => {}
            arg => {
                let mut expanded = String::new();
                let mut chars = arg.chars();
                while let Some(c) = chars.next() {
                    if c != '%' {
                        expanded.push(c);
                        continue;
                    }
                    match chars.next() {
                        Some('%') => expanded.push('%'),
                        Some('c') => expanded.push_str(&entry.app.name),
                        Some('k') => expanded.push_str(&entry.app.path),
                        Some('f') => {
                            if let Some(file) = item.and_then(|i| i.local.as_deref()) {
                                expanded.push_str(file);
                                opened = true;
                            }
                        }
                        Some('u') => {
                            if let Some(item) = item {
                                expanded.push_str(&item.uri);
                                opened = true;
                            }
                        }
                        Some('d' | 'D' | 'n' | 'N' | 'v' | 'm') => {}
                        _ => {
                            return Err(BackendError::failed(
                                "the desktop entry's Exec field contains an invalid field code",
                            ))
                        }
                    }
                }
                argv.push(expanded);
            }
        }
    }
    if !flag_added {
        argv.push("--force-renderer-accessibility".to_string());
    }
    if item.is_some() && !opened {
        return Err(BackendError::unsupported(
            "the desktop entry does not accept this kind of file or URL",
        ));
    }
    Ok(argv)
}

fn check_app(app: &AppInfo) -> BackendResult<()> {
    if let Some(reason) = safety::forbidden_reason(app) {
        Err(BackendError::new(ErrorKind::Permission, reason))
    } else {
        Ok(())
    }
}

fn app_info(entry: &Entry, pid: u32) -> AppInfo {
    let process = program_index(&entry.exec)
        .and_then(|i| Path::new(&entry.exec[i]).file_name())
        .and_then(OsStr::to_str)
        .unwrap_or(&entry.app.id);
    let (process, aliases) = if pid == 0 {
        (process.to_string(), Vec::new())
    } else {
        process_names(pid, process)
    };
    let mut names = entry.app.aliases.clone();
    names.extend(aliases);
    AppInfo {
        name: entry.app.name.clone(),
        bundle_id: Some(entry.app.id.clone()),
        process,
        pid,
        aliases: names,
        handle: String::new(),
    }
}

fn session_connection(timeout: Duration) -> zbus::Result<Connection> {
    Builder::session()?.method_timeout(timeout).build()
}

fn launch(mut entry: Entry, item: Option<&Item<'_>>, activate: bool) -> BackendResult<Opened> {
    let installed = app_info(&entry, 0);
    check_app(&installed)?;
    let chromium_app = chromium(&entry.exec);
    let java = JavaLaunch::installed().filter(|_| java_app(&entry.exec));
    entry.chromium = chromium_app && entry.app.pid.is_none();
    let existing = if chromium_app && entry.app.pid.is_some() {
        Some("This Chromium or Electron app was already running. If web controls are missing, reopen it with --force-renderer-accessibility; a second launch does not change the running process.")
    } else if java.is_some() && entry.app.pid.is_some() {
        Some("This Java app was already running. If Swing controls are missing, quit it and reopen it with desktop_open; a second launch does not change the running process.")
    } else {
        None
    };
    let focus = (activate && session_kind() == SessionKind::Wayland).then_some(
        "Wayland leaves focus to the compositor; opening the app does not guarantee it will come to the front.",
    );
    let warning = match (existing, focus) {
        (Some(existing), Some(focus)) => Some(format!("{existing} {focus}")),
        (existing, focus) => existing.or(focus).map(str::to_string),
    };
    if entry.dbus
        && !chromium_app
        && java.is_none()
        && (!crate::private::in_worker() || entry.exec.is_empty())
    {
        // D-Bus application activation is by desktop id, not the executable's name.
        // A private bus gives its services separate XDG roots; Exec keeps the
        // user's configuration for the app itself.
        let path = format!("/{}", entry.app.id.replace('.', "/").replace('-', "_"));
        let conn = session_connection(Duration::from_secs(5)).map_err(|e| {
            BackendError::failed(format!(
                "cannot connect to desktop application activation: {e}"
            ))
        })?;
        let platform_data = BTreeMap::<&str, Value<'_>>::new();
        let reply = if let Some(item) = item {
            conn.call_method(
                Some(entry.app.id.as_str()),
                path.as_str(),
                Some("org.freedesktop.Application"),
                "Open",
                &(&[item.uri.as_str()][..], platform_data),
            )
        } else {
            conn.call_method(
                Some(entry.app.id.as_str()),
                path.as_str(),
                Some("org.freedesktop.Application"),
                "Activate",
                &(platform_data,),
            )
        };
        reply.map_err(|e| {
            BackendError::failed(format!("D-Bus could not activate {}: {e}", entry.app.name))
        })?;
        let pid = bus_pid(&conn, &entry.app.id).unwrap_or(0);
        return Ok(Opened {
            app: Some(app_info(&entry, pid)),
            notice: warning,
        });
    }
    let args = launch_argv(&entry, item)?;
    let Some(program) = args.first().filter(|program| !program.is_empty()) else {
        return Err(BackendError::failed(
            "the desktop entry does not have an executable Exec field",
        ));
    };
    let mut command = Command::new(program);
    if let Some(java) = &java {
        java_command_args(&mut command, &args, java);
    } else {
        command.args(&args[1..]);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    if let Some(directory) = &entry.directory {
        command.current_dir(directory);
    }
    // A regular Wayland client cannot grant focus or mint an activation token for
    // another application. Launch and let the compositor apply its focus policy.
    if !activate {
        command
            .env_remove("XDG_ACTIVATION_TOKEN")
            .env_remove("DESKTOP_STARTUP_ID");
    }
    let mut child = command
        .spawn()
        .map_err(|e| BackendError::failed(format!("cannot launch {}: {e}", entry.app.name)))?;
    let pid = child.id();
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(Opened {
        app: Some(app_info(&entry, entry.app.pid.unwrap_or(pid))),
        notice: warning,
    })
}

fn bus_pid(conn: &Connection, name: &str) -> Option<u32> {
    conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetConnectionUnixProcessID",
        &(name,),
    )
    .ok()?
    .body()
    .deserialize()
    .ok()
}

fn mime_default(mime: &str, dirs: &[PathBuf], paths: &BTreeMap<String, PathBuf>) -> Option<Entry> {
    let desktops = desktops();
    let mut visited = HashSet::new();
    let mut removed = HashSet::new();
    let configs = config_dirs();
    let candidates = configs
        .into_iter()
        .chain(dirs.iter().map(|dir| dir.join("applications")));
    for base in candidates {
        let names = desktops
            .iter()
            .map(|d| format!("{}-mimeapps.list", d.to_ascii_lowercase()))
            .chain(["mimeapps.list".to_string()]);
        for name in names {
            let path = base.join(name);
            if !visited.insert(path.clone()) {
                continue;
            }
            let Ok(contents) = fs::read_to_string(path) else {
                continue;
            };
            for (_, list) in
                group(&contents, "Default Applications").filter(|(key, _)| *key == mime)
            {
                for id in list.split(';').filter_map(|id| id.strip_suffix(".desktop")) {
                    if !removed.contains(id) {
                        if let Some(entry) =
                            paths.get(id).and_then(|path| read_entry(id, path, false))
                        {
                            return Some(entry);
                        }
                    }
                }
            }
            removed.extend(
                group(&contents, "Removed Associations")
                    .filter(|(key, _)| *key == mime)
                    .flat_map(|(_, list)| {
                        list.split(';')
                            .filter_map(|id| id.strip_suffix(".desktop"))
                            .map(str::to_string)
                    }),
            );
        }
    }
    let id = xdg_query("default", mime)?;
    let id = id.strip_suffix(".desktop")?;
    if removed.contains(id) {
        return None;
    }
    read_entry(id, paths.get(id)?, false)
}

fn xdg_query(operation: &str, arg: &str) -> Option<String> {
    let result = Command::new("xdg-mime")
        .args(["query", operation, arg])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !result.status.success() {
        return None;
    }
    String::from_utf8(result.stdout)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn reveal(item: &Item<'_>) -> BackendResult<Opened> {
    const SERVICE: &str = "org.freedesktop.FileManager1";
    if item.local.is_none() {
        return Err(BackendError::unsupported(
            "revealing an item requires a local file or folder",
        ));
    }
    let conn = session_connection(Duration::from_secs(5))
        .map_err(|e| BackendError::failed(format!("cannot connect to the file manager: {e}")))?;
    let owner = || {
        conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &(SERVICE,),
        )
        .ok()?
        .body()
        .deserialize::<String>()
        .ok()
    };
    let (destination, mut app) = if let Some(owner) = owner() {
        let pid = bus_pid(&conn, &owner).ok_or_else(|| {
            BackendError::failed("cannot identify the running desktop file manager")
        })?;
        let (process, aliases) = process_names(pid, "");
        if process.is_empty() {
            return Err(BackendError::failed(
                "cannot identify the running desktop file manager",
            ));
        }
        let app = AppInfo {
            name: process.clone(),
            bundle_id: None,
            process,
            pid,
            aliases,
            handle: String::new(),
        };
        check_app(&app)?;
        (owner, app)
    } else {
        // Inspect the service that D-Bus would activate before sending ShowItems.
        let runtime = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .into_iter();
        let dirs: Vec<_> = runtime
            .chain(data_dirs())
            .map(|dir| dir.join("dbus-1/services"))
            .collect();
        let name = format!("{SERVICE}.service");
        let contents = dirs
            .iter()
            .find_map(|dir| fs::read_to_string(dir.join(&name)).ok())
            .or_else(|| {
                // For example Dolphin advertises FileManager1 under its own service filename.
                for dir in dirs {
                    let Ok(files) = fs::read_dir(dir) else {
                        continue;
                    };
                    let mut matches = files.flatten().filter_map(|file| {
                        let path = file.path();
                        if path.extension().and_then(OsStr::to_str) != Some("service") {
                            return None;
                        }
                        let content = fs::read_to_string(path).ok()?;
                        let is_provider = group(&content, "D-BUS Service")
                            .any(|(key, value)| key == "Name" && value == SERVICE);
                        is_provider.then_some(content)
                    });
                    if let Some(service) = matches.next() {
                        return matches.next().is_none().then_some(service);
                    }
                }
                None
            })
            .ok_or_else(|| {
                BackendError::unsupported(
                    "no desktop file manager advertises org.freedesktop.FileManager1.ShowItems",
                )
            })?;
        let data: BTreeMap<_, _> = group(&contents, "D-BUS Service").collect();
        let args = data
            .get("Exec")
            .and_then(|exec| parse_exec(exec))
            .ok_or_else(|| {
                BackendError::unsupported(
                    "cannot identify the file manager's D-Bus activation executable",
                )
            })?;
        let program = program_index(&args)
            .and_then(|i| Path::new(&args[i]).file_name())
            .and_then(OsStr::to_str)
            .filter(|p| *p != "false")
            .ok_or_else(|| {
                BackendError::unsupported(
                    "cannot identify the file manager's D-Bus activation executable",
                )
            })?;
        let app = AppInfo {
            name: program.to_string(),
            bundle_id: None,
            process: program.to_string(),
            pid: 0,
            aliases: args,
            handle: String::new(),
        };
        check_app(&app)?;
        (SERVICE.to_string(), app)
    };
    conn.call_method(
        Some(destination.as_str()),
        "/org/freedesktop/FileManager1",
        Some(SERVICE),
        "ShowItems",
        &(&[item.uri.as_str()][..], ""),
    )
    .map_err(|e| {
        BackendError::failed(format!(
            "the desktop file manager could not reveal the item: {e}"
        ))
    })?;
    if app.pid == 0 {
        app.pid = bus_pid(&conn, SERVICE).unwrap_or(0);
    }
    Ok(Opened {
        app: Some(app),
        notice: None,
    })
}

pub fn open(request: &OpenRequest) -> BackendResult<Opened> {
    match request {
        OpenRequest::App { app, activate } => {
            let mut entry = read_entry(&app.id, Path::new(&app.path), false).ok_or_else(|| {
                BackendError::failed("the desktop entry is missing or no longer launchable")
            })?;
            entry.app.pid = app.pid;
            launch(entry, None, *activate)
        }
        OpenRequest::Item {
            item,
            with,
            reveal: show,
            activate,
        } => {
            let item = Item::new(item)?;
            if *show {
                return reveal(&item);
            }
            let entry = if let Some(app) = with {
                let mut entry =
                    read_entry(&app.id, Path::new(&app.path), false).ok_or_else(|| {
                        BackendError::failed("the desktop entry is missing or no longer launchable")
                    })?;
                entry.app.pid = app.pid;
                entry
            } else {
                let mime = match item.local.as_deref() {
                    Some(path) if Path::new(path).is_dir() => Some("inode/directory".to_string()),
                    Some(path) => xdg_query("filetype", path),
                    None if item.uri.starts_with("file://") => return Err(BackendError::unsupported("pass the local path instead of a file:// URL to resolve its default application")),
                    None => item.uri.split_once(':').map(|(scheme, _)| format!("x-scheme-handler/{}", scheme.to_ascii_lowercase())),
                }.ok_or_else(|| BackendError::unsupported("could not determine the file type; choose an application explicitly"))?;
                let dirs = data_dirs();
                mime_default(&mime, &dirs, &entry_paths(&dirs))
                    .ok_or_else(|| BackendError::unsupported(format!("no configured desktop application for {mime}; choose an application explicitly")))?
            };
            launch(entry, Some(&item), *activate)
        }
    }
}

const SCREENSAVER: &str = "org.freedesktop.ScreenSaver";
const SCREENSAVER_PATHS: [&str; 2] = ["/ScreenSaver", "/org/freedesktop/ScreenSaver"];

struct IdleGuard {
    conn: Connection,
    owner: String,
    path: &'static str,
    cookie: u32,
}

impl Drop for IdleGuard {
    fn drop(&mut self) {
        let _ = self.conn.call_method(
            Some(self.owner.as_str()),
            self.path,
            Some(SCREENSAVER),
            "UnInhibit",
            &(self.cookie,),
        );
    }
}

/// Keeps the screen awake for as long as the returned value lives. Plans that
/// end within two seconds cannot outlast an idle timeout, so they skip the calls.
pub(super) fn hold_idle() -> Box<dyn Send> {
    let (held, ended) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if ended.recv_timeout(Duration::from_secs(2)) == Err(RecvTimeoutError::Timeout) {
            let _guard = inhibit_idle();
            let _ = ended.recv();
        }
    });
    Box::new(held)
}

fn inhibit_idle() -> Option<IdleGuard> {
    let conn = session_connection(Duration::from_millis(150)).ok()?;
    // Use only an already running screensaver service for this session.
    let owner: String = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &(SCREENSAVER,),
        )
        .ok()?
        .body()
        .deserialize()
        .ok()?;
    for path in SCREENSAVER_PATHS {
        let inhibit = conn.call_method(
            Some(owner.as_str()),
            path,
            Some(SCREENSAVER),
            "Inhibit",
            &(
                "a11y-autopilot",
                "An accessibility plan is operating the desktop",
            ),
        );
        if let Some(cookie) = inhibit
            .ok()
            .and_then(|reply| reply.body().deserialize::<u32>().ok())
        {
            return Some(IdleGuard {
                conn,
                owner,
                path,
                cookie,
            });
        }
    }
    None
}

pub fn screen_locked() -> Option<bool> {
    if let Some(status) = Noctalia::detect().and_then(|shell| shell.status()) {
        return Some(status.locked);
    }
    let timeout = Duration::from_millis(150);
    if let Ok(conn) = session_connection(timeout) {
        for path in SCREENSAVER_PATHS {
            let active =
                conn.call_method(Some(SCREENSAVER), path, Some(SCREENSAVER), "GetActive", &());
            if let Ok(reply) = active {
                if let Ok(locked) = reply.body().deserialize::<bool>() {
                    return Some(locked);
                }
            }
        }
    }
    logind_locked()
}

pub(super) fn logind_locked() -> Option<bool> {
    const LOGIN: &str = "org.freedesktop.login1";
    let uid = unsafe { libc::geteuid() };
    let login_bus = zbus::Address::session().is_ok_and(|address| {
        matches!(
            address.transport(),
            Transport::Unix(unix) if matches!(
                unix.path(), UnixSocket::File(path)
                    if path == Path::new(&format!("/run/user/{uid}/bus"))
            )
        )
    });
    let session = env::var("XDG_SESSION_ID").ok().filter(|id| !id.is_empty());
    if session.is_none() && !login_bus {
        return None;
    }
    let conn = Builder::system().ok()?.method_timeout(Duration::from_millis(150)).build().ok()?;
    let manager = Proxy::new(
        &conn,
        LOGIN,
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    ).ok()?;
    let read_graphical_session = |path: OwnedObjectPath| {
        let session = Proxy::new(&conn, LOGIN, path, "org.freedesktop.login1.Session").ok()?;
        let kind: String = session.get_property("Type").ok()?;
        if !matches!(kind.as_str(), "wayland" | "x11") {
            return None;
        }
        let (seat, _): (String, OwnedObjectPath) = session.get_property("Seat").ok()?;
        if seat.is_empty() {
            return None;
        }
        session.get_property::<bool>("LockedHint").ok()
    };
    if let Some(locked) = session.and_then(|id| {
        read_graphical_session(manager.call("GetSession", &(id,)).ok()?)
    }) {
        return Some(locked);
    }
    // An isolated desktop must not report the host user's primary session.
    if !login_bus {
        return None;
    }
    let user_path: OwnedObjectPath = manager.call("GetUser", &(uid,)).ok()?;
    let user = Proxy::new(&conn, LOGIN, user_path, "org.freedesktop.login1.User").ok()?;
    let (id, path): (String, OwnedObjectPath) = user.get_property("Display").ok()?;
    if id.is_empty() {
        return None;
    }
    read_graphical_session(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_argv_expands_an_item_without_splitting_or_running_shell_syntax() {
        let contents = "[Desktop Entry]\nType=Application\nName=Fixture\nName[ko]=시험\nExec=fixture \"two words\" \"--title=%c\" %% %i -- %U\nIcon=fixture\n";
        let mut entry = parse_entry(
            Path::new("/apps/test.desktop"),
            "test",
            contents,
            &[],
            &["ko".to_string()],
            true,
        )
        .unwrap();
        entry.chromium = true;
        let item = Item::new("/home/a b;$(id)\n😀").unwrap();
        assert_eq!(
            launch_argv(&entry, Some(&item)).unwrap(),
            [
                "fixture",
                "two words",
                "--force-renderer-accessibility",
                "--title=시험",
                "%",
                "--icon",
                "fixture",
                "--",
                "file:///home/a%20b%3B%24%28id%29%0A%F0%9F%98%80"
            ]
        );
        entry.exec = parse_exec("fixture --force-renderer-accessibility -- %F").unwrap();
        assert_eq!(
            launch_argv(&entry, Some(&item)).unwrap(),
            [
                "fixture",
                "--force-renderer-accessibility",
                "--",
                "/home/a b;$(id)\n😀"
            ]
        );
    }
}
