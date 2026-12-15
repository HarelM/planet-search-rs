//! The OSM input, read the way Planetiler reads it for a profile.
//!
//! Pass 1 reads ways and relations: the profile keeps the route relations and name groups it needs, and the
//! reader keeps which ways and relations each kept relation lists, and which ways multipolygons are made of. Then
//! every node location is loaded into a store. Pass 2 reads the file again, nodes then ways then relations, and
//! hands each element to the profile as a feature whose geometry is built only if the profile asks for it.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use dashmap::DashMap;
use osmflow::nodes::PagedStore;
use osmflow::nodes::prelude::*;
use osmflow::rayon::prelude::*;
use osmflow::{Locator, MemberType, PbfReader, Select};
use parking_lot::Mutex;

use crate::feature::{Feature, Kind, NodeLookup, RelMember};
use crate::geom;
use crate::place::Member;
use crate::profile::{Collector, Profile, RelationInfo};
use crate::tags::Tags;

/// Which kept relations list each way and relation, as Planetiler's `wayToRelations` and
/// `relationToParentRelations` hold them: once per listing.
#[derive(Default)]
struct Memberships {
    relation_info: DashMap<i64, Arc<RelationInfo>>,
    way_to_relations: DashMap<i64, Vec<i64>>,
    relation_to_parents: DashMap<i64, Vec<i64>>,
}

impl Memberships {
    /// `getRelationMembershipForWay`: the kept relations listing the id, then the relations listing those, and so
    /// on, each reached through a member relation counting as a super relation.
    fn for_way(&self, way_id: i64) -> Vec<RelMember> {
        let Some(relation_ids) = self.way_to_relations.get(&way_id).map(|r| r.clone()) else {
            return Vec::new();
        };
        let mut rels = Vec::new();
        for rel_id in relation_ids {
            if let Some(info) = self.relation_info.get(&rel_id) {
                rels.push(RelMember {
                    info: info.clone(),
                    is_super: false,
                });
            }
            let Some(parents) = self.relation_to_parents.get(&rel_id).map(|p| p.clone()) else {
                continue;
            };
            let mut visited = HashSet::from([rel_id]);
            for parent in parents {
                self.for_relation(parent, &mut visited, &mut rels);
            }
        }
        rels
    }

    fn for_relation(&self, rel_id: i64, visited: &mut HashSet<i64>, out: &mut Vec<RelMember>) {
        if !visited.insert(rel_id) {
            return;
        }
        if let Some(info) = self.relation_info.get(&rel_id) {
            out.push(RelMember {
                info: info.clone(),
                is_super: true,
            });
        }
        let parents = self
            .relation_to_parents
            .get(&rel_id)
            .map(|p| p.clone())
            .unwrap_or_default();
        for parent in parents {
            self.for_relation(parent, visited, out);
        }
    }
}

/// The node IDs of the ways multipolygons are made of, delta and varint coded in shards, since on a continent
/// they are millions of ways.
struct WayRefs {
    shards: Vec<Mutex<(ahash::AHashMap<i64, usize>, Vec<u8>)>>,
}

impl WayRefs {
    const SHARDS: usize = 64;

    fn new() -> Self {
        Self {
            shards: (0..Self::SHARDS).map(|_| Mutex::default()).collect(),
        }
    }

    fn put(&self, way: i64, refs: &[i64]) {
        let mut shard = self.shards[way as usize % Self::SHARDS].lock();
        let (index, data) = &mut *shard;
        index.insert(way, data.len());
        osmflow::varint::write(data, refs.len() as u64);
        let mut prev = 0i64;
        for &r in refs {
            let d = r - prev;
            osmflow::varint::write(data, ((d << 1) ^ (d >> 63)) as u64);
            prev = r;
        }
    }

    fn get(&self, way: i64) -> Option<Vec<i64>> {
        let shard = self.shards[way as usize % Self::SHARDS].lock();
        let (index, data) = &*shard;
        let mut pos = *index.get(&way)?;
        let mut next = || osmflow::varint::read(data, &mut pos).expect("refs this wrote");
        let len = next() as usize;
        let mut prev = 0i64;
        Some(
            (0..len)
                .map(|_| {
                    let z = next();
                    prev += ((z >> 1) as i64) ^ -((z & 1) as i64);
                    prev
                })
                .collect(),
        )
    }
}

/// Node lookups for relations, each spread over the threads with a locator of its own.
struct OwnedNodes<R: NodeReader>(RefCell<Locator<R>>);

impl<R: NodeReader> NodeLookup for OwnedNodes<R> {
    fn nano(&self, id: i64) -> Option<(i64, i64)> {
        self.0.borrow_mut().location(id).map(|l| (i64::from(l.lat) * 100, i64::from(l.lon) * 100))
    }

    fn multipolygon(&self, ways: &[&[i64]]) -> Option<geo::MultiPolygon<f64>> {
        self.0.borrow_mut().multi_polygon(ways.iter().copied()).ok()
    }
}

/// One thread's node lookups in the second pass.
struct BlockNodes<'a, R: NodeReader>(RefCell<&'a mut Locator<R>>);

impl<R: NodeReader> NodeLookup for BlockNodes<'_, R> {
    fn nano(&self, id: i64) -> Option<(i64, i64)> {
        self.0
            .borrow_mut()
            .location(id)
            .map(|l| (i64::from(l.lat) * 100, i64::from(l.lon) * 100))
    }

    fn multipolygon(&self, ways: &[&[i64]]) -> Option<geo::MultiPolygon<f64>> {
        self.0.borrow_mut().multi_polygon(ways.iter().copied()).ok()
    }
}

fn members(rel: &osmflow::Relation<'_, osmflow::Tags>) -> Vec<Member> {
    rel.members()
        .map(|m| Member {
            kind: match m.kind {
                MemberType::Node => Kind::Node,
                MemberType::Way => Kind::Way,
                MemberType::Relation => Kind::Relation,
            },
            id: m.id,
            role: m.role.to_owned(),
        })
        .collect()
}

fn is_multipolygon(tags: &Tags<&str>, members: &[Member]) -> bool {
    use crate::tags::WithTags;
    tags.has_any("type", &["multipolygon", "boundary", "land_area"])
        && members.iter().any(|m| m.kind == Kind::Way)
}

pub struct PassStats {
    pub pass1: f64,
    pub nodes: f64,
    pub pass2: f64,
}

/// Runs both passes over `path`, handing every feature's tile features to `emit`.
pub fn run(
    path: &Path,
    tmp: &Path,
    profile: &Profile,
    emit: &(dyn Fn(Collector) + Sync),
) -> anyhow::Result<PassStats> {
    let t0 = Instant::now();
    let file = PbfReader::open(path)?;
    let memberships = Memberships::default();
    let mp_ways: Mutex<Vec<i64>> = Mutex::default();
    file.par_unordered(Select::all().without_nodes(), |block| {
        for way in block.ways() {
            if way.tags().len() > 0 {
                profile.preprocess_way(way.id(), &Tags(way.tags().collect()));
            }
        }
        let mut local_mp = Vec::new();
        for rel in block.relations() {
            let tags = Tags(rel.tags().collect());
            let members = members(&rel);
            if let Some(info) = profile.preprocess_relation(rel.id(), &tags, &members) {
                memberships.relation_info.insert(rel.id(), info);
                for m in &members {
                    match m.kind {
                        Kind::Way => memberships
                            .way_to_relations
                            .entry(m.id)
                            .or_default()
                            .push(rel.id()),
                        Kind::Relation => memberships
                            .relation_to_parents
                            .entry(m.id)
                            .or_default()
                            .push(rel.id()),
                        _ => {}
                    }
                }
            }
            if is_multipolygon(&tags, &members) {
                local_mp.extend(members.iter().filter(|m| m.kind == Kind::Way).map(|m| m.id));
            }
        }
        mp_ways.lock().extend(local_mp);
        Ok(())
    })?;
    let mut mp_ways = mp_ways.into_inner();
    mp_ways.sort_unstable();
    mp_ways.dedup();
    mp_ways.shrink_to_fit();
    let pass1 = t0.elapsed().as_secs_f64();
    log::info!(
        "pass 1: {pass1:.1}s, {} route relations kept, {} multipolygon ways",
        memberships.relation_info.len(),
        mp_ways.len()
    );

    let t1 = Instant::now();
    let store_path = tmp.join("nodes.paged");
    let _ = std::fs::remove_file(&store_path);
    let mut store = PagedStore::open(&store_path)?;
    let n = file.load_nodes(&mut store)?;
    let nodes = t1.elapsed().as_secs_f64();
    log::info!("node locations: {nodes:.1}s, {n} nodes");

    let t2 = Instant::now();
    let refs = WayRefs::new();
    let (features, errors) = (AtomicU64::new(0), AtomicU64::new(0));
    let handle = |f: &Feature| {
        let mut out = Collector::new();
        match profile.process_feature(f, &mut out) {
            Ok(()) => {}
            Err(e) => {
                errors.fetch_add(1, Relaxed);
                log::debug!("Error processing OSM {:?} {}: {e}", f.kind, f.id);
            }
        }
        features.fetch_add(1, Relaxed);
        if !out.is_empty() {
            emit(out);
        }
    };
    file.par_resolve(Select::all(), &store, |block, locator| {
        let lookup = BlockNodes(RefCell::new(locator));
        for node in block.nodes() {
            let tags = Tags(node.tags().collect::<Vec<_>>());
            if tags.0.is_empty() {
                if profile.place.is_member_node(node.id()) {
                    profile.place.capture_member_node(
                        node.id(),
                        geom::world_from_nano(node.lat_nano(), node.lon_nano()),
                        None,
                    );
                }
                continue;
            }
            handle(&Feature::node(
                node.id(),
                tags,
                geom::world_from_nano(node.lat_nano(), node.lon_nano()),
            ));
        }
        for way in block.ways() {
            let id = way.id();
            let way_refs: Vec<i64> = way.refs().collect();
            if mp_ways.binary_search(&id).is_ok() {
                refs.put(id, &way_refs);
            }
            let relations = memberships.for_way(id);
            if way.tags().len() == 0 && relations.is_empty() {
                continue;
            }
            handle(&Feature::way(
                id,
                Tags(way.tags().collect()),
                way_refs,
                &lookup,
                relations,
            ));
        }
        // Relations are few per block and some are slow to build, so they are spread over the threads one by
        // one, as Planetiler's relation distributor does, rather than a block at a time.
        let relations: Vec<_> = block.relations().collect();
        relations.par_iter().for_each_init(
            || OwnedNodes(RefCell::new(Locator::new(store.reader()))),
            |lookup, rel| {
                let tags = Tags(rel.tags().collect::<Vec<_>>());
                let members = members(rel);
                if !is_multipolygon(&tags, &members) {
                    return;
                }
                let mut added = HashSet::new();
                let ways: Vec<Vec<i64>> = members
                    .iter()
                    .filter(|m| m.kind == Kind::Way && added.insert(m.id))
                    .filter_map(|m| refs.get(m.id).filter(|r| !r.is_empty()))
                    .collect();
                let relations = memberships.for_way(rel.id());
                handle(&Feature::multipolygon(rel.id(), tags, members, ways, &*lookup, relations));
            },
        );
        Ok(())
    })?;
    let pass2 = t2.elapsed().as_secs_f64();
    log::info!(
        "pass 2: {pass2:.1}s, {} features, {} errors",
        features.load(Relaxed),
        errors.load(Relaxed)
    );
    drop(store);
    let _ = std::fs::remove_file(&store_path);
    Ok(PassStats {
        pass1,
        nodes,
        pass2,
    })
}
