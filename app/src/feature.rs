//! A source feature, as Planetiler hands one to the profile: tags, an id, what it can be drawn as, the route
//! relations it belongs to, and a geometry built only when the profile first asks for it.

use std::cell::OnceCell;
use std::sync::Arc;

use crate::geom::{self, C, Geom, Poly};
use crate::place::Member;
use crate::profile::RelationInfo;
use crate::tags::{BorrowedTags, WithTags};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Node,
    Way,
    Relation,
    External,
}

/// What goes wrong building or reading a geometry. Planetiler's `GeometryException` is caught by the profile, so
/// the tile features collected before it are still drawn; anything else is caught by Planetiler, and none are.
#[derive(Clone, Debug)]
pub enum FeatureError {
    Geometry(&'static str),
    Other(String),
}

pub type FResult<T> = Result<T, FeatureError>;

/// A route relation the feature belongs to, directly or through member relations (`is_super`).
#[derive(Clone)]
pub struct RelMember {
    pub info: Arc<RelationInfo>,
    pub is_super: bool,
}

/// Node locations for a way's node IDs; the second pass gives each thread one.
pub trait NodeLookup {
    /// The location in nanodegrees, latitude first.
    fn nano(&self, id: i64) -> Option<(i64, i64)>;
    /// The area of a multipolygon relation from its member ways' node IDs, in degrees.
    fn multipolygon(&self, ways: &[&[i64]]) -> Option<geo::MultiPolygon<f64>>;
}

pub enum Source<'a> {
    Point(C),
    Way {
        refs: Vec<i64>,
        nodes: &'a dyn NodeLookup,
    },
    Multipolygon {
        ways: Vec<Vec<i64>>,
        nodes: &'a dyn NodeLookup,
    },
    World(Geom),
}

pub struct Feature<'a> {
    pub kind: Kind,
    pub id: i64,
    pub tags: BorrowedTags<'a>,
    point: bool,
    line: bool,
    polygon: bool,
    pub relations: Vec<RelMember>,
    members: Option<Vec<Member>>,
    source: Source<'a>,
    world: OnceCell<FResult<Geom>>,
    line_geom: OnceCell<FResult<Geom>>,
    lat_lon: OnceCell<FResult<Geom>>,
    centroid: OnceCell<FResult<C>>,
}

impl WithTags for Feature<'_> {
    fn tag(&self, key: &str) -> Option<&str> {
        self.tags.tag(key)
    }
    fn each(&self) -> Box<dyn Iterator<Item = (&str, &str)> + '_> {
        self.tags.each()
    }
}

/// `OsmReader.canBeLine` and `canBePolygon` of a way.
pub fn way_shape(refs: &[i64], area: Option<&str>) -> (bool, bool) {
    let closed = refs.len() > 1 && refs.first() == refs.last();
    let line = (!closed || area != Some("yes")) && refs.len() >= 2;
    let polygon = closed && area != Some("no") && refs.len() >= 4;
    (line, polygon)
}

impl<'a> Feature<'a> {
    pub fn node(id: i64, tags: BorrowedTags<'a>, world: C) -> Self {
        Self::new(
            Kind::Node,
            id,
            tags,
            (true, false, false),
            Vec::new(),
            None,
            Source::Point(world),
        )
    }

    pub fn way(
        id: i64,
        tags: BorrowedTags<'a>,
        refs: Vec<i64>,
        nodes: &'a dyn NodeLookup,
        relations: Vec<RelMember>,
    ) -> Self {
        let (line, polygon) = way_shape(&refs, tags.tag("area"));
        Self::new(
            Kind::Way,
            id,
            tags,
            (false, line, polygon),
            relations,
            None,
            Source::Way { refs, nodes },
        )
    }

    pub fn multipolygon(
        id: i64,
        tags: BorrowedTags<'a>,
        members: Vec<Member>,
        ways: Vec<Vec<i64>>,
        nodes: &'a dyn NodeLookup,
        relations: Vec<RelMember>,
    ) -> Self {
        Self::new(
            Kind::Relation,
            id,
            tags,
            (false, false, true),
            relations,
            Some(members),
            Source::Multipolygon { ways, nodes },
        )
    }

    /// A feature of the external GeoJSON file, which is what its geometry is.
    pub fn external(id: i64, tags: BorrowedTags<'a>, world: Geom) -> Self {
        let shape = match &world {
            Geom::Point(_) => (true, false, false),
            Geom::Line(_) | Geom::MultiLine(_) => (false, true, false),
            Geom::Polygon(_) | Geom::MultiPolygon(_) => (false, false, true),
        };
        Self::new(
            Kind::External,
            id,
            tags,
            shape,
            Vec::new(),
            None,
            Source::World(world),
        )
    }

    fn new(
        kind: Kind,
        id: i64,
        tags: BorrowedTags<'a>,
        (point, line, polygon): (bool, bool, bool),
        relations: Vec<RelMember>,
        members: Option<Vec<Member>>,
        source: Source<'a>,
    ) -> Self {
        Self {
            kind,
            id,
            tags,
            point,
            line,
            polygon,
            relations,
            members,
            source,
            world: OnceCell::new(),
            line_geom: OnceCell::new(),
            lat_lon: OnceCell::new(),
            centroid: OnceCell::new(),
        }
    }

    pub fn is_point(&self) -> bool {
        self.point
    }
    pub fn can_be_line(&self) -> bool {
        self.line
    }
    pub fn can_be_polygon(&self) -> bool {
        self.polygon
    }

    pub fn relation_members(&self) -> Option<&[Member]> {
        self.members.as_deref()
    }

    /// `vectorTileFeatureId(10)`: the id with its element type in the last digit.
    pub fn vector_tile_id(&self) -> u64 {
        let id = self.id as u64 * 10;
        id + match self.kind {
            Kind::Node => 1,
            Kind::Way => 2,
            Kind::Relation => 3,
            Kind::External => return self.id as u64 * 10,
        }
    }

    pub fn relation_infos(&self, include_super: bool) -> impl Iterator<Item = &RelMember> {
        self.relations
            .iter()
            .filter(move |r| include_super || !r.is_super)
    }

    fn way_coords(&self, refs: &[i64], nodes: &dyn NodeLookup) -> FResult<Vec<C>> {
        refs.iter()
            .map(|&id| {
                nodes
                    .nano(id)
                    .map(|(lat, lon)| geom::world_from_nano(lat, lon))
            })
            .collect::<Option<Vec<_>>>()
            .ok_or(FeatureError::Geometry("osm_invalid_line"))
    }

    pub fn world_geometry(&self) -> FResult<&Geom> {
        self.world
            .get_or_init(|| match &self.source {
                Source::Point(c) => Ok(Geom::Point(*c)),
                Source::World(g) => Ok(g.clone()),
                Source::Way { refs, nodes } => {
                    let coords = self.way_coords(refs, *nodes)?;
                    Ok(if self.polygon {
                        Geom::Polygon(Poly {
                            exterior: coords,
                            holes: vec![],
                        })
                    } else {
                        Geom::Line(coords)
                    })
                }
                Source::Multipolygon { ways, nodes } => {
                    let slices: Vec<&[i64]> = ways.iter().map(Vec::as_slice).collect();
                    let mp = nodes
                        .multipolygon(&slices)
                        .ok_or(FeatureError::Geometry("osm_invalid_multipolygon"))?;
                    let ring = |r: &geo::LineString<f64>| {
                        r.0.iter()
                            .map(|c| {
                                geom::world_from_nano(
                                    (c.y * 1e7).round() as i64 * 100,
                                    (c.x * 1e7).round() as i64 * 100,
                                )
                            })
                            .collect::<Vec<_>>()
                    };
                    let mut polys: Vec<Poly> =
                        mp.0.iter()
                            .map(|p| Poly {
                                exterior: ring(p.exterior()),
                                holes: p.interiors().iter().map(ring).collect(),
                            })
                            .collect();
                    match polys.len() {
                        0 => Err(FeatureError::Geometry("osm_invalid_multipolygon")),
                        1 => Ok(Geom::Polygon(polys.pop().unwrap())),
                        _ => Ok(Geom::MultiPolygon(polys)),
                    }
                }
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// `line()`: a way's own nodes, or the rings of a polygon.
    pub fn line(&self) -> FResult<&Geom> {
        if !self.line {
            return Err(FeatureError::Geometry("feature_not_line"));
        }
        self.line_geom
            .get_or_init(|| match &self.source {
                Source::Way { refs, nodes } => Ok(Geom::Line(self.way_coords(refs, *nodes)?)),
                _ => {
                    let world = self.world_geometry()?;
                    Ok(match world {
                        Geom::Line(_) | Geom::MultiLine(_) => world.clone(),
                        other => {
                            let mut parts: Vec<Vec<C>> = other
                                .linear_components()
                                .iter()
                                .map(|c| c.to_vec())
                                .collect();
                            match parts.len() {
                                0 => {
                                    return Err(FeatureError::Geometry(
                                        "polygon_to_linestring_empty",
                                    ));
                                }
                                1 => Geom::Line(parts.pop().unwrap()),
                                _ => Geom::MultiLine(parts),
                            }
                        }
                    })
                }
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    pub fn polygon(&self) -> FResult<&Geom> {
        if !self.polygon {
            return Err(FeatureError::Geometry("feature_not_polygon"));
        }
        self.world_geometry()
    }

    pub fn lat_lon_geometry(&self) -> FResult<&Geom> {
        self.lat_lon
            .get_or_init(|| Ok(self.world_geometry()?.to_lat_lon()))
            .as_ref()
            .map_err(Clone::clone)
    }

    pub fn centroid(&self) -> FResult<C> {
        self.centroid
            .get_or_init(|| {
                let g = if self.polygon {
                    self.polygon()?
                } else if self.line {
                    self.line()?
                } else {
                    self.world_geometry()?
                };
                geom::centroid(g).ok_or(FeatureError::Geometry("empty"))
            })
            .clone()
    }

    pub fn point_on_surface(&self) -> FResult<C> {
        let g = if self.polygon {
            self.polygon()?
        } else if self.line {
            self.line()?
        } else {
            self.world_geometry()?
        };
        geom::interior_point(g).ok_or(FeatureError::Geometry("empty"))
    }

    pub fn centroid_if_convex(&self) -> FResult<C> {
        if !self.polygon {
            return self.centroid();
        }
        match self.polygon()? {
            Geom::Polygon(p) if p.holes.is_empty() && geom::is_convex(&p.exterior) => {
                self.centroid()
            }
            _ => self.point_on_surface(),
        }
    }

    /// The point the profile places a feature at: a polygon's centroid if convex, or else its interior point, and
    /// otherwise the first coordinate.
    pub fn representative_point(&self) -> FResult<C> {
        if self.polygon {
            self.centroid_if_convex()
        } else {
            self.world_geometry()?
                .first_coordinate()
                .ok_or(FeatureError::Geometry("empty"))
        }
    }

    pub fn area_meters(&self) -> FResult<f64> {
        if !(self.point || self.line || self.polygon) {
            return Ok(0.0);
        }
        Ok(geom::area_meters(self.lat_lon_geometry()?))
    }

    pub fn length_meters(&self) -> FResult<f64> {
        if !(self.point || self.line || self.polygon) {
            return Ok(0.0);
        }
        Ok(geom::length_meters(self.lat_lon_geometry()?))
    }
}
