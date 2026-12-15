//! `FeatureMerge.mergeLineStrings`: merges the line features of a tile layer that share all their attributes.

use std::collections::HashMap;

use crate::loop_line_merger::LoopLineMerger;
use crate::mvt::{GeomType, encode_lines, hilbert_index_of_first};
use crate::{AttrValue, TileFeature};

/// The attributes as a hashable key with Java `Map.equals` semantics on the values.
fn attrs_key(attrs: &[(String, AttrValue)]) -> Vec<u8> {
    let mut sorted: Vec<&(String, AttrValue)> = attrs.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Vec::new();
    for (k, v) in sorted {
        out.extend_from_slice(&(k.len() as u32).to_le_bytes());
        out.extend_from_slice(k.as_bytes());
        match v {
            AttrValue::Str(s) => {
                out.push(0);
                out.extend_from_slice(&(s.len() as u32).to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            AttrValue::Double(d) => {
                out.push(1);
                out.extend_from_slice(&d.to_bits().to_le_bytes());
            }
            AttrValue::Long(l) => {
                out.push(2);
                out.extend_from_slice(&l.to_le_bytes());
            }
            AttrValue::Bool(b) => {
                out.push(3);
                out.push(u8::from(*b));
            }
        }
    }
    out
}

/// `removeDetailOutsideTile`: keeps the parts of a line whose segments touch the tile grown by `buffer` pixels.
fn remove_detail_outside_tile(input: &[(f64, f64)], buffer: f64, output: &mut Vec<Vec<(f64, f64)>>) {
    let mut current: Vec<(f64, f64)> = Vec::new();
    let add = |current: &mut Vec<(f64, f64)>, p: (f64, f64)| {
        if current.last() != Some(&p) {
            current.push(p);
        }
    };
    let (min, max) = (-buffer, 256.0 + buffer);
    let intersects = |x1: f64, x2: f64, y1: f64, y2: f64| {
        let (minx, maxx) = (x1.min(x2), x1.max(x2));
        let (miny, maxy) = (y1.min(y2), y1.max(y2));
        !(minx > max || maxx < min || miny > max || maxy < min)
    };
    let mut was_in = false;
    let (mut x, mut y) = input[0];
    for &(next_x, next_y) in &input[1..] {
        let now_in = intersects(x, next_x, y, next_y);
        if now_in || was_in {
            add(&mut current, (x, y));
        } else if !current.is_empty() {
            if current.len() >= 2 {
                output.push(std::mem::take(&mut current));
            }
            current = Vec::new();
        }
        was_in = now_in;
        x = next_x;
        y = next_y;
    }
    let (last_x, last_y) = input[input.len() - 1];
    if intersects(x, last_x, y, last_y) || was_in {
        add(&mut current, (last_x, last_y));
    }
    if current.len() >= 2 {
        output.push(current);
    }
}

/// `FeatureMerge.mergeLineStrings(features, minLength, tolerance, buffer)`: features that are not lines come
/// first, then one feature per group of lines with equal attributes, carrying the first one's id and attributes.
pub fn merge_line_strings(items: Vec<TileFeature>, min_length: f64, tolerance: f64, buffer: f64) -> Vec<TileFeature> {
    let mut result: Vec<TileFeature> = Vec::with_capacity(items.len());
    let mut groups: Vec<Vec<TileFeature>> = Vec::new();
    let mut index: HashMap<Vec<u8>, usize> = HashMap::new();
    for feature in items {
        if feature.geometry.geom_type != GeomType::Line {
            result.push(feature);
        } else {
            let key = attrs_key(&feature.attrs);
            let i = *index.entry(key).or_insert_with(|| {
                groups.push(Vec::new());
                groups.len() - 1
            });
            groups[i].push(feature);
        }
    }
    for group in groups {
        if group.len() == 1 && buffer <= 0.0 && min_length <= 0.0 {
            result.extend(group);
            continue;
        }
        let mut merger = LoopLineMerger::default();
        merger.tolerance = tolerance;
        merger.merge_strokes = true;
        merger.min_length = min_length;
        merger.loop_min_length = min_length;
        merger.stub_min_length = min_length.min(0.5);
        for feature in &group {
            for line in feature.geometry.decode_lines() {
                merger.add(line);
            }
        }
        let mut output: Vec<Vec<(f64, f64)>> = Vec::new();
        for line in merger.merged_line_strings() {
            if buffer >= 0.0 {
                remove_detail_outside_tile(&line, buffer, &mut output);
            } else {
                output.push(line);
            }
        }
        if !output.is_empty() {
            // sortByHilbertIndex: a stable sort by the hilbert index of each line's first coordinate
            output.sort_by_key(|line| hilbert_index_of_first(line[0].0, line[0].1));
            let mut first = group.into_iter().next().expect("group is not empty");
            first.geometry = encode_lines(&output, 0);
            result.push(first);
        }
    }
    result
}
