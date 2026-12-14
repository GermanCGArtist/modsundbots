//! On-disk G-buffer cache (DESIGN.md 5.2): one compressed file per region.
//!
//! A cache file is only used if both the key (jar + extraction version) and the stamp of
//! the source region file (mtime and size) match. Changing the style or the render
//! scale therefore skips decoding entirely.

use crate::{Gbuffer, CELLS};
use claudius_core::RegionPos;
use std::path::Path;

const MAGIC: &[u8; 4] = b"CLGB";
const FORMAT: u32 = 4;
/// File wrapper: `CLZ4`, the uncompressed length (u32 LE), then one LZ4 block. LZ4 reads back
/// several times faster than the zlib files of earlier versions, which dominated warm renders.
const FILE_MAGIC: &[u8; 4] = b"CLZ4";
/// A G-buffer is about 3.4 MB; anything far above this is a damaged file.
const MAX_RAW: usize = 64 << 20;

fn put_u16s(out: &mut Vec<u8>, v: &[u16]) {
    for x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
}

fn put_i16s(out: &mut Vec<u8>, v: &[i16]) {
    for x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
}

/// Serialise (uncompressed).
pub fn encode(g: &Gbuffer, key: u64, stamp: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(CELLS * 9 + 1024);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&FORMAT.to_le_bytes());
    out.extend_from_slice(&key.to_le_bytes());
    out.extend_from_slice(&stamp.to_le_bytes());
    out.extend_from_slice(&g.region.x.to_le_bytes());
    out.extend_from_slice(&g.region.z.to_le_bytes());
    for v in [g.chunks, g.seen, g.errors, g.names.len() as u32] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    for n in &g.names {
        out.extend_from_slice(&(n.len() as u32).to_le_bytes());
        out.extend_from_slice(n.as_bytes());
    }
    put_u16s(&mut out, &g.block);
    put_u16s(&mut out, &g.floor_block);
    put_i16s(&mut out, &g.height);
    put_i16s(&mut out, &g.floor_height);
    out.extend_from_slice(&g.water_depth);
    put_u16s(&mut out, &g.biome);
    out.extend_from_slice(&g.sky_light);
    out.extend_from_slice(&g.block_light);
    put_u16s(&mut out, &g.overlay);
    put_u16s(&mut out, &g.under);
    put_u16s(&mut out, &g.wet_floor);
    out.extend_from_slice(&g.wet_depth);
    out
}

struct Cur<'a>(&'a [u8]);

impl<'a> Cur<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn i32(&mut self) -> Option<i32> {
        Some(self.u32()? as i32)
    }
    fn u16s(&mut self, n: usize) -> Option<Vec<u16>> {
        Some(
            self.take(n * 2)?
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect(),
        )
    }
    fn i16s(&mut self, n: usize) -> Option<Vec<i16>> {
        Some(
            self.take(n * 2)?
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| i16::from_le_bytes(*c))
                .collect(),
        )
    }
}

/// Parse; `None` if the data is damaged or was written for another key/stamp/format.
pub fn decode(bytes: &[u8], key: u64, stamp: u64) -> Option<Gbuffer> {
    let mut c = Cur(bytes);
    if c.take(4)? != MAGIC || c.u32()? != FORMAT || c.u64()? != key || c.u64()? != stamp {
        return None;
    }
    let region = RegionPos {
        x: c.i32()?,
        z: c.i32()?,
    };
    let chunks = c.u32()?;
    let seen = c.u32()?;
    let errors = c.u32()?;
    let n_names = c.u32()? as usize;
    let mut names = Vec::with_capacity(n_names.min(70_000));
    for _ in 0..n_names {
        let len = c.u32()? as usize;
        names.push(String::from_utf8(c.take(len)?.to_vec()).ok()?);
    }
    let block = c.u16s(CELLS)?;
    let floor_block = c.u16s(CELLS)?;
    let height = c.i16s(CELLS)?;
    let floor_height = c.i16s(CELLS)?;
    let water_depth = c.take(CELLS)?.to_vec();
    let biome = c.u16s(CELLS)?;
    let sky_light = c.take(CELLS)?.to_vec();
    let block_light = c.take(CELLS)?.to_vec();
    let overlay = c.u16s(CELLS)?;
    let under = c.u16s(CELLS)?;
    let wet_floor = c.u16s(CELLS)?;
    let wet_depth = c.take(CELLS)?.to_vec();
    if block
        .iter()
        .chain(&floor_block)
        .chain(&overlay)
        .chain(&under)
        .chain(&wet_floor)
        .any(|&b| b as usize >= names.len())
    {
        return None;
    }
    Some(Gbuffer {
        region,
        names,
        block,
        floor_block,
        height,
        floor_height,
        water_depth,
        biome,
        sky_light,
        block_light,
        overlay,
        under,
        wet_floor,
        wet_depth,
        chunks,
        seen,
        errors,
    })
}

/// Wrap serialised bytes in the file format.
fn pack(raw: &[u8]) -> Vec<u8> {
    let body = lz4_flex::block::compress(raw);
    let mut out = Vec::with_capacity(body.len() + 8);
    out.extend_from_slice(FILE_MAGIC);
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

/// Inverse of [`pack`]; `None` for other formats (old zlib caches) and damaged files.
fn unpack(file: &[u8]) -> Option<Vec<u8>> {
    if file.len() < 8 || &file[..4] != FILE_MAGIC {
        return None;
    }
    let n = u32::from_le_bytes(file[4..8].try_into().ok()?) as usize;
    if n > MAX_RAW {
        return None;
    }
    lz4_flex::block::decompress(&file[8..], n).ok()
}

pub fn write(path: &Path, g: &Gbuffer, key: u64, stamp: u64) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Write to a temp name first so a crash never leaves a half-written cache file.
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, pack(&encode(g, key, stamp)))?;
    std::fs::rename(tmp, path)
}

pub fn read(path: &Path, key: u64, stamp: u64) -> Option<Gbuffer> {
    let raw = unpack(&std::fs::read(path).ok()?)?;
    decode(&raw, key, stamp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Gbuffer {
        let mut g = Gbuffer::new(RegionPos { x: -3, z: 7 });
        g.names.push("minecraft:stone".into());
        g.block[10] = 1;
        g.floor_block[10] = 1;
        g.height[10] = -12;
        g.floor_height[10] = -40;
        g.water_depth[10] = 28;
        g.biome[10] = 5;
        g.sky_light[10] = 15;
        g.block_light[10] = 7;
        g.chunks = 3;
        g.seen = 4;
        g
    }

    #[test]
    fn roundtrip_and_invalidation() {
        let g = sample();
        let bytes = encode(&g, 11, 22);
        let h = decode(&bytes, 11, 22).unwrap();
        assert_eq!(h.region, g.region);
        assert_eq!(h.names, g.names);
        assert_eq!(h.height[10], -12);
        assert_eq!(h.floor_height[10], -40);
        assert_eq!(h.water_depth[10], 28);
        assert_eq!(h.biome[10], 5);
        assert_eq!((h.sky_light[10], h.block_light[10]), (15, 7));
        assert_eq!((h.chunks, h.seen), (3, 4));
        assert!(decode(&bytes, 12, 22).is_none(), "other key");
        assert!(decode(&bytes, 11, 23).is_none(), "other stamp");
        assert!(
            decode(&bytes[..bytes.len() - 1], 11, 22).is_none(),
            "truncated"
        );
    }

    #[test]
    fn old_and_damaged_files_are_ignored() {
        assert!(unpack(b"x\x9c garbage from the zlib era").is_none());
        assert!(unpack(b"CLZ4").is_none());
        let mut huge = b"CLZ4".to_vec();
        huge.extend_from_slice(&u32::MAX.to_le_bytes());
        huge.extend_from_slice(&[0u8; 16]);
        assert!(unpack(&huge).is_none(), "absurd length must not allocate");
        let good = pack(&encode(&sample(), 1, 2));
        assert!(
            unpack(&good[..good.len() - 3]).is_none()
                || decode(&unpack(&good[..good.len() - 3]).unwrap(), 1, 2).is_none()
        );
    }

    #[test]
    fn file_roundtrip() {
        let dir = std::env::temp_dir().join(format!("claudius-cache-{}", std::process::id()));
        let path = dir.join("r.-3.7.gb");
        write(&path, &sample(), 1, 2).unwrap();
        assert!(read(&path, 1, 2).is_some());
        assert!(read(&path, 1, 3).is_none());
        assert!(read(&dir.join("missing.gb"), 1, 2).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
