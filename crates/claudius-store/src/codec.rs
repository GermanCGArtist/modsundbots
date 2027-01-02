//! Binary forms of sections, columns and regions, and the reduction of a parsed chunk to them.

use anyhow::{ensure, Context, Result};
use claudius_world::{ChunkColumn, Paletted};
use std::cell::RefCell;
use std::collections::HashMap;

pub const CELLS: usize = 4096;
pub const BIOME_CELLS: usize = 64;

/// A section before block and biome names have store ids.
#[derive(PartialEq, Eq)]
pub struct RawSection {
    pub y: i8,
    pub states: Vec<String>,
    pub cells: Vec<u16>,
    pub biomes: Vec<String>,
    pub biome_cells: Vec<u16>,
}

/// Keep only the palette entries in use, numbered in order of first use, so that equal content
/// gives equal bytes however the game ordered its palette.
fn canonical<T>(
    p: &Paletted<T>,
    cells: usize,
    key: impl Fn(&T) -> String,
) -> (Vec<String>, Vec<u16>) {
    let mut names = Vec::new();
    let mut map = vec![u16::MAX; p.palette.len()];
    let mut seen: HashMap<String, u16> = HashMap::new();
    let mut out = vec![0u16; cells];
    let indices = p.indices();
    for (i, o) in out.iter_mut().enumerate() {
        let old = indices
            .map_or(0, |v| v[i] as usize)
            .min(p.palette.len() - 1);
        if map[old] == u16::MAX {
            let k = key(&p.palette[old]);
            map[old] = *seen.entry(k.clone()).or_insert_with(|| {
                names.push(k);
                names.len() as u16 - 1
            });
        }
        *o = map[old];
    }
    (names, out)
}

fn is_air(key: &str) -> bool {
    matches!(
        key,
        "minecraft:air" | "minecraft:cave_air" | "minecraft:void_air"
    )
}

/// `name` or `name[a=1,b=2]` with properties sorted.
pub fn state_key(name: &str, props: &[(String, String)]) -> String {
    if props.is_empty() {
        return name.to_string();
    }
    let mut p: Vec<String> = props.iter().map(|(k, v)| format!("{k}={v}")).collect();
    p.sort_unstable();
    format!("{name}[{}]", p.join(","))
}

/// The inverse of [`state_key`].
pub fn parse_state_key(key: &str) -> (String, Vec<(String, String)>) {
    let Some((name, rest)) = key.split_once('[') else {
        return (key.to_string(), Vec::new());
    };
    let props = rest
        .trim_end_matches(']')
        .split(',')
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    (name.to_string(), props)
}

/// The sections of a chunk that contain anything but air.
pub fn reduce(chunk: &ChunkColumn) -> Vec<RawSection> {
    let mut out = Vec::new();
    for s in &chunk.sections {
        if s.blocks.palette.is_empty() || s.biomes.palette.is_empty() {
            continue;
        }
        let (states, cells) = canonical(&s.blocks, CELLS, |b| state_key(&b.name, &b.properties));
        if states.iter().all(|k| is_air(k)) {
            continue;
        }
        let (biomes, biome_cells) = canonical(&s.biomes, BIOME_CELLS, String::clone);
        out.push(RawSection {
            y: s.y,
            states,
            cells,
            biomes,
            biome_cells,
        });
    }
    out.sort_by_key(|s| s.y);
    out
}

/// Largest section or column accepted, uncompressed.
const RAW_LIMIT: usize = 1 << 16;

/// Decompress a small blob and read it with `f`. The decompressor and its buffer are kept per
/// thread: a region has thousands of sections, and setting both up for each one costs more than
/// the work itself and makes threads wait on each other in the allocator.
pub fn unpacked<T>(blob: &[u8], f: impl FnOnce(&[u8]) -> Result<T>) -> Result<T> {
    type Tools = (zstd::bulk::Decompressor<'static>, Vec<u8>);
    thread_local! {
        static TOOLS: RefCell<Option<Tools>> = const { RefCell::new(None) };
    }
    TOOLS.with_borrow_mut(|tools| {
        let (zstd, buf) = match tools {
            Some(t) => t,
            None => tools.insert((
                zstd::bulk::Decompressor::new()?,
                Vec::with_capacity(RAW_LIMIT),
            )),
        };
        buf.clear();
        zstd.decompress_to_buffer(blob, buf)?;
        f(buf)
    })
}

fn bits_for(n: usize) -> u32 {
    usize::BITS - n.saturating_sub(1).leading_zeros()
}

fn put_palette(out: &mut Vec<u8>, ids: &[u32], cells: &[u16]) {
    out.extend((ids.len() as u16).to_le_bytes());
    for id in ids {
        out.extend(id.to_le_bytes());
    }
    let bits = bits_for(ids.len());
    if bits == 0 {
        return;
    }
    let (mut acc, mut n) = (0u64, 0u32);
    for &c in cells {
        acc |= u64::from(c) << n;
        n += bits;
        while n >= 8 {
            out.push(acc as u8);
            acc >>= 8;
            n -= 8;
        }
    }
    if n > 0 {
        out.push(acc as u8);
    }
}

fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    ensure!(b.len() >= n, "short section");
    let (a, rest) = b.split_at(n);
    *b = rest;
    Ok(a)
}

fn get_palette(b: &mut &[u8], cells: usize) -> Result<(Vec<u32>, Option<Vec<u16>>)> {
    let n = u16::from_le_bytes(take(b, 2)?.try_into()?) as usize;
    ensure!(n > 0, "empty palette");
    let ids = take(b, n * 4)?
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    let bits = bits_for(n);
    if bits == 0 {
        return Ok((ids, None));
    }
    let data = take(b, (cells * bits as usize).div_ceil(8))?;
    let mut out = Vec::with_capacity(cells);
    let (mut acc, mut have, mut it) = (0u64, 0u32, data.iter());
    for _ in 0..cells {
        while have < bits {
            acc |= u64::from(*it.next().context("short section")?) << have;
            have += 8;
        }
        out.push((acc & ((1 << bits) - 1)) as u16);
        acc >>= bits;
        have -= bits;
    }
    Ok((ids, Some(out)))
}

pub fn encode_section(
    states: &[u32],
    cells: &[u16],
    biomes: &[u32],
    biome_cells: &[u16],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(2048);
    put_palette(&mut out, states, cells);
    put_palette(&mut out, biomes, biome_cells);
    out
}

pub struct Decoded {
    pub states: Vec<u32>,
    pub cells: Option<Vec<u16>>,
    pub biomes: Vec<u32>,
    pub biome_cells: Option<Vec<u16>>,
}

pub fn decode_section(mut b: &[u8]) -> Result<Decoded> {
    let (states, cells) = get_palette(&mut b, CELLS)?;
    let (biomes, biome_cells) = get_palette(&mut b, BIOME_CELLS)?;
    Ok(Decoded {
        states,
        cells,
        biomes,
        biome_cells,
    })
}

/// Column: `(y, section id)` pairs.
pub fn encode_column(sections: &[(i8, u32)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(sections.len() * 5);
    for &(y, id) in sections {
        out.push(y as u8);
        out.extend(id.to_le_bytes());
    }
    out
}

pub fn decode_column(b: &[u8]) -> impl Iterator<Item = (i8, u32)> + '_ {
    b.as_chunks::<5>()
        .0
        .iter()
        .map(|c| (c[0] as i8, u32::from_le_bytes([c[1], c[2], c[3], c[4]])))
}

/// Region: 1024 column ids, 0 = no chunk.
pub fn encode_region(cols: &[u32; 1024]) -> Vec<u8> {
    cols.iter().flat_map(|c| c.to_le_bytes()).collect()
}

pub fn decode_region(b: &[u8]) -> impl Iterator<Item = u32> + '_ {
    b.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_round_trip() {
        for n in [1usize, 2, 3, 16, 17, 300] {
            let ids: Vec<u32> = (0..n as u32).map(|i| i * 7 + 1).collect();
            let cells: Vec<u16> = (0..CELLS).map(|i| (i % n) as u16).collect();
            let data = encode_section(&ids, &cells, &[5], &[0; BIOME_CELLS]);
            let d = decode_section(&data).unwrap();
            assert_eq!(d.states, ids);
            assert_eq!(d.cells.unwrap_or_else(|| vec![0; CELLS]), cells);
            assert_eq!((d.biomes, d.biome_cells), (vec![5], None));
        }
    }

    #[test]
    fn palette_order_does_not_matter() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let a = Paletted::new(names(&["x", "y", "unused"]), Some(vec![1, 0, 1]));
        let b = Paletted::new(names(&["y", "x"]), Some(vec![0, 1, 0]));
        assert_eq!(
            canonical(&a, 3, String::clone),
            canonical(&b, 3, String::clone)
        );
    }

    #[test]
    fn state_keys_round_trip() {
        let props = vec![
            ("half".to_string(), "top".to_string()),
            ("facing".to_string(), "east".to_string()),
        ];
        let k = state_key("minecraft:oak_stairs", &props);
        assert_eq!(k, "minecraft:oak_stairs[facing=east,half=top]");
        assert_eq!(parse_state_key(&k).1.len(), 2);
    }
}
