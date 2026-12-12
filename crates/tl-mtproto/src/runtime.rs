//! Hand-written TL runtime: traits, cursor, primitive encodings (m1 §2, §6.2).

use crate::pretty::PrettyValue;

/// Boxed vector constructor id.
pub const VECTOR_ID: u32 = 0x1cb5_c415;
/// `boolTrue` constructor id.
pub const BOOL_TRUE_ID: u32 = 0x9972_75b5;
/// `boolFalse` constructor id.
pub const BOOL_FALSE_ID: u32 = 0xbc79_9737;

/// Error while decoding TL bytes. Decoding never panics on malformed input.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeserializeError {
    /// Not enough bytes.
    #[error("unexpected end of input: needed {needed} bytes at offset {at}")]
    UnexpectedEof {
        /// Bytes needed.
        needed: usize,
        /// Offset where the read started.
        at: usize,
    },
    /// Constructor id not valid for the expected type.
    #[error("unexpected constructor {id:#010x} for {expected_type}")]
    UnexpectedConstructor {
        /// Id read.
        id: u32,
        /// Expected TL type.
        expected_type: &'static str,
    },
    /// Invalid `Bool` id.
    #[error("invalid Bool constructor {0:#010x}")]
    InvalidBool(u32),
    /// Negative vector length.
    #[error("negative vector length {0}")]
    NegativeLength(i32),
    /// Reserved tl-bytes prefix 255.
    #[error("invalid bytes prefix {0}")]
    InvalidBytesPrefix(u8),
    /// Bytes left after a complete object.
    #[error("{0} trailing bytes")]
    TrailingBytes(usize),
}

/// A read cursor over untrusted bytes.
#[derive(Debug, Clone)]
pub struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    /// New cursor at offset 0.
    #[must_use]
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// Current offset.
    #[must_use]
    pub fn position(&self) -> usize {
        self.pos
    }

    /// Bytes not yet read.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    /// The unread tail.
    #[must_use]
    pub fn rest(&self) -> &'a [u8] {
        self.buf.get(self.pos..).unwrap_or_default()
    }

    /// Reads `n` bytes.
    ///
    /// # Errors
    /// [`DeserializeError::UnexpectedEof`] when fewer than `n` bytes remain.
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], DeserializeError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or(DeserializeError::UnexpectedEof {
                needed: n,
                at: self.pos,
            })?;
        let out = self
            .buf
            .get(self.pos..end)
            .ok_or(DeserializeError::UnexpectedEof {
                needed: n,
                at: self.pos,
            })?;
        self.pos = end;
        Ok(out)
    }

    /// Reads a fixed array.
    ///
    /// # Errors
    /// On end of input.
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], DeserializeError> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    /// Reads a little-endian u32.
    ///
    /// # Errors
    /// On end of input.
    pub fn u32(&mut self) -> Result<u32, DeserializeError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    /// Peeks a little-endian u32 without advancing.
    ///
    /// # Errors
    /// On end of input.
    pub fn peek_u32(&self) -> Result<u32, DeserializeError> {
        self.clone().u32()
    }

    /// Reads tl-bytes (m1 §2.1).
    ///
    /// # Errors
    /// On end of input or reserved prefix.
    pub fn tl_bytes(&mut self) -> Result<&'a [u8], DeserializeError> {
        let first = self.take(1)?.first().copied().unwrap_or_default();
        let (len, header) = match first {
            255 => return Err(DeserializeError::InvalidBytesPrefix(first)),
            254 => {
                let b = self.take(3)?;
                let len = b
                    .iter()
                    .rev()
                    .fold(0usize, |acc, &x| (acc << 8) | usize::from(x));
                (len, 4usize)
            }
            n => (usize::from(n), 1usize),
        };
        let data = self.take(len)?;
        let total = header.wrapping_add(len);
        let pad = total.wrapping_neg() & 3;
        self.take(pad)?;
        Ok(data)
    }

    /// Ensures all input was consumed.
    ///
    /// # Errors
    /// [`DeserializeError::TrailingBytes`].
    pub fn finish(&self) -> Result<(), DeserializeError> {
        match self.remaining() {
            0 => Ok(()),
            n => Err(DeserializeError::TrailingBytes(n)),
        }
    }
}

/// Writes tl-bytes (m1 §2.1). Lengths above 2^24-1 are a programming error and are truncated
/// to the 24-bit length field (Telegram rejects them anyway).
pub fn write_tl_bytes(buf: &mut Vec<u8>, data: &[u8]) {
    let len = data.len();
    let header: usize = if len <= 253 {
        buf.push(u8::try_from(len).unwrap_or(0));
        1
    } else {
        buf.push(254);
        let l = u32::try_from(len).unwrap_or(u32::MAX).to_le_bytes();
        buf.extend_from_slice(l.get(..3).unwrap_or_default());
        4
    };
    buf.extend_from_slice(data);
    let pad = header.wrapping_add(len).wrapping_neg() & 3;
    buf.extend(std::iter::repeat_n(0u8, pad));
}

/// Types with a TL encoding.
pub trait Serializable {
    /// Appends the encoding (boxed for enums and functions, primitives as-is).
    fn serialize(&self, buf: &mut Vec<u8>);

    /// Encodes into a new buffer.
    fn to_bytes(&self) -> Vec<u8> {
        let mut v = Vec::new();
        self.serialize(&mut v);
        v
    }
}

/// Types decodable from TL.
pub trait Deserializable: Sized {
    /// Decodes from the cursor.
    ///
    /// # Errors
    /// On malformed input.
    fn deserialize(c: &mut Cursor<'_>) -> Result<Self, DeserializeError>;

    /// Decodes a complete buffer (no trailing bytes allowed).
    ///
    /// # Errors
    /// On malformed input or trailing bytes.
    fn from_bytes(b: &[u8]) -> Result<Self, DeserializeError> {
        let mut c = Cursor::new(b);
        let v = Self::deserialize(&mut c)?;
        c.finish()?;
        Ok(v)
    }
}

/// Types with a constructor id.
pub trait Identifiable {
    /// Constructor id.
    const CONSTRUCTOR_ID: u32;
}

/// A remote procedure with its return type.
pub trait RemoteCall: Serializable {
    /// Decoded response type.
    type Return: Deserializable;
}

/// Reflection behind `to_dict()`, `str()` and `stringify()`.
pub trait TlReflect {
    /// Converts to a value tree.
    fn reflect(&self) -> PrettyValue;
}

/// Marker for types that may be elements of a boxed `Vector<T>` (everything except `u8`).
pub trait VectorElem {}

macro_rules! prim {
    ($t:ty, $n:expr, $fmt:expr) => {
        impl Serializable for $t {
            fn serialize(&self, buf: &mut Vec<u8>) {
                buf.extend_from_slice(&self.to_le_bytes());
            }
        }
        impl Deserializable for $t {
            fn deserialize(c: &mut Cursor<'_>) -> Result<Self, DeserializeError> {
                Ok(<$t>::from_le_bytes(c.array::<$n>()?))
            }
        }
        impl TlReflect for $t {
            fn reflect(&self) -> PrettyValue {
                #[allow(clippy::redundant_closure_call)]
                ($fmt)(*self)
            }
        }
        impl VectorElem for $t {}
    };
}

prim!(i32, 4, |v: i32| PrettyValue::Int(i64::from(v)));
prim!(u32, 4, |v: u32| PrettyValue::Int(i64::from(v)));
prim!(i64, 8, PrettyValue::Int);
prim!(f64, 8, PrettyValue::Float);

impl Serializable for bool {
    fn serialize(&self, buf: &mut Vec<u8>) {
        let id = if *self { BOOL_TRUE_ID } else { BOOL_FALSE_ID };
        buf.extend_from_slice(&id.to_le_bytes());
    }
}
impl Deserializable for bool {
    fn deserialize(c: &mut Cursor<'_>) -> Result<Self, DeserializeError> {
        match c.u32()? {
            BOOL_TRUE_ID => Ok(true),
            BOOL_FALSE_ID => Ok(false),
            id => Err(DeserializeError::InvalidBool(id)),
        }
    }
}
impl TlReflect for bool {
    fn reflect(&self) -> PrettyValue {
        PrettyValue::Bool(*self)
    }
}
impl VectorElem for bool {}

impl<const N: usize> Serializable for [u8; N] {
    fn serialize(&self, buf: &mut Vec<u8>) {
        buf.extend_from_slice(self);
    }
}
impl<const N: usize> Deserializable for [u8; N] {
    fn deserialize(c: &mut Cursor<'_>) -> Result<Self, DeserializeError> {
        c.array()
    }
}
impl<const N: usize> TlReflect for [u8; N] {
    fn reflect(&self) -> PrettyValue {
        // int128/int256 are shown as little-endian signed integers.
        PrettyValue::BigInt(crate::pretty::le_signed_to_decimal(self))
    }
}
impl<const N: usize> VectorElem for [u8; N] {}

impl Serializable for String {
    fn serialize(&self, buf: &mut Vec<u8>) {
        write_tl_bytes(buf, self.as_bytes());
    }
}
impl Deserializable for String {
    fn deserialize(c: &mut Cursor<'_>) -> Result<Self, DeserializeError> {
        Ok(String::from_utf8_lossy(c.tl_bytes()?).into_owned())
    }
}
impl TlReflect for String {
    fn reflect(&self) -> PrettyValue {
        PrettyValue::Str(self.clone())
    }
}
impl VectorElem for String {}

impl Serializable for Vec<u8> {
    fn serialize(&self, buf: &mut Vec<u8>) {
        write_tl_bytes(buf, self);
    }
}
impl Deserializable for Vec<u8> {
    fn deserialize(c: &mut Cursor<'_>) -> Result<Self, DeserializeError> {
        Ok(c.tl_bytes()?.to_vec())
    }
}
impl TlReflect for Vec<u8> {
    fn reflect(&self) -> PrettyValue {
        PrettyValue::Bytes(self.clone())
    }
}
impl VectorElem for Vec<u8> {}

/// Minimum encoded size of one element, used to cap pre-allocation on untrusted counts.
const MIN_ELEM: usize = 4;

/// Reads a vector element count (rejects negative counts).
///
/// # Errors
/// On end of input or a negative count.
pub fn read_count(c: &mut Cursor<'_>) -> Result<usize, DeserializeError> {
    let n = i32::deserialize(c)?;
    usize::try_from(n).map_err(|_| DeserializeError::NegativeLength(n))
}

/// Pre-allocation cap for `n` untrusted elements.
#[must_use]
pub fn capacity_for(n: usize, c: &Cursor<'_>) -> usize {
    n.min(c.remaining() / MIN_ELEM)
}

/// Writes a vector element count.
pub fn write_count(buf: &mut Vec<u8>, n: usize) {
    i32::try_from(n).unwrap_or(i32::MAX).serialize(buf);
}

/// Reads and checks the boxed vector id.
///
/// # Errors
/// On a different constructor id.
pub fn expect_vector(c: &mut Cursor<'_>) -> Result<(), DeserializeError> {
    match c.u32()? {
        VECTOR_ID => Ok(()),
        id => Err(DeserializeError::UnexpectedConstructor {
            id,
            expected_type: "Vector",
        }),
    }
}

impl<T: Serializable + VectorElem> Serializable for Vec<T> {
    fn serialize(&self, buf: &mut Vec<u8>) {
        buf.extend_from_slice(&VECTOR_ID.to_le_bytes());
        RawVec::serialize_slice(self, buf);
    }
}
impl<T: Deserializable + VectorElem> Deserializable for Vec<T> {
    fn deserialize(c: &mut Cursor<'_>) -> Result<Self, DeserializeError> {
        let id = c.u32()?;
        if id != VECTOR_ID {
            return Err(DeserializeError::UnexpectedConstructor {
                id,
                expected_type: "Vector",
            });
        }
        Ok(RawVec::<T>::deserialize(c)?.0)
    }
}
impl<T: TlReflect + VectorElem> TlReflect for Vec<T> {
    fn reflect(&self) -> PrettyValue {
        PrettyValue::List(self.iter().map(TlReflect::reflect).collect())
    }
}
impl<T: VectorElem> VectorElem for Vec<T> {}

impl<T: Serializable + ?Sized> Serializable for Box<T> {
    fn serialize(&self, buf: &mut Vec<u8>) {
        (**self).serialize(buf);
    }
}
impl<T: Deserializable> Deserializable for Box<T> {
    fn deserialize(c: &mut Cursor<'_>) -> Result<Self, DeserializeError> {
        Ok(Box::new(T::deserialize(c)?))
    }
}
impl<T: TlReflect + ?Sized> TlReflect for Box<T> {
    fn reflect(&self) -> PrettyValue {
        (**self).reflect()
    }
}
impl<T: VectorElem> VectorElem for Box<T> {}

impl<T: TlReflect> TlReflect for Option<T> {
    fn reflect(&self) -> PrettyValue {
        self.as_ref().map_or(PrettyValue::None, TlReflect::reflect)
    }
}

/// Bare `vector<T>` (mtproto only): count + elements, no vector id.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RawVec<T>(pub Vec<T>);

impl<T: Serializable> RawVec<T> {
    fn serialize_slice(items: &[T], buf: &mut Vec<u8>) {
        let n = i32::try_from(items.len()).unwrap_or(i32::MAX);
        n.serialize(buf);
        for item in items {
            item.serialize(buf);
        }
    }
}
impl<T: Serializable> Serializable for RawVec<T> {
    fn serialize(&self, buf: &mut Vec<u8>) {
        Self::serialize_slice(&self.0, buf);
    }
}
impl<T: Deserializable> Deserializable for RawVec<T> {
    fn deserialize(c: &mut Cursor<'_>) -> Result<Self, DeserializeError> {
        let n = read_count(c)?;
        let mut out = Vec::with_capacity(n.min(c.remaining() / MIN_ELEM));
        for _ in 0..n {
            out.push(T::deserialize(c)?);
        }
        Ok(Self(out))
    }
}
impl<T: TlReflect> TlReflect for RawVec<T> {
    fn reflect(&self) -> PrettyValue {
        PrettyValue::List(self.0.iter().map(TlReflect::reflect).collect())
    }
}

/// Pre-serialised request bytes with a known return type (escape hatch, m1 §5).
#[derive(Debug, Clone, PartialEq)]
pub struct RawRequest<R> {
    /// Full boxed request bytes.
    pub bytes: Vec<u8>,
    _ret: std::marker::PhantomData<fn() -> R>,
}

impl<R> RawRequest<R> {
    /// Wraps already serialised bytes.
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            _ret: std::marker::PhantomData,
        }
    }
}
impl<R> Serializable for RawRequest<R> {
    fn serialize(&self, buf: &mut Vec<u8>) {
        buf.extend_from_slice(&self.bytes);
    }
}
impl<R: Deserializable> RemoteCall for RawRequest<R> {
    type Return = R;
}

#[cfg(test)]
#[allow(
    clippy::arithmetic_side_effects,
    clippy::string_slice,
    clippy::format_collect
)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn tl_bytes_vectors() {
        let cases: &[(usize, &str, usize)] = &[
            (0, "00000000", 4),
            (2, "02787800", 4),
            (3, "03787878", 4),
            (5, "05", 8),
            (253, "fd", 256),
            (254, "fefe0000", 260),
            (300, "fe2c0100", 304),
        ];
        for &(len, prefix, total) in cases {
            let data = vec![b'x'; len];
            let out = data.to_bytes();
            assert_eq!(out.len(), total, "len {len}");
            let h = hex(&out);
            let p = prefix.replace("xx", "78");
            assert!(h.starts_with(&p), "len {len}: {h}");
            assert_eq!(Vec::<u8>::from_bytes(&out).unwrap(), data);
        }
        assert_eq!(hex(&"hello".to_owned().to_bytes()), "0568656c6c6f0000");
    }

    #[test]
    fn primitives() {
        assert_eq!(hex(&(-1i32).to_bytes()), "ffffffff");
        assert_eq!(hex(&1.5f64.to_bytes()), "000000000000f83f");
        assert_eq!(hex(&true.to_bytes()), "b5757299");
        assert_eq!(
            hex(&vec![5i64, 6].to_bytes()),
            "15c4b51c0200000005000000000000000600000000000000"
        );
        assert!(bool::from_bytes(&[0, 0, 0, 0]).is_err());
        assert!(Vec::<i64>::from_bytes(&hex_to("15c4b51cffffffff")).is_err());
        assert!(Vec::<u8>::from_bytes(&[255, 0, 0, 0]).is_err());
        assert!(Vec::<u8>::from_bytes(&[10, 1, 2]).is_err());
    }

    fn hex_to(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
}
