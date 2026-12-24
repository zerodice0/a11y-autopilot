use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::backend::Rect;
use crate::image::Pixels;

use super::{raster, CURSOR};

/// Window systems can acknowledge an unmap before the compositor or newly
/// exposed clients repaint. Only wait when a surface recently went away.
#[derive(Default)]
pub(crate) struct Repaint(Option<Instant>);

impl Repaint {
    pub(crate) fn removed(&mut self) {
        self.0 = Some(Instant::now());
    }

    pub(crate) fn wait(&mut self) {
        if let Some(removed) = self.0.take() {
            let left = Duration::from_millis(50).saturating_sub(removed.elapsed());
            if !left.is_zero() {
                std::thread::sleep(left);
            }
        }
    }
}

pub(crate) trait Surfaces {
    fn show(&mut self, id: u32, rect: Rect, pixels: &Pixels) -> Result<(), String>;
    fn clear(&mut self, id: u32) -> Result<(), String>;
    fn sync(&mut self) -> Result<(), String>;
    fn sync_hidden(&mut self) -> Result<(), String> {
        self.sync()
    }
    fn reduced_motion(&self) -> bool;
}

struct Mark {
    rect: Rect,
    pixels: Pixels,
    until: Instant,
}

struct Cursor {
    from: (f64, f64),
    to: (f64, f64),
    start: Instant,
    click: bool,
    painted: bool,
    path: Option<(Vec<raster::Point>, Duration)>,
}

impl Cursor {
    fn point(&self, now: Instant, reduced: bool) -> (f64, f64) {
        let elapsed = now.saturating_duration_since(self.start);
        if let Some((path, duration)) = &self.path {
            let segments = path.len() - 1;
            let t = (elapsed.as_secs_f64() / duration.as_secs_f64()).min(1.0) * segments as f64;
            let i = t.floor() as usize;
            if reduced || i == segments {
                return path[i];
            }
            let (a, b) = (path[i], path[i + 1]);
            let t = t.fract();
            return (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
        }
        if reduced {
            return self.to;
        }
        let t = (now.saturating_duration_since(self.start).as_secs_f64() / 0.10).min(1.0);
        let ease = t * (2.0 - t);
        (
            self.from.0 + (self.to.0 - self.from.0) * ease,
            self.from.1 + (self.to.1 - self.from.1) * ease,
        )
    }
}

struct Desktop {
    platform: Box<dyn Surfaces>,
    marks: HashMap<u32, Mark>,
    cursor: Option<Cursor>,
    hidden: bool,
    reduced: bool,
}

impl Desktop {
    fn event(&mut self, event: Event) -> Result<(), String> {
        let now = Instant::now();
        match event {
            Event::Show(id, mark) => {
                self.marks.remove(&id);
                self.platform.clear(id)?;
                if !self.hidden {
                    if let Err(e) = self
                        .platform
                        .show(id, mark.rect, &mark.pixels)
                        .and_then(|()| self.platform.sync())
                    {
                        let _ = self.platform.clear(id);
                        return Err(e);
                    }
                }
                self.marks.insert(id, mark);
            }
            Event::Clear(id) => {
                self.marks.remove(&id);
                self.platform.clear(id)?;
                self.platform.sync()?;
            }
            Event::Hidden(hide) if self.hidden != hide => {
                self.hidden = hide;
                if hide {
                    for &id in self.marks.keys() {
                        self.platform.clear(id)?;
                    }
                    self.platform.clear(CURSOR)?;
                    if let Some(cursor) = &mut self.cursor {
                        cursor.painted = false;
                    }
                    self.platform.sync_hidden()?;
                } else {
                    for (&id, mark) in &self.marks {
                        if now < mark.until {
                            self.platform.show(id, mark.rect, &mark.pixels)?;
                        }
                    }
                    self.platform.sync()?;
                }
            }
            Event::Hidden(_) => (),
            Event::Cursor(x, y, click) => {
                let to = (x, y);
                let from = self
                    .cursor
                    .as_ref()
                    .map_or(to, |c| c.point(now, self.reduced));
                self.cursor = Some(Cursor {
                    from,
                    to,
                    start: now,
                    click,
                    painted: false,
                    path: None,
                });
            }
            Event::Drag(path, duration) => {
                self.cursor = Some(Cursor {
                    from: path[0],
                    to: *path.last().unwrap(),
                    start: now,
                    click: false,
                    painted: false,
                    path: Some((path, duration)),
                });
            }
            Event::CancelCursor => {
                self.cursor = None;
                self.platform.clear(CURSOR)?;
            }
        }
        Ok(())
    }

    fn tick(&mut self, now: Instant) {
        self.marks.retain(|&id, mark| {
            if now < mark.until {
                return true;
            }
            let _ = self.platform.clear(id);
            false
        });
        if let Some(cursor) = &mut self.cursor {
            let elapsed = now.saturating_duration_since(cursor.start).as_secs_f64();
            let drag_seconds = cursor.path.as_ref().map_or(0.0, |(_, d)| d.as_secs_f64());
            if elapsed >= drag_seconds + 1.5 {
                let _ = self.platform.clear(CURSOR);
                self.cursor = None;
            } else if !self.hidden {
                let ripple = cursor.click && elapsed < 0.36;
                let moving = elapsed < drag_seconds
                    || (!self.reduced && cursor.from != cursor.to && elapsed < 0.10);
                if !cursor.painted || ripple || moving {
                    let (x, y) = cursor.point(now, self.reduced);
                    let pixels = raster::cursor(ripple.then_some(elapsed / 0.36));
                    let h = raster::CURSOR_HOT;
                    let rect = Rect::new(x - h, y - h, pixels.width.into(), pixels.height.into());
                    if self.platform.show(CURSOR, rect, &pixels).is_err() {
                        let _ = self.platform.clear(CURSOR);
                        self.cursor = None;
                    } else if let Some(c) = &mut self.cursor {
                        c.painted = !moving && !ripple;
                    }
                }
            }
        }
    }
}

enum Event {
    Show(u32, Mark),
    Clear(u32),
    Hidden(bool),
    Cursor(f64, f64, bool),
    Drag(Vec<raster::Point>, Duration),
    CancelCursor,
}

fn read(input: &mut impl BufRead, line: &mut String) -> Result<Option<Event>, String> {
    line.clear();
    if input.read_line(line).map_err(|e| e.to_string())? == 0 {
        return Ok(None);
    }
    let data: Vec<Value> = serde_json::from_str(line).map_err(|e| e.to_string())?;
    let value = |i: usize| data.get(i).ok_or("missing overlay argument");
    let uint = |i| {
        value(i)?
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or("invalid overlay integer")
    };
    let num = |i| value(i)?.as_f64().ok_or("invalid overlay coordinate");
    let boolean = |i| value(i)?.as_bool().ok_or("invalid overlay flag");
    let event = match value(0)?.as_str() {
        Some("show") => {
            let rect = Rect::new(num(2)?, num(3)?, num(4)?, num(5)?);
            let (width, height) = (uint(6)?, uint(7)?);
            let length = u64::from(width) * u64::from(height);
            if !rect.is_usable() || length == 0 || length > 16 * 1024 * 1024 {
                return Err("invalid overlay surface size".into());
            }
            let until = Instant::now() + Duration::from_millis(uint(8)?.into());
            let mut rgba = vec![0; length as usize * 4];
            input.read_exact(&mut rgba).map_err(|e| e.to_string())?;
            Event::Show(
                uint(1)?,
                Mark {
                    rect,
                    pixels: Pixels {
                        width,
                        height,
                        rgba,
                    },
                    until,
                },
            )
        }
        Some("clear") => Event::Clear(uint(1)?),
        Some("hidden") => Event::Hidden(boolean(1)?),
        Some("cursor") => Event::Cursor(num(1)?, num(2)?, boolean(3)?),
        Some("drag") => {
            let duration = Duration::from_millis(u64::from(uint(1)?.max(1)));
            let path = value(2)?
                .as_array()
                .ok_or("invalid cursor path")?
                .iter()
                .map(|p| {
                    let p = p
                        .as_array()
                        .filter(|p| p.len() == 2)
                        .ok_or("invalid cursor point")?;
                    Ok::<_, &str>((
                        p[0].as_f64().ok_or("invalid cursor x")?,
                        p[1].as_f64().ok_or("invalid cursor y")?,
                    ))
                })
                .collect::<Result<Vec<_>, _>>()?;
            if path.len() < 2 {
                return Err("the cursor path needs two points".into());
            }
            Event::Drag(path, duration)
        }
        Some("cancel_cursor") => Event::CancelCursor,
        _ => return Err("unknown overlay command".into()),
    };
    Ok(Some(event))
}

pub(super) fn reply(result: Result<(), String>) {
    let mut out = std::io::stdout().lock();
    let _ = match result {
        Ok(()) => writeln!(out, "{}", crate::banner::READY_LINE),
        Err(error) => writeln!(out, "error: {}", error.replace(['\n', '\r'], " ")),
    };
    let _ = out.flush();
}

pub(super) fn run() -> Result<(), String> {
    let (tx, rx) = mpsc::sync_channel(64);
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        let mut line = String::new();
        loop {
            match read(&mut input, &mut line) {
                Ok(Some(event)) => {
                    if tx.send(event).is_err() {
                        break;
                    }
                }
                Ok(None) => std::process::exit(0),
                Err(error) => {
                    reply(Err(error));
                    std::process::exit(1);
                }
            }
        }
    });
    #[cfg(target_os = "linux")]
    let platform = crate::backend::linux::banner::annotation_surfaces()?;
    #[cfg(target_os = "macos")]
    let platform = crate::backend::macos::banner::annotation_surfaces()?;
    let reduced = platform.reduced_motion();
    let mut desktop = Desktop {
        platform,
        marks: HashMap::new(),
        cursor: None,
        hidden: false,
        reduced,
    };
    reply(Ok(()));
    loop {
        let timeout = Duration::from_millis(if desktop.cursor.is_some() { 25 } else { 50 });
        match rx.recv_timeout(timeout) {
            Ok(event) => {
                let acknowledge = !matches!(
                    event,
                    Event::Cursor(..) | Event::Drag(..) | Event::CancelCursor
                );
                let result = desktop.event(event);
                if acknowledge {
                    reply(result);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
        desktop.tick(Instant::now());
        #[cfg(target_os = "macos")]
        {
            use core_foundation_sys::runloop::{kCFRunLoopDefaultMode, CFRunLoopRunInMode};
            // Service AppKit after the stdio wait so windows and Spaces can update.
            unsafe {
                CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.0001, false as u8);
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn linux_reduced_motion() -> bool {
    let setting = |binary: &str, args: &[&str], expected: &str| {
        std::process::Command::new(binary)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .is_some_and(|out| {
                out.status.success()
                    && std::str::from_utf8(&out.stdout).is_ok_and(|s| s.trim() == expected)
            })
    };
    // Read only; neither tool changes the desktop's animation preference.
    setting(
        "kreadconfig6",
        &[
            "--file",
            "kdeglobals",
            "--group",
            "KDE",
            "--key",
            "AnimationDurationFactor",
        ],
        "0",
    ) || setting(
        "gsettings",
        &["get", "org.gnome.desktop.interface", "enable-animations"],
        "false",
    )
}
