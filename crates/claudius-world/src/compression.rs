//! Chunk payload decompression (region compression byte 1..4).

use claudius_core::{Error, Result};
use std::io::Read;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    Gzip,
    Zlib,
    None,
    Lz4,
}

impl Compression {
    /// The region compression byte for this codec.
    pub fn id(self) -> u8 {
        match self {
            Self::Gzip => 1,
            Self::Zlib => 2,
            Self::None => 3,
            Self::Lz4 => 4,
        }
    }

    /// From the region compression byte (with the external-file bit 128 already cleared).
    pub fn from_id(id: u8) -> Result<Self> {
        match id {
            1 => Ok(Self::Gzip),
            2 => Ok(Self::Zlib),
            3 => Ok(Self::None),
            4 => Ok(Self::Lz4),
            127 => Err(Error::Unsupported(
                "custom chunk compression algorithm".into(),
            )),
            other => Err(Error::Region(format!("unknown compression id {other}"))),
        }
    }
}

/// Decompress `data`. With `limit = Some(n)` at most about `n` bytes of output are
/// produced (used to probe chunk headers cheaply); the result may be longer than `n`
/// for LZ4 (whole first block) but never needs to be complete.
pub fn decompress(kind: Compression, data: &[u8], limit: Option<usize>) -> Result<Vec<u8>> {
    match kind {
        Compression::None => {
            let n = limit.map_or(data.len(), |l| l.min(data.len()));
            Ok(data[..n].to_vec())
        }
        Compression::Zlib => read_all(flate2::read::ZlibDecoder::new(data), limit),
        Compression::Gzip => read_all(flate2::read::GzDecoder::new(data), limit),
        Compression::Lz4 => lz4_block_stream(data, limit),
    }
}

fn read_all<R: Read>(r: R, limit: Option<usize>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    match limit {
        Some(l) => {
            r.take(l as u64).read_to_end(&mut out)?;
        }
        None => {
            let mut r = r;
            r.read_to_end(&mut out)?;
        }
    }
    Ok(out)
}

/// Minecraft's LZ4 chunks use the `lz4-java` "LZ4Block" stream framing:
/// repeated blocks of `"LZ4Block"(8) token(1) compLen(i32 LE) decompLen(i32 LE) checksum(i32 LE)`
/// followed by the payload. A block with `decompLen == 0` ends the stream.
/// The xxhash32 checksum is not verified (the region sector layout already guards length).
fn lz4_block_stream(data: &[u8], limit: Option<usize>) -> Result<Vec<u8>> {
    const MAGIC: &[u8; 8] = b"LZ4Block";
    const HEADER: usize = 21;
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        if limit.is_some_and(|l| out.len() >= l) {
            break;
        }
        if pos + HEADER > data.len() {
            return Err(Error::Region("truncated LZ4 block header".into()));
        }
        if &data[pos..pos + 8] != MAGIC {
            return Err(Error::Region("bad LZ4 block magic".into()));
        }
        let token = data[pos + 8];
        let comp_len = i32::from_le_bytes(data[pos + 9..pos + 13].try_into().unwrap());
        let decomp_len = i32::from_le_bytes(data[pos + 13..pos + 17].try_into().unwrap());
        pos += HEADER;
        if comp_len < 0 || decomp_len < 0 {
            return Err(Error::Region("negative LZ4 block length".into()));
        }
        let (comp_len, decomp_len) = (comp_len as usize, decomp_len as usize);
        if decomp_len == 0 {
            break;
        }
        if pos + comp_len > data.len() {
            return Err(Error::Region("truncated LZ4 block payload".into()));
        }
        let payload = &data[pos..pos + comp_len];
        pos += comp_len;
        match token & 0xF0 {
            0x10 => out.extend_from_slice(payload), // stored
            0x20 => {
                let block = lz4_flex::block::decompress(payload, decomp_len)
                    .map_err(|e| Error::Region(format!("LZ4 decode failed: {e}")))?;
                out.extend_from_slice(&block);
            }
            other => {
                return Err(Error::Region(format!(
                    "unknown LZ4 block method {other:#x}"
                )))
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod test_util {
    use std::io::Write;

    pub fn zlib(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    pub fn gzip(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    /// lz4-java style framing, one compressed block plus the end marker.
    pub fn lz4_framed(data: &[u8]) -> Vec<u8> {
        let comp = lz4_flex::block::compress(data);
        let mut out = Vec::new();
        out.extend(b"LZ4Block");
        out.push(0x20 | 9);
        out.extend((comp.len() as i32).to_le_bytes());
        out.extend((data.len() as i32).to_le_bytes());
        out.extend(0i32.to_le_bytes());
        out.extend(&comp);
        out.extend(b"LZ4Block");
        out.push(0x20 | 9);
        out.extend(0i32.to_le_bytes());
        out.extend(0i32.to_le_bytes());
        out.extend(0i32.to_le_bytes());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::test_util::*;
    use super::*;

    fn sample() -> Vec<u8> {
        (0..20000u32)
            .flat_map(|i| (i % 251).to_le_bytes())
            .collect()
    }

    #[test]
    fn all_codecs_roundtrip() {
        let d = sample();
        assert_eq!(decompress(Compression::None, &d, None).unwrap(), d);
        assert_eq!(decompress(Compression::Zlib, &zlib(&d), None).unwrap(), d);
        assert_eq!(decompress(Compression::Gzip, &gzip(&d), None).unwrap(), d);
        assert_eq!(
            decompress(Compression::Lz4, &lz4_framed(&d), None).unwrap(),
            d
        );
    }

    #[test]
    fn limit_gives_prefix() {
        let d = sample();
        let p = decompress(Compression::Zlib, &zlib(&d), Some(100)).unwrap();
        assert_eq!(p, d[..100]);
        let p = decompress(Compression::Gzip, &gzip(&d), Some(100)).unwrap();
        assert_eq!(p, d[..100]);
    }

    #[test]
    fn bad_ids() {
        assert!(Compression::from_id(0).is_err());
        assert!(Compression::from_id(127).is_err());
        assert_eq!(Compression::from_id(4).unwrap(), Compression::Lz4);
    }
}
