//! `PlaceHelper`: how strongly a feature represents its place, its names and population, and the settlement node
//! a relation is anchored by.

use dashmap::{DashMap, DashSet};

use crate::feature::{Feature, Kind};
use crate::names;
use crate::tags::WithTags;

const MAX_SETTLEMENT_ADMIN_LEVEL: i64 = 8;

/// How strongly an element represents its place, weakest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PlaceRank {
    None = 0,
    Node,
    Plain,
    ResidentialWay,
    ResidentialRelation,
    RelationWithNode,
}

impl PlaceRank {
    pub fn from_ordinal(o: i64) -> Self {
        match o {
            1 => Self::Node,
            2 => Self::Plain,
            3 => Self::ResidentialWay,
            4 => Self::ResidentialRelation,
            5 => Self::RelationWithNode,
            _ => Self::None,
        }
    }
}

/// A relation member, as both passes see it.
#[derive(Clone, Debug)]
pub struct Member {
    pub kind: Kind,
    pub id: i64,
    pub role: String,
}

fn is_label_node_member(m: &Member) -> bool {
    m.kind == Kind::Node && (m.role == "admin_centre" || m.role == "label")
}

fn is_settlement_boundary(f: &dyn WithTags) -> bool {
    f.has_value("boundary", "administrative") && f.has("admin_level") && {
        let l = f.long("admin_level");
        l > 0 && l <= MAX_SETTLEMENT_ADMIN_LEVEL
    }
}

fn is_blank(s: &str) -> bool {
    s.trim().is_empty()
}

fn is_place(f: &dyn WithTags) -> bool {
    f.tag("place").is_some_and(|p| !is_blank(p))
}

/// The settlement nodes of place relations: which ones the first pass saw, and where they are and what kind of
/// place they are once the second pass has gone past them.
#[derive(Default)]
pub struct PlaceHelper {
    member_node_ids: DashSet<i64>,
    locations: DashMap<i64, (f64, f64)>,
    kinds: DashMap<i64, String>,
}

impl PlaceHelper {
    /// Remembers a place or settlement-boundary relation's label and admin_centre nodes.
    pub fn record_relation_if_needed(&self, tags: &dyn WithTags, members: &[Member]) {
        if !is_place(tags) && !is_settlement_boundary(tags) {
            return;
        }
        for m in members.iter().filter(|m| is_label_node_member(m)) {
            self.member_node_ids.insert(m.id);
        }
    }

    pub fn is_member_node(&self, id: i64) -> bool {
        self.member_node_ids.contains(&id)
    }

    /// Remembers where an anchor node is and what kind of place it is; nodes come past before the relations.
    pub fn capture_member_node(&self, id: i64, world: (f64, f64), kind: Option<&str>) {
        if !self.member_node_ids.contains(&id) {
            return;
        }
        self.locations.insert(id, world);
        if let Some(k) = kind.filter(|k| !is_blank(k)) {
            self.kinds.insert(id, k.to_owned());
        }
    }

    /// The world location of the node a relation is anchored by, if it is one and that node was seen.
    pub fn label_node_world_location(&self, f: &Feature) -> Option<(f64, f64)> {
        let members = f.relation_members()?;
        members
            .iter()
            .filter(|m| is_label_node_member(m))
            .find_map(|m| self.locations.get(&m.id).map(|l| *l))
    }

    fn label_node_place_kind(&self, f: &Feature) -> Option<String> {
        if !is_settlement_boundary(f) {
            return None;
        }
        let members = f.relation_members()?;
        members
            .iter()
            .filter(|m| m.kind == Kind::Node && m.role == "label")
            .find_map(|m| self.kinds.get(&m.id).map(|k| k.clone()))
    }

    /// The feature's own `place`, or for an administrative boundary the kind its label node is.
    pub fn place_kind(&self, f: &Feature) -> Option<String> {
        match f.tag("place") {
            Some(own) if !is_blank(own) => Some(own.to_owned()),
            _ if f.kind == Kind::Relation => self.label_node_place_kind(f),
            _ => None,
        }
    }

    pub fn place_rank(&self, f: &Feature) -> PlaceRank {
        if self.place_kind(f).is_none_or(|p| is_blank(&p)) {
            return PlaceRank::None;
        }
        if f.is_point() {
            return PlaceRank::Node;
        }
        let relation = f.kind == Kind::Relation;
        if relation
            && f.relation_members()
                .is_some_and(|ms| ms.iter().any(is_label_node_member))
        {
            return PlaceRank::RelationWithNode;
        }
        if f.has_value("landuse", "residential") {
            return if relation {
                PlaceRank::ResidentialRelation
            } else {
                PlaceRank::ResidentialWay
            };
        }
        PlaceRank::Plain
    }
}

/// The population to index for a place: its `population` tag, or a default by the kind of place.
pub fn estimate_population(f: &dyn WithTags, kind: &str) -> Option<i32> {
    if is_blank(kind) {
        return None;
    }
    names::parse_population(f.tag("population")).or(Some(match kind {
        "city" => 1_000_000,
        "town" => 50_000,
        "village" => 2_000,
        "hamlet" => 200,
        _ => 20,
    }))
}

/// Every name the feature carries, the default and the supported languages', without repeats.
pub fn place_names(f: &dyn WithTags, languages: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |v: Option<&str>| {
        if let Some(v) = v
            && !out.iter().any(|n| n == v)
        {
            out.push(v.to_owned());
        }
    };
    add(f.tag("name"));
    for l in languages {
        add(f.tag(&format!("name:{l}")));
    }
    out
}
