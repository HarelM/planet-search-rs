//! The tile half of planet-search: what Planetiler 0.9.3 does with the features a profile emits. Features are
//! rendered into per-tile vector tile features as they arrive ([`TileWriter::add`]), buffered and sorted on disk by
//! (tile, layer), and in [`TileWriter::finish`] grouped by tile, post-processed, encoded, gzipped and written to a
//! PMTiles archive.

pub mod clip;
pub mod feature_merge;
pub mod hilbert;
pub mod line_merger;
pub mod loop_line_merger;
pub mod mvt;
pub mod pmtiles;
pub mod simplify;
mod sort;

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock, mpsc};
use std::time::Instant;

pub use feature_merge::merge_line_strings;
pub use mvt::{GeomType, VectorGeometry};

/// `Profile.postProcessLayerFeatures`: given a layer's name, the zoom and the layer's features in one tile, returns
/// the features to write.
pub type PostProcess = dyn Fn(&str, u8, Vec<TileFeature>) -> Vec<TileFeature> + Sync;

/// A tile attribute value, as Planetiler encodes it in a vector tile.
#[derive(Clone, Debug, PartialEq)]
pub enum AttrValue {
    Str(String),
    Double(f64),
    Long(i64),
    Bool(bool),
}

/// A geometry in Planetiler's world coordinates: x = (lon + 180) / 360, y = web-mercator y in 0..1, north at 0.
#[derive(Clone, Debug)]
pub enum WorldGeometry {
    Point { x: f64, y: f64 },
    /// One or more lines; a single line is a one-element vector.
    Lines(Vec<Vec<(f64, f64)>>),
}

/// One feature as the profile emits it: Planetiler's `FeatureCollector.Feature`.
#[derive(Clone, Debug)]
pub struct EmittedFeature {
    pub layer: &'static str,
    pub id: u64,
    pub geometry: WorldGeometry,
    /// In the order the profile set them; a null value is never added. A key set twice keeps its last value.
    pub attrs: Vec<(String, AttrValue)>,
    pub min_zoom: u8,
    pub max_zoom: u8,
    pub buffer_pixels: f64,
    /// Planetiler's `setMinPixelSize`: the minimum size below the maximum zoom. At the maximum zoom Planetiler uses
    /// its own default instead: 0 for points, 1/16 pixel for lines.
    pub min_pixel_size: f64,
}

/// A feature of one layer of one tile, as `Profile.postProcessLayerFeatures` sees it: Planetiler's
/// `VectorTile.Feature`. Line geometries may still carry extra precision bits (`geometry.scale`).
#[derive(Clone, Debug)]
pub struct TileFeature {
    pub layer: String,
    pub id: u64,
    pub geometry: VectorGeometry,
    /// Sorted by key, as Planetiler keeps them in a `TreeMap`.
    pub attrs: Vec<(String, AttrValue)>,
}

impl TileFeature {
    pub fn attr(&self, key: &str) -> Option<&AttrValue> {
        self.attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn set_attr(&mut self, key: &str, value: Option<AttrValue>) {
        self.attrs.retain(|(k, _)| k != key);
        if let Some(v) = value {
            let pos = self.attrs.partition_point(|(k, _)| k.as_str() < key);
            self.attrs.insert(pos, (key.to_owned(), v));
        }
    }
}

/// The tile output settings: Planetiler's arguments and profile metadata.
#[derive(Clone, Debug)]
pub struct TileConfig {
    pub min_zoom: u8,
    pub max_zoom: u8,
    pub tmp_dir: PathBuf,
    pub threads: usize,
    /// Longitude/latitude bounds `[min_lon, min_lat, max_lon, max_lat]`, from the OSM header as Planetiler takes
    /// them; tiles outside are never written. None for the whole world.
    pub bounds: Option<[f64; 4]>,
    /// Memory for buffered rendered features before they are sorted and spilled to `tmp_dir`.
    pub sort_buffer_bytes: usize,
    pub name: String,
    pub description: String,
    pub attribution: String,
    pub overlay: bool,
}

impl TileConfig {
    pub fn new(tmp_dir: PathBuf, threads: usize) -> Self {
        TileConfig {
            min_zoom: 0,
            max_zoom: 14,
            tmp_dir,
            threads,
            bounds: None,
            sort_buffer_bytes: 1 << 30,
            name: String::new(),
            description: String::new(),
            attribution: String::new(),
            overlay: false,
        }
    }
}

/// What [`TileWriter::finish`] did.
#[derive(Clone, Debug, Default)]
pub struct TileStats {
    pub features_rendered: u64,
    pub chunks_spilled: u64,
    pub bytes_spilled: u64,
    pub tiles_written: u64,
    pub tile_entries: u64,
    pub tile_contents: u64,
    pub archive_bytes: u64,
    pub render_and_sort_wait_secs: f64,
    pub encode_secs: f64,
}

// Planetiler config defaults
const MIN_FEATURE_SIZE_AT_MAX_ZOOM: f64 = 256.0 / 4096.0;
const SIMPLIFY_TOLERANCE_AT_MAX_ZOOM: f64 = 256.0 / 4096.0;
const SIMPLIFY_TOLERANCE: f64 = 0.1;
const MAX_MAXZOOM: u8 = 15;

// FeatureGroup key layout
const SORT_KEY_BITS: u32 = 23;
const SORT_KEY_MIN: i32 = -(1 << (SORT_KEY_BITS - 1));
const SORT_KEY_MASK: i64 = (1 << SORT_KEY_BITS) - 1;

fn encode_key(tile_id: u32, layer: u8, sort_key: i32) -> u64 {
    (u64::from(tile_id) << 32) | (u64::from(layer) << 24) | ((((i64::from(sort_key) - i64::from(SORT_KEY_MIN)) & SORT_KEY_MASK) as u64) << 1)
}

fn get_world_x(lon: f64) -> f64 {
    (lon + 180.0) / 360.0
}

fn get_world_lat(y: f64) -> f64 {
    let n = std::f64::consts::PI - 2.0 * std::f64::consts::PI * y;
    (0.5 * (n.exp() - (-n).exp())).atan().to_degrees()
}

fn get_world_y(lat: f64) -> f64 {
    if lat <= get_world_lat(1.1) {
        return 1.1;
    }
    if lat >= get_world_lat(-0.1) {
        return -0.1;
    }
    let sin = lat.to_radians().sin();
    0.5 - 0.25 * ((1.0 + sin) / (1.0 - sin)).ln() / std::f64::consts::PI
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn get_varint(buf: &[u8], pos: &mut usize) -> u64 {
    let mut result = 0u64;
    let mut shift = 0;
    loop {
        let b = buf[*pos];
        *pos += 1;
        result |= u64::from(b & 0x7f) << shift;
        if b < 0x80 {
            return result;
        }
        shift += 7;
    }
}

/// Strings interned once for the whole run: layer names (a byte in the sort key) and attribute keys.
#[derive(Default)]
struct Interner {
    index: HashMap<String, u32>,
    names: Vec<String>,
}

fn intern(lock: &RwLock<Interner>, s: &str) -> u32 {
    if let Some(&i) = lock.read().expect("interner").index.get(s) {
        return i;
    }
    let mut w = lock.write().expect("interner");
    if let Some(&i) = w.index.get(s) {
        return i;
    }
    let i = w.names.len() as u32;
    w.names.push(s.to_owned());
    w.index.insert(s.to_owned(), i);
    i
}

static NEXT_THREAD: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    static THREAD_SLOT: Cell<Option<usize>> = const { Cell::new(None) };
}

fn thread_slot() -> usize {
    THREAD_SLOT.with(|s| match s.get() {
        Some(v) => v,
        None => {
            let v = NEXT_THREAD.fetch_add(1, Ordering::Relaxed);
            s.set(Some(v));
            v
        }
    })
}

/// Renders features into tiles and writes them to a PMTiles archive; see the crate documentation.
pub struct TileWriter {
    config: TileConfig,
    extents: Vec<clip::Extents>,
    layers: RwLock<Interner>,
    keys: RwLock<Interner>,
    shards: Vec<Mutex<sort::Buffer>>,
    shard_limit: usize,
    spilled: Mutex<Vec<PathBuf>>,
    chunk_counter: AtomicU64,
    bytes_spilled: AtomicU64,
    features_rendered: AtomicU64,
    error: Mutex<Option<io::Error>>,
}

impl TileWriter {
    pub fn new(config: TileConfig) -> io::Result<Self> {
        std::fs::create_dir_all(&config.tmp_dir)?;
        let (wx0, wy0, wx1, wy1) = match config.bounds {
            Some([min_lon, min_lat, max_lon, max_lat]) => {
                (get_world_x(min_lon), get_world_y(max_lat), get_world_x(max_lon), get_world_y(min_lat))
            }
            None => (0.0, 0.0, 1.0, 1.0),
        };
        let extents = (0..=MAX_MAXZOOM).map(|z| clip::Extents::for_zoom(z, wx0, wy0, wx1, wy1)).collect();
        let num_shards = config.threads.max(1) * 2;
        let shard_limit = (config.sort_buffer_bytes / num_shards).max(1);
        Ok(TileWriter {
            extents,
            layers: RwLock::default(),
            keys: RwLock::default(),
            shards: (0..num_shards).map(|_| Mutex::new(sort::Buffer::default())).collect(),
            shard_limit,
            spilled: Mutex::new(Vec::new()),
            chunk_counter: AtomicU64::new(0),
            bytes_spilled: AtomicU64::new(0),
            features_rendered: AtomicU64::new(0),
            error: Mutex::new(None),
            config,
        })
    }

    /// The attributes, encoded once per feature and shared by all its tiles: `[n] ([key] [type] [value])*`, sorted
    /// by key with the last value of a key winning, as Planetiler's `TreeMap` keeps them.
    fn encode_attrs(&self, attrs: &[(String, AttrValue)]) -> Vec<u8> {
        let mut map: BTreeMap<&str, &AttrValue> = BTreeMap::new();
        for (k, v) in attrs {
            map.insert(k, v);
        }
        let mut out = Vec::new();
        put_varint(&mut out, map.len() as u64);
        for (k, v) in map {
            put_varint(&mut out, u64::from(intern(&self.keys, k)));
            match v {
                AttrValue::Str(s) => {
                    out.push(0);
                    put_varint(&mut out, s.len() as u64);
                    out.extend_from_slice(s.as_bytes());
                }
                AttrValue::Double(d) => {
                    out.push(1);
                    out.extend_from_slice(&d.to_le_bytes());
                }
                AttrValue::Long(l) => {
                    out.push(2);
                    put_varint(&mut out, ((l << 1) ^ (l >> 63)) as u64);
                }
                AttrValue::Bool(b) => {
                    out.push(3);
                    out.push(u8::from(*b));
                }
            }
        }
        out
    }

    /// Renders one feature at every zoom of its range into per-tile features, as `FeatureRenderer.accept` does,
    /// and buffers them for the sort. Called concurrently from the worker threads.
    pub fn add(&self, feature: EmittedFeature) {
        let min_zoom = feature.min_zoom.max(self.config.min_zoom);
        let max_zoom = feature.max_zoom.min(self.config.max_zoom);
        if min_zoom > max_zoom {
            return;
        }
        let layer = intern(&self.layers, feature.layer) as u8;
        let attrs = self.encode_attrs(&feature.attrs);
        let mut value_prefix = Vec::with_capacity(attrs.len() + 10);
        put_varint(&mut value_prefix, feature.id);
        let mut rendered = sort::Buffer::default();
        let mut push = |tile: (u8, i32, i32), geometry: &VectorGeometry| {
            let tile_id = hilbert::tile_id(u32::from(tile.0), tile.1 as u32, tile.2 as u32);
            let mut value = value_prefix.clone();
            value.push(geometry.geom_type.as_byte() | (geometry.scale << 3));
            value.extend_from_slice(&attrs);
            put_varint(&mut value, geometry.commands.len() as u64);
            for &c in &geometry.commands {
                put_varint(&mut value, u64::from(c));
            }
            rendered.push(encode_key(tile_id, layer, 0), &value);
        };
        match &feature.geometry {
            WorldGeometry::Point { x, y } => {
                for zoom in (min_zoom..=max_zoom).rev() {
                    let scale = f64::from(1u32 << zoom);
                    let buffer = feature.buffer_pixels / 256.0;
                    let ext = &self.extents[zoom as usize];
                    for ((tx, ty), (px, py)) in clip::slice_point(ext, buffer, zoom, x * scale, y * scale) {
                        push((zoom, tx, ty), &mvt::encode_point(px, py));
                    }
                }
            }
            WorldGeometry::Lines(lines) => {
                let lines: Vec<&Vec<(f64, f64)>> = lines.iter().filter(|l| !l.is_empty()).collect();
                if lines.is_empty() {
                    return;
                }
                let simple_line_length = if lines.len() == 1 { simplify::length(lines[0]) } else { -1.0 };
                for zoom in (min_zoom..=max_zoom).rev() {
                    let at_max = zoom == self.config.max_zoom;
                    let scale = f64::from(1u32 << zoom);
                    let min_size = if at_max { MIN_FEATURE_SIZE_AT_MAX_ZOOM } else { feature.min_pixel_size };
                    if min_size > 0.0 && simple_line_length >= 0.0 && simple_line_length * scale * 256.0 < min_size {
                        continue;
                    }
                    let tolerance = (if at_max { SIMPLIFY_TOLERANCE_AT_MAX_ZOOM } else { SIMPLIFY_TOLERANCE }) / 256.0;
                    let min_length = min_size / 256.0;
                    let scaled: Vec<Vec<(f64, f64)>> = lines
                        .iter()
                        .map(|l| {
                            let s: Vec<(f64, f64)> = l.iter().map(|&(x, y)| (x * scale, y * scale)).collect();
                            simplify::simplify_line(&s, tolerance)
                        })
                        .filter(|l| simplify::length(l) >= min_length)
                        .collect();
                    if scaled.is_empty() {
                        continue;
                    }
                    let buffer = feature.buffer_pixels / 256.0;
                    let ext = &self.extents[zoom as usize];
                    let extra_bits = (self.config.max_zoom.max(14) - zoom).min(31 - 14);
                    for ((tx, ty), seqs) in clip::slice_lines(ext, buffer, zoom, &scaled) {
                        let seqs: Vec<Vec<(f64, f64)>> = seqs.into_iter().filter(|s| s.len() > 1).collect();
                        if seqs.is_empty() {
                            continue;
                        }
                        push((zoom, tx, ty), &mvt::encode_lines(&seqs, extra_bits));
                    }
                }
            }
        }
        if rendered.index.is_empty() {
            return;
        }
        self.features_rendered.fetch_add(rendered.index.len() as u64, Ordering::Relaxed);
        let shard = thread_slot() % self.shards.len();
        let full = {
            let mut buf = self.shards[shard].lock().expect("shard");
            for &(key, off, len) in &rendered.index {
                buf.push(key, &rendered.data[off as usize..off as usize + len as usize]);
            }
            if buf.bytes() >= self.shard_limit { Some(std::mem::take(&mut *buf)) } else { None }
        };
        if let Some(mut buf) = full {
            buf.sort();
            let n = self.chunk_counter.fetch_add(1, Ordering::Relaxed);
            let path = self.config.tmp_dir.join(format!("features-{n}.chunk"));
            match sort::spill(&buf, &path) {
                Ok(bytes) => {
                    self.bytes_spilled.fetch_add(bytes, Ordering::Relaxed);
                    self.spilled.lock().expect("spilled").push(path);
                }
                Err(e) => {
                    self.error.lock().expect("error").get_or_insert(e);
                }
            }
        }
    }

    fn decode(&self, key: u64, value: &[u8], layer_names: &[String], key_names: &[String]) -> TileFeature {
        let layer = layer_names[((key >> 24) & 0xff) as usize].clone();
        let mut pos = 0;
        let id = get_varint(value, &mut pos);
        let type_and_scale = value[pos];
        pos += 1;
        let n = get_varint(value, &mut pos) as usize;
        let mut attrs = Vec::with_capacity(n);
        for _ in 0..n {
            let k = key_names[get_varint(value, &mut pos) as usize].clone();
            let tag = value[pos];
            pos += 1;
            let v = match tag {
                0 => {
                    let len = get_varint(value, &mut pos) as usize;
                    let s = String::from_utf8_lossy(&value[pos..pos + len]).into_owned();
                    pos += len;
                    AttrValue::Str(s)
                }
                1 => {
                    let d = f64::from_le_bytes(value[pos..pos + 8].try_into().expect("8 bytes"));
                    pos += 8;
                    AttrValue::Double(d)
                }
                2 => {
                    let z = get_varint(value, &mut pos);
                    AttrValue::Long(((z >> 1) as i64) ^ -((z & 1) as i64))
                }
                _ => {
                    let b = value[pos] != 0;
                    pos += 1;
                    AttrValue::Bool(b)
                }
            };
            attrs.push((k, v));
        }
        let nc = get_varint(value, &mut pos) as usize;
        let mut commands = Vec::with_capacity(nc);
        for _ in 0..nc {
            commands.push(get_varint(value, &mut pos) as u32);
        }
        TileFeature {
            layer,
            id,
            geometry: VectorGeometry { commands, geom_type: GeomType::from_byte(type_and_scale & 7), scale: type_and_scale >> 3 },
            attrs,
        }
    }

    /// Sorts what was rendered, then post-processes, encodes and writes every tile to `out`.
    pub fn finish(
        self,
        out: &Path,
        post_process: &PostProcess,
    ) -> io::Result<TileStats> {
        if let Some(e) = self.error.lock().expect("error").take() {
            return Err(e);
        }
        let started = Instant::now();
        let mut chunks = Vec::new();
        for path in self.spilled.lock().expect("spilled").drain(..) {
            chunks.push(sort::Chunk::open(path)?);
        }
        let chunks_spilled = chunks.len() as u64;
        for shard in &self.shards {
            let mut buf = std::mem::take(&mut *shard.lock().expect("shard"));
            if !buf.index.is_empty() {
                buf.sort();
                chunks.push(sort::Chunk::Memory { buffer: buf, pos: 0 });
            }
        }
        let layer_names = self.layers.read().expect("layers").names.clone();
        let key_names = self.keys.read().expect("keys").names.clone();
        let mut merger = sort::Merger::new(chunks)?;

        let pool = rayon::ThreadPoolBuilder::new().num_threads(self.config.threads.max(1)).build().map_err(io::Error::other)?;
        let mut writer = pmtiles::PmtilesWriter::create(out)?;
        let mut layer_stats: BTreeMap<String, LayerStats> = BTreeMap::new();
        let mut tiles_written = 0u64;
        let mut encode_secs = 0f64;

        type TileEntries = (u32, Vec<(u64, Vec<u8>)>);
        let (tx, rx) = mpsc::sync_channel::<io::Result<Vec<TileEntries>>>(4);
        std::thread::scope(|scope| -> io::Result<()> {
            scope.spawn(move || {
                let mut batch: Vec<TileEntries> = Vec::new();
                let mut batch_bytes = 0usize;
                let mut current: Option<TileEntries> = None;
                loop {
                    match merger.next() {
                        Ok(Some((key, value))) => {
                            let tile = (key >> 32) as u32;
                            if current.as_ref().is_some_and(|c| c.0 != tile) {
                                batch.push(current.take().expect("current tile"));
                                if batch.len() >= 4096 || batch_bytes >= (32 << 20) {
                                    if tx.send(Ok(std::mem::take(&mut batch))).is_err() {
                                        return;
                                    }
                                    batch_bytes = 0;
                                }
                            }
                            batch_bytes += value.len() + 16;
                            current.get_or_insert_with(|| (tile, Vec::new())).1.push((key, value));
                        }
                        Ok(None) => break,
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            return;
                        }
                    }
                }
                batch.extend(current);
                if !batch.is_empty() {
                    let _ = tx.send(Ok(batch));
                }
            });
            for batch in rx {
                let batch = batch?;
                let t = Instant::now();
                let encoded: Vec<Option<EncodedTile>> = pool.install(|| {
                    use rayon::prelude::*;
                    batch
                        .par_iter()
                        .map(|(tile, entries)| self.encode_tile(*tile, entries, post_process, &layer_names, &key_names))
                        .collect()
                });
                encode_secs += t.elapsed().as_secs_f64();
                for tile in encoded.into_iter().flatten() {
                    writer.write(u64::from(tile.tile_id), &tile.bytes, tile.hash)?;
                    tiles_written += 1;
                    for (name, stats) in tile.layer_stats {
                        layer_stats.entry(name).or_default().merge(stats);
                    }
                }
            }
            Ok(())
        })?;

        let tile_entries = writer.num_entries() as u64;
        let tile_contents = writer.num_contents();
        let metadata = self.metadata_json(&layer_stats);
        let (bounds, center_zoom) = self.header_bounds();
        let info = pmtiles::HeaderInfo {
            min_zoom: self.config.min_zoom,
            max_zoom: self.config.max_zoom,
            bounds,
            center_zoom,
            center: [(bounds[0] + bounds[2]) / 2.0, (bounds[1] + bounds[3]) / 2.0],
        };
        let archive_bytes = writer.finish(&metadata, &info)?;
        Ok(TileStats {
            features_rendered: self.features_rendered.load(Ordering::Relaxed),
            chunks_spilled,
            bytes_spilled: self.bytes_spilled.load(Ordering::Relaxed),
            tiles_written,
            tile_entries,
            tile_contents,
            archive_bytes,
            render_and_sort_wait_secs: started.elapsed().as_secs_f64() - encode_secs,
            encode_secs,
        })
    }

    /// `TileFeatures.getVectorTile` + `TileArchiveWriter.tileEncoderSink` for one tile: post-process each layer,
    /// unscale, encode, gzip; a tile with no layer left is not written.
    fn encode_tile(
        &self,
        tile_id: u32,
        entries: &[(u64, Vec<u8>)],
        post_process: &PostProcess,
        layer_names: &[String],
        key_names: &[String],
    ) -> Option<EncodedTile> {
        let (z, _, _) = hilbert::tile_coord(tile_id);
        let z = z as u8;
        let mut by_layer: BTreeMap<String, Vec<TileFeature>> = BTreeMap::new();
        for (key, value) in entries {
            let f = self.decode(*key, value, layer_names, key_names);
            by_layer.entry(f.layer.clone()).or_default().push(f);
        }
        let mut layers: Vec<(String, mvt::LayerBuilder)> = Vec::new();
        let mut stats: Vec<(String, LayerStats)> = Vec::new();
        for (name, features) in by_layer {
            if features.is_empty() {
                continue;
            }
            let processed = post_process(&name, z, features);
            if processed.is_empty() {
                continue;
            }
            let mut layer = mvt::LayerBuilder::default();
            let mut ls = LayerStats::default();
            for mut f in processed {
                if f.geometry.scale != 0 {
                    f.geometry = f.geometry.unscale();
                }
                if f.geometry.is_empty() {
                    continue;
                }
                ls.add(z, &f.attrs);
                layer.add(f.id, &f.attrs, f.geometry);
            }
            stats.push((name.clone(), ls));
            layers.push((name, layer));
        }
        if layers.is_empty() {
            return None;
        }
        let likely_duplicated = layers.iter().all(|(_, l)| l.num_features() == 0);
        let bytes = pmtiles::gzip(&mvt::encode_tile(&layers));
        let hash = likely_duplicated.then(|| fnv1a64(&bytes));
        Some(EncodedTile { tile_id, bytes, hash, layer_stats: stats })
    }

    fn header_bounds(&self) -> ([f64; 4], u8) {
        let bounds = self.config.bounds.unwrap_or([-180.0, get_world_lat(1.0), 180.0, get_world_lat(0.0)]);
        let world_w = get_world_x(bounds[2]) - get_world_x(bounds[0]);
        let world_h = get_world_y(bounds[1]) - get_world_y(bounds[3]);
        let max_edge = world_w.max(world_h);
        let zoom = (-max_edge.ln() / 2f64.ln()).max(0.0).ceil() as u8;
        (bounds, zoom)
    }

    fn metadata_json(&self, layer_stats: &BTreeMap<String, LayerStats>) -> Vec<u8> {
        let layers: Vec<serde_json::Value> = layer_stats
            .iter()
            .map(|(name, s)| {
                let fields: serde_json::Map<String, serde_json::Value> =
                    s.fields.iter().map(|(k, t)| (k.clone(), serde_json::Value::from(t.name()))).collect();
                serde_json::json!({ "id": name, "fields": fields, "minzoom": s.min_zoom, "maxzoom": s.max_zoom })
            })
            .collect();
        let mut map = serde_json::Map::new();
        map.insert("vector_layers".into(), serde_json::Value::Array(layers));
        map.insert("name".into(), self.config.name.clone().into());
        map.insert("description".into(), self.config.description.clone().into());
        map.insert("attribution".into(), self.config.attribution.clone().into());
        map.insert("type".into(), if self.config.overlay { "overlay" } else { "baselayer" }.into());
        map.insert("format".into(), "pbf".into());
        map.insert("generator".into(), "planet-search-rs tiles".into());
        serde_json::to_vec(&serde_json::Value::Object(map)).expect("json")
    }
}

struct EncodedTile {
    tile_id: u32,
    bytes: Vec<u8>,
    hash: Option<u64>,
    layer_stats: Vec<(String, LayerStats)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldType {
    Number,
    Boolean,
    String,
}

impl FieldType {
    fn name(self) -> &'static str {
        match self {
            FieldType::Number => "Number",
            FieldType::Boolean => "Boolean",
            FieldType::String => "String",
        }
    }
}

/// `LayerAttrStats`: the fields of a layer, with their types, and the zooms it appears at.
struct LayerStats {
    fields: BTreeMap<String, FieldType>,
    min_zoom: u8,
    max_zoom: u8,
}

impl Default for LayerStats {
    fn default() -> Self {
        LayerStats { fields: BTreeMap::new(), min_zoom: u8::MAX, max_zoom: 0 }
    }
}

impl LayerStats {
    fn add(&mut self, z: u8, attrs: &[(String, AttrValue)]) {
        self.min_zoom = self.min_zoom.min(z);
        self.max_zoom = self.max_zoom.max(z);
        for (k, v) in attrs {
            let t = match v {
                AttrValue::Str(_) => FieldType::String,
                AttrValue::Double(_) | AttrValue::Long(_) => FieldType::Number,
                AttrValue::Bool(_) => FieldType::Boolean,
            };
            self.fields.entry(k.clone()).and_modify(|old| if *old != t { *old = FieldType::String }).or_insert(t);
        }
    }

    fn merge(&mut self, other: LayerStats) {
        if other.min_zoom == u8::MAX {
            return;
        }
        self.min_zoom = self.min_zoom.min(other.min_zoom);
        self.max_zoom = self.max_zoom.max(other.max_zoom);
        for (k, t) in other.fields {
            self.fields.entry(k).and_modify(|old| if *old != t { *old = FieldType::String }).or_insert(t);
        }
    }
}

/// `Hashing.fnv1a64`.
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(x: f64, y: f64, name: &str) -> EmittedFeature {
        EmittedFeature {
            layer: "global_points",
            id: 11,
            geometry: WorldGeometry::Point { x, y },
            attrs: vec![("name".into(), AttrValue::Str(name.into())), ("poiLength".into(), AttrValue::Double(0.0))],
            min_zoom: 7,
            max_zoom: 14,
            buffer_pixels: 0.0,
            min_pixel_size: 0.0,
        }
    }

    #[test]
    fn end_to_end_points_and_route_lines() {
        let dir = std::env::temp_dir().join(format!("tiles-e2e-{}", std::process::id()));
        let mut config = TileConfig::new(dir.join("tmp"), 2);
        config.sort_buffer_bytes = 0; // spill on every add, to exercise the merge of chunks
        let w = TileWriter::new(config).unwrap();
        w.add(point(0.5001, 0.5001, "a"));
        w.add(point(0.6, 0.4, "b"));
        for (i, seg) in [vec![(0.50, 0.50), (0.5003, 0.5002)], vec![(0.5003, 0.5002), (0.5006, 0.5001)]].into_iter().enumerate() {
            w.add(EmittedFeature {
                layer: "global_routes",
                id: 100 + i as u64,
                geometry: WorldGeometry::Lines(vec![seg]),
                attrs: vec![("poiId".into(), AttrValue::Str("OSM_relation_1".into()))],
                min_zoom: 7,
                max_zoom: 14,
                buffer_pixels: 4.0,
                min_pixel_size: 0.0,
            });
        }
        let out = dir.join("out.pmtiles");
        let stats = w
            .finish(&out, &|layer, _z, items| {
                if layer == "global_routes" { merge_line_strings(items, 0.0, 0.1, 4.0) } else { items }
            })
            .unwrap();
        // two points on 8 zooms each, and route tiles
        assert!(stats.tiles_written >= 16, "{stats:?}");
        assert!(stats.chunks_spilled > 0);
        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(&bytes[0..7], b"PMTiles");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn route_lines_of_one_relation_merge_into_one_feature() {
        let a = encode_lines_scaled(&[(10.0, 10.0), (20.0, 10.0)]);
        let b = encode_lines_scaled(&[(20.0, 10.0), (30.0, 12.0)]);
        let attrs = vec![("poiId".to_string(), AttrValue::Str("OSM_relation_1".into()))];
        let items = vec![
            TileFeature { layer: "global_routes".into(), id: 1, geometry: a, attrs: attrs.clone() },
            TileFeature { layer: "global_routes".into(), id: 2, geometry: b, attrs },
        ];
        let merged = merge_line_strings(items, 0.0, 0.1, 4.0);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, 1);
        assert_eq!(merged[0].geometry.decode_lines().len(), 1);
    }

    fn encode_lines_scaled(line: &[(f64, f64)]) -> VectorGeometry {
        mvt::encode_lines(&[line.to_vec()], 3)
    }
}
