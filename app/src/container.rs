//! `ContainerIndex`: the places that enclose a point, from the previous build's bbox index.
//!
//! JTS answers containment with a prepared geometry, an index over the polygon's edges; this keeps an equivalent:
//! each polygon's edges are bucketed into horizontal bands, so a point is tested against the edges of its band
//! only.

use std::sync::Arc;

use rstar::{AABB, RTree, RTreeObject};
use serde_json::Value;

use crate::documents::PointDocument;
use crate::geom::meters_between;
use crate::place::PlaceRank;

const COUNTRY_ADMIN_LEVEL: i64 = 2;
const NEAR_METERS: f64 = 10_000.0;
const NEAR_ENVELOPE_DEGREES: f64 = NEAR_METERS / 80_000.0;

type Ring = Vec<(f64, f64)>;

/// A polygon with its edges bucketed by latitude band, for containment tests in time proportional to the edges
/// that cross the point's band.
struct PreparedArea {
    min_y: f64,
    band_height: f64,
    /// Edges (x0, y0, x1, y1) of every ring, by the bands they span.
    bands: Vec<Vec<[f64; 4]>>,
}

impl PreparedArea {
    fn new(rings: &[Ring], min_y: f64, max_y: f64) -> Self {
        let edges: Vec<[f64; 4]> = rings
            .iter()
            .flat_map(|r| r.windows(2).map(|w| [w[0].0, w[0].1, w[1].0, w[1].1]))
            .collect();
        let n = (edges.len() / 8).clamp(1, 4096);
        let band_height = ((max_y - min_y) / n as f64).max(f64::MIN_POSITIVE);
        let mut bands = vec![Vec::new(); n];
        for e in edges {
            let (lo, hi) = (e[1].min(e[3]), e[1].max(e[3]));
            let b0 = (((lo - min_y) / band_height) as usize).min(n - 1);
            let b1 = (((hi - min_y) / band_height) as usize).min(n - 1);
            for band in &mut bands[b0..=b1] {
                band.push(e);
            }
        }
        Self {
            min_y,
            band_height,
            bands,
        }
    }

    /// Whether the point is strictly inside, by the even-odd rule over every ring.
    fn contains(&self, x: f64, y: f64) -> bool {
        let b = ((y - self.min_y) / self.band_height) as isize;
        if b < 0 {
            return false;
        }
        let Some(band) = self.bands.get(b as usize).or_else(|| {
            (b as usize == self.bands.len())
                .then(|| self.bands.last())
                .flatten()
        }) else {
            return false;
        };
        let mut inside = false;
        for &[x0, y0, x1, y1] in band {
            if (y0 > y) != (y1 > y) {
                let xi = x0 + (y - y0) * (x1 - x0) / (y1 - y0);
                if xi == x {
                    return false;
                }
                if xi > x {
                    inside = !inside;
                }
            } else if y0 == y && y1 == y && x >= x0.min(x1) && x <= x0.max(x1) {
                return false;
            }
        }
        inside
    }
}

/// A place a point can fall inside.
pub struct ContainerRecord {
    /// In the order the bbox document lists them.
    pub names: Arc<Vec<(String, String)>>,
    pub admin_level: i64,
    pub area: f64,
    pub wikidata: Option<String>,
    pub rank: PlaceRank,
    pub id: i64,
    pub center: (f64, f64),
    area_index: PreparedArea,
    envelope: AABB<[f64; 2]>,
}

impl ContainerRecord {
    fn is_country(&self) -> bool {
        self.admin_level == COUNTRY_ADMIN_LEVEL
    }

    fn name(&self, lang: &str) -> Option<&str> {
        self.names
            .iter()
            .find(|(l, _)| l == lang)
            .map(|(_, n)| n.as_str())
    }

    fn is_same_place_as(&self, names: &[String], wikidata: Option<&str>) -> bool {
        if self.rank == PlaceRank::None {
            return false;
        }
        if wikidata.is_some() && wikidata == self.wikidata.as_deref() {
            return true;
        }
        self.names.iter().any(|(_, n)| names.contains(n))
    }

    fn better_than(&self, rank: PlaceRank, id: i64) -> bool {
        self.rank > rank || (self.rank == rank && self.id < id)
    }
}

struct Entry(ContainerRecord);

impl RTreeObject for Entry {
    type Envelope = AABB<[f64; 2]>;
    fn envelope(&self) -> Self::Envelope {
        self.0.envelope
    }
}

pub struct ContainerIndex {
    tree: RTree<Entry>,
}

impl ContainerIndex {
    pub fn new(records: Vec<ContainerRecord>) -> Self {
        Self {
            tree: RTree::bulk_load(records.into_iter().map(Entry).collect()),
        }
    }

    pub fn len(&self) -> usize {
        self.tree.size()
    }

    fn at(&self, lng: f64, lat: f64) -> impl Iterator<Item = &ContainerRecord> {
        self.tree
            .locate_in_envelope_intersecting(&AABB::from_point([lng, lat]))
            .map(|e| &e.0)
    }

    /// Whether a better-ranked polygon of the same place encloses the point or has its centre within 10 km of it.
    pub fn covered_by_better_place(
        &self,
        lat: f64,
        lng: f64,
        names: &[String],
        wikidata: Option<&str>,
        rank: PlaceRank,
        id: i64,
    ) -> bool {
        if self.tree.size() == 0 {
            return false;
        }
        let d = NEAR_ENVELOPE_DEGREES;
        let bbox = AABB::from_corners([lng - d, lat - d], [lng + d, lat + d]);
        self.tree
            .locate_in_envelope_intersecting(&bbox)
            .map(|e| &e.0)
            .any(|r| {
                r.is_same_place_as(names, wikidata)
                    && r.better_than(rank, id)
                    && (r.area_index.contains(lng, lat)
                        || meters_between(lng, lat, r.center.0, r.center.1) <= NEAR_METERS)
            })
    }

    /// The default name of the tightest enclosing container that is not a country.
    pub fn tightest_container_name(&self, lat: f64, lng: f64) -> Option<String> {
        let mut tightest: Option<&ContainerRecord> = None;
        for r in self.at(lng, lat) {
            if r.is_country() || tightest.is_some_and(|t| r.area >= t.area) {
                continue;
            }
            if r.area_index.contains(lng, lat) {
                tightest = Some(r);
            }
        }
        tightest.and_then(|t| t.name("default").map(str::to_owned))
    }

    /// Tags the point with the places it falls inside: all their names, the tightest place and the country.
    pub fn enrich(&self, doc: &mut PointDocument, is_place: bool) {
        let Some([lng, lat]) = doc.location else {
            return;
        };
        let matches: Vec<&ContainerRecord> = self
            .at(lng, lat)
            .filter(|r| r.area_index.contains(lng, lat))
            .collect();
        if matches.is_empty() {
            return;
        }
        let mut country: Option<&ContainerRecord> = None;
        let mut container: Option<&ContainerRecord> = None;
        let mut names: Vec<(String, Vec<String>)> = Vec::new();
        for m in &matches {
            for (lang, name) in m.names.iter() {
                let entry = match names.iter_mut().find(|(l, _)| l == lang) {
                    Some(e) => e,
                    None => {
                        names.push((lang.clone(), Vec::new()));
                        names.last_mut().unwrap()
                    }
                };
                if !entry.1.contains(name) {
                    entry.1.push(name.clone());
                }
            }
            if m.is_country() {
                if country.is_none_or(|c| m.area < c.area) {
                    country = Some(m);
                }
            } else if !shares_name(doc, m, is_place) && container.is_none_or(|c| m.area < c.area) {
                container = Some(m);
            }
        }
        doc.poi_parent_names = Some(names);
        doc.poi_country = country.map(|c| c.names.clone());
        doc.poi_container = container.map(|c| c.names.clone());
    }

    /// Reads a bbox document as it was indexed.
    pub fn record_from_source(source: &Value) -> Option<ContainerRecord> {
        let bbox = source.get("bbox")?;
        let names_obj = source.get("name")?.as_object().filter(|o| !o.is_empty())?;
        let names: Vec<(String, String)> = names_obj
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    v.as_str().map_or_else(|| v.to_string(), str::to_owned),
                )
            })
            .collect();
        let coords = bbox.get("coordinates")?.as_array()?;
        let polys: Vec<Vec<Ring>> = match bbox.get("type")?.as_str()? {
            "polygon" => vec![polygon(coords)?],
            "multipolygon" => coords
                .iter()
                .map(|p| p.as_array().and_then(|p| polygon(p)))
                .collect::<Option<_>>()?,
            _ => return None,
        };
        let rings: Vec<Ring> = polys.into_iter().flatten().collect();
        let (mut min, mut max) = ([f64::MAX; 2], [f64::MIN; 2]);
        for &(x, y) in rings.iter().flatten() {
            min = [min[0].min(x), min[1].min(y)];
            max = [max[0].max(x), max[1].max(y)];
        }
        if min[0] > max[0] {
            return None;
        }
        let center = source.get("center").and_then(Value::as_array);
        let num = |v: Option<&Value>| v.and_then(Value::as_f64).unwrap_or(0.0);
        Some(ContainerRecord {
            names: Arc::new(names),
            admin_level: source
                .get("adminLevel")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            area: num(source.get("area")),
            wikidata: source
                .get("wikidata")
                .and_then(Value::as_str)
                .map(str::to_owned),
            rank: PlaceRank::from_ordinal(
                source.get("placeRank").and_then(Value::as_i64).unwrap_or(0),
            ),
            id: source.get("id").and_then(Value::as_i64).unwrap_or(0),
            center: (
                num(center.and_then(|c| c.first())),
                num(center.and_then(|c| c.get(1))),
            ),
            area_index: PreparedArea::new(&rings, min[1], max[1]),
            envelope: AABB::from_corners(min, max),
        })
    }
}

fn polygon(rings: &[Value]) -> Option<Vec<Ring>> {
    rings
        .iter()
        .map(|r| {
            r.as_array()?
                .iter()
                .map(|p| Some((p.get(0)?.as_f64()?, p.get(1)?.as_f64()?)))
                .collect()
        })
        .collect()
}

/// Whether a place shares a name with a container in any language, which would display "X, X".
fn shares_name(doc: &PointDocument, c: &ContainerRecord, is_place: bool) -> bool {
    is_place
        && doc
            .name
            .iter()
            .any(|(lang, name)| c.name(lang) == Some(name.as_str()))
}
