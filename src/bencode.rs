//! Zero-copy bencode decoder/encoder.
use core::fmt;
use core::ops::Range;

const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value<'a> {
    Int(i64),
    Bytes(&'a [u8]),
    List(Vec<Value<'a>>),
    /// Kept as an ordered vector: torrent dicts are tiny, so linear lookup beats hashing.
    Dict(Vec<(&'a [u8], Value<'a>)>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    UnexpectedEof,
    Invalid(&'static str, usize),
    TooDeep,
    TrailingData(usize),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::UnexpectedEof => write!(f, "unexpected end of input"),
            Error::Invalid(m, at) => write!(f, "invalid bencode at byte {at}: {m}"),
            Error::TooDeep => write!(f, "nesting too deep"),
            Error::TrailingData(at) => write!(f, "trailing data at byte {at}"),
        }
    }
}
impl std::error::Error for Error {}

impl<'a> Value<'a> {
    pub fn as_int(&self) -> Option<i64> {
        if let Value::Int(n) = self {
            Some(*n)
        } else {
            None
        }
    }
    pub fn as_bytes(&self) -> Option<&'a [u8]> {
        if let Value::Bytes(b) = self {
            Some(b)
        } else {
            None
        }
    }
    pub fn as_list(&self) -> Option<&[Value<'a>]> {
        if let Value::List(l) = self {
            Some(l)
        } else {
            None
        }
    }
    pub fn as_dict(&self) -> Option<&[(&'a [u8], Value<'a>)]> {
        if let Value::Dict(d) = self {
            Some(d)
        } else {
            None
        }
    }
    /// Look up `key` if this is a dict.
    pub fn get(&self, key: &[u8]) -> Option<&Value<'a>> {
        self.as_dict()?.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
    }
}

struct Parser<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    #[inline]
    fn peek(&self) -> Option<u8> {
        self.buf.get(self.pos).copied()
    }

    /// Parse digits up to `term` (consumed). Rejects leading zeros and "-0".
    fn int_until(&mut self, term: u8) -> Result<i64, Error> {
        let neg = self.peek() == Some(b'-');
        if neg {
            self.pos += 1;
        }
        let ds = self.pos;
        let mut n: i64 = 0; // accumulated negatively so i64::MIN is representable
        loop {
            let b = self.peek().ok_or(Error::UnexpectedEof)?;
            if b == term {
                break;
            }
            if !b.is_ascii_digit() {
                return Err(Error::Invalid("non-digit in integer", self.pos));
            }
            n = n
                .checked_mul(10)
                .and_then(|n| n.checked_sub((b - b'0') as i64))
                .ok_or(Error::Invalid("integer overflow", self.pos))?;
            self.pos += 1;
        }
        let digits = self.pos - ds;
        if digits == 0 {
            return Err(Error::Invalid("empty integer", self.pos));
        }
        if digits > 1 && self.buf[ds] == b'0' {
            return Err(Error::Invalid("leading zero", ds));
        }
        if neg && self.buf[ds] == b'0' {
            return Err(Error::Invalid("negative zero", ds));
        }
        self.pos += 1; // terminator
        if neg {
            Ok(n)
        } else {
            n.checked_neg().ok_or(Error::Invalid("integer overflow", ds))
        }
    }

    fn bytes(&mut self) -> Result<&'a [u8], Error> {
        let at = self.pos;
        if self.peek() == Some(b'-') {
            return Err(Error::Invalid("negative length", at));
        }
        let len = self.int_until(b':')? as usize;
        let end = self.pos.checked_add(len).ok_or(Error::Invalid("length overflow", at))?;
        let s = self.buf.get(self.pos..end).ok_or(Error::UnexpectedEof)?;
        self.pos = end;
        Ok(s)
    }

    fn value(&mut self, depth: usize) -> Result<Value<'a>, Error> {
        if depth > MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        match self.peek().ok_or(Error::UnexpectedEof)? {
            b'i' => {
                self.pos += 1;
                Ok(Value::Int(self.int_until(b'e')?))
            }
            b'l' => {
                self.pos += 1;
                let mut v = Vec::new();
                while self.peek().ok_or(Error::UnexpectedEof)? != b'e' {
                    v.push(self.value(depth + 1)?);
                }
                self.pos += 1;
                Ok(Value::List(v))
            }
            b'd' => {
                self.pos += 1;
                let mut v = Vec::new();
                loop {
                    match self.peek().ok_or(Error::UnexpectedEof)? {
                        b'e' => break,
                        b'0'..=b'9' => {
                            let k = self.bytes()?;
                            let val = self.value(depth + 1)?;
                            v.push((k, val));
                        }
                        _ => return Err(Error::Invalid("dict key must be a string", self.pos)),
                    }
                }
                self.pos += 1;
                Ok(Value::Dict(v))
            }
            b'0'..=b'9' => Ok(Value::Bytes(self.bytes()?)),
            _ => Err(Error::Invalid("unexpected byte", self.pos)),
        }
    }
}

/// Decode a complete document; trailing bytes are an error.
pub fn decode(input: &[u8]) -> Result<Value<'_>, Error> {
    let (v, used) = decode_prefix(input)?;
    if used != input.len() {
        return Err(Error::TrailingData(used));
    }
    Ok(v)
}

/// Decode one value from the start of `input`, returning bytes consumed.
pub fn decode_prefix(input: &[u8]) -> Result<(Value<'_>, usize), Error> {
    let mut p = Parser { buf: input, pos: 0 };
    let v = p.value(0)?;
    Ok((v, p.pos))
}

/// Byte range of the value stored under `key` in the top-level dict.
/// Needed for the infohash, which is the SHA-1 of the *original* bytes of `info`.
pub fn top_level_span(input: &[u8], key: &[u8]) -> Result<Option<Range<usize>>, Error> {
    let mut p = Parser { buf: input, pos: 0 };
    if p.peek() != Some(b'd') {
        return Err(Error::Invalid("expected dict", 0));
    }
    p.pos += 1;
    loop {
        match p.peek().ok_or(Error::UnexpectedEof)? {
            b'e' => return Ok(None),
            b'0'..=b'9' => {
                let k = p.bytes()?;
                let start = p.pos;
                p.value(1)?;
                if k == key {
                    return Ok(Some(start..p.pos));
                }
            }
            _ => return Err(Error::Invalid("dict key must be a string", p.pos)),
        }
    }
}

pub fn encode_into(v: &Value<'_>, out: &mut Vec<u8>) {
    match v {
        Value::Int(n) => {
            out.push(b'i');
            out.extend_from_slice(n.to_string().as_bytes());
            out.push(b'e');
        }
        Value::Bytes(b) => {
            out.extend_from_slice(b.len().to_string().as_bytes());
            out.push(b':');
            out.extend_from_slice(b);
        }
        Value::List(l) => {
            out.push(b'l');
            l.iter().for_each(|x| encode_into(x, out));
            out.push(b'e');
        }
        Value::Dict(d) => {
            out.push(b'd');
            for (k, x) in d {
                out.extend_from_slice(k.len().to_string().as_bytes());
                out.push(b':');
                out.extend_from_slice(k);
                encode_into(x, out);
            }
            out.push(b'e');
        }
    }
}

pub fn encode(v: &Value<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    encode_into(v, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ints() {
        assert_eq!(decode(b"i42e"), Ok(Value::Int(42)));
        assert_eq!(decode(b"i-7e"), Ok(Value::Int(-7)));
        assert_eq!(decode(b"i0e"), Ok(Value::Int(0)));
        assert_eq!(decode(b"i9223372036854775807e"), Ok(Value::Int(i64::MAX)));
        assert_eq!(decode(b"i-9223372036854775808e"), Ok(Value::Int(i64::MIN)));
    }

    #[test]
    fn rejects_bad_ints() {
        for bad in [&b"i-0e"[..], b"i03e", b"ie", b"i-e", b"i1x2e", b"i9223372036854775808e", b"i42"] {
            assert!(decode(bad).is_err(), "{:?}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn bytes_and_containers() {
        assert_eq!(decode(b"4:spam"), Ok(Value::Bytes(b"spam")));
        assert_eq!(decode(b"0:"), Ok(Value::Bytes(b"")));
        let v = decode(b"d3:cow3:moo4:spaml1:a1:bee").unwrap();
        assert_eq!(v.get(b"cow").unwrap().as_bytes(), Some(&b"moo"[..]));
        assert_eq!(v.get(b"spam").unwrap().as_list().unwrap().len(), 2);
    }

    #[test]
    fn rejects_malformed() {
        for bad in
            [&b"4:spa"[..], b"-1:x", b"l", b"d1:ae", b"di1ei2ee", b"x", b"", b"i1ei2e", b"99999999999999999999:x"]
        {
            assert!(decode(bad).is_err(), "{:?}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn depth_limit() {
        let deep = [vec![b'l'; 200], vec![b'e'; 200]].concat();
        assert_eq!(decode(&deep), Err(Error::TooDeep));
    }

    #[test]
    fn roundtrip() {
        let src = b"d1:ai1e1:bl1:x1:ye1:cd1:zi-5eee";
        assert_eq!(encode(&decode(src).unwrap()), src);
    }

    #[test]
    fn span_of_key() {
        let src = b"d4:infod1:ai1ee3:zzzi9ee";
        let r = top_level_span(src, b"info").unwrap().unwrap();
        assert_eq!(&src[r], b"d1:ai1ee");
        assert_eq!(top_level_span(src, b"nope").unwrap(), None);
    }
}
