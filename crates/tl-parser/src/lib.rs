//! TL schema parser (grammar of `.tl` files) and `errors.csv` reader.
//!
//! Comments are stripped, the file is
//! split on `;` (definitions may span lines), `---functions---` / `---types---` toggle the section.
//! Built-in and core definitions (`vector`, `boolTrue`, `boolFalse`, `true`, `error`, `null`,
//! definitions with `?` ids) are skipped.

mod errors_csv;

pub use errors_csv::{ErrorRow, parse_errors_csv};

use std::collections::HashSet;
use std::fmt;

/// Whether a definition is a constructor or a function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Category {
    /// A constructor of a boxed type.
    Type,
    /// A remote procedure.
    Function,
}

/// A TL type reference such as `messages.Messages`, `Vector<long>`, `!X` or `future_salt`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Ty {
    /// Namespace, if any (`messages` in `messages.Messages`).
    pub namespace: Option<String>,
    /// Name without namespace (`Messages`, `Vector`, `long`, `X`).
    pub name: String,
    /// Bare type (first letter of the name is lower case).
    pub bare: bool,
    /// `!X`: a reference to a generic parameter.
    pub generic_ref: bool,
    /// `Vector<T>` argument.
    pub generic_arg: Option<Box<Ty>>,
}

impl Ty {
    fn parse(text: &str) -> Result<Self, ParseError> {
        let (generic_ref, text) = match text.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let (head, generic_arg) = match text.find('<') {
            Some(open) => {
                let inner = text
                    .get(open + 1..)
                    .and_then(|s| s.strip_suffix('>'))
                    .ok_or_else(|| ParseError::new(format!("bad generic type `{text}`")))?;
                let head = text.get(..open).unwrap_or_default();
                (head, Some(Box::new(Ty::parse(inner)?)))
            }
            None => (text, None),
        };
        if head.is_empty() {
            return Err(ParseError::new(format!("empty type in `{text}`")));
        }
        let (namespace, name) = match head.rsplit_once('.') {
            Some((ns, name)) => (Some(ns.to_owned()), name.to_owned()),
            None => (None, head.to_owned()),
        };
        let bare = name.chars().next().is_some_and(char::is_lowercase);
        Ok(Self {
            namespace,
            name,
            bare,
            generic_ref,
            generic_arg,
        })
    }

    /// Fully qualified name, e.g. `messages.Messages`.
    #[must_use]
    pub fn full_name(&self) -> String {
        match &self.namespace {
            Some(ns) => format!("{ns}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

impl fmt::Display for Ty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.generic_ref {
            f.write_str("!")?;
        }
        if let Some(ns) = &self.namespace {
            write!(f, "{ns}.")?;
        }
        f.write_str(&self.name)?;
        if let Some(arg) = &self.generic_arg {
            write!(f, "<{arg}>")?;
        }
        Ok(())
    }
}

/// A flag reference `flags.3`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flag {
    /// Name of the `#` parameter (`flags`, `flags2`).
    pub name: String,
    /// Bit index.
    pub index: u32,
}

/// Parameter kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamKind {
    /// `{X:Type}` generic declaration (not on the wire).
    Generic,
    /// `flags:#` (u32 computed from the optional fields).
    Flags,
    /// A regular (possibly conditional) field.
    Normal {
        /// Field type.
        ty: Ty,
        /// Condition, if the field is optional.
        flag: Option<Flag>,
    },
}

/// A definition parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    /// Parameter name as written in the schema.
    pub name: String,
    /// Parameter kind.
    pub kind: ParamKind,
}

/// One constructor or function definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    /// Namespace (`messages` in `messages.getHistory`).
    pub namespace: Option<String>,
    /// Name without namespace.
    pub name: String,
    /// Constructor id.
    pub id: u32,
    /// Whether `id` was written explicitly in the schema.
    pub explicit_id: bool,
    /// Parameters in declaration order.
    pub params: Vec<Param>,
    /// Result type.
    pub ty: Ty,
    /// Constructor or function.
    pub category: Category,
    /// Whitespace-normalised source text (without `;`).
    pub source: String,
}

impl Definition {
    /// Fully qualified name, e.g. `messages.getHistory`.
    #[must_use]
    pub fn full_name(&self) -> String {
        match &self.namespace {
            Some(ns) => format!("{ns}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

/// Result of parsing one `.tl` file.
#[derive(Debug, Clone, Default)]
pub struct Schema {
    /// `// LAYER N` comment value (last match), if present.
    pub layer: Option<i32>,
    /// All definitions in file order.
    pub definitions: Vec<Definition>,
}

/// A parse or validation error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    /// Human readable message.
    pub message: String,
}

impl ParseError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ParseError {}

const CORE_SKIP: &[&str] = &["vector", "boolFalse", "boolTrue", "true", "error", "null"];

/// Parses a `.tl` schema.
///
/// # Errors
/// Returns an error describing the first malformed definition.
pub fn parse(text: &str) -> Result<Schema, ParseError> {
    let mut layer = None;
    let mut stripped = String::with_capacity(text.len());
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("//") {
            let rest = rest.trim();
            if let Some(Ok(n)) = rest.strip_prefix("LAYER").map(|n| n.trim().parse::<i32>()) {
                layer = Some(n);
            }
        }
        let code = match line.find("//") {
            Some(pos) => line.get(..pos).unwrap_or_default(),
            None => line,
        };
        // Section markers are not `;`-terminated: turn them into their own statements.
        let code_trim = code.trim();
        if code_trim == "---functions---" || code_trim == "---types---" {
            stripped.push_str(code_trim);
            stripped.push(';');
        } else {
            stripped.push_str(code);
        }
        stripped.push('\n');
    }

    let mut category = Category::Type;
    let mut definitions = Vec::new();
    for statement in stripped.split(';') {
        let statement = statement.split_whitespace().collect::<Vec<_>>().join(" ");
        if statement.is_empty() {
            continue;
        }
        match statement.as_str() {
            "---functions---" => {
                category = Category::Function;
                continue;
            }
            "---types---" => {
                category = Category::Type;
                continue;
            }
            _ => {}
        }
        if let Some(def) = parse_definition(&statement, category)? {
            definitions.push(def);
        }
    }
    Ok(Schema { layer, definitions })
}

fn parse_definition(text: &str, category: Category) -> Result<Option<Definition>, ParseError> {
    let (left, right) = text
        .split_once('=')
        .ok_or_else(|| ParseError::new(format!("missing `=` in `{text}`")))?;
    let mut tokens = left.split_whitespace();
    let head = tokens
        .next()
        .ok_or_else(|| ParseError::new(format!("empty definition `{text}`")))?;
    let (full_name, id_text) = match head.split_once('#') {
        Some((n, id)) => (n, Some(id)),
        None => (head, None),
    };
    let base_name = full_name.rsplit('.').next().unwrap_or(full_name);
    if CORE_SKIP.contains(&base_name) && full_name == base_name {
        return Ok(None);
    }
    if id_text == Some("?") || left.contains(" ? ") || left.ends_with(" ?") {
        return Ok(None);
    }
    let (namespace, name) = match full_name.rsplit_once('.') {
        Some((ns, n)) => (Some(ns.to_owned()), n.to_owned()),
        None => (None, full_name.to_owned()),
    };

    let mut params = Vec::new();
    let mut flag_names: HashSet<String> = HashSet::new();
    let mut generics: HashSet<String> = HashSet::new();
    for token in tokens {
        if let Some(inner) = token.strip_prefix('{').and_then(|t| t.strip_suffix('}')) {
            let (gname, gty) = inner
                .split_once(':')
                .ok_or_else(|| ParseError::new(format!("bad generic `{token}` in `{text}`")))?;
            if gty != "Type" {
                return Err(ParseError::new(format!("unsupported generic `{token}`")));
            }
            generics.insert(gname.to_owned());
            params.push(Param {
                name: gname.to_owned(),
                kind: ParamKind::Generic,
            });
            continue;
        }
        let (pname, pty) = token
            .split_once(':')
            .ok_or_else(|| ParseError::new(format!("param without `:` `{token}` in `{text}`")))?;
        if pty == "#" {
            flag_names.insert(pname.to_owned());
            params.push(Param {
                name: pname.to_owned(),
                kind: ParamKind::Flags,
            });
            continue;
        }
        let (flag, ty_text) = match pty.split_once('?') {
            Some((cond, ty)) => {
                let (fname, idx) = cond
                    .split_once('.')
                    .ok_or_else(|| ParseError::new(format!("bad flag `{pty}` in `{text}`")))?;
                if !flag_names.contains(fname) {
                    return Err(ParseError::new(format!(
                        "flag `{fname}` used before declaration in `{text}`"
                    )));
                }
                let index = idx
                    .parse::<u32>()
                    .map_err(|_| ParseError::new(format!("bad flag index `{pty}`")))?;
                if index > 31 {
                    return Err(ParseError::new(format!("flag index > 31 in `{text}`")));
                }
                (
                    Some(Flag {
                        name: fname.to_owned(),
                        index,
                    }),
                    ty,
                )
            }
            None => (None, pty),
        };
        let ty = Ty::parse(ty_text)?;
        if ty.generic_ref && !generics.contains(&ty.name) {
            return Err(ParseError::new(format!(
                "undeclared generic `{ty_text}` in `{text}`"
            )));
        }
        params.push(Param {
            name: pname.to_owned(),
            kind: ParamKind::Normal { ty, flag },
        });
    }

    let ty = Ty::parse(right.trim())?;
    let computed = infer_id(text);
    let (id, explicit_id) = match id_text {
        Some(hex) => (
            u32::from_str_radix(hex, 16)
                .map_err(|_| ParseError::new(format!("bad id `{hex}` in `{text}`")))?,
            true,
        ),
        None => (computed, false),
    };
    Ok(Some(Definition {
        namespace,
        name,
        id,
        explicit_id,
        params,
        ty,
        category,
        source: text.to_owned(),
    }))
}

/// Computes the CRC32 constructor id of a definition (see m1 §2.3).
#[must_use]
pub fn infer_id(definition: &str) -> u32 {
    let text = definition.trim().trim_end_matches(';');
    // drop `#id` attached to the name (a standalone `#`, as in `vector`, stays)
    let text = match text.split_once(' ') {
        Some((head, rest)) => match head.split_once('#') {
            Some((name, _)) => format!("{name} {rest}"),
            None => text.to_owned(),
        },
        None => text.split('#').next().unwrap_or(text).to_owned(),
    };
    let text = text
        .replace(['{', '}'], "")
        .replace('<', " ")
        .replace('>', "");
    let mut out = Vec::new();
    for tok in text.split_whitespace() {
        // remove `name:flagsX.N?true`
        let is_true_flag = tok
            .split_once(':')
            .and_then(|(_, ty)| ty.split_once('?'))
            .is_some_and(|(cond, t)| t == "true" && cond.contains('.'));
        if is_true_flag {
            continue;
        }
        let tok = if let Some(stripped) = tok.strip_suffix(":bytes") {
            format!("{stripped}:string")
        } else if let Some(stripped) = tok.strip_suffix("?bytes") {
            format!("{stripped}?string")
        } else {
            tok.to_owned()
        };
        out.push(tok);
    }
    crc32(out.join(" ").as_bytes())
}

/// IEEE CRC32 (the polynomial used by zlib and TL constructor ids).
#[must_use]
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

/// Checks the schema for duplicate ids and undefined boxed types.
///
/// # Errors
/// Returns all problems found, one per line.
pub fn validate(schemas: &[&Schema]) -> Result<(), ParseError> {
    let mut problems = Vec::new();
    let mut ids = std::collections::HashMap::new();
    let mut known_types: HashSet<String> = ["Bool", "Vector", "X", "Object", "True", "Type"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    for schema in schemas {
        for def in &schema.definitions {
            if def.category == Category::Type {
                known_types.insert(def.ty.full_name());
            }
        }
    }
    for schema in schemas {
        for def in &schema.definitions {
            if let Some(prev) = ids.insert((def.id, def.category), def.full_name()) {
                problems.push(format!(
                    "duplicate id {:#010x}: {prev} and {}",
                    def.id,
                    def.full_name()
                ));
            }
            for p in &def.params {
                if let ParamKind::Normal { ty, .. } = &p.kind {
                    let check = ty.generic_arg.as_deref().unwrap_or(ty);
                    if !check.bare
                        && !check.generic_ref
                        && !known_types.contains(&check.full_name())
                    {
                        problems.push(format!("{}: undefined type {}", def.full_name(), check));
                    }
                }
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(ParseError::new(problems.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_vectors() {
        let cases: &[(&str, u32)] = &[
            ("ping ping_id:long = Pong", 0x7abe_77ec),
            ("msgs_ack msg_ids:Vector<long> = MsgsAck", 0x62d6_b459),
            ("boolTrue = Bool", 0x9972_75b5),
            ("vector {t:Type} # [ t ] = Vector t", 0x1cb5_c415),
            (
                "inputMediaPhotoExternal flags:# spoiler:flags.1?true url:string ttl_seconds:flags.0?int = InputMedia",
                0xe5bb_fe1a,
            ),
            (
                "rpc_result req_msg_id:long result:Object = RpcResult",
                0xf35c_6d01,
            ),
            ("gzip_packed packed_data:bytes = Object", 0x3072_cfa1),
            (
                "msg_container messages:vector<message> = MessageContainer",
                0x73f1_f8dc,
            ),
            (
                "rpc_error error_code:int error_message:string = RpcError",
                0x2144_ca19,
            ),
            (
                "invokeAfterMsg {X:Type} msg_id:long query:!X = X",
                0xcb9f_372d,
            ),
            (
                "inputMessagesFilterPhoneCalls flags:# missed:flags.0?true = MessagesFilter",
                0x80c9_9768,
            ),
        ];
        for (text, id) in cases {
            assert_eq!(infer_id(text), *id, "{text}");
        }
    }

    #[test]
    fn parses_flags_generics_and_sections() {
        let src = "// LAYER 5\nfoo#12345678 flags:# a:flags.0?true b:flags.1?Vector<long> = Foo;\n\
                   ---functions---\ninvokeWithLayer#da9b0d0d {X:Type} layer:int query:!X = X;\n\
                   ---types---\nbar = Bar; // comment\nvector#1cb5c415 {t:Type} # [ t ] = Vector t;\n";
        let s = parse(src).unwrap();
        assert_eq!(s.layer, Some(5));
        assert_eq!(s.definitions.len(), 3);
        let foo = &s.definitions[0];
        assert_eq!(foo.id, 0x1234_5678);
        assert_eq!(foo.params.len(), 3);
        assert_eq!(s.definitions[1].category, Category::Function);
        assert!(!s.definitions[2].explicit_id);
        assert_eq!(s.definitions[2].category, Category::Type);
    }

    #[test]
    fn real_schemas_parse_and_ids_match() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../schema/");
        let api = parse(&std::fs::read_to_string(format!("{root}api.tl")).unwrap()).unwrap();
        let mt = parse(&std::fs::read_to_string(format!("{root}mtproto.tl")).unwrap()).unwrap();
        assert_eq!(api.layer, Some(237));
        let ctors = api
            .definitions
            .iter()
            .filter(|d| d.category == Category::Type)
            .count();
        let funcs = api
            .definitions
            .iter()
            .filter(|d| d.category == Category::Function)
            .count();
        // 1805 incl. the 6 core constructors skipped by the parser (boolFalse, boolTrue, true, vector,
        // error, null).
        assert_eq!((ctors, funcs), (1799, 917));
        let mut mismatches = Vec::new();
        for d in api.definitions.iter().chain(&mt.definitions) {
            if d.explicit_id && infer_id(&d.source) != d.id {
                mismatches.push(d.full_name());
            }
        }
        mismatches.sort();
        assert_eq!(
            mismatches,
            ["accessPointRule", "help.configSimple", "ipPortSecret"]
        );
        validate(&[&api, &mt]).unwrap();
    }
}
