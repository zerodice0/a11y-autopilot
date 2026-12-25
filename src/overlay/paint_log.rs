//! An anonymous output journal survives an overlay child's abrupt exit.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::{fs::FileExt, process::CommandExt};
use std::process::Command;

const ENV: &str = "A11Y_AUTOPILOT_OVERLAY_PAINT_FD";

#[derive(Debug)]
pub(crate) struct PaintLog(File);

impl PaintLog {
    pub(crate) fn inherit(command: &mut Command) -> io::Result<Self> {
        // SAFETY: the name is NUL-terminated and the returned fd is owned here.
        let fd = unsafe { libc::memfd_create(c"a11y-autopilot-overlay-outputs".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { File::from_raw_fd(fd) };
        command.env(ENV, file.as_raw_fd().to_string());
        // SAFETY: only the child's copy is changed, with an async-signal-safe call.
        unsafe {
            command.pre_exec(move || set_flags(fd, 0));
        }
        Ok(Self(file))
    }

    pub(super) fn inherited_descriptor() -> Result<Option<RawFd>, String> {
        let Some(fd) = std::env::var_os(ENV) else { return Ok(None) };
        fd.to_str().and_then(|s| s.parse().ok()).filter(|&fd| fd > 2)
            .map(Some).ok_or_else(|| "invalid overlay output journal descriptor".into())
    }

    pub(crate) fn inherited() -> Result<Option<Self>, String> {
        let Some(fd) = Self::inherited_descriptor()? else { return Ok(None) };
        set_flags(fd, libc::FD_CLOEXEC).map_err(|e| e.to_string())?;
        OpenOptions::new().read(true).write(true).open(format!("/proc/self/fd/{fd}"))
            .map(|file| Some(Self(file))).map_err(|e| e.to_string())
    }

    pub(crate) fn set(&self, output: u32, pending: bool) -> Result<(), String> {
        // Registry names are shared between clients of the same compositor.
        // A sparse byte per name avoids an unbounded read or a shared cursor.
        self.0.write_all_at(&[u8::from(pending)], u64::from(output)).map_err(|e| e.to_string())
    }

    pub(crate) fn contains(&self, output: u32) -> Result<bool, String> {
        let mut pending = [0];
        self.0.read_at(&mut pending, u64::from(output)).map_err(|e| e.to_string())?;
        Ok(pending[0] != 0)
    }

    pub(crate) fn reset(&self) -> Result<(), String> {
        self.0.set_len(0).map_err(|e| e.to_string())
    }

    pub(super) fn untouched(&self) -> bool {
        self.0.metadata().is_ok_and(|meta| meta.len() == 0)
    }
}

fn set_flags(fd: RawFd, flags: libc::c_int) -> io::Result<()> {
    // SAFETY: fcntl validates the supplied descriptor without dereferencing it.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
