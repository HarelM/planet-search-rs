# planet-search-rs

An experimental Rust port of [planet-search](https://github.com/IsraelHikingMap/planet-search), built on
[osmflow](https://github.com/nyurik/osmflow), to compare its speed and memory use with the Java version on
[Planetiler](https://github.com/onthegomap/planetiler).

It reads an OSM PBF file and produces the same outputs as the Java version: the points and bbox
Elasticsearch indexes (with merged street documents) and a `global_points` PMTiles archive.

## Build and run

```sh
cargo build --release
./target/release/planet-search \
  --osm_path=north-america.osm.pbf \
  --es-address=http://localhost:9200 \
  --es-points-index-alias=points \
  --es-bbox-index-alias=bbox \
  --tmpdir=tmp \
  --output=global_points.pmtiles
```

Containers for the points are loaded from the existing bbox alias, as in the Java version, so run it
twice on a fresh Elasticsearch to get container names.

## North America, on a 12-core, 32 GB Mac (Elasticsearch 7.17 in Docker)

| | Rust | Java (Planetiler 0.12 snapshot, with fixes) |
|---|---|---|
| total | 11.2 min | 22.2 min |
| peak RSS | 11.3 GB | 12.4 GB |
