use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::raster::{self, Canvas, Point, Shape, Style};
use crate::backend::Rect;
use crate::image::Pixels;

pub(crate) const MARK_LIMIT: usize = 16_384;
pub(crate) const POINT_LIMIT: usize = 2_048;
pub(crate) const SCENE_POINTS: usize = 262_144;
pub(crate) const COMMAND_BYTES: usize = 8 * 1024 * 1024;
const DRAW_AREA: u64 = 32 * 1024 * 1024;
const TILE: u32 = 256;
const FADE: Duration = Duration::from_millis(180);

pub(crate) type MarkId = u64;
type Tile = (u32, u32);

#[derive(Clone)]
pub(crate) struct Mark {
    kind: &'static str,
    parts: Vec<(Shape, Style)>,
    bounds: Rect,
    points: usize,
}

impl Mark {
    pub(crate) fn new(kind: &'static str, parts: Vec<(Shape, Style)>) -> Self {
        let bounds = parts.iter().map(|(s, p)| s.bounds(*p)).reduce(raster::union).unwrap();
        let points = parts.iter().map(|(s, _)| s.points()).sum();
        Self { kind, parts, bounds, points }
    }

    pub(crate) fn points(&self) -> usize {
        self.points
    }

    fn area(&self, size: (u32, u32), offset: Option<Point>) -> u64 {
        let (w, h) = (f64::from(size.0), f64::from(size.1));
        self.parts.iter().map(|(shape, style)| {
            let r = shape.bounds(*style);
            let (width, height) = if let Some(offset) = offset {
                let r = raster::shifted(r, offset);
                ((r.x+r.width).ceil().clamp(0.0, w) - r.x.floor().clamp(0.0, w),
                 (r.y+r.height).ceil().clamp(0.0, h) - r.y.floor().clamp(0.0, h))
            } else {
                // Reserve the largest on-screen footprint during an animated move.
                ((r.width.ceil()+1.0).min(w), (r.height.ceil()+1.0).min(h))
            };
            width as u64 * height as u64
        }).sum()
    }

    fn draw(&self, canvas: &mut Canvas, offset: Point, opacity: f64, reveal: f64, check: &impl Fn() -> Result<(), String>) -> Result<(), String> {
        for (shape, style) in &self.parts {
            let mut style = *style;
            style.color[3] = (f64::from(style.color[3]) * opacity).round() as u8;
            if style.color[3] != 0 {
                canvas.draw_checked(shape, style, offset, reveal, check)?;
            }
        }
        Ok(())
    }
}

pub(crate) fn render(marks: Vec<Mark>, width: u32, height: u32, check: &impl Fn() -> Result<(), String>) -> Result<Pixels, String> {
    let mut scene = Scene::new(width, height)?;
    let now = Instant::now();
    scene.edit(Edit::Replace(marks, Duration::ZERO), &AtomicU64::new(0), now, false, check)?;
    let mut pixels = Canvas::new(width, height)?.finish();
    let stride = width as usize * 4;
    for tile in scene.take_dirty() {
        if let Some(((x, y), image)) = scene.tile(tile, now, check)? {
            let offset = y as usize * stride + x as usize * 4;
            let bytes = image.width as usize * 4;
            for (y, row) in image.rgba.chunks_exact(bytes).enumerate() {
                let start = offset + y * stride;
                pixels.rgba[start..start + bytes].copy_from_slice(row);
            }
        }
    }
    check()?;
    Ok(pixels)
}

pub(crate) enum Edit {
    Replace(Vec<Mark>, Duration),
    Add(Vec<Mark>, Option<Duration>),
    Remove(Vec<MarkId>),
    Move(Vec<MarkId>, Point),
    Duplicate(Vec<MarkId>, Point),
    Erase(Point),
    Pick(Point),
    List,
    Clear,
}

impl Edit {
    pub(super) fn is_query(&self) -> bool {
        matches!(self, Self::Pick(_) | Self::List)
    }

    pub(super) fn duration(&self) -> Option<Duration> {
        match self {
            Self::Replace(_, time) => Some(*time),
            Self::Add(_, time) => *time,
            _ => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct Receipt {
    pub ids: Vec<MarkId>,
    pub marks: Vec<(MarkId, &'static str)>,
    pub presented: bool,
    pub duration: Option<Duration>,
}

struct Entry {
    mark: Mark,
    // Settled offset. A moving entry is indexed at its current rendered offset.
    offset: Point,
    painted: Point,
    effect: Option<(Instant, Effect)>,
}

#[derive(Clone, Copy)]
enum Effect {
    Reveal,
    Slide(Point),
    Fade,
}

impl Entry {
    fn area_offset(&self) -> Option<Point> {
        (!matches!(self.effect, Some((_, Effect::Slide(_))))).then_some(self.offset)
    }

    fn motion(&self, now: Instant) -> (Point, f64, f64, bool) {
        let Some((start, effect)) = self.effect else {
            return (self.offset, 1.0, 1.0, true);
        };
        let duration = match effect {
            Effect::Reveal => Duration::from_millis(300),
            Effect::Slide(_) => Duration::from_millis(200),
            Effect::Fade => FADE,
        };
        let t = (now.saturating_duration_since(start).as_secs_f64() / duration.as_secs_f64()).min(1.0);
        let ease = 1.0 - (1.0 - t).powi(3);
        match effect {
            Effect::Reveal => (self.offset, ease, t, t == 1.0),
            Effect::Slide((x, y)) => ((x + (self.offset.0 - x) * ease, y + (self.offset.1 - y) * ease), 1.0, 1.0, t == 1.0),
            Effect::Fade => (self.offset, 1.0 - t, 1.0, t == 1.0),
        }
    }
}

pub(super) struct Scene {
    size: (u32, u32),
    entries: BTreeMap<MarkId, Entry>,
    occupied: BTreeMap<Tile, BTreeSet<MarkId>>,
    dirty: BTreeSet<Tile>,
    active: BTreeSet<MarkId>,
    points: usize,
    // A stable surface across edits; allocate only for tiles with painted pixels.
    pub tiles: BTreeMap<Tile, u32>,
}

impl Scene {
    pub(super) fn new(width: u32, height: u32) -> Result<Self, String> {
        if width == 0 || height == 0 || width > 16384 || height > 16384 || u64::from(width) * u64::from(height) > 16 * 1024 * 1024 {
            return Err("overlay dimensions exceed the supported raster size".into());
        }
        Ok(Self { size: (width, height), entries: BTreeMap::new(), occupied: BTreeMap::new(), dirty: BTreeSet::new(), active: BTreeSet::new(), points: 0, tiles: BTreeMap::new() })
    }

    pub(super) fn animating(&self) -> bool {
        !self.active.is_empty()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn tile_range(size: (u32, u32), r: Rect) -> impl Iterator<Item = Tile> {
        let x0 = (r.x.floor() as u32).min(size.0) / TILE;
        let x1 = (((r.x + r.width).ceil() as u32).min(size.0)).div_ceil(TILE);
        let y0 = (r.y.floor() as u32).min(size.1) / TILE;
        let y1 = (((r.y + r.height).ceil() as u32).min(size.1)).div_ceil(TILE);
        (y0..y1).flat_map(move |y| (x0..x1).map(move |x| (x, y)))
    }

    fn index(&mut self, id: MarkId, r: Rect, insert: bool) {
        for tile in Self::tile_range(self.size, r) {
            if insert {
                self.occupied.entry(tile).or_default().insert(id);
            } else if let Some(ids) = self.occupied.get_mut(&tile) {
                ids.remove(&id);
                if ids.is_empty() {
                    self.occupied.remove(&tile);
                }
            }
            self.dirty.insert(tile);
        }
    }

    fn is_live(&self, id: MarkId) -> bool {
        self.entries.get(&id).is_some_and(|entry| !matches!(entry.effect, Some((_, Effect::Fade))))
    }

    fn pick(&self, (x, y): Point, check: &impl Fn() -> Result<(), String>) -> Result<Option<MarkId>, String> {
        if x < 0.0 || y < 0.0 || x >= f64::from(self.size.0) || y >= f64::from(self.size.1) {
            return Ok(None);
        }
        let tile = (x as u32 / TILE, y as u32 / TILE);
        let hit = |id: MarkId| -> Result<bool, String> {
            check()?;
            let entry = &self.entries[&id];
            let r = raster::shifted(entry.mark.bounds, entry.offset);
            if !self.is_live(id) || !r.contains(x, y) {
                return Ok(false);
            }
            let mut pixel = Canvas::at(1, 1, (x - 0.5, y - 0.5)).unwrap();
            entry.mark.draw(&mut pixel, entry.offset, 1.0, 1.0, check)?;
            Ok(pixel.finish().rgba[3] != 0)
        };
        let mut indexed = None;
        if let Some(ids) = self.occupied.get(&tile) {
            for &id in ids.iter().rev() {
                if hit(id)? {
                    indexed = Some(id);
                    break;
                }
            }
        }
        // Active slides may not be indexed at their settled position yet.
        for &id in self.active.iter().rev().take_while(|&&id| indexed.is_none_or(|other| id > other)) {
            if hit(id)? {
                return Ok(Some(id));
            }
        }
        Ok(indexed)
    }

    fn check_ids(&self, ids: &[MarkId]) -> Result<Vec<MarkId>, String> {
        let mut unique = BTreeSet::new();
        for &id in ids {
            if !self.is_live(id) {
                return Err(format!("unknown_mark: no annotation with id {id}"));
            }
            unique.insert(id);
        }
        Ok(unique.into_iter().collect())
    }

    pub(super) fn edit(&mut self, edit: Edit, next: &AtomicU64, now: Instant, animate: bool, check: &impl Fn() -> Result<(), String>) -> Result<Receipt, String> {
        check()?;
        let mut receipt = Receipt { duration: edit.duration(), ..Default::default() };
        match edit {
            Edit::Pick(at) => receipt.ids.extend(self.pick(at, check)?),
            Edit::List => receipt.marks.extend(self.entries.iter().filter(|(&id, _)| self.is_live(id)).map(|(&id, entry)| (id, entry.mark.kind))),
            Edit::Erase(at) => {
                if let Some(id) = self.pick(at, check)? {
                    self.remove(id, now, animate);
                    receipt.ids.push(id);
                }
            }
            Edit::Remove(ids) => {
                receipt.ids = self.check_ids(&ids)?;
                for &id in &receipt.ids {
                    self.remove(id, now, animate);
                }
            }
            Edit::Move(ids, (dx, dy)) => {
                receipt.ids = self.check_ids(&ids)?;
                let moved = receipt.ids.iter().copied().collect::<BTreeSet<_>>();
                self.check_area(self.entries.iter().map(|(id, entry)| {
                    let offset = if moved.contains(id) {
                        (!animate).then_some((entry.offset.0+dx, entry.offset.1+dy))
                    } else {
                        entry.area_offset()
                    };
                    entry.mark.area(self.size, offset)
                }))?;
                for &id in &receipt.ids {
                    let e = self.entries.get_mut(&id).unwrap();
                    let old = raster::shifted(e.mark.bounds, e.painted);
                    e.offset = (e.offset.0 + dx, e.offset.1 + dy);
                    e.effect = if animate {
                        self.active.insert(id);
                        Some((now, Effect::Slide(e.painted)))
                    } else {
                        self.active.remove(&id);
                        e.painted = e.offset;
                        None
                    };
                    let new = raster::shifted(e.mark.bounds, e.painted);
                    self.index(id, old, false);
                    self.index(id, new, true);
                }
            }
            Edit::Duplicate(ids, (dx, dy)) => {
                let ids = self.check_ids(&ids)?;
                self.check_capacity(ids.len(), ids.iter().map(|id| self.entries[id].mark.points).sum(), false)?;
                self.check_area(self.areas().chain(ids.iter().map(|id| {
                    let src = &self.entries[id];
                    src.mark.area(self.size, Some((src.offset.0 + dx, src.offset.1 + dy)))
                })))?;
                for id in ids {
                    let src = &self.entries[&id];
                    receipt.ids.push(self.insert(next, src.mark.clone(), (src.offset.0 + dx, src.offset.1 + dy), now, animate));
                }
            }
            Edit::Clear => {
                for id in self.entries.keys().copied().collect::<Vec<_>>() {
                    if self.is_live(id) {
                        self.remove(id, now, animate);
                    } else if !animate {
                        self.drop_entry(id);
                    }
                }
            }
            edit @ (Edit::Replace(..) | Edit::Add(..)) => {
                let replace = matches!(&edit, Edit::Replace(..));
                let (Edit::Replace(marks, _) | Edit::Add(marks, _)) = edit else { unreachable!() };
                self.check_capacity(marks.len(), marks.iter().map(|m| m.points).sum(), replace)?;
                let new_areas = marks.iter().map(|m| m.area(self.size, Some((0.0, 0.0))));
                if replace {
                    self.check_area(new_areas)?;
                } else {
                    self.check_area(self.areas().chain(new_areas))?;
                }
                if replace {
                    self.entries.clear();
                    self.dirty.extend(self.occupied.keys());
                    self.occupied.clear();
                    self.active.clear();
                    self.points = 0;
                }
                for mark in marks {
                    receipt.ids.push(self.insert(next, mark, (0.0, 0.0), now, animate));
                }
            }
        }
        receipt.presented = !self.entries.is_empty();
        Ok(receipt)
    }

    fn check_capacity(&self, count: usize, points: usize, replace: bool) -> Result<(), String> {
        // Include fading entries in the memory bound while their geometry is retained.
        let (current, current_points) = if replace { (0, 0) } else { (self.entries.len(), self.points) };
        if current + count > MARK_LIMIT || current_points + points > SCENE_POINTS {
            return Err("invalid_arguments: a scene supports at most 16384 marks and 262144 path and glyph points".into());
        }
        Ok(())
    }

    fn areas(&self) -> impl Iterator<Item = u64> + '_ {
        self.entries.values().map(|e| e.mark.area(self.size, e.area_offset()))
    }

    fn check_area(&self, areas: impl Iterator<Item = u64>) -> Result<(), String> {
        if areas.sum::<u64>() > DRAW_AREA {
            return Err("invalid_arguments: visible annotation drawing area exceeds 33554432 pixel layers".into());
        }
        Ok(())
    }

    fn insert(&mut self, next: &AtomicU64, mark: Mark, offset: Point, now: Instant, animate: bool) -> MarkId {
        let id = next.fetch_add(1, Ordering::Relaxed) + 1;
        self.index(id, raster::shifted(mark.bounds, offset), true);
        self.points += mark.points;
        self.entries.insert(id, Entry { mark, offset, painted: offset, effect: animate.then_some((now, Effect::Reveal)) });
        if animate {
            self.active.insert(id);
        }
        id
    }

    fn remove(&mut self, id: MarkId, now: Instant, animate: bool) {
        if animate {
            let entry = self.entries.get_mut(&id).unwrap();
            entry.offset = entry.painted;
            entry.effect = Some((now, Effect::Fade));
            self.active.insert(id);
        } else {
            self.drop_entry(id);
        }
    }

    fn drop_entry(&mut self, id: MarkId) {
        let entry = self.entries.remove(&id).unwrap();
        self.index(id, raster::shifted(entry.mark.bounds, entry.painted), false);
        self.points -= entry.mark.points;
        self.active.remove(&id);
    }

    pub(super) fn advance(&mut self, now: Instant) {
        for id in self.active.iter().copied().collect::<Vec<_>>() {
            let entry = self.entries.get_mut(&id).unwrap();
            let (point, _, _, done) = entry.motion(now);
            if done && matches!(entry.effect, Some((_, Effect::Fade))) {
                self.drop_entry(id);
                continue;
            }
            let old = raster::shifted(entry.mark.bounds, entry.painted);
            let new = raster::shifted(entry.mark.bounds, point);
            entry.painted = point;
            if done {
                entry.effect = None;
                self.active.remove(&id);
            }
            if old == new {
                self.dirty.extend(Self::tile_range(self.size, new));
            } else {
                self.index(id, old, false);
                self.index(id, new, true);
            }
        }
    }

    pub(super) fn take_dirty(&mut self) -> BTreeSet<Tile> {
        std::mem::take(&mut self.dirty)
    }

    pub(super) fn tile(&self, tile @ (x, y): Tile, now: Instant, check: &impl Fn() -> Result<(), String>) -> Result<Option<(Point, Pixels)>, String> {
        check()?;
        let Some(ids) = self.occupied.get(&tile) else { return Ok(None) };
        let (x, y) = (x * TILE, y * TILE);
        let origin = (f64::from(x), f64::from(y));
        let mut canvas = Canvas::at(TILE.min(self.size.0 - x), TILE.min(self.size.1 - y), origin).unwrap();
        for id in ids {
            let entry = &self.entries[id];
            let (_, opacity, reveal, _) = entry.motion(now);
            entry.mark.draw(&mut canvas, entry.painted, opacity, reveal, check)?;
        }
        let pixels = canvas.finish();
        Ok(pixels.rgba.chunks_exact(4).any(|pixel| pixel[3] != 0).then_some((origin, pixels)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(shape: Shape, line: f64) -> Mark {
        Mark::new("fixture", vec![(shape, Style { color: [255, 36, 18, 255], font: 18.0, line })])
    }

    fn alpha(pixels: &Pixels, x: usize, y: usize) -> u8 {
        pixels.rgba[(y * pixels.width as usize + x) * 4 + 3]
    }

    #[test]
    fn annotation_shapes_preserve_transparent_regions() {
        let r = mark(Shape::Rect(Rect::new(4.0, 4.0, 22.0, 22.0)), 3.0);
        let arc = mark(Shape::Arc((42.0, 16.0), 10.0, 0.0, std::f64::consts::FRAC_PI_2), 2.0);
        let p = render(vec![r, arc], 60, 40, &|| Ok(())).unwrap();
        assert_eq!(alpha(&p, 4, 15), 255);
        assert!((1..128).contains(&alpha(&p, 15, 15)));
        assert_eq!(alpha(&p, 0, 0), 0);
        assert!(alpha(&p, 48, 23) > 100);
        assert_eq!(alpha(&p, 48, 8), 0);
        assert_eq!(alpha(&p, 42, 16), 0);
    }

    #[test]
    fn paint_limit_rejects_layered_fullscreen_fills_before_rasterization() {
        let fill = mark(Shape::Box(Rect::new(0.0, 0.0, 4096.0, 4096.0), true), 0.0);
        let check = || Ok(());
        let mut scene = Scene::new(4096, 4096).unwrap();
        let next = AtomicU64::new(0);
        let now = Instant::now();
        let error = scene.edit(Edit::Replace(vec![fill; 3], FADE), &next, now, false, &check)
            .err().expect("the visible paint budget must be enforced before painting");
        assert!(error.contains("visible annotation drawing area"));
        assert!(scene.take_dirty().is_empty());
        assert!(scene.edit(Edit::List, &next, now, false, &check).unwrap().marks.is_empty());
    }

    #[test]
    fn annotation_edits_preserve_ids_and_stack_and_dirty_only_changed_tiles() {
        let r = || mark(Shape::Box(Rect::new(4.0, 4.0, 20.0, 20.0), true), 0.0);
        let mut scene = Scene::new(1024, 256).unwrap();
        let next = AtomicU64::new(0);
        let now = Instant::now();
        let edit = |scene: &mut Scene, op| scene.edit(op, &next, now, false, &|| Ok(()));
        let first = edit(&mut scene, Edit::Replace(vec![r()], FADE)).unwrap().ids[0];
        let second = edit(&mut scene, Edit::Add(vec![r()], None)).unwrap().ids[0];
        assert_eq!(edit(&mut scene, Edit::Pick((10.0, 10.0))).unwrap().ids, [second]);
        assert_eq!(scene.take_dirty(), [(0, 0)].into());
        assert!(edit(&mut scene, Edit::Move(vec![second, 100], (512.0, 0.0))).is_err());
        assert!(scene.take_dirty().is_empty());
        assert_eq!(edit(&mut scene, Edit::Move(vec![second], (512.0, 0.0))).unwrap().ids, [second]);
        assert_eq!(scene.take_dirty(), [(0, 0), (2, 0)].into());
        assert_eq!(edit(&mut scene, Edit::Pick((10.0, 10.0))).unwrap().ids, [first]);
        let third = edit(&mut scene, Edit::Duplicate(vec![second], (-512.0, 0.0))).unwrap().ids[0];
        assert!(third > second);
        assert_eq!(edit(&mut scene, Edit::Erase((10.0, 10.0))).unwrap().ids, [third]);
        assert_eq!(edit(&mut scene, Edit::List).unwrap().marks, [(first, "fixture"), (second, "fixture")]);
    }
}
