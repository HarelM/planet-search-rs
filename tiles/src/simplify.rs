//! Planetiler's `DouglasPeuckerSimplifier`, for lines only.

fn sq_seg_dist(px: f64, py: f64, p1x: f64, p1y: f64, p2x: f64, p2y: f64) -> f64 {
    let (mut x, mut y) = (p1x, p1y);
    let (mut dx, mut dy) = (p2x - x, p2y - y);
    if dx != 0.0 || dy != 0.0 {
        let t = ((px - x) * dx + (py - y) * dy) / (dx * dx + dy * dy);
        if t > 1.0 {
            x = p2x;
            y = p2y;
        } else if t > 0.0 {
            x += dx * t;
            y += dy * t;
        }
    }
    dx = px - x;
    dy = py - y;
    dx * dx + dy * dy
}

fn subsimplify(input: &[(f64, f64)], out: &mut Vec<(f64, f64)>, first: usize, last: usize, sq_tolerance: f64) {
    let mut max_sq_dist = sq_tolerance;
    let mut index = None;
    let (p1x, p1y) = input[first];
    let (p2x, p2y) = input[last];
    for (i, &(px, py)) in input.iter().enumerate().take(last).skip(first + 1) {
        let sq = sq_seg_dist(px, py, p1x, p1y, p2x, p2y);
        if sq > max_sq_dist {
            index = Some(i);
            max_sq_dist = sq;
        }
    }
    if let Some(index) = index {
        if index - first > 1 {
            subsimplify(input, out, first, index, sq_tolerance);
        }
        out.push(input[index]);
        if last - index > 1 {
            subsimplify(input, out, index, last, sq_tolerance);
        }
    }
}

/// Simplifies a line with a distance tolerance; a line of two points or fewer is returned as is.
pub fn simplify_line(coords: &[(f64, f64)], tolerance: f64) -> Vec<(f64, f64)> {
    if coords.len() <= 2 || tolerance < 0.0 {
        return coords.to_vec();
    }
    let sq_tolerance = tolerance * tolerance.abs();
    let mut result = Vec::with_capacity(coords.len().min(64));
    result.push(coords[0]);
    subsimplify(coords, &mut result, 0, coords.len() - 1, sq_tolerance);
    result.push(coords[coords.len() - 1]);
    result
}

/// The Euclidean length of a line.
pub fn length(coords: &[(f64, f64)]) -> f64 {
    coords.windows(2).map(|w| ((w[1].0 - w[0].0).powi(2) + (w[1].1 - w[0].1).powi(2)).sqrt()).sum()
}
