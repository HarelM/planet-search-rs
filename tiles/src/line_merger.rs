//! A port of JTS's non-directed `LineMerger`, which sews lines together where exactly two of them meet, in the
//! same output order and direction as JTS. The app's `MinWayIdFinder` uses it on world coordinates.
//!
//! JTS builds a planar graph keyed by coordinate (nodes iterate in `Coordinate.compareTo` order: x, then y), gives
//! each input line one directed edge per direction, sorts a node's outgoing edges by quadrant and then orientation,
//! starts an edge string at every node whose degree is not two, then at the nodes left over (isolated loops), and
//! reverses a merged line when more of its edges were walked backwards than forwards.

use std::cmp::Ordering;
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
struct Key(f64, f64);

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Key {}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        // Coordinate.compareTo: x, then y; JTS compares with < and >, so -0.0 equals 0.0
        if self.0 < other.0 {
            Ordering::Less
        } else if self.0 > other.0 {
            Ordering::Greater
        } else if self.1 < other.1 {
            Ordering::Less
        } else if self.1 > other.1 {
            Ordering::Greater
        } else {
            Ordering::Equal
        }
    }
}

struct DirEdge {
    to: usize,
    edge: usize,
    forward: bool,
    quadrant: u8,
    p0: (f64, f64),
    p1: (f64, f64),
}

fn quadrant(dx: f64, dy: f64) -> u8 {
    if dx >= 0.0 {
        if dy >= 0.0 { 0 } else { 3 }
    } else if dy >= 0.0 {
        1
    } else {
        2
    }
}

/// `Orientation.index(p1, p2, q)`: 1 when q is left of p1->p2, -1 when right, 0 when collinear.
fn orientation_index(p1: (f64, f64), p2: (f64, f64), q: (f64, f64)) -> i32 {
    let dx1 = p2.0 - p1.0;
    let dy1 = p2.1 - p1.1;
    let dx2 = q.0 - p2.0;
    let dy2 = q.1 - p2.1;
    let det = dx1 * dy2 - dy1 * dx2;
    if det > 0.0 {
        1
    } else if det < 0.0 {
        -1
    } else {
        0
    }
}

fn compare_direction(a: &DirEdge, b: &DirEdge) -> Ordering {
    match a.quadrant.cmp(&b.quadrant) {
        Ordering::Equal => match orientation_index(b.p0, b.p1, a.p1) {
            1 => Ordering::Greater,
            -1 => Ordering::Less,
            _ => Ordering::Equal,
        },
        other => other,
    }
}

/// Merges lines as JTS `LineMerger` does. Each output line has no consecutive repeated points.
pub fn merge(lines: &[Vec<(f64, f64)>]) -> Vec<Vec<(f64, f64)>> {
    let mut node_ids: BTreeMap<Key, usize> = BTreeMap::new();
    let mut node_coords: Vec<(f64, f64)> = Vec::new();
    let mut out_edges: Vec<Vec<usize>> = Vec::new();
    let mut dir_edges: Vec<DirEdge> = Vec::new();
    let mut edge_lines: Vec<usize> = Vec::new();

    let mut node = |c: (f64, f64), node_coords: &mut Vec<(f64, f64)>, out_edges: &mut Vec<Vec<usize>>| -> usize {
        *node_ids.entry(Key(c.0, c.1)).or_insert_with(|| {
            node_coords.push(c);
            out_edges.push(Vec::new());
            node_coords.len() - 1
        })
    };

    for (line_idx, line) in lines.iter().enumerate() {
        let mut coords: Vec<(f64, f64)> = Vec::with_capacity(line.len());
        for &c in line {
            if coords.last() != Some(&c) {
                coords.push(c);
            }
        }
        if coords.len() <= 1 {
            continue;
        }
        let start = coords[0];
        let end = coords[coords.len() - 1];
        let start_node = node(start, &mut node_coords, &mut out_edges);
        let end_node = node(end, &mut node_coords, &mut out_edges);
        let edge = edge_lines.len();
        edge_lines.push(line_idx);
        let d0 = coords[1];
        let d1 = coords[coords.len() - 2];
        let de0 = DirEdge {
            to: end_node,
            edge,
            forward: true,
            quadrant: quadrant(d0.0 - start.0, d0.1 - start.1),
            p0: start,
            p1: d0,
        };
        let de1 = DirEdge {
            to: start_node,
            edge,
            forward: false,
            quadrant: quadrant(d1.0 - end.0, d1.1 - end.1),
            p0: end,
            p1: d1,
        };
        out_edges[start_node].push(dir_edges.len());
        dir_edges.push(de0);
        out_edges[end_node].push(dir_edges.len());
        dir_edges.push(de1);
    }
    for list in &mut out_edges {
        // DirectedEdgeStar.sortEdges: Collections.sort is stable
        list.sort_by(|&a, &b| compare_direction(&dir_edges[a], &dir_edges[b]));
    }
    // the symmetric directed edge is the other one of the same edge: indices 2e and 2e+1
    let sym = |de: usize| de ^ 1;
    let next = |de: usize| -> Option<usize> {
        let to = dir_edges[de].to;
        let out = &out_edges[to];
        if out.len() != 2 {
            return None;
        }
        if out[0] == sym(de) { Some(out[1]) } else { Some(out[0]) }
    };

    let mut edge_marked = vec![false; edge_lines.len()];
    let mut node_marked = vec![false; node_coords.len()];
    let mut strings: Vec<Vec<usize>> = Vec::new();
    let build_from = |n: usize, edge_marked: &mut Vec<bool>, strings: &mut Vec<Vec<usize>>| {
        for &de in &out_edges[n] {
            if edge_marked[dir_edges[de].edge] {
                continue;
            }
            let mut string = Vec::new();
            let mut current = de;
            loop {
                string.push(current);
                edge_marked[dir_edges[current].edge] = true;
                match next(current) {
                    Some(nx) if nx != de => current = nx,
                    _ => break,
                }
            }
            strings.push(string);
        }
    };
    let ordered: Vec<usize> = node_ids.values().copied().collect();
    for &n in &ordered {
        if out_edges[n].len() != 2 {
            build_from(n, &mut edge_marked, &mut strings);
            node_marked[n] = true;
        }
    }
    for &n in &ordered {
        if !node_marked[n] {
            build_from(n, &mut edge_marked, &mut strings);
            node_marked[n] = true;
        }
    }

    strings
        .into_iter()
        .map(|string| {
            let (mut forward, mut reverse) = (0, 0);
            let mut coords: Vec<(f64, f64)> = Vec::new();
            for de in string {
                let d = &dir_edges[de];
                let line = &lines[edge_lines[d.edge]];
                if d.forward {
                    forward += 1;
                    for &c in line {
                        if coords.last() != Some(&c) {
                            coords.push(c);
                        }
                    }
                } else {
                    reverse += 1;
                    for &c in line.iter().rev() {
                        if coords.last() != Some(&c) {
                            coords.push(c);
                        }
                    }
                }
            }
            if reverse > forward {
                coords.reverse();
            }
            coords
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_two_lines_at_a_shared_end() {
        let out = merge(&[vec![(0.0, 0.0), (1.0, 0.0)], vec![(1.0, 0.0), (2.0, 1.0)]]);
        assert_eq!(out, vec![vec![(0.0, 0.0), (1.0, 0.0), (2.0, 1.0)]]);
    }

    #[test]
    fn starts_at_the_smallest_degree_one_node() {
        // given in reverse, the merged line still starts at the end with the smaller x
        let out = merge(&[vec![(2.0, 1.0), (1.0, 0.0)], vec![(1.0, 0.0), (0.0, 0.0)]]);
        assert_eq!(out.len(), 1);
        // both edges were walked backwards from (0,0), so the result is flipped back to the input direction
        assert_eq!(out[0], vec![(2.0, 1.0), (1.0, 0.0), (0.0, 0.0)]);
    }

    #[test]
    fn reverse_majority_flips() {
        // a(forward from the start node) then two edges walked backwards: two reverse beat one forward
        let a = vec![(0.0, 0.0), (1.0, 0.0)];
        let b = vec![(2.0, 0.0), (1.0, 0.0)];
        let c = vec![(3.0, 0.0), (2.0, 0.0)];
        let out = merge(&[a, b, c]);
        assert_eq!(out, vec![vec![(3.0, 0.0), (2.0, 0.0), (1.0, 0.0), (0.0, 0.0)]]);
    }

    #[test]
    fn isolated_ring() {
        let ring = vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 0.0)];
        let out = merge(std::slice::from_ref(&ring));
        assert_eq!(out, vec![ring]);
    }

    #[test]
    fn three_way_junction_is_not_merged() {
        let out = merge(&[
            vec![(0.0, 0.0), (1.0, 0.0)],
            vec![(1.0, 0.0), (2.0, 0.0)],
            vec![(1.0, 0.0), (1.0, 1.0)],
        ]);
        assert_eq!(out.len(), 3);
    }
}
