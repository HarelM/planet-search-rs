//! A PMTiles v3 writer, as Planetiler's `WriteablePmtiles`: tile data first, after a 16 KiB section that later
//! holds the header and root directory, then the metadata and leaf directories.

use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use flate2::Compression;
use flate2::write::GzEncoder;

const INIT_SECTION: u64 = 16384;
pub const HEADER_LEN: usize = 127;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub tile_id: u64,
    pub offset: u64,
    pub length: u32,
    pub run_length: u32,
}

pub fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut e = GzEncoder::new(Vec::with_capacity(bytes.len() / 2 + 64), Compression::default());
    e.write_all(bytes).expect("writing to memory");
    e.finish().expect("writing to memory")
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// `Pmtiles.directoryToBytes`.
pub fn directory_to_bytes(entries: &[Entry]) -> Vec<u8> {
    let mut dir = Vec::new();
    put_varint(&mut dir, entries.len() as u64);
    let mut last_id = 0;
    for e in entries {
        put_varint(&mut dir, e.tile_id - last_id);
        last_id = e.tile_id;
    }
    for e in entries {
        put_varint(&mut dir, u64::from(e.run_length));
    }
    for e in entries {
        put_varint(&mut dir, u64::from(e.length));
    }
    let mut last: Option<&Entry> = None;
    for e in entries {
        if let Some(l) = last
            && e.offset == l.offset + u64::from(l.length)
        {
            put_varint(&mut dir, 0);
        } else {
            put_varint(&mut dir, e.offset + 1);
        }
        last = Some(e);
    }
    dir
}

/// The header fields Planetiler fills in from the tileset metadata.
pub struct HeaderInfo {
    pub min_zoom: u8,
    pub max_zoom: u8,
    pub bounds: [f64; 4],
    pub center_zoom: u8,
    pub center: [f64; 2],
}

pub struct PmtilesWriter {
    out: BufWriter<File>,
    entries: Vec<Entry>,
    hash_to_offset: std::collections::HashMap<u64, u64>,
    current_offset: u64,
    num_unhashed: u64,
    num_addressed: u64,
    clustered: bool,
}

impl PmtilesWriter {
    pub fn create(path: &Path) -> io::Result<Self> {
        let mut out = BufWriter::with_capacity(4 << 20, File::create(path)?);
        out.write_all(&vec![0u8; INIT_SECTION as usize])?;
        Ok(PmtilesWriter {
            out,
            entries: Vec::new(),
            hash_to_offset: std::collections::HashMap::new(),
            current_offset: 0,
            num_unhashed: 0,
            num_addressed: 0,
            clustered: true,
        })
    }

    /// `DeduplicatingTileWriter.write`: a tile with a hash whose content was written before only points at it, and
    /// extends the run of the previous entry when it is the next tile with the same content.
    pub fn write(&mut self, tile_id: u64, data: &[u8], hash: Option<u64>) -> io::Result<()> {
        self.num_addressed += 1;
        if let Some(last) = self.entries.last()
            && tile_id < last.tile_id
        {
            self.clustered = false;
        }
        let (offset, write_data) = match hash {
            Some(h) => match self.hash_to_offset.get(&h) {
                Some(&offset) => {
                    if let Some(last) = self.entries.last_mut()
                        && last.tile_id + u64::from(last.run_length) == tile_id
                        && last.offset == offset
                    {
                        last.run_length += 1;
                        return Ok(());
                    }
                    (offset, false)
                }
                None => {
                    self.hash_to_offset.insert(h, self.current_offset);
                    (self.current_offset, true)
                }
            },
            None => {
                self.num_unhashed += 1;
                (self.current_offset, true)
            }
        };
        self.entries.push(Entry { tile_id, offset, length: data.len() as u32, run_length: 1 });
        if write_data {
            self.out.write_all(data)?;
            self.current_offset += data.len() as u64;
        }
        Ok(())
    }

    fn make_directories(entries: &[Entry]) -> (Vec<u8>, Vec<u8>) {
        if entries.len() < 16384 {
            let root = gzip(&directory_to_bytes(entries));
            if root.len() < INIT_SECTION as usize - HEADER_LEN {
                return (root, Vec::new());
            }
        }
        let mut leaf_size = ((entries.len() as f64 / 3500.0) as usize).max(4096);
        loop {
            let mut root_entries = Vec::new();
            let mut leaves = Vec::new();
            for chunk in entries.chunks(leaf_size) {
                let leaf = gzip(&directory_to_bytes(chunk));
                root_entries.push(Entry { tile_id: chunk[0].tile_id, offset: leaves.len() as u64, length: leaf.len() as u32, run_length: 0 });
                leaves.extend_from_slice(&leaf);
            }
            let root = gzip(&directory_to_bytes(&root_entries));
            if root.len() < INIT_SECTION as usize - HEADER_LEN {
                return (root, leaves);
            }
            leaf_size = (leaf_size as f64 * 1.2) as usize;
        }
    }

    pub fn num_entries(&self) -> usize {
        self.entries.len()
    }

    pub fn num_contents(&self) -> u64 {
        self.hash_to_offset.len() as u64 + self.num_unhashed
    }

    /// Writes the metadata, the directories and the header; returns the file size.
    pub fn finish(mut self, metadata_json: &[u8], info: &HeaderInfo) -> io::Result<u64> {
        if !self.clustered {
            self.entries.sort_by_key(|e| e.tile_id);
        }
        let (root, leaves) = Self::make_directories(&self.entries);
        let json = gzip(metadata_json);
        self.out.write_all(&json)?;
        self.out.write_all(&leaves)?;
        let e7 = |v: f64| (v * 10_000_000.0) as i32;
        let mut h = Vec::with_capacity(HEADER_LEN);
        h.extend_from_slice(b"PMTiles");
        h.push(3);
        let le = |h: &mut Vec<u8>, v: u64| h.extend_from_slice(&v.to_le_bytes());
        le(&mut h, HEADER_LEN as u64);
        le(&mut h, root.len() as u64);
        le(&mut h, INIT_SECTION + self.current_offset);
        le(&mut h, json.len() as u64);
        le(&mut h, INIT_SECTION + self.current_offset + json.len() as u64);
        le(&mut h, leaves.len() as u64);
        le(&mut h, INIT_SECTION);
        le(&mut h, self.current_offset);
        le(&mut h, self.num_addressed);
        le(&mut h, self.entries.len() as u64);
        le(&mut h, self.hash_to_offset.len() as u64 + self.num_unhashed);
        h.push(u8::from(self.clustered));
        h.push(2); // internal compression: gzip
        h.push(2); // tile compression: gzip
        h.push(1); // tile type: mvt
        h.push(info.min_zoom);
        h.push(info.max_zoom);
        for v in [info.bounds[0], info.bounds[1], info.bounds[2], info.bounds[3]] {
            h.extend_from_slice(&e7(v).to_le_bytes());
        }
        h.push(info.center_zoom);
        h.extend_from_slice(&e7(info.center[0]).to_le_bytes());
        h.extend_from_slice(&e7(info.center[1]).to_le_bytes());
        debug_assert_eq!(h.len(), HEADER_LEN);
        let mut file = self.out.into_inner().map_err(|e| e.into_error())?;
        let size = file.seek(SeekFrom::End(0))?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&h)?;
        file.write_all(&root)?;
        file.flush()?;
        Ok(size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn header_round_trip() {
        let dir = std::env::temp_dir().join(format!("tiles-pmtiles-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.pmtiles");
        let mut w = PmtilesWriter::create(&path).unwrap();
        w.write(1, b"aaaa", None).unwrap();
        w.write(2, b"bb", Some(7)).unwrap();
        w.write(3, b"bb", Some(7)).unwrap(); // same content, next id: extends the run
        w.write(4, b"cc", None).unwrap();
        let info = HeaderInfo { min_zoom: 0, max_zoom: 14, bounds: [-10.0, -5.0, 10.0, 5.0], center_zoom: 3, center: [0.0, 0.0] };
        w.finish(b"{}", &info).unwrap();
        let mut bytes = Vec::new();
        File::open(&path).unwrap().read_to_end(&mut bytes).unwrap();
        assert_eq!(&bytes[0..7], b"PMTiles");
        assert_eq!(bytes[7], 3);
        let u = |o: usize| u64::from_le_bytes(bytes[o..o + 8].try_into().unwrap());
        assert_eq!(u(8), 127); // root dir offset
        assert_eq!(u(56), INIT_SECTION); // tile data offset
        assert_eq!(u(64), 8); // tile data length: aaaa + bb + cc
        assert_eq!(u(72), 4); // addressed tiles
        assert_eq!(u(80), 3); // entries: 1, 2 (run of 2), 4
        assert_eq!(u(88), 3); // contents
        assert_eq!(bytes[96], 1); // clustered
        assert_eq!(&bytes[16384..16392], b"aaaabbcc");
        let min_lon = i32::from_le_bytes(bytes[102..106].try_into().unwrap());
        assert_eq!(min_lon, -100_000_000);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn directory_encoding() {
        let entries = [
            Entry { tile_id: 5, offset: 0, length: 10, run_length: 1 },
            Entry { tile_id: 6, offset: 10, length: 3, run_length: 2 },
        ];
        assert_eq!(directory_to_bytes(&entries), vec![2, 5, 1, 1, 2, 10, 3, 1, 0]);
    }
}
