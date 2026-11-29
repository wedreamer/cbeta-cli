//! Library-side handlers for MCP tools and REST `POST /search` (blocking).

use std::sync::Arc;

use cbeta_core::{CatalogEntry, Hit};
use cbeta_search::{
    get_context, get_context_open, get_line, get_line_open, list_work_juan_page,
    list_work_juan_page_open, search_page, search_page_open, verify_open_with_filters,
    verify_with_filters, OpenIndex,
};
use serde_json::json;

use crate::cmd_catalog::{display_catalog_entry, load_catalog_entries, load_info, slice_catalog};
use crate::cmd_search::display_hit;
use crate::cmd_verify::display_report;
use crate::env_paths::index_root;

use super::dto::{
    format_get_context, map_search_err, require_nonempty, CatalogArgs, GetPassageArgs, SearchArgs,
    VerifyArgs, MCP_CATALOG_DEFAULT_LIMIT, MCP_CATALOG_MAX_LIMIT, MCP_CONTEXT_MAX_RADIUS,
    MCP_READ_DEFAULT_LIMIT, MCP_READ_MAX_LIMIT, MCP_SEARCH_DEFAULT_LIMIT, MCP_SEARCH_MAX_LIMIT,
};
use super::query::{build_parsed_query, filters_from};

/// Run paginated search with MCP defaults (`limit = 20`, capped `100`).
pub(crate) fn run_search(
    args: SearchArgs,
    index: Option<Arc<OpenIndex>>,
) -> Result<serde_json::Value, String> {
    run_search_with_default(args, index, MCP_SEARCH_DEFAULT_LIMIT)
}

/// Run paginated search with caller-chosen default limit (`rest.rs` uses 50).
pub(crate) fn run_search_with_default(
    args: SearchArgs,
    index: Option<Arc<OpenIndex>>,
    default_limit: usize,
) -> Result<serde_json::Value, String> {
    let parsed = build_parsed_query(&args)?;
    let script = args.script.as_deref();
    let offset = args.offset.unwrap_or(0);
    let limit = args
        .limit
        .unwrap_or(default_limit)
        .clamp(1, MCP_SEARCH_MAX_LIMIT);
    let filters = filters_from(
        args.canon,
        args.author.unwrap_or_default(),
        args.types.unwrap_or_default(),
        args.work.unwrap_or_default(),
        args.title.unwrap_or_default(),
        args.category.unwrap_or_default(),
        args.dynasty.unwrap_or_default(),
        args.juan.unwrap_or_default(),
    );
    let page = match index.as_ref() {
        Some(idx) => {
            search_page_open(idx, &parsed, &filters, offset, limit).map_err(map_search_err)?
        }
        None => {
            let root = index_root()?;
            search_page(&root, &parsed, &filters, offset, limit).map_err(map_search_err)?
        }
    };
    let hits: Vec<Hit> = page.hits.iter().map(|h| display_hit(h, script)).collect();
    let has_more = page.offset.saturating_add(hits.len()) < page.total;
    Ok(json!({
        "hits": hits,
        "total": page.total,
        "offset": page.offset,
        "limit": page.limit,
        "has_more": has_more,
    }))
}

/// Run verify with optional scope filters and display script.
pub(crate) fn run_verify(
    args: VerifyArgs,
    index: Option<Arc<OpenIndex>>,
) -> Result<serde_json::Value, String> {
    let script = args.script.as_deref();
    let filters = filters_from(
        args.canon,
        args.author.unwrap_or_default(),
        args.types.unwrap_or_default(),
        args.work.unwrap_or_default(),
        args.title.unwrap_or_default(),
        args.category.unwrap_or_default(),
        args.dynasty.unwrap_or_default(),
        args.juan.unwrap_or_default(),
    );
    let report = match index.as_ref() {
        Some(idx) => verify_open_with_filters(idx, &args.q, &filters).map_err(map_search_err)?,
        None => {
            let root = index_root()?;
            verify_with_filters(&root, &args.q, &filters).map_err(map_search_err)?
        }
    };
    let disp = display_report(&report, script);
    serde_json::to_value(disp).map_err(|e| e.to_string())
}

/// Run get/read/cite.
pub(crate) fn run_get_passage(
    args: GetPassageArgs,
    index: Option<Arc<OpenIndex>>,
) -> Result<serde_json::Value, String> {
    let script = args.script.as_deref();
    let action = args.action.trim().to_ascii_lowercase();
    match action.as_str() {
        "get" => {
            let line_id = require_nonempty(args.line_id.as_deref(), "get requires line_id")?;
            let radius = args.context.unwrap_or(0).min(MCP_CONTEXT_MAX_RADIUS);
            if radius > 0 {
                let got = match index.as_ref() {
                    Some(idx) => get_context_open(idx, line_id, radius).map_err(map_search_err)?,
                    None => {
                        let root = index_root()?;
                        get_context(&root, line_id, radius).map_err(map_search_err)?
                    }
                };
                match got {
                    Some(got) => Ok(format_get_context(&got, true, script)),
                    None => Err(format!("line_id not found: {line_id}")),
                }
            } else {
                let hit = match index.as_ref() {
                    Some(idx) => get_line_open(idx, line_id).map_err(map_search_err)?,
                    None => {
                        let root = index_root()?;
                        get_line(&root, line_id).map_err(map_search_err)?
                    }
                };
                match hit {
                    Some(hit) => Ok(json!({ "hit": display_hit(&hit, script) })),
                    None => Err(format!("line_id not found: {line_id}")),
                }
            }
        }
        "cite" => {
            let line_id = require_nonempty(args.line_id.as_deref(), "cite requires line_id")?;
            let hit = match index.as_ref() {
                Some(idx) => get_line_open(idx, line_id).map_err(map_search_err)?,
                None => {
                    let root = index_root()?;
                    get_line(&root, line_id).map_err(map_search_err)?
                }
            };
            match hit {
                Some(hit) => {
                    let disp = display_hit(&hit, script);
                    Ok(json!({ "citation": disp.citation, "hit": disp }))
                }
                None => Err(format!("line_id not found: {line_id}")),
            }
        }
        "read" => {
            let work = require_nonempty(args.work.as_deref(), "read requires work")?;
            let juan = args.juan.ok_or_else(|| "read requires juan".to_string())?;
            let offset = args.offset.unwrap_or(0);
            let limit = args
                .limit
                .unwrap_or(MCP_READ_DEFAULT_LIMIT)
                .clamp(1, MCP_READ_MAX_LIMIT);
            let start = args.start_line_id.as_deref();
            let page = match index.as_ref() {
                Some(idx) => list_work_juan_page_open(idx, work, juan, offset, Some(limit), start)
                    .map_err(map_search_err)?,
                None => {
                    let root = index_root()?;
                    list_work_juan_page(&root, work, juan, offset, Some(limit), start)
                        .map_err(map_search_err)?
                }
            };
            if page.total == 0 {
                Err(format!("no lines for {work} juan {juan}"))
            } else {
                let hits: Vec<Hit> = page.hits.iter().map(|h| display_hit(h, script)).collect();
                let has_more = page.offset.saturating_add(hits.len()) < page.total;
                Ok(json!({
                    "hits": hits,
                    "total": page.total,
                    "offset": page.offset,
                    "limit": page.limit,
                    "has_more": has_more,
                }))
            }
        }
        other => Err(format!(
            "unknown action {other}; expected get, read, or cite"
        )),
    }
}

/// Run catalog list (reuses preloaded `OpenIndex.catalog` when available).
pub(crate) fn run_catalog(
    args: CatalogArgs,
    index: Option<Arc<OpenIndex>>,
) -> Result<serde_json::Value, String> {
    let script = args.script.as_deref();
    let offset = args.offset.unwrap_or(0);
    let limit = args
        .limit
        .unwrap_or(MCP_CATALOG_DEFAULT_LIMIT)
        .clamp(1, MCP_CATALOG_MAX_LIMIT);
    let filters = filters_from(
        args.canon,
        args.author.unwrap_or_default(),
        args.types.unwrap_or_default(),
        args.work.unwrap_or_default(),
        args.title.unwrap_or_default(),
        args.category.unwrap_or_default(),
        args.dynasty.unwrap_or_default(),
        Vec::new(),
    );

    let all = match index
        .as_ref()
        .and_then(|i| i.catalog.as_ref().map(|c| (c, i.meta.as_ref())))
    {
        Some((cat, meta)) => {
            let tag = meta.map(|m| m.cbeta_tag.as_str()).unwrap_or("2026R2");
            let hash = meta
                .and_then(|m| m.artifact_id.split_once('+').map(|(_, h)| h))
                .unwrap_or("");
            cat.filter_entries(&filters, tag, hash)
        }
        None => load_catalog_entries(&filters)?,
    };

    let paged = slice_catalog(all, offset, Some(limit));
    let entries: Vec<CatalogEntry> = paged
        .iter()
        .map(|e| display_catalog_entry(e, script))
        .collect();
    serde_json::to_value(entries).map_err(|e| e.to_string())
}

/// Run index info (reuses cached `OpenIndex.meta` when available).
pub(crate) fn run_info(index: Option<Arc<OpenIndex>>) -> Result<serde_json::Value, String> {
    if let Some(meta) = index.as_ref().and_then(|i| i.meta.as_ref()) {
        return serde_json::to_value(meta).map_err(|e| e.to_string());
    }
    let info = load_info()?;
    serde_json::to_value(info).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::env_paths::env_lock;
    use cbeta_core::{Action, Command, Filters, Format, Hit};
    use std::path::PathBuf;

    fn mini_corpus() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini")
    }

    fn temp_dir(prefix: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "cbeta-mcp-h-{prefix}-{}-{}",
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
    fn run_handlers_against_mini_index() {
        let _g = env_lock();
        let corpus = mini_corpus();
        let index = temp_dir("ok");
        build_mini(&corpus, &index);
        let open = Arc::new(OpenIndex::open(&index).unwrap());

        let hits = run_search(
            SearchArgs {
                q: Some("真性有为空".into()),
                work: Some(vec!["T1578".into()]),
                author: Some(vec!["玄奘".into()]),
                canon: Some("T".into()),
                types: Some(vec!["lun".into()]),
                title: Some(vec!["掌珍".into()]),
                script: Some("s".into()),
                limit: Some(5),
                ..SearchArgs::default()
            },
            Some(open.clone()),
        )
        .unwrap();
        assert!(hits["hits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["line_id"].as_str() == Some("T30n1578_p0268b21")));

        let clauses = run_search(
            SearchArgs {
                clauses: Some(vec!["真性".into(), "有為".into()]),
                mode: Some("near".into()),
                within_chars: Some(16),
                ..SearchArgs::default()
            },
            None,
        )
        .unwrap();
        assert!(!clauses["hits"].as_array().unwrap().is_empty());

        let report = run_verify(
            VerifyArgs {
                q: "真性有為空，如幻緣生故".into(),
                ..VerifyArgs::default()
            },
            Some(open.clone()),
        )
        .unwrap();
        assert_eq!(report["is_original"], true);

        let got = run_get_passage(
            GetPassageArgs {
                action: "get".into(),
                line_id: Some("T30n1578_p0268b21".into()),
                ..GetPassageArgs::default()
            },
            Some(open.clone()),
        )
        .unwrap();
        assert_eq!(got["hit"]["line_id"], "T30n1578_p0268b21");

        let ctx = run_get_passage(
            GetPassageArgs {
                action: "get".into(),
                line_id: Some("T30n1578_p0268b21".into()),
                context: Some(2),
                script: Some("s".into()),
                ..GetPassageArgs::default()
            },
            Some(open.clone()),
        )
        .unwrap();
        assert!(ctx.get("before").is_some());
        assert!(ctx.get("after").is_some());

        let cite = run_get_passage(
            GetPassageArgs {
                action: "cite".into(),
                line_id: Some("T30n1578_p0268b21".into()),
                ..GetPassageArgs::default()
            },
            None,
        )
        .unwrap();
        assert!(cite["citation"].as_str().unwrap().contains("CBETA"));

        let read = run_get_passage(
            GetPassageArgs {
                action: "read".into(),
                work: Some("T0235".into()),
                juan: Some(1),
                limit: Some(5),
                ..GetPassageArgs::default()
            },
            Some(open.clone()),
        )
        .unwrap();
        assert!(!read["hits"].as_array().unwrap().is_empty());

        let cat = run_catalog(
            CatalogArgs {
                work: Some(vec!["T1578".into()]),
                author: Some(vec!["玄奘".into()]),
                canon: Some("T".into()),
                types: Some(vec!["lun".into()]),
                title: Some(vec!["掌珍".into()]),
                ..CatalogArgs::default()
            },
            Some(open.clone()),
        )
        .unwrap();
        assert!(!cat.as_array().unwrap().is_empty());

        let info = run_info(Some(open)).unwrap();
        assert!(info.get("cbeta_tag").is_some() || info.get("artifact_id").is_some());

        std::env::remove_var("CBETA_CORPUS");
        std::env::remove_var("CBETA_INDEX");
        let _ = std::fs::remove_dir_all(&index);
    }

    #[test]
    fn run_get_passage_error_paths() {
        let _g = env_lock();
        let corpus = mini_corpus();
        let index = temp_dir("get-err");
        build_mini(&corpus, &index);

        assert!(run_get_passage(
            GetPassageArgs {
                action: "get".into(),
                ..GetPassageArgs::default()
            },
            None,
        )
        .unwrap_err()
        .contains("requires line_id"));

        assert!(run_get_passage(
            GetPassageArgs {
                action: "get".into(),
                line_id: Some("T30n1578_p0268a12".into()),
                ..GetPassageArgs::default()
            },
            None,
        )
        .unwrap_err()
        .contains("not found"));

        assert!(run_get_passage(
            GetPassageArgs {
                action: "get".into(),
                line_id: Some("T30n1578_p0268a12".into()),
                context: Some(1),
                ..GetPassageArgs::default()
            },
            None,
        )
        .unwrap_err()
        .contains("not found"));

        assert!(run_get_passage(
            GetPassageArgs {
                action: "cite".into(),
                line_id: Some("  ".into()),
                ..GetPassageArgs::default()
            },
            None,
        )
        .unwrap_err()
        .contains("requires line_id"));

        assert!(run_get_passage(
            GetPassageArgs {
                action: "cite".into(),
                line_id: Some("T30n1578_p0268a12".into()),
                ..GetPassageArgs::default()
            },
            None,
        )
        .unwrap_err()
        .contains("not found"));

        assert!(run_get_passage(
            GetPassageArgs {
                action: "read".into(),
                juan: Some(1),
                ..GetPassageArgs::default()
            },
            None,
        )
        .unwrap_err()
        .contains("requires work"));

        assert!(run_get_passage(
            GetPassageArgs {
                action: "read".into(),
                work: Some("T0235".into()),
                ..GetPassageArgs::default()
            },
            None,
        )
        .unwrap_err()
        .contains("requires juan"));

        assert!(run_get_passage(
            GetPassageArgs {
                action: "read".into(),
                work: Some("T0235".into()),
                juan: Some(99),
                ..GetPassageArgs::default()
            },
            None,
        )
        .unwrap_err()
        .contains("no lines"));

        assert!(run_get_passage(
            GetPassageArgs {
                action: "zoom".into(),
                ..GetPassageArgs::default()
            },
            None,
        )
        .unwrap_err()
        .contains("unknown action"));

        std::env::remove_var("CBETA_CORPUS");
        std::env::remove_var("CBETA_INDEX");
        let _ = std::fs::remove_dir_all(&index);
    }

    #[test]
    fn run_search_and_info_no_index() {
        let _g = env_lock();
        let empty = temp_dir("noidx");
        std::env::set_var("CBETA_INDEX", &empty);
        let err = run_search(
            SearchArgs {
                q: Some("空".into()),
                ..SearchArgs::default()
            },
            None,
        )
        .unwrap_err();
        assert!(err.contains("no index") || err.contains("index"));
        let _ = run_info(None);
        std::env::remove_var("CBETA_INDEX");
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn get_json_and_map_search_err_helpers() {
        use super::super::dto::{format_get_context as get_json, map_search_err};
        use cbeta_search::{Error as SearchError, GetContext};

        let hit = sample_hit("T30n1578_p0268b21");
        let before = sample_hit("T30n1578_p0268b20");
        let after = sample_hit("T30n1578_p0268b22");
        let got = GetContext {
            hit: hit.clone(),
            context: vec![before, after],
        };
        let with = get_json(&got, true, None);
        assert_eq!(with["hit"]["line_id"], "T30n1578_p0268b21");
        assert_eq!(with["before"].as_array().unwrap().len(), 1);
        assert_eq!(with["after"].as_array().unwrap().len(), 1);
        let bare = get_json(&got, false, None);
        assert!(bare.get("before").is_none());

        let no_idx = map_search_err(SearchError::NoIndex("/tmp/x".into()));
        assert!(no_idx.contains("no index found"));
        let other = map_search_err(SearchError::Schema("boom".into()));
        assert!(other.contains("boom"));
    }

    fn sample_hit(line_id: &str) -> Hit {
        Hit {
            line_id: line_id.into(),
            work_id: "T1578".into(),
            title: "大乘掌珍論".into(),
            author: "玄奘".into(),
            juan: 1,
            text_raw: "真性有為空".into(),
            citation: "(CBETA 2026.R2, T30, no. 1578, p. 268, b21)".into(),
            score: 1.0,
            cbeta_tag: "2026R2".into(),
        }
    }
}
