//! A port of Planetiler's `util/LoopLineMerger`, the merger behind `FeatureMerge.mergeLineStrings`. Lines are
//! snapped to the tile precision (1/16 pixel), noded where they share a vertex, merged through degree-two nodes,
//! optionally loop-broken and stub-trimmed, simplified, and stroke-merged by angle.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

use crate::mvt::java_round;
use crate::simplify::simplify_line;

type Coord = (f64, f64);

/// The coordinate as a hash key; equality as Java's `Coordinate.equals` (2D, by value).
fn key(c: Coord) -> (u64, u64) {
    // -0.0 and 0.0 are equal coordinates in JTS
    let n = |v: f64| if v == 0.0 { 0f64.to_bits() } else { v.to_bits() };
    (n(c.0), n(c.1))
}

fn distance(a: Coord, b: Coord) -> f64 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

struct Node {
    id: usize,
    coordinate: Coord,
    edges: Vec<usize>,
}

struct Edge {
    from: usize,
    to: usize,
    length: f64,
    main: bool,
    removed: bool,
    reversed: usize,
    coordinates: Vec<Coord>,
}

pub struct LoopLineMerger {
    input: Vec<Vec<Coord>>,
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    output: Vec<usize>,
    precision_scale: f64,
    pub min_length: f64,
    pub loop_min_length: f64,
    pub stub_min_length: f64,
    pub tolerance: f64,
    pub merge_strokes: bool,
}

impl Default for LoopLineMerger {
    fn default() -> Self {
        LoopLineMerger {
            input: Vec::new(),
            nodes: Vec::new(),
            edges: Vec::new(),
            output: Vec::new(),
            precision_scale: 4096.0 / 256.0,
            min_length: 0.0,
            loop_min_length: 0.0,
            stub_min_length: 0.0,
            tolerance: -1.0,
            merge_strokes: false,
        }
    }
}

fn line_length(coords: &[Coord]) -> f64 {
    coords.windows(2).map(|w| distance(w[0], w[1])).sum()
}

/// `Angle.angle(p0, p1)`.
fn angle(p0: Coord, p1: Coord) -> f64 {
    (p1.1 - p0.1).atan2(p1.0 - p0.0)
}

/// `Angle.normalize`: into (-pi, pi].
fn normalize(mut a: f64) -> f64 {
    use std::f64::consts::PI;
    while a > PI {
        a -= 2.0 * PI;
    }
    while a <= -PI {
        a += 2.0 * PI;
    }
    a
}

#[derive(PartialEq)]
struct MinF64<T>(f64, T);

impl<T: PartialEq> Eq for MinF64<T> {}

impl<T: PartialEq> PartialOrd for MinF64<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T: PartialEq> Ord for MinF64<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        // reversed, for a min-heap
        other.0.partial_cmp(&self.0).unwrap_or(Ordering::Equal)
    }
}

impl LoopLineMerger {
    pub fn add(&mut self, line: Vec<Coord>) {
        self.input.push(line);
    }

    fn make_precise(&self, v: f64) -> f64 {
        java_round(v * self.precision_scale) as f64 / self.precision_scale
    }

    fn new_node(&mut self, c: Coord) -> usize {
        let id = self.nodes.len();
        self.nodes.push(Node { id, coordinate: c, edges: Vec::new() });
        id
    }

    /// `new Edge(from, to, coords, length)`: the main edge and its reverse.
    fn new_edge(&mut self, from: usize, to: usize, coordinates: Vec<Coord>, length: f64) -> usize {
        let main = self.edges.len();
        let rev = main + 1;
        let mut reversed_coords = coordinates.clone();
        reversed_coords.reverse();
        self.edges.push(Edge { from, to, length, main: true, removed: false, reversed: rev, coordinates });
        self.edges.push(Edge {
            from: to,
            to: from,
            length,
            main: false,
            removed: false,
            reversed: main,
            coordinates: reversed_coords,
        });
        main
    }

    /// `Node.addEdge`: an edge with the same coordinates as one already there is not added again.
    fn add_edge(&mut self, node: usize, edge: usize) {
        let dup = self.nodes[node].edges.iter().any(|&o| self.edges[o].coordinates == self.edges[edge].coordinates);
        if !dup {
            self.nodes[node].edges.push(edge);
        }
    }

    fn remove_edge_from_node(&mut self, node: usize, edge: usize) {
        if let Some(pos) = self.nodes[node].edges.iter().position(|&e| e == edge) {
            self.nodes[node].edges.remove(pos);
        }
    }

    /// `Edge.remove`.
    fn remove(&mut self, edge: usize) {
        if !self.edges[edge].removed {
            let (from, to, rev) = (self.edges[edge].from, self.edges[edge].to, self.edges[edge].reversed);
            self.remove_edge_from_node(from, edge);
            self.remove_edge_from_node(to, rev);
            self.edges[edge].removed = true;
        }
    }

    fn is_loop(&self, edge: usize) -> bool {
        self.edges[edge].from == self.edges[edge].to
    }

    fn node_lines(&self) -> Vec<Vec<Coord>> {
        let mut node_counts: HashMap<(u64, u64), u32> = HashMap::new();
        let mut coords: Vec<Vec<Coord>> = Vec::with_capacity(self.input.len());
        for line in &self.input {
            let mut snapped: Vec<Coord> = Vec::with_capacity(line.len());
            let mut last: Option<Coord> = None;
            for &(x, y) in line {
                let current = (self.make_precise(x), self.make_precise(y));
                if last.is_none_or(|l| l != current) {
                    snapped.push(current);
                    *node_counts.entry(key(current)).or_insert(0) += 1;
                }
                last = Some(current);
            }
            if snapped.len() >= 2 {
                coords.push(snapped);
            }
        }
        let mut result = Vec::with_capacity(coords.len());
        for seq in coords {
            let mut start = 0;
            for i in 0..seq.len() {
                if i > 0 && i < seq.len() - 1 && node_counts[&key(seq[i])] > 1 {
                    result.push(seq[start..=i].to_vec());
                    start = i;
                }
            }
            if start < seq.len() {
                result.push(seq[start..].to_vec());
            }
        }
        result
    }

    fn build_nodes(&mut self, edges: Vec<Vec<Coord>>) {
        let mut nodes: HashMap<(u64, u64), usize> = HashMap::new();
        for seq in edges {
            let first = seq[0];
            let first_node = match nodes.get(&key(first)) {
                Some(&n) => n,
                None => {
                    let n = self.new_node(first);
                    nodes.insert(key(first), n);
                    self.output.push(n);
                    n
                }
            };
            let last = seq[seq.len() - 1];
            let last_node = match nodes.get(&key(last)) {
                Some(&n) => n,
                None => {
                    let n = self.new_node(last);
                    nodes.insert(key(last), n);
                    self.output.push(n);
                    n
                }
            };
            let length = line_length(&seq);
            let edge = self.new_edge(first_node, last_node, seq, length);
            self.add_edge(first_node, edge);
            if first_node != last_node {
                let rev = self.edges[edge].reversed;
                self.add_edge(last_node, rev);
            }
        }
    }

    fn degree_two_merge_all(&mut self) {
        for i in 0..self.output.len() {
            let node = self.output[i];
            self.degree_two_merge(node);
        }
        let nodes = &self.nodes;
        self.output.retain(|&n| !nodes[n].edges.is_empty());
    }

    fn degree_two_merge(&mut self, node: usize) -> Option<usize> {
        if self.nodes[node].edges.len() == 2 {
            let a = self.nodes[node].edges[0];
            let b = self.nodes[node].edges[1];
            if !self.is_loop(a) && !self.is_loop(b) {
                return Some(self.merge_two_edges(node, a, b));
            }
        }
        None
    }

    fn merge_two_edges(&mut self, node: usize, edge1: usize, edge2: usize) -> usize {
        let (a, b) = if self.edges[edge1].main { (edge2, edge1) } else { (edge1, edge2) };
        self.remove_edge_from_node(node, a);
        self.remove_edge_from_node(node, b);
        let mut coordinates: Vec<Coord> = self.edges[a].coordinates.iter().rev().copied().collect();
        coordinates.extend_from_slice(&self.edges[b].coordinates[1..]);
        let (a_to, b_to) = (self.edges[a].to, self.edges[b].to);
        let length = self.edges[a].length + self.edges[b].length;
        let c = self.new_edge(a_to, b_to, coordinates, length);
        let (a_rev, b_rev) = (self.edges[a].reversed, self.edges[b].reversed);
        self.remove_edge_from_node(a_to, a_rev);
        self.remove_edge_from_node(b_to, b_rev);
        self.add_edge(a_to, c);
        if a_to != b_to {
            let c_rev = self.edges[c].reversed;
            self.add_edge(b_to, c_rev);
        }
        c
    }

    fn angle_to(&self, e: usize, other: usize) -> f64 {
        let c = &self.edges[e].coordinates;
        let o = &self.edges[other].coordinates;
        (normalize(angle(c[0], c[1]) - angle(o[0], o[1]))).abs()
    }

    fn stroke_merge(&mut self) {
        for i in 0..self.output.len() {
            let node = self.output[i];
            let edges: Vec<usize> = self.nodes[node].edges.clone();
            if edges.len() >= 2 {
                let mut pairs: Vec<(usize, usize, f64)> = Vec::new();
                for i in 0..edges.len() {
                    for j in i + 1..edges.len() {
                        if edges[i] != self.edges[edges[j]].reversed {
                            pairs.push((edges[i], edges[j], self.angle_to(edges[i], edges[j])));
                        }
                    }
                }
                // List.sort is stable, and the pairs are then walked from the largest angle down
                pairs.sort_by(|a, b| a.2.partial_cmp(&b.2).unwrap_or(Ordering::Equal));
                let mut merged: Vec<usize> = Vec::new();
                for &(a, b, _) in pairs.iter().rev() {
                    if merged.contains(&a) || merged.contains(&b) {
                        continue;
                    }
                    let from = self.edges[a].from;
                    self.merge_two_edges(from, a, b);
                    merged.push(a);
                    merged.push(b);
                }
            }
        }
    }

    fn shortest_distance_a_star(&self, start: usize, end: usize, exclude: usize, max_length: f64) -> f64 {
        let mut best: HashMap<usize, f64> = HashMap::new();
        let mut frontier: BinaryHeap<MinF64<(usize, u64)>> = BinaryHeap::new();
        if exclude != start {
            let d = distance(self.nodes[start].coordinate, self.nodes[end].coordinate);
            frontier.push(MinF64(d, (start, 0f64.to_bits())));
        }
        while let Some(MinF64(_, (current, len_bits))) = frontier.pop() {
            let length = f64::from_bits(len_bits);
            if current == end {
                return length;
            }
            for &edge in &self.nodes[current].edges {
                let neighbor = self.edges[edge].to;
                if neighbor != exclude {
                    let new_dist = length + self.edges[edge].length;
                    let prev = best.get(&self.nodes[neighbor].id).copied().unwrap_or(f64::INFINITY);
                    if new_dist < prev {
                        best.insert(self.nodes[neighbor].id, new_dist);
                        let min_total = new_dist + distance(self.nodes[neighbor].coordinate, self.nodes[end].coordinate);
                        if min_total <= max_length {
                            frontier.push(MinF64(min_total, (neighbor, new_dist.to_bits())));
                        }
                    }
                }
            }
        }
        f64::INFINITY
    }

    fn break_loops(&mut self) {
        for i in 0..self.output.len() {
            let node = self.output[i];
            if self.nodes[node].edges.len() <= 1 {
                continue;
            }
            for current in self.nodes[node].edges.clone() {
                if !self.nodes[node].edges.contains(&current) {
                    continue;
                }
                let mut loops: Vec<(usize, f64)> = Vec::new();
                for &other in &self.nodes[node].edges {
                    let (c_to, c_from) = (self.edges[current].to, self.edges[current].from);
                    let ol = self.edges[other].length;
                    let distance = ol + self.shortest_distance_a_star(self.edges[other].to, c_to, c_from, self.loop_min_length - ol);
                    if distance <= self.loop_min_length {
                        loops.push((other, distance));
                    }
                }
                if loops.len() > 1 {
                    let min = loops
                        .iter()
                        .enumerate()
                        .min_by(|a, b| a.1.1.partial_cmp(&b.1.1).unwrap_or(Ordering::Equal))
                        .map(|(i, _)| i)
                        .expect("non-empty");
                    for (i, &(edge, _)) in loops.iter().enumerate() {
                        if i != min {
                            self.remove(edge);
                        }
                    }
                }
            }
        }
    }

    fn is_short_stub_edge(&self, edge: usize) -> bool {
        let e = &self.edges[edge];
        !e.removed
            && e.length < self.stub_min_length
            && (self.nodes[e.from].edges.len() == 1 || self.nodes[e.to].edges.len() == 1 || e.from == e.to)
    }

    fn remove_short_stub_edges(&mut self) {
        let mut to_check: BinaryHeap<MinF64<usize>> = BinaryHeap::new();
        for &node in &self.output {
            for &edge in &self.nodes[node].edges {
                if self.is_short_stub_edge(edge) {
                    to_check.push(MinF64(self.edges[edge].length, edge));
                }
            }
        }
        while let Some(MinF64(_, edge)) = to_check.pop() {
            if self.edges[edge].removed {
                continue;
            }
            if self.is_short_stub_edge(edge) {
                self.remove(edge);
            }
            let (from, to) = (self.edges[edge].from, self.edges[edge].to);
            if let Some(merged) = self.degree_two_merge(from) {
                to_check.push(MinF64(self.edges[merged].length, merged));
            }
            if self.nodes[from].edges.len() == 1 {
                let other = self.nodes[from].edges[0];
                if self.is_short_stub_edge(other) {
                    to_check.push(MinF64(self.edges[other].length, other));
                }
            }
            if from != to {
                if let Some(merged) = self.degree_two_merge(to) {
                    to_check.push(MinF64(self.edges[merged].length, merged));
                }
                if self.nodes[to].edges.len() == 1 {
                    let other = self.nodes[to].edges[0];
                    if self.is_short_stub_edge(other) {
                        to_check.push(MinF64(self.edges[other].length, other));
                    }
                }
            }
        }
    }

    fn remove_short_edges(&mut self) {
        for i in 0..self.output.len() {
            let node = self.output[i];
            for edge in self.nodes[node].edges.clone() {
                if self.edges[edge].length < self.min_length {
                    self.remove(edge);
                }
            }
        }
    }

    fn simplify(&mut self) {
        let mut to_remove = Vec::new();
        for i in 0..self.output.len() {
            let node = self.output[i];
            for edge in self.nodes[node].edges.clone() {
                if self.edges[edge].main {
                    if self.tolerance >= 0.0 {
                        let simplified = simplify_line(&self.edges[edge].coordinates, self.tolerance);
                        let rev = self.edges[edge].reversed;
                        let mut reversed = simplified.clone();
                        reversed.reverse();
                        self.edges[edge].coordinates = simplified;
                        self.edges[rev].coordinates = reversed;
                    }
                    let c = &self.edges[edge].coordinates;
                    if c.len() < 2 || (c.len() == 2 && c[0] == c[1]) {
                        to_remove.push(edge);
                    }
                }
            }
        }
        for edge in to_remove {
            self.remove(edge);
        }
    }

    fn remove_duplicated_edges(&mut self) {
        for i in 0..self.output.len() {
            let node = self.output[i];
            let edges = &self.nodes[node].edges;
            let mut to_remove = Vec::new();
            for a in 0..edges.len() {
                for b in a + 1..edges.len() {
                    let (ea, eb) = (&self.edges[edges[a]], &self.edges[edges[b]]);
                    if eb.to == ea.to && ea.coordinates == eb.coordinates {
                        to_remove.push(edges[b]);
                    }
                }
            }
            for edge in to_remove {
                self.remove(edge);
            }
        }
    }

    /// `getMergedLineStrings`.
    pub fn merged_line_strings(mut self) -> Vec<Vec<Coord>> {
        self.output.clear();
        let edges = self.node_lines();
        self.build_nodes(edges);
        self.degree_two_merge_all();
        if self.loop_min_length > 0.0 {
            self.break_loops();
            self.degree_two_merge_all();
        }
        if self.stub_min_length > 0.0 {
            self.remove_short_stub_edges();
        }
        if self.tolerance >= 0.0 {
            self.simplify();
            self.remove_duplicated_edges();
            self.degree_two_merge_all();
        }
        if self.merge_strokes {
            self.stroke_merge();
            self.degree_two_merge_all();
        }
        if self.min_length > 0.0 {
            self.remove_short_edges();
        }
        let mut result = Vec::new();
        for &node in &self.output {
            for &edge in &self.nodes[node].edges {
                if self.edges[edge].main {
                    result.push(self.edges[edge].coordinates.clone());
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(lines: Vec<Vec<Coord>>) -> Vec<Vec<Coord>> {
        let mut m = LoopLineMerger { tolerance: 0.1, merge_strokes: true, ..Default::default() };
        for l in lines {
            m.add(l);
        }
        m.merged_line_strings()
    }

    #[test]
    fn merges_through_degree_two() {
        let out = run(vec![vec![(0.0, 0.0), (10.0, 0.0)], vec![(10.0, 0.0), (20.0, 0.0)]]);
        assert_eq!(out.len(), 1);
        let mut ends = vec![out[0][0], *out[0].last().unwrap()];
        ends.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(ends, vec![(0.0, 0.0), (20.0, 0.0)]);
        // collinear middle point simplified away
        assert_eq!(out[0].len(), 2);
    }

    #[test]
    fn stroke_merge_joins_straightest_pair() {
        // a cross: two straight strokes through (10,0)
        let out = run(vec![
            vec![(0.0, 0.0), (10.0, 0.0)],
            vec![(10.0, 0.0), (20.0, 0.0)],
            vec![(10.0, -10.0), (10.0, 0.0)],
            vec![(10.0, 0.0), (10.0, 10.0)],
        ]);
        assert_eq!(out.len(), 2);
    }
}
