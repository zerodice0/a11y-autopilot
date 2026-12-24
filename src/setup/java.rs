//! Optional per-user installation of the Linux Swing/AWT accessibility bridge.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};

const WRAPPER: &str = "java-atk-wrapper.jar";
const NATIVE: &str = "libatk-wrapper.so";
const AGENT: &str = "java-access.jar";
// Built from assets/JavaAccess.java with javac --release 8 and Premain-Class:
// a11y.autopilot.JavaAccess. The installer needs no JDK or compiler.
const AGENT_BYTES: &[u8] = include_bytes!("../../assets/java-access.jar");
const OPTIONS: &str = "JAVA_TOOL_OPTIONS";
const LIBRARIES: &str = "LD_LIBRARY_PATH";
const ENV_FILE: &str = "80-a11y-autopilot-java.conf";

type Result<T, E = Box<dyn std::error::Error>> = std::result::Result<T, E>;

fn xdg_home(key: &str, default: &str) -> Option<PathBuf> {
    let absolute = |key| {
        env::var_os(key)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    absolute(key).or_else(|| absolute("HOME").map(|p| p.join(default)))
}

fn bridge_dir() -> Option<PathBuf> {
    Some(xdg_home("XDG_DATA_HOME", ".local/share")?.join("a11y-autopilot/java"))
}

fn environment_file() -> Option<PathBuf> {
    Some(
        xdg_home("XDG_CONFIG_HOME", ".config")?
            .join("environment.d")
            .join(ENV_FILE),
    )
}

fn agent_option(dir: &Path) -> Result<String> {
    let path = dir.join(AGENT);
    let path = path.to_str().ok_or("the Java bridge path is not UTF-8")?;
    if path.contains(['=', ':', '\n', '\r', '"', '\'']) {
        return Err(
            "the Java bridge path contains characters that JVM options cannot represent".into(),
        );
    }
    Ok(if path.contains(char::is_whitespace) {
        format!("\"-javaagent:{path}\"")
    } else {
        format!("-javaagent:{path}")
    })
}

fn complete(dir: &Path) -> bool {
    [AGENT, WRAPPER, NATIVE]
        .iter()
        .all(|file| dir.join(file).is_file())
}

pub(crate) struct Launch {
    native_dir: PathBuf,
    agent_option: String,
}

impl Launch {
    pub(crate) fn installed() -> Option<Self> {
        let dir = bridge_dir()?;
        if !complete(&dir) {
            return None;
        }
        Some(Self {
            agent_option: agent_option(&dir).ok()?,
            native_dir: dir,
        })
    }

    pub(crate) fn environment(
        &self,
        get: impl Fn(&str) -> Option<OsString>,
    ) -> [(&'static str, OsString); 2] {
        let mut options = get(OPTIONS).unwrap_or_default();
        let agent = self.agent_option.trim_matches('"');
        let present = options.to_str().is_some_and(|value| {
            value
                .split_whitespace()
                .any(|arg| arg.trim_matches('"') == agent)
                || (agent.contains(' ') && value.contains(&self.agent_option))
        });
        if !present {
            if !options.is_empty() {
                options.push(" ");
            }
            options.push(&self.agent_option);
        }
        // HotSpot includes LD_LIBRARY_PATH in its defaults. Don't replace the JVM's
        // java.library.path property or discard other JNI search directories.
        let existing = get(LIBRARIES).unwrap_or_default();
        let library = if env::split_paths(&existing).any(|p| p == self.native_dir) {
            existing
        } else {
            let mut paths = self.native_dir.as_os_str().to_owned();
            if !existing.is_empty() {
                paths.push(":");
                paths.push(existing);
            }
            paths
        };
        [(OPTIONS, options), (LIBRARIES, library)]
    }
}

fn command_output(command: &mut Command) -> Result<Output> {
    let program = command.get_program().to_string_lossy().into_owned();
    let output = command.output().map_err(|e| format!("{program}: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("{program} returned {}: {}", output.status, stderr.trim()).into());
    }
    Ok(output)
}

fn entries(path: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok().map(|e| e.path()))
}

fn native_file(root: &Path) -> Option<PathBuf> {
    let usr = root.join("usr/lib");
    [
        usr.join(NATIVE),
        root.join("usr/lib64").join(NATIVE),
        usr.join("jni").join(NATIVE),
    ]
    .into_iter()
    .chain(entries(&usr).map(|path| path.join("jni").join(NATIVE)))
    .find(|path| path.is_file())
}

fn system_bridge(root: &Path) -> Option<(PathBuf, PathBuf)> {
    let native = native_file(root)?;
    let java = root.join("usr/lib/jvm");
    let mut jvms: Vec<_> = entries(&java).collect();
    // The oldest JDK-specific build can also be loaded on newer JDKs.
    let jdk = |p: &Path| -> Option<u32> {
        p.file_name()?
            .to_str()?
            .strip_prefix("java-")?
            .split('-')
            .next()?
            .parse()
            .ok()
    };
    jvms.sort_unstable_by(|a, b| {
        jdk(a)
            .unwrap_or(u32::MAX)
            .cmp(&jdk(b).unwrap_or(u32::MAX))
            .then_with(|| a.cmp(b))
    });
    let jar = std::iter::once(root.join("usr/share/java").join(WRAPPER))
        .chain(jvms.into_iter().map(|path| path.join("lib").join(WRAPPER)))
        .find(|path| path.is_file())?;
    Some((jar, native))
}

fn arch_package(name: &str, destination: &Path, member: &str) -> Result<()> {
    let metadata = command_output(Command::new("pacman").args([
        "-Spdd",
        "--print-format",
        "%l %h",
        "--",
        name,
    ]))?;
    let metadata = std::str::from_utf8(&metadata.stdout)?;
    let (url, sha256) = metadata
        .trim()
        .split_once(' ')
        .ok_or("pacman did not supply a download URL and checksum")?;
    if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("pacman did not supply a SHA-256 checksum for {name}").into());
    }
    let archive = destination.with_file_name(format!("{name}.pkg.tar.zst"));
    let download = |url| {
        command_output(
            Command::new("curl")
                .args([
                    "--fail",
                    "--silent",
                    "--show-error",
                    "--location",
                    "--connect-timeout",
                    "8",
                    "--max-time",
                    "45",
                    "--output",
                ])
                .arg(&archive)
                .arg("--")
                .arg(url),
        )
    };
    if let Err(error) = download(url) {
        let (_, path) = url.split_once("/extra/os/").ok_or(error)?;
        download(&format!("https://geo.mirror.pkgbuild.com/extra/os/{path}"))?;
    }
    let actual = command_output(Command::new("sha256sum").stdin(fs::File::open(&archive)?))?;
    if !actual.stdout.starts_with(sha256.as_bytes()) {
        return Err(format!("SHA-256 mismatch for {name}; nothing was installed").into());
    }
    let extracted = command_output(
        Command::new("bsdtar")
            .arg("-xOf")
            .arg(&archive)
            .args(["--", member]),
    )?;
    if extracted.stdout.is_empty() {
        return Err(format!("{name} does not contain {member}").into());
    }
    fs::write(destination, extracted.stdout)?;
    Ok(())
}

fn apt_packages(stage: &Path) -> Result<()> {
    // APT authenticates the repository metadata and verifies each downloaded package.
    command_output(Command::new("apt-get").current_dir(stage).args([
        "-o",
        "Acquire::AllowInsecureRepositories=false",
        "-o",
        "APT::Get::AllowUnauthenticated=false",
        "download",
        "--",
        "libatk-wrapper-java",
        "libatk-wrapper-java-jni",
    ]))?;
    let root = stage.join("apt");
    for deb in entries(stage).filter(|p| p.extension() == Some(OsStr::new("deb"))) {
        command_output(
            Command::new("dpkg-deb")
                .arg("--extract")
                .arg(deb)
                .arg(&root),
        )?;
    }
    let (jar, native) =
        system_bridge(&root).ok_or("the APT packages did not contain the Java bridge")?;
    fs::copy(jar, stage.join(WRAPPER))?;
    fs::copy(native, stage.join(NATIVE))?;
    Ok(())
}

fn tool_exists(tool: &str) -> bool {
    Command::new(tool)
        .arg("--version")
        .output()
        .is_ok_and(|p| p.status.success())
}

fn prepare(dir: &Path, stage: &Path) -> Result<()> {
    if let Some((jar, native)) = system_bridge(Path::new("/")) {
        symlink(jar, stage.join(WRAPPER))?;
        symlink(native, stage.join(NATIVE))?;
    } else if dir.join(WRAPPER).is_file() && dir.join(NATIVE).is_file() {
        // The previously verified user copy is already in place.
        return Ok(());
    } else if tool_exists("pacman") {
        arch_package(
            "java-atk-wrapper-common",
            &stage.join(NATIVE),
            "usr/lib/libatk-wrapper.so",
        )?;
        // Arch's unversioned wrapper targets its newest JDK (25 in 0.44.0-2).
        arch_package(
            "java-atk-wrapper-openjdk17",
            &stage.join(WRAPPER),
            "usr/lib/jvm/java-17-openjdk/lib/java-atk-wrapper.jar",
        )?;
    } else if tool_exists("apt-get") {
        apt_packages(stage)?;
    } else {
        return Err("no system Java ATK Wrapper found; rootless download supports Arch-compatible (pacman) and Debian-compatible (APT) repositories".into());
    }
    for file in [WRAPPER, NATIVE] {
        fs::rename(stage.join(file), dir.join(file))?;
    }
    Ok(())
}

fn environment_contents(dir: &Path, agent: &str) -> String {
    let escape = |text: &str| {
        text.replace('\\', "\\\\")
            .replace('$', "$$")
            .replace(' ', "\\ ")
    };
    let path = dir.to_str().expect("the agent path was checked");
    format!(
        "# Written by a11y-autopilot install --java --all-apps.\n\
        JAVA_TOOL_OPTIONS=${{JAVA_TOOL_OPTIONS:+$JAVA_TOOL_OPTIONS }}{}\n\
        LD_LIBRARY_PATH={}${{LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}}\n",
        escape(agent),
        escape(path)
    )
}

fn install(dir: &Path, all_apps: bool) -> Result<()> {
    let agent = agent_option(dir)?;
    fs::create_dir_all(dir)?;
    let stage = tempfile::Builder::new()
        .prefix(".install-")
        .tempdir_in(dir)?;
    prepare(dir, stage.path())?;
    fs::write(stage.path().join(AGENT), AGENT_BYTES)?;
    fs::rename(stage.path().join(AGENT), dir.join(AGENT))?;
    if all_apps {
        let file = environment_file().ok_or("cannot locate the user's configuration directory")?;
        let parent = file.parent().expect("environment.d parent");
        fs::create_dir_all(parent)?;
        let stage = tempfile::Builder::new()
            .prefix(".java-env-")
            .tempdir_in(parent)?;
        let contents = stage.path().join(ENV_FILE);
        fs::write(&contents, environment_contents(dir, &agent))?;
        fs::rename(contents, file)?;
        println!("Sign out and back in to enable Java accessibility in apps launched outside desktop_open.");
    }
    Ok(())
}

fn remove(file: &Path) -> io::Result<bool> {
    match fs::remove_file(file) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn uninstall(dir: &Path) -> Result<()> {
    let all_apps = environment_file().map_or(Ok(false), |file| remove(&file))?;
    let inherited = env::var_os(OPTIONS).is_some_and(|value| {
        value
            .to_string_lossy()
            .contains(&*dir.join(AGENT).to_string_lossy())
    });
    for file in [WRAPPER, NATIVE] {
        remove(&dir.join(file))?;
    }
    if all_apps || inherited {
        println!(
            "Sign out and back in, then rerun uninstall --java to remove the inactive JVM agent."
        );
    } else {
        remove(&dir.join(AGENT))?;
        match fs::remove_dir(dir) {
            Ok(()) => (),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty) => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

pub(super) fn status() {
    let bridge = match bridge_dir().filter(|dir| complete(dir)) {
        Some(dir) if dir.join(NATIVE).is_symlink() => {
            format!("installed (system wrapper; agent in {})", dir.display())
        }
        Some(dir) => format!("installed (user wrapper in {})", dir.display()),
        None if system_bridge(Path::new("/")).is_some() => {
            "system wrapper available; run install --java to use it with desktop_open".into()
        }
        None => "not installed (optional; run install --java for Swing/AWT)".into(),
    };
    let all_apps = environment_file().is_some_and(|file| file.is_file());
    println!(
        "Java accessibility: {bridge}; all-apps {}",
        if all_apps {
            "on (applies at login)"
        } else {
            "off"
        }
    );
}

pub(super) fn run(command: super::Command, all_apps: bool) -> ExitCode {
    use super::Command::{Install, Status, Uninstall};
    if command != Status {
        let result = bridge_dir()
            .ok_or_else(|| "cannot locate the user's data directory".into())
            .and_then(|dir| match command {
                Install => install(&dir, all_apps),
                Uninstall => uninstall(&dir),
                Status => unreachable!(),
            });
        if let Err(error) = result {
            eprintln!("Java accessibility: {error}");
            return ExitCode::FAILURE;
        }
    }
    status();
    ExitCode::SUCCESS
}
