//! Minimal NBT reading.
//!
//! Two layers:
//! * [`Reader`]: zero-copy cursor with fast `skip`, used for streaming chunk parsing.
//! * [`Value`]: small owned tree, only for tiny files such as `level.dat`.
//!
//! Only big-endian Java NBT is supported.

use claudius_core::{Error, Result};
use std::borrow::Cow;

pub const TAG_END: u8 = 0;
pub const TAG_BYTE: u8 = 1;
pub const TAG_SHORT: u8 = 2;
pub const TAG_INT: u8 = 3;
pub const TAG_LONG: u8 = 4;
pub const TAG_FLOAT: u8 = 5;
pub const TAG_DOUBLE: u8 = 6;
pub const TAG_BYTE_ARRAY: u8 = 7;
pub const TAG_STRING: u8 = 8;
pub const TAG_LIST: u8 = 9;
pub const TAG_COMPOUND: u8 = 10;
pub const TAG_INT_ARRAY: u8 = 11;
pub const TAG_LONG_ARRAY: u8 = 12;

const MAX_DEPTH: u32 = 64;

pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub fn position(&self) -> usize {
        self.pos
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or(Error::Truncated)?;
        if end > self.buf.len() {
            return Err(Error::Truncated);
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn i8(&mut self) -> Result<i8> {
        Ok(self.u8()? as i8)
    }
    pub fn i16(&mut self) -> Result<i16> {
        Ok(i16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn f32(&mut self) -> Result<f32> {
        Ok(f32::from_bits(self.i32()? as u32))
    }
    pub fn f64(&mut self) -> Result<f64> {
        Ok(f64::from_bits(self.i64()? as u64))
    }

    /// Length-prefixed string. NBT uses "modified UTF-8"; for the ASCII-only
    /// names we care about this is identical, anything else is read lossily.
    pub fn string(&mut self) -> Result<Cow<'a, str>> {
        let len = self.u16()? as usize;
        Ok(String::from_utf8_lossy(self.take(len)?))
    }

    fn len(&mut self) -> Result<usize> {
        let n = self.i32()?;
        if n < 0 {
            return Err(Error::Nbt(format!("negative length {n}")));
        }
        Ok(n as usize)
    }

    /// Read a byte array payload (after the tag name).
    pub fn byte_array_payload(&mut self) -> Result<Vec<u8>> {
        let n = self.len()?;
        Ok(self.take(n)?.to_vec())
    }

    /// Read `n` big-endian i64 values (long array payload, after the length).
    pub fn long_array_payload(&mut self) -> Result<Vec<i64>> {
        let n = self.len()?;
        let bytes = self.take(n.checked_mul(8).ok_or(Error::Truncated)?)?;
        Ok(bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| i64::from_be_bytes(*c))
            .collect())
    }

    /// Skip the payload of a tag of type `tag` (the cursor is just after the tag name).
    pub fn skip(&mut self, tag: u8) -> Result<()> {
        self.skip_depth(tag, 0)
    }

    fn skip_depth(&mut self, tag: u8, depth: u32) -> Result<()> {
        if depth > MAX_DEPTH {
            return Err(Error::Nbt("nesting too deep".into()));
        }
        match tag {
            TAG_BYTE => self.take(1).map(|_| ()),
            TAG_SHORT => self.take(2).map(|_| ()),
            TAG_INT | TAG_FLOAT => self.take(4).map(|_| ()),
            TAG_LONG | TAG_DOUBLE => self.take(8).map(|_| ()),
            TAG_BYTE_ARRAY => {
                let n = self.len()?;
                self.take(n).map(|_| ())
            }
            TAG_STRING => {
                let n = self.u16()? as usize;
                self.take(n).map(|_| ())
            }
            TAG_INT_ARRAY => {
                let n = self.len()?;
                self.take(n.checked_mul(4).ok_or(Error::Truncated)?)
                    .map(|_| ())
            }
            TAG_LONG_ARRAY => {
                let n = self.len()?;
                self.take(n.checked_mul(8).ok_or(Error::Truncated)?)
                    .map(|_| ())
            }
            TAG_LIST => {
                let elem = self.u8()?;
                let n = self.len()?;
                match elem {
                    TAG_END => Ok(()),
                    TAG_BYTE => self.take(n).map(|_| ()),
                    TAG_SHORT => self
                        .take(n.checked_mul(2).ok_or(Error::Truncated)?)
                        .map(|_| ()),
                    TAG_INT | TAG_FLOAT => self
                        .take(n.checked_mul(4).ok_or(Error::Truncated)?)
                        .map(|_| ()),
                    TAG_LONG | TAG_DOUBLE => self
                        .take(n.checked_mul(8).ok_or(Error::Truncated)?)
                        .map(|_| ()),
                    _ => {
                        for _ in 0..n {
                            self.skip_depth(elem, depth + 1)?;
                        }
                        Ok(())
                    }
                }
            }
            TAG_COMPOUND => {
                loop {
                    let t = self.u8()?;
                    if t == TAG_END {
                        return Ok(());
                    }
                    let n = self.u16()? as usize;
                    self.take(n)?; // name
                    self.skip_depth(t, depth + 1)?;
                }
            }
            other => Err(Error::Nbt(format!("unknown tag id {other}"))),
        }
    }

    /// Read the root tag header; returns its type. The root name is discarded.
    pub fn root(&mut self) -> Result<u8> {
        let t = self.u8()?;
        if t == TAG_END {
            return Err(Error::Nbt("empty root".into()));
        }
        let _name = self.string()?;
        Ok(t)
    }

    /// Next compound entry: `Some((tag, name))`, or `None` at the end marker.
    pub fn next_entry(&mut self) -> Result<Option<(u8, Cow<'a, str>)>> {
        let t = self.u8()?;
        if t == TAG_END {
            return Ok(None);
        }
        Ok(Some((t, self.string()?)))
    }

    /// List header: (element tag, length).
    pub fn list_header(&mut self) -> Result<(u8, usize)> {
        let t = self.u8()?;
        let n = self.len()?;
        Ok((t, n))
    }

    pub fn value(&mut self, tag: u8) -> Result<Value> {
        self.value_depth(tag, 0)
    }

    fn value_depth(&mut self, tag: u8, depth: u32) -> Result<Value> {
        if depth > MAX_DEPTH {
            return Err(Error::Nbt("nesting too deep".into()));
        }
        Ok(match tag {
            TAG_BYTE => Value::Byte(self.i8()?),
            TAG_SHORT => Value::Short(self.i16()?),
            TAG_INT => Value::Int(self.i32()?),
            TAG_LONG => Value::Long(self.i64()?),
            TAG_FLOAT => Value::Float(self.f32()?),
            TAG_DOUBLE => Value::Double(self.f64()?),
            TAG_BYTE_ARRAY => {
                let n = self.len()?;
                Value::ByteArray(self.take(n)?.to_vec())
            }
            TAG_STRING => Value::String(self.string()?.into_owned()),
            TAG_INT_ARRAY => {
                let n = self.len()?;
                let b = self.take(n.checked_mul(4).ok_or(Error::Truncated)?)?;
                Value::IntArray(
                    b.as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| i32::from_be_bytes(*c))
                        .collect(),
                )
            }
            TAG_LONG_ARRAY => Value::LongArray(self.long_array_payload()?),
            TAG_LIST => {
                let (elem, n) = self.list_header()?;
                let mut v = Vec::new();
                for _ in 0..n {
                    v.push(self.value_depth(elem, depth + 1)?);
                }
                Value::List(v)
            }
            TAG_COMPOUND => {
                let mut v = Vec::new();
                while let Some((t, name)) = self.next_entry()? {
                    v.push((name.into_owned(), self.value_depth(t, depth + 1)?));
                }
                Value::Compound(v)
            }
            other => return Err(Error::Nbt(format!("unknown tag id {other}"))),
        })
    }
}

/// Owned NBT tree. Only meant for small files (`level.dat`).
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    ByteArray(Vec<u8>),
    String(String),
    List(Vec<Value>),
    Compound(Vec<(String, Value)>),
    IntArray(Vec<i32>),
    LongArray(Vec<i64>),
}

impl Value {
    /// Parse a complete NBT document (root tag + name + payload).
    pub fn parse_document(buf: &[u8]) -> Result<Value> {
        let mut r = Reader::new(buf);
        let t = r.root()?;
        r.value(t)
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Compound(v) => v.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Follow a path of compound keys.
    pub fn path(&self, keys: &[&str]) -> Option<&Value> {
        keys.iter().try_fold(self, |v, k| v.get(k))
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        Some(match self {
            Value::Byte(v) => *v as i64,
            Value::Short(v) => *v as i64,
            Value::Int(v) => *v as i64,
            Value::Long(v) => *v,
            _ => return None,
        })
    }

    /// Human-readable dump with arrays abbreviated (for `info --dump-level-dat`).
    pub fn dump(&self) -> String {
        let mut s = String::new();
        self.dump_into(&mut s, 0);
        s
    }

    fn dump_into(&self, out: &mut String, indent: usize) {
        let pad = "  ".repeat(indent);
        match self {
            Value::Compound(v) => {
                for (k, v) in v {
                    match v {
                        Value::Compound(_) | Value::List(_) => {
                            out.push_str(&format!("{pad}{k}:\n"));
                            v.dump_into(out, indent + 1);
                        }
                        _ => {
                            out.push_str(&format!("{pad}{k}: "));
                            v.dump_into(out, 0);
                        }
                    }
                }
            }
            Value::List(v) => {
                for (i, e) in v.iter().enumerate().take(16) {
                    out.push_str(&format!("{pad}[{i}] "));
                    match e {
                        Value::Compound(_) | Value::List(_) => {
                            out.push('\n');
                            e.dump_into(out, indent + 1);
                        }
                        _ => e.dump_into(out, 0),
                    }
                }
                if v.len() > 16 {
                    out.push_str(&format!("{pad}... ({} entries)\n", v.len()));
                }
            }
            Value::Byte(v) => out.push_str(&format!("{v}b\n")),
            Value::Short(v) => out.push_str(&format!("{v}s\n")),
            Value::Int(v) => out.push_str(&format!("{v}\n")),
            Value::Long(v) => out.push_str(&format!("{v}L\n")),
            Value::Float(v) => out.push_str(&format!("{v}f\n")),
            Value::Double(v) => out.push_str(&format!("{v}d\n")),
            Value::String(v) => out.push_str(&format!("{v:?}\n")),
            Value::ByteArray(v) => out.push_str(&format!("<{} bytes>\n", v.len())),
            Value::IntArray(v) => out.push_str(&format!("<{} ints>\n", v.len())),
            Value::LongArray(v) => out.push_str(&format!("<{} longs>\n", v.len())),
        }
    }
}

/// Tiny NBT writer used by tests (kept in the crate so other modules' tests can reuse it).
#[cfg(test)]
pub mod writer {
    pub fn name(out: &mut Vec<u8>, tag: u8, n: &str) {
        out.push(tag);
        out.extend((n.len() as u16).to_be_bytes());
        out.extend(n.as_bytes());
    }
    pub fn int(out: &mut Vec<u8>, n: &str, v: i32) {
        name(out, 3, n);
        out.extend(v.to_be_bytes());
    }
    pub fn byte(out: &mut Vec<u8>, n: &str, v: i8) {
        name(out, 1, n);
        out.push(v as u8);
    }
    pub fn string(out: &mut Vec<u8>, n: &str, v: &str) {
        name(out, 8, n);
        out.extend((v.len() as u16).to_be_bytes());
        out.extend(v.as_bytes());
    }
    pub fn long_array(out: &mut Vec<u8>, n: &str, v: &[i64]) {
        name(out, 12, n);
        out.extend((v.len() as i32).to_be_bytes());
        for x in v {
            out.extend(x.to_be_bytes());
        }
    }
    pub fn list_header(out: &mut Vec<u8>, n: &str, elem: u8, len: usize) {
        name(out, 9, n);
        out.push(elem);
        out.extend((len as i32).to_be_bytes());
    }
    pub fn compound_start(out: &mut Vec<u8>, n: &str) {
        name(out, 10, n);
    }
    pub fn end(out: &mut Vec<u8>) {
        out.push(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_and_skip_agree() {
        let mut b = Vec::new();
        writer::compound_start(&mut b, "");
        writer::int(&mut b, "a", 7);
        writer::compound_start(&mut b, "inner");
        writer::string(&mut b, "s", "hi");
        writer::long_array(&mut b, "l", &[1, 2, 3]);
        writer::end(&mut b);
        writer::list_header(&mut b, "list", 10, 2);
        writer::byte(&mut b, "x", 1);
        writer::end(&mut b);
        writer::byte(&mut b, "x", 2);
        writer::end(&mut b);
        writer::int(&mut b, "z", 9);
        writer::end(&mut b);

        let v = Value::parse_document(&b).unwrap();
        assert_eq!(v.get("a").and_then(Value::as_i64), Some(7));
        assert_eq!(v.path(&["inner", "s"]).and_then(Value::as_str), Some("hi"));
        assert_eq!(v.get("z").and_then(Value::as_i64), Some(9));

        // Skipping the whole root must consume exactly all bytes.
        let mut r = Reader::new(&b);
        let t = r.root().unwrap();
        r.skip(t).unwrap();
        assert_eq!(r.position(), b.len());
    }

    #[test]
    fn truncated_is_reported() {
        let mut b = Vec::new();
        writer::compound_start(&mut b, "");
        writer::int(&mut b, "a", 7);
        b.truncate(b.len() - 2);
        let mut r = Reader::new(&b);
        let t = r.root().unwrap();
        assert!(matches!(r.skip(t), Err(Error::Truncated)));
    }
}
