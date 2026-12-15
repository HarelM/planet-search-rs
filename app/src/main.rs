//! planet-search in Rust: points of interest tiles and a search index from an OSM extract, as the Java build
//! makes them.

mod classifier;
mod container;
mod documents;
mod es;
mod feature;
mod geom;
mod names;
mod osm;
mod place;
mod profile;
mod qrank;
mod street;
mod tags;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use clap::Parser;
use tiles::{AttrValue, TileConfig, TileFeature, TileWriter};

use crate::documents::DocumentFactory;
use crate::es::{BulkIndexer, Es};
use crate::feature::Feature;
use crate::geom::{Geom, Poly};
use crate::profile::{Context, Profile, RELATION_DOC_ID_PREFIX, ROUTES_LAYER};
use crate::qrank::QRank;
use crate::street::StreetIndex;
use crate::tags::Tags;

#[derive(Parser)]
struct Args {
    /// The Geofabrik area, which names the input under data/sources.
    #[arg(long, default_value = "israel-and-palestine")]
    area: String,
    #[arg(long = "osm_path", alias = "osm-path")]
    osm_path: Option<PathBuf>,
    #[arg(long = "es-address", default_value = "http://localhost:9200")]
    es_address: String,
    #[arg(long = "es-points-index-alias", default_value = "points")]
    points_alias: String,
    #[arg(long = "es-bbox-index-alias", default_value = "bbox")]
    bbox_alias: String,
    #[arg(long, default_value = "en,he,ru,ar,es,de")]
    languages: String,
    #[arg(long = "external-file-path", default_value = "")]
    external_file_path: String,
    #[arg(long = "skip-tiles", default_value_t = false)]
    skip_tiles: bool,
    #[arg(long = "qrank-path", default_value = "")]
    qrank_path: String,
    #[arg(long = "update-templates-only", default_value_t = false)]
    update_templates_only: bool,
    #[arg(long, default_value = "data/tmp")]
    tmpdir: PathBuf,
    #[arg(long, default_value = "data/target/global_points.pmtiles")]
    output: PathBuf,
    #[arg(long)]
    threads: Option<usize>,
}

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();
    let languages: Vec<String> = args.languages.split(',').map(str::to_owned).collect();
    let es = Es::new(&args.es_address);
    if args.update_templates_only {
        es.register_templates(&es::all_languages(&languages))?;
        log::info!(
            "Updated the search templates of {}, the indices were left as they are",
            args.es_address
        );
        return Ok(());
    }
    if args.skip_tiles {
        log::warn!(
            "skip-tiles=true: collapsing tile output to z0; the .pmtiles archive will be a stub"
        );
    }
    let start = Instant::now();
    let threads = args
        .threads
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
    let osm_path = args
        .osm_path
        .clone()
        .unwrap_or_else(|| PathBuf::from(format!("data/sources/{}.osm.pbf", args.area)));
    std::fs::create_dir_all(&args.tmpdir)?;

    let qrank = if args.qrank_path.is_empty() {
        QRank::empty()
    } else {
        QRank::load(args.qrank_path.as_ref())?
    };
    let containers = Arc::new(es.load_containers(&args.bbox_alias)?);
    let points_index: Arc<str> = es
        .create_points_index(&args.points_alias, &languages)?
        .into();
    let bbox_index: Arc<str> = es.create_bbox_index(&args.bbox_alias, &languages)?.into();
    let ctx = Arc::new(Context {
        documents: DocumentFactory {
            languages: languages.clone(),
            qrank,
            containers: containers.clone(),
        },
        languages: languages.clone(),
        bulk: BulkIndexer::new(es.clone()),
        points_index,
        bbox_index,
        streets: StreetIndex::new(osm_path.clone()),
        containers,
    });
    let profile = Profile::new(ctx.clone());

    let header_bbox = osmflow::PbfReader::open(&osm_path)?.header().bbox.map(|b| {
        [
            b.left as f64 * 1e-9,
            b.bottom as f64 * 1e-9,
            b.right as f64 * 1e-9,
            b.top as f64 * 1e-9,
        ]
    });
    let mut config = TileConfig::new(args.tmpdir.join("tiles"), threads);
    config.min_zoom = 0;
    config.max_zoom = if args.skip_tiles { 0 } else { 14 };
    config.bounds = header_bbox;
    config.name = "Trails POIs overlay".into();
    config.description = "Overlay for walking and bicycle routes".into();
    config.attribution = r#"<a href="https://www.openstreetmap.org/copyright" target="_blank">&copy; OpenStreetMap contributors</a>"#.into();
    config.overlay = true;
    let writer = TileWriter::new(config)?;

    let passes = osm::run(&osm_path, &args.tmpdir, &profile, &|features| {
        features.into_iter().for_each(|f| writer.add(f))
    })?;
    if !args.external_file_path.is_empty() {
        external(&args.external_file_path, &profile, &writer)?;
    }

    let t_tiles = Instant::now();
    let tile_stats = {
        let lengths = profile.route_relation_lengths.clone();
        let post_process = move |layer: &str, _zoom: u8, items: Vec<TileFeature>| -> Vec<TileFeature> {
            if layer != ROUTES_LAYER {
                return items;
            }
            let mut merged = tiles::merge_line_strings(items, 0.0, 0.1, 4.0);
            for f in &mut merged {
                let relation = match f.attr("poiId") {
                    Some(AttrValue::Str(id)) => id
                        .strip_prefix(RELATION_DOC_ID_PREFIX)
                        .and_then(|r| r.parse::<i64>().ok()),
                    _ => None,
                };
                if let Some(rel) = relation {
                    f.set_attr(
                        "poiLength",
                        lengths.get(&rel).map(|l| AttrValue::Double(*l)),
                    );
                }
            }
            merged
        };
        writer.finish(&args.output, &post_process)?
    };
    let tiles_secs = t_tiles.elapsed().as_secs_f64();
    log::info!("tiles: {tiles_secs:.1}s, {tile_stats:?}");

    let t_final = Instant::now();
    log::info!(
        "Finalizing the run: writing remaining docs, registering templates and switching indexes"
    );
    ctx.streets
        .flush(&ctx.documents, &ctx.bulk, &ctx.points_index)?;
    drop(profile);
    let mut ctx = Arc::into_inner(ctx).expect("the profile is done with the context");
    ctx.bulk.close();
    es.refresh(&[&ctx.points_index, &ctx.bbox_index])?;
    es.register_templates(&es::all_languages(&languages))?;
    es.switch_alias(&args.points_alias, &ctx.points_index)?;
    es.switch_alias(&args.bbox_alias, &ctx.bbox_index)?;
    log::info!(
        "timings: pass1 {:.1}s, nodes {:.1}s, pass2 {:.1}s, tiles {tiles_secs:.1}s, finalize {:.1}s, total {:.1}s",
        passes.pass1,
        passes.nodes,
        passes.pass2,
        t_final.elapsed().as_secs_f64(),
        start.elapsed().as_secs_f64()
    );
    Ok(())
}

/// The external GeoJSON source, after the OSM input as Planetiler reads its sources in order, each feature with
/// its index in the file as its id.
fn external(path: &str, profile: &Profile, writer: &TileWriter) -> anyhow::Result<()> {
    let json: serde_json::Value =
        serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(path)?))?;
    let to_world = |v: &serde_json::Value| -> Option<(f64, f64)> {
        Some(geom::quantized_world(
            v.get(0)?.as_f64()?,
            v.get(1)?.as_f64()?,
        ))
    };
    let line = |v: &serde_json::Value| -> Option<Vec<(f64, f64)>> {
        v.as_array()?.iter().map(to_world).collect()
    };
    let poly = |v: &serde_json::Value| -> Option<Poly> {
        let rings: Vec<Vec<(f64, f64)>> = v.as_array()?.iter().map(line).collect::<Option<_>>()?;
        let mut it = rings.into_iter();
        Some(Poly {
            exterior: it.next()?,
            holes: it.collect(),
        })
    };
    for (id, f) in json["features"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let g = &f["geometry"];
        let c = &g["coordinates"];
        let world = match g["type"].as_str() {
            Some("Point") => to_world(c).map(Geom::Point),
            Some("LineString") => line(c).map(Geom::Line),
            Some("MultiLineString") => c
                .as_array()
                .and_then(|ls| ls.iter().map(line).collect::<Option<_>>())
                .map(Geom::MultiLine),
            Some("Polygon") => poly(c).map(Geom::Polygon),
            Some("MultiPolygon") => c
                .as_array()
                .and_then(|ps| ps.iter().map(poly).collect::<Option<_>>())
                .map(Geom::MultiPolygon),
            _ => None,
        };
        let Some(world) = world else { continue };
        let props: Vec<(String, String)> = f["properties"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| {
                (
                    k.clone(),
                    v.as_str().map_or_else(|| v.to_string(), str::to_owned),
                )
            })
            .collect();
        let tags = Tags(
            props
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect(),
        );
        let mut out = Vec::new();
        if profile
            .process_feature(&Feature::external(id as i64, tags, world), &mut out)
            .is_ok()
        {
            out.into_iter().for_each(|t| writer.add(t));
        }
    }
    Ok(())
}
