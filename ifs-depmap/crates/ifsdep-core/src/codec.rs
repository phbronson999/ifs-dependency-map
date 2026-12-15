//! A small binary encoding for caching parsed files on disk (std only, no serde).
//!
//! Numbers are LEB128 varints, strings are a length and UTF-8 bytes, `Option` and `Vec` carry
//! a tag or a length. Structs list every field through `codec_struct!`, so adding a field
//! without encoding it doesn't compile. The format is only read back by the same build that
//! wrote it (the cache header carries the version), so it needs no compatibility rules.

use std::path::PathBuf;

pub struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Reader { bytes, at: 0 }
    }

    fn byte(&mut self) -> Result<u8, String> {
        let b = *self.bytes.get(self.at).ok_or("cache ends early")?;
        self.at += 1;
        Ok(b)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.at.checked_add(n).filter(|&e| e <= self.bytes.len()).ok_or("cache ends early")?;
        let s = &self.bytes[self.at..end];
        self.at = end;
        Ok(s)
    }

    /// The next `n` bytes, as they are.
    pub fn take_bytes(&mut self, n: usize) -> Result<&'a [u8], String> {
        self.take(n)
    }

    pub fn at_end(&self) -> bool {
        self.at == self.bytes.len()
    }
}

pub trait Codec: Sized {
    fn enc(&self, w: &mut Vec<u8>);
    fn dec(r: &mut Reader) -> Result<Self, String>;
}

impl Codec for u64 {
    fn enc(&self, w: &mut Vec<u8>) {
        let mut v = *self;
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                w.push(b);
                return;
            }
            w.push(b | 0x80);
        }
    }
    fn dec(r: &mut Reader) -> Result<Self, String> {
        let (mut v, mut shift) = (0u64, 0);
        loop {
            let b = r.byte()?;
            if shift > 63 {
                return Err("bad number in cache".into());
            }
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
            shift += 7;
        }
    }
}

impl Codec for usize {
    fn enc(&self, w: &mut Vec<u8>) {
        (*self as u64).enc(w)
    }
    fn dec(r: &mut Reader) -> Result<Self, String> {
        usize::try_from(u64::dec(r)?).map_err(|e| e.to_string())
    }
}

impl Codec for u32 {
    fn enc(&self, w: &mut Vec<u8>) {
        u64::from(*self).enc(w)
    }
    fn dec(r: &mut Reader) -> Result<Self, String> {
        u32::try_from(u64::dec(r)?).map_err(|e| e.to_string())
    }
}

impl Codec for bool {
    fn enc(&self, w: &mut Vec<u8>) {
        w.push(u8::from(*self))
    }
    fn dec(r: &mut Reader) -> Result<Self, String> {
        Ok(r.byte()? != 0)
    }
}

impl Codec for String {
    fn enc(&self, w: &mut Vec<u8>) {
        self.len().enc(w);
        w.extend_from_slice(self.as_bytes());
    }
    fn dec(r: &mut Reader) -> Result<Self, String> {
        let n = usize::dec(r)?;
        String::from_utf8(r.take(n)?.to_vec()).map_err(|e| e.to_string())
    }
}

impl Codec for PathBuf {
    fn enc(&self, w: &mut Vec<u8>) {
        self.to_string_lossy().into_owned().enc(w)
    }
    fn dec(r: &mut Reader) -> Result<Self, String> {
        Ok(PathBuf::from(String::dec(r)?))
    }
}

impl<T: Codec> Codec for Option<T> {
    fn enc(&self, w: &mut Vec<u8>) {
        match self {
            None => w.push(0),
            Some(v) => {
                w.push(1);
                v.enc(w);
            }
        }
    }
    fn dec(r: &mut Reader) -> Result<Self, String> {
        Ok(if r.byte()? == 0 { None } else { Some(T::dec(r)?) })
    }
}

impl<T: Codec> Codec for Vec<T> {
    fn enc(&self, w: &mut Vec<u8>) {
        self.len().enc(w);
        for v in self {
            v.enc(w);
        }
    }
    fn dec(r: &mut Reader) -> Result<Self, String> {
        let n = usize::dec(r)?;
        // Each item takes at least a byte: a bad length can't ask for more than the cache holds.
        let mut out = Vec::with_capacity(n.min(r.bytes.len() - r.at));
        for _ in 0..n {
            out.push(T::dec(r)?);
        }
        Ok(out)
    }
}

impl<A: Codec, B: Codec> Codec for (A, B) {
    fn enc(&self, w: &mut Vec<u8>) {
        self.0.enc(w);
        self.1.enc(w);
    }
    fn dec(r: &mut Reader) -> Result<Self, String> {
        Ok((A::dec(r)?, B::dec(r)?))
    }
}

impl<A: Codec, B: Codec, C: Codec> Codec for (A, B, C) {
    fn enc(&self, w: &mut Vec<u8>) {
        self.0.enc(w);
        self.1.enc(w);
        self.2.enc(w);
    }
    fn dec(r: &mut Reader) -> Result<Self, String> {
        Ok((A::dec(r)?, B::dec(r)?, C::dec(r)?))
    }
}

impl<T: Codec, E: Codec> Codec for Result<T, E> {
    fn enc(&self, w: &mut Vec<u8>) {
        match self {
            Ok(v) => {
                w.push(0);
                v.enc(w);
            }
            Err(e) => {
                w.push(1);
                e.enc(w);
            }
        }
    }
    fn dec(r: &mut Reader) -> Result<Self, String> {
        Ok(if r.byte()? == 0 { Ok(T::dec(r)?) } else { Err(E::dec(r)?) })
    }
}

/// `codec_struct!(Type { field, field, ... })`: every field, in any order.
#[macro_export]
macro_rules! codec_struct {
    ($t:ty { $($f:ident),* $(,)? }) => {
        impl $crate::codec::Codec for $t {
            fn enc(&self, w: &mut Vec<u8>) {
                $( $crate::codec::Codec::enc(&self.$f, w); )*
            }
            fn dec(r: &mut $crate::codec::Reader) -> Result<Self, String> {
                Ok(Self { $( $f: $crate::codec::Codec::dec(r)?, )* })
            }
        }
    };
}

/// `codec_enum!(Type { A, B, ... })` for enums without data: every variant.
#[macro_export]
macro_rules! codec_enum {
    ($t:ident { $($v:ident),* $(,)? }) => {
        impl $crate::codec::Codec for $t {
            fn enc(&self, w: &mut Vec<u8>) {
                let all = [$($t::$v),*];
                let i = all.iter().position(|x| x == self).expect("every variant is listed");
                $crate::codec::Codec::enc(&i, w);
            }
            fn dec(r: &mut $crate::codec::Reader) -> Result<Self, String> {
                let all = [$($t::$v),*];
                let i: usize = $crate::codec::Codec::dec(r)?;
                all.get(i).copied().ok_or_else(|| format!("bad {} in cache", stringify!($t)))
            }
        }
    };
}
