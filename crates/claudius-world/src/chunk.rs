//! Chunk NBT parsing (1.18+ format).
//!
//! This is the only place that knows the on-disk chunk layout. Everything it
//! returns is version-agnostic (`ChunkColumn`). Branching on `DataVersion`
//! belongs here and should stay tiny and unit-tested (DESIGN.md 5.1, 8).

use crate::nbt::*;
use claudius_core::{Error, Result};
use std::collections::HashMap;
use std::sync::OnceLock;

/// What `info` needs from a chunk: cheap to obtain from a short decompressed prefix.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChunkProbe {
    pub data_version: Option<i32>,
    pub status: Option<String>,
}

impl ChunkProbe {
    pub fn is_complete(&self) -> bool {
        self.data_version.is_some() && self.status.is_some()
    }

    /// Fully generated, judged by `Status` ("minecraft:full" / "full").
    pub fn is_full(&self) -> bool {
        self.status.as_deref().is_some_and(status_is_full)
    }
}

pub fn status_is_full(s: &str) -> bool {
    s.strip_prefix("minecraft:").unwrap_or(s) == "full"
}

/// Read `DataVersion` and `Status` from a chunk, skipping everything else without
/// building any structures. Stops as soon as both are found. In real worlds these
/// two tags come after the large `sections` list, so the whole chunk must be
/// walked (cheaply). Tolerates truncated input: whatever was found is returned.
pub fn probe(buf: &[u8]) -> Result<ChunkProbe> {
    let mut r = Reader::new(buf);
    let mut out = ChunkProbe::default();
    match r.root() {
        Ok(TAG_COMPOUND) => {}
        Ok(_) => return Err(Error::Nbt("chunk root is not a compound".into())),
        Err(Error::Truncated) => return Ok(out),
        Err(e) => return Err(e),
    }
    loop {
        let entry = match r.next_entry() {
            Ok(Some(e)) => e,
            Ok(None) => break,
            Err(Error::Truncated) => break,
            Err(e) => return Err(e),
        };
        let (tag, name) = entry;
        let step: Result<()> = (|| {
            match (name.as_ref(), tag) {
                ("DataVersion", TAG_INT) => out.data_version = Some(r.i32()?),
                ("Status", TAG_STRING) => out.status = Some(r.string()?.into_owned()),
                // Pre-1.18 chunks nest everything in "Level": not supported, but report it.
                _ => r.skip(tag)?,
            }
            Ok(())
        })();
        match step {
            Ok(()) => {}
            Err(Error::Truncated) => break,
            Err(e) => return Err(e),
        }
        if out.is_complete() {
            break;
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockState {
    pub name: String,
    pub properties: Vec<(String, String)>,
}

/// A palette plus per-cell palette indices. No indices means a single-entry palette (every
/// cell uses entry 0).
///
/// Indices are unpacked from the chunk's packed longs on first use: a top-down map only
/// looks at the few sections near the surface, so the deep ones are never unpacked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paletted<T> {
    pub palette: Vec<T>,
    indices: OnceLock<Option<Vec<u16>>>,
    /// Packed longs, bits per entry and cell count, until unpacked.
    packed: Option<(Vec<i64>, u32, usize)>,
}

impl<T> Paletted<T> {
    /// A palette with its indices already unpacked (`None` = single entry).
    pub fn new(palette: Vec<T>, indices: Option<Vec<u16>>) -> Self {
        Paletted {
            palette,
            indices: OnceLock::from(indices),
            packed: None,
        }
    }

    fn lazy(palette: Vec<T>, data: Vec<i64>, bits: u32, cells: usize) -> Self {
        Paletted {
            palette,
            indices: OnceLock::new(),
            packed: Some((data, bits, cells)),
        }
    }

    /// Palette index of every cell, or `None` for a single-entry palette.
    pub fn indices(&self) -> Option<&Vec<u16>> {
        self.indices
            .get_or_init(|| {
                self.packed
                    .as_ref()
                    .map(|(data, bits, cells)| unpack_indices(data, *bits, *cells))
            })
            .as_ref()
    }

    pub fn get(&self, cell: usize) -> &T {
        let i = self.indices().map_or(0, |v| v[cell] as usize);
        // Out-of-range palette indexes only happen in corrupt data; clamp rather than panic.
        &self.palette[i.min(self.palette.len() - 1)]
    }

    pub fn is_uniform(&self) -> bool {
        self.palette.len() == 1 || (self.packed.is_none() && self.indices().is_none())
    }
}

pub const BLOCKS_PER_SECTION: usize = 16 * 16 * 16;
pub const BIOMES_PER_SECTION: usize = 4 * 4 * 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// Section Y index (block Y = y * 16).
    pub y: i8,
    /// Index order: `(y * 16 + z) * 16 + x`, local coordinates.
    pub blocks: Paletted<BlockState>,
    /// Index order: `(y * 4 + z) * 4 + x`, in 4x4x4 cells.
    pub biomes: Paletted<String>,
    /// Block light nibbles (2048 bytes, same cell order as `blocks`, low nibble first), if stored.
    pub block_light: Option<Vec<u8>>,
    /// Sky light nibbles, if stored.
    pub sky_light: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkColumn {
    pub data_version: i32,
    pub status: String,
    pub x: i32,
    pub z: i32,
    /// Lowest section index present in the file's coordinate system (`yPos`), if stored.
    pub y_pos: Option<i32>,
    pub sections: Vec<Section>,
}

impl ChunkColumn {
    pub fn is_full(&self) -> bool {
        status_is_full(&self.status)
    }
}

fn ceil_log2(n: usize) -> u32 {
    if n <= 1 {
        0
    } else {
        usize::BITS - (n - 1).leading_zeros()
    }
}

/// Unpack `count` palette indices of `bits` bits each.
///
/// Since 1.16 (DataVersion 2529) entries never span two longs; each long holds
/// `64 / bits` entries. We only support 1.18+, so this is the only layout.
pub fn unpack_indices(data: &[i64], bits: u32, count: usize) -> Vec<u16> {
    let per_long = (64 / bits) as usize;
    let mask = (1u64 << bits) - 1;
    let mut out = Vec::with_capacity(count);
    'outer: for &l in data {
        let mut v = l as u64;
        for _ in 0..per_long {
            if out.len() == count {
                break 'outer;
            }
            out.push((v & mask) as u16);
            v >>= bits;
        }
    }
    out.resize(count, 0); // short data only happens in corrupt chunks
    out
}

struct RawPalette<T> {
    palette: Vec<T>,
    data: Option<Vec<i64>>,
}

impl<T> RawPalette<T> {
    fn finish(self, cells: usize, min_bits: u32) -> Paletted<T> {
        let palette = self.palette;
        match (self.data, palette.len()) {
            (_, 0) | (_, 1) | (None, _) => Paletted::new(palette, None),
            (Some(data), n) => {
                let bits = ceil_log2(n).max(min_bits);
                Paletted::lazy(palette, data, bits, cells)
            }
        }
    }
}

/// The default state of every block that has properties, `name key=value,...` per line, from the
/// game's own report (see `scripts/default-states.mjs`).
const DEFAULT_STATES: &str = include_str!("default_states.txt");

/// A block given by name alone, which since 26.3 means its default state. The properties are
/// filled in, so the same block is equal in worlds saved before and after.
fn default_state(name: String) -> BlockState {
    static TABLE: OnceLock<HashMap<&str, &str>> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        DEFAULT_STATES
            .lines()
            .filter_map(|l| l.split_once(' '))
            .collect()
    });
    let properties = name
        .strip_prefix("minecraft:")
        .and_then(|n| table.get(n))
        .map(|props| {
            props
                .split(',')
                .filter_map(|p| p.split_once('='))
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect()
        })
        .unwrap_or_default();
    BlockState { name, properties }
}

/// One palette entry that is a compound: `{Name, Properties}` up to 26.2, `{id, properties}`
/// since 26.3, or `{"": name}`, which is how NBT wraps a string in a list of mixed types.
fn read_block_state(r: &mut Reader) -> Result<BlockState> {
    let mut name = String::new();
    let mut properties = Vec::new();
    let mut only_name = false;
    while let Some((tag, key)) = r.next_entry()? {
        match (key.as_ref(), tag) {
            ("", TAG_STRING) => {
                name = r.string()?.into_owned();
                only_name = true;
            }
            ("Name" | "id", TAG_STRING) => name = r.string()?.into_owned(),
            ("Properties" | "properties", TAG_COMPOUND) => {
                while let Some((t, k)) = r.next_entry()? {
                    if t == TAG_STRING {
                        properties.push((k.into_owned(), r.string()?.into_owned()));
                    } else {
                        r.skip(t)?;
                    }
                }
            }
            _ => r.skip(tag)?,
        }
    }
    if name.is_empty() {
        return Err(Error::Nbt("block palette entry has no name".into()));
    }
    Ok(if only_name {
        default_state(name)
    } else {
        BlockState { name, properties }
    })
}

fn read_long_array(r: &mut Reader, tag: u8) -> Result<Option<Vec<i64>>> {
    if tag == TAG_LONG_ARRAY {
        Ok(Some(r.long_array_payload()?))
    } else {
        r.skip(tag)?;
        Ok(None)
    }
}

fn read_block_states(r: &mut Reader) -> Result<Paletted<BlockState>> {
    let mut raw = RawPalette {
        palette: Vec::new(),
        data: None,
    };
    while let Some((tag, key)) = r.next_entry()? {
        match (key.as_ref(), tag) {
            ("palette", TAG_LIST) => {
                let (elem, n) = r.list_header()?;
                for _ in 0..n {
                    raw.palette.push(match elem {
                        TAG_COMPOUND => read_block_state(r)?,
                        TAG_STRING => default_state(r.string()?.into_owned()),
                        _ => {
                            return Err(Error::Nbt(format!(
                                "block palette is a list of tag type {elem}"
                            )))
                        }
                    });
                }
            }
            ("data", t) => raw.data = read_long_array(r, t)?,
            _ => r.skip(tag)?,
        }
    }
    if raw.palette.is_empty() {
        raw.palette.push(BlockState {
            name: "minecraft:air".into(),
            properties: Vec::new(),
        });
    }
    Ok(raw.finish(BLOCKS_PER_SECTION, 4))
}

fn read_biomes(r: &mut Reader) -> Result<Paletted<String>> {
    let mut raw = RawPalette {
        palette: Vec::new(),
        data: None,
    };
    while let Some((tag, key)) = r.next_entry()? {
        match (key.as_ref(), tag) {
            ("palette", TAG_LIST) => {
                let (elem, n) = r.list_header()?;
                if elem != TAG_STRING && n > 0 {
                    return Err(Error::Nbt("biome palette is not a list of strings".into()));
                }
                for _ in 0..n {
                    raw.palette.push(r.string()?.into_owned());
                }
            }
            ("data", t) => raw.data = read_long_array(r, t)?,
            _ => r.skip(tag)?,
        }
    }
    if raw.palette.is_empty() {
        raw.palette.push("minecraft:plains".into());
    }
    Ok(raw.finish(BIOMES_PER_SECTION, 1))
}

fn read_section(r: &mut Reader) -> Result<Section> {
    let mut y = 0i8;
    let mut blocks = None;
    let mut biomes = None;
    let (mut block_light, mut sky_light) = (None, None);
    while let Some((tag, key)) = r.next_entry()? {
        match (key.as_ref(), tag) {
            ("Y", TAG_BYTE) => y = r.i8()?,
            ("BlockLight", TAG_BYTE_ARRAY) => {
                let v = r.byte_array_payload()?;
                block_light = (v.len() == 2048).then_some(v);
            }
            ("SkyLight", TAG_BYTE_ARRAY) => {
                let v = r.byte_array_payload()?;
                sky_light = (v.len() == 2048).then_some(v);
            }
            ("block_states", TAG_COMPOUND) => blocks = Some(read_block_states(r)?),
            ("biomes", TAG_COMPOUND) => biomes = Some(read_biomes(r)?),
            _ => r.skip(tag)?,
        }
    }
    Ok(Section {
        y,
        blocks: blocks.unwrap_or_else(|| {
            Paletted::new(
                vec![BlockState {
                    name: "minecraft:air".into(),
                    properties: Vec::new(),
                }],
                None,
            )
        }),
        biomes: biomes.unwrap_or_else(|| Paletted::new(vec!["minecraft:plains".into()], None)),
        block_light,
        sky_light,
    })
}

/// Fully parse a chunk. Skips entities, block entities, structures, heightmaps, etc.
pub fn parse_chunk(buf: &[u8]) -> Result<ChunkColumn> {
    let mut r = Reader::new(buf);
    if r.root()? != TAG_COMPOUND {
        return Err(Error::Nbt("chunk root is not a compound".into()));
    }
    let mut data_version = None;
    let mut status = String::new();
    let (mut x, mut z) = (0, 0);
    let mut y_pos = None;
    let mut sections = Vec::new();
    while let Some((tag, key)) = r.next_entry()? {
        match (key.as_ref(), tag) {
            ("DataVersion", TAG_INT) => data_version = Some(r.i32()?),
            ("xPos", TAG_INT) => x = r.i32()?,
            ("zPos", TAG_INT) => z = r.i32()?,
            ("yPos", TAG_INT) => y_pos = Some(r.i32()?),
            ("Status", TAG_STRING) => status = r.string()?.into_owned(),
            ("Level", TAG_COMPOUND) => {
                return Err(Error::Unsupported(format!(
                    "pre-1.18 chunk format (DataVersion {})",
                    data_version.map_or("?".to_string(), |v| v.to_string())
                )));
            }
            ("sections", TAG_LIST) => {
                let (elem, n) = r.list_header()?;
                if elem != TAG_COMPOUND && n > 0 {
                    return Err(Error::Nbt("sections is not a list of compounds".into()));
                }
                for _ in 0..n {
                    sections.push(read_section(&mut r)?);
                }
            }
            _ => r.skip(tag)?,
        }
    }
    let data_version = data_version.ok_or_else(|| Error::Nbt("chunk has no DataVersion".into()))?;
    Ok(ChunkColumn {
        data_version,
        status,
        x,
        z,
        y_pos,
        sections,
    })
}

#[cfg(test)]
pub(crate) mod test_util {
    use crate::nbt::writer::*;

    /// Build a minimal 1.18+-style chunk with one section of the given block names
    /// (cell i uses `names[i % names.len()]`), 1-entry biome palette.
    pub fn build_chunk(
        data_version: i32,
        status: &str,
        x: i32,
        z: i32,
        section_y: i8,
        names: &[&str],
    ) -> Vec<u8> {
        build_chunk_ordered(data_version, status, x, z, section_y, names, false)
    }

    /// With `meta_last`, `Status` and `DataVersion` come after `sections`, like in real
    /// worlds saved by current game versions (hash-map tag order).
    pub fn build_chunk_ordered(
        data_version: i32,
        status: &str,
        x: i32,
        z: i32,
        section_y: i8,
        names: &[&str],
        meta_last: bool,
    ) -> Vec<u8> {
        let mut b = Vec::new();
        compound_start(&mut b, "");
        if !meta_last {
            int(&mut b, "DataVersion", data_version);
            string(&mut b, "Status", status);
        }
        int(&mut b, "xPos", x);
        int(&mut b, "zPos", z);
        int(&mut b, "yPos", -4);
        list_header(&mut b, "sections", 10, 1);
        byte(&mut b, "Y", section_y);
        compound_start(&mut b, "block_states");
        list_header(&mut b, "palette", 10, names.len());
        for n in names {
            string(&mut b, "Name", n);
            end(&mut b);
        }
        if names.len() > 1 {
            let bits = (usize::BITS - (names.len() - 1).leading_zeros()).max(4);
            let per = (64 / bits) as usize;
            let mut longs = vec![0i64; 4096usize.div_ceil(per)];
            for cell in 0..4096usize {
                let v = (cell % names.len()) as u64;
                longs[cell / per] |= (v << ((cell % per) as u32 * bits)) as i64;
            }
            long_array(&mut b, "data", &longs);
        }
        end(&mut b); // block_states
        compound_start(&mut b, "biomes");
        list_header(&mut b, "palette", 8, 1);
        b.extend(("minecraft:plains".len() as u16).to_be_bytes());
        b.extend(b"minecraft:plains");
        end(&mut b); // biomes
        end(&mut b); // section
        if meta_last {
            string(&mut b, "Status", status);
            int(&mut b, "DataVersion", data_version);
        }
        // Trailing data after sections, to make sure we skip it.
        list_header(&mut b, "block_entities", 0, 0);
        end(&mut b); // root
        b
    }
}

#[cfg(test)]
mod tests {
    use super::test_util::build_chunk;
    use super::*;

    #[test]
    fn probe_prefix_and_full() {
        let c = build_chunk(
            3465,
            "minecraft:full",
            5,
            -7,
            4,
            &["minecraft:stone", "minecraft:dirt"],
        );
        let p = probe(&c).unwrap();
        assert_eq!(p.data_version, Some(3465));
        assert!(p.is_full());
        // A tiny prefix still finds the fields at the start, or reports what it has.
        let p = probe(&c[..40]).unwrap();
        assert_eq!(p.data_version, Some(3465));
        let p = probe(&c[..3]).unwrap();
        assert_eq!(p, ChunkProbe::default());
    }

    #[test]
    fn probe_finds_meta_after_sections() {
        use super::test_util::build_chunk_ordered;
        let names = ["minecraft:stone", "minecraft:dirt", "minecraft:grass_block"];
        let c = build_chunk_ordered(4790, "minecraft:full", 1, 2, -4, &names, true);
        let p = probe(&c).unwrap();
        assert_eq!(p.data_version, Some(4790));
        assert!(p.is_full());
        // A prefix that ends inside `sections` finds nothing, and says so.
        assert_eq!(probe(&c[..c.len() / 2]).unwrap(), ChunkProbe::default());
        let col = parse_chunk(&c).unwrap();
        assert_eq!(
            (col.data_version, col.status.as_str()),
            (4790, "minecraft:full")
        );
        assert_eq!(col.sections[0].y, -4);
    }

    #[test]
    fn probe_not_full() {
        let c = build_chunk(3465, "minecraft:features", 0, 0, 0, &["minecraft:stone"]);
        let p = probe(&c).unwrap();
        assert!(p.is_complete());
        assert!(!p.is_full());
    }

    #[test]
    fn parse_with_palette_and_packing() {
        let names = ["minecraft:stone", "minecraft:dirt", "minecraft:grass_block"];
        let c = parse_chunk(&build_chunk(3465, "minecraft:full", 5, -7, 4, &names)).unwrap();
        assert_eq!((c.x, c.z, c.data_version), (5, -7, 3465));
        assert_eq!(c.sections.len(), 1);
        let s = &c.sections[0];
        assert_eq!(s.y, 4);
        for cell in 0..BLOCKS_PER_SECTION {
            assert_eq!(s.blocks.get(cell).name, names[cell % 3]);
        }
        assert_eq!(s.biomes.get(10), "minecraft:plains");
    }

    /// Writes one palette entry.
    type Entry<'a> = &'a dyn Fn(&mut Vec<u8>);

    /// A block palette list (its elements only) read as the parser does.
    fn read_palette(elem: u8, entries: &[Entry]) -> Result<Vec<BlockState>> {
        use crate::nbt::writer::*;
        let mut b = Vec::new();
        list_header(&mut b, "palette", elem, entries.len());
        for e in entries {
            e(&mut b);
        }
        end(&mut b);
        Ok(read_block_states(&mut Reader::new(&b))?.palette)
    }

    #[test]
    fn palettes_of_26_3_equal_the_older_ones() {
        use crate::nbt::writer::*;
        let text = |b: &mut Vec<u8>, s: &str| {
            b.extend((s.len() as u16).to_be_bytes());
            b.extend(s.as_bytes());
        };
        let state = |id: &'static str, props: &'static str, axis: &'static str| {
            move |b: &mut Vec<u8>| {
                string(b, id, "minecraft:deepslate");
                compound_start(b, props);
                string(b, "axis", axis);
                end(b);
                end(b);
            }
        };
        let old = read_palette(
            TAG_COMPOUND,
            &[
                &state("Name", "Properties", "y"),
                &state("Name", "Properties", "x"),
            ],
        )
        .unwrap();
        // Nothing but default states: plain strings.
        let plain = read_palette(TAG_STRING, &[&|b| text(b, "minecraft:deepslate")]).unwrap();
        assert_eq!(plain, old[..1]);
        // Mixed: the strings are wrapped.
        let mixed = read_palette(
            TAG_COMPOUND,
            &[
                &|b| {
                    string(b, "", "minecraft:deepslate");
                    end(b);
                },
                &state("id", "properties", "x"),
            ],
        )
        .unwrap();
        assert_eq!(mixed, old);
        assert!(read_palette(TAG_COMPOUND, &[&|b| end(b)]).is_err());
        assert!(read_palette(TAG_INT, &[&|b| b.extend([0; 4])]).is_err());
    }

    #[test]
    fn default_states() {
        let props = |n: &str| default_state(n.to_owned()).properties;
        assert!(props("minecraft:stone").is_empty());
        assert!(props("some_mod:deepslate").is_empty());
        assert_eq!(
            props("minecraft:grass_block"),
            [("snowy".into(), "false".into())]
        );
        assert_eq!(props("minecraft:oak_stairs").len(), 4);
        for line in DEFAULT_STATES.lines() {
            let (name, list) = line.split_once(' ').unwrap();
            assert_eq!(
                props(&format!("minecraft:{name}")).len(),
                list.split(',').count()
            );
        }
    }

    #[test]
    fn single_palette_has_no_indices() {
        let c = parse_chunk(&build_chunk(
            3465,
            "minecraft:full",
            0,
            0,
            0,
            &["minecraft:air"],
        ))
        .unwrap();
        assert!(c.sections[0].blocks.indices().is_none());
        assert_eq!(c.sections[0].blocks.get(123).name, "minecraft:air");
    }

    #[test]
    fn unpack_matches_non_spanning_layout() {
        // 5 bits -> 12 entries per long.
        let vals: Vec<u16> = (0..30).map(|i| (i % 19) as u16).collect();
        let mut longs = vec![0i64; 3];
        for (i, v) in vals.iter().enumerate() {
            longs[i / 12] |= ((*v as u64) << ((i % 12) * 5)) as i64;
        }
        assert_eq!(unpack_indices(&longs, 5, 30), vals);
    }

    #[test]
    fn old_format_is_rejected_clearly() {
        use crate::nbt::writer::*;
        let mut b = Vec::new();
        compound_start(&mut b, "");
        int(&mut b, "DataVersion", 2586);
        compound_start(&mut b, "Level");
        end(&mut b);
        end(&mut b);
        assert!(matches!(parse_chunk(&b), Err(Error::Unsupported(_))));
    }

    #[test]
    fn lazy_indices_match_eager_unpacking() {
        // 4-bit entries: 16 per long.
        let vals: Vec<u16> = (0..BLOCKS_PER_SECTION).map(|i| (i % 5) as u16).collect();
        let mut longs = vec![0i64; BLOCKS_PER_SECTION / 16];
        for (i, v) in vals.iter().enumerate() {
            longs[i / 16] |= (*v as i64) << ((i % 16) * 4);
        }
        let palette: Vec<String> = (0..5).map(|i| format!("p{i}")).collect();
        let lazy = Paletted::lazy(palette.clone(), longs, 4, BLOCKS_PER_SECTION);
        let eager = Paletted::new(palette, Some(vals.clone()));
        assert!(!lazy.is_uniform());
        for cell in [0, 1, 17, 4095] {
            assert_eq!(lazy.get(cell), eager.get(cell));
        }
        assert_eq!(lazy.indices().unwrap(), &vals);
        let single = Paletted::new(vec!["a".to_string()], None);
        assert!(single.is_uniform());
        assert!(single.indices().is_none());
    }
}
