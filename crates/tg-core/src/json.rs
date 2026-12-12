//! The JSON text layout used for tool results.
//!
//! Tool results are JSON strings that clients read byte for byte. Items are separated with
//! `", "` and keys from values with `": "`, floats are printed by [`float_repr`] (`1e+16`,
//! not `1e16`) and non-ASCII text is written as is, never escaped. Key order is insertion
//! order (the workspace enables `serde_json/preserve_order`).

use std::io;

use serde::Serialize;
use serde_json::ser::{Formatter, PrettyFormatter};

use crate::strconv::float_repr;

/// Single-line formatter: `", "` between items, `": "` after keys.
#[derive(Debug, Clone, Copy, Default)]
pub struct SpacedFormatter;

impl Formatter for SpacedFormatter {
    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }

    fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        writer.write_all(float_repr(value).as_bytes())
    }

    fn write_f32<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f32) -> io::Result<()> {
        writer.write_all(float_repr(f64::from(value)).as_bytes())
    }
}

/// Multi-line formatter: two-space indent, one item per line, `": "` after keys.
#[derive(Debug, Clone)]
pub struct IndentFormatter {
    inner: PrettyFormatter<'static>,
}

impl Default for IndentFormatter {
    fn default() -> Self {
        Self {
            inner: PrettyFormatter::with_indent(b"  "),
        }
    }
}

impl Formatter for IndentFormatter {
    fn begin_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.inner.begin_array(writer)
    }

    fn end_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.inner.end_array(writer)
    }

    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.inner.begin_array_value(writer, first)
    }

    fn end_array_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.inner.end_array_value(writer)
    }

    fn begin_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.inner.begin_object(writer)
    }

    fn end_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.inner.end_object(writer)
    }

    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.inner.begin_object_key(writer, first)
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.inner.begin_object_value(writer)
    }

    fn end_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.inner.end_object_value(writer)
    }

    fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        writer.write_all(float_repr(value).as_bytes())
    }

    fn write_f32<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f32) -> io::Result<()> {
        writer.write_all(float_repr(f64::from(value)).as_bytes())
    }
}

fn write_with<T: Serialize + ?Sized, F: Formatter>(
    value: &T,
    formatter: F,
) -> Result<String, serde_json::Error> {
    let mut buf = Vec::with_capacity(128);
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
    value.serialize(&mut ser)?;
    // The serializer only ever writes valid UTF-8.
    String::from_utf8(buf).map_err(|e| {
        serde_json::Error::io(io::Error::new(io::ErrorKind::InvalidData, e.utf8_error()))
    })
}

/// `value` as single-line JSON text ([`SpacedFormatter`]).
///
/// # Errors
/// Fails only when `value`'s `Serialize` implementation fails (for example a map with
/// non-string keys).
pub fn dumps<T: Serialize + ?Sized>(value: &T) -> Result<String, serde_json::Error> {
    write_with(value, SpacedFormatter)
}

/// `value` as JSON text indented by two spaces.
///
/// # Errors
/// Fails under the same conditions as [`dumps`].
pub fn dumps_indent2<T: Serialize + ?Sized>(value: &T) -> Result<String, serde_json::Error> {
    write_with(value, IndentFormatter::default())
}

/// [`dumps`] for a `serde_json::Value`, which cannot fail.
#[must_use]
pub fn dumps_value(value: &serde_json::Value) -> String {
    dumps(value).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reference_separators_and_floats() {
        let v = json!({"a": [1, 2.5, 1e16, "é\u{1}\n"], "b": {"c": null, "d": true}, "e": {}});
        assert_eq!(
            dumps_value(&v),
            r#"{"a": [1, 2.5, 1e+16, "é\u0001\n"], "b": {"c": null, "d": true}, "e": {}}"#
        );
        assert_eq!(
            dumps_indent2(&v).unwrap(),
            "{\n  \"a\": [\n    1,\n    2.5,\n    1e+16,\n    \"é\\u0001\\n\"\n  ],\n  \"b\": {\n    \"c\": null,\n    \"d\": true\n  },\n  \"e\": {}\n}"
        );
        assert_eq!(dumps_value(&json!([])), "[]");
        assert_eq!(dumps_value(&json!("\u{7f}\u{2028}")), "\"\u{7f}\u{2028}\"");
    }
}
