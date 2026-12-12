//! Small panic-free byte helpers shared by the modules (no indexing, no unchecked arithmetic).

/// Collects the bytes yielded by `it` into an `N`-byte array.
///
/// Used only to assemble outputs from fixed-size digests and keys, where the source ranges are
/// compile-time constants. If the iterator is shorter than `N` the tail stays zero; every caller is
/// covered by a known-answer test, so such a mistake cannot go unnoticed.
pub(crate) fn collect_array<'a, const N: usize>(it: impl Iterator<Item = &'a u8>) -> [u8; N] {
    let mut out = [0u8; N];
    for (o, i) in out.iter_mut().zip(it) {
        *o = *i;
    }
    out
}

/// Iterator over `len` bytes of `s` starting at `start` (shorter if out of range, never panics).
pub(crate) fn sub(s: &[u8], start: usize, len: usize) -> impl Iterator<Item = &u8> {
    s.iter().skip(start).take(len)
}

/// `s[start..start + len]`, or an empty slice if out of range. Only used with constant offsets
/// into fixed-size arrays that are always in range.
pub(crate) fn slice(s: &[u8], start: usize, len: usize) -> &[u8] {
    start
        .checked_add(len)
        .and_then(|end| s.get(start..end))
        .unwrap_or(&[])
}

/// Element-wise XOR of two equally sized arrays.
pub(crate) fn xor_arrays<const N: usize>(a: &[u8; N], b: &[u8; N]) -> [u8; N] {
    let mut out = *a;
    for (o, x) in out.iter_mut().zip(b) {
        *o ^= x;
    }
    out
}

/// Strips leading zero bytes (minimal big-endian encoding; empty for zero).
pub(crate) fn strip_leading_zeros(bytes: &[u8]) -> &[u8] {
    let first = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    bytes.get(first..).unwrap_or(&[])
}

/// TL `bytes`/`string` serialization: `len < 254` → 1-byte length, else `0xfe ‖ len:u24 LE`;
/// then zero padding to a multiple of 4.
pub(crate) fn tl_write_bytes(out: &mut Vec<u8>, data: &[u8]) -> Option<()> {
    let len = data.len();
    let header_len: usize = if len < 254 {
        out.push(u8::try_from(len).ok()?);
        1
    } else {
        let len32 = u32::try_from(len).ok().filter(|&l| l < (1 << 24))?;
        out.push(0xfe);
        out.extend(len32.to_le_bytes().iter().take(3));
        4
    };
    out.extend_from_slice(data);
    let total = header_len.checked_add(len)?;
    let padded = total.checked_next_multiple_of(4)?;
    out.extend(core::iter::repeat_n(0u8, padded.checked_sub(total)?));
    Some(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn tl_bytes_short_and_long() {
        let mut v = Vec::new();
        tl_write_bytes(&mut v, &[1, 2, 3]).unwrap();
        assert_eq!(v, [3, 1, 2, 3]);
        v.clear();
        tl_write_bytes(&mut v, &[9; 4]).unwrap();
        assert_eq!(v, [4, 9, 9, 9, 9, 0, 0, 0]);
        v.clear();
        tl_write_bytes(&mut v, &[7; 256]).unwrap();
        assert_eq!(v.len(), 260);
        assert_eq!(v.get(..4).unwrap(), [0xfe, 0, 1, 0]);
    }

    #[test]
    fn strip_zeros() {
        assert_eq!(strip_leading_zeros(&[0, 0, 1, 0]), [1, 0]);
        assert_eq!(strip_leading_zeros(&[0, 0]).len(), 0);
    }
}
