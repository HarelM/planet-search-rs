//! Tile ids as Planetiler's `TileCoord.hilbertEncoded` and `util/Hilbert` compute them, which are also the
//! PMTiles v3 tile ids.

const MAX_MAXZOOM: u32 = 15;

/// The index of the first tile of each zoom level.
fn start_index_for_zoom(z: u32) -> u32 {
    let mut idx = 0u32;
    for zz in 0..z {
        idx += (1u32 << zz) * (1u32 << zz);
    }
    idx
}

fn zoom_for_index(idx: u32) -> u32 {
    (0..=MAX_MAXZOOM).rev().find(|&z| start_index_for_zoom(z) <= idx).expect("index below zoom 0")
}

fn deinterleave(mut tx: u32) -> u32 {
    tx &= 0x5555_5555;
    tx = (tx | (tx >> 1)) & 0x3333_3333;
    tx = (tx | (tx >> 2)) & 0x0F0F_0F0F;
    tx = (tx | (tx >> 4)) & 0x00FF_00FF;
    tx = (tx | (tx >> 8)) & 0x0000_FFFF;
    tx
}

fn interleave(mut tx: u32) -> u32 {
    tx = (tx | (tx << 8)) & 0x00FF_00FF;
    tx = (tx | (tx << 4)) & 0x0F0F_0F0F;
    tx = (tx | (tx << 2)) & 0x3333_3333;
    tx = (tx | (tx << 1)) & 0x5555_5555;
    tx
}

fn prefix_scan(mut tx: u32) -> u32 {
    tx ^= tx >> 8;
    tx ^= tx >> 4;
    tx ^= tx >> 2;
    tx ^= tx >> 1;
    tx
}

/// `Hilbert.hilbertXYToIndex`: the position of (x, y) along the Hilbert curve of a `level`-bit square.
pub fn hilbert_xy_to_index(level: u32, x: u32, y: u32) -> u32 {
    let x = x << (16 - level);
    let y = y << (16 - level);
    let a1 = x ^ y;
    let b1 = 0xFFFF ^ a1;
    let c1 = 0xFFFF ^ (x | y);
    let d1 = x & (y ^ 0xFFFF);
    let mut ha = a1 | (b1 >> 1);
    let mut hb = (a1 >> 1) ^ a1;
    let mut hc = ((c1 >> 1) ^ (b1 & (d1 >> 1))) ^ c1;
    let mut hd = ((a1 & (c1 >> 1)) ^ (d1 >> 1)) ^ d1;
    let (a2, b2, c2, d2) = (ha, hb, hc, hd);
    ha = (a2 & (a2 >> 2)) ^ (b2 & (b2 >> 2));
    hb = (a2 & (b2 >> 2)) ^ (b2 & ((a2 ^ b2) >> 2));
    hc ^= (a2 & (c2 >> 2)) ^ (b2 & (d2 >> 2));
    hd ^= (b2 & (c2 >> 2)) ^ ((a2 ^ b2) & (d2 >> 2));
    let (a3, b3, c3, d3) = (ha, hb, hc, hd);
    ha = (a3 & (a3 >> 4)) ^ (b3 & (b3 >> 4));
    hb = (a3 & (b3 >> 4)) ^ (b3 & ((a3 ^ b3) >> 4));
    hc ^= (a3 & (c3 >> 4)) ^ (b3 & (d3 >> 4));
    hd ^= (b3 & (c3 >> 4)) ^ ((a3 ^ b3) & (d3 >> 4));
    let (a4, b4, c4, d4) = (ha, hb, hc, hd);
    hc ^= (a4 & (c4 >> 8)) ^ (b4 & (d4 >> 8));
    hd ^= (b4 & (c4 >> 8)) ^ ((a4 ^ b4) & (d4 >> 8));
    let a = hc ^ (hc >> 1);
    let b = hd ^ (hd >> 1);
    let i0 = x ^ y;
    let i1 = b | (0xFFFF ^ (i0 | a));
    let v = (interleave(i1) << 1) | interleave(i0);
    if level == 0 { 0 } else { v >> (32 - 2 * level) }
}

/// `Hilbert.hilbertPositionToXY`.
pub fn hilbert_position_to_xy(level: u32, pos: u32) -> (u32, u32) {
    if level == 0 {
        return (0, 0);
    }
    let pos = pos << (32 - 2 * level);
    let i0 = deinterleave(pos);
    let i1 = deinterleave(pos >> 1);
    let t0 = (i0 | i1) ^ 0xFFFF;
    let t1 = i0 & i1;
    let prefix_t0 = prefix_scan(t0);
    let prefix_t1 = prefix_scan(t1);
    let a = ((i0 ^ 0xFFFF) & prefix_t1) | (i0 & prefix_t0);
    ((a ^ i1) >> (16 - level), (a ^ i0 ^ i1) >> (16 - level))
}

/// The PMTiles / Planetiler hilbert tile id of (z, x, y).
pub fn tile_id(z: u32, x: u32, y: u32) -> u32 {
    start_index_for_zoom(z) + hilbert_xy_to_index(z, x, y)
}

/// The (z, x, y) of a hilbert tile id.
pub fn tile_coord(id: u32) -> (u32, u32, u32) {
    let z = zoom_for_index(id);
    let (x, y) = hilbert_position_to_xy(z, id - start_index_for_zoom(z));
    (z, x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_pmtiles_ids() {
        // values from the PMTiles v3 spec test suite
        assert_eq!(tile_id(0, 0, 0), 0);
        assert_eq!(tile_id(1, 0, 0), 1);
        assert_eq!(tile_id(1, 0, 1), 2);
        assert_eq!(tile_id(1, 1, 1), 3);
        assert_eq!(tile_id(1, 1, 0), 4);
        assert_eq!(tile_id(2, 0, 0), 5);
        assert_eq!(tile_id(3, 0, 0), 21);
        assert_eq!(tile_id(12, 3423, 1763), 19078479);
    }

    #[test]
    fn round_trips() {
        for &(z, x, y) in &[(0, 0, 0), (7, 70, 50), (14, 9000, 6000), (14, 16383, 0), (10, 5, 1023)] {
            assert_eq!(tile_coord(tile_id(z, x, y)), (z, x, y));
        }
    }
}
