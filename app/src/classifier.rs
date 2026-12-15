//! `OsmFeatureClassifier`: the icon, color, category and base score of a feature, from its tags.

use crate::street::is_street_highway;
use crate::tags::WithTags;

const DEFAULT: f64 = 0.25;

macro_rules! categories {
    ($($name:ident = ($icon:expr, $color:expr, $cat:expr, $base:expr, $ele:expr)),* $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Category { $($name),* }
        impl Category {
            fn row(self) -> (&'static str, &'static str, &'static str, f64, f64) {
                match self { $(Category::$name => ($icon, $color, $cat, $base, $ele)),* }
            }
        }
    };
}

categories! {
    NatureReserve = ("icon-leaf", "#008000", "Other", 0.80, 0.0),
    ProtectedNode = ("icon-leaf", "#008000", "Other", DEFAULT, 0.0),
    RouteHiking = ("icon-hike", "black", "Hiking", DEFAULT, 0.0),
    RouteBicycle = ("icon-bike", "black", "Bicycle", DEFAULT, 0.0),
    Route4x4 = ("icon-four-by-four", "black", "4x4", DEFAULT, 0.0),
    HistoricRuins = ("icon-ruins", "#666666", "Historic", 0.55, 0.0),
    HistoricArchaeological = ("icon-archaeological", "#666666", "Historic", 0.55, 0.0),
    HistoricMemorial = ("icon-memorial", "#666666", "Historic", 0.55, 0.0),
    HistoricTomb = ("icon-cave", "black", "Natural", 0.55, 0.0),
    Picnic = ("icon-picnic", "#734a08", "Camping", DEFAULT, 0.0),
    NaturalCave = ("icon-cave", "black", "Natural", 0.30, 0.0),
    NaturalSpring = ("icon-tint", "#1e80e3", "Water", 0.30, 0.0),
    NaturalTree = ("icon-tree", "#008000", "Natural", DEFAULT, 0.0),
    NaturalFlowers = ("icon-flowers", "#008000", "Natural", DEFAULT, 0.0),
    NaturalWaterhole = ("icon-waterhole", "#1e80e3", "Water", DEFAULT, 0.0),
    Peak = ("icon-peak", "black", "Natural", 0.30, 0.55),
    WaterBody = ("icon-tint", "#1e80e3", "Water", DEFAULT, 0.0),
    ManMadeWaterWell = ("icon-water-well", "#1e80e3", "Water", DEFAULT, 0.0),
    ManMadeCistern = ("icon-cistern", "#1e80e3", "Water", DEFAULT, 0.0),
    Waterfall = ("icon-waterfall", "#1e80e3", "Water", 0.30, 0.0),
    WaterwayRelation = ("icon-river", "#1e80e3", "Water", DEFAULT, 0.0),
    PlaceCity = ("icon-home", "black", "Other", 1.00, 0.0),
    PlaceTown = ("icon-home", "black", "Other", 0.80, 0.0),
    PlaceVillage = ("icon-home", "black", "Other", 0.55, 0.0),
    PlaceHamlet = ("icon-home", "black", "Other", 0.35, 0.0),
    PlaceOther = ("icon-home", "black", "Other", 0.45, 0.0),
    PlaceBlank = ("icon-home", "black", "Other", DEFAULT, 0.0),
    Viewpoint = ("icon-viewpoint", "#008000", "Viewpoint", 0.55, 0.0),
    CampSite = ("icon-campsite", "#734a08", "Camping", DEFAULT, 0.0),
    Attraction = ("icon-star", "#ffb800", "Other", 0.55, 0.0),
    Artwork = ("icon-artwork", "#ffb800", "Other", DEFAULT, 0.0),
    AlpineHut = ("icon-alpinehut", "#734a08", "Camping", 0.55, 0.0),
    HighwayCycleway = ("icon-bike", "black", "Bicycle", DEFAULT, 0.0),
    HighwayFoot = ("icon-hike", "black", "Hiking", DEFAULT, 0.0),
    HighwayTrack = ("icon-four-by-four", "black", "4x4", DEFAULT, 0.0),
    WorshipJewish = ("icon-synagogue", "black", "Other", DEFAULT, 0.0),
    WorshipChristian = ("icon-church", "black", "Other", DEFAULT, 0.0),
    WorshipMuslim = ("icon-mosque", "black", "Other", DEFAULT, 0.0),
    WorshipOther = ("icon-holy-place", "black", "Other", DEFAULT, 0.0),
    Inature = ("icon-inature", "#116C00", "Other", DEFAULT, 0.0),
    FallbackHistoric = ("icon-search", "black", "Other", 0.55, 0.0),
    FallbackWater = ("icon-search", "black", "Other", 0.30, 0.0),
    Fallback = ("icon-search", "black", "Other", DEFAULT, 0.0),
    NoniconGeneric = ("icon-search", "black", "Other", DEFAULT, 0.0),
    NoniconStation = ("icon-bus-stop", "black", "Other", DEFAULT, 0.0),
    NoniconPeak = ("icon-peak", "black", "Natural", DEFAULT, 0.0),
    NoniconMtb = ("icon-bike", "green", "Bicycle", DEFAULT, 0.0),
    NoniconForest = ("icon-tree", "#008000", "Other", DEFAULT, 0.0),
    NoniconWikipedia = ("icon-wikipedia-w", "black", "Other", DEFAULT, 0.0),
    NoniconBed = ("icon-bed", "#734a08", "Other", DEFAULT, 0.0),
    NoniconCafe = ("icon-cafe", "#734a08", "Other", DEFAULT, 0.0),
    NoniconRestaurant = ("icon-food", "#734a08", "Other", DEFAULT, 0.0),
    NoniconStreet = ("icon-map-signs", "black", "Other", 0.05, 0.0),
}

impl Category {
    pub fn icon(self) -> &'static str {
        self.row().0
    }
    pub fn color(self) -> &'static str {
        self.row().1
    }
    pub fn poi_category(self) -> &'static str {
        self.row().2
    }
    pub fn base_score(self) -> f64 {
        self.row().3
    }
    pub fn elevation_weight(self) -> f64 {
        self.row().4
    }
}

pub fn classify(f: &dyn WithTags) -> Category {
    use Category::*;
    let boundary = f.tag("boundary");
    if matches!(boundary, Some("protected_area" | "national_park")) {
        return NatureReserve;
    }
    if f.tag("leisure") == Some("nature_reserve") {
        return ProtectedNode;
    }
    match f.tag("route") {
        Some("hiking" | "foot") => return RouteHiking,
        Some("bicycle" | "mtb") => return RouteBicycle,
        Some("road") if f.tag("scenic") == Some("yes") => return Route4x4,
        _ => {}
    }
    let historic = f.tag("historic");
    match historic {
        Some("ruins") => return HistoricRuins,
        Some("archaeological_site") => return HistoricArchaeological,
        Some("memorial" | "monument") => return HistoricMemorial,
        Some("tomb") => return HistoricTomb,
        _ => {}
    }
    if f.tag("leisure") == Some("picnic_table")
        || f.tag("tourism") == Some("picnic_site")
        || f.tag("amenity") == Some("picnic")
    {
        return Picnic;
    }
    let natural = f.tag("natural");
    match natural {
        Some("cave_entrance") => return NaturalCave,
        Some("spring") => return NaturalSpring,
        Some("tree") => return NaturalTree,
        Some("flowers") => return NaturalFlowers,
        Some("waterhole") => return NaturalWaterhole,
        Some("peak" | "volcano") => return Peak,
        Some("ridge" | "valley") => return NoniconPeak,
        Some("water") => return WaterBody,
        _ => {}
    }
    if matches!(
        f.tag("water"),
        Some("reservoir" | "pond" | "lake" | "stream_pool")
    ) {
        return WaterBody;
    }
    match f.tag("man_made") {
        Some("water_well") => return ManMadeWaterWell,
        Some("cistern") => return ManMadeCistern,
        _ => {}
    }
    let waterway = f.tag("waterway");
    if waterway == Some("waterfall") {
        return Waterfall;
    }
    if f.tag("type") == Some("waterway") {
        return WaterwayRelation;
    }
    if let Some(place) = f.tag("place") {
        return place_category(place);
    }
    match f.tag("tourism") {
        Some("viewpoint") => return Viewpoint,
        Some("camp_site") => return CampSite,
        Some("attraction") => return Attraction,
        Some("artwork") => return Artwork,
        Some("alpine_hut") => return AlpineHut,
        _ => {}
    }
    match f.tag("highway") {
        Some("cycleway") => return HighwayCycleway,
        Some("footway" | "path") => return HighwayFoot,
        Some("track") => return HighwayTrack,
        _ => {}
    }
    if matches!(f.tag("amenity"), Some("place_of_worship" | "monastery")) {
        return match f.tag("religion").unwrap_or("") {
            "jewish" => WorshipJewish,
            "christian" => WorshipChristian,
            "muslim" => WorshipMuslim,
            _ => WorshipOther,
        };
    }
    if f.has("ref:IL:inature") {
        return Inature;
    }
    if historic.is_some() {
        return FallbackHistoric;
    }
    if natural == Some("hot_spring") || waterway.is_some() {
        return FallbackWater;
    }
    Fallback
}

/// The category of a place document: a feature that says what kind of place it is classifies on all of its tags,
/// a boundary only on the kind its label node lends it.
pub fn classify_place(f: &dyn WithTags, place_kind: &str) -> Category {
    if f.has("place") {
        classify(f)
    } else {
        place_category(place_kind)
    }
}

fn place_category(kind: &str) -> Category {
    // Java's isBlank: only whitespace
    if kind.trim().is_empty() {
        return Category::PlaceBlank;
    }
    match kind {
        "city" => Category::PlaceCity,
        "town" => Category::PlaceTown,
        "village" => Category::PlaceVillage,
        "hamlet" => Category::PlaceHamlet,
        _ => Category::PlaceOther,
    }
}

pub fn classify_non_icon(f: &dyn WithTags) -> Option<Category> {
    use Category::*;
    let mut c = None;
    if is_street_highway(f.tag("highway")) {
        c = Some(NoniconStreet);
    }
    if f.has_value("amenity", "place_of_worship") {
        c = Some(NoniconGeneric);
    }
    if f.has_any(
        "tourism",
        &[
            "hotel",
            "hostel",
            "motel",
            "chalet",
            "guest_house",
            "bed_and_breakfast",
            "dormitory",
        ],
    ) {
        c = Some(NoniconBed);
    }
    if f.has("building") && !f.has_any("building", &["no", "none", "No"]) {
        c = Some(NoniconGeneric);
    }
    if f.has_value("amenity", "cafe") {
        c = Some(NoniconCafe);
    }
    if f.has_value("amenity", "restaurant") {
        c = Some(NoniconRestaurant);
    }
    if f.has_value("railway", "station") || f.has_value("aerialway", "station") {
        c = Some(NoniconStation);
    }
    if f.has_value("natural", "ridge") || f.has_value("natural", "valley") {
        c = Some(NoniconPeak);
    }
    if f.has_value("landuse", "recreation_ground") && f.has_value("sport", "mtb") {
        c = Some(NoniconMtb);
    }
    if f.has_value("landuse", "forest") {
        c = Some(NoniconForest);
    }
    if c == Some(NoniconGeneric) && (f.has("wikidata") || f.has("wikipedia")) {
        return Some(NoniconWikipedia);
    }
    c
}
