//! `QRankLookup`: Wikidata pageview ranks, by Q-id.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::Instant;

use ahash::RandomState;
use anyhow::{Context, bail};
use flate2::read::MultiGzDecoder;

pub struct QRank(HashMap<u64, u32, RandomState>);

impl QRank {
    pub fn empty() -> Self {
        log::info!(
            "QRankLookup: no QRank file configured — running with an empty lookup (lookups return 0)"
        );
        Self(HashMap::default())
    }

    /// Loads a gzipped `Entity,QRank` CSV, skipping rows that are not a Q-id and a number.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let start = Instant::now();
        let reader = BufReader::with_capacity(
            1 << 16,
            MultiGzDecoder::new(File::open(path).with_context(|| format!("{}", path.display()))?),
        );
        let mut map = HashMap::with_capacity_and_hasher(30_000_000, RandomState::new());
        for line in reader.lines().skip(1) {
            let line =
                line.with_context(|| format!("QRankLookup: failed to read {}", path.display()))?;
            let mut cols = line.split(',');
            let (Some(entity), Some(rank)) = (cols.next(), cols.next()) else {
                continue;
            };
            let Some(qid) = entity.strip_prefix('Q').and_then(|q| q.parse::<u64>().ok()) else {
                continue;
            };
            let Ok(rank) = rank.trim().parse::<i32>() else {
                continue;
            };
            map.insert(qid, rank as u32);
        }
        if map.is_empty() {
            bail!(
                "QRankLookup: {} yielded 0 usable rows; fix --qrank-path or omit it",
                path.display()
            );
        }
        log::info!(
            "QRankLookup: loaded {} rows from {} in {:?}",
            map.len(),
            path.display(),
            start.elapsed()
        );
        Ok(Self(map))
    }

    /// The QRank of a `wikidata` tag's first Q-id, or 0.
    pub fn qrank_for(&self, wikidata: Option<&str>) -> i64 {
        let Some(w) = wikidata.and_then(|w| w.strip_prefix('Q')) else {
            return 0;
        };
        let end = w.find(';').unwrap_or(w.len());
        w[..end]
            .parse::<u64>()
            .ok()
            .and_then(|q| self.0.get(&q))
            .map_or(0, |&r| i64::from(r as i32))
    }
}
