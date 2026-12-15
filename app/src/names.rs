//! Name tags, numbers in tags, and the prominence a document is ranked by.

use std::sync::LazyLock;

use regex::Regex;

use crate::classifier::Category;
use crate::tags::WithTags;

const ALTERNATIVE_NAME_TAGS: [&str; 5] = [
    "alt_name",
    "loc_name",
    "short_name",
    "old_name",
    "official_name",
];

/// Whether the feature has any name to search on, in the default or a supported language.
pub fn has_searchable_name(f: &dyn WithTags, languages: &[String]) -> bool {
    f.has("name") || languages.iter().any(|l| f.has(&format!("name:{l}")))
}

/// The alternative names of a feature for one language: "default" reads the unsuffixed tags, and each tag may
/// hold several `;`-separated names.
pub fn alternative_names(f: &dyn WithTags, language: &str) -> Vec<String> {
    let suffix = if language == "default" {
        String::new()
    } else {
        format!(":{language}")
    };
    let mut out: Vec<String> = Vec::new();
    for tag in ALTERNATIVE_NAME_TAGS {
        if let Some(value) = f.tag(&format!("{tag}{suffix}")) {
            for name in value.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                if !out.iter().any(|n| n == name) {
                    out.push(name.to_owned());
                }
            }
        }
    }
    out
}

/// The population a `population` tag gives: its first number, with grouping marks dropped, when positive.
pub fn parse_population(raw: Option<&str>) -> Option<i32> {
    static DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-?\d[\d ,.']*").unwrap());
    let m = DIGITS.find(raw?)?;
    let cleaned: String = m
        .as_str()
        .chars()
        .filter(|c| !" ,.'".contains(*c))
        .collect();
    let value: i64 = cleaned.parse().ok()?;
    (value > 0).then(|| value.min(i32::MAX as i64) as i32)
}

/// The elevation an `ele` tag gives in meters, converting feet.
pub fn parse_elevation(raw: Option<&str>) -> Option<f64> {
    static FIRST: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"-?\d[\d ,']*(?:\.\d+)?").unwrap());
    let raw = raw?;
    let m = FIRST.find(raw)?;
    let cleaned: String = m.as_str().chars().filter(|c| !" ,'".contains(*c)).collect();
    let n: f64 = cleaned.parse().ok()?;
    let t = raw.to_lowercase();
    let t = t.trim();
    let feet = t.ends_with("ft") || t.ends_with("feet") || t.ends_with("foot") || t.ends_with('\'');
    Some(if feet { n * 0.3048 } else { n })
}

pub const PROMINENCE_FLOOR: f64 = 0.05;

fn clamp01(v: f64) -> f64 {
    if v.is_nan() || v < 0.0 {
        0.0
    } else if v > 1.0 {
        1.0
    } else {
        v
    }
}

/// `ProminenceCalculator.compute`.
pub fn prominence(
    c: Category,
    ele: f64,
    has_image: bool,
    has_website: bool,
    has_wikidata: bool,
    qrank: i64,
) -> f32 {
    let ele_n = if ele.is_nan() {
        0.0
    } else {
        clamp01(ele.max(0.0).ln_1p() / 8849f64.ln_1p())
    };
    let base = clamp01(c.base_score() + c.elevation_weight() * ele_n);
    let qrank_n = if !has_wikidata || qrank <= 1 {
        0.0
    } else {
        clamp01((qrank as f64).ln() / 3_000_000f64.ln())
    };
    let meta = clamp01(
        0.40 * f64::from(u8::from(has_image))
            + 0.35 * f64::from(u8::from(has_website))
            + 0.25 * f64::from(u8::from(has_wikidata)),
    );
    clamp01(PROMINENCE_FLOOR + 0.45 * base + 0.40 * qrank_n + 0.10 * meta) as f32
}
