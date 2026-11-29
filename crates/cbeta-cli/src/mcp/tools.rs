//! Five MCP tools mapped onto the same library paths as the CLI handlers.
//!
//! Results return as compact JSON text on the MCP channel. Never write product
//! output with `println!` — stdout is reserved for JSON-RPC.

use std::sync::Arc;
use std::time::{Duration, Instant};

use cbeta_search::OpenIndex;
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ServerCapabilities, ServerInfo},
    tool, tool_handler, tool_router, ErrorData as McpError, ServerHandler,
};
use tokio::sync::Semaphore;

use super::dto::{outcome_to_result, MCP_INSTRUCTIONS};
pub use super::dto::{CatalogArgs, EmptyArgs, GetPassageArgs, SearchArgs, VerifyArgs};
use super::handlers;
use crate::cmd_serve::reload::IndexHolder;
use crate::env_paths::index_root;

const SLOW_TOOL_MS: u128 = 200;

/// MCP server holding the generated tool router, hot-reloading index holder, and concurrency gate.
#[derive(Debug, Clone)]
pub struct CbetaMcp {
    tool_router: ToolRouter<Self>,
    holder: IndexHolder,
    semaphore: Option<Arc<Semaphore>>,
}

impl CbetaMcp {
    /// Build a server with the five product tools; open index if present.
    pub fn new() -> Self {
        Self::with_holder(IndexHolder::from_root(index_root().ok()), None)
    }

    /// Build with a fixed pre-opened index (unit tests / simple embed).
    #[allow(dead_code)]
    pub fn with_index(index: Option<Arc<OpenIndex>>) -> Self {
        Self::with_holder(IndexHolder::fixed(index), None)
    }

    /// Build with shared hot-reloading `IndexHolder` and optional concurrency semaphore.
    pub fn with_holder(holder: IndexHolder, semaphore: Option<Arc<Semaphore>>) -> Self {
        Self {
            tool_router: Self::tool_router(),
            holder,
            semaphore,
        }
    }
}

impl Default for CbetaMcp {
    fn default() -> Self {
        Self::new()
    }
}

impl CbetaMcp {
    async fn run_blocking<F>(
        &self,
        tool_name: &'static str,
        f: F,
    ) -> Result<CallToolResult, McpError>
    where
        F: FnOnce(Option<Arc<OpenIndex>>) -> Result<serde_json::Value, String> + Send + 'static,
    {
        let _permit = match self.semaphore.as_ref() {
            Some(sem) => Some(
                sem.clone()
                    .acquire_owned()
                    .await
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?,
            ),
            None => None,
        };
        let index = self.holder.get();
        let t0 = Instant::now();
        let outcome = tokio::task::spawn_blocking(move || f(index))
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        log_tool_latency(tool_name, t0.elapsed(), outcome.is_ok());
        Ok(outcome_to_result(outcome))
    }
}

#[tool_router]
impl CbetaMcp {
    /// Full-text / DSL / proximity / wildcard search over the CBETA index.
    #[tool(
        name = "cbeta_search",
        description = "Search CBETA index (keyword/phrase/near/before/wildcard `?`). Supports Simplified or Traditional input, filters (work/author/title/type/category/dynasty/canon/juan), within_chars, limit (default 20), offset, and script='s'."
    )]
    async fn cbeta_search(
        &self,
        Parameters(args): Parameters<SearchArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run_blocking("cbeta_search", move |idx| handlers::run_search(args, idx))
            .await
    }

    /// Check whether pasted text is original CBETA wording.
    #[tool(
        name = "cbeta_verify_quote",
        description = "Verify whether a quote is original CBETA text (exact line, in-line substring, or cross-line continuous passage). Returns is_original, exact_hit, matched_lines, and ranked similar candidates when modified."
    )]
    async fn cbeta_verify_quote(
        &self,
        Parameters(args): Parameters<VerifyArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run_blocking("cbeta_verify_quote", move |idx| {
            handlers::run_verify(args, idx)
        })
        .await
    }

    /// Fetch a line, neighbors, paginated juan listing, or citation.
    #[tool(
        name = "cbeta_get_passage",
        description = "Fetch passage by line_id (`action='get'` with optional `context` radius <=50), `action='cite'`, or paginated `action='read'` (`work` + `juan`, default limit 100, optional `offset`/`start_line_id`)."
    )]
    async fn cbeta_get_passage(
        &self,
        Parameters(args): Parameters<GetPassageArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run_blocking("cbeta_get_passage", move |idx| {
            handlers::run_get_passage(args, idx)
        })
        .await
    }

    /// Browse catalog metadata with filters and pagination.
    #[tool(
        name = "cbeta_list_catalog",
        description = "List CBETA catalog entries (script-agnostic filters: work, author, canon, type [jing|lun|lv|shu|other], title, category, dynasty). Paginated via limit (default 100) and offset."
    )]
    async fn cbeta_list_catalog(
        &self,
        Parameters(args): Parameters<CatalogArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run_blocking("cbeta_list_catalog", move |idx| {
            handlers::run_catalog(args, idx)
        })
        .await
    }

    /// Show active index / build info (CLI `info`).
    #[tool(
        name = "cbeta_index_info",
        description = "Show active index metadata (cbeta_tag, scope, artifact_id, work_count)."
    )]
    async fn cbeta_index_info(
        &self,
        Parameters(_args): Parameters<EmptyArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run_blocking("cbeta_index_info", handlers::run_info)
            .await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for CbetaMcp {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(MCP_INSTRUCTIONS)
    }
}

fn log_tool_latency(tool: &str, elapsed: Duration, ok: bool) {
    let ms = elapsed.as_millis();
    if ms >= SLOW_TOOL_MS {
        tracing::warn!(tool, elapsed_ms = ms, ok, "slow mcp tool call");
    } else {
        tracing::info!(tool, elapsed_ms = ms, ok, "mcp tool call");
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::env_paths::env_lock;
    use cbeta_core::{Action, Command, Filters, Format};
    use serde_json::json;
    use std::path::PathBuf;

    fn mini_corpus() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini")
    }

    fn temp_dir(prefix: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "cbeta-mcp-t-{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn build_mini(corpus: &std::path::Path, index: &std::path::Path) {
        std::env::set_var("CBETA_CORPUS", corpus);
        std::env::set_var("CBETA_INDEX", index);
        let build = Command {
            action: Action::Build,
            q: Some("ci-minimal".into()),
            filters: Filters::default(),
            format: Format::Plain,
            explain: false,
            parsed_query: None,
            context: None,
            copy: false,
        };
        assert_eq!(crate::cmd_build::run(&build, false), 0);
    }

    #[test]
    fn new_default_and_server_info() {
        let a = CbetaMcp::new();
        let b = CbetaMcp::default();
        assert_eq!(a.tool_router.list_all().len(), 5);
        assert_eq!(b.tool_router.list_all().len(), 5);
        let info = CbetaMcp::new().get_info();
        let text = format!("{info:?}");
        assert!(text.contains("CBETA") || text.contains("tools"));
    }

    #[test]
    fn outcome_to_result_ok_and_err_compact_json() {
        let ok = outcome_to_result(Ok(json!({"hits": [1, 2]})));
        assert!(!ok.is_error.unwrap_or(true));
        let txt = ok.content[0].as_text().unwrap().text.as_str();
        assert!(
            !txt.contains('\n'),
            "MCP output must be compact JSON: {txt}"
        );
        let err = outcome_to_result(Err("boom".into()));
        assert!(err.is_error.unwrap_or(false));
    }

    #[test]
    fn default_get_action_is_get() {
        assert_eq!(super::super::dto::default_get_action(), "get");
    }

    #[test]
    fn tool_methods_smoke_with_mini_index() {
        let _g = env_lock();
        let corpus = mini_corpus();
        let index = temp_dir("tools");
        build_mini(&corpus, &index);
        let mcp = CbetaMcp::with_holder(
            IndexHolder::from_root(Some(index.clone())),
            Some(Arc::new(Semaphore::new(4))),
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio test runtime");
        rt.block_on(async {
            let search = mcp
                .cbeta_search(Parameters(SearchArgs {
                    q: Some("真性有为空".into()),
                    ..SearchArgs::default()
                }))
                .await
                .unwrap();
            assert!(!search.is_error.unwrap_or(true));

            let verify = mcp
                .cbeta_verify_quote(Parameters(VerifyArgs {
                    q: "真性有為空，如幻緣生故".into(),
                    ..VerifyArgs::default()
                }))
                .await
                .unwrap();
            assert!(!verify.is_error.unwrap_or(true));

            let get = mcp
                .cbeta_get_passage(Parameters(GetPassageArgs {
                    action: "get".into(),
                    line_id: Some("T30n1578_p0268b21".into()),
                    context: Some(1),
                    ..GetPassageArgs::default()
                }))
                .await
                .unwrap();
            assert!(!get.is_error.unwrap_or(true));

            let catalog = mcp
                .cbeta_list_catalog(Parameters(CatalogArgs {
                    work: Some(vec!["T1578".into()]),
                    canon: Some("T".into()),
                    ..CatalogArgs::default()
                }))
                .await
                .unwrap();
            assert!(!catalog.is_error.unwrap_or(true));

            let info = mcp
                .cbeta_index_info(Parameters(EmptyArgs {}))
                .await
                .unwrap();
            assert!(!info.is_error.unwrap_or(true));

            let bad = mcp
                .cbeta_search(Parameters(SearchArgs::default()))
                .await
                .unwrap();
            assert!(bad.is_error.unwrap_or(false));
        });

        std::env::remove_var("CBETA_CORPUS");
        std::env::remove_var("CBETA_INDEX");
        let _ = std::fs::remove_dir_all(&index);
    }
}
