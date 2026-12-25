//! IPC and cleanup for independent platform clipboard providers.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::{BackendError, BackendResult, ErrorKind, PasteClipboard, PasteStatus};

pub const CLIPBOARD_PROVIDER: &str = "clipboard-provider";
pub(crate) const LIMIT: usize = 64 * 1024 * 1024;
pub(crate) const SNAPSHOT_TIME: Duration = Duration::from_secs(5);
const REPLY_TIME: Duration = Duration::from_secs(3);
const RESTORE_TIME: Duration = Duration::from_secs(30);
const GRACE: Duration = Duration::from_millis(120);
pub(crate) const TICK: Duration = Duration::from_millis(10);
pub(crate) fn too_large() -> BackendError {
    BackendError::unsupported("the clipboard has more than 64 MiB of data; paste did not replace it")
}

pub(crate) fn timeout() -> BackendError {
    BackendError::new(ErrorKind::Busy, "the clipboard did not finish before the deadline")
}

pub(crate) fn io_error(error: impl std::fmt::Display) -> BackendError {
    BackendError::failed(format!("clipboard: {error}"))
}

pub(crate) struct Child(UnixStream);

impl Child {
    pub(crate) fn spawn(snapshot: bool, text: Option<&str>, html: Option<&str>) -> BackendResult<Self> {
        let size = text.map_or(0, str::len).saturating_add(html.map_or(0, str::len));
        if size > LIMIT {
            return Err(too_large());
        }
        let (mut local, remote) = UnixStream::pair().map_err(io_error)?;
        let input = OwnedFd::from(remote.try_clone().map_err(io_error)?);
        let output = OwnedFd::from(remote);
        let mut process = Command::new(std::env::current_exe().map_err(io_error)?)
            .arg(CLIPBOARD_PROVIDER)
            .stdin(Stdio::from(input))
            .stdout(Stdio::from(output))
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map_err(io_error)?;
        thread::spawn(move || { let _ = process.wait(); });
        local.set_write_timeout(Some(SNAPSHOT_TIME)).map_err(io_error)?;
        local.write_all(&[if snapshot { b'P' } else { b'W' }]).map_err(io_error)?;
        write_format(&mut local, text)?;
        write_format(&mut local, html)?;
        let mut child = Self(local);
        child.response(Instant::now() + SNAPSHOT_TIME + Duration::from_secs(1), &mut || false)?;
        Ok(child)
    }

    fn response(&mut self, deadline: Instant, stop: &mut dyn FnMut() -> bool) -> BackendResult<u8> {
        while !stop() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if !ready(self.0.as_raw_fd(), libc::POLLIN, remaining.min(TICK))? {
                continue;
            }
            let response = byte(&mut self.0).map_err(io_error)?;
            if response == b'E' {
                let kind = match byte(&mut self.0).map_err(io_error)? {
                    1 => ErrorKind::Unsupported,
                    2 => ErrorKind::Permission,
                    3 => ErrorKind::Stale,
                    4 => ErrorKind::Busy,
                    _ => ErrorKind::Failed,
                };
                let len = read_u32(&mut self.0).map_err(io_error)? as usize;
                if len > 16 * 1024 {
                    return Err(io_error("invalid provider error"));
                }
                let mut message = vec![0; len];
                self.0.read_exact(&mut message).map_err(io_error)?;
                return Err(BackendError::new(kind, String::from_utf8_lossy(&message)));
            }
            return Ok(response);
        }
        Err(timeout())
    }
}

impl PasteClipboard for Child {
    fn install(&mut self, pid: u32) -> BackendResult<()> {
        self.0.write_all(b"I").map_err(io_error)?;
        self.0.write_all(&pid.to_ne_bytes()).map_err(io_error)?;
        self.response(Instant::now() + REPLY_TIME, &mut || false).map(|_| ())
    }

    fn arm(&mut self) -> BackendResult<()> {
        self.0.write_all(b"A").map_err(io_error)?;
        self.response(Instant::now() + REPLY_TIME, &mut || false).map(|_| ())
    }

    fn finish(mut self: Box<Self>, maybe_delivered: bool, stop: &mut dyn FnMut() -> bool) -> BackendResult<PasteStatus> {
        self.0.write_all(&[if maybe_delivered { b'D' } else { b'X' }]).map_err(io_error)?;
        let result = self.response(Instant::now() + REPLY_TIME, stop)?;
        Ok(PasteStatus { requested: result == b'R' || result == b'L', restored: result == b'R' || result == b'O' })
    }
}

fn byte(input: &mut impl Read) -> io::Result<u8> {
    let mut bytes = [0];
    input.read_exact(&mut bytes)?;
    Ok(bytes[0])
}

fn read_u32(input: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes)?;
    Ok(u32::from_ne_bytes(bytes))
}

fn write_format(out: &mut impl Write, text: Option<&str>) -> BackendResult<()> {
    let len = text.map_or(u32::MAX, |s| s.len() as u32);
    out.write_all(&len.to_ne_bytes()).map_err(io_error)?;
    if let Some(text) = text {
        out.write_all(text.as_bytes()).map_err(io_error)?;
    }
    Ok(())
}

fn read_format(input: &mut impl Read, remaining: &mut usize) -> BackendResult<Option<Vec<u8>>> {
    let len = read_u32(input).map_err(io_error)?;
    if len == u32::MAX {
        return Ok(None);
    }
    let len = len as usize;
    *remaining = remaining.checked_sub(len).ok_or_else(too_large)?;
    let mut value = vec![0; len];
    input.read_exact(&mut value).map_err(io_error)?;
    Ok(Some(value))
}

fn respond(out: &mut impl Write, response: u8) {
    let _ = out.write_all(&[response]).and_then(|()| out.flush());
}

fn report(out: &mut impl Write, error: BackendError) {
    let kind = match error.kind {
        ErrorKind::Unsupported => 1,
        ErrorKind::Permission => 2,
        ErrorKind::Stale => 3,
        ErrorKind::Busy => 4,
        ErrorKind::Failed => 0,
    };
    let message = error.message.as_bytes();
    let message = &message[..message.len().min(16 * 1024)];
    let _ = out.write_all(&[b'E', kind])
        .and_then(|()| out.write_all(&(message.len() as u32).to_ne_bytes()))
        .and_then(|()| out.write_all(message))
        .and_then(|()| out.flush());
}

#[derive(Default)]
pub(crate) struct Activity {
    pub exact: bool,
    pub uncertain: Option<Instant>,
}

impl Activity {
    fn confirmed(&self) -> bool {
        self.exact || self.uncertain.is_some_and(|t| t.elapsed() >= GRACE)
    }
}

pub(crate) trait Provider {
    fn snapshot(&mut self) -> BackendResult<()>;
    fn install(&mut self, text: Option<Vec<u8>>, html: Option<Vec<u8>>, pid: Option<u32>) -> BackendResult<()>;
    fn pump(&mut self, wait: Duration) -> BackendResult<()>;
    fn arm(&mut self);
    fn owned(&mut self) -> BackendResult<bool>;
    fn activity(&self) -> &Activity;
    fn persistent_owner(&self) -> bool { true }
    /// `Ok(false)` is an ownership change, not an error to retry.
    fn restore(&mut self) -> BackendResult<bool>;
}

pub(crate) fn run_clipboard_provider(create: impl FnOnce() -> BackendResult<Box<dyn Provider>>) -> ExitCode {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    match provide(&mut input, &mut output, create) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            report(&mut output, e);
            ExitCode::FAILURE
        }
    }
}

fn provide(input: &mut io::StdinLock<'_>, output: &mut impl Write, create: impl FnOnce() -> BackendResult<Box<dyn Provider>>) -> BackendResult<()> {
    let mode = byte(input).map_err(io_error)?;
    let mut remaining = LIMIT;
    let text = read_format(input, &mut remaining)?;
    let html = read_format(input, &mut remaining)?;
    let mut provider = create()?;
    let pid = if mode == b'P' {
        provider.snapshot()?;
        respond(output, b'K');
        match byte(input) {
            Ok(b'I') => Some(read_u32(input).map_err(io_error)?),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            _ => return Err(io_error("invalid clipboard installation request")),
        }
    } else if mode == b'W' {
        None
    } else {
        return Err(io_error("invalid clipboard provider mode"));
    };
    provider.install(text, html, pid)?;
    respond(output, b'K');
    if pid.is_none() {
        return serve_owned(&mut *provider);
    }

    let mut armed = false;
    let mut abandoned = false;
    let mut attempted = None;
    let mut responded = false;
    let mut deadline = Instant::now() + RESTORE_TIME;
    loop {
        if let Err(error) = provider.pump(TICK) {
            // A transport failure is not proof of a replacement. Keep the
            // saved data and attempt ownership-checked restoration below.
            if !responded {
                report(output, error);
                responded = true;
            }
        }
        if !abandoned && ready(libc::STDIN_FILENO, libc::POLLIN, Duration::ZERO)? {
            match byte(input) {
                Ok(b'A') => {
                    if matches!(provider.owned(), Ok(false)) {
                        return Err(BackendError::stale("another application took clipboard ownership before the paste"));
                    }
                    provider.arm();
                    armed = true;
                    deadline = Instant::now() + RESTORE_TIME;
                    respond(output, b'K');
                }
                Ok(b'D') => attempted = Some(true),
                Ok(b'X') => attempted = Some(false),
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    abandoned = true;
                    attempted.get_or_insert(armed);
                }
                _ => return Err(io_error("invalid clipboard provider command")),
            }
        }
        let confirmed = provider.activity().confirmed();
        let replace = provider.owned();
        if matches!(replace, Ok(false)) {
            if !responded {
                respond(output, if confirmed { b'L' } else { b'C' });
            }
            return Ok(());
        }
        if attempted == Some(false) || (attempted == Some(true) && confirmed) || Instant::now() >= deadline {
            // A failed restore must not discard the only saved version. Retry
            // the ownership-checked operation, never the paste shortcut.
            let until = Instant::now() + REPLY_TIME;
            loop {
                match provider.restore() {
                    Ok(restored) => {
                        if !responded {
                            respond(output, match (confirmed, restored) {
                                (true, true) => b'R', (true, false) => b'L',
                                (false, true) => b'O', (false, false) => b'C',
                            });
                        }
                        return if restored { serve_owned(&mut *provider) } else { Ok(()) };
                    }
                    Err(e) if Instant::now() >= until => return Err(e),
                    Err(_) => thread::sleep(Duration::from_millis(50)),
                }
            }
        }
    }
}

fn serve_owned(provider: &mut dyn Provider) -> BackendResult<()> {
    while provider.persistent_owner() && provider.owned()? {
        provider.pump(Duration::from_secs(1))?;
    }
    Ok(())
}

pub(crate) fn ready(fd: RawFd, events: libc::c_short, wait: Duration) -> BackendResult<bool> {
    let mut pfd = libc::pollfd { fd, events, revents: 0 };
    // SAFETY: pfd is a live pollfd for the duration of the call.
    let n = unsafe { libc::poll(&mut pfd, 1, wait.as_millis().min(i32::MAX as u128) as i32) };
    if n >= 0 { return Ok(n > 0); }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::Interrupted { Ok(false) } else { Err(io_error(error)) }
}

