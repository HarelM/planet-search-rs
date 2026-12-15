//! A feature's tags, read the way Planetiler's `WithTags` reads them.

use std::sync::LazyLock;

use regex::Regex;

/// Tags in file order. A key given twice keeps its last value, as Planetiler's map does.
#[derive(Clone, Debug, Default)]
pub struct Tags<S = String>(pub Vec<(S, S)>);

pub type BorrowedTags<'a> = Tags<&'a str>;

/// Reading tags, for borrowed and owned tags alike.
pub trait WithTags {
    fn tag(&self, key: &str) -> Option<&str>;
    fn each(&self) -> Box<dyn Iterator<Item = (&str, &str)> + '_>;

    fn has(&self, key: &str) -> bool {
        self.tag(key).is_some()
    }

    fn has_value(&self, key: &str, value: &str) -> bool {
        self.tag(key) == Some(value)
    }

    fn has_any(&self, key: &str, values: &[&str]) -> bool {
        self.tag(key).is_some_and(|v| values.contains(&v))
    }

    fn string(&self, key: &str) -> Option<String> {
        self.tag(key).map(str::to_owned)
    }

    /// `WithTags.getLong`: a plain integer, or else the number a lenient parse finds at its start, or 0.
    fn long(&self, key: &str) -> i64 {
        self.tag(key).map_or(0, parse_long)
    }
}

impl<S: AsRef<str>> WithTags for Tags<S> {
    fn tag(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .rev()
            .find(|(k, _)| k.as_ref() == key)
            .map(|(_, v)| v.as_ref())
    }

    fn each(&self) -> Box<dyn Iterator<Item = (&str, &str)> + '_> {
        Box::new(self.0.iter().map(|(k, v)| (k.as_ref(), v.as_ref())))
    }
}

impl BorrowedTags<'_> {
    pub fn to_owned_tags(&self) -> Tags {
        Tags(
            self.0
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        )
    }
}

/// `Parse.parseLong`: Java's `Long.parseLong`, then a `DecimalFormat` parse of the leading number, grouping
/// commas and a fraction included, truncated toward zero.
pub fn parse_long(s: &str) -> i64 {
    if let Ok(v) = s.parse::<i64>() {
        return v;
    }
    static LEADING: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^-?[0-9][0-9,]*(\.[0-9]*)?").unwrap());
    LEADING.find(s).map_or(0, |m| {
        m.as_str()
            .replace(',', "")
            .parse::<f64>()
            .map_or(0, |f| f as i64)
    })
}
