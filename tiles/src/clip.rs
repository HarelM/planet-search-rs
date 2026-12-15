//! Planetiler's `TiledGeometry`, for points and lines: slices a geometry already scaled to a zoom level's tile
//! units into per-tile tile-pixel coordinates, with a buffer around each tile, wrapping across the antimeridian.

use std::collections::{BTreeMap, HashMap};

const NEIGHBOR_BUFFER_EPS: f64 = 0.1 / 4096.0;

/// The tiles of one zoom level that may hold output: Planetiler's `TileExtents.ForZoom`, without a shape.
#[derive(Clone, Copy, Debug)]
pub struct Extents {
    pub min_x: i32,
    pub min_y: i32,
    pub max_x: i32,
    pub max_y: i32,
}

impl Extents {
    /// `TileExtents.computeFromWorldBounds` for one zoom: world bounds (x/y in 0..1) quantized outwards.
    pub fn for_zoom(z: u8, world_min_x: f64, world_min_y: f64, world_max_x: f64, world_max_y: f64) -> Extents {
        let levels = 1i32 << z;
        let down = |v: f64| ((v * f64::from(levels)).floor() as i32).clamp(0, levels);
        let up = |v: f64| ((v * f64::from(levels)).ceil() as i32).clamp(0, levels);
        Extents { min_x: down(world_min_x), min_y: down(world_min_y), max_x: up(world_max_x), max_y: up(world_max_y) }
    }

    pub fn test_x(&self, x: i32) -> bool {
        x >= self.min_x && x < self.max_x
    }

    pub fn test(&self, x: i32, y: i32) -> bool {
        self.test_x(x) && y >= self.min_y && y < self.max_y
    }
}

fn wrap(value: i32, max: i32) -> i32 {
    let v = value % max;
    if v < 0 { v + max } else { v }
}

/// A coordinate sequence that skips a point equal to the last one, as `MutableCoordinateSequence.addPoint` does;
/// with a scale, points are stored as `scale * (p - rel)`.
#[derive(Clone, Debug, Default)]
struct Seq {
    points: Vec<(f64, f64)>,
    rel_y: f64,
    scale: f64,
}

impl Seq {
    fn plain() -> Seq {
        Seq { points: Vec::new(), rel_y: 0.0, scale: 1.0 }
    }

    fn scaling(rel_y: f64, scale: f64) -> Seq {
        Seq { points: Vec::new(), rel_y, scale }
    }

    fn add(&mut self, x: f64, y: f64) {
        let p = if self.scale == 1.0 && self.rel_y == 0.0 { (x, y) } else { (self.scale * x, self.scale * (y - self.rel_y)) };
        if self.points.last() != Some(&p) {
            self.points.push(p);
        }
    }
}

/// Per-tile pixel coordinates of a sliced point or line; key is (x, y) of the tile.
pub type TileData = BTreeMap<(i32, i32), Vec<Vec<(f64, f64)>>>;

/// `TiledGeometry.slicePointsIntoTiles` for one point at `(world_x, world_y)` in tile units of zoom `z`.
pub fn slice_point(extents: &Extents, buffer: f64, z: u8, world_x: f64, world_y: f64) -> Vec<((i32, i32), (f64, f64))> {
    let neighbor = buffer + NEIGHBOR_BUFFER_EPS;
    let max_tiles = 1i32 << z;
    let min_x = (world_x - neighbor).floor() as i32;
    let max_x = (world_x + neighbor).floor() as i32;
    let min_y = extents.min_y.max((world_y - neighbor).floor() as i32);
    let max_y = (extents.max_y - 1).min((world_y + neighbor).floor() as i32);
    let mut out = Vec::with_capacity(1);
    for x in min_x..=max_x {
        let tile_x = world_x - f64::from(x);
        let wrapped = wrap(x, max_tiles);
        if extents.test_x(wrapped) {
            for y in min_y..=max_y {
                if extents.test(wrapped, y) {
                    let tile_y = world_y - f64::from(y);
                    out.push(((wrapped, y), (tile_x * 256.0, tile_y * 256.0)));
                }
            }
        }
    }
    out
}

fn intersect_x(out: &mut Seq, ax: f64, ay: f64, bx: f64, by: f64, x: f64) {
    let t = (x - ax) / (bx - ax);
    out.add(x, ay + (by - ay) * t);
}

fn intersect_y(out: &mut Seq, ax: f64, ay: f64, bx: f64, by: f64, y: f64) {
    let t = (y - ay) / (by - ay);
    out.add(ax + (bx - ax) * t, y);
}

struct Slicer<'a> {
    extents: &'a Extents,
    buffer: f64,
    neighbor: f64,
    max_tiles: i32,
    tile_contents: TileData,
}

#[derive(Default)]
struct Overflow {
    right: bool,
    left: bool,
}

impl Slicer<'_> {
    /// `sliceX` for a line: the stripes of each tile column the segment passes, x relative to the column.
    fn slice_x(&self, segment: &[(f64, f64)]) -> BTreeMap<i32, Vec<Seq>> {
        let left_limit = -self.buffer;
        let right_limit = 1.0 + self.buffer;
        let mut new_geoms: BTreeMap<i32, Vec<Seq>> = BTreeMap::new();
        // the open slice of each column, as an index into new_geoms[x]
        let mut x_slices: HashMap<i32, usize> = HashMap::new();
        let end = segment.len() - 1;
        for i in 0..end {
            let (ax, ay) = segment[i];
            let (bx, by) = segment[i + 1];
            let min_x = ax.min(bx);
            let max_x = ax.max(bx);
            let start_x = (min_x - self.neighbor).floor() as i32;
            let end_x = (max_x + self.neighbor).floor() as i32;
            for x in start_x..=end_x {
                let ax_tile = ax - f64::from(x);
                let bx_tile = bx - f64::from(x);
                let idx = *x_slices.entry(x).or_insert_with(|| {
                    let list = new_geoms.entry(x).or_default();
                    list.push(Seq::plain());
                    list.len() - 1
                });
                let slice = &mut new_geoms.get_mut(&x).expect("stripe")[idx];
                let mut exited = false;
                if ax_tile < left_limit {
                    if bx_tile > left_limit {
                        intersect_x(slice, ax_tile, ay, bx_tile, by, left_limit);
                    }
                } else if ax_tile > right_limit {
                    if bx_tile < right_limit {
                        intersect_x(slice, ax_tile, ay, bx_tile, by, right_limit);
                    }
                } else {
                    slice.add(ax_tile, ay);
                }
                if bx_tile < left_limit && ax_tile >= left_limit {
                    intersect_x(slice, ax_tile, ay, bx_tile, by, left_limit);
                    exited = true;
                }
                if bx_tile > right_limit && ax_tile <= right_limit {
                    intersect_x(slice, ax_tile, ay, bx_tile, by, right_limit);
                    exited = true;
                }
                if exited {
                    x_slices.remove(&x);
                }
            }
        }
        let (ax, ay) = segment[segment.len() - 1];
        let start_x = (ax - self.neighbor).floor() as i32;
        let end_x = (ax + self.neighbor).floor() as i32;
        for x in (start_x - 1)..=(end_x + 1) {
            let ax_tile = ax - f64::from(x);
            if let Some(&idx) = x_slices.get(&x)
                && ax_tile >= left_limit
                && ax_tile <= right_limit
            {
                new_geoms.get_mut(&x).expect("stripe")[idx].add(ax_tile, ay);
            }
        }
        let max_tiles = self.max_tiles;
        new_geoms.retain(|&x, _| self.extents.test_x(wrap(x, max_tiles)));
        new_geoms
    }

    /// `sliceY` for a line: cuts one column stripe into tiles, in tile pixels.
    fn slice_y(&self, stripe: &[(f64, f64)], x: i32, in_progress: &mut BTreeMap<(i32, i32), Vec<Seq>>) {
        if stripe.is_empty() || x < 0 || x >= self.max_tiles {
            return;
        }
        // the open slice of each tile row, as an index into in_progress[(x, y)]
        let mut y_slices: HashMap<i32, usize> = HashMap::new();
        for i in 0..stripe.len() - 1 {
            let (ax, ay) = stripe[i];
            let (bx, by) = stripe[i + 1];
            let min_y = ay.min(by);
            let max_y = ay.max(by);
            let start_y = self.extents.min_y.max((min_y - self.neighbor).floor() as i32);
            let end_y = (self.extents.max_y - 1).min((max_y + self.neighbor).floor() as i32);
            for y in start_y..=end_y {
                let top = f64::from(y) - self.buffer;
                let bottom = f64::from(y) + 1.0 + self.buffer;
                let idx = *y_slices.entry(y).or_insert_with(|| {
                    let list = in_progress.entry((x, y)).or_default();
                    list.push(Seq::scaling(f64::from(y), 256.0));
                    list.len() - 1
                });
                let slice = &mut in_progress.get_mut(&(x, y)).expect("tile")[idx];
                let mut exited = false;
                if ay < top {
                    if by > top {
                        intersect_y(slice, ax, ay, bx, by, top);
                    }
                } else if ay > bottom {
                    if by < bottom {
                        intersect_y(slice, ax, ay, bx, by, bottom);
                    }
                } else {
                    slice.add(ax, ay);
                }
                if by < top && ay >= top {
                    intersect_y(slice, ax, ay, bx, by, top);
                    exited = true;
                }
                if by > bottom && ay <= bottom {
                    intersect_y(slice, ax, ay, bx, by, bottom);
                    exited = true;
                }
                if exited {
                    y_slices.remove(&y);
                }
            }
        }
        let (ax, ay) = stripe[stripe.len() - 1];
        let start_y = (ay - self.neighbor).floor() as i32;
        let end_y = (ay + self.neighbor).floor() as i32;
        for y in (start_y - 1)..=(end_y + 1) {
            let k1 = f64::from(y) - self.buffer;
            let k2 = f64::from(y) + 1.0 + self.buffer;
            if ay >= k1
                && ay <= k2
                && let Some(&idx) = y_slices.get(&y)
            {
                in_progress.get_mut(&(x, y)).expect("tile")[idx].add(ax, ay);
            }
        }
    }

    fn slice_world_copy(&mut self, lines: &[Vec<(f64, f64)>], x_offset: i32) -> Overflow {
        let mut overflow = Overflow::default();
        for line in lines {
            let mut in_progress: BTreeMap<(i32, i32), Vec<Seq>> = BTreeMap::new();
            for (key, stripes) in self.slice_x(line) {
                let x = key + x_offset;
                if x >= self.max_tiles {
                    overflow.right = true;
                } else if x < 0 {
                    overflow.left = true;
                } else {
                    for stripe in stripes {
                        self.slice_y(&stripe.points, x, &mut in_progress);
                    }
                }
            }
            for (tile, seqs) in in_progress {
                let out: Vec<Vec<(f64, f64)>> = seqs.into_iter().map(|s| s.points).filter(|p| p.len() >= 2).collect();
                if !out.is_empty() && self.extents.test(tile.0, tile.1) {
                    self.tile_contents.entry(tile).or_default().extend(out);
                }
            }
        }
        overflow
    }
}

/// `TiledGeometry.sliceIntoTiles` for lines already scaled to tile units of zoom `z`.
pub fn slice_lines(extents: &Extents, buffer: f64, z: u8, lines: &[Vec<(f64, f64)>]) -> TileData {
    let mut slicer = Slicer {
        extents,
        buffer,
        neighbor: buffer + NEIGHBOR_BUFFER_EPS,
        max_tiles: 1 << z,
        tile_contents: BTreeMap::new(),
    };
    let overflow = slicer.slice_world_copy(lines, 0);
    if overflow.right {
        let off = -slicer.max_tiles;
        slicer.slice_world_copy(lines, off);
    }
    if overflow.left {
        let off = slicer.max_tiles;
        slicer.slice_world_copy(lines, off);
    }
    slicer.tile_contents
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_crossing_a_tile_edge_is_clipped_with_buffer() {
        let ext = Extents { min_x: 0, min_y: 0, max_x: 4, max_y: 4 };
        let buffer = 4.0 / 256.0;
        // horizontal line in row 1, from the middle of tile x=0 to the middle of tile x=1
        let out = slice_lines(&ext, buffer, 2, &[vec![(0.5, 1.5), (1.5, 1.5)]]);
        assert_eq!(out.keys().copied().collect::<Vec<_>>(), vec![(0, 1), (1, 1)]);
        let left = &out[&(0, 1)];
        assert_eq!(left.len(), 1);
        assert_eq!(left[0], vec![(128.0, 128.0), (260.0, 128.0)]);
        let right = &out[&(1, 1)];
        assert_eq!(right[0], vec![(-4.0, 128.0), (128.0, 128.0)]);
    }

    #[test]
    fn point_near_edge_goes_to_neighbor_only_within_epsilon() {
        let ext = Extents { min_x: 0, min_y: 0, max_x: 4, max_y: 4 };
        let inside = slice_point(&ext, 0.0, 2, 1.5, 1.5);
        assert_eq!(inside.len(), 1);
        assert_eq!(inside[0], ((1, 1), (128.0, 128.0)));
        let on_edge = slice_point(&ext, 0.0, 2, 2.0, 1.5);
        assert_eq!(on_edge.len(), 2);
    }
}
