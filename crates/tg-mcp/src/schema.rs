//! Compiles tool input schemas into validation types.
//!
//! Every tool parameter is described by a JSON Schema in the tool catalog.
//! Only a small vocabulary appears in practice (`integer`, `string`,
//! `boolean`, `number`, string enums, arrays, free-form objects, one nested
//! object type behind `$ref`, and `anyOf` for unions and nullable values).
//! [`ParamType`] names the type each shape stands for, which decides coercion
//! rules and error text.

use std::sync::Arc;

use serde_json::{Map, Value};

/// Error raised when a schema uses a shape this module does not understand.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unsupported schema at {path}: {reason}")]
pub struct SchemaError {
    /// JSON-pointer-like location of the offending schema.
    pub path: String,
    /// What was wrong with it.
    pub reason: String,
}

/// The parameter type a schema describes.
#[derive(Debug, Clone, PartialEq)]
pub enum ParamType {
    /// `integer`
    Int,
    /// `string`
    Str,
    /// `boolean`
    Bool,
    /// `number`
    Float,
    /// Any value (an empty schema).
    Any,
    /// Free-form `object`.
    Dict,
    /// String `enum`.
    Literal(Vec<String>),
    /// `array` of one item type.
    List(Box<ParamType>),
    /// A nested object type referenced through `$defs`.
    TypedDict(Arc<ObjectSchema>),
    /// `anyOf` over several types, without `null`.
    Union(Vec<ParamType>),
    /// `anyOf` of one type and `null`.
    Nullable(Box<ParamType>),
}

impl ParamType {
    /// Label used in error locations to say which member of a union failed,
    /// e.g. `list[union[int,str]]`.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Int => "int".to_owned(),
            Self::Str => "str".to_owned(),
            Self::Bool => "bool".to_owned(),
            Self::Float => "float".to_owned(),
            Self::Any => "any".to_owned(),
            Self::Dict => "dict[str,any]".to_owned(),
            Self::Literal(values) => {
                let quoted: Vec<String> = values.iter().map(|v| format!("'{v}'")).collect();
                format!("literal[{}]", quoted.join(","))
            }
            Self::List(item) => format!("list[{}]", item.label()),
            Self::TypedDict(object) => object.title.clone(),
            Self::Union(choices) => {
                let labels: Vec<String> = choices.iter().map(Self::label).collect();
                format!("union[{}]", labels.join(","))
            }
            Self::Nullable(inner) => format!("nullable[{}]", inner.label()),
        }
    }
}

/// One named field of an object schema.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldSchema {
    /// Property name.
    pub name: String,
    /// Declared type.
    pub ty: ParamType,
    /// Default applied when the argument is absent; `None` means required.
    pub default: Option<Value>,
    /// The type is exactly `string`. JSON pre-parsing is skipped for these
    /// fields.
    pub plain_str: bool,
}

/// An object schema: the arguments of a tool, or a nested object type.
#[derive(Debug, Clone, PartialEq)]
pub struct ObjectSchema {
    /// The schema `title` (`<tool>Arguments` for tool arguments).
    pub title: String,
    /// Fields in declaration order.
    pub fields: Vec<FieldSchema>,
}

impl ObjectSchema {
    /// Compiles a tool `inputSchema`.
    ///
    /// # Errors
    ///
    /// Returns [`SchemaError`] when the schema uses an unsupported shape.
    pub fn compile(schema: &Map<String, Value>) -> Result<Self, SchemaError> {
        let defs = schema.get("$defs").and_then(Value::as_object);
        compile_object(schema, defs, "#")
    }

    /// Looks a field up by name.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&FieldSchema> {
        self.fields.iter().find(|f| f.name == name)
    }
}

fn err(path: &str, reason: impl Into<String>) -> SchemaError {
    SchemaError {
        path: path.to_owned(),
        reason: reason.into(),
    }
}

fn compile_object(
    schema: &Map<String, Value>,
    defs: Option<&Map<String, Value>>,
    path: &str,
) -> Result<ObjectSchema, SchemaError> {
    let title = schema
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| err(path, "object schema without a title"))?
        .to_owned();
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |names| {
            names.iter().filter_map(Value::as_str).collect()
        });
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| err(path, "object schema without properties"))?;

    let mut fields = Vec::with_capacity(properties.len());
    for (name, prop) in properties {
        let prop_path = format!("{path}/properties/{name}");
        let prop = prop
            .as_object()
            .ok_or_else(|| err(&prop_path, "property schema is not an object"))?;
        let ty = compile_type(prop, defs, &prop_path)?;
        let default = if required.contains(&name.as_str()) {
            None
        } else {
            Some(
                prop.get("default")
                    .cloned()
                    .ok_or_else(|| err(&prop_path, "optional property without a default"))?,
            )
        };
        let plain_str = ty == ParamType::Str;
        fields.push(FieldSchema {
            name: name.clone(),
            ty,
            default,
            plain_str,
        });
    }
    Ok(ObjectSchema { title, fields })
}

fn compile_type(
    schema: &Map<String, Value>,
    defs: Option<&Map<String, Value>>,
    path: &str,
) -> Result<ParamType, SchemaError> {
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let name = reference
            .strip_prefix("#/$defs/")
            .ok_or_else(|| err(path, format!("unsupported $ref {reference}")))?;
        let def = defs
            .and_then(|d| d.get(name))
            .and_then(Value::as_object)
            .ok_or_else(|| err(path, format!("dangling $ref {reference}")))?;
        let object = compile_object(def, defs, &format!("#/$defs/{name}"))?;
        return Ok(ParamType::TypedDict(Arc::new(object)));
    }

    if let Some(choices) = schema.get("anyOf").and_then(Value::as_array) {
        let mut nullable = false;
        let mut members = Vec::with_capacity(choices.len());
        for (i, choice) in choices.iter().enumerate() {
            let choice_path = format!("{path}/anyOf/{i}");
            let choice = choice
                .as_object()
                .ok_or_else(|| err(&choice_path, "anyOf member is not an object"))?;
            if choice.get("type").and_then(Value::as_str) == Some("null") {
                nullable = true;
            } else {
                members.push(compile_type(choice, defs, &choice_path)?);
            }
        }
        let inner = match members.len() {
            0 => return Err(err(path, "anyOf with only null")),
            1 => members.pop().unwrap_or(ParamType::Any),
            _ => ParamType::Union(members),
        };
        return Ok(if nullable {
            ParamType::Nullable(Box::new(inner))
        } else {
            inner
        });
    }

    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        let values = values
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| err(path, "non-string enum member"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(ParamType::Literal(values));
    }

    match schema.get("type").and_then(Value::as_str) {
        None => {
            // `{}` (possibly with a title) accepts any value.
            if schema.keys().all(|k| k == "title" || k == "description") {
                Ok(ParamType::Any)
            } else {
                Err(err(path, "schema without a type"))
            }
        }
        Some("integer") => Ok(ParamType::Int),
        Some("string") => Ok(ParamType::Str),
        Some("boolean") => Ok(ParamType::Bool),
        Some("number") => Ok(ParamType::Float),
        Some("array") => {
            let items = schema
                .get("items")
                .and_then(Value::as_object)
                .ok_or_else(|| err(path, "array without items"))?;
            let item = compile_type(items, defs, &format!("{path}/items"))?;
            Ok(ParamType::List(Box::new(item)))
        }
        Some("object") => {
            if schema.contains_key("properties") {
                Err(err(path, "inline object schemas are not supported"))
            } else {
                Ok(ParamType::Dict)
            }
        }
        Some(other) => Err(err(path, format!("unsupported type {other}"))),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn compile(value: &Value) -> ObjectSchema {
        let Value::Object(map) = value else {
            unreachable!("test schema must be an object")
        };
        match ObjectSchema::compile(map) {
            Ok(schema) => schema,
            Err(e) => unreachable!("{e}"),
        }
    }

    #[test]
    fn compiles_common_shapes() {
        let schema = compile(&json!({
            "title": "demoArguments",
            "type": "object",
            "required": ["chat_id"],
            "properties": {
                "chat_id": {"anyOf": [{"type": "integer"}, {"type": "string"}], "title": "Chat Id"},
                "limit": {"default": 20, "title": "Limit", "type": "integer"},
                "account": {"anyOf": [{"type": "string"}, {"type": "null"}], "default": null, "title": "Account"},
                "ids": {"items": {"anyOf": [{"type": "integer"}, {"type": "string"}]}, "type": "array", "default": []},
                "mode": {"enum": ["replace", "patch"], "type": "string", "default": "replace"},
                "text": {"type": "string", "default": ""}
            }
        }));
        assert_eq!(schema.title, "demoArguments");
        assert_eq!(schema.fields[0].ty.label(), "union[int,str]");
        assert!(schema.fields[0].default.is_none());
        assert_eq!(schema.fields[1].default, Some(json!(20)));
        assert_eq!(schema.fields[2].ty.label(), "nullable[str]");
        assert_eq!(schema.fields[3].ty.label(), "list[union[int,str]]");
        assert_eq!(schema.fields[4].ty.label(), "literal['replace','patch']");
        assert!(schema.fields[5].plain_str);
        assert!(!schema.fields[2].plain_str);
    }

    #[test]
    fn rejects_unknown_shapes() {
        let Value::Object(map) = json!({
            "title": "xArguments",
            "properties": {"a": {"type": "tuple"}},
            "required": ["a"]
        }) else {
            unreachable!()
        };
        assert!(ObjectSchema::compile(&map).is_err());
    }
}
