//! Protocol 777 chunk decoding and local voxel world cache.

use crate::wire::{
    num, read_bytes, read_i16, read_i32, read_u8, read_u64, read_varlong_u64, unpack_block_pos,
    unpack_chunk_pos, unpack_section_pos,
};
use crate::work::Box3;
use anyhow::{Result, ensure};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub enum SectionStorage {
    Uniform(u32),
    Blocks(Box<[u32; 4096]>),
}

impl SectionStorage {
    #[inline]
    pub fn get(&self, lx: usize, ly: usize, lz: usize) -> u32 {
        match self {
            Self::Uniform(state) => *state,
            Self::Blocks(arr) => arr[(ly << 8) | (lz << 4) | lx],
        }
    }

    pub fn set(&mut self, lx: usize, ly: usize, lz: usize, state: u32) {
        match self {
            Self::Uniform(prev) => {
                if *prev == state {
                    return;
                }
                let mut arr = Box::new([*prev; 4096]);
                arr[(ly << 8) | (lz << 4) | lx] = state;
                *self = Self::Blocks(arr);
            }
            Self::Blocks(arr) => {
                arr[(ly << 8) | (lz << 4) | lx] = state;
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChunkColumn {
    pub min_y: i32,
    pub sections: Vec<SectionStorage>,
}

impl ChunkColumn {
    pub fn get(&self, lx: usize, y: i32, lz: usize) -> Option<u32> {
        let rel_y = y - self.min_y;
        if rel_y < 0 {
            return None;
        }
        let sec_idx = (rel_y >> 4) as usize;
        let ly = (rel_y & 15) as usize;
        self.sections.get(sec_idx).map(|s| s.get(lx, ly, lz))
    }

    pub fn set(&mut self, lx: usize, y: i32, lz: usize, state: u32) -> bool {
        let rel_y = y - self.min_y;
        if rel_y < 0 {
            return false;
        }
        let sec_idx = (rel_y >> 4) as usize;
        let ly = (rel_y & 15) as usize;
        if let Some(sec) = self.sections.get_mut(sec_idx) {
            sec.set(lx, ly, lz, state);
            true
        } else {
            false
        }
    }
}

#[derive(Default, Debug)]
pub struct World {
    pub chunks: HashMap<(i32, i32), ChunkColumn>,
}

impl World {
    #[inline]
    pub fn is_air_state(state: u32) -> bool {
        state == 0
    }

    pub fn get_block(&self, x: i32, y: i32, z: i32) -> Option<u32> {
        let cx = x >> 4;
        let cz = z >> 4;
        let lx = (x & 15) as usize;
        let lz = (z & 15) as usize;
        self.chunks.get(&(cx, cz))?.get(lx, y, lz)
    }

    pub fn set_block(&mut self, x: i32, y: i32, z: i32, state: u32) -> bool {
        let cx = x >> 4;
        let cz = z >> 4;
        let lx = (x & 15) as usize;
        let lz = (z & 15) as usize;
        let Some(col) = self.chunks.get_mut(&(cx, cz)) else {
            return false;
        };
        col.set(lx, y, lz, state)
    }

    pub fn is_air(&self, x: i32, y: i32, z: i32) -> bool {
        self.get_block(x, y, z).is_some_and(Self::is_air_state)
    }

    pub fn is_solid(&self, x: i32, y: i32, z: i32) -> bool {
        self.get_block(x, y, z)
            .is_some_and(|s| !Self::is_air_state(s))
    }

    pub fn is_box_loaded(&self, b: &Box3) -> bool {
        for cz in (b.z >> 4)..=(b.south >> 4) {
            for cx in (b.x >> 4)..=(b.east >> 4) {
                if !self.chunks.contains_key(&(cx, cz)) {
                    return false;
                }
            }
        }
        true
    }

    pub fn apply_chunk_packet(&mut self, data: &[u8]) -> Result<(i32, i32)> {
        let (cx, cz, col) = decode_chunk_packet(data)?;
        self.chunks.insert((cx, cz), col);
        Ok((cx, cz))
    }

    pub fn apply_block_update(&mut self, mut data: &[u8]) -> Result<((i32, i32, i32), u32)> {
        ensure!(data.len() >= 8, "short BlockUpdate");
        let raw_pos = i64::from_be_bytes(read_bytes(&mut data, 8)?.try_into()?);
        let state = num(&mut data)? as u32;
        let (x, y, z) = unpack_block_pos(raw_pos);
        self.set_block(x, y, z, state);
        Ok(((x, y, z), state))
    }

    pub fn apply_section_blocks_update(&mut self, mut data: &[u8]) -> Result<usize> {
        ensure!(data.len() >= 8, "short SectionBlocksUpdate");
        let raw_sec = i64::from_be_bytes(read_bytes(&mut data, 8)?.try_into()?);
        let (sx, sy, sz) = unpack_section_pos(raw_sec);
        let count = num(&mut data)?;
        let base_x = sx * 16;
        let base_y = sy * 16;
        let base_z = sz * 16;
        for _ in 0..count {
            let entry = read_varlong_u64(&mut data)?;
            let state = (entry >> 12) as u32;
            let local = (entry & 0xFFF) as u16;
            let lx = i32::from((local >> 8) & 15);
            let lz = i32::from((local >> 4) & 15);
            let ly = i32::from(local & 15);
            self.set_block(base_x + lx, base_y + ly, base_z + lz, state);
        }
        Ok(count)
    }

    pub fn apply_forget_chunk(&mut self, mut data: &[u8]) -> Result<(i32, i32)> {
        let raw = read_u64(&mut data)?;
        let (cx, cz) = unpack_chunk_pos(raw);
        self.chunks.remove(&(cx, cz));
        Ok((cx, cz))
    }
}

fn decode_block_palette_container(b: &mut &[u8]) -> Result<SectionStorage> {
    let bits = read_u8(b)?;
    if bits == 0 {
        let val = num(b)? as u32;
        return Ok(SectionStorage::Uniform(val));
    }
    let palette = if bits <= 8 {
        let pal_len = num(b)?;
        let mut pal = Vec::with_capacity(pal_len);
        for _ in 0..pal_len {
            pal.push(num(b)? as u32);
        }
        Some(pal)
    } else {
        None
    };

    let eff_bits = if bits <= 4 { 4 } else { usize::from(bits) };
    let vpl = 64 / eff_bits;
    ensure!(vpl > 0, "invalid block palette bits {bits}");
    let longs = 4096usize.div_ceil(vpl);
    let mask = if eff_bits == 64 {
        u64::MAX
    } else {
        (1u64 << eff_bits) - 1
    };

    let mut out = Box::new([0u32; 4096]);
    let mut idx = 0usize;
    for _ in 0..longs {
        let word = read_u64(b)?;
        for slot in 0..vpl {
            if idx >= 4096 {
                break;
            }
            let raw = ((word >> (slot * eff_bits)) & mask) as usize;
            out[idx] = match &palette {
                Some(pal) => *pal.get(raw).unwrap_or(&0),
                None => raw as u32,
            };
            idx += 1;
        }
    }
    Ok(SectionStorage::Blocks(out))
}

fn skip_biome_palette_container(b: &mut &[u8]) -> Result<()> {
    let bits = read_u8(b)?;
    if bits == 0 {
        let _val = num(b)?;
        return Ok(());
    }
    if bits <= 3 {
        let pal_len = num(b)?;
        for _ in 0..pal_len {
            let _ = num(b)?;
        }
    }
    let eff_bits = usize::from(bits);
    let vpl = 64 / eff_bits;
    ensure!(vpl > 0, "invalid biome palette bits {bits}");
    let longs = 64usize.div_ceil(vpl);
    let _ = read_bytes(b, longs * 8)?;
    Ok(())
}

pub fn decode_chunk_packet(mut data: &[u8]) -> Result<(i32, i32, ChunkColumn)> {
    let cx = read_i32(&mut data)?;
    let cz = read_i32(&mut data)?;

    // Heightmaps: Map<Heightmap$Types, long[]>
    let hm_count = num(&mut data)?;
    for _ in 0..hm_count {
        let _kind = num(&mut data)?;
        let long_len = num(&mut data)?;
        let _ = read_bytes(&mut data, long_len * 8)?;
    }

    // Raw chunk section buffer
    let buf_len = num(&mut data)?;
    let mut sec_buf = read_bytes(&mut data, buf_len)?;
    let mut sections = Vec::new();
    while !sec_buf.is_empty() {
        let _non_empty_blocks = read_i16(&mut sec_buf)?;
        let _fluid_count = read_i16(&mut sec_buf)?;
        let storage = decode_block_palette_container(&mut sec_buf)?;
        skip_biome_palette_container(&mut sec_buf)?;
        sections.push(storage);
    }
    let min_y = if sections.len() == 24 { -64 } else { 0 };
    Ok((cx, cz, ChunkColumn { min_y, sections }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{pack_block_pos, var};

    fn push_varlong(out: &mut Vec<u8>, mut v: u64) {
        while v >= 128 {
            out.push((v as u8) | 128);
            v >>= 7;
        }
        out.push(v as u8);
    }

    #[test]
    fn decode_sections_palettes_and_updates() {
        let mut sec_bytes = Vec::new();
        sec_bytes.extend(1i16.to_be_bytes());
        sec_bytes.extend(0i16.to_be_bytes());
        sec_bytes.push(4);
        sec_bytes.extend(var(2));
        sec_bytes.extend(var(0));
        sec_bytes.extend(var(9));
        let target_idx = (4usize << 8) | (5usize << 4) | 3usize;
        let vpl = 16usize;
        let longs = 4096usize / vpl;
        for li in 0..longs {
            let mut word = 0u64;
            for slot in 0..vpl {
                if li * vpl + slot == target_idx {
                    word |= 1u64 << (slot * 4);
                }
            }
            sec_bytes.extend(word.to_be_bytes());
        }
        sec_bytes.push(0);
        sec_bytes.extend(var(1));

        for s in 1..24 {
            sec_bytes.extend(0i16.to_be_bytes());
            sec_bytes.extend(0i16.to_be_bytes());
            if s == 1 {
                sec_bytes.push(9);
                let vpl9 = 64 / 9;
                let longs9 = 4096usize.div_ceil(vpl9);
                let g_idx = (1usize << 8) | (2usize << 4) | 7usize;
                for li in 0..longs9 {
                    let mut word = 0u64;
                    for slot in 0..vpl9 {
                        if li * vpl9 + slot == g_idx {
                            word |= 42u64 << (slot * 9);
                        }
                    }
                    sec_bytes.extend(word.to_be_bytes());
                }
            } else {
                sec_bytes.push(0);
                sec_bytes.extend(var(0));
            }
            sec_bytes.push(0);
            sec_bytes.extend(var(0));
        }

        let mut pkt = Vec::new();
        pkt.extend(1i32.to_be_bytes());
        pkt.extend((-1i32).to_be_bytes());
        pkt.extend(var(1));
        pkt.extend(var(4));
        pkt.extend(var(2));
        pkt.extend(0u64.to_be_bytes());
        pkt.extend(0u64.to_be_bytes());
        pkt.extend(var(sec_bytes.len()));
        pkt.extend(&sec_bytes);
        pkt.extend(var(0));

        let mut world = World::default();
        let (cx, cz) = world.apply_chunk_packet(&pkt).unwrap();
        assert_eq!((cx, cz), (1, -1));
        assert_eq!(world.get_block(19, -60, -11), Some(9));
        assert_eq!(world.get_block(18, -60, -11), Some(0));
        assert_eq!(world.get_block(23, -47, -14), Some(42));

        let mut bu = Vec::new();
        bu.extend(pack_block_pos(19, -60, -11).to_be_bytes());
        bu.extend(var(0));
        world.apply_block_update(&bu).unwrap();
        assert_eq!(world.get_block(19, -60, -11), Some(0));

        let sec_pos = (1i64 << 42) | (0x3F_FFFF << 20) | ((-4i64) & 0xF_FFFF);
        let mut sbu = Vec::new();
        sbu.extend(sec_pos.to_be_bytes());
        sbu.extend(var(1));
        let local = (4u64 << 8) | (6u64 << 4) | 5u64;
        push_varlong(&mut sbu, (9u64 << 12) | local);
        world.apply_section_blocks_update(&sbu).unwrap();
        assert_eq!(world.get_block(20, -59, -10), Some(9));
    }
}
