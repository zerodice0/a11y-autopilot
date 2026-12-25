use std::collections::{HashMap, VecDeque};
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
    fn tile(&mut self, id: u32, rect: Rect, pixels: &Pixels) -> Result<(), String> {
        self.show(id, rect, pixels)
    }
    fn clear(&mut self, id: u32) -> Result<(), String>;
    fn sync(&mut self) -> Result<(), String>;
    fn sync_cleared(&mut self) -> Result<(), String> {
        self.sync()
    }
    fn sync_hidden(&mut self, _area: Option<Rect>) -> Result<(), String> {
        self.sync()
    }
    fn reduced_motion(&self) -> bool;
}

struct Tile {
    rect: Rect,
    pixels: Pixels,
}

use raster::Point;
const GLIDE: Duration = Duration::from_millis(160);
const RIPPLE: Duration = Duration::from_millis(350);
const LINGER: Duration = Duration::from_millis(1500);
const TAIL: Duration = Duration::from_millis(125);

struct Cursor {
    from: Point,
    to: Point,
    start: Instant,
    last: Instant,
    painted: bool,
    path: Option<DragPath>,
    ripples: VecDeque<Instant>,
    trail: VecDeque<(Point, Instant)>,
}

fn lerp(a: Point, b: Point, t: f64) -> Point {
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
}

struct DragPath {
    points: Vec<Point>,
    distances: Vec<f64>,
    duration: Duration,
}

impl DragPath {
    fn new(points: Vec<Point>, duration: Duration) -> Self {
        // X11 and macOS pace by distance; Wayland gives each segment equal time.
        let wayland = cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some();
        let mut distances = Vec::with_capacity(points.len());
        distances.push(0.0);
        let mut length = 0.0;
        for p in points.windows(2) {
            length += if wayland { 1.0 } else { (p[1].0 - p[0].0).hypot(p[1].1 - p[0].1) };
            distances.push(length);
        }
        Self { points, distances, duration }
    }

    fn point(&self, elapsed: Duration, reduced: bool) -> Point {
        let at = (elapsed.as_secs_f64() / self.duration.as_secs_f64()).min(1.0) * self.distances.last().unwrap();
        let start = self.distances.partition_point(|d| *d <= at) - 1;
        let a = self.points[start];
        if reduced || start + 1 == self.points.len() {
            return a;
        }
        let ratio = (at - self.distances[start]) / (self.distances[start + 1] - self.distances[start]);
        lerp(a, self.points[start + 1], ratio)
    }
}

impl Cursor {
    fn point(&self, now: Instant, reduced: bool) -> Point {
        let elapsed = now.saturating_duration_since(self.start);
        if let Some(path) = &self.path {
            return path.point(elapsed, reduced);
        }
        if reduced {
            return self.to;
        }
        let t = (elapsed.as_secs_f64() / GLIDE.as_secs_f64()).min(1.0);
        lerp(self.from, self.to, t * (2.0 - t))
    }
}

struct Desktop {
    platform: Box<dyn Surfaces>,
    tiles: HashMap<u32, Tile>,
    cursor: Option<Cursor>,
    hidden: bool,
    reduced: bool,
    dark_cursor: bool,
    cursor_failed: bool,
    last_point: Option<Point>,
}

impl Desktop {
    fn event(&mut self, event: Event) -> Result<(), String> {
        let now = Instant::now();
        match event {
            Event::Tiles(cleared, tiles, deadline, confirm_clear) => {
                let check = || {
                    if deadline.is_some_and(|limit| super::monotonic_nanos() >= limit) {
                        Err("the annotation drawing deadline expired".to_string())
                    } else {
                        Ok(())
                    }
                };
                check()?;
                let confirm_clear = confirm_clear && !cleared.is_empty();
                for id in cleared {
                    check()?;
                    self.tiles.remove(&id);
                    self.platform.clear(id)?;
                }
                if !self.hidden {
                    for (id, tile) in &tiles {
                        check()?;
                        self.platform.tile(*id, tile.rect, &tile.pixels)?;
                    }
                    if confirm_clear {
                        self.platform.sync_cleared()?;
                    } else {
                        self.platform.sync()?;
                    }
                }
                self.tiles.extend(tiles);
                if let Some(cursor) = &mut self.cursor {
                    cursor.painted = false;
                }
            }
            Event::Hidden(true, area) => {
                if !self.hidden {
                    self.hidden = true;
                    for &id in self.tiles.keys() {
                        self.platform.clear(id)?;
                    }
                    self.platform.clear(CURSOR)?;
                    if let Some(cursor) = &mut self.cursor {
                        cursor.painted = false;
                    }
                }
                self.platform.sync_hidden(area)?;
            }
            Event::Hidden(false, _) if self.hidden => {
                self.hidden = false;
                for (&id, tile) in &self.tiles {
                    self.platform.tile(id, tile.rect, &tile.pixels)?;
                }
                self.platform.sync()?;
            }
            Event::Hidden(false, _) => (),
            Event::Cursor(to, count, hold) if !self.cursor_failed => {
                let previous = self.cursor.take();
                let from = previous.as_ref().map_or(self.last_point.unwrap_or(to), |c| c.point(now, self.reduced));
                let (last, mut ripples, trail) = previous.map_or_else(
                    || (now, VecDeque::new(), VecDeque::new()),
                    |c| (c.last, c.ripples, c.trail),
                );
                let pause = if from == to || self.reduced { Duration::ZERO } else { GLIDE };
                for i in 0..count.min(3) {
                    if ripples.len() >= 8 {
                        ripples.pop_front();
                    }
                    ripples.push_back(now + pause + Duration::from_millis(u64::from(i) * 100));
                }
                self.cursor = Some(Cursor {
                    from, to, start: now,
                    last: if count == 0 { last.max(now) } else { now + hold.unwrap_or_default() },
                    painted: false, path: None, ripples, trail,
                });
            }
            Event::ReleaseCursor(to) => {
                if let Some(cursor) = &mut self.cursor {
                    cursor.from = to;
                    cursor.to = to;
                    cursor.start = now;
                    cursor.last = now;
                    cursor.painted = false;
                    cursor.path = None;
                }
            }
            Event::Drag(path, duration) if !self.cursor_failed => {
                let path = DragPath::new(path, duration);
                self.cursor = Some(Cursor {
                    from: path.points[0], to: *path.points.last().unwrap(), start: now,
                    last: now + path.duration, painted: false, path: Some(path),
                    ripples: VecDeque::new(), trail: VecDeque::new(),
                });
            }
            Event::Cursor(..) | Event::Drag(..) => (),
            Event::CancelCursor => {
                self.cursor = None;
                self.platform.clear(CURSOR)?;
            }
        }
        Ok(())
    }

    fn tick(&mut self, now: Instant) {
        let Some(cursor) = &mut self.cursor else { return };
        let idle = now.saturating_duration_since(cursor.last);
        if idle >= LINGER {
            let _ = self.platform.clear(CURSOR);
            self.last_point = Some(cursor.to);
            self.cursor = None;
            return;
        }
        if self.hidden {
            return;
        }
        let (x, y) = cursor.point(now, self.reduced);
        let dragging = cursor.path.is_some() && now < cursor.last;
        let moving = dragging || (!self.reduced && cursor.from != cursor.to && now < cursor.start + GLIDE);
        cursor.ripples.retain(|time| now.saturating_duration_since(*time) < RIPPLE);
        let trail_was_visible = !cursor.trail.is_empty();
        cursor.trail.retain(|(_, time)| now.saturating_duration_since(*time) < TAIL);
        if (dragging || (moving && now < cursor.last)) && !self.reduced && cursor.trail.back().is_none_or(|(p, _)| *p != (x, y)) {
            cursor.trail.push_back(((x, y), now));
        }
        let fade = Duration::from_millis(225);
        let opacity = if self.reduced { 1.0 } else { ((LINGER - idle).as_secs_f64() / fade.as_secs_f64()).min(1.0) };
        if cursor.painted && !moving && cursor.ripples.is_empty() && !trail_was_visible && opacity == 1.0 {
            return;
        }
        let pixels = raster::cursor(
            cursor.ripples.iter().filter(|time| **time <= now).map(|time| now.duration_since(*time).as_secs_f64() / RIPPLE.as_secs_f64()),
            cursor.trail.iter().map(|&((px, py), time)| ((px-x, py-y), 1.0 - now.duration_since(time).as_secs_f64() / TAIL.as_secs_f64())),
            self.dark_cursor, dragging || now < cursor.last, opacity,
        );
        let h = raster::CURSOR_HOT;
        let rect = Rect::new(x-h, y-h, pixels.width.into(), pixels.height.into());
        if self.platform.show(CURSOR, rect, &pixels).is_err() {
            let _ = self.platform.clear(CURSOR);
            self.cursor = None;
            self.cursor_failed = true;
        } else if let Some(cursor) = &mut self.cursor {
            // Moving/rippling frames are not the final resting image.
            cursor.painted = !moving && cursor.ripples.is_empty() && cursor.trail.is_empty();
        }
    }
}

enum Event {
    Tiles(Vec<u32>, Vec<(u32, Tile)>, Option<u64>, bool),
    Hidden(bool, Option<Rect>),
    Cursor(Point, u32, Option<Duration>),
    ReleaseCursor(Point),
    Drag(Vec<Point>, Duration),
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
        Some("tiles") => {
            let entries = |i| value(i)?.as_array().ok_or("invalid tile list");
            let id = |v: &Value| v.as_u64().and_then(|n| u32::try_from(n).ok()).filter(|&n| n != CURSOR).ok_or("invalid tile id");
            let cleared = entries(1)?.iter().map(id).collect::<Result<Vec<_>, _>>()?;
            let mut tiles = Vec::new();
            let mut size = 0;
            for entry in entries(2)? {
                let v = entry.as_array().filter(|a| a.len() == 5).ok_or("invalid tile header")?;
                let (width, height) = (v[3].as_u64().unwrap_or(0), v[4].as_u64().unwrap_or(0));
                if !(1..=256).contains(&width) || !(1..=256).contains(&height) {
                    return Err("invalid overlay tile size".into());
                }
                size += width * height;
                if size > 16 * 1024 * 1024 {
                    return Err("too many tile pixels".into());
                }
                let (x, y) = (v[1].as_f64().ok_or("invalid tile x")?, v[2].as_f64().ok_or("invalid tile y")?);
                let rect = Rect::new(x, y, width as f64, height as f64);
                let mut rgba = vec![0; (width * height * 4) as usize];
                input.read_exact(&mut rgba).map_err(|e| e.to_string())?;
                tiles.push((id(&v[0])?, Tile { rect, pixels: Pixels { width: width as u32, height: height as u32, rgba } }));
            }
            Event::Tiles(cleared, tiles, data.get(3).and_then(Value::as_u64), data.get(4).and_then(Value::as_bool).unwrap_or(false))
        }
        Some("hidden") => {
            let area = data.get(2).filter(|v| !v.is_null()).map(|v| {
                let [x, y, w, h] = serde_json::from_value::<[f64; 4]>(v.clone()).map_err(|e| e.to_string())?;
                Ok::<_, String>(Rect::new(x, y, w, h))
            }).transpose()?;
            Event::Hidden(boolean(1)?, area)
        }
        Some("cursor") => Event::Cursor((num(1)?, num(2)?), uint(3)?, value(4)?.as_u64().map(Duration::from_millis)),
        Some("release_cursor") => Event::ReleaseCursor((num(1)?, num(2)?)),
        Some("drag") => {
            let duration = Duration::from_millis(u64::from(uint(1)?));
            if duration.is_zero() {
                return Err("invalid cursor drag duration".into());
            }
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
        tiles: HashMap::new(),
        cursor: None,
        hidden: false,
        reduced,
        dark_cursor: std::env::var_os("A11Y_AUTOPILOT_CURSOR_STYLE")
            .is_some_and(|style| style == "umbra" || style == "dark"),
        cursor_failed: false,
        last_point: None,
    };
    if reduced {
        let mut out = std::io::stdout().lock();
        writeln!(out, "ready reduced-motion").map_err(|e| e.to_string())?;
        out.flush().map_err(|e| e.to_string())?;
    } else {
        reply(Ok(()));
    }
    loop {
        let timeout = Duration::from_millis(if desktop.cursor.is_some() { 25 } else { 50 });
        match rx.recv_timeout(timeout) {
            Ok(event) => {
                let acknowledge = !matches!(
                    event,
                    Event::Cursor(..) | Event::ReleaseCursor(..) | Event::Drag(..) | Event::CancelCursor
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

#[cfg(test)]
mod tests {
    use super::*;

    struct NeverPaint;

    impl Surfaces for NeverPaint {
        fn show(&mut self, _: u32, _: Rect, _: &Pixels) -> Result<(), String> {
            panic!("expired work must not touch the compositor")
        }
        fn clear(&mut self, _: u32) -> Result<(), String> {
            panic!("expired work must not remove an existing surface")
        }
        fn sync(&mut self) -> Result<(), String> {
            panic!("expired work must not touch the compositor")
        }
        fn reduced_motion(&self) -> bool { false }
    }

    #[test]
    fn expired_edit_never_reaches_the_compositor() {
        let mut desktop = Desktop {
            platform: Box::new(NeverPaint),
            tiles: HashMap::new(),
            cursor: None,
            hidden: false,
            reduced: false,
            dark_cursor: false,
            cursor_failed: false,
            last_point: None,
        };
        let tile = Tile { rect: Rect::new(0.0, 0.0, 1.0, 1.0), pixels: Pixels::new(1, 1, vec![255; 4]).unwrap() };
        let error = desktop.event(Event::Tiles(vec![1], vec![(2, tile)], Some(0), false)).unwrap_err();
        assert!(error.contains("deadline expired"));
        assert!(desktop.tiles.is_empty());
    }
}
