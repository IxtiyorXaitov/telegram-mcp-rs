//! Small bounds-checked byte helpers shared by the parsers.

/// Reads four bytes starting at `at`, if they are all present.
pub(crate) fn array4(buf: &[u8], at: usize) -> Option<[u8; 4]> {
    let end = at.checked_add(4)?;
    buf.get(at..end)?.try_into().ok()
}

/// Little-endian `u32` at `at`.
pub(crate) fn le_u32(buf: &[u8], at: usize) -> Option<u32> {
    array4(buf, at).map(u32::from_le_bytes)
}

/// Little-endian `i32` at `at`.
pub(crate) fn le_i32(buf: &[u8], at: usize) -> Option<i32> {
    array4(buf, at).map(i32::from_le_bytes)
}

/// Big-endian `u16` at `at`.
pub(crate) fn be_u16(buf: &[u8], at: usize) -> Option<u16> {
    let end = at.checked_add(2)?;
    let b: [u8; 2] = buf.get(at..end)?.try_into().ok()?;
    Some(u16::from_be_bytes(b))
}

/// Widens a `u32` to `usize`. Every supported target has at least 32-bit pointers.
pub(crate) fn usize_from(v: u32) -> usize {
    usize::try_from(v).unwrap_or(usize::MAX)
}
