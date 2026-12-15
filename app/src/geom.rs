//! Geometry in Planetiler's world coordinates, with the handful of JTS and Planetiler algorithms the profile reads:
//! centroid, interior point, convexity, and area and length in meters. Ported to give the same answers, since
//! they decide where a point of interest is placed.

use std::f64::consts::PI;

/// A coordinate: x and y in world coordinates, or longitude and latitude once unprojected.
pub type C = (f64, f64);

#[derive(Clone, Debug)]
pub struct Poly {
    pub exterior: Vec<C>,
    pub holes: Vec<Vec<C>>,
}

/// A feature's geometry, as Planetiler's JTS geometry would be.
#[derive(Clone, Debug)]
pub enum Geom {
    Point(C),
    Line(Vec<C>),
    MultiLine(Vec<Vec<C>>),
    Polygon(Poly),
    MultiPolygon(Vec<Poly>),
}

impl Geom {
    /// JTS `getCoordinate()`: the first coordinate.
    pub fn first_coordinate(&self) -> Option<C> {
        match self {
            Geom::Point(c) => Some(*c),
            Geom::Line(l) => l.first().copied(),
            Geom::MultiLine(ls) => ls.first().and_then(|l| l.first().copied()),
            Geom::Polygon(p) => p.exterior.first().copied(),
            Geom::MultiPolygon(ps) => ps.first().and_then(|p| p.exterior.first().copied()),
        }
    }

    /// Every linear component: what JTS's LineMerger and `getCoordinates()` see.
    pub fn linear_components(&self) -> Vec<&[C]> {
        match self {
            Geom::Point(_) => vec![],
            Geom::Line(l) => vec![l.as_slice()],
            Geom::MultiLine(ls) => ls.iter().map(Vec::as_slice).collect(),
            Geom::Polygon(p) => rings(p).collect(),
            Geom::MultiPolygon(ps) => ps.iter().flat_map(rings).collect(),
        }
    }

    /// JTS `getCoordinates()`: first and last of all coordinates in order.
    pub fn first_and_last(&self) -> Option<(C, C)> {
        let comps = self.linear_components();
        if let Geom::Point(c) = self {
            return Some((*c, *c));
        }
        let first = comps.iter().find_map(|c| c.first().copied())?;
        let last = comps.iter().rev().find_map(|c| c.last().copied())?;
        Some((first, last))
    }

    pub fn map(&self, f: impl Fn(C) -> C + Copy) -> Geom {
        let ring = |r: &Vec<C>| r.iter().map(|&c| f(c)).collect::<Vec<_>>();
        let poly = |p: &Poly| Poly {
            exterior: ring(&p.exterior),
            holes: p.holes.iter().map(ring).collect(),
        };
        match self {
            Geom::Point(c) => Geom::Point(f(*c)),
            Geom::Line(l) => Geom::Line(ring(l)),
            Geom::MultiLine(ls) => Geom::MultiLine(ls.iter().map(ring).collect()),
            Geom::Polygon(p) => Geom::Polygon(poly(p)),
            Geom::MultiPolygon(ps) => Geom::MultiPolygon(ps.iter().map(poly).collect()),
        }
    }

    pub fn to_lat_lon(&self) -> Geom {
        self.map(|(x, y)| (world_lon(x), world_lat(y)))
    }
}

fn rings(p: &Poly) -> impl Iterator<Item = &[C]> {
    std::iter::once(p.exterior.as_slice()).chain(p.holes.iter().map(Vec::as_slice))
}

const WORLD_RADIUS_AT_EQUATOR: f64 = 6_378_137.0;
const AVERAGE_WORLD_RADIUS: f64 = 6_371_008.8;
const RADIANS_PER_DEGREE: f64 = PI / 180.0;
const DEGREES_PER_RADIAN: f64 = 180.0 / PI;
const AREA_FACTOR: f64 = AVERAGE_WORLD_RADIUS * AVERAGE_WORLD_RADIUS / 2.0;
const HALF_QUANTIZED_WORLD_SIZE: f64 = (1u64 << 30) as f64;
#[allow(dead_code)]
pub const WORLD_CIRCUMFERENCE_METERS: f64 = PI * 2.0 * WORLD_RADIUS_AT_EQUATOR;

pub fn world_lon(x: f64) -> f64 {
    x * 360.0 - 180.0
}

pub fn world_lat(y: f64) -> f64 {
    let n = PI - 2.0 * PI * y;
    DEGREES_PER_RADIAN * (0.5 * (n.exp() - (-n).exp())).atan()
}

pub fn world_x(lon: f64) -> f64 {
    (lon + 180.0) / 360.0
}

pub fn world_y(lat: f64) -> f64 {
    let max_lat = world_lat(-0.1);
    let min_lat = world_lat(1.1);
    if lat <= min_lat {
        return 1.1;
    }
    if lat >= max_lat {
        return -0.1;
    }
    let sin = (lat * RADIANS_PER_DEGREE).sin();
    0.5 - 0.25 * ((1.0 + sin) / (1.0 - sin)).ln() / PI
}

/// A location as Planetiler stores it in its node map: world coordinates rounded to 31 bits each, about 2 cm.
pub fn quantized_world(lon: f64, lat: f64) -> C {
    let x = ((world_x(lon) + 1.0) * HALF_QUANTIZED_WORLD_SIZE) as i64;
    let y = ((world_y(lat) + 1.0) * HALF_QUANTIZED_WORLD_SIZE) as i64 & 0xffff_ffff;
    (
        x as f64 / HALF_QUANTIZED_WORLD_SIZE - 1.0,
        y as f64 / HALF_QUANTIZED_WORLD_SIZE - 1.0,
    )
}

/// A PBF location, given in nanodegrees, as Planetiler reads it: the degrees, then quantized world coordinates.
pub fn world_from_nano(lat_nano: i64, lon_nano: i64) -> C {
    quantized_world(0.000000001 * lon_nano as f64, 0.000000001 * lat_nano as f64)
}

/// `GeoUtils.metersBetween`: the haversine distance.
pub fn meters_between(from_lon: f64, from_lat: f64, to_lon: f64, to_lat: f64) -> f64 {
    let sin_dlat = ((to_lat - from_lat) * RADIANS_PER_DEGREE / 2.0).sin();
    let sin_dlon = ((to_lon - from_lon) * RADIANS_PER_DEGREE / 2.0).sin();
    let a = sin_dlat * sin_dlat
        + sin_dlon
            * sin_dlon
            * (from_lat * RADIANS_PER_DEGREE).cos()
            * (to_lat * RADIANS_PER_DEGREE).cos();
    AVERAGE_WORLD_RADIUS * 2.0 * a.sqrt().asin()
}

fn line_length_meters(l: &[C]) -> f64 {
    l.windows(2)
        .map(|w| meters_between(w[0].0, w[0].1, w[1].0, w[1].1))
        .sum()
}

fn ring_area_meters(ring: &[C]) -> f64 {
    let n = ring.len() as isize - 1;
    if n <= 0 {
        return 0.0;
    }
    let mut total = 0.0;
    for i in 0..n {
        let lower_x = ring[i as usize].0 * RADIANS_PER_DEGREE;
        let mid_y = ring[if i + 1 == n { 0 } else { (i + 1) as usize }].1 * RADIANS_PER_DEGREE;
        let upper_x = ring[if i + 2 >= n {
            ((i + 2) % n) as usize
        } else {
            (i + 2) as usize
        }]
        .0 * RADIANS_PER_DEGREE;
        total += (upper_x - lower_x) * mid_y.sin();
    }
    total.abs() * AREA_FACTOR
}

/// `GeoUtils.areaInMeters` of a geometry in longitude and latitude.
pub fn area_meters(lat_lon: &Geom) -> f64 {
    let poly = |p: &Poly| {
        ring_area_meters(&p.exterior) - p.holes.iter().map(|h| ring_area_meters(h)).sum::<f64>()
    };
    match lat_lon {
        Geom::Polygon(p) => poly(p),
        Geom::MultiPolygon(ps) => ps.iter().map(poly).sum(),
        _ => 0.0,
    }
}

/// `GeoUtils.lengthInMeters` of a geometry in longitude and latitude, which counts lines only: a polygon, a closed
/// way included, is 0 long.
pub fn length_meters(lat_lon: &Geom) -> f64 {
    match lat_lon {
        Geom::Line(l) => line_length_meters(l),
        Geom::MultiLine(ls) => ls.iter().map(|l| line_length_meters(l)).sum(),
        _ => 0.0,
    }
}

/// `GeoUtils.isConvex`, which tolerates near-collinear vertices.
pub fn is_convex(seq: &[C]) -> bool {
    let threshold = 1e-3;
    let min_points_to_check = 10usize;
    let size = seq.len();
    if size <= 3 {
        return false;
    }
    let (c0x, c0y) = seq[0];
    let (mut c1x, mut c1y) = (f64::NAN, f64::NAN);
    let mut i = 1;
    while i < size {
        (c1x, c1y) = seq[i];
        if c1x != c0x || c1y != c0y {
            break;
        }
        i += 1;
    }
    let (mut dx1, mut dy1) = (c1x - c0x, c1y - c0y);
    let (mut neg_z, mut pos_z) = (1e-20f64, 1e-20f64);
    while i <= size + 1 {
        let idx = if i < size { i } else { i + 1 - size };
        let (c2x, c2y) = seq[idx];
        let (dx2, dy2) = (c2x - c1x, c2y - c1y);
        let z = dx1 * dy2 - dy1 * dx2;
        let abs_z = z.abs();
        let mut extended = false;
        if z < 0.0 && abs_z > neg_z {
            neg_z = abs_z;
            extended = true;
        } else if z > 0.0 && abs_z > pos_z {
            pos_z = abs_z;
            extended = true;
        }
        if i == min_points_to_check || (i > min_points_to_check && extended) {
            let ratio = if neg_z < pos_z {
                neg_z / pos_z
            } else {
                pos_z / neg_z
            };
            if ratio > threshold {
                return false;
            }
        }
        (c1x, c1y, dx1, dy1) = (c2x, c2y, dx2, dy2);
        i += 1;
    }
    (if neg_z < pos_z {
        neg_z / pos_z
    } else {
        pos_z / neg_z
    }) < threshold
}

/// Whether a ring runs counterclockwise, by its signed area; JTS uses a robust test that agrees except on rings
/// with no area.
fn is_ccw(ring: &[C]) -> bool {
    let mut sum = 0.0;
    for w in ring.windows(2) {
        sum += (w[1].0 - w[0].0) * (w[1].1 + w[0].1);
    }
    sum < 0.0
}

/// JTS's `Centroid`: area-weighted for polygons, falling back to length-weighted and then to the points when the
/// geometry has no area.
pub fn centroid(g: &Geom) -> Option<C> {
    #[derive(Default)]
    struct Acc {
        base: Option<C>,
        cg3: C,
        area_sum2: f64,
        line_cent: C,
        total_length: f64,
        pt_cent: C,
        pt_count: usize,
    }
    impl Acc {
        fn point(&mut self, p: C) {
            self.pt_count += 1;
            self.pt_cent.0 += p.0;
            self.pt_cent.1 += p.1;
        }
        fn segments(&mut self, pts: &[C]) {
            let mut len = 0.0;
            for w in pts.windows(2) {
                let seg = ((w[1].0 - w[0].0).powi(2) + (w[1].1 - w[0].1).powi(2)).sqrt();
                if seg == 0.0 {
                    continue;
                }
                len += seg;
                self.line_cent.0 += seg * (w[0].0 + w[1].0) / 2.0;
                self.line_cent.1 += seg * (w[0].1 + w[1].1) / 2.0;
            }
            self.total_length += len;
            if len == 0.0 && !pts.is_empty() {
                self.point(pts[0]);
            }
        }
        fn ring(&mut self, pts: &[C], positive: bool) {
            let base = *self.base.get_or_insert(pts[0]);
            let sign = if positive { 1.0 } else { -1.0 };
            for w in pts.windows(2) {
                let (p0, p1, p2) = (base, w[0], w[1]);
                let area2 = (p1.0 - p0.0) * (p2.1 - p0.1) - (p2.0 - p0.0) * (p1.1 - p0.1);
                self.cg3.0 += sign * area2 * (p0.0 + p1.0 + p2.0);
                self.cg3.1 += sign * area2 * (p0.1 + p1.1 + p2.1);
                self.area_sum2 += sign * area2;
            }
            self.segments(pts);
        }
        fn poly(&mut self, p: &Poly) {
            if p.exterior.is_empty() {
                return;
            }
            self.ring(&p.exterior, !is_ccw(&p.exterior));
            for h in &p.holes {
                self.ring(h, is_ccw(h));
            }
        }
    }
    let mut a = Acc::default();
    match g {
        Geom::Point(p) => a.point(*p),
        Geom::Line(l) => a.segments(l),
        Geom::MultiLine(ls) => ls.iter().for_each(|l| a.segments(l)),
        Geom::Polygon(p) => a.poly(p),
        Geom::MultiPolygon(ps) => ps.iter().for_each(|p| a.poly(p)),
    }
    if a.area_sum2.abs() > 0.0 {
        Some((a.cg3.0 / 3.0 / a.area_sum2, a.cg3.1 / 3.0 / a.area_sum2))
    } else if a.total_length > 0.0 {
        Some((
            a.line_cent.0 / a.total_length,
            a.line_cent.1 / a.total_length,
        ))
    } else if a.pt_count > 0 {
        Some((
            a.pt_cent.0 / a.pt_count as f64,
            a.pt_cent.1 / a.pt_count as f64,
        ))
    } else {
        None
    }
}

/// JTS's `InteriorPointArea`: the middle of the widest stretch of a horizontal scan line through the polygon,
/// picking the polygon with the widest one.
fn interior_point_area(polys: &[Poly]) -> Option<C> {
    let mut max_width = -1.0;
    let mut best = None;
    for p in polys {
        if p.exterior.is_empty() {
            continue;
        }
        let (min_y, max_y) = p.exterior.iter().fold((f64::MAX, f64::MIN), |(lo, hi), c| {
            (lo.min(c.1), hi.max(c.1))
        });
        let centre_y = (min_y + max_y) / 2.0;
        let (mut lo_y, mut hi_y) = (min_y, max_y);
        for ring in rings(p) {
            for &(_, y) in ring {
                if y <= centre_y {
                    if y > lo_y {
                        lo_y = y;
                    }
                } else if y < hi_y {
                    hi_y = y;
                }
            }
        }
        let scan_y = (hi_y + lo_y) / 2.0;
        let mut crossings = Vec::new();
        for ring in rings(p) {
            let (rmin, rmax) = ring.iter().fold((f64::MAX, f64::MIN), |(lo, hi), c| {
                (lo.min(c.1), hi.max(c.1))
            });
            if scan_y < rmin || scan_y > rmax {
                continue;
            }
            for w in ring.windows(2) {
                let (p0, p1) = (w[0], w[1]);
                if (p0.1 > scan_y && p1.1 > scan_y) || (p0.1 < scan_y && p1.1 < scan_y) {
                    continue;
                }
                if p0.1 == p1.1
                    || (p0.1 == scan_y && p1.1 < scan_y)
                    || (p1.1 == scan_y && p0.1 < scan_y)
                {
                    continue;
                }
                let x = if p0.0 == p1.0 {
                    p0.0
                } else {
                    let m = (p1.1 - p0.1) / (p1.0 - p0.0);
                    p0.0 + (scan_y - p0.1) / m
                };
                crossings.push(x);
            }
        }
        let mut point = p.exterior[0];
        let mut width = 0.0;
        crossings.sort_by(f64::total_cmp);
        for pair in crossings.chunks_exact(2) {
            if pair[1] - pair[0] > width {
                width = pair[1] - pair[0];
                point = ((pair[0] + pair[1]) / 2.0, scan_y);
            }
        }
        if width > max_width {
            max_width = width;
            best = Some(point);
        }
    }
    best
}

/// JTS's `InteriorPointLine`: the interior vertex nearest the centroid, or else the nearest end point.
fn interior_point_line(lines: &[&[C]], g: &Geom) -> Option<C> {
    let centroid = centroid(g)?;
    let dist = |c: C| ((c.0 - centroid.0).powi(2) + (c.1 - centroid.1).powi(2)).sqrt();
    let mut best: Option<(C, f64)> = None;
    let consider = |best: &mut Option<(C, f64)>, c: C| {
        let d = dist(c);
        if best.is_none_or(|(_, bd)| d < bd) {
            *best = Some((c, d));
        }
    };
    for l in lines {
        for &c in l.iter().skip(1).take(l.len().saturating_sub(2)) {
            consider(&mut best, c);
        }
    }
    if best.is_none() {
        for l in lines {
            if let (Some(&a), Some(&b)) = (l.first(), l.last()) {
                consider(&mut best, a);
                consider(&mut best, b);
            }
        }
    }
    best.map(|(c, _)| c)
}

/// JTS `getInteriorPoint`.
pub fn interior_point(g: &Geom) -> Option<C> {
    match g {
        Geom::Point(p) => Some(*p),
        Geom::Line(l) => interior_point_line(&[l.as_slice()], g),
        Geom::MultiLine(ls) => {
            interior_point_line(&ls.iter().map(Vec::as_slice).collect::<Vec<_>>(), g)
        }
        Geom::Polygon(p) => interior_point_area(std::slice::from_ref(p)),
        Geom::MultiPolygon(ps) => interior_point_area(ps),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn square_centroid_and_interior() {
        let sq = Poly {
            exterior: vec![(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0), (0.0, 0.0)],
            holes: vec![],
        };
        assert_eq!(centroid(&Geom::Polygon(sq.clone())), Some((1.0, 1.0)));
        assert_eq!(interior_point(&Geom::Polygon(sq.clone())), Some((1.0, 1.0)));
        assert!(is_convex(&sq.exterior));
        let l = Poly {
            exterior: vec![
                (0.0, 0.0),
                (4.0, 0.0),
                (4.0, 1.0),
                (1.0, 1.0),
                (1.0, 4.0),
                (0.0, 4.0),
                (0.0, 0.0),
            ],
            holes: vec![],
        };
        assert!(!is_convex(&l.exterior));
    }

    #[test]
    fn quantize_round_trip() {
        let (x, y) = quantized_world(34.78, 32.08);
        assert!((world_lon(x) - 34.78).abs() < 1e-6 && (world_lat(y) - 32.08).abs() < 1e-6);
    }
}
