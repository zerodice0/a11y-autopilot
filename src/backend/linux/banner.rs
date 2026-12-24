//! The takeover banner window on X11: what the `banner` subcommand shows.
//!
//! One strip across the top of every monitor, as an override-redirect window:
//! the window manager neither decorates nor stacks it below other windows. The
//! strips ignore the pointer (their input region is empty), so clicks go through
//! them, and they never take the keyboard focus.
//!
//! The text is drawn with `ab_glyph` from a system font that has the Hangul of
//! the banner text, found through fontconfig or by looking in the font
//! directories. Without such a font the strip shows an English text, and without
//! any font it shows no text.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use ab_glyph::{point, Font, FontRef, PxScale, ScaleFont};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    self, AtomEnum, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux,
    EventMask, ImageFormat, ImageOrder, PropMode, Rectangle, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::COPY_FROM_PARENT;

use crate::backend::takeover::BANNER_TEXT;
use crate::banner::READY_LINE;

#[path = "overlay.rs"]
mod overlay;

pub(crate) fn annotation_surfaces() -> Result<Box<dyn crate::overlay::child::Surfaces>, String> {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        super::wayland::Overlay::connect().map(|surface| Box::new(surface) as _)
    } else {
        overlay::X11::connect().map(|surface| Box::new(surface) as _)
    }
}

/// The name of the banner windows, for tools that look for them.
pub const WINDOW_NAME: &str = "a11y-autopilot takeover banner";

/// Shown when no installed font has the Hangul of the banner text.
const FALLBACK_TEXT: &str =
    "a11y-autopilot is using the mouse and keyboard - press Esc twice to stop";

pub(super) const STRIP_HEIGHT: u16 = 28;
const FONT_PX: f32 = 15.0;
pub(super) const BACKGROUND: (u8, u8, u8) = (0xd6, 0x38, 0x14);
const FOREGROUND: (u8, u8, u8) = (0xff, 0xff, 0xff);

const FONT_DIRECTORIES: &[&str] = &[
    "/usr/share/fonts",
    "/usr/local/share/fonts",
    "/usr/share/fonts/truetype",
];
/// At most this many font files are looked at when fontconfig does not help.
const MAX_FONT_FILES: usize = 3000;

/// A font file and the face to use in it.
pub(crate) struct FontFile {
    data: Vec<u8>,
    index: u32,
}

impl FontFile {
    pub(crate) fn font(&self) -> Option<FontRef<'_>> {
        FontRef::try_from_slice_and_index(&self.data, self.index).ok()
    }

    fn covers(&self, text: &str) -> bool {
        self.font().is_some_and(|font| {
            text.chars()
                .all(|c| c.is_whitespace() || font.glyph_id(c).0 != 0)
        })
    }
}

fn read_font(path: &Path, index: u32) -> Option<FontFile> {
    let data = std::fs::read(path).ok()?;
    let file = FontFile { data, index };
    let usable = file.font().is_some();
    usable.then_some(file)
}

/// The file fontconfig picks for a pattern, if fontconfig is installed.
fn fontconfig_match(pattern: &str) -> Option<(PathBuf, u32)> {
    let out = Command::new("fc-match")
        .args(["-f", "%{file}\n%{index}\n", pattern])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let mut lines = text.lines();
    let path = PathBuf::from(lines.next()?.trim());
    let index = lines
        .next()
        .and_then(|l| l.trim().parse().ok())
        .unwrap_or(0);
    path.is_file().then_some((path, index))
}

fn font_files() -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending: Vec<PathBuf> = FONT_DIRECTORIES.iter().map(PathBuf::from).collect();
    if let Some(home) = std::env::var_os("HOME") {
        pending.push(Path::new(&home).join(".local/share/fonts"));
        pending.push(Path::new(&home).join(".fonts"));
    }
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| matches!(e.to_lowercase().as_str(), "ttf" | "otf" | "ttc"))
            {
                found.push(path);
                if found.len() >= MAX_FONT_FILES {
                    return found;
                }
            }
        }
    }
    found
}

/// A font that has every character of `text`.
pub(crate) fn find_font(text: &str) -> Option<FontFile> {
    for pattern in ["sans:lang=ko", "sans-serif:lang=ko", "sans"] {
        if let Some((path, index)) = fontconfig_match(pattern) {
            if let Some(file) = read_font(&path, index) {
                if file.covers(text) {
                    return Some(file);
                }
            }
        }
    }
    for path in font_files() {
        // A collection holds several faces; the first is enough for a banner.
        if let Some(file) = read_font(&path, 0) {
            if file.covers(text) {
                return Some(file);
            }
        }
    }
    None
}

/// The text and a font that can draw it.
pub(super) fn banner_font() -> Option<(&'static str, FontFile)> {
    let (text, fallback) = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        (
            "a11y-autopilot이 마우스와 키보드를 사용 중입니다. 키·클릭 감지는 세션 지원에 따라 달라집니다.",
            "a11y-autopilot is using the mouse and keyboard. Key and click detection depends on the session.",
        )
    } else {
        (BANNER_TEXT, FALLBACK_TEXT)
    };
    find_font(text)
        .map(|f| (text, f))
        .or_else(|| find_font(fallback).map(|f| (fallback, f)))
}

/// Anti-aliased text on the strip's color: `width * height` RGB triples.
pub(super) fn render_text(font: &FontRef<'_>, text: &str, height: u32) -> (u32, Vec<(u8, u8, u8)>) {
    let scale = PxScale::from(FONT_PX);
    let scaled = font.as_scaled(scale);
    let padding = 12.0;
    let advance: f32 = text
        .chars()
        .map(|c| scaled.h_advance(font.glyph_id(c)))
        .sum();
    let width = (advance + 2.0 * padding).ceil().max(1.0) as u32;
    let mut pixels = vec![BACKGROUND; (width * height) as usize];
    let baseline = (height as f32 + scaled.ascent() + scaled.descent()) / 2.0;
    let mut pen = padding;
    for c in text.chars() {
        let id = font.glyph_id(c);
        let glyph = id.with_scale_and_position(scale, point(pen, baseline));
        pen += scaled.h_advance(id);
        let Some(outline) = font.outline_glyph(glyph) else {
            continue;
        };
        let bounds = outline.px_bounds();
        outline.draw(|gx, gy, coverage| {
            let px = bounds.min.x as i32 + gx as i32;
            let py = bounds.min.y as i32 + gy as i32;
            if px < 0 || py < 0 || px >= width as i32 || py >= height as i32 {
                return;
            }
            let at = &mut pixels[(py as u32 * width + px as u32) as usize];
            let mix = |bg: u8, fg: u8| {
                (f32::from(bg) * (1.0 - coverage) + f32::from(fg) * coverage).round() as u8
            };
            *at = (
                mix(at.0, FOREGROUND.0),
                mix(at.1, FOREGROUND.1),
                mix(at.2, FOREGROUND.2),
            );
        });
    }
    (width, pixels)
}

/// How a pixel is written for the X server's TrueColor visual.
struct PixelFormat {
    red: u32,
    green: u32,
    blue: u32,
    /// Bytes of a pixel (4 for the common 24-bit depth in 32 bits).
    bytes: usize,
    msb_first: bool,
}

impl PixelFormat {
    fn shift(mask: u32) -> u32 {
        mask.trailing_zeros()
    }

    fn channel(value: u8, mask: u32) -> u32 {
        let bits = (mask >> Self::shift(mask)).count_ones();
        (u32::from(value) >> (8 - bits.min(8))) << Self::shift(mask)
    }

    fn pixel(&self, (r, g, b): (u8, u8, u8)) -> u32 {
        Self::channel(r, self.red) | Self::channel(g, self.green) | Self::channel(b, self.blue)
    }

    fn bytes_of(&self, rgb: &[(u8, u8, u8)]) -> Vec<u8> {
        let mut out = Vec::with_capacity(rgb.len() * self.bytes);
        for &p in rgb {
            let value = self.pixel(p);
            let all = if self.msb_first {
                value.to_be_bytes()
            } else {
                value.to_le_bytes()
            };
            if self.msb_first {
                out.extend_from_slice(&all[4 - self.bytes..]);
            } else {
                out.extend_from_slice(&all[..self.bytes]);
            }
        }
        out
    }
}

fn pixel_format(conn: &RustConnection, screen_num: usize) -> Option<PixelFormat> {
    let setup = conn.setup();
    let screen = &setup.roots[screen_num];
    let visual = screen
        .allowed_depths
        .iter()
        .flat_map(|d| d.visuals.iter())
        .find(|v| v.visual_id == screen.root_visual)?;
    let format = setup
        .pixmap_formats
        .iter()
        .find(|f| f.depth == screen.root_depth)?;
    if visual.red_mask == 0 || visual.green_mask == 0 || visual.blue_mask == 0 {
        return None;
    }
    let bytes = usize::from(format.bits_per_pixel) / 8;
    (bytes == 4 || bytes == 3).then_some(PixelFormat {
        red: visual.red_mask,
        green: visual.green_mask,
        blue: visual.blue_mask,
        bytes,
        msb_first: setup.image_byte_order == ImageOrder::MSB_FIRST,
    })
}

struct Strip {
    window: Window,
    width: u16,
    /// The text image and its width, drawn in the middle of the strip.
    image: Option<(u32, Vec<u8>)>,
}

fn draw(
    conn: &RustConnection,
    gc: u32,
    depth: u8,
    strip: &Strip,
) -> Result<(), x11rb::errors::ConnectionError> {
    if let Some((image_width, data)) = &strip.image {
        let x = (i32::from(strip.width) - *image_width as i32) / 2;
        conn.put_image(
            ImageFormat::Z_PIXMAP,
            strip.window,
            gc,
            *image_width as u16,
            STRIP_HEIGHT,
            x.max(0) as i16,
            0,
            0,
            depth,
            data,
        )?;
    }
    conn.flush()
}

/// `what: error`, for the messages of a failed start.
fn failed(what: &str, error: impl std::fmt::Display) -> String {
    format!("{what}: {error}")
}

struct XBanner {
    conn: RustConnection,
    gc: u32,
    depth: u8,
    strips: Vec<Strip>,
}

fn map(font: Option<&(&str, FontFile)>) -> Result<XBanner, String> {
    let (conn, screen_num) =
        super::x11::connect().map_err(|e| failed("cannot connect to the X server", e))?;
    let (root, depth) = {
        let screen = &conn.setup().roots[screen_num];
        (screen.root, screen.root_depth)
    };
    let format = pixel_format(&conn, screen_num);
    let background = format.as_ref().map_or(0x00d6_3814, |f| f.pixel(BACKGROUND));

    // The text image does not depend on the monitor, only the strip's width does.
    let rendered = match (&format, font) {
        (Some(format), Some((text, file))) => file.font().map(|font| {
            let (width, rgb) = render_text(&font, text, u32::from(STRIP_HEIGHT));
            (width, format.bytes_of(&rgb))
        }),
        _ => None,
    };

    let monitors: Vec<(i16, i16, u16)> = conn
        .randr_get_monitors(root, true)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.monitors.iter().map(|m| (m.x, m.y, m.width)).collect())
        .filter(|m: &Vec<_>| !m.is_empty())
        .unwrap_or_else(|| {
            let screen = &conn.setup().roots[screen_num];
            vec![(0, 0, screen.width_in_pixels)]
        });

    let utf8_string = conn
        .intern_atom(false, b"UTF8_STRING")
        .map_err(|e| failed("X request", e))?
        .reply()
        .map_err(|e| failed("X request", e))?
        .atom;
    let net_wm_name = conn
        .intern_atom(false, b"_NET_WM_NAME")
        .map_err(|e| failed("X request", e))?
        .reply()
        .map_err(|e| failed("X request", e))?
        .atom;

    let gc = conn.generate_id().map_err(|e| failed("X request", e))?;
    conn.create_gc(gc, root, &CreateGCAux::new())
        .map_err(|e| failed("X request", e))?;

    let mut strips = Vec::new();
    for (x, y, width) in monitors {
        let window = conn.generate_id().map_err(|e| failed("X request", e))?;
        conn.create_window(
            COPY_FROM_PARENT as u8,
            window,
            root,
            x,
            y,
            width,
            STRIP_HEIGHT,
            0,
            WindowClass::INPUT_OUTPUT,
            COPY_FROM_PARENT,
            &CreateWindowAux::new()
                .override_redirect(1)
                .background_pixel(background)
                .event_mask(EventMask::EXPOSURE),
        )
        .map_err(|e| failed("cannot create the banner window", e))?;
        conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            WINDOW_NAME.as_bytes(),
        )
        .map_err(|e| failed("X request", e))?;
        conn.change_property8(
            PropMode::REPLACE,
            window,
            net_wm_name,
            utf8_string,
            WINDOW_NAME.as_bytes(),
        )
        .map_err(|e| failed("X request", e))?;
        // An empty input region: pointer events pass through to what is below.
        conn.shape_rectangles(
            shape::SO::SET,
            shape::SK::INPUT,
            xproto::ClipOrdering::UNSORTED,
            window,
            0,
            0,
            &[] as &[Rectangle],
        )
        .map_err(|e| {
            failed(
                "the SHAPE extension is needed so that clicks pass through the banner",
                e,
            )
        })?
        .check()
        .map_err(|e| {
            failed(
                "the SHAPE extension is needed so that clicks pass through the banner",
                e,
            )
        })?;
        conn.map_window(window)
            .map_err(|e| failed("X request", e))?;
        conn.configure_window(
            window,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        )
        .map_err(|e| failed("X request", e))?;
        strips.push(Strip {
            window,
            width,
            image: rendered.clone(),
        });
    }
    conn.flush().map_err(|e| failed("X request", e))?;
    for strip in &strips {
        draw(&conn, gc, depth, strip).map_err(|e| failed("X request", e))?;
    }
    let visibility = strips
        .iter()
        .map(|strip| conn.get_window_attributes(strip.window))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| failed("checking the visible banner", e))?;
    for cookie in visibility {
        if cookie
            .reply()
            .map_err(|e| failed("checking the visible banner", e))?
            .map_state
            != xproto::MapState::VIEWABLE
        {
            return Err("X11 did not map a takeover banner".into());
        }
    }
    Ok(XBanner {
        conn,
        gc,
        depth,
        strips,
    })
}

impl XBanner {
    fn repaint(&self, event: Event) -> Result<(), String> {
        if let Event::Expose(expose) = event {
            if expose.count == 0 {
                if let Some(strip) = self.strips.iter().find(|s| s.window == expose.window) {
                    draw(&self.conn, self.gc, self.depth, strip)
                        .map_err(|e| failed("drawing the banner", e))?;
                }
            }
        }
        Ok(())
    }

    fn hide(self) -> Result<(), String> {
        for strip in &self.strips {
            self.conn
                .destroy_window(strip.window)
                .map_err(|e| failed("hiding the banner", e))?;
        }
        self.conn
            .get_input_focus()
            .map_err(|e| failed("hiding the banner", e))?
            .reply()
            .map_err(|e| failed("hiding the banner", e))?;
        Ok(())
    }
}

fn show() -> Result<(), String> {
    let desktop = map(banner_font().as_ref())?;
    ready();
    while let Ok(event) = desktop.conn.wait_for_event() {
        desktop.repaint(event)?;
    }
    Ok(())
}

pub(super) fn answer(line: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{line}").and_then(|()| stdout.flush());
}

/// Waits for one command or a native display event, without polling the
/// toolkit on a timer. This is shared by both Linux banner protocols.
pub(super) fn wait_command(display: RawFd) -> Result<bool, String> {
    let mut fds = [
        libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: display,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        // SAFETY: both entries live for the duration of poll.
        let res = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if res >= 0 {
            return Ok(fds[0].revents != 0);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(failed("waiting for a banner command", error));
        }
    }
}

fn worker_x11() -> Result<(), String> {
    let font = banner_font();
    answer("idle");
    let mut command = String::new();
    let mut desktop: Option<XBanner> = None;
    loop {
        if let Some(display) = &desktop {
            while let Some(event) = display
                .conn
                .poll_for_event()
                .map_err(|e| failed("reading banner events", e))?
            {
                display.repaint(event)?;
            }
            if !wait_command(display.conn.stream().as_raw_fd())? {
                continue;
            }
        }
        command.clear();
        if std::io::stdin()
            .read_line(&mut command)
            .map_err(|e| failed("reading a banner command", e))?
            == 0
        {
            return Ok(());
        }
        match command.trim() {
            "show" if desktop.is_none() => {
                desktop = Some(map(font.as_ref())?);
                answer(READY_LINE);
            }
            "hide" if desktop.is_some() => {
                desktop.take().unwrap().hide()?;
                answer("hidden");
            }
            _ => return Err("unexpected banner command".into()),
        }
    }
}

/// Announces the mapped banner and ends the child when the parent closes stdin.
pub(super) fn ready() {
    answer(READY_LINE);
    std::thread::spawn(|| {
        let mut buffer = [0u8; 64];
        let mut stdin = std::io::stdin().lock();
        loop {
            match stdin.read(&mut buffer) {
                Ok(0) | Err(_) => std::process::exit(0),
                Ok(_) => {}
            }
        }
    });
}

/// Shows the banner until stdin is closed. Returns only on failure.
pub fn run() -> ExitCode {
    let outcome = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        super::wayland::show_banner()
    } else {
        show()
    };
    finish(outcome)
}

pub fn run_worker() -> ExitCode {
    let outcome = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        super::wayland::banner_worker()
    } else {
        worker_x11()
    };
    finish(outcome)
}

fn finish(outcome: Result<(), String>) -> ExitCode {
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            answer(&format!("error: {}", message.replace(['\r', '\n'], " ")));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb888() -> PixelFormat {
        PixelFormat {
            red: 0xff0000,
            green: 0x00ff00,
            blue: 0x0000ff,
            bytes: 4,
            msb_first: false,
        }
    }

    #[test]
    fn pixels_follow_the_visual_masks_and_the_byte_order() {
        let f = rgb888();
        assert_eq!(f.pixel((0xd6, 0x38, 0x14)), 0xd63814);
        assert_eq!(f.bytes_of(&[(1, 2, 3)]), vec![3, 2, 1, 0]);
        let be = PixelFormat {
            msb_first: true,
            ..rgb888()
        };
        assert_eq!(be.bytes_of(&[(1, 2, 3)]), vec![0, 1, 2, 3]);
        let rgb565 = PixelFormat {
            red: 0xf800,
            green: 0x07e0,
            blue: 0x001f,
            bytes: 4,
            msb_first: false,
        };
        assert_eq!(rgb565.pixel((0xff, 0xff, 0xff)), 0xffff);
        assert_eq!(rgb565.pixel((0xff, 0, 0)), 0xf800);
    }
}
