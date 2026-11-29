//! Shared MCP argument schemas, limits, and compact response helpers.

use cbeta_search::{Error as SearchError, GetContext};
use rmcp::model::{CallToolResult, ContentBlock};
use serde::Deserialize;
use serde_json::json;

use crate::cmd_search::display_hit;

/// Default hit count for `cbeta_search` on MCP (REST `/search` passes 50).
pub(crate) const MCP_SEARCH_DEFAULT_LIMIT: usize = 20;
/// Maximum hit count for `cbeta_search`.
pub(crate) const MCP_SEARCH_MAX_LIMIT: usize = 100;
/// Default line count for `cbeta_get_passage` (`action="read"`).
pub(crate) const MCP_READ_DEFAULT_LIMIT: usize = 100;
/// Maximum line count for `cbeta_get_passage` (`action="read"`).
pub(crate) const MCP_READ_MAX_LIMIT: usize = 500;
/// Default entry count for `cbeta_list_catalog`.
pub(crate) const MCP_CATALOG_DEFAULT_LIMIT: usize = 100;
/// Maximum entry count for `cbeta_list_catalog`.
pub(crate) const MCP_CATALOG_MAX_LIMIT: usize = 500;
/// Maximum neighbor radius for `cbeta_get_passage` (`action="get"`).
pub(crate) const MCP_CONTEXT_MAX_RADIUS: u32 = 50;

/// Server instructions advertised in MCP `initialize`.
pub(crate) const MCP_INSTRUCTIONS: &str = "CBETA offline Buddhist canon MCP (5 tools). Inputs accept Simplified or Traditional Chinese; outputs default to Traditional (pass script='s' for Simplified). Recommended flow: cbeta_list_catalog to locate work_id -> cbeta_search (prefer clauses for proximity) -> cbeta_get_passage for context/read -> cbeta_verify_quote to verify exact wording.";

/// `cbeta_search` arguments: CLI `q` twin via `clauses`/`mode`, plus filter and paging flags.
#[derive(Debug, Default, Deserialize, rmcp::schemars::JsonSchema)]
pub struct SearchArgs {
    /// Free-text query (CLI positional `q`). Ignored when `clauses` is non-empty.
    #[serde(default)]
    pub q: Option<String>,
    /// Mode override (`keyword` / `phrase` / `near` / `before`).
    #[serde(default)]
    pub mode: Option<String>,
    /// Structured terms (agent twin of DSL `q`); no CLI `--clauses` flag.
    #[serde(default)]
    pub clauses: Option<Vec<String>>,
    /// Character window override for `near`/`before` (normalized 汉字).
    #[serde(default)]
    pub within_chars: Option<u32>,
    /// Max hits to return (default 20, max 100).
    #[serde(default)]
    pub limit: Option<usize>,
    /// 0-based pagination offset.
    #[serde(default)]
    pub offset: Option<usize>,
    #[serde(default)]
    pub work: Option<Vec<String>>,
    #[serde(default)]
    pub author: Option<Vec<String>>,
    #[serde(default)]
    pub canon: Option<String>,
    #[serde(default, rename = "type")]
    pub types: Option<Vec<String>>,
    #[serde(default)]
    pub title: Option<Vec<String>>,
    #[serde(default)]
    pub category: Option<Vec<String>>,
    #[serde(default)]
    pub dynasty: Option<Vec<String>>,
    #[serde(default)]
    pub juan: Option<Vec<u32>>,
    /// Display script: `s` (简体) or `t` (繁體, default).
    #[serde(default)]
    pub script: Option<String>,
}

/// `cbeta_verify_quote` arguments.
#[derive(Debug, Default, Deserialize, rmcp::schemars::JsonSchema)]
pub struct VerifyArgs {
    /// Quote text (CLI `verify <text>` / field `q`).
    pub q: String,
    #[serde(default)]
    pub work: Option<Vec<String>>,
    #[serde(default)]
    pub author: Option<Vec<String>>,
    #[serde(default)]
    pub canon: Option<String>,
    #[serde(default, rename = "type")]
    pub types: Option<Vec<String>>,
    #[serde(default)]
    pub title: Option<Vec<String>>,
    #[serde(default)]
    pub category: Option<Vec<String>>,
    #[serde(default)]
    pub dynasty: Option<Vec<String>>,
    #[serde(default)]
    pub juan: Option<Vec<u32>>,
    /// Display script: `s` (简体) or `t` (繁體, default).
    #[serde(default)]
    pub script: Option<String>,
}

/// `cbeta_get_passage` arguments: one tool for get/read/cite.
#[derive(Debug, Default, Deserialize, rmcp::schemars::JsonSchema)]
pub struct GetPassageArgs {
    /// Action: `get` (default), `read`, or `cite`.
    #[serde(default = "default_get_action")]
    pub action: String,
    /// Target `line_id` for get/cite.
    #[serde(default)]
    pub line_id: Option<String>,
    /// Neighbor radius for `get` (CLI `-C`, max 50).
    #[serde(default)]
    pub context: Option<u32>,
    /// Work id for `read` (CLI `read <work>`).
    #[serde(default)]
    pub work: Option<String>,
    /// Juan for `read` (CLI `--juan`).
    #[serde(default)]
    pub juan: Option<u32>,
    /// Max lines for `read` (default 100, max 500).
    #[serde(default)]
    pub limit: Option<usize>,
    /// 0-based offset for `read`.
    #[serde(default)]
    pub offset: Option<usize>,
    /// Optional starting `line_id` cursor (`>= start_line_id`) for `read`.
    #[serde(default)]
    pub start_line_id: Option<String>,
    /// Display script: `s` (简体) or `t` (繁體, default).
    #[serde(default)]
    pub script: Option<String>,
}

pub(crate) fn default_get_action() -> String {
    "get".into()
}

/// `cbeta_list_catalog` filter and paging args.
#[derive(Debug, Default, Deserialize, rmcp::schemars::JsonSchema)]
pub struct CatalogArgs {
    #[serde(default)]
    pub work: Option<Vec<String>>,
    #[serde(default)]
    pub author: Option<Vec<String>>,
    #[serde(default)]
    pub canon: Option<String>,
    #[serde(default, rename = "type")]
    pub types: Option<Vec<String>>,
    #[serde(default)]
    pub title: Option<Vec<String>>,
    #[serde(default)]
    pub category: Option<Vec<String>>,
    #[serde(default)]
    pub dynasty: Option<Vec<String>>,
    /// Max entries returned (default 100, max 500).
    #[serde(default)]
    pub limit: Option<usize>,
    /// 0-based offset.
    #[serde(default)]
    pub offset: Option<usize>,
    /// Display script: `s` (简体) or `t` (繁體, default).
    #[serde(default)]
    pub script: Option<String>,
}

/// Empty object for tools with no parameters.
#[derive(Debug, Default, Deserialize, rmcp::schemars::JsonSchema)]
pub struct EmptyArgs {}

/// Format a [`GetContext`] payload (`{ hit, before, after }` when windowed, else `{ hit }`).
pub(crate) fn format_get_context(
    got: &GetContext,
    with_window: bool,
    script: Option<&str>,
) -> serde_json::Value {
    let center = got.hit.line_id.as_str();
    let hit = display_hit(&got.hit, script);
    if with_window {
        let mut before = Vec::new();
        let mut after = Vec::new();
        for h in &got.context {
            let disp = display_hit(h, script);
            if h.line_id.as_str() < center {
                before.push(disp);
            } else {
                after.push(disp);
            }
        }
        json!({
            "hit": hit,
            "before": before,
            "after": after,
        })
    } else {
        json!({ "hit": hit })
    }
}

/// Trim and reject empty required string parameters.
pub(crate) fn require_nonempty<'a>(val: Option<&'a str>, msg: &str) -> Result<&'a str, String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| msg.to_string())
}

/// Format search engine errors cleanly for tool responses.
pub(crate) fn map_search_err(e: SearchError) -> String {
    match e {
        SearchError::NoIndex(p) => {
            format!("no index found under {p}; run: cbeta build --scope <name>")
        }
        other => other.to_string(),
    }
}

/// Encode handler result as compact JSON text for low-overhead MCP transport.
pub(crate) fn outcome_to_result(outcome: Result<serde_json::Value, String>) -> CallToolResult {
    match outcome {
        Ok(v) => {
            let text = serde_json::to_string(&v).unwrap_or_else(|_| v.to_string());
            CallToolResult::success(vec![ContentBlock::text(text)])
        }
        Err(msg) => CallToolResult::error(vec![ContentBlock::text(msg)]),
    }
}
