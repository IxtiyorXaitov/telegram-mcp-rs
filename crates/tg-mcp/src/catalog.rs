//! The published tool catalog.
//!
//! `crates/tg-mcp/data/tools.json` holds the `tools/list` output. It is
//! embedded verbatim and served as is, so names, descriptions, input and
//! output schemas, annotations and ordering live in one place instead of
//! being restated in Rust. Each input schema is also compiled once into the
//! validation types used for `tools/call`.

use std::sync::{Arc, OnceLock};

use hashbrown::HashMap;
use rmcp::model::Tool;
use serde_json::{Map, Value};

use crate::schema::{ObjectSchema, SchemaError};

/// Raw text of the published catalog.
pub const TOOLS_JSON: &str = include_str!("../data/tools.json");

/// Errors from loading a catalog.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogError {
    /// The document is not valid JSON or lacks the expected structure.
    #[error("tool catalog is malformed: {0}")]
    Malformed(String),
    /// A tool's input schema could not be compiled.
    #[error("tool '{tool}': {source}")]
    Schema {
        /// Tool name.
        tool: String,
        /// Underlying problem.
        source: SchemaError,
    },
    /// Two tools share a name.
    #[error("tool '{0}' appears twice in the catalog")]
    Duplicate(String),
}

/// One published tool.
#[derive(Debug, Clone)]
pub struct CatalogTool {
    tool: Tool,
    raw: Map<String, Value>,
    schema: ObjectSchema,
}

impl CatalogTool {
    /// Tool name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.tool.name
    }

    /// The MCP tool definition served by `tools/list`.
    #[must_use]
    pub fn tool(&self) -> &Tool {
        &self.tool
    }

    /// The catalog entry exactly as published.
    #[must_use]
    pub fn raw(&self) -> &Map<String, Value> {
        &self.raw
    }

    /// Compiled input schema.
    #[must_use]
    pub fn schema(&self) -> &ObjectSchema {
        &self.schema
    }

    /// Whether the tool publishes an `outputSchema`; such tools return their
    /// text both as content and as `structuredContent.result`.
    #[must_use]
    pub fn has_output_schema(&self) -> bool {
        self.tool.output_schema.is_some()
    }

    /// `annotations.readOnlyHint`, used by `TELEGRAM_EXPOSED_TOOLS=read-only`.
    #[must_use]
    pub fn read_only(&self) -> bool {
        self.tool
            .annotations
            .as_ref()
            .and_then(|a| a.read_only_hint)
            .unwrap_or(false)
    }
}

/// The full set of published tools, in publication order.
#[derive(Debug, Clone)]
pub struct Catalog {
    tools: Vec<CatalogTool>,
    index: HashMap<String, usize>,
}

impl Catalog {
    /// The embedded catalog, parsed on first use.
    ///
    /// # Errors
    ///
    /// Fails only if the embedded document is broken, which the test suite
    /// rules out.
    pub fn embedded() -> Result<Arc<Self>, CatalogError> {
        static EMBEDDED: OnceLock<Result<Arc<Catalog>, CatalogError>> = OnceLock::new();
        EMBEDDED
            .get_or_init(|| Self::from_json(TOOLS_JSON).map(Arc::new))
            .clone()
    }

    /// Parses a `{"tools": [...]}` document.
    ///
    /// # Errors
    ///
    /// See [`CatalogError`].
    pub fn from_json(text: &str) -> Result<Self, CatalogError> {
        let document: Value =
            serde_json::from_str(text).map_err(|e| CatalogError::Malformed(e.to_string()))?;
        let entries = document
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(|| CatalogError::Malformed("missing \"tools\" array".to_owned()))?;

        let mut tools = Vec::with_capacity(entries.len());
        let mut index = HashMap::with_capacity(entries.len());
        for entry in entries {
            let raw = entry
                .as_object()
                .ok_or_else(|| CatalogError::Malformed("tool entry is not an object".to_owned()))?
                .clone();
            let tool: Tool = serde_json::from_value(Value::Object(raw.clone()))
                .map_err(|e| CatalogError::Malformed(e.to_string()))?;
            let input = raw
                .get("inputSchema")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    CatalogError::Malformed(format!("tool '{}' has no inputSchema", tool.name))
                })?;
            let schema = ObjectSchema::compile(input).map_err(|source| CatalogError::Schema {
                tool: tool.name.to_string(),
                source,
            })?;
            let name = tool.name.to_string();
            if index.insert(name.clone(), tools.len()).is_some() {
                return Err(CatalogError::Duplicate(name));
            }
            tools.push(CatalogTool { tool, raw, schema });
        }
        Ok(Self { tools, index })
    }

    /// All tools in publication order.
    #[must_use]
    pub fn tools(&self) -> &[CatalogTool] {
        &self.tools
    }

    /// Looks a tool up by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&CatalogTool> {
        self.index.get(name).and_then(|&i| self.tools.get(i))
    }

    /// Number of tools.
    #[must_use]
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// Whether the catalog is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}
