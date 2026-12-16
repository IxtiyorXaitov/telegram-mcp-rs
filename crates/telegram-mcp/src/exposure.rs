//! `TELEGRAM_EXPOSED_TOOLS`: which catalog tools the server lists and lets clients call.
//!
//! The value is parsed and checked by [`tg_core::files`]; this module applies it to the
//! catalog and reports what was left out.

use std::collections::HashSet;

use tg_core::files::{
    ExposedToolsBase, ToolExposure, apply_exposed_tools_mode, exposed_tools_excluded_notice,
    exposed_tools_hidden_notice, parse_exposed_tools_mode,
};
use tg_mcp::Catalog;

/// The tools to expose for `raw` (the variable's value; unset, empty or blank means `all`), or
/// `None` when every tool stays exposed. Logs which tools are hidden or excluded.
///
/// # Errors
/// The start-up message for a malformed value or an unknown tool name.
pub(crate) fn exposed_tools(
    catalog: &Catalog,
    raw: Option<&str>,
) -> Result<Option<HashSet<String>>, String> {
    let raw = raw.filter(|v| !v.trim().is_empty());
    let mode = parse_exposed_tools_mode(raw).map_err(|e| e.to_string())?;
    let tools: Vec<ToolExposure<'_>> = catalog
        .tools()
        .iter()
        .map(|t| ToolExposure {
            name: t.name(),
            read_only: t.read_only(),
        })
        .collect();
    let result = apply_exposed_tools_mode(&mode, &tools).map_err(|e| e.to_string())?;
    if mode.base == ExposedToolsBase::All && result.excluded.is_empty() {
        return Ok(None);
    }
    for notice in [
        exposed_tools_hidden_notice(&result.hidden),
        exposed_tools_excluded_notice(&result.excluded),
    ]
    .into_iter()
    .flatten()
    {
        tracing::info!("{notice}");
    }
    let removed: HashSet<&str> = result
        .hidden
        .iter()
        .chain(&result.excluded)
        .map(String::as_str)
        .collect();
    tracing::info!(mode = %mode, "TELEGRAM_EXPOSED_TOOLS applied");
    Ok(Some(
        tools
            .iter()
            .map(|t| t.name)
            .filter(|name| !removed.contains(name))
            .map(str::to_owned)
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_or_all_exposes_everything() {
        let catalog = Catalog::embedded().unwrap();
        assert_eq!(exposed_tools(&catalog, None), Ok(None));
        assert_eq!(exposed_tools(&catalog, Some("  ")), Ok(None));
        assert_eq!(exposed_tools(&catalog, Some("ALL")), Ok(None));
    }

    #[test]
    fn read_only_exposes_only_read_only_tools() {
        let catalog = Catalog::embedded().unwrap();
        let exposed = exposed_tools(&catalog, Some("read-only")).unwrap().unwrap();
        assert!(!exposed.is_empty());
        for tool in catalog.tools() {
            assert_eq!(
                exposed.contains(tool.name()),
                tool.read_only(),
                "{}",
                tool.name()
            );
        }
        assert!(exposed.contains("get_messages"));
        assert!(!exposed.contains("send_message"));
    }

    #[test]
    fn allow_and_exclude_lists() {
        let catalog = Catalog::embedded().unwrap();
        let exposed = exposed_tools(&catalog, Some("read-only+send_message-get_messages"))
            .unwrap()
            .unwrap();
        assert!(exposed.contains("send_message"));
        assert!(!exposed.contains("get_messages"));
        assert!(!exposed.contains("delete_message"));
        let exposed = exposed_tools(&catalog, Some("none+get_me"))
            .unwrap()
            .unwrap();
        assert_eq!(exposed, HashSet::from(["get_me".to_owned()]));
        let exposed = exposed_tools(&catalog, Some("all-send_message"))
            .unwrap()
            .unwrap();
        assert_eq!(exposed.len(), catalog.tools().len() - 1);
    }

    #[test]
    fn mistakes_stop_start_up() {
        let catalog = Catalog::embedded().unwrap();
        assert!(exposed_tools(&catalog, Some("readonly")).is_err());
        assert!(exposed_tools(&catalog, Some("none")).is_err());
        let err = exposed_tools(&catalog, Some("none+no_such_tool")).unwrap_err();
        assert!(err.contains("no_such_tool"), "{err}");
    }
}
