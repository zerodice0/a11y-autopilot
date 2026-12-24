//! Capture a verified PipeWire sink's monitor ports, never the default input.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use crate::backend::{
    allow_system_audio, BackendError, BackendResult, AUDIO_FRAME_BYTES, AUDIO_RATE,
};

pub(super) fn support() -> BackendResult<()> {
    allow_system_audio()?;
    if crate::private::in_worker() {
        return Err(BackendError::unsupported(
            "the private desktop does not have a system audio output",
        ));
    }
    for program in ["wpctl", "pw-record"] {
        let available = std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|dir| {
                dir.join(program)
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
        });
        if !available {
            return Err(BackendError::unsupported(format!(
                "system audio needs {program} (PipeWire and WirePlumber) on the MCP server's PATH"
            )));
        }
    }
    Ok(())
}

pub(super) fn record(
    frames: u32,
    output: &mut dyn Write,
    cancelled: &dyn Fn() -> bool,
) -> BackendResult<()> {
    // Resolve the default sink explicitly. No auto/default-source fallback is
    // allowed, even if the sink disappears or the monitor fails to link.
    let serial = default_sink(cancelled)?;
    let mut command = Command::new("pw-record");
    command.args([
        "--target",
        &serial,
        "--media-category",
        "Capture",
        "--media-role",
        "Production",
        "--rate",
        &AUDIO_RATE.to_string(),
        "--channels",
        "2",
        "--format",
        "s16",
        "--raw",
        "--latency",
        "20ms",
        "--properties",
        "{ stream.capture.sink = true node.dont-fallback = true node.dont-reconnect = true }",
        "-",
    ]);
    let mut process = Process::start(&mut command)?;
    let deadline = Instant::now()
        + Duration::from_secs(5)
        + Duration::from_secs_f64(f64::from(frames) / f64::from(AUDIO_RATE));
    let mut left = frames as usize * AUDIO_FRAME_BYTES;
    let mut buffer = [0; 16 * 1024];
    while left > 0 {
        let cap = left.min(buffer.len());
        let n = process.read(&mut buffer[..cap], deadline, cancelled)?;
        if n == 0 {
            return Err(BackendError::failed("PipeWire stopped before delivering the requested audio; check that the default output monitor is available"));
        }
        // PipeWire's s16 is native-endian. Every supported Linux target of
        // this application is little-endian, like the RIFF PCM output.
        output
            .write_all(&buffer[..n])
            .map_err(|e| BackendError::failed(format!("writing PCM samples: {e}")))?;
        left -= n;
    }
    Ok(())
}

fn default_sink(cancelled: &dyn Fn() -> bool) -> BackendResult<String> {
    let mut command = Command::new("wpctl");
    command.args(["inspect", "@DEFAULT_AUDIO_SINK@"]);
    let mut process = Process::start(&mut command)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut text = Vec::new();
    let mut buffer = [0; 2048];
    loop {
        let n = process.read(&mut buffer, deadline, cancelled)?;
        if n == 0 {
            break;
        }
        text.extend_from_slice(&buffer[..n]);
        if text.len() > 64 * 1024 {
            return Err(BackendError::failed(
                "the PipeWire output description is too large",
            ));
        }
    }
    let text = String::from_utf8_lossy(&text);
    let field = |key| {
        text.lines().find_map(|line| {
            let (name, value) = line.trim().trim_start_matches("* ").split_once(" = ")?;
            (name == key).then(|| value.trim_matches('"'))
        })
    };
    if field("media.class") == Some("Audio/Sink") {
        if let Some(serial) = field("object.serial").filter(|s| s.parse::<u64>().is_ok()) {
            return Ok(serial.into());
        }
    }
    Err(BackendError::unsupported("PipeWire did not report a default audio output sink; check that PipeWire and WirePlumber are running"))
}

struct Process {
    child: Child,
    stdout: ChildStdout,
}

impl Process {
    fn start(command: &mut Command) -> BackendResult<Self> {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| {
                BackendError::failed(format!("starting {:?}: {e}", command.get_program()))
            })?;
        let stdout = child.stdout.take().expect("stdout was piped");
        let process = Self { child, stdout };
        let fd = process.stdout.as_raw_fd();
        // SAFETY: fd belongs to the open child stdout pipe.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
        {
            return Err(BackendError::failed(format!(
                "configure PipeWire pipe: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(process)
    }

    fn read(
        &mut self,
        buffer: &mut [u8],
        deadline: Instant,
        cancelled: &dyn Fn() -> bool,
    ) -> BackendResult<usize> {
        loop {
            if cancelled() {
                return Err(BackendError::failed("audio recording was cancelled"));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(BackendError::failed(
                    "the PipeWire output monitor did not deliver audio in time",
                ));
            }
            match self.stdout.read(buffer) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    wait_readable(
                        self.stdout.as_raw_fd(),
                        left.as_millis().clamp(1, 10) as i32,
                    )?;
                }
                Err(e) => return Err(BackendError::failed(format!("reading from PipeWire: {e}"))),
            }
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_readable(fd: RawFd, ms: i32) -> BackendResult<()> {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd is passed for the open stdout pipe.
    if unsafe { libc::poll(&mut poll, 1, ms) } == -1 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(BackendError::failed(format!("waiting for PipeWire: {e}")));
        }
    }
    Ok(())
}
