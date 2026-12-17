//! TL objects as JSON, driven by `schema/api.tl`: requests the client sends are decoded so tests
//! can look at their fields, and scripted answers are written as JSON.
//!
//! An object is `{"_": "name", field: value, ...}` with the schema names
//! (`messages.deleteMessages`, `inputPeerChannel`). `int` and `long` are numbers, `string` is a
//! string, `bytes` and `int128`/`int256` are lowercase hex strings when decoded (a plain string is
//! taken as its UTF-8 bytes when encoding), `Bool` and flag-only `true` fields are booleans,
//! vectors are arrays. Optional fields that are absent are left out when decoding; when
//! encoding, a field that is missing or `null` is left out if optional and zero / empty / the
//! type's empty constructor if required.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::OnceLock;

use serde_json::{Map, Value};
use tl_parser::{Category, Definition, ParamKind, Ty};

const VECTOR: u32 = 0x1cb5_c415;
const BOOL_TRUE: u32 = 0x9972_75b5;
const BOOL_FALSE: u32 = 0xbc79_9737;

struct Codec {
    defs: Vec<Definition>,
    by_id: HashMap<u32, usize>,
    by_name: HashMap<String, usize>,
    /// Constructors of each boxed type, by full type name.
    by_type: HashMap<String, Vec<usize>>,
}

fn codec() -> &'static Codec {
    static CODEC: OnceLock<Codec> = OnceLock::new();
    CODEC.get_or_init(|| {
        let schema = tl_parser::parse(include_str!("../../../../schema/api.tl"))
            .unwrap_or_else(|e| panic!("schema/api.tl does not parse: {e}"));
        let mut by_id = HashMap::new();
        let mut by_name = HashMap::new();
        let mut by_type: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, d) in schema.definitions.iter().enumerate() {
            by_id.insert(d.id, i);
            by_name.insert(d.full_name(), i);
            if d.category == Category::Type {
                by_type.entry(d.ty.full_name()).or_default().push(i);
            }
        }
        Codec {
            defs: schema.definitions,
            by_id,
            by_name,
            by_type,
        }
    })
}

/// The schema name of a constructor or function id (`messages.sendMessage`).
#[must_use]
pub fn name_of(id: u32) -> Option<String> {
    let c = codec();
    c.by_id.get(&id).map(|&i| c.defs[i].full_name())
}

/// The id of a constructor or function name.
#[must_use]
pub fn id_of(name: &str) -> Option<u32> {
    let c = codec();
    c.by_name.get(name).map(|&i| c.defs[i].id)
}

/// Decodes one boxed object (a request or a constructor) as JSON.
///
/// # Errors
/// Unknown constructors and truncated input.
pub fn decode(bytes: &[u8]) -> Result<Value, String> {
    let mut r = Reader { b: bytes, at: 0 };
    let v = r.boxed()?;
    if r.at != bytes.len() {
        return Err(format!("{} trailing bytes", bytes.len() - r.at));
    }
    Ok(v)
}

/// Encodes JSON as a boxed TL value: an object with `"_"`, a boolean (`Bool`) or an array (a
/// vector of objects, or of `int` when its items are numbers).
///
/// # Errors
/// Unknown names and values of the wrong shape.
pub fn encode(value: &Value) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    match value {
        Value::Array(items) => {
            out.extend_from_slice(&VECTOR.to_le_bytes());
            put_len(&mut out, items.len())?;
            for item in items {
                if let Some(n) = item.as_i64() {
                    let n = i32::try_from(n).map_err(|_| format!("{n} is not an int"))?;
                    out.extend_from_slice(&n.to_le_bytes());
                } else {
                    write_boxed(&mut out, item)?;
                }
            }
        }
        other => write_boxed(&mut out, other)?,
    }
    Ok(out)
}

fn put_len(out: &mut Vec<u8>, n: usize) -> Result<(), String> {
    let n = u32::try_from(n).map_err(|_| "vector too long".to_owned())?;
    out.extend_from_slice(&n.to_le_bytes());
    Ok(())
}

pub(crate) fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        let _ = write!(s, "{x:02x}");
    }
    s
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| s.get(i..i + 2).and_then(|p| u8::from_str_radix(p, 16).ok()))
        .collect()
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        let end = self.at.checked_add(n).ok_or("overflow")?;
        let s = self
            .b
            .get(self.at..end)
            .ok_or_else(|| format!("truncated at byte {}", self.at))?;
        self.at = end;
        Ok(s)
    }

    fn u32(&mut self) -> Result<u32, String> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn i64(&mut self) -> Result<i64, String> {
        let s = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        Ok(i64::from_le_bytes(a))
    }

    fn bytes(&mut self) -> Result<Vec<u8>, String> {
        let first = self.take(1)?[0];
        let (len, head) = if first == 254 {
            let s = self.take(3)?;
            (
                usize::from(s[0]) | usize::from(s[1]) << 8 | usize::from(s[2]) << 16,
                4,
            )
        } else {
            (usize::from(first), 1)
        };
        let data = self.take(len)?.to_vec();
        let pad = (4 - (head + len) % 4) % 4;
        self.take(pad)?;
        Ok(data)
    }

    fn boxed(&mut self) -> Result<Value, String> {
        let id = self.u32()?;
        match id {
            BOOL_TRUE => return Ok(Value::Bool(true)),
            BOOL_FALSE => return Ok(Value::Bool(false)),
            _ => {}
        }
        let c = codec();
        let def = c
            .by_id
            .get(&id)
            .map(|&i| &c.defs[i])
            .ok_or_else(|| format!("unknown constructor {id:#010x}"))?;
        self.params(def)
    }

    fn params(&mut self, def: &Definition) -> Result<Value, String> {
        let mut obj = Map::new();
        obj.insert("_".into(), Value::String(def.full_name()));
        let mut flags: HashMap<&str, u32> = HashMap::new();
        for p in &def.params {
            match &p.kind {
                ParamKind::Generic => {}
                ParamKind::Flags => {
                    flags.insert(&p.name, self.u32()?);
                }
                ParamKind::Normal { ty, flag } => {
                    if let Some(f) = flag {
                        let bits = flags.get(f.name.as_str()).copied().unwrap_or(0);
                        if bits & (1 << f.index) == 0 {
                            continue;
                        }
                        if ty.name == "true" {
                            obj.insert(p.name.clone(), Value::Bool(true));
                            continue;
                        }
                    }
                    let v = self.ty(ty)?;
                    obj.insert(p.name.clone(), v);
                }
            }
        }
        Ok(Value::Object(obj))
    }

    fn ty(&mut self, ty: &Ty) -> Result<Value, String> {
        if ty.generic_ref {
            return self.boxed();
        }
        Ok(match ty.name.as_str() {
            "int" => Value::from(self.u32()?.cast_signed()),
            "long" => Value::from(self.i64()?),
            "double" => {
                let s = self.take(8)?;
                let mut a = [0u8; 8];
                a.copy_from_slice(s);
                Value::from(f64::from_le_bytes(a))
            }
            "string" => Value::String(String::from_utf8_lossy(&self.bytes()?).into_owned()),
            "bytes" => Value::String(hex(&self.bytes()?)),
            "int128" => Value::String(hex(self.take(16)?)),
            "int256" => Value::String(hex(self.take(32)?)),
            "true" => Value::Bool(true),
            "Vector" | "vector" => {
                if ty.name == "Vector" {
                    let id = self.u32()?;
                    if id != VECTOR {
                        return Err(format!("expected a vector, got {id:#010x}"));
                    }
                }
                let n = self.u32()?;
                let item = ty.generic_arg.as_deref().ok_or("vector without a type")?;
                let mut items = Vec::new();
                for _ in 0..n {
                    items.push(self.ty(item)?);
                }
                Value::Array(items)
            }
            _ if ty.bare && ty.name != "X" => {
                let c = codec();
                let def = c
                    .by_name
                    .get(&ty.full_name())
                    .map(|&i| &c.defs[i])
                    .ok_or_else(|| format!("unknown bare type {ty}"))?;
                self.params(def)?
            }
            _ => self.boxed()?,
        })
    }
}

fn put_bytes(out: &mut Vec<u8>, data: &[u8]) -> Result<(), String> {
    let head = if data.len() < 254 {
        out.push(u8::try_from(data.len()).map_err(|_| "length")?);
        1
    } else {
        let n = u32::try_from(data.len()).map_err(|_| "bytes too long")?;
        if n >= 1 << 24 {
            return Err("bytes too long".into());
        }
        out.push(254);
        out.extend_from_slice(&n.to_le_bytes()[..3]);
        4
    };
    out.extend_from_slice(data);
    for _ in 0..(4 - (head + data.len()) % 4) % 4 {
        out.push(0);
    }
    Ok(())
}

fn write_boxed(out: &mut Vec<u8>, v: &Value) -> Result<(), String> {
    match v {
        Value::Bool(true) => out.extend_from_slice(&BOOL_TRUE.to_le_bytes()),
        Value::Bool(false) => out.extend_from_slice(&BOOL_FALSE.to_le_bytes()),
        Value::Object(obj) => {
            let name = obj
                .get("_")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("object without \"_\": {v}"))?;
            let c = codec();
            let def = c
                .by_name
                .get(name)
                .map(|&i| &c.defs[i])
                .ok_or_else(|| format!("unknown constructor {name}"))?;
            out.extend_from_slice(&def.id.to_le_bytes());
            write_params(out, def, obj)?;
        }
        other => return Err(format!("not a boxed TL value: {other}")),
    }
    Ok(())
}

fn present(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| !v.is_null())
}

fn write_params(
    out: &mut Vec<u8>,
    def: &Definition,
    obj: &Map<String, Value>,
) -> Result<(), String> {
    let mut flags: HashMap<&str, u32> = HashMap::new();
    for p in &def.params {
        if let ParamKind::Normal { ty, flag: Some(f) } = &p.kind {
            let set = match present(obj.get(&p.name)) {
                None => false,
                Some(v) if ty.name == "true" => v.as_bool() == Some(true),
                Some(_) => true,
            };
            if set {
                *flags.entry(f.name.as_str()).or_default() |= 1 << f.index;
            }
        }
    }
    for p in &def.params {
        match &p.kind {
            ParamKind::Generic => {}
            ParamKind::Flags => {
                let bits = flags.get(p.name.as_str()).copied().unwrap_or(0);
                out.extend_from_slice(&bits.to_le_bytes());
            }
            ParamKind::Normal { ty, flag } => {
                let v = present(obj.get(&p.name));
                // A field is written when its bit is set, also when another field set it
                // (`bot` and `bot_info_version` share one).
                if let Some(f) = flag {
                    let bits = flags.get(f.name.as_str()).copied().unwrap_or(0);
                    if ty.name == "true" || bits & (1 << f.index) == 0 {
                        continue;
                    }
                }
                write_ty(out, ty, v).map_err(|e| format!("{}.{}: {e}", def.full_name(), p.name))?;
            }
        }
    }
    Ok(())
}

fn int_of(v: Option<&Value>) -> Result<i64, String> {
    match v {
        None => Ok(0),
        Some(v) => v.as_i64().ok_or_else(|| format!("{v} is not an integer")),
    }
}

fn fixed(v: Option<&Value>, len: usize) -> Result<Vec<u8>, String> {
    let b = match v {
        None => vec![0; len],
        Some(Value::String(s)) => unhex(s).ok_or("bad hex")?,
        Some(other) => return Err(format!("{other} is not a hex string")),
    };
    if b.len() == len {
        Ok(b)
    } else {
        Err(format!("expected {len} bytes"))
    }
}

fn write_ty(out: &mut Vec<u8>, ty: &Ty, v: Option<&Value>) -> Result<(), String> {
    if ty.generic_ref {
        return write_boxed(out, v.ok_or("missing query")?);
    }
    match ty.name.as_str() {
        "int" => {
            let n = int_of(v)?;
            let n = i32::try_from(n)
                .or_else(|_| u32::try_from(n).map(u32::cast_signed))
                .map_err(|_| format!("{n} is not an int"))?;
            out.extend_from_slice(&n.to_le_bytes());
        }
        "long" => out.extend_from_slice(&int_of(v)?.to_le_bytes()),
        "double" => {
            let f = v.and_then(Value::as_f64).unwrap_or(0.0);
            out.extend_from_slice(&f.to_le_bytes());
        }
        "string" => put_bytes(out, v.and_then(Value::as_str).unwrap_or("").as_bytes())?,
        "bytes" => {
            let data = match v {
                None => Vec::new(),
                Some(Value::String(s)) => s.as_bytes().to_vec(),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|x| x.as_u64().and_then(|n| u8::try_from(n).ok()))
                    .collect::<Option<Vec<u8>>>()
                    .ok_or("bytes must be numbers 0..=255")?,
                Some(other) => return Err(format!("{other} is not bytes")),
            };
            put_bytes(out, &data)?;
        }
        "int128" => out.extend_from_slice(&fixed(v, 16)?),
        "int256" => out.extend_from_slice(&fixed(v, 32)?),
        "Bool" => {
            let id = if v.and_then(Value::as_bool).unwrap_or(false) {
                BOOL_TRUE
            } else {
                BOOL_FALSE
            };
            out.extend_from_slice(&id.to_le_bytes());
        }
        "true" => {}
        "Vector" | "vector" => {
            if ty.name == "Vector" {
                out.extend_from_slice(&VECTOR.to_le_bytes());
            }
            let empty = Vec::new();
            let items = match v {
                None => &empty,
                Some(Value::Array(items)) => items,
                Some(other) => return Err(format!("{other} is not an array")),
            };
            put_len(out, items.len())?;
            let item = ty.generic_arg.as_deref().ok_or("vector without a type")?;
            for x in items {
                write_ty(out, item, Some(x))?;
            }
        }
        _ if ty.bare && ty.name != "X" => {
            let c = codec();
            let def = c
                .by_name
                .get(&ty.full_name())
                .map(|&i| &c.defs[i])
                .ok_or_else(|| format!("unknown bare type {ty}"))?;
            let empty = Map::new();
            let obj = match v {
                None => &empty,
                Some(Value::Object(o)) => o,
                Some(other) => return Err(format!("{other} is not an object")),
            };
            write_params(out, def, obj)?;
        }
        _ => match v {
            Some(v) => write_boxed(out, v)?,
            None => write_default(out, ty)?,
        },
    }
    Ok(())
}

/// The empty value of a boxed type: its `...Empty` constructor, else the one with the fewest
/// fields.
fn write_default(out: &mut Vec<u8>, ty: &Ty) -> Result<(), String> {
    let c = codec();
    let candidates = c
        .by_type
        .get(&ty.full_name())
        .ok_or_else(|| format!("no default for {ty}"))?;
    let pick = candidates
        .iter()
        .map(|&i| &c.defs[i])
        .min_by_key(|d| {
            let required = d
                .params
                .iter()
                .filter(|p| matches!(p.kind, ParamKind::Normal { flag: None, .. }))
                .count();
            (!d.name.ends_with("Empty"), required)
        })
        .ok_or_else(|| format!("no default for {ty}"))?;
    out.extend_from_slice(&pick.id.to_le_bytes());
    write_params(out, pick, &Map::new())
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tl_api::runtime::{Deserializable, Serializable};
    use tl_api::{enums, functions, types};

    use super::*;

    #[test]
    fn requests_decode_with_schema_names() {
        let req = functions::messages::DeleteMessages {
            revoke: true,
            id: vec![5, 6],
        };
        let v = decode(&req.to_bytes()).unwrap();
        assert_eq!(
            v,
            json!({"_": "messages.deleteMessages", "revoke": true, "id": [5, 6]})
        );
        let req = functions::channels::DeleteMessages {
            channel: enums::InputChannel::InputChannel(Box::new(types::InputChannel {
                channel_id: 7,
                access_hash: 21,
            })),
            id: vec![1],
        };
        assert_eq!(
            decode(&req.to_bytes()).unwrap()["channel"],
            json!({"_": "inputChannel", "channel_id": 7, "access_hash": 21})
        );
    }

    #[test]
    fn answers_encode_from_json() {
        let b =
            encode(&json!({"_": "messages.affectedMessages", "pts": 3, "pts_count": 2})).unwrap();
        let enums::messages::AffectedMessages::AffectedMessages(a) =
            enums::messages::AffectedMessages::from_bytes(&b).unwrap()
        else {
            panic!("not affectedMessages");
        };
        assert_eq!((a.pts, a.pts_count), (3, 2));
        // Required fields left out get their empty value; flags follow the optional ones.
        let b =
            encode(&json!({"_": "user", "id": 5, "access_hash": 35, "first_name": "Ann"})).unwrap();
        let enums::User::User(u) = enums::User::from_bytes(&b).unwrap() else {
            panic!("not a user");
        };
        assert_eq!(
            (u.id, u.access_hash, u.first_name.as_deref()),
            (5, Some(35), Some("Ann"))
        );
        assert_eq!(decode(&b).unwrap()["first_name"], "Ann");
        assert_eq!(encode(&json!(true)).unwrap(), BOOL_TRUE.to_le_bytes());
        let v = encode(&json!([1, 2])).unwrap();
        assert_eq!(Vec::<i32>::from_bytes(&v).unwrap(), vec![1, 2]);
        assert!(encode(&json!({"_": "noSuchThing"})).is_err());
        // `bot` sets the bit of `bot_info_version` too, which is then written.
        let b = encode(&json!({"_": "user", "bot": true, "id": 7})).unwrap();
        let enums::User::User(u) = enums::User::from_bytes(&b).unwrap() else {
            panic!("not a user");
        };
        assert!(u.bot);
        assert_eq!(u.bot_info_version, Some(0));
    }

    #[test]
    fn long_strings_round_trip() {
        let text = "x".repeat(300);
        let b = encode(&json!({"_": "textWithEntities", "text": text, "entities": []})).unwrap();
        assert_eq!(decode(&b).unwrap()["text"], json!(text));
    }
}
