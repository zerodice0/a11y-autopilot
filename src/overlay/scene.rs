use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use super::raster::{self, Canvas, Point, Shape, Style};
use crate::backend::Rect;
use crate::image::Pixels;

pub(crate) const MARK_LIMIT: usize = 16_384;
pub(crate) const POINT_LIMIT: usize = 2_048;
pub(crate) const SCENE_POINTS: usize = 262_144;
pub(crate) const COMMAND_BYTES: usize = 8 * 1024 * 1024;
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

    fn draw(&self, canvas: &mut Canvas, offset: Point, opacity: f64, reveal: f64) {
        for (shape, style) in &self.parts {
            let mut style = *style;
            style.color[3] = (f64::from(style.color[3]) * opacity).round() as u8;
            if style.color[3] != 0 {
                canvas.draw(shape, style, offset, reveal);
            }
        }
    }
}

pub(crate) fn render(marks: &[Mark], width: u32, height: u32) -> Result<Pixels, String> {
    let mut canvas = Canvas::new(width, height)?;
    for m in marks {
        m.draw(&mut canvas, (0.0, 0.0), 1.0, 1.0);
    }
    Ok(canvas.finish())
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

    fn pick(&self, (x, y): Point) -> Option<MarkId> {
        if x < 0.0 || y < 0.0 || x >= f64::from(self.size.0) || y >= f64::from(self.size.1) {
            return None;
        }
        // Test the settled geometry, rather than the timing of the current animation.
        // Active slides may not be indexed at their final position yet.
        let tile = (x as u32 / TILE, y as u32 / TILE);
        let hit = |id: MarkId| {
            let entry = &self.entries[&id];
            let r = raster::shifted(entry.mark.bounds, entry.offset);
            self.is_live(id) && r.contains(x, y) && {
                let mut pixel = Canvas::at(1, 1, (x - 0.5, y - 0.5)).unwrap();
                entry.mark.draw(&mut pixel, entry.offset, 1.0, 1.0);
                pixel.finish().rgba[3] != 0
            }
        };
        let indexed = self.occupied.get(&tile).and_then(|ids| ids.iter().rev().copied().find(|&id| hit(id)));
        let moving = self.active.iter().rev().copied().take_while(|id| indexed.is_none_or(|other| *id > other)).find(|&id| hit(id));
        moving.or(indexed)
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

    pub(super) fn edit(&mut self, edit: Edit, next: &mut MarkId, now: Instant, animate: bool) -> Result<Receipt, String> {
        let mut receipt = Receipt { duration: edit.duration(), ..Default::default() };
        match edit {
            Edit::Pick(at) => receipt.ids.extend(self.pick(at)),
            Edit::List => receipt.marks.extend(self.entries.iter().filter(|(&id, _)| self.is_live(id)).map(|(&id, entry)| (id, entry.mark.kind))),
            Edit::Erase(at) => {
                if let Some(id) = self.pick(at) {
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
                for &id in &receipt.ids {
                    let e = &mut self.entries.get_mut(&id).unwrap();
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

    fn insert(&mut self, next: &mut MarkId, mark: Mark, offset: Point, now: Instant, animate: bool) -> MarkId {
        *next += 1;
        let id = *next;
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

    pub(super) fn tile(&self, tile @ (x, y): Tile, now: Instant) -> Option<(Point, Pixels)> {
        let ids = self.occupied.get(&tile)?;
        let (x, y) = (x * TILE, y * TILE);
        let origin = (f64::from(x), f64::from(y));
        let mut canvas = Canvas::at(TILE.min(self.size.0 - x), TILE.min(self.size.1 - y), origin).unwrap();
        for id in ids {
            let entry = &self.entries[id];
            let (_, opacity, reveal, _) = entry.motion(now);
            entry.mark.draw(&mut canvas, entry.painted, opacity, reveal);
        }
        let pixels = canvas.finish();
        pixels.rgba.chunks_exact(4).any(|pixel| pixel[3] != 0).then_some((origin, pixels))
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
        let p = render(&[r, arc], 60, 40).unwrap();
        assert_eq!(alpha(&p, 4, 15), 255);
        assert!((1..128).contains(&alpha(&p, 15, 15)));
        assert_eq!(alpha(&p, 0, 0), 0);
        assert!(alpha(&p, 48, 23) > 100);
        assert_eq!(alpha(&p, 48, 8), 0);
        assert_eq!(alpha(&p, 42, 16), 0);
    }

    #[test]
    fn annotation_edits_preserve_ids_and_stack_and_dirty_only_changed_tiles() {
        let r = || mark(Shape::Box(Rect::new(4.0, 4.0, 20.0, 20.0), true), 0.0);
        let mut scene = Scene::new(1024, 256).unwrap();
        let mut next = 0;
        let now = Instant::now();
        let mut edit = |scene: &mut Scene, op| scene.edit(op, &mut next, now, false);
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
