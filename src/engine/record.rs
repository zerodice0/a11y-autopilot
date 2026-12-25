//! Timed sampling, screenshot coordinate IDs and private recording files.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use super::frames::{format_frame, Frame, FrameTarget};
use super::refs::format_window_id;
use super::{Engine, ToolError, DEFAULT_IMAGE_SIZE};
use crate::backend::{Backend, CaptureRequest, CaptureTarget, Rect, AUDIO_FRAME_BYTES, AUDIO_RATE};
use crate::cancel::CancelToken;
use crate::image::Pixels;

pub(crate) struct FrameOptions<'a> {
    pub count: u32,
    pub fps: u32,
    pub max_size: (u32, u32),
    pub duration: Option<Duration>,
    pub directory: Option<&'a Path>,
}

pub(crate) enum Selection<'a> {
    Window(&'a str),
    App(&'a str),
    Display(&'a str),
}

fn check_cancelled(cancel: &CancelToken) -> Result<(), ToolError> {
    if cancel.is_cancelled() {
        Err(ToolError::new("cancelled", "the recording was cancelled"))
    } else {
        Ok(())
    }
}

fn wait_until(when: Instant, cancel: &CancelToken) -> Result<(), ToolError> {
    loop {
        check_cancelled(cancel)?;
        let left = when.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        thread::sleep(left.min(Duration::from_millis(10)));
    }
}

impl<B: Backend> Engine<B> {
    pub(crate) fn record_frames(
        &self,
        selection: Selection<'_>,
        options: &FrameOptions<'_>,
        cancel: &CancelToken,
    ) -> Result<(Value, Option<Vec<u8>>), ToolError> {
        check_cancelled(cancel)?;
        let display;
        let window;
        let (target, frame_target, label) = match selection {
            Selection::Display(id) => {
                display = self.resolve_display(id)?;
                (
                    CaptureTarget::Display(&display),
                    FrameTarget::Display(display.id.clone()),
                    format!("display {} {:?}", display.id, display.name),
                )
            }
            selection => {
                let id;
                (id, window) = match selection {
                    Selection::Window(id) => self.resolve_window(id)?,
                    Selection::App(app) => self.resolve_app_window(app)?,
                    Selection::Display(_) => unreachable!(),
                };
                (
                    CaptureTarget::Window(&window),
                    FrameTarget::Window(id),
                    format!("window {} {:?}", format_window_id(id), window.title),
                )
            }
        };
        let interval = Duration::from_secs(1) / options.fps;
        let count = options.duration.map_or(options.count, |limit| {
            u128::from(options.count).min(limit.as_nanos().div_ceil(interval.as_nanos())) as u32
        });
        if let Some(directory) = options.directory {
            fs::create_dir_all(directory).map_err(|e| file_error(directory, e))?;
            // Reject an occupied name before starting a recording. The final
            // publication still atomically checks for collisions.
            for number in 1..=count {
                require_new(&frame_path(directory, number))?;
            }
        }
        check_cancelled(cancel)?;
        // The backend can fetch frames between calls to the sampler.
        let overlay_area = match target {
            CaptureTarget::Display(display) => Some(display.bounds),
            CaptureTarget::Window(_) => None,
        };
        let hidden = self
            .overlay
            .hide(overlay_area)
            .map_err(|e| ToolError::new("overlay_unavailable", e))?;
        let cancelled = || cancel.is_cancelled();
        let mut stream = self.backend.capture_stream(
            CaptureRequest {
                target,
                region: None,
                max_size: options.max_size,
            },
            &cancelled,
        )?;
        let start = Instant::now();
        let mut next = start;
        let mut data = Vec::with_capacity(count as usize);
        let mut geometry = Vec::with_capacity(count as usize);
        let mut previous = None;
        let mut sheet = options.directory.is_none().then(|| Sheet::new(count));
        for number in 1..=count {
            if number > 1 && options.duration.is_some_and(|limit| next >= start + limit) {
                break;
            }
            wait_until(next, cancel)?;
            let requested = Instant::now();
            let sample = stream();
            let elapsed = start.elapsed().as_millis() as u64;
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            check_cancelled(cancel)?;
            let (capture, window) = sample?;
            next = requested + interval;
            let pixels = capture.pixels.fit(options.max_size.0, options.max_size.1);
            let changed = previous.as_ref() != Some(&pixels);
            let area = capture.area.filter(Rect::is_usable);
            let mut frame = json!({
                "number": number, "timestampMs": timestamp, "elapsedMs": elapsed,
                "changed": changed, "width": pixels.width, "height": pixels.height,
                "coordinates": area.is_some(),
            });
            if let Some(note) = capture.note {
                frame["note"] = json!(note);
            }
            if let Some(directory) = options.directory {
                let path = frame_path(directory, number);
                let mut output = Output::open(&path)?;
                let png = pixels
                    .to_png()
                    .map_err(|e| ToolError::new("backend_error", e))?;
                check_cancelled(cancel)?;
                output
                    .file
                    .write_all(&png)
                    .map_err(|e| file_error(&path, e))?;
                output.publish(&path, cancel)?;
                frame["path"] = json!(path);
            }
            geometry.push(Frame {
                target: frame_target.clone(),
                width: pixels.width,
                height: pixels.height,
                area,
                window,
            });
            if let Some(sheet) = &mut sheet {
                if changed {
                    frame["sheet"] = sheet.add(&pixels);
                }
            }
            previous = Some(pixels);
            data.push(frame);
        }
        drop(stream);
        drop(hidden);
        let png = sheet.map(Sheet::png).transpose()?;
        check_cancelled(cancel)?;
        let mut table = self.frames.lock().unwrap();
        for (frame, metadata) in geometry.into_iter().zip(&mut data) {
            metadata["frame"] = json!(format_frame(table.add(frame, true)));
        }
        Ok((
            json!({"kind": "frames", "target": label, "fps": options.fps, "frames": data}),
            png,
        ))
    }

    pub(crate) fn record_system_audio(
        &self,
        duration_ms: u32,
        path: &Path,
        cancel: &CancelToken,
    ) -> Result<Value, ToolError> {
        check_cancelled(cancel)?;
        self.backend.audio_support()?;
        require_new(path)?;
        let mut output = Output::open(path)?;
        let frames = duration_ms * (AUDIO_RATE / 1000);
        let bytes = frames * AUDIO_FRAME_BYTES as u32;
        let header = wav_header(bytes);
        output
            .file
            .write_all(&header)
            .map_err(|e| file_error(path, e))?;
        let mut wave = Wave {
            file: &mut output.file,
            bytes: 0,
            peak: 0,
            low_byte: 0,
        };
        let result = self
            .backend
            .record_audio(frames, &mut wave, &|| cancel.is_cancelled());
        check_cancelled(cancel)?;
        result?;
        if wave.bytes != bytes as usize {
            return Err(ToolError::new(
                "backend_error",
                "the audio device did not deliver the requested number of samples",
            ));
        }
        let peak = f64::from(wave.peak) / 32768.0;
        output.publish(path, cancel)?;
        Ok(json!({
            "kind": "audio", "path": path, "durationMs": duration_ms,
            "bytes": bytes as usize + header.len(), "peak": peak,
            "sampleRate": AUDIO_RATE, "channels": 2,
        }))
    }
}

fn frame_path(directory: &Path, number: u32) -> PathBuf {
    directory.join(format!("frame-{number:03}.png"))
}

pub(crate) fn require_new(path: &Path) -> Result<(), ToolError> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(file_error(path, e)),
        Ok(_) => Err(ToolError::new(
            "file_exists",
            format!("{} already exists", path.display()),
        )),
    }
}

pub(crate) fn save_png(path: &Path, png: &[u8], cancel: &CancelToken) -> Result<(), ToolError> {
    let mut output = Output::open(path)?;
    output.file.write_all(png).map_err(|e| file_error(path, e))?;
    output.publish(path, cancel)
}

fn file_error(path: &Path, error: io::Error) -> ToolError {
    let code = match error.kind() {
        io::ErrorKind::AlreadyExists => "file_exists",
        _ => "output_error",
    };
    ToolError::new(code, format!("{}: {error}", path.display()))
}

/// Publish completed recordings without replacing a path or symlink.
struct Output {
    file: File,
    staging: Option<PathBuf>,
}

impl Output {
    fn open(path: &Path) -> Result<Self, ToolError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = path
            .parent()
            .ok_or_else(|| ToolError::new("invalid_arguments", "saveTo has no parent directory"))?;
        loop {
            let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
            let staging = directory.join(format!(".a11y-record-{}-{sequence}", std::process::id()));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&staging)
            {
                Ok(file) => {
                    return Ok(Self {
                        file,
                        staging: Some(staging),
                    })
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(file_error(path, e)),
            }
        }
    }

    fn publish(mut self, path: &Path, cancel: &CancelToken) -> Result<(), ToolError> {
        check_cancelled(cancel)?;
        let staging = self
            .staging
            .as_deref()
            .expect("recording has not been published");
        match rename_new(staging, path) {
            Ok(()) => {
                self.staging = None;
                Ok(())
            }
            Err(e)
                if e.kind() == io::ErrorKind::Unsupported
                    || e.raw_os_error() == Some(libc::ENOTSUP)
                    || matches!(
                        e.raw_os_error(),
                        Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
                    ) =>
            {
                self.copy_new(path, cancel)
            }
            Err(e) => Err(file_error(path, e)),
        }
    }

    fn copy_new(&mut self, path: &Path, cancel: &CancelToken) -> Result<(), ToolError> {
        self.file.rewind().map_err(|e| file_error(path, e))?;
        check_cancelled(cancel)?;
        // This also works on filesystems without exclusive rename or hard links.
        let mut destination = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| file_error(path, e))?;
        let result = (|| {
            let mut bytes = [0; 64 * 1024];
            loop {
                check_cancelled(cancel)?;
                let count = match self.file.read(&mut bytes) {
                    Ok(0) => return Ok(()),
                    Ok(count) => count,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(file_error(path, e)),
                };
                destination
                    .write_all(&bytes[..count])
                    .map_err(|e| file_error(path, e))?;
            }
        })();
        if result.is_err()
            && destination.metadata().is_ok_and(|created| {
                path.symlink_metadata()
                    .is_ok_and(|named| named.dev() == created.dev() && named.ino() == created.ino())
            })
        {
            let _ = fs::remove_file(path);
        }
        result
    }
}

fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both C strings are live and the flags prevent replacement.
    let status = unsafe {
        #[cfg(target_os = "linux")]
        {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        }
        #[cfg(target_os = "macos")]
        {
            libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL)
        }
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if let Some(path) = &self.staging {
            let _ = fs::remove_file(path);
        }
    }
}

struct Sheet {
    columns: u32,
    tile: (u32, u32),
    images: Vec<(u32, u32, Pixels)>,
}

impl Sheet {
    fn new(count: u32) -> Self {
        let columns = f64::from(count).sqrt().ceil() as u32;
        let rows = count.div_ceil(columns);
        Self {
            columns,
            tile: (DEFAULT_IMAGE_SIZE.0 / columns, DEFAULT_IMAGE_SIZE.1 / rows),
            images: Vec::new(),
        }
    }

    fn add(&mut self, image: &Pixels) -> Value {
        let index = self.images.len() as u32;
        let image = image.fit_ref(self.tile.0, self.tile.1);
        let (x, y) = (
            index % self.columns * self.tile.0,
            index / self.columns * self.tile.1,
        );
        let area = json!({"x": x, "y": y, "width": image.width, "height": image.height});
        self.images.push((x, y, image));
        area
    }

    fn png(self) -> Result<Vec<u8>, ToolError> {
        let width = self
            .images
            .iter()
            .map(|(x, _, image)| x + image.width)
            .max()
            .unwrap();
        let height = self
            .images
            .iter()
            .map(|(_, y, image)| y + image.height)
            .max()
            .unwrap();
        if let [(0, 0, image)] = self.images.as_slice() {
            return image
                .to_png()
                .map_err(|e| ToolError::new("backend_error", e));
        }
        let mut rgba = vec![0; width as usize * height as usize * 4];
        for (x, y, image) in self.images {
            for (row, line) in image
                .rgba
                .chunks_exact(image.width as usize * 4)
                .enumerate()
            {
                let start = ((row + y as usize) * width as usize + x as usize) * 4;
                rgba[start..start + line.len()].copy_from_slice(line);
            }
        }
        Pixels {
            width,
            height,
            rgba,
        }
        .to_png()
        .map_err(|e| ToolError::new("backend_error", e))
    }
}

fn wav_header(bytes: u32) -> [u8; 44] {
    let mut header =
        *b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\0\0\0\0\0\0\0\0\x04\0\x10\0data\0\0\0\0";
    header[4..8].copy_from_slice(&(bytes + 36).to_le_bytes());
    header[24..28].copy_from_slice(&AUDIO_RATE.to_le_bytes());
    header[28..32].copy_from_slice(&(AUDIO_RATE * AUDIO_FRAME_BYTES as u32).to_le_bytes());
    header[40..44].copy_from_slice(&bytes.to_le_bytes());
    header
}

struct Wave<'a> {
    file: &'a mut File,
    bytes: usize,
    peak: u16,
    low_byte: u8,
}

impl Write for Wave<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let len = self.file.write(bytes)?;
        let mut bytes = &bytes[..len];
        if !bytes.is_empty() && self.bytes % 2 != 0 {
            self.peak = self
                .peak
                .max(i16::from_le_bytes([self.low_byte, bytes[0]]).unsigned_abs());
            bytes = &bytes[1..];
        }
        let mut samples = bytes.chunks_exact(2);
        for sample in &mut samples {
            self.peak = self
                .peak
                .max(i16::from_le_bytes([sample[0], sample[1]]).unsigned_abs());
        }
        if let [low] = samples.remainder() {
            self.low_byte = *low;
        }
        self.bytes += len;
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Directory(PathBuf);

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn recording_is_published_without_replacing_existing_file() {
        // Point this test at an exFAT mount to exercise a filesystem without hard links.
        let parent = std::env::var_os("A11Y_RECORD_TEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("target"));
        fs::create_dir_all(&parent).unwrap();
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = parent.join(format!("record-output-{}-{nonce}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let directory = Directory(directory);
        let path = directory.0.join("sample.wav");
        let cancel = CancelToken::new();
        let mut recording = wav_header(4).to_vec();
        recording.extend_from_slice(&[0x00, 0x20, 0x00, 0x20]);
        {
            let mut output = Output::open(&path).unwrap();
            output.file.write_all(&recording).unwrap();
            assert!(!path.exists());
            output.publish(&path, &cancel).unwrap();
        }
        {
            let mut output = Output::open(&path).unwrap();
            output.file.write_all(b"different recording").unwrap();
            let error = output.publish(&path, &cancel).unwrap_err();
            assert_eq!(error.code, "file_exists");
        }
        assert_eq!(fs::read(&path).unwrap(), recording);
        let names: Vec<_> = fs::read_dir(&directory.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(
            names
                .iter()
                .all(|name| name == "sample.wav" || name == "._sample.wav"),
            "{names:?}"
        );
    }
}
