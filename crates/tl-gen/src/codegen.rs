//! Struct-per-constructor / enum-per-type code generation.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use anyhow::{Result, bail};
use tl_parser::{Category, Definition, ParamKind, Schema, Ty};

/// Which schema is generated.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flavor {
    /// mtproto.tl: `string` is binary.
    Mtproto,
    /// api.tl.
    Api,
}

const RUST_KEYWORDS: &[&str] = &[
    "as", "break", "const", "continue", "else", "enum", "extern", "false", "fn", "for", "if",
    "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "static",
    "struct", "trait", "true", "type", "unsafe", "use", "where", "while", "async", "await", "dyn",
    "abstract", "become", "box", "do", "final", "macro", "override", "priv", "typeof", "unsized",
    "virtual", "yield", "try", "gen",
];

/// Definitions not generated (hand-written or not wire objects).
fn skipped(def: &Definition) -> bool {
    let n = def.name.as_str();
    n.starts_with("tls")
        || matches!(
            n,
            "ipPort" | "ipPortSecret" | "accessPointRule" | "configSimple"
        )
}

/// `inputPeerUser` -> `InputPeerUser`, `server_DH_params_ok` -> `ServerDHParamsOk`.
fn rust_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for part in name.split('_') {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    out
}

/// Class name shown in `to_dict()['_']`: snake case to camel case, `Request` appended to functions.
fn class_label_of(name: &str, function: bool) -> String {
    let mut s = String::new();
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '_'
            && let Some(&n) = chars.peek()
            && n.is_ascii_lowercase()
        {
            s.extend(n.to_uppercase());
            chars.next();
            continue;
        }
        s.push(c);
    }
    let mut out = String::new();
    let mut it = s.chars();
    if let Some(f) = it.next() {
        out.extend(f.to_uppercase());
    }
    out.extend(it.filter(|&c| c != '_'));
    if function {
        out.push_str("Request");
    }
    out
}

fn field_ident(name: &str) -> String {
    match name {
        "self" => "is_self".into(),
        "crate" | "super" | "Self" => format!("{name}_"),
        n if RUST_KEYWORDS.contains(&n) => format!("r#{n}"),
        n => n.into(),
    }
}

fn var_ident(name: &str) -> String {
    format!("f_{name}")
}

fn field_label_of(name: &str) -> String {
    match name {
        "self" => "is_self".into(),
        "from" => "from_".into(),
        n => n.into(),
    }
}

fn is_date(name: &str, ty: &FTy) -> bool {
    let base = match ty {
        FTy::Vec(inner) | FTy::BareVec(inner) => inner.as_ref(),
        t => t,
    };
    matches!(base, FTy::Int)
        && (name
            .split('_')
            .any(|p| matches!(p, "date" | "until" | "since"))
            || matches!(name, "expires" | "expires_at" | "was_online"))
}

/// Resolved field type.
#[derive(Clone, Debug)]
enum FTy {
    Int,
    Long,
    Double,
    Int128,
    Int256,
    Str,
    /// mtproto `string`: binary on the wire, text in `to_dict()`.
    TextBytes,
    Bytes,
    Bool,
    True,
    Vec(Box<FTy>),
    BareVec(Box<FTy>),
    Boxed(String),
    Bare(String),
    Generic(String),
}

struct Ctx {
    flavor: Flavor,
    /// boxed type full name -> rust path
    enum_paths: HashMap<String, String>,
    /// bare constructor full name -> rust path
    bare_paths: HashMap<String, String>,
}

impl Ctx {
    fn resolve(&self, ty: &Ty, auth: bool) -> Result<FTy> {
        if ty.generic_ref {
            return Ok(FTy::Generic(ty.name.clone()));
        }
        if let Some(arg) = &ty.generic_arg {
            let inner = Box::new(self.resolve(arg, auth)?);
            return Ok(if ty.bare {
                FTy::BareVec(inner)
            } else {
                FTy::Vec(inner)
            });
        }
        if ty.namespace.is_none() {
            let prim = match ty.name.as_str() {
                "int" => Some(FTy::Int),
                "long" => Some(FTy::Long),
                "double" => Some(FTy::Double),
                "int128" => Some(FTy::Int128),
                "int256" => Some(FTy::Int256),
                "string" if self.flavor == Flavor::Mtproto && auth => Some(FTy::Bytes),
                "string" if self.flavor == Flavor::Mtproto => Some(FTy::TextBytes),
                "string" => Some(FTy::Str),
                "bytes" => Some(FTy::Bytes),
                "Bool" => Some(FTy::Bool),
                "true" => Some(FTy::True),
                _ => None,
            };
            if let Some(p) = prim {
                return Ok(p);
            }
        }
        let full = ty.full_name();
        if ty.bare {
            if let Some(p) = self.bare_paths.get(&full) {
                return Ok(FTy::Bare(p.clone()));
            }
        } else if let Some(p) = self.enum_paths.get(&full) {
            return Ok(FTy::Boxed(p.clone()));
        }
        bail!("unknown type {full}")
    }
}

/// Auth key exchange definitions, whose `string` fields are shown as bytes rather than text.
fn is_auth_def(def: &Definition) -> bool {
    matches!(
        def.ty.name.as_str(),
        "ResPQ"
            | "P_Q_inner_data"
            | "Server_DH_Params"
            | "Server_DH_inner_data"
            | "Client_DH_Inner_Data"
    ) || matches!(def.name.as_str(), "req_DH_params" | "set_client_DH_params")
}

fn rust_ty(t: &FTy) -> String {
    match t {
        FTy::Int => "i32".into(),
        FTy::Long => "i64".into(),
        FTy::Double => "f64".into(),
        FTy::Int128 => "[u8; 16]".into(),
        FTy::Int256 => "[u8; 32]".into(),
        FTy::Str => "String".into(),
        FTy::Bytes | FTy::TextBytes => "Vec<u8>".into(),
        FTy::Bool | FTy::True => "bool".into(),
        FTy::Vec(i) | FTy::BareVec(i) => format!("Vec<{}>", rust_ty(i)),
        FTy::Boxed(p) | FTy::Bare(p) => p.clone(),
        FTy::Generic(g) => g.clone(),
    }
}

/// Whether `serialize`/`deserialize` of the Rust type gives the TL encoding directly.
fn is_direct(t: &FTy) -> bool {
    match t {
        FTy::Bare(_) | FTy::BareVec(_) => false,
        FTy::Vec(i) => is_direct(i),
        _ => true,
    }
}

fn ser(t: &FTy, expr: &str, out: &mut String, depth: usize) {
    match t {
        FTy::Bare(_) => {
            let _ = writeln!(out, "{expr}.serialize_bare(buf);");
        }
        FTy::Vec(inner) | FTy::BareVec(inner) if !is_direct(t) => {
            let var = format!("x{depth}");
            if matches!(t, FTy::Vec(_)) {
                out.push_str("buf.extend_from_slice(&crate::runtime::VECTOR_ID.to_le_bytes());\n");
            }
            let _ = writeln!(out, "crate::runtime::write_count(buf, {expr}.len());");
            let _ = writeln!(out, "for {var} in {expr}.iter() {{");
            ser(inner, &var, out, depth + 1);
            out.push_str("}\n");
        }
        _ => {
            let _ = writeln!(out, "{expr}.serialize(buf);");
        }
    }
}

fn de(t: &FTy, depth: usize) -> String {
    match t {
        FTy::Bare(p) => format!("{p}::deserialize_bare(c)?"),
        FTy::Vec(inner) | FTy::BareVec(inner) if !is_direct(t) => {
            let check = if matches!(t, FTy::Vec(_)) {
                "crate::runtime::expect_vector(c)?;"
            } else {
                ""
            };
            format!(
                "{{ {check} let n{depth} = crate::runtime::read_count(c)?; \
                 let mut v{depth} = Vec::with_capacity(crate::runtime::capacity_for(n{depth}, c)); \
                 for _ in 0..n{depth} {{ v{depth}.push({}); }} v{depth} }}",
                de(inner, depth + 1)
            )
        }
        other => format!("<{}>::deserialize(c)?", rust_ty(other)),
    }
}

struct Field {
    name: String,
    ident: String,
    ty: FTy,
    flag: Option<(String, u32)>,
}

struct Item<'a> {
    def: &'a Definition,
    rust: String,
    label: String,
    fields: Vec<Field>,
    generics: Vec<String>,
}

impl Item<'_> {
    fn field_rust_ty(f: &Field) -> String {
        match (&f.flag, &f.ty) {
            (Some(_), FTy::True) => "bool".into(),
            (Some(_), t) => format!("Option<{}>", rust_ty(t)),
            (None, t) => rust_ty(t),
        }
    }
}

fn build_item<'a>(ctx: &Ctx, def: &'a Definition) -> Result<Item<'a>> {
    let mut fields = Vec::new();
    let mut generics = Vec::new();
    for p in &def.params {
        match &p.kind {
            ParamKind::Generic => generics.push(p.name.clone()),
            ParamKind::Flags => {}
            ParamKind::Normal { ty, flag } => fields.push(Field {
                name: p.name.clone(),
                ident: field_ident(&p.name),
                ty: ctx.resolve(ty, is_auth_def(def))?,
                flag: flag.as_ref().map(|f| (f.name.clone(), f.index)),
            }),
        }
    }
    Ok(Item {
        def,
        rust: rust_name(&def.name),
        label: class_label_of(&def.name, def.category == Category::Function),
        fields,
        generics,
    })
}

fn module_of(ns: Option<&String>) -> String {
    ns.cloned().unwrap_or_default()
}

fn path(kind: &str, ns: Option<&String>, name: &str) -> String {
    match ns {
        Some(ns) => format!("crate::{kind}::{ns}::{name}"),
        None => format!("crate::{kind}::{name}"),
    }
}

fn gen_struct(item: &Item<'_>, out: &mut String) {
    let def = item.def;
    let generics = if item.generics.is_empty() {
        String::new()
    } else {
        format!("<{}>", item.generics.join(", "))
    };
    let _ = writeln!(out, "/// `{}`", def.source.replace('`', "'"));
    out.push_str("#[derive(Debug, Clone, PartialEq)]\n");
    if item.fields.is_empty() {
        let _ = writeln!(out, "pub struct {};", item.rust);
    } else {
        let _ = writeln!(out, "pub struct {}{generics} {{", item.rust);
        for f in &item.fields {
            let _ = writeln!(out, "pub {}: {},", f.ident, Item::field_rust_ty(f));
        }
        out.push_str("}\n");
    }

    let bounds = |b: &str| -> String {
        if item.generics.is_empty() {
            String::new()
        } else {
            format!(
                "<{}>",
                item.generics
                    .iter()
                    .map(|g| format!("{g}: {b}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    };
    let id = def.id;
    let _ = writeln!(
        out,
        "impl{} crate::runtime::Identifiable for {}{generics} {{ const CONSTRUCTOR_ID: u32 = {id:#010x}; }}",
        bounds("crate::runtime::Serializable"),
        item.rust
    );

    // serialize_bare
    let _ = writeln!(
        out,
        "impl{} {}{generics} {{",
        bounds("crate::runtime::Serializable"),
        item.rust
    );
    out.push_str("/// Writes the constructor body (no id).\n");
    out.push_str("#[allow(unused_variables)]\npub fn serialize_bare(&self, buf: &mut Vec<u8>) {\n");
    out.push_str("#[allow(unused_imports)] use crate::runtime::Serializable as _;\n");
    for p in &def.params {
        match &p.kind {
            ParamKind::Generic => {}
            ParamKind::Flags => {
                let mut parts = Vec::new();
                for f in &item.fields {
                    if let Some((fname, idx)) = &f.flag
                        && *fname == p.name
                    {
                        let cond = if matches!(f.ty, FTy::True) {
                            format!("self.{}", f.ident)
                        } else {
                            format!("self.{}.is_some()", f.ident)
                        };
                        parts.push(format!("if {cond} {{ 1u32 << {idx} }} else {{ 0 }}"));
                    }
                }
                if parts.is_empty() {
                    parts.push("0u32".into());
                }
                let joined = if parts.len() == 1 {
                    parts.join("")
                } else {
                    parts
                        .iter()
                        .map(|p| format!("({p})"))
                        .collect::<Vec<_>>()
                        .join(" | ")
                };
                let _ = writeln!(out, "let {} : u32 = {joined};", var_ident(&p.name));
                let _ = writeln!(out, "{}.serialize(buf);", var_ident(&p.name));
            }
            ParamKind::Normal { .. } => {
                let Some(f) = item.fields.iter().find(|f| f.name == p.name) else {
                    continue;
                };
                match (&f.flag, &f.ty) {
                    (Some(_), FTy::True) => {}
                    (Some(_), t) => {
                        let _ = writeln!(out, "if let Some(x) = &self.{} {{", f.ident);
                        ser(t, "x", out, 0);
                        out.push_str("}\n");
                    }
                    (None, t) => ser(t, &format!("self.{}", f.ident), out, 0),
                }
            }
        }
    }
    out.push_str("}\n");
    out.push_str("}\n");

    let is_fn = def.category == Category::Function;
    let _ = writeln!(
        out,
        "impl{} crate::runtime::Serializable for {}{generics} {{ fn serialize(&self, buf: &mut Vec<u8>) {{ buf.extend_from_slice(&{id:#010x}u32.to_le_bytes()); self.serialize_bare(buf); }} }}",
        bounds("crate::runtime::Serializable"),
        item.rust
    );

    if !is_fn {
        // deserialize_bare + Deserializable (boxed)
        let _ = writeln!(out, "impl {} {{", item.rust);
        out.push_str(
            "/// Reads the constructor body (no id).\n///\n/// # Errors\n/// On malformed input.\n",
        );
        out.push_str("#[allow(unused_variables)]\npub fn deserialize_bare(c: &mut crate::runtime::Cursor<'_>) -> Result<Self, crate::runtime::DeserializeError> {\n");
        out.push_str("#[allow(unused_imports)] use crate::runtime::Deserializable as _;\n");
        for p in &def.params {
            match &p.kind {
                ParamKind::Generic => {}
                ParamKind::Flags => {
                    let _ = writeln!(out, "let {} = u32::deserialize(c)?;", var_ident(&p.name));
                }
                ParamKind::Normal { .. } => {
                    let Some(f) = item.fields.iter().find(|f| f.name == p.name) else {
                        continue;
                    };
                    let v = var_ident(&f.name);
                    match (&f.flag, &f.ty) {
                        (Some((fl, idx)), FTy::True) => {
                            let _ = writeln!(
                                out,
                                "let {v} = {} & (1u32 << {idx}) != 0;",
                                var_ident(fl)
                            );
                        }
                        (Some((fl, idx)), t) => {
                            let _ = writeln!(
                                out,
                                "let {v} = if {} & (1u32 << {idx}) != 0 {{ Some({}) }} else {{ None }};",
                                var_ident(fl),
                                de(t, 0)
                            );
                        }
                        (None, t) => {
                            let _ = writeln!(out, "let {v} = {};", de(t, 0));
                        }
                    }
                }
            }
        }
        if item.fields.is_empty() {
            out.push_str("Ok(Self)\n");
        } else {
            out.push_str("Ok(Self {\n");
            for f in &item.fields {
                let _ = writeln!(out, "{}: {},", f.ident, var_ident(&f.name));
            }
            out.push_str("})\n");
        }
        out.push_str("}\n}\n");
        let _ = writeln!(
            out,
            "impl crate::runtime::Deserializable for {0} {{ fn deserialize(c: &mut crate::runtime::Cursor<'_>) -> Result<Self, crate::runtime::DeserializeError> {{ match c.u32()? {{ {id:#010x} => Self::deserialize_bare(c), id => Err(crate::runtime::DeserializeError::UnexpectedConstructor {{ id, expected_type: \"{1}\" }}) }} }} }}",
            item.rust, def.name
        );
    }

    // reflection order: required args first, then flagged ones and random_id.
    let mut ordered: Vec<&Field> = item.fields.iter().collect();
    ordered.sort_by_key(|f| f.flag.is_some() || f.name == "random_id");
    let _ = writeln!(
        out,
        "impl{} crate::runtime::TlReflect for {}{generics} {{ fn reflect(&self) -> crate::pretty::PrettyValue {{ crate::pretty::PrettyValue::Object {{ name: \"{}\", fields: vec![",
        bounds("crate::runtime::TlReflect"),
        item.rust,
        item.label
    );
    for f in ordered {
        let field_label = field_label_of(&f.name);
        let date = is_date(&f.name, &f.ty);
        let value = match (&f.flag, &f.ty) {
            (_, FTy::True) => format!("crate::pretty::PrettyValue::Bool(self.{})", f.ident),
            (Some(_), FTy::Vec(_) | FTy::BareVec(_)) if date => format!(
                "self.{}.as_ref().map_or(crate::pretty::PrettyValue::List(vec![]), |v| crate::pretty::PrettyValue::List(v.iter().map(|d| crate::pretty::PrettyValue::Date(*d)).collect()))",
                f.ident
            ),
            (Some(_), FTy::Vec(_) | FTy::BareVec(_)) => format!(
                "self.{}.as_ref().map_or(crate::pretty::PrettyValue::List(vec![]), crate::runtime::TlReflect::reflect)",
                f.ident
            ),
            (Some(_), _) if date => format!(
                "self.{}.map_or(crate::pretty::PrettyValue::None, crate::pretty::PrettyValue::Date)",
                f.ident
            ),
            (None, FTy::Vec(_) | FTy::BareVec(_)) if date => format!(
                "crate::pretty::PrettyValue::List(self.{}.iter().map(|d| crate::pretty::PrettyValue::Date(*d)).collect())",
                f.ident
            ),
            (None, _) if date => format!("crate::pretty::PrettyValue::Date(self.{})", f.ident),
            (None, FTy::TextBytes) => format!(
                "crate::pretty::PrettyValue::Str(String::from_utf8_lossy(&self.{}).into_owned())",
                f.ident
            ),
            (Some(_), FTy::TextBytes) => format!(
                "self.{}.as_ref().map_or(crate::pretty::PrettyValue::None, |b| crate::pretty::PrettyValue::Str(String::from_utf8_lossy(b).into_owned()))",
                f.ident
            ),
            (None, FTy::BareVec(_) | FTy::Vec(_)) if !is_direct(&f.ty) => format!(
                "crate::pretty::PrettyValue::List(self.{}.iter().map(crate::runtime::TlReflect::reflect).collect())",
                f.ident
            ),
            _ => format!("crate::runtime::TlReflect::reflect(&self.{})", f.ident),
        };
        let _ = writeln!(out, "(\"{field_label}\", {value}),");
    }
    out.push_str("] } } }\n");
}

fn variant_names(type_rust: &str, ctors: &[&Item<'_>]) -> Vec<String> {
    let mut names: Vec<String> = ctors
        .iter()
        .map(|c| match c.rust.strip_prefix(type_rust) {
            Some(rest)
                if !rest.is_empty()
                    && rest.chars().next().is_some_and(char::is_uppercase)
                    && rest != "Self" =>
            {
                rest.to_owned()
            }
            _ => c.rust.clone(),
        })
        .collect();
    let mut seen = HashMap::new();
    for n in &names {
        *seen.entry(n.clone()).or_insert(0) += 1;
    }
    for (i, n) in names.iter_mut().enumerate() {
        if seen.get(n).copied().unwrap_or(0) > 1
            && let Some(c) = ctors.get(i)
        {
            n.clone_from(&c.rust);
        }
    }
    names
}

/// `impl Entities` for an API enum: exposes the top-level `users` / `chats` vectors that the
/// entity cache reads.
fn gen_entities(rust: &str, variants: &[String], ctors: &[&Item<'_>], out: &mut String) {
    let pick = |name: &str, elem: &str| -> Vec<String> {
        variants
            .iter()
            .zip(ctors)
            .filter(|(_, c)| {
                c.fields.iter().any(|f| {
                    f.name == name
                        && f.flag.is_none()
                        && rust_ty(&f.ty) == format!("Vec<crate::enums::{elem}>")
                })
            })
            .map(|(v, _)| v.clone())
            .collect()
    };
    let users = pick("users", "User");
    let chats = pick("chats", "Chat");
    if users.is_empty() && chats.is_empty() {
        let _ = writeln!(out, "impl crate::Entities for {rust} {{}}");
        return;
    }
    let _ = writeln!(out, "impl crate::Entities for {rust} {{");
    for (method, elem, list) in [("users", "User", &users), ("chats", "Chat", &chats)] {
        if list.is_empty() {
            continue;
        }
        let _ = writeln!(
            out,
            "fn {method}(&self) -> &[crate::enums::{elem}] {{ match self {{"
        );
        for v in list {
            let _ = writeln!(out, "Self::{v}(x) => &x.{method},");
        }
        if list.len() < variants.len() {
            out.push_str("#[allow(unreachable_patterns)] _ => &[],\n");
        }
        out.push_str("} }\n");
    }
    out.push_str("}\n");
}

fn gen_enum(ty: &Ty, rust: &str, ctors: &[&Item<'_>], api: bool, out: &mut String) {
    let variants = variant_names(rust, ctors);
    if api {
        gen_entities(rust, &variants, ctors, out);
    }
    let _ = writeln!(out, "/// TL type `{}`.", ty.full_name());
    out.push_str("#[derive(Debug, Clone, PartialEq)]\n#[non_exhaustive]\n");
    let _ = writeln!(out, "pub enum {rust} {{");
    for (v, c) in variants.iter().zip(ctors) {
        let _ = writeln!(out, "/// `{}`", c.def.full_name());
        if c.fields.is_empty() {
            let _ = writeln!(out, "{v},");
        } else {
            let _ = writeln!(
                out,
                "{v}(Box<{}>),",
                path("types", c.def.namespace.as_ref(), &c.rust)
            );
        }
    }
    out.push_str("}\n");
    let _ = writeln!(out, "impl crate::runtime::VectorElem for {rust} {{}}");
    // Serializable
    let _ = writeln!(
        out,
        "impl crate::runtime::Serializable for {rust} {{ fn serialize(&self, buf: &mut Vec<u8>) {{ match self {{"
    );
    for (v, c) in variants.iter().zip(ctors) {
        let id = c.def.id;
        if c.fields.is_empty() {
            let _ = writeln!(
                out,
                "Self::{v} => buf.extend_from_slice(&{id:#010x}u32.to_le_bytes()),"
            );
        } else {
            let _ = writeln!(
                out,
                "Self::{v}(x) => {{ buf.extend_from_slice(&{id:#010x}u32.to_le_bytes()); x.serialize_bare(buf); }}"
            );
        }
    }
    out.push_str("} } }\n");
    // Deserializable
    let _ = writeln!(
        out,
        "impl crate::runtime::Deserializable for {rust} {{ fn deserialize(c: &mut crate::runtime::Cursor<'_>) -> Result<Self, crate::runtime::DeserializeError> {{ Ok(match c.u32()? {{"
    );
    for (v, cd) in variants.iter().zip(ctors) {
        let id = cd.def.id;
        if cd.fields.is_empty() {
            let _ = writeln!(out, "{id:#010x} => Self::{v},");
        } else {
            let _ = writeln!(
                out,
                "{id:#010x} => Self::{v}(Box::new({}::deserialize_bare(c)?)),",
                path("types", cd.def.namespace.as_ref(), &cd.rust)
            );
        }
    }
    let _ = writeln!(
        out,
        "id => return Err(crate::runtime::DeserializeError::UnexpectedConstructor {{ id, expected_type: \"{}\" }}),",
        ty.full_name()
    );
    out.push_str("}) } }\n");
    // Reflect
    let _ = writeln!(
        out,
        "impl crate::runtime::TlReflect for {rust} {{ fn reflect(&self) -> crate::pretty::PrettyValue {{ match self {{"
    );
    for (v, c) in variants.iter().zip(ctors) {
        if c.fields.is_empty() {
            let _ = writeln!(
                out,
                "Self::{v} => crate::pretty::PrettyValue::Object {{ name: \"{}\", fields: vec![] }},",
                c.label
            );
        } else {
            let _ = writeln!(
                out,
                "Self::{v}(x) => crate::runtime::TlReflect::reflect(x.as_ref()),"
            );
        }
    }
    out.push_str("} } }\n");
    // Constructor id of the current variant
    let _ = writeln!(
        out,
        "impl {rust} {{ /// Constructor id of this value.\n pub fn constructor_id(&self) -> u32 {{ match self {{"
    );
    for (v, c) in variants.iter().zip(ctors) {
        let pat = if c.fields.is_empty() {
            format!("Self::{v}")
        } else {
            format!("Self::{v}(_)")
        };
        let _ = writeln!(out, "{pat} => {:#010x},", c.def.id);
    }
    out.push_str("} } }\n");
    // From impls
    for (v, c) in variants.iter().zip(ctors) {
        let p = path("types", c.def.namespace.as_ref(), &c.rust);
        if c.fields.is_empty() {
            let _ = writeln!(
                out,
                "impl From<{p}> for {rust} {{ fn from(_: {p}) -> Self {{ Self::{v} }} }}"
            );
        } else {
            let _ = writeln!(
                out,
                "impl From<{p}> for {rust} {{ fn from(x: {p}) -> Self {{ Self::{v}(Box::new(x)) }} }}"
            );
        }
    }
}

fn return_ty(ctx: &Ctx, item: &Item<'_>) -> Result<String> {
    let ty = &item.def.ty;
    if item.generics.contains(&ty.name) && ty.namespace.is_none() {
        return Ok(format!("{}::Return", ty.name));
    }
    Ok(rust_ty(&ctx.resolve(ty, is_auth_def(item.def))?))
}

/// Generates one module tree (types, enums, functions) for a schema.
pub(crate) fn generate(schema: &Schema, flavor: Flavor, layer: Option<i32>) -> Result<String> {
    let defs: Vec<&Definition> = schema.definitions.iter().filter(|d| !skipped(d)).collect();

    let mut ctx = Ctx {
        flavor,
        enum_paths: HashMap::new(),
        bare_paths: HashMap::new(),
    };
    // abstract types (ordered by first appearance)
    let mut type_order: Vec<Ty> = Vec::new();
    let mut seen_types = HashSet::new();
    for d in defs.iter().filter(|d| d.category == Category::Type) {
        let full = d.ty.full_name();
        if seen_types.insert(full.clone()) {
            type_order.push(d.ty.clone());
            ctx.enum_paths.insert(
                full,
                path("enums", d.ty.namespace.as_ref(), &rust_name(&d.ty.name)),
            );
        }
        ctx.bare_paths.insert(
            d.full_name(),
            path("types", d.namespace.as_ref(), &rust_name(&d.name)),
        );
    }

    let mut items = Vec::new();
    for d in &defs {
        items.push(build_item(&ctx, d)?);
    }

    // Check name collisions per module.
    let mut names: HashSet<(Category, String, String)> = HashSet::new();
    for it in &items {
        let key = (
            it.def.category,
            module_of(it.def.namespace.as_ref()),
            it.rust.clone(),
        );
        if !names.insert(key) {
            bail!("name collision: {}", it.def.full_name());
        }
    }

    let mut out = String::new();
    out.push_str("// @generated by tl-gen from the TL schema. Do not edit.\n\n");
    if let Some(layer) = layer {
        let _ = writeln!(
            out,
            "/// API layer of the generated schema.\npub const LAYER: i32 = {layer};\n"
        );
    }

    // types
    let mut types_by_ns: BTreeMap<String, String> = BTreeMap::new();
    let mut fns_by_ns: BTreeMap<String, String> = BTreeMap::new();
    for it in &items {
        let ns = module_of(it.def.namespace.as_ref());
        let buf = match it.def.category {
            Category::Type => types_by_ns.entry(ns).or_default(),
            Category::Function => fns_by_ns.entry(ns).or_default(),
        };
        gen_struct(it, buf);
        if it.def.category == Category::Function {
            let ret = return_ty(&ctx, it)?;
            if it.generics.is_empty() {
                let _ = writeln!(
                    buf,
                    "impl crate::runtime::RemoteCall for {} {{ type Return = {ret}; }}",
                    it.rust
                );
            } else {
                let g = it.generics.join(", ");
                let b = it
                    .generics
                    .iter()
                    .map(|g| format!("{g}: crate::runtime::RemoteCall"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let _ = writeln!(
                    buf,
                    "impl<{b}> crate::runtime::RemoteCall for {}<{g}> {{ type Return = {ret}; }}",
                    it.rust
                );
            }
        }
    }

    if flavor == Flavor::Api {
        let mut vec_returns: BTreeSet<String> = BTreeSet::new();
        for it in items
            .iter()
            .filter(|i| i.def.category == Category::Function)
        {
            let ret = return_ty(&ctx, it)?;
            if ret.starts_with("Vec<crate::enums::") {
                vec_returns.insert(ret);
            }
        }
        for ret in vec_returns {
            if ret == "Vec<crate::enums::User>" {
                let _ = writeln!(
                    out,
                    "impl crate::Entities for {ret} {{ fn users(&self) -> &[crate::enums::User] {{ self }} }}"
                );
            } else {
                let _ = writeln!(out, "impl crate::Entities for {ret} {{}}");
            }
        }
    }

    let mut enums_by_ns: BTreeMap<String, String> = BTreeMap::new();
    for ty in &type_order {
        let ctors: Vec<&Item<'_>> = items
            .iter()
            .filter(|i| i.def.category == Category::Type && i.def.ty.full_name() == ty.full_name())
            .collect();
        let buf = enums_by_ns
            .entry(module_of(ty.namespace.as_ref()))
            .or_default();
        gen_enum(ty, &rust_name(&ty.name), &ctors, flavor == Flavor::Api, buf);
    }

    // Dynamic decoding by constructor id (tests, logging, untyped payloads).
    out.push_str(
        "/// Decodes any boxed constructor, returning its reflection and re-serialised bytes.\n",
    );
    out.push_str("///\n/// Returns `None` for unknown constructor ids.\n");
    out.push_str("pub fn decode_any(bytes: &[u8]) -> Option<Result<(crate::pretty::PrettyValue, Vec<u8>), crate::runtime::DeserializeError>> {\n");
    out.push_str("use crate::runtime::{Deserializable as _, Serializable as _, TlReflect as _};\n");
    out.push_str("let id = crate::runtime::Cursor::new(bytes).peek_u32().ok()?;\n");
    out.push_str("fn go<T: crate::runtime::Deserializable + crate::runtime::Serializable + crate::runtime::TlReflect>(b: &[u8]) -> Result<(crate::pretty::PrettyValue, Vec<u8>), crate::runtime::DeserializeError> { let v = T::from_bytes(b)?; Ok((v.reflect(), v.to_bytes())) }\n");
    out.push_str("Some(match id {\n");
    for ty in &type_order {
        let p = path("enums", ty.namespace.as_ref(), &rust_name(&ty.name));
        for it in items
            .iter()
            .filter(|i| i.def.category == Category::Type && i.def.ty.full_name() == ty.full_name())
        {
            let _ = writeln!(out, "{:#010x} => go::<{p}>(bytes),", it.def.id);
        }
    }
    out.push_str("_ => return None,\n})\n}\n");

    for (kind, map) in [
        ("types", &types_by_ns),
        ("enums", &enums_by_ns),
        ("functions", &fns_by_ns),
    ] {
        let _ = writeln!(out, "/// Generated `{kind}`.\npub mod {kind} {{");
        for (ns, code) in map {
            if ns.is_empty() {
                out.push_str(code);
            } else {
                let _ = writeln!(out, "/// Namespace `{ns}`.\npub mod {ns} {{\n{code}}}");
            }
        }
        out.push_str("}\n");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(rust_name("server_DH_params_ok"), "ServerDHParamsOk");
        assert_eq!(
            class_label_of("server_DH_params_ok", false),
            "ServerDHParamsOk"
        );
        assert_eq!(class_label_of("p_q_inner_data", false), "PQInnerData");
        assert_eq!(class_label_of("getHistory", true), "GetHistoryRequest");
        assert_eq!(field_ident("type"), "r#type");
        assert_eq!(field_ident("self"), "is_self");
        assert!(is_date("until_date", &FTy::Int));
        assert!(is_date("date", &FTy::Int));
        assert!(!is_date("dates", &FTy::Int));
        assert!(!is_date("date", &FTy::Long));
    }
}
