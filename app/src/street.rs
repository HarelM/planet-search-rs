//! `StreetIndex`: merges the many ways of one named street, scoped to the settlement it is in, into a single
//! document under its smallest way id. Only two numbers per street are held during the input pass; the documents
//! are built afterwards from a second read of the input that decodes only the winning ways.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use dashmap::DashMap;
use osmflow::{PbfReader, Select};

use crate::documents::DocumentFactory;
use crate::es::BulkIndexer;
use crate::tags::{Tags, WithTags};

const STREET_HIGHWAYS: [&str; 15] = [
    "motorway",
    "trunk",
    "primary",
    "secondary",
    "tertiary",
    "unclassified",
    "residential",
    "living_street",
    "pedestrian",
    "road",
    "motorway_link",
    "trunk_link",
    "primary_link",
    "secondary_link",
    "tertiary_link",
];
const STREET_GRID_DEGREES: f64 = 0.05;
const COORDINATE_SCALE: f64 = 1e7;

pub fn is_street_highway(highway: Option<&str>) -> bool {
    highway.is_some_and(|h| STREET_HIGHWAYS.contains(&h))
}

pub fn is_street(f: &dyn WithTags) -> bool {
    is_street_highway(f.tag("highway")) && f.has("name")
}

/// 64-bit FNV-1a over the UTF-16 units of a name, as Java hashes its chars.
fn hash(value: &str) -> i64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for unit in value.encode_utf16() {
        h = (h ^ u64::from(unit)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h as i64
}

fn grid_cell(lng: f64, lat: f64) -> i64 {
    let columns = (360.0 / STREET_GRID_DEGREES).round() as i64 + 1;
    let lat_cell = ((lat + 90.0) / STREET_GRID_DEGREES).floor() as i64;
    let lng_cell = ((lng + 180.0) / STREET_GRID_DEGREES).floor() as i64;
    -(lat_cell * columns + lng_cell) - 1
}

fn pack(lng: f64, lat: f64) -> i64 {
    ((lng * COORDINATE_SCALE).round() as i64) << 32
        | (((lat * COORDINATE_SCALE).round() as i64) & 0xffff_ffff)
}

fn unpack(c: i64) -> (f64, f64) {
    (
        f64::from((c >> 32) as i32) / COORDINATE_SCALE,
        f64::from(c as i32) / COORDINATE_SCALE,
    )
}

pub struct StreetIndex {
    winners: DashMap<(i64, i64), (i64, i64)>,
    segments: AtomicU64,
    osm_path: PathBuf,
}

impl StreetIndex {
    pub fn new(osm_path: PathBuf) -> Self {
        Self {
            winners: DashMap::new(),
            segments: AtomicU64::new(0),
            osm_path,
        }
    }

    /// Records one segment of a street, keeping the one with the smallest way id per name and settlement.
    pub fn add(&self, way_id: i64, name: &str, container: Option<&str>, lng: f64, lat: f64) {
        self.segments.fetch_add(1, Relaxed);
        let key = (
            hash(name),
            container.map_or_else(|| grid_cell(lng, lat), hash),
        );
        let packed = pack(lng, lat);
        self.winners
            .entry(key)
            .and_modify(|w| {
                if way_id < w.0 {
                    *w = (way_id, packed);
                }
            })
            .or_insert((way_id, packed));
    }

    /// Builds and indexes one document per street, reading the input again for the winning ways' tags.
    pub fn flush(
        &self,
        documents: &DocumentFactory,
        bulk: &BulkIndexer,
        index: &Arc<str>,
    ) -> anyhow::Result<()> {
        let held = self.winners.len();
        log::info!(
            "Street index: {} street segments merged into {held} streets",
            self.segments.load(Relaxed)
        );
        if held == 0 {
            return Ok(());
        }
        let by_way: HashMap<i64, i64> = self.winners.iter().map(|e| *e.value()).collect();
        self.winners.clear();
        self.winners.shrink_to_fit();
        let start = Instant::now();
        let emitted = AtomicU64::new(0);
        let file = PbfReader::open(&self.osm_path)?.ways_where(|s| s.has("highway"));
        file.par_unordered(Select::all().without_nodes().without_relations(), |block| {
            for way in block.ways() {
                let Some(&packed) = by_way.get(&way.id()) else {
                    continue;
                };
                let tags = Tags(way.tags().collect::<Vec<_>>());
                let (lng, lat) = unpack(packed);
                let doc = documents.street(&tags, lng, lat);
                bulk.add(index, format!("OSM_way_{}", way.id()), doc.to_json());
                emitted.fetch_add(1, Relaxed);
            }
            Ok(())
        })?;
        log::info!(
            "Street index: built {} street documents in {:?}",
            emitted.load(Relaxed),
            start.elapsed()
        );
        Ok(())
    }
}
