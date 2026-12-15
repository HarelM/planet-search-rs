//! Mapbox vector tile geometry commands and tile encoding, as Planetiler's `VectorTile` writes them.

use crate::AttrValue;

pub const EXTENT: i32 = 4096;
const SIZE: f64 = 256.0;

const MOVE_TO: u32 = 1;
const LINE_TO: u32 = 2;
const CLOSE_PATH: u32 = 7;

/// Java's `Math.round(double)`: the closest integer, ties toward positive infinity.
pub fn java_round(x: f64) -> i64 {
    let f = x.floor();
    (if x - f >= 0.5 { f + 1.0 } else { f }) as i64
}

pub fn zigzag(n: i32) -> u32 {
    ((n << 1) ^ (n >> 31)) as u32
}

pub fn unzigzag(n: u32) -> i32 {
    ((n >> 1) as i32) ^ (-((n & 1) as i32))
}

fn command_and_length(command: u32, repeat: u32) -> u32 {
    (repeat << 3) | command
}

/// The type of a vector tile geometry; only points and lines are ever emitted by this profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GeomType {
    Point,
    Line,
}

impl GeomType {
    fn min_points(self) -> usize {
        match self {
            GeomType::Point => 1,
            GeomType::Line => 2,
        }
    }

    pub(crate) fn as_byte(self) -> u8 {
        match self {
            GeomType::Point => 1,
            GeomType::Line => 2,
        }
    }

    pub(crate) fn from_byte(b: u8) -> GeomType {
        if b == 1 { GeomType::Point } else { GeomType::Line }
    }
}

/// Planetiler's `VectorTile.VectorGeometry`: encoded commands, possibly with `scale` extra bits of precision.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct VectorGeometry {
    pub commands: Vec<u32>,
    pub geom_type: GeomType,
    pub scale: u8,
}

impl VectorGeometry {
    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    /// `VectorGeometry.unscale`.
    pub fn unscale(&self) -> VectorGeometry {
        if self.scale == 0 {
            return self.clone();
        }
        VectorGeometry { commands: unscale(&self.commands, self.scale, self.geom_type), geom_type: self.geom_type, scale: 0 }
    }

    /// `VectorGeometry.decode` for lines: each part as tile-pixel coordinates (0..256 inside the tile).
    pub fn decode_lines(&self) -> Vec<Vec<(f64, f64)>> {
        let scale = f64::from(EXTENT << self.scale) / SIZE;
        let mut all: Vec<Vec<(f64, f64)>> = Vec::new();
        let (mut x, mut y) = (0i32, 0i32);
        let mut i = 0;
        let (mut length, mut command) = (0u32, 0u32);
        let c = &self.commands;
        while i < c.len() {
            if length == 0 {
                length = c[i] >> 3;
                command = c[i] & 7;
                i += 1;
            }
            if length > 0 {
                if command == MOVE_TO {
                    all.push(Vec::new());
                }
                if command == CLOSE_PATH {
                    if let Some(cur) = all.last_mut()
                        && self.geom_type != GeomType::Point
                        && !cur.is_empty()
                        && cur.first() != cur.last()
                    {
                        let first = cur[0];
                        cur.push(first);
                    }
                    length -= 1;
                    continue;
                }
                x = x.wrapping_add(unzigzag(c[i]));
                y = y.wrapping_add(unzigzag(c[i + 1]));
                i += 2;
                length -= 1;
                if let Some(cur) = all.last_mut() {
                    cur.push((f64::from(x) / scale, f64::from(y) / scale));
                }
            }
        }
        all.retain(|seq| seq.len() > 1);
        all
    }

    /// `VectorGeometry.hilbertIndex`.
    pub fn hilbert_index(&self) -> u32 {
        if self.commands.len() < 3 {
            return 0;
        }
        crate::hilbert::hilbert_xy_to_index(15, self.commands[1] >> self.scale, self.commands[2] >> self.scale)
    }
}

/// `VectorTile.unscale`: drops the extra precision bits, collapsing points that become equal and shapes that
/// fall below their type's minimum number of points.
fn unscale(commands: &[u32], scale: u8, geom_type: GeomType) -> Vec<u32> {
    let mut result: Vec<u32> = Vec::with_capacity(commands.len());
    let (mut length, mut command) = (0i64, 0u32);
    let mut i = 0;
    let (mut in_x, mut in_y) = (0i32, 0i32);
    let (mut out_x, mut out_y) = (0i32, 0i32);
    let (mut start_x, mut start_y) = (0i32, 0i32);
    let scale_factor = 2f64.powi(-i32::from(scale));
    let mut length_idx = 0usize;
    let mut move_to_idx = 0usize;
    let mut points_in_shape = 0usize;
    let mut first = true;
    while i < commands.len() {
        if length <= 0 {
            length = i64::from(commands[i]);
            i += 1;
            length_idx = result.len();
            result.push(length as u32);
            command = (length & 7) as u32;
            length >>= 3;
        }
        if length > 0 {
            if command == MOVE_TO {
                if !first && points_in_shape < geom_type.min_points() {
                    let prev_command = result[length_idx];
                    result.truncate(move_to_idx);
                    result.push(prev_command);
                    out_x = start_x;
                    out_y = start_y;
                }
                points_in_shape = 0;
                start_x = out_x;
                start_y = out_y;
                move_to_idx = result.len() - 1;
            }
            first = false;
            if command == CLOSE_PATH {
                points_in_shape += 1;
                length -= 1;
                continue;
            }
            let dx = unzigzag(commands[i]);
            let dy = unzigzag(commands[i + 1]);
            i += 2;
            length -= 1;
            in_x = in_x.wrapping_add(dx);
            in_y = in_y.wrapping_add(dy);
            let next_x = java_round(f64::from(in_x) * scale_factor) as i32;
            let next_y = java_round(f64::from(in_y) * scale_factor) as i32;
            if next_x == out_x && next_y == out_y && command == LINE_TO {
                let command_length = i64::from(result[length_idx]) - 8;
                if command_length < 8 {
                    result.truncate(length_idx);
                } else {
                    result[length_idx] = command_length as u32;
                }
            } else {
                points_in_shape += 1;
                result.push(zigzag(next_x - out_x));
                result.push(zigzag(next_y - out_y));
                out_x = next_x;
                out_y = next_y;
            }
        }
    }
    if points_in_shape < geom_type.min_points() {
        result.truncate(move_to_idx);
    }
    result
}

/// Planetiler's `VectorTile.CommandEncoder`: tile-pixel coordinates to commands at `4096 << scale` extent.
pub struct CommandEncoder {
    result: Vec<u32>,
    scale: f64,
    x: i32,
    y: i32,
}

impl CommandEncoder {
    pub fn new(scale: u8) -> Self {
        CommandEncoder { result: Vec::new(), scale: f64::from(EXTENT << scale) / SIZE, x: 0, y: 0 }
    }

    /// Encodes one point.
    pub fn point(&mut self, x: f64, y: f64) {
        self.encode(&[(x, y)], GeomType::Point);
    }

    /// Encodes one line string; a MultiLineString is several calls, which share the cursor as in Planetiler.
    pub fn line(&mut self, coords: &[(f64, f64)]) {
        self.encode(coords, GeomType::Line);
    }

    fn encode(&mut self, cs: &[(f64, f64)], geom_type: GeomType) {
        assert!(!cs.is_empty(), "empty geometry");
        let start_idx = self.result.len();
        let (start_x, start_y) = (self.x, self.y);
        let mut num_points = 0usize;
        let mut line_to_index = 0usize;
        let mut line_to_length: i64 = 0;
        for (i, &(cx, cy)) in cs.iter().enumerate() {
            if i == 0 {
                self.result.push(command_and_length(MOVE_TO, 1));
            }
            let x = java_round(cx * self.scale) as i32;
            let y = java_round(cy * self.scale) as i32;
            if i > 0 && x == self.x && y == self.y {
                line_to_length -= 1;
                continue;
            }
            self.result.push(zigzag(x - self.x));
            self.result.push(zigzag(y - self.y));
            num_points += 1;
            self.x = x;
            self.y = y;
            if i == 0 && cs.len() > 1 {
                line_to_index = self.result.len();
                line_to_length = cs.len() as i64 - 1;
                self.result.push(command_and_length(LINE_TO, line_to_length as u32));
            }
        }
        if line_to_index > 0 {
            if line_to_length == 0 {
                self.result.remove(line_to_index);
            } else {
                self.result[line_to_index] = command_and_length(LINE_TO, line_to_length as u32);
            }
        }
        if num_points < geom_type.min_points() {
            self.result.truncate(start_idx);
            self.x = start_x;
            self.y = start_y;
        }
    }

    pub fn finish(self) -> Vec<u32> {
        self.result
    }
}

/// `VectorTile.encodeGeometry` of a point.
pub fn encode_point(x: f64, y: f64) -> VectorGeometry {
    let mut e = CommandEncoder::new(0);
    e.point(x, y);
    VectorGeometry { commands: e.finish(), geom_type: GeomType::Point, scale: 0 }
}

/// `VectorTile.encodeGeometry` of a line or multi-line in tile pixels.
pub fn encode_lines(lines: &[Vec<(f64, f64)>], scale: u8) -> VectorGeometry {
    let mut e = CommandEncoder::new(scale);
    for line in lines {
        e.line(line);
    }
    VectorGeometry { commands: e.finish(), geom_type: GeomType::Line, scale }
}

/// `VectorTile.hilbertIndex(Geometry)`: the hilbert index of a geometry's first coordinate.
pub fn hilbert_index_of_first(x: f64, y: f64) -> u32 {
    let hx = zigzag(java_round(x * f64::from(EXTENT) / SIZE) as i32);
    let hy = zigzag(java_round(y * f64::from(EXTENT) / SIZE) as i32);
    crate::hilbert::hilbert_xy_to_index(15, hx, hy)
}

// ---- protobuf writing ------------------------------------------------------------------------------------------

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_key(out: &mut Vec<u8>, field: u32, wire: u32) {
    put_varint(out, u64::from((field << 3) | wire));
}

fn put_bytes(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
    put_key(out, field, 2);
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn put_packed(out: &mut Vec<u8>, field: u32, values: &[u32]) {
    if values.is_empty() {
        return;
    }
    let mut buf = Vec::with_capacity(values.len() * 2);
    for &v in values {
        put_varint(&mut buf, u64::from(v));
    }
    put_bytes(out, field, &buf);
}

/// A value-table key with Java `Object.equals` semantics: a Double and a Long of the same number differ, and
/// doubles compare by bits.
#[derive(Clone, PartialEq, Eq, Hash)]
enum ValueKey {
    Str(String),
    Double(u64),
    Long(i64),
    Bool(bool),
}

impl ValueKey {
    fn of(v: &AttrValue) -> ValueKey {
        match v {
            AttrValue::Str(s) => ValueKey::Str(s.clone()),
            AttrValue::Double(d) => ValueKey::Double(d.to_bits()),
            AttrValue::Long(l) => ValueKey::Long(*l),
            AttrValue::Bool(b) => ValueKey::Bool(*b),
        }
    }
}

/// One layer of a tile being built: Planetiler's `VectorTile.Layer` with its key and value tables.
#[derive(Default)]
pub struct LayerBuilder {
    keys: Vec<String>,
    key_index: std::collections::HashMap<String, u32>,
    values: Vec<AttrValue>,
    value_index: std::collections::HashMap<ValueKey, u32>,
    features: Vec<(u64, Vec<u32>, VectorGeometry)>,
}

impl LayerBuilder {
    /// Adds a feature with an unscaled geometry; one with no commands is left out, as `addLayerFeatures` does.
    pub fn add(&mut self, id: u64, attrs: &[(String, AttrValue)], geometry: VectorGeometry) {
        if geometry.commands.is_empty() {
            return;
        }
        let mut tags = Vec::with_capacity(attrs.len() * 2);
        for (k, v) in attrs {
            let ki = match self.key_index.get(k) {
                Some(&i) => i,
                None => {
                    let i = self.keys.len() as u32;
                    self.keys.push(k.clone());
                    self.key_index.insert(k.clone(), i);
                    i
                }
            };
            let vk = ValueKey::of(v);
            let vi = match self.value_index.get(&vk) {
                Some(&i) => i,
                None => {
                    let i = self.values.len() as u32;
                    self.values.push(v.clone());
                    self.value_index.insert(vk, i);
                    i
                }
            };
            tags.push(ki);
            tags.push(vi);
        }
        self.features.push((id, tags, geometry));
    }

    pub fn num_features(&self) -> usize {
        self.features.len()
    }

    fn encode(&self, name: &str) -> Vec<u8> {
        let mut out = Vec::new();
        put_bytes(&mut out, 1, name.as_bytes());
        for (id, tags, geometry) in &self.features {
            let mut f = Vec::new();
            if *id != 0 {
                put_key(&mut f, 1, 0);
                put_varint(&mut f, *id);
            }
            put_packed(&mut f, 2, tags);
            put_key(&mut f, 3, 0);
            put_varint(&mut f, u64::from(match geometry.geom_type {
                GeomType::Point => 1u32,
                GeomType::Line => 2,
            }));
            put_packed(&mut f, 4, &geometry.commands);
            put_bytes(&mut out, 2, &f);
        }
        for k in &self.keys {
            put_bytes(&mut out, 3, k.as_bytes());
        }
        for v in &self.values {
            let mut vb = Vec::new();
            match v {
                AttrValue::Str(s) => put_bytes(&mut vb, 1, s.as_bytes()),
                AttrValue::Double(d) => {
                    put_key(&mut vb, 3, 1);
                    vb.extend_from_slice(&d.to_le_bytes());
                }
                AttrValue::Long(l) => {
                    put_key(&mut vb, 6, 0);
                    put_varint(&mut vb, ((l << 1) ^ (l >> 63)) as u64);
                }
                AttrValue::Bool(b) => {
                    put_key(&mut vb, 7, 0);
                    put_varint(&mut vb, u64::from(*b));
                }
            }
            put_bytes(&mut out, 4, &vb);
        }
        put_key(&mut out, 5, 0);
        put_varint(&mut out, EXTENT as u64);
        put_key(&mut out, 15, 0);
        put_varint(&mut out, 2);
        out
    }
}

/// Encodes a tile from its layers, in the order given (callers pass them sorted by name, as Planetiler's TreeMap).
pub fn encode_tile(layers: &[(String, LayerBuilder)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, layer) in layers {
        let bytes = layer.encode(name);
        put_bytes(&mut out, 3, &bytes);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn point_commands() {
        // a point at tile pixel (25, 17.5) is (400, 280) in 4096 extent
        let g = encode_point(25.0, 17.5);
        assert_eq!(g.commands, vec![9, zigzag(400), zigzag(280)]);
        assert_eq!(g.commands, vec![9, 800, 560]);
    }

    #[test]
    fn line_commands() {
        // the MVT spec example: LineString (2,2) (2,10) (10,10) in extent units
        let px = |v: f64| v * 256.0 / 4096.0;
        let g = encode_lines(&[vec![(px(2.0), px(2.0)), (px(2.0), px(10.0)), (px(10.0), px(10.0))]], 0);
        assert_eq!(g.commands, vec![9, 4, 4, 18, 0, 16, 16, 0]);
        // repeated points collapse
        let g = encode_lines(&[vec![(px(2.0), px(2.0)), (px(2.0), px(2.0)), (px(3.0), px(2.0))]], 0);
        assert_eq!(g.commands, vec![9, 4, 4, 10, 2, 0]);
        // a line that collapses to one point is dropped
        let g = encode_lines(&[vec![(px(2.0), px(2.0)), (px(2.0), px(2.0))]], 0);
        assert!(g.commands.is_empty());
    }

    #[test]
    fn unscale_matches_unscaled_encoding() {
        let line = vec![(1.0, 1.0), (1.0001, 1.0), (10.3, 7.7), (100.0, 200.0)];
        let scaled = encode_lines(std::slice::from_ref(&line), 4);
        let direct = encode_lines(std::slice::from_ref(&line), 0);
        assert_eq!(scaled.unscale().commands, direct.commands);
        let decoded = scaled.decode_lines();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].len(), 3); // (1.0001, 1) rounds onto (1, 1) and is dropped
        assert!((decoded[0][1].0 - 10.3).abs() < 1.0 / 256.0);
    }
}
