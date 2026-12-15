//! The on-disk merge sort of rendered features, as Planetiler's `ExternalMergeSort`: entries are buffered per
//! shard, sorted by key and spilled to a chunk file once a shard's buffer is full, then all chunks are k-way merged.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

/// A buffer of encoded entries: (key, offset, length) into `data`.
#[derive(Default)]
pub struct Buffer {
    pub index: Vec<(u64, u64, u32)>,
    pub data: Vec<u8>,
}

impl Buffer {
    pub fn push(&mut self, key: u64, value: &[u8]) {
        self.index.push((key, self.data.len() as u64, value.len() as u32));
        self.data.extend_from_slice(value);
    }

    pub fn bytes(&self) -> usize {
        self.data.len() + self.index.len() * 20
    }

    /// Sorts by key; equal keys keep the order they were added in.
    pub fn sort(&mut self) {
        self.index.sort_by_key(|e| e.0);
    }
}

/// Writes a sorted buffer as a chunk file: `[key u64][len u32][bytes]` per entry.
pub fn spill(buffer: &Buffer, path: &Path) -> io::Result<u64> {
    let mut out = BufWriter::with_capacity(1 << 20, File::create(path)?);
    let mut written = 0u64;
    for &(key, off, len) in &buffer.index {
        out.write_all(&key.to_le_bytes())?;
        out.write_all(&len.to_le_bytes())?;
        out.write_all(&buffer.data[off as usize..off as usize + len as usize])?;
        written += 12 + u64::from(len);
    }
    out.flush()?;
    Ok(written)
}

pub enum Chunk {
    File { reader: BufReader<File>, path: PathBuf },
    Memory { buffer: Buffer, pos: usize },
}

impl Chunk {
    pub fn open(path: PathBuf) -> io::Result<Chunk> {
        Ok(Chunk::File { reader: BufReader::with_capacity(256 << 10, File::open(&path)?), path })
    }

    fn next(&mut self) -> io::Result<Option<(u64, Vec<u8>)>> {
        match self {
            Chunk::File { reader, .. } => {
                let mut head = [0u8; 12];
                match reader.read_exact(&mut head) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
                    Err(e) => return Err(e),
                }
                let key = u64::from_le_bytes(head[0..8].try_into().expect("8 bytes"));
                let len = u32::from_le_bytes(head[8..12].try_into().expect("4 bytes")) as usize;
                let mut value = vec![0u8; len];
                reader.read_exact(&mut value)?;
                Ok(Some((key, value)))
            }
            Chunk::Memory { buffer, pos } => {
                if *pos >= buffer.index.len() {
                    return Ok(None);
                }
                let (key, off, len) = buffer.index[*pos];
                *pos += 1;
                Ok(Some((key, buffer.data[off as usize..off as usize + len as usize].to_vec())))
            }
        }
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        if let Chunk::File { path, .. } = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Merges sorted chunks into one sorted stream; ties go to the lower chunk index, so the order is deterministic.
pub struct Merger {
    chunks: Vec<Chunk>,
    heads: Vec<Option<Vec<u8>>>,
    heap: BinaryHeap<Reverse<(u64, usize)>>,
}

impl Merger {
    pub fn new(mut chunks: Vec<Chunk>) -> io::Result<Merger> {
        let mut heads = Vec::with_capacity(chunks.len());
        let mut heap = BinaryHeap::with_capacity(chunks.len());
        for (i, chunk) in chunks.iter_mut().enumerate() {
            match chunk.next()? {
                Some((key, value)) => {
                    heap.push(Reverse((key, i)));
                    heads.push(Some(value));
                }
                None => heads.push(None),
            }
        }
        Ok(Merger { chunks, heads, heap })
    }

    pub fn next(&mut self) -> io::Result<Option<(u64, Vec<u8>)>> {
        let Some(Reverse((key, i))) = self.heap.pop() else {
            return Ok(None);
        };
        let value = self.heads[i].take().expect("head of a chunk in the heap");
        if let Some((next_key, next_value)) = self.chunks[i].next()? {
            self.heap.push(Reverse((next_key, i)));
            self.heads[i] = Some(next_value);
        }
        Ok(Some((key, value)))
    }
}
