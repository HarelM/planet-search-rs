//! `PlanetSearchProfile`: what each OSM element becomes in the search index and on the map.
//!
//! The processing happens in two passes, as in Planetiler. The first records the route relations worth keeping
//! and groups the ways that are merged by name (single tracks, rivers, named trails). The second sees every
//! feature with its geometry: it emits a route's trail head once the last of its member ways has come past, a
//! merged trail once the last way of its name has, and every other searchable feature as it comes.

use std::collections::HashMap;
use std::sync::Arc;

use dashmap::{DashMap, DashSet};
use geo::Simplify;
use parking_lot::Mutex;
use serde_json::json;
use tiles::{AttrValue, EmittedFeature, WorldGeometry};

use crate::classifier;
use crate::container::ContainerIndex;
use crate::documents::{self, BBoxDocument, DocumentFactory, PointDocument};
use crate::es::BulkIndexer;
use crate::feature::{FResult, Feature, FeatureError, Kind};
use crate::geom::{self, C, Geom, Poly};
use crate::names::has_searchable_name;
use crate::place::{self, Member, PlaceHelper};
use crate::street::{self, StreetIndex};
use crate::tags::{BorrowedTags, Tags, WithTags};

pub const POINTS_LAYER: &str = "global_points";
pub const ROUTES_LAYER: &str = "global_routes";
pub const EXTERNAL_LAYER: &str = "external";
pub const RELATION_DOC_ID_PREFIX: &str = "OSM_relation_";
const CONTAINER_SIMPLIFY_DEGREES: f64 = 0.0005;
const CONTAINER_SIMPLIFY_RELATIVE: f64 = 0.01;
const NON_CONTAINER_PLACES: [&str; 11] = [
    "suburb",
    "neighbourhood",
    "quarter",
    "city_block",
    "borough",
    "square",
    "locality",
    "islet",
    "farm",
    "isolated_dwelling",
    "plot",
];

/// What every part of a run shares.
pub struct Context {
    pub languages: Vec<String>,
    pub documents: DocumentFactory,
    pub bulk: BulkIndexer,
    pub points_index: Arc<str>,
    pub bbox_index: Arc<str>,
    pub streets: StreetIndex,
    pub containers: Arc<ContainerIndex>,
}

/// What a member way was when it came past, kept for when the relation it starts completes: its first coordinate,
/// and its line's ends, or that it has no single line.
#[derive(Clone)]
struct MemberSnapshot {
    first_coord: FResult<C>,
    line_ends: FResult<Option<(C, C)>>,
}

impl MemberSnapshot {
    fn of(f: &Feature) -> Arc<Self> {
        let first_coord = f
            .world_geometry()
            .and_then(|g| g.first_coordinate().ok_or(FeatureError::Geometry("empty")));
        let line_ends = f.line().map(|g| match g {
            Geom::Line(l) if !l.is_empty() => Some((l[0], l[l.len() - 1])),
            _ => None,
        });
        Arc::new(Self {
            first_coord,
            line_ends,
        })
    }
}

struct RelState {
    doc: PointDocument,
    first_member_id: i64,
    second_member_id: i64,
    ways: Vec<i64>,
    relations: Vec<i64>,
    first: Option<Arc<MemberSnapshot>>,
    second: Option<Arc<MemberSnapshot>>,
    length: f64,
    untracked_dropped: bool,
}

/// A route relation kept from the first pass, and how far the second pass has got through its members.
pub struct RelationInfo {
    pub id: i64,
    is_super_relation: bool,
    state: Mutex<RelState>,
}

/// A feature in a group merged by name, as it was when it came past.
struct GroupedFeature {
    id: i64,
    vector_tile_id: u64,
    tags: Tags,
    world: FResult<Geom>,
    length: FResult<f64>,
}

/// `MinWayIdFinder`: the ways of one name still to come, and those that came.
#[derive(Default)]
struct Finder {
    ids: Vec<i64>,
    features: Vec<GroupedFeature>,
}

struct MergedFeature {
    min_id: i64,
    representing: usize,
    geometry: Vec<C>,
    length: f64,
}

impl Finder {
    fn remove_id(&mut self, id: i64) {
        if let Some(i) = self.ids.iter().position(|&x| x == id) {
            self.ids.remove(i);
        }
    }

    /// Merges the lines of the group into connected stretches, and gives each the smallest id among the ways in it,
    /// the way of that id, and their total length.
    fn merged(&mut self) -> FResult<(Vec<GroupedFeature>, Vec<MergedFeature>)> {
        if self.features.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let mut lines = Vec::new();
        for f in &self.features {
            let world = f.world.as_ref().map_err(Clone::clone)?;
            lines.extend(world.linear_components().into_iter().map(<[C]>::to_vec));
        }
        let merged = tiles::line_merger::merge(&lines);
        let key = |c: C| ((c.0 * 1e8).round() as i64, (c.1 * 1e8).round() as i64);
        let mut by_coord: HashMap<(i64, i64), usize> = HashMap::new();
        for (i, g) in merged.iter().enumerate() {
            for &c in g {
                by_coord.insert(key(c), i);
            }
        }
        let mut out: HashMap<usize, MergedFeature> = HashMap::new();
        for (fi, f) in self.features.iter().enumerate() {
            let Some((first, last)) = f.world.as_ref().ok().and_then(Geom::first_and_last) else {
                continue;
            };
            let Some(&gi) = by_coord
                .get(&key(first))
                .or_else(|| by_coord.get(&key(last)))
            else {
                continue;
            };
            let length = f.length.clone()?;
            let m = out.entry(gi).or_insert_with(|| MergedFeature {
                min_id: i64::MAX,
                representing: fi,
                geometry: merged[gi].clone(),
                length: 0.0,
            });
            m.length += length;
            if f.id < m.min_id {
                m.min_id = f.id;
                m.representing = fi;
            }
        }
        Ok((
            std::mem::take(&mut self.features),
            out.into_values().collect(),
        ))
    }
}

type Groups = DashMap<String, Arc<Mutex<Finder>>>;

pub struct Profile {
    pub ctx: Arc<Context>,
    pub place: PlaceHelper,
    singles: Groups,
    named_highways: Groups,
    waterways: Groups,
    tracked_relation_ids: DashSet<i64>,
    pub route_relation_lengths: Arc<DashMap<i64, f64>>,
}

/// The tile features one source feature adds.
pub type Collector = Vec<EmittedFeature>;

fn is_named_trail(f: &dyn WithTags) -> bool {
    f.has_any("highway", &["track", "path", "footway", "cycleway"])
        && f.has("name")
        && !f.has("construction")
}

fn is_interesting(doc: &PointDocument) -> bool {
    !doc.description.is_empty() || doc.image.is_some() || doc.panoramax.is_some()
}

fn to_lng_lat(c: C) -> (f64, f64) {
    (geom::world_lon(c.0), geom::world_lat(c.1))
}

impl Profile {
    pub fn new(ctx: Arc<Context>) -> Self {
        Self {
            ctx,
            place: PlaceHelper::default(),
            singles: DashMap::new(),
            named_highways: DashMap::new(),
            waterways: DashMap::new(),
            tracked_relation_ids: DashSet::new(),
            route_relation_lengths: Arc::new(DashMap::new()),
        }
    }

    /// Keeps a hiking, cycling, 4x4 or river route relation that has members, with its document.
    pub fn preprocess_relation(
        &self,
        id: i64,
        tags: &BorrowedTags,
        members: &[Member],
    ) -> Option<Arc<RelationInfo>> {
        self.place.record_relation_if_needed(tags, members);
        if tags.has_value("state", "proposed") {
            return None;
        }
        let category = classifier::classify(tags);
        if category.icon() != "icon-river"
            && !matches!(category.poi_category(), "Bicycle" | "Hiking" | "4x4")
        {
            return None;
        }
        let ways: Vec<i64> = members
            .iter()
            .filter(|m| m.kind == Kind::Way)
            .map(|m| m.id)
            .collect();
        let relations: Vec<i64> = members
            .iter()
            .filter(|m| m.kind == Kind::Relation)
            .map(|m| m.id)
            .collect();
        if ways.is_empty() && relations.is_empty() {
            return None;
        }
        let starts = if ways.is_empty() { &relations } else { &ways };
        let info = RelationInfo {
            id,
            is_super_relation: !relations.is_empty(),
            state: Mutex::new(RelState {
                doc: self.ctx.documents.route_relation(tags, category),
                first_member_id: starts[0],
                second_member_id: starts.get(1).copied().unwrap_or(-1),
                ways,
                relations,
                first: None,
                second: None,
                length: 0.0,
                untracked_dropped: false,
            }),
        };
        self.tracked_relation_ids.insert(id);
        Some(Arc::new(info))
    }

    /// Groups the ways merged by name: single tracks by `mtb:name`, rivers and named trails by `name`.
    pub fn preprocess_way(&self, id: i64, tags: &BorrowedTags) {
        let add = |groups: &Groups, name: &str| {
            groups
                .entry(name.to_owned())
                .or_default()
                .lock()
                .ids
                .push(id)
        };
        if let Some(mtb) = tags.tag("mtb:name") {
            add(&self.singles, mtb);
            return;
        }
        if tags.has("waterway")
            && let Some(name) = tags.tag("name")
        {
            add(&self.waterways, name);
            return;
        }
        if is_named_trail(tags) {
            add(&self.named_highways, tags.tag("name").unwrap_or_default());
        }
    }

    /// Runs the profile on one feature. A geometry error ends it quietly with the tile features collected so far;
    /// any other error drops them, as Planetiler drops a feature whose processing threw.
    pub fn process_feature(&self, f: &Feature, out: &mut Collector) -> Result<(), String> {
        match self.process(f, out) {
            Ok(()) | Err(FeatureError::Geometry(_)) => Ok(()),
            Err(FeatureError::Other(e)) => {
                out.clear();
                Err(e)
            }
        }
    }

    fn process(&self, f: &Feature, out: &mut Collector) -> FResult<()> {
        if f.kind == Kind::External {
            return self.process_external(f, out);
        }
        if self.is_bbox_feature(f) {
            self.insert_bbox(f);
        }
        self.process_relation_membership(f, out)?;
        if self.process_mtb_name(f, out)?
            || self.process_waterway(f, out)?
            || self.process_street(f)?
            || self.process_highway(f, out)?
            || self.process_place(f, out)?
            || self.process_other(f, out)?
        {
            return Ok(());
        }
        self.add_non_icon(f)
    }

    fn process_external(&self, f: &Feature, out: &mut Collector) -> FResult<()> {
        let point = f.representative_point()?;
        let (lng, lat) = to_lng_lat(point);
        let doc = self.ctx.documents.external(f, lng, lat);
        let doc_id = format!(
            "{}_{}",
            doc.poi_source.as_deref().unwrap_or("null"),
            f.tag("identifier").unwrap_or("null")
        );
        self.insert_point(&doc, &doc_id);
        let mut tile = point_feature(EXTERNAL_LAYER, point, f.id as u64);
        set_attr(&mut tile, "poiId", Some(&doc_id));
        set_attr(&mut tile, "identifier", f.tag("identifier"));
        set_attr(&mut tile, "poiUserId", f.tag("poiUserId"));
        self.set_doc_props(&mut tile, &doc);
        out.push(tile);
        if f.can_be_line() && !f.can_be_polygon() {
            if let Ok(line) = f.line() {
                let mut route = line_feature(ROUTES_LAYER, line, f.id as u64);
                set_attr(&mut route, "identifier", f.tag("identifier"));
                set_attr(&mut route, "poiUserId", f.tag("poiUserId"));
                self.set_route_props(&mut route, &doc, &doc_id);
                out.push(route);
            }
        }
        Ok(())
    }

    /// Counts a way towards the route relations it is a member of, super relations included, and emits a
    /// relation's trail head once its last member came past. The way is also drawn on the routes layer once per
    /// named relation that is not a river.
    fn process_relation_membership(&self, f: &Feature, out: &mut Collector) -> FResult<()> {
        if f.relations.is_empty() {
            return Ok(());
        }
        for rm in f.relation_infos(true) {
            let rel = &rm.info;
            if f.can_be_line() {
                let doc = rel.state.lock().doc.clone();
                if doc.poi_icon.as_deref() != Some("icon-river") && !doc.name.is_empty() {
                    if let Ok(line) = f.line() {
                        let mut route = line_feature(ROUTES_LAYER, line, rel.id as u64 * 10 + 3);
                        self.set_route_props(
                            &mut route,
                            &doc,
                            &format!("{RELATION_DOC_ID_PREFIX}{}", rel.id),
                        );
                        out.push(route);
                    }
                }
            }
            let mut s = rel.state.lock();
            self.drop_untracked_members(&mut s);
            if s.first_member_id == f.id {
                s.first = Some(MemberSnapshot::of(f));
            }
            if s.second_member_id == f.id {
                s.second = Some(MemberSnapshot::of(f));
            }
            if let Some(i) = s.ways.iter().position(|&w| w == f.id) {
                s.ways.remove(i);
                s.length += f.length_meters()?;
            }
        }
        self.update_super_relations(f);
        for rm in f.relation_infos(true) {
            let rel = &rm.info;
            let (first, second) = {
                let s = rel.state.lock();
                if !s.ways.is_empty() || !s.relations.is_empty() || s.doc.name.is_empty() {
                    continue;
                }
                (s.first.clone(), s.second.clone())
            };
            let point = first_point_of_line_relation(first.as_deref(), second.as_deref())?;
            let (lng, lat) = to_lng_lat(point);
            let doc = {
                let mut s = rel.state.lock();
                s.doc.location = Some([lng, lat]);
                s.doc.poi_length = s.length;
                self.ctx.containers.enrich(&mut s.doc, false);
                self.route_relation_lengths.insert(rel.id, s.length);
                s.doc.clone()
            };
            self.insert_point(&doc, &format!("{RELATION_DOC_ID_PREFIX}{}", rel.id));
            let mut tile = point_feature(POINTS_LAYER, point, rel.id as u64 * 10 + 3);
            self.set_doc_props(&mut tile, &doc);
            out.push(tile);
        }
        Ok(())
    }

    /// Drops the member relations the first pass did not keep, which no way will ever complete, once per relation.
    fn drop_untracked_members(&self, s: &mut RelState) {
        if s.untracked_dropped {
            return;
        }
        s.untracked_dropped = true;
        let dropped: Vec<i64> = s
            .relations
            .iter()
            .copied()
            .filter(|id| !self.tracked_relation_ids.contains(id))
            .collect();
        s.relations.retain(|id| !dropped.contains(id));
        let starts_at_member_relation = s.ways.is_empty();
        let start_dropped =
            dropped.contains(&s.first_member_id) || dropped.contains(&s.second_member_id);
        if starts_at_member_relation && start_dropped && !s.relations.is_empty() {
            s.first_member_id = s.relations[0];
            s.second_member_id = s.relations.get(1).copied().unwrap_or(-1);
        }
    }

    /// Removes completed relations from the super relations that list them, until none changes.
    fn update_super_relations(&self, f: &Feature) {
        loop {
            let mut removed = false;
            for rm in f.relation_infos(true) {
                let (length, first, second) = {
                    let s = rm.info.state.lock();
                    if !s.ways.is_empty() || !s.relations.is_empty() {
                        continue;
                    }
                    (s.length, s.first.clone(), s.second.clone())
                };
                for sm in f.relation_infos(true) {
                    if !sm.info.is_super_relation {
                        continue;
                    }
                    let mut sup = sm.info.state.lock();
                    if let Some(i) = sup.relations.iter().position(|&r| r == rm.info.id) {
                        sup.relations.remove(i);
                        sup.length += length;
                        removed = true;
                        if sup.first_member_id == rm.info.id {
                            sup.first = first.clone();
                            sup.second = second.clone();
                        }
                    }
                }
            }
            if !removed {
                break;
            }
        }
    }

    fn take_group(
        &self,
        groups: &Groups,
        name: &str,
        f: &Feature,
    ) -> FResult<Option<(Vec<GroupedFeature>, Vec<MergedFeature>)>> {
        let Some(group) = groups.get(name).map(|g| g.clone()) else {
            return Ok(None);
        };
        let mut g = group.lock();
        g.remove_id(f.id);
        if f.can_be_line() {
            g.features.push(GroupedFeature {
                id: f.id,
                vector_tile_id: f.vector_tile_id(),
                tags: f.tags.to_owned_tags(),
                world: f.world_geometry().cloned(),
                length: f.length_meters(),
            });
        }
        if !g.ids.is_empty() {
            return Ok(Some((Vec::new(), Vec::new())));
        }
        g.merged().map(Some)
    }

    fn process_mtb_name(&self, f: &Feature, out: &mut Collector) -> FResult<bool> {
        let Some(name) = f.tag("mtb:name") else {
            return Ok(false);
        };
        let Some((features, merged)) = self.take_group(&self.singles, name, f)? else {
            return Ok(false);
        };
        for m in merged {
            let rep = &features[m.representing];
            let point = m.geometry[0];
            let (lng, lat) = to_lng_lat(point);
            let doc = self.ctx.documents.mtb(&rep.tags, lng, lat, m.length);
            let doc_id = format!("OSM_way_{}", m.min_id);
            self.insert_point(&doc, &doc_id);
            let mut tile = point_feature(POINTS_LAYER, point, rep.vector_tile_id);
            self.set_doc_props(&mut tile, &doc);
            out.push(tile);
            let mut route = line_feature(ROUTES_LAYER, &Geom::Line(m.geometry), rep.vector_tile_id);
            self.set_route_props(&mut route, &doc, &doc_id);
            out.push(route);
        }
        Ok(true)
    }

    /// Merges named waterway ways into one point per connected stretch, once every way of that name came past.
    /// Points are left alone: a waterfall node sharing a river's name is not one of its ways.
    fn process_waterway(&self, f: &Feature, out: &mut Collector) -> FResult<bool> {
        if !f.has("waterway") || f.is_point() {
            return Ok(false);
        }
        let Some(name) = f.tag("name") else {
            return Ok(false);
        };
        if !self.waterways.contains_key(name) {
            return Ok(false);
        }
        if f.relation_infos(false)
            .any(|r| r.info.state.lock().doc.poi_icon.as_deref() == Some("icon-river"))
        {
            return Ok(true);
        }
        let Some((features, merged)) = self.take_group(&self.waterways, name, f)? else {
            return Ok(false);
        };
        for m in merged {
            let rep = &features[m.representing];
            let point = m.geometry[0];
            let (lng, lat) = to_lng_lat(point);
            let doc = self.ctx.documents.waterway(&rep.tags, lng, lat, m.length);
            self.insert_point(&doc, &format!("OSM_way_{}", m.min_id));
            if !is_interesting(&doc) {
                continue;
            }
            let mut tile = point_feature(POINTS_LAYER, point, rep.vector_tile_id);
            self.set_doc_props(&mut tile, &doc);
            out.push(tile);
        }
        Ok(true)
    }

    fn process_highway(&self, f: &Feature, out: &mut Collector) -> FResult<bool> {
        if !f.has("highway") {
            return Ok(false);
        }
        if !f.has("name") {
            return Ok(true);
        }
        if f.is_point() {
            return Ok(false);
        }
        if !is_named_trail(f) {
            return Ok(true);
        }
        let name = f.tag("name").unwrap_or_default();
        let Some((features, merged)) = self.take_group(&self.named_highways, name, f)? else {
            return Ok(true);
        };
        for m in merged {
            let rep = &features[m.representing];
            let point = m.geometry[0];
            let (lng, lat) = to_lng_lat(point);
            let doc = self
                .ctx
                .documents
                .named_highway(&rep.tags, lng, lat, m.length);
            self.insert_point(&doc, &format!("OSM_way_{}", m.min_id));
            if matches!(
                doc.poi_icon.as_deref(),
                Some("icon-hike" | "icon-bike" | "icon-four-by-four")
            ) {
                continue;
            }
            let mut tile = point_feature(POINTS_LAYER, point, rep.vector_tile_id);
            self.set_doc_props(&mut tile, &doc);
            out.push(tile);
        }
        Ok(true)
    }

    /// Records a named street segment for the merge that runs after the input pass.
    fn process_street(&self, f: &Feature) -> FResult<bool> {
        if !street::is_street(f) || !f.can_be_line() {
            return Ok(false);
        }
        let start = f
            .line()?
            .first_coordinate()
            .ok_or(FeatureError::Geometry("empty"))?;
        let (lng, lat) = to_lng_lat(start);
        let container = self.ctx.containers.tightest_container_name(lat, lng);
        self.ctx.streets.add(
            f.id,
            f.tag("name").unwrap_or_default(),
            container.as_deref(),
            lng,
            lat,
        );
        Ok(true)
    }

    /// Places: searchable by name once, as their best representation, which may be a boundary anchored by its
    /// label node.
    fn process_place(&self, f: &Feature, out: &mut Collector) -> FResult<bool> {
        if f.is_point() {
            let c = f
                .world_geometry()?
                .first_coordinate()
                .ok_or(FeatureError::Geometry("empty"))?;
            self.place.capture_member_node(f.id, c, f.tag("place"));
        }
        let Some(kind) = self.place.place_kind(f).filter(|k| !k.trim().is_empty()) else {
            return Ok(false);
        };
        if !has_searchable_name(f, &self.ctx.languages) {
            return Ok(false);
        }
        let point = match self.place.label_node_world_location(f) {
            Some(anchor) => anchor,
            None => f.representative_point()?,
        };
        let (lng, lat) = to_lng_lat(point);
        let names = place::place_names(f, &self.ctx.languages);
        if self.ctx.containers.covered_by_better_place(
            lat,
            lng,
            &names,
            f.tag("wikidata"),
            self.place.place_rank(f),
            f.id,
        ) {
            return Ok(true);
        }
        let area = if f.can_be_polygon() {
            Some(f.area_meters()?)
        } else {
            None
        };
        let doc = self.ctx.documents.place(f, &kind, lng, lat, area);
        self.insert_point(&doc, &document_id(f));
        let mut tile = point_feature(POINTS_LAYER, point, f.vector_tile_id());
        self.set_doc_props(&mut tile, &doc);
        out.push(tile);
        Ok(true)
    }

    fn process_other(&self, f: &Feature, out: &mut Collector) -> FResult<bool> {
        if !has_searchable_name(f, &self.ctx.languages)
            && !f.has("wikidata")
            && documents::image_url(f).is_none()
            && !f.has("panoramax")
            && !f.has("description")
            && !f.has("ref:IL:inature")
        {
            return Ok(false);
        }
        let point = f.representative_point()?;
        let category = classifier::classify(f);
        if category.icon() == "icon-search" {
            return Ok(false);
        }
        if f.has("place") && !f.is_point() {
            return Ok(true);
        }
        let (lng, lat) = to_lng_lat(point);
        let area = if f.can_be_polygon() {
            Some(f.area_meters()?)
        } else {
            None
        };
        let doc = self
            .ctx
            .documents
            .point_of_interest(f, lng, lat, category, area);
        self.insert_point(&doc, &document_id(f));
        if matches!(doc.poi_icon.as_deref(), Some("icon-peak" | "icon-river"))
            && !is_interesting(&doc)
        {
            return Ok(true);
        }
        let mut tile = point_feature(POINTS_LAYER, point, f.vector_tile_id());
        self.set_doc_props(&mut tile, &doc);
        out.push(tile);
        Ok(true)
    }

    fn add_non_icon(&self, f: &Feature) -> FResult<()> {
        if !has_searchable_name(f, &self.ctx.languages) {
            return Ok(());
        }
        let Some(category) = classifier::classify_non_icon(f) else {
            return Ok(());
        };
        let point = f.representative_point()?;
        let (lng, lat) = to_lng_lat(point);
        let doc = self.ctx.documents.non_icon(f, lng, lat, category);
        self.insert_point(&doc, &document_id(f));
        Ok(())
    }

    fn insert_point(&self, doc: &PointDocument, id: &str) {
        self.ctx
            .bulk
            .add(&self.ctx.points_index, id.to_owned(), doc.to_json());
    }

    fn is_bbox_feature(&self, f: &Feature) -> bool {
        if !f.can_be_polygon() || !has_searchable_name(f, &self.ctx.languages) {
            return false;
        }
        if f.has_value("boundary", "administrative") && f.has("admin_level") {
            let l = f.long("admin_level");
            if l > 0 && l <= 8 {
                return true;
            }
        }
        if let Some(p) = f.tag("place")
            && !NON_CONTAINER_PLACES.contains(&p)
        {
            return true;
        }
        f.has_value("landuse", "forest")
            || f.has_value("leisure", "nature_reserve")
            || f.has_value("boundary", "national_park")
            || f.has_value("boundary", "protected_area")
    }

    /// Indexes a container polygon, repaired if invalid and simplified in proportion to its size.
    fn insert_bbox(&self, f: &Feature) {
        let Ok(world) = f.polygon() else { return };
        let Some(polygon) = repair_polygon(to_geo(&world.to_lat_lon())) else {
            return;
        };
        let simplified = simplify_container(&polygon);
        let doc_id = document_id(f);
        let result = (|| -> FResult<String> {
            let mut name = HashMap::new();
            for lang in &self.ctx.languages {
                documents::coalesce_into(&mut name, lang, f.tag(&format!("name:{lang}")));
            }
            if f.has("name") {
                documents::coalesce_into(&mut name, "default", f.tag("name"));
            }
            let (lng, lat) = to_lng_lat(f.centroid()?);
            let doc = BBoxDocument {
                name,
                bbox: geo_shape(&simplified),
                area: f.area_meters()?,
                center: [lng, lat],
                admin_level: if f.has("admin_level") {
                    f.long("admin_level") as i32
                } else {
                    0
                },
                wikidata: f.string("wikidata"),
                place_rank: self.place.place_rank(f) as u8,
                id: f.id,
            };
            Ok(serde_json::to_string(&doc).expect("a bbox serializes"))
        })();
        match result {
            Ok(json) => self.ctx.bulk.add(&self.ctx.bbox_index, doc_id, json),
            Err(e) => {
                self.ctx.bulk.record_failure(&self.ctx.bbox_index);
                log::warn!("Failed to index the bounding box of {doc_id}: {e:?}");
            }
        }
    }

    fn set_doc_props(&self, t: &mut EmittedFeature, d: &PointDocument) {
        set_attr(t, "wikidata", d.wikidata.as_deref());
        set_attr(t, "wikimedia_commons", d.wikimedia_commons.as_deref());
        set_attr(t, "image", d.image.as_deref());
        set_attr(t, "panoramax", d.panoramax.as_deref());
        set_attr(t, "website", d.website.as_deref());
        set_attr(t, "poiIcon", d.poi_icon.as_deref());
        set_attr(t, "poiIconColor", d.poi_icon_color.as_deref());
        set_attr(t, "poiCategory", d.poi_category.as_deref());
        set_attr(t, "poiSource", d.poi_source.as_deref());
        put_attr(t, "poiLength", AttrValue::Double(d.poi_length));
        set_attr(t, "poiDifficulty", d.poi_difficulty.as_deref());
        t.min_zoom = 7;
        t.max_zoom = 14;
        t.buffer_pixels = 0.0;
        for lang in &self.ctx.languages {
            set_attr(
                t,
                &format!("name:{lang}"),
                d.name.get(lang).map(String::as_str),
            );
            set_attr(
                t,
                &format!("description:{lang}"),
                d.description.get(lang).map(String::as_str),
            );
        }
        set_attr(t, "name", d.name.get("default").map(String::as_str));
        set_attr(
            t,
            "description",
            d.description.get("default").map(String::as_str),
        );
    }

    /// A route line has its trail head's attributes and its search document's id, and is kept however short.
    fn set_route_props(&self, t: &mut EmittedFeature, d: &PointDocument, poi_id: &str) {
        self.set_doc_props(t, d);
        set_attr(t, "poiId", Some(poi_id));
        t.min_pixel_size = 0.0;
        t.buffer_pixels = 4.0;
    }
}

/// `getFirstPointOfLineRelation`: the end of the first member that does not touch the second.
fn first_point_of_line_relation(
    first: Option<&MemberSnapshot>,
    second: Option<&MemberSnapshot>,
) -> FResult<C> {
    let first = first
        .ok_or_else(|| FeatureError::Other("the relation's first member never came past".into()))?;
    let Some(second) = second else {
        return first.first_coord.clone();
    };
    let not_single = || FeatureError::Other("a member is not a single line".into());
    let (fs, fe) = first.line_ends.clone()?.ok_or_else(not_single)?;
    let (ss, se) = second.line_ends.clone()?.ok_or_else(not_single)?;
    if fs == ss || fs == se {
        return Ok(fe);
    }
    Ok(fs)
}

fn document_id(f: &Feature) -> String {
    let kind = match f.vector_tile_id() % 10 {
        1 => "node_",
        2 => "way_",
        _ => "relation_",
    };
    format!("OSM_{kind}{}", f.id)
}

fn set_attr(t: &mut EmittedFeature, key: &str, value: Option<&str>) {
    t.attrs.retain(|(k, _)| k != key);
    if let Some(v) = value {
        t.attrs.push((key.to_owned(), AttrValue::Str(v.to_owned())));
    }
}

fn put_attr(t: &mut EmittedFeature, key: &str, value: AttrValue) {
    t.attrs.retain(|(k, _)| k != key);
    t.attrs.push((key.to_owned(), value));
}

fn point_feature(layer: &'static str, c: C, id: u64) -> EmittedFeature {
    EmittedFeature {
        layer,
        id,
        geometry: WorldGeometry::Point { x: c.0, y: c.1 },
        attrs: Vec::new(),
        min_zoom: 0,
        max_zoom: 14,
        buffer_pixels: 4.0,
        min_pixel_size: 1.0,
    }
}

fn line_feature(layer: &'static str, g: &Geom, id: u64) -> EmittedFeature {
    let lines = g
        .linear_components()
        .into_iter()
        .map(<[C]>::to_vec)
        .collect();
    EmittedFeature {
        geometry: WorldGeometry::Lines(lines),
        ..point_feature(layer, (0.0, 0.0), id)
    }
}

fn to_geo(g: &Geom) -> geo::MultiPolygon<f64> {
    let ring = |r: &Vec<C>| geo::LineString::from(r.clone());
    let poly = |p: &Poly| geo::Polygon::new(ring(&p.exterior), p.holes.iter().map(ring).collect());
    match g {
        Geom::Polygon(p) => geo::MultiPolygon(vec![poly(p)]),
        Geom::MultiPolygon(ps) => geo::MultiPolygon(ps.iter().map(poly).collect()),
        _ => geo::MultiPolygon(vec![]),
    }
}

/// The polygon made valid, by a union of its own rings: Java checks validity first and repairs only what is
/// invalid, but a union is cheaper than that check and gives back a valid polygon either way. None when nothing
/// of it is left.
fn repair_polygon(p: geo::MultiPolygon<f64>) -> Option<geo::MultiPolygon<f64>> {
    let fixed = split_pinched_rings(geo::unary_union(p.0.iter()));
    (!fixed.0.is_empty()).then_some(fixed)
}

/// Simplifies a container by a tolerance that scales with its extent, capped at about 50 m, then makes it valid
/// again, as the topology preserving simplifier Java uses never makes it invalid. A ring too small to simplify is
/// kept as it is.
fn simplify_container(p: &geo::MultiPolygon<f64>) -> geo::MultiPolygon<f64> {
    use geo::BoundingRect;
    let Some(rect) = p.bounding_rect() else {
        return p.clone();
    };
    let extent = (rect.width() * rect.height()).sqrt();
    let tolerance = CONTAINER_SIMPLIFY_DEGREES.min(extent * CONTAINER_SIMPLIFY_RELATIVE);
    let keep_ring = |orig: &geo::LineString<f64>| {
        let s = orig.simplify(tolerance);
        if s.0.len() >= 4 { s } else { orig.clone() }
    };
    let simplified: Vec<geo::Polygon<f64>> = p
        .0
        .iter()
        .map(|poly| geo::Polygon::new(keep_ring(poly.exterior()), poly.interiors().iter().map(keep_ring).collect()))
        .collect();
    let fixed = split_pinched_rings(geo::unary_union(simplified.iter()));
    if fixed.0.is_empty() { p.clone() } else { fixed }
}

/// The union's result with every ring that passes through a vertex twice cut there into simple rings, which
/// Elasticsearch rejects otherwise as a self-intersection.
///
/// A union joins two areas that touch at a corner into one ring pinched at that corner, where JTS, and so Java,
/// keeps them apart. A ring cut from any ring of the polygon is an outer ring when it winds the way the polygon's
/// outer ring does, and a hole otherwise, since the union winds every outer ring one way and every hole the other:
/// so a loop of an outer ring can be a hole that touches it, and a loop of a hole an island in it. Each hole then
/// goes to the smallest outer ring that holds all of it: an island in another hole of the same polygon is smaller
/// than the outer ring but never holds the hole. Polygons without a pinched ring are kept as they
/// are.
fn split_pinched_rings(mp: geo::MultiPolygon<f64>) -> geo::MultiPolygon<f64> {
    use geo::{Contains, Winding};
    let mut out = Vec::with_capacity(mp.0.len());
    for poly in mp.0 {
        let rings = std::iter::once(poly.exterior()).chain(poly.interiors());
        if !rings.into_iter().any(has_repeated_vertex) {
            out.push(poly);
            continue;
        }
        let shell_ccw = poly.exterior().is_ccw();
        let mut shells = Vec::new();
        let mut holes = Vec::new();
        for ring in std::iter::once(poly.exterior()).chain(poly.interiors()) {
            for part in simple_loops(ring) {
                if part.is_ccw() == shell_ccw { shells.push(part) } else { holes.push(part) }
            }
        }
        let mut polys: Vec<geo::Polygon<f64>> = shells.into_iter().map(|s| geo::Polygon::new(s, vec![])).collect();
        for hole in holes {
            let area = geo::Polygon::new(hole, vec![]);
            let owner = polys
                .iter()
                .enumerate()
                .filter(|(_, p)| geo::Polygon::new(p.exterior().clone(), vec![]).contains(&area))
                .min_by(|(_, a), (_, b)| a.exterior_area().total_cmp(&b.exterior_area()))
                .map(|(i, _)| i);
            if let Some(owner) = owner {
                let (hole, _) = area.into_inner();
                polys[owner].interiors_push(hole);
            }
        }
        out.extend(polys);
    }
    geo::MultiPolygon(out)
}

/// The area inside a polygon's outer ring, its holes not taken out.
trait ExteriorArea {
    fn exterior_area(&self) -> f64;
}

impl ExteriorArea for geo::Polygon<f64> {
    fn exterior_area(&self) -> f64 {
        use geo::Area;
        geo::Polygon::new(self.exterior().clone(), vec![]).unsigned_area()
    }
}

/// Whether a closed ring passes through one of its vertices more than once.
fn has_repeated_vertex(ring: &geo::LineString<f64>) -> bool {
    let mut seen = std::collections::HashSet::with_capacity(ring.0.len());
    ring.0[..ring.0.len().saturating_sub(1)].iter().any(|c| !seen.insert((c.x.to_bits(), c.y.to_bits())))
}

/// A closed ring cut at each vertex it passes through twice into closed rings that pass through none twice,
/// by closing off the loop walked since the vertex was first seen whenever it comes again.
fn simple_loops(ring: &geo::LineString<f64>) -> Vec<geo::LineString<f64>> {
    let coords = &ring.0[..ring.0.len().saturating_sub(1)];
    let mut path: Vec<geo::Coord<f64>> = Vec::with_capacity(coords.len());
    let mut at: HashMap<(u64, u64), usize> = HashMap::with_capacity(coords.len());
    let mut loops = Vec::new();
    for &c in coords {
        let key = (c.x.to_bits(), c.y.to_bits());
        if let Some(&start) = at.get(&key) {
            let mut part: Vec<_> = path.drain(start..).collect();
            for p in &part[1..] {
                at.remove(&(p.x.to_bits(), p.y.to_bits()));
            }
            part.push(c);
            path.push(c);
            if part.len() >= 4 {
                loops.push(geo::LineString::new(part));
            }
        } else {
            at.insert(key, path.len());
            path.push(c);
        }
    }
    if let Some(&first) = path.first() {
        path.push(first);
        if path.len() >= 4 {
            loops.push(geo::LineString::new(path));
        }
    }
    loops
}

fn geo_shape(p: &geo::MultiPolygon<f64>) -> serde_json::Value {
    let ring = |r: &geo::LineString<f64>| r.0.iter().map(|c| json!([c.x, c.y])).collect::<Vec<_>>();
    let poly = |p: &geo::Polygon<f64>| {
        std::iter::once(ring(p.exterior()))
            .chain(p.interiors().iter().map(ring))
            .collect::<Vec<_>>()
    };
    if p.0.len() == 1 {
        json!({"type": "polygon", "coordinates": poly(&p.0[0])})
    } else {
        json!({"type": "multipolygon", "coordinates": p.0.iter().map(poly).collect::<Vec<_>>()})
    }
}

#[cfg(test)]
mod container_shape_tests {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use geo::Validation;
    use osmflow::Locator;
    use osmflow::nodes::NodeReader;
    use serde_json::Value;

    use super::*;
    use crate::feature::NodeLookup;

    /// Relations Elasticsearch rejected the container shape of in a north-america build, as the OSM API's
    /// `relation/<id>/full.json` gave them on 2026-12-15.
    pub(super) const FAILED_RELATIONS: [i64; 3] = [19860267, 10033353, 20996836];

    /// Node locations of one fixture, read through osmflow's multipolygon assembly as the build does.
    struct FixtureNodes {
        locations: HashMap<i64, osmflow::Location>,
        locator: RefCell<Locator<MapReader>>,
    }

    #[derive(Clone)]
    struct MapReader(std::rc::Rc<HashMap<i64, osmflow::Location>>);

    impl NodeReader for MapReader {
        fn get(&mut self, id: u64) -> Option<osmflow::Location> {
            self.0.get(&(id as i64)).copied()
        }
    }

    impl NodeLookup for FixtureNodes {
        fn nano(&self, id: i64) -> Option<(i64, i64)> {
            self.locations.get(&id).map(|l| (i64::from(l.lat) * 100, i64::from(l.lon) * 100))
        }

        fn multipolygon(&self, ways: &[&[i64]]) -> Option<geo::MultiPolygon<f64>> {
            self.locator.borrow_mut().multi_polygon(ways.iter().copied()).ok()
        }
    }

    /// The relation's tags, its member ways' node IDs, and its node locations.
    fn load(id: i64) -> (Vec<(String, String)>, Vec<Vec<i64>>, FixtureNodes) {
        let path = format!("{}/tests/fixtures/relation-{id}.json", env!("CARGO_MANIFEST_DIR"));
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let elements = doc["elements"].as_array().unwrap();
        let mut locations = HashMap::new();
        let mut ways = HashMap::new();
        let mut relation = None;
        for e in elements {
            match e["type"].as_str().unwrap() {
                "node" => {
                    let loc = osmflow::Location::from_degrees(e["lat"].as_f64().unwrap(), e["lon"].as_f64().unwrap());
                    locations.insert(e["id"].as_i64().unwrap(), loc);
                }
                "way" => {
                    let refs = e["nodes"].as_array().unwrap().iter().map(|n| n.as_i64().unwrap()).collect::<Vec<_>>();
                    ways.insert(e["id"].as_i64().unwrap(), refs);
                }
                _ => relation = Some(e),
            }
        }
        let relation = relation.unwrap();
        let tags = relation["tags"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
            .collect();
        let member_ways = relation["members"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["type"] == "way")
            .filter_map(|m| ways.get(&m["ref"].as_i64().unwrap()).cloned())
            .collect();
        let reader = MapReader(std::rc::Rc::new(locations.clone()));
        let nodes = FixtureNodes { locations, locator: RefCell::new(Locator::new(reader)) };
        (tags, member_ways, nodes)
    }

    /// The container shape the build would index for the relation, as `insert_bbox` makes it.
    pub(super) fn container_shape(id: i64) -> (geo::MultiPolygon<f64>, geo::MultiPolygon<f64>) {
        let (tags, ways, nodes) = load(id);
        let borrowed = Tags(tags.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect());
        let f = Feature::multipolygon(id, borrowed, vec![], ways, &nodes, vec![]);
        let world = f.polygon().unwrap();
        let repaired = repair_polygon(to_geo(&world.to_lat_lon())).unwrap();
        let simplified = simplify_container(&repaired);
        (repaired, simplified)
    }

    /// Two squares that share only a corner come out of a union as one ring through that corner twice.
    #[test]
    fn squares_touching_at_a_corner_stay_two_polygons() {
        use geo::polygon;
        let a = polygon![(x: 0., y: 0.), (x: 1., y: 0.), (x: 1., y: 1.), (x: 0., y: 1.)];
        let b = polygon![(x: 1., y: 1.), (x: 2., y: 1.), (x: 2., y: 2.), (x: 1., y: 2.)];
        let fixed = repair_polygon(geo::MultiPolygon(vec![a, b])).unwrap();
        assert_eq!(fixed.0.len(), 2);
        assert!(fixed.is_valid());
    }

    #[test]
    fn simplified_containers_stay_valid() {
        for id in FAILED_RELATIONS {
            let (repaired, simplified) = container_shape(id);
            let errors: Vec<String> = simplified.validation_errors().iter().map(|e| format!("{e:?}")).collect();
            assert!(
                errors.is_empty(),
                "relation {id}: repaired valid={}, {} polygons -> simplified {} polygons, errors: {errors:?}",
                repaired.is_valid(),
                repaired.0.len(),
                simplified.0.len()
            );
        }
    }

    /// Indexes each shape into a throwaway index of the Elasticsearch at `PS_TEST_ES`, which must not be a
    /// production cluster, and prints what it says; skipped when the variable is unset.
    #[test]
    fn elasticsearch_accepts_containers() {
        let Ok(es) = std::env::var("PS_TEST_ES") else { return };
        let http = reqwest::blocking::Client::new();
        let index = format!("{es}/ps_shape_test");
        let _ = http.delete(&index).send();
        http.put(&index)
            .json(&json!({"mappings": {"properties": {"bbox": {"type": "geo_shape"}}}}))
            .send()
            .unwrap();
        let mut rejected = vec![];
        for id in FAILED_RELATIONS {
            let (_, simplified) = container_shape(id);
            let resp: Value = http
                .put(format!("{index}/_doc/{id}"))
                .json(&json!({"bbox": geo_shape(&simplified)}))
                .send()
                .unwrap()
                .json()
                .unwrap();
            if resp.get("error").is_some() {
                rejected.push(format!("{id}: {}", resp["error"]));
            }
        }
        let _ = http.delete(&index).send();
        assert!(rejected.is_empty(), "rejected:\n{}", rejected.join("\n"));
    }
}

