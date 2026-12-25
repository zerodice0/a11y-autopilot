//! Read one authorized PipeWire stream without exposing other sources or writing pixels to disk.

use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use async_io::{Async, Timer};
use futures_lite::{future::{block_on, or}, AsyncReadExt};

use crate::image::Pixels;

const MAX_PNG_BYTES: u64 = 256 * 1024 * 1024;

pub(super) fn capture(socket: OwnedFd, node: u32) -> Result<Pixels, String> {
    let fd = socket.as_raw_fd();
    let mut command = Command::new("gst-launch-1.0");
    command.args(["-q", "pipewiresrc", &format!("fd={fd}"), &format!("path={node}"), "num-buffers=1", "!", "videoconvert", "!", "video/x-raw,format=RGBA", "!", "pngenc", "snapshot=true", "!", "fdsink", "fd=1", "sync=false"])
        .stdin(Stdio::null()).stdout(Stdio::piped());
    // SAFETY: pre_exec only changes this child's descriptor flags via an
    // async-signal-safe call. The parent's authorized socket remains CLOEXEC.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().map_err(|e| format!("cannot start PipeWire capture (install GStreamer and its PipeWire plugin): {e}"))?;
    drop(socket);
    let output = child.stdout.take().expect("capture stdout was piped");
    let result = (|| {
        let output = Async::new(output).map_err(|e| e.to_string())?;
        let mut png = Vec::new();
        let count = block_on(or(async {
            output.take(MAX_PNG_BYTES + 1).read_to_end(&mut png).await.map_err(|e| e.to_string())
        }, async {
            Timer::after(Duration::from_secs(4)).await;
            Err("the authorized PipeWire stream returned no frame in time".into())
        }))?;
        if count as u64 > MAX_PNG_BYTES {
            return Err("the authorized PipeWire frame exceeded the size limit".into());
        }
        Pixels::from_png(&png).map_err(|e| format!("cannot decode the authorized PipeWire frame: {e}"))
    })();
    // End the child on all paths, including a stalled or oversized frame.
    let _ = child.kill();
    let _ = child.wait();
    result
}
