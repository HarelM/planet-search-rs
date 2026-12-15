//! The search documents, and `PointDocumentFactory`: turning a feature's tags into one.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde::Serialize;

use crate::classifier::{self, Category};
use crate::container::ContainerIndex;
use crate::names::{self, PROMINENCE_FLOOR};
use crate::place;
use crate::qrank::QRank;
use crate::tags::WithTags;

/// A point of interest in the points index; null fields are left out, as Jackson's `NON_NULL` leaves them.
#[derive(Clone, Debug, Serialize)]
pub struct PointDocument {
    pub name: HashMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt_names: Option<HashMap<String, Vec<String>>>,
    pub description: HashMap<String, String>,
    #[serde(
        rename = "poiParentNames",
        skip_serializing_if = "Option::is_none",
        serialize_with = "pairs::opt"
    )]
    pub poi_parent_names: Option<Vec<(String, Vec<String>)>>,
    #[serde(
        rename = "poiContainer",
        skip_serializing_if = "Option::is_none",
        serialize_with = "pairs::opt_arc"
    )]
    pub poi_container: Option<Arc<Vec<(String, String)>>>,
    #[serde(
        rename = "poiCountry",
        skip_serializing_if = "Option::is_none",
        serialize_with = "pairs::opt_arc"
    )]
    pub poi_country: Option<Arc<Vec<(String, String)>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wikidata: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wikimedia_commons: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub panoramax: Option<String>,
    #[serde(rename = "poiCategory", skip_serializing_if = "Option::is_none")]
    pub poi_category: Option<String>,
    #[serde(rename = "poiIcon", skip_serializing_if = "Option::is_none")]
    pub poi_icon: Option<String>,
    #[serde(rename = "poiIconColor", skip_serializing_if = "Option::is_none")]
    pub poi_icon_color: Option<String>,
    #[serde(rename = "poiSource", skip_serializing_if = "Option::is_none")]
    pub poi_source: Option<String>,
    #[serde(rename = "poiDifficulty", skip_serializing_if = "Option::is_none")]
    pub poi_difficulty: Option<String>,
    #[serde(rename = "poiLength")]
    pub poi_length: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub website: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<[f64; 2]>,
    #[serde(rename = "poiProminence")]
    pub poi_prominence: f32,
    #[serde(rename = "poiAreaNormalized", skip_serializing_if = "Option::is_none")]
    pub poi_area_normalized: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intermittent: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub population: Option<i32>,
}

/// Serializes an ordered list of pairs as a JSON object.
pub mod pairs {
    use std::sync::Arc;

    use serde::ser::{SerializeMap, Serializer};

    fn map<S: Serializer, V: serde::Serialize>(v: &[(String, V)], s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(Some(v.len()))?;
        for (k, val) in v {
            m.serialize_entry(k, val)?;
        }
        m.end()
    }

    pub fn opt<S: Serializer, V: serde::Serialize>(
        v: &Option<Vec<(String, V)>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        map(v.as_deref().unwrap_or_default(), s)
    }

    pub fn opt_arc<S: Serializer, V: serde::Serialize>(
        v: &Option<Arc<Vec<(String, V)>>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        map(v.as_deref().map(Vec::as_slice).unwrap_or_default(), s)
    }
}

impl Default for PointDocument {
    fn default() -> Self {
        Self {
            name: HashMap::new(),
            alt_names: None,
            description: HashMap::new(),
            poi_parent_names: None,
            poi_container: None,
            poi_country: None,
            wikidata: None,
            image: None,
            wikimedia_commons: None,
            panoramax: None,
            poi_category: None,
            poi_icon: None,
            poi_icon_color: None,
            poi_source: None,
            poi_difficulty: None,
            poi_length: 0.0,
            website: None,
            location: None,
            poi_prominence: PROMINENCE_FLOOR as f32,
            poi_area_normalized: None,
            intermittent: None,
            population: None,
        }
    }
}

impl PointDocument {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("a document serializes")
    }
}

pub fn coalesce_into(map: &mut HashMap<String, String>, language: &str, value: Option<&str>) {
    if let Some(v) = value.filter(|s| !s.is_empty()) {
        map.insert(language.to_owned(), v.to_owned());
    }
}

/// `PointDocumentFactory`: builds every kind of document the build indexes, each enriched with its containers.
pub struct DocumentFactory {
    pub languages: Vec<String>,
    pub qrank: QRank,
    pub containers: Arc<ContainerIndex>,
}

/// The element's image: its image tag, or the lowest numbered of image1, image2, ...
pub fn image_url(f: &dyn WithTags) -> Option<String> {
    if let Some(i) = f.tag("image") {
        return Some(i.to_owned());
    }
    static NUMBERED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^image\d{1,9}$").unwrap());
    f.each()
        .filter(|(k, _)| NUMBERED.is_match(k))
        .min_by_key(|(k, _)| k["image".len()..].parse::<i64>().unwrap_or(i64::MAX))
        .map(|(_, v)| v.to_owned())
}

fn normalize_area(area: f64) -> f32 {
    if area.is_nan() || area <= 0.0 {
        return 0.0;
    }
    (area.ln_1p() / 1e11f64.ln_1p()).clamp(0.0, 1.0) as f32
}

fn set_icon(doc: &mut PointDocument, c: Category) {
    doc.poi_icon = Some(c.icon().to_owned());
    doc.poi_icon_color = Some(c.color().to_owned());
    doc.poi_category = Some(c.poi_category().to_owned());
}

fn difficulty(f: &dyn WithTags) -> Option<&'static str> {
    if let Some(s) = f.tag("sac_scale") {
        return match s {
            "none" => Some("Easy"),
            "T1" => Some("Moderate"),
            "T2" => Some("Hard"),
            "T3" | "T4" | "T5" | "T6" => Some("Very Hard"),
            _ => None,
        };
    }
    if let Some(s) = f.tag("mtb:scale") {
        return match s {
            "0" => Some("Easy"),
            "1" => Some("Moderate"),
            "2" => Some("Hard"),
            "3" | "4" | "5" | "6" => Some("Very Hard"),
            _ => None,
        };
    }
    match f.tag("tracktype") {
        Some("grade1" | "grade2") => Some("Easy"),
        Some("grade3") => Some("Moderate"),
        Some("grade4") => Some("Hard"),
        Some("grade5") => Some("Very Hard"),
        _ => None,
    }
}

impl DocumentFactory {
    fn convert(&self, doc: &mut PointDocument, f: &dyn WithTags, category: Category) {
        for lang in &self.languages {
            coalesce_into(&mut doc.name, lang, f.tag(&format!("name:{lang}")));
            coalesce_into(
                &mut doc.description,
                lang,
                f.tag(&format!("description:{lang}")),
            );
            self.add_alt_names(doc, f, lang);
        }
        if f.has("name") {
            coalesce_into(&mut doc.name, "default", f.tag("name"));
        }
        if f.has("description") {
            coalesce_into(&mut doc.description, "default", f.tag("description"));
        }
        self.add_alt_names(doc, f, "default");
        if let Some(d) = difficulty(f) {
            doc.poi_difficulty = Some(d.to_owned());
        }
        doc.wikidata = f.string("wikidata");
        doc.image = image_url(f);
        doc.wikimedia_commons = f.string("wikimedia_commons");
        doc.panoramax = f.string("panoramax");
        doc.website = f.string("website");
        if f.has_value("intermittent", "yes") {
            doc.intermittent = Some(true);
        }
        let qrank = self.qrank.qrank_for(doc.wikidata.as_deref());
        let ele = names::parse_elevation(f.tag("ele")).unwrap_or(f64::NAN);
        let has_image =
            doc.image.is_some() || doc.wikimedia_commons.is_some() || doc.panoramax.is_some();
        doc.poi_prominence = names::prominence(
            category,
            ele,
            has_image,
            doc.website.is_some(),
            doc.wikidata.is_some(),
            qrank,
        );
    }

    fn add_alt_names(&self, doc: &mut PointDocument, f: &dyn WithTags, lang: &str) {
        let alt = names::alternative_names(f, lang);
        if !alt.is_empty() {
            doc.alt_names
                .get_or_insert_with(HashMap::new)
                .insert(lang.to_owned(), alt);
        }
    }

    pub fn route_relation(&self, f: &dyn WithTags, c: Category) -> PointDocument {
        let mut d = PointDocument::default();
        set_icon(&mut d, c);
        self.convert(&mut d, f, c);
        d.poi_source = Some("OSM".into());
        d
    }

    pub fn external(&self, f: &dyn WithTags, lng: f64, lat: f64) -> PointDocument {
        let mut d = PointDocument {
            poi_icon: f.string("poiIcon"),
            poi_icon_color: f.string("poiIconColor"),
            poi_category: f.string("poiCategory"),
            poi_source: f.string("poiSource"),
            poi_difficulty: f.string("poiDifficulty"),
            poi_length: f
                .tag("poiLength")
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0.0),
            location: Some([lng, lat]),
            ..Default::default()
        };
        self.convert(&mut d, f, classifier::classify(f));
        self.containers.enrich(&mut d, false);
        d
    }

    pub fn mtb(&self, f: &dyn WithTags, lng: f64, lat: f64, length: f64) -> PointDocument {
        let mut d = PointDocument {
            poi_category: Some("Bicycle".into()),
            poi_icon: Some("icon-bike".into()),
            poi_icon_color: Some("gray".into()),
            poi_source: Some("OSM".into()),
            poi_length: length,
            location: Some([lng, lat]),
            ..Default::default()
        };
        self.convert(&mut d, f, classifier::classify(f));
        for lang in &self.languages {
            coalesce_into(&mut d.name, lang, f.tag(&format!("mtb:name:{lang}")));
        }
        if f.has("mtb:name") {
            coalesce_into(&mut d.name, "default", f.tag("mtb:name"));
        }
        self.containers.enrich(&mut d, false);
        d
    }

    pub fn waterway(&self, f: &dyn WithTags, lng: f64, lat: f64, length: f64) -> PointDocument {
        let mut d = PointDocument {
            poi_category: Some("Water".into()),
            poi_icon: Some("icon-river".into()),
            poi_icon_color: Some("#1e80e3".into()),
            poi_source: Some("OSM".into()),
            poi_length: length,
            location: Some([lng, lat]),
            ..Default::default()
        };
        self.convert(&mut d, f, classifier::classify(f));
        self.containers.enrich(&mut d, false);
        d
    }

    pub fn named_highway(
        &self,
        f: &dyn WithTags,
        lng: f64,
        lat: f64,
        length: f64,
    ) -> PointDocument {
        let c = classifier::classify(f);
        let mut d = PointDocument {
            poi_source: Some("OSM".into()),
            poi_length: length,
            location: Some([lng, lat]),
            ..Default::default()
        };
        set_icon(&mut d, c);
        self.convert(&mut d, f, c);
        self.containers.enrich(&mut d, false);
        d
    }

    pub fn place(
        &self,
        f: &dyn WithTags,
        kind: &str,
        lng: f64,
        lat: f64,
        area: Option<f64>,
    ) -> PointDocument {
        let mut d = PointDocument {
            poi_area_normalized: area.map(normalize_area),
            poi_source: Some("OSM".into()),
            location: Some([lng, lat]),
            ..Default::default()
        };
        let c = classifier::classify_place(f, kind);
        set_icon(&mut d, c);
        self.convert(&mut d, f, c);
        d.population = place::estimate_population(f, kind);
        self.containers.enrich(&mut d, true);
        d
    }

    pub fn point_of_interest(
        &self,
        f: &dyn WithTags,
        lng: f64,
        lat: f64,
        c: Category,
        area: Option<f64>,
    ) -> PointDocument {
        let mut d = PointDocument {
            poi_area_normalized: area.map(normalize_area),
            poi_source: Some("OSM".into()),
            location: Some([lng, lat]),
            ..Default::default()
        };
        set_icon(&mut d, c);
        self.convert(&mut d, f, c);
        self.containers.enrich(&mut d, false);
        d
    }

    pub fn non_icon(&self, f: &dyn WithTags, lng: f64, lat: f64, c: Category) -> PointDocument {
        let mut d = PointDocument {
            poi_source: Some("OSM".into()),
            location: Some([lng, lat]),
            ..Default::default()
        };
        set_icon(&mut d, c);
        self.convert(&mut d, f, classifier::classify(f));
        self.containers.enrich(&mut d, false);
        d
    }

    pub fn street(&self, f: &dyn WithTags, lng: f64, lat: f64) -> PointDocument {
        let mut d = PointDocument {
            poi_source: Some("OSM".into()),
            location: Some([lng, lat]),
            ..Default::default()
        };
        let c = classifier::classify_non_icon(f).unwrap_or(Category::NoniconStreet);
        set_icon(&mut d, c);
        self.convert(&mut d, f, c);
        self.containers.enrich(&mut d, false);
        d
    }
}

/// A container in the bbox index.
#[derive(Serialize)]
pub struct BBoxDocument {
    pub name: HashMap<String, String>,
    pub bbox: serde_json::Value,
    pub area: f64,
    pub center: [f64; 2],
    #[serde(rename = "adminLevel")]
    pub admin_level: i32,
    pub wikidata: Option<String>,
    #[serde(rename = "placeRank")]
    pub place_rank: u8,
    pub id: i64,
}
