//! Keyword / phrase / near (2-gram recall + char-span confirm) search.

#![deny(missing_docs)]

mod catalog;
mod context;
mod error;
mod hitmap;
mod open;
mod query_build;
mod read;
mod span;
mod verify;
mod verify_cross;
mod verify_similar;
mod wildcard;

pub use catalog::{CatalogIndex, WorkFilter};
pub use context::{get_context, get_context_open, GetContext};
pub use error::{Error, Result};
pub use open::{active_artifact, open_search_index, OpenIndex};
pub use read::{
    list_work_juan, list_work_juan_open, list_work_juan_page, list_work_juan_page_open, JuanPage,
};
pub use verify::{verify, verify_open, verify_open_with_filters, verify_with_filters};

use cbeta_core::{Filters, Hit, ParsedQuery};
use cbeta_parse::GaijiMap;
use tantivy::collector::{Count, TopDocs};
use tantivy::query::TermQuery;
use tantivy::schema::{IndexRecordOption, TantivyDocument, Term};

use crate::hitmap::{
    collect_hits, doc_text_norm, doc_to_hit, has_catalog_filters, passes_filters,
    resolve_work_scope,
};
use crate::open::manual_reader;
use crate::query_build::{build_query, wrap_with_filters};
use crate::span::{confirm_span, needs_span_confirm};
use crate::wildcard::{compile_wildcard, confirm_wildcard, WildcardPattern};

/// Default max hits returned to the CLI.
pub const DEFAULT_LIMIT: usize = 50;

/// Oversample factor before post-recall confirm cuts to `limit`.
const CONFIRM_OVERSAMPLE: usize = 8;
/// Cap oversample fetch so high-offset/confirm queries remain bounded.
const MAX_CONFIRM_FETCH: usize = 4_000;

/// Paginated search outcome with total match count.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchPage {
    /// Hits in `[offset .. offset + limit]`.
    pub hits: Vec<Hit>,
    /// Total matched documents (exact when no post-filter; confirmed count when post-filtered).
    pub total: usize,
    /// Applied offset.
    pub offset: usize,
    /// Applied limit.
    pub limit: usize,
}

/// Run a parsed query against the active artifact under `index_root`.
pub fn search(
    index_root: &std::path::Path,
    parsed: &ParsedQuery,
    filters: &Filters,
    limit: usize,
) -> Result<Vec<Hit>> {
    Ok(search_page(index_root, parsed, filters, 0, limit)?.hits)
}

/// Paginated search against the active artifact under `index_root`.
pub fn search_page(
    index_root: &std::path::Path,
    parsed: &ParsedQuery,
    filters: &Filters,
    offset: usize,
    limit: usize,
) -> Result<SearchPage> {
    let (index, fields, art) = open_search_index(index_root)?;
    let reader = manual_reader(&index)?;
    let catalog = if has_catalog_filters(filters) {
        CatalogIndex::load_from_artifact(&art)
    } else {
        None
    };
    search_page_on(
        &reader,
        &fields,
        catalog.as_ref(),
        parsed,
        filters,
        offset,
        limit,
    )
}

/// Search using an already-open [`OpenIndex`] (HTTP / MCP shared path).
pub fn search_open(
    index: &OpenIndex,
    parsed: &ParsedQuery,
    filters: &Filters,
    limit: usize,
) -> Result<Vec<Hit>> {
    Ok(search_page_open(index, parsed, filters, 0, limit)?.hits)
}

/// Paginated search using an already-open [`OpenIndex`].
pub fn search_page_open(
    index: &OpenIndex,
    parsed: &ParsedQuery,
    filters: &Filters,
    offset: usize,
    limit: usize,
) -> Result<SearchPage> {
    search_page_on(
        &index.reader,
        &index.fields,
        index.catalog.as_deref(),
        parsed,
        filters,
        offset,
        limit,
    )
}

/// Run a parsed query on an already-open [`tantivy::IndexReader`].
///
/// WHY: `bench` must time search only; reopening mmap every iteration wrecks p99.
pub fn search_on(
    reader: &tantivy::IndexReader,
    fields: &cbeta_index::LineSchema,
    parsed: &ParsedQuery,
    filters: &Filters,
    limit: usize,
) -> Result<Vec<Hit>> {
    Ok(search_page_on(reader, fields, None, parsed, filters, 0, limit)?.hits)
}

/// Paginated search on an already-open [`tantivy::IndexReader`] with optional [`CatalogIndex`].
pub fn search_page_on(
    reader: &tantivy::IndexReader,
    fields: &cbeta_index::LineSchema,
    catalog: Option<&CatalogIndex>,
    parsed: &ParsedQuery,
    filters: &Filters,
    offset: usize,
    limit: usize,
) -> Result<SearchPage> {
    let want = limit.max(1);
    let Some((work_ids, needs_post_filter)) = resolve_work_scope(catalog, filters) else {
        return Ok(SearchPage {
            hits: Vec::new(),
            total: 0,
            offset,
            limit: want,
        });
    };

    let searcher = reader.searcher();
    let gaiji = GaijiMap::default();
    let base_query = build_query(parsed, fields, &gaiji)?;
    let query = wrap_with_filters(base_query, fields, work_ids.as_deref(), &filters.juans);

    let wildcard_pat: Option<WildcardPattern> = if parsed.mode == "wildcard" {
        let raw_pat = parsed
            .terms
            .first()
            .map(String::as_str)
            .unwrap_or(&parsed.raw);
        let pat = compile_wildcard(raw_pat, &gaiji);
        if pat.needs_confirm {
            Some(pat)
        } else {
            None
        }
    } else {
        None
    };

    let span_confirm = needs_span_confirm(&parsed.mode);
    let need_confirm = span_confirm || wildcard_pat.is_some() || needs_post_filter;

    if !need_confirm {
        let (total, top) = searcher.search(
            &*query,
            &(
                Count,
                TopDocs::with_limit(want)
                    .and_offset(offset)
                    .order_by_score(),
            ),
        )?;
        let hits = collect_hits(&searcher, fields, &top, &Filters::default())?;
        return Ok(SearchPage {
            hits,
            total,
            offset,
            limit: want,
        });
    }

    let fetch = offset
        .saturating_add(want)
        .saturating_mul(CONFIRM_OVERSAMPLE)
        .clamp(want.max(64), MAX_CONFIRM_FETCH);
    let top = searcher.search(&*query, &TopDocs::with_limit(fetch).order_by_score())?;

    let mut confirmed = Vec::with_capacity(offset.saturating_add(want).min(top.len()));
    for (score, addr) in top {
        let doc: TantivyDocument = searcher.doc(addr)?;
        let hit = doc_to_hit(&doc, fields, score);
        if needs_post_filter && !passes_filters(&hit, filters) {
            continue;
        }
        if span_confirm || wildcard_pat.is_some() {
            let text_norm = doc_text_norm(&doc, fields);
            if span_confirm && !confirm_span(&text_norm, parsed, &gaiji) {
                continue;
            }
            if let Some(ref pat) = wildcard_pat {
                if !confirm_wildcard(&text_norm, pat) {
                    continue;
                }
            }
        }
        confirmed.push(hit);
    }

    let total = confirmed.len();
    let hits = if offset >= total {
        Vec::new()
    } else {
        let end = offset.saturating_add(want).min(total);
        confirmed[offset..end].to_vec()
    };
    Ok(SearchPage {
        hits,
        total,
        offset,
        limit: want,
    })
}

/// Lookup one line by exact `line_id` STRING field.
pub fn get_line(index_root: &std::path::Path, line_id: &str) -> Result<Option<Hit>> {
    let (index, fields, _art) = open_search_index(index_root)?;
    let reader = manual_reader(&index)?;
    get_line_on(&reader, &fields, line_id)
}

/// Lookup one line using an already-open [`OpenIndex`].
pub fn get_line_open(index: &OpenIndex, line_id: &str) -> Result<Option<Hit>> {
    get_line_on(&index.reader, &index.fields, line_id)
}

fn get_line_on(
    reader: &tantivy::IndexReader,
    fields: &cbeta_index::LineSchema,
    line_id: &str,
) -> Result<Option<Hit>> {
    let searcher = reader.searcher();
    let term = Term::from_field_text(fields.line_id, line_id);
    let q = TermQuery::new(term, IndexRecordOption::Basic);
    let top = searcher.search(&q, &TopDocs::with_limit(1).order_by_score())?;
    if top.is_empty() {
        return Ok(None);
    }
    let doc = searcher.doc(top[0].1)?;
    Ok(Some(doc_to_hit(&doc, fields, top[0].0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cbeta_index::{add_lines, create_ram_index, write_artifact, IndexableLine};
    use cbeta_parse::ParsedLine;
    use std::fs;

    fn sample() -> Vec<IndexableLine> {
        vec![IndexableLine {
            line: ParsedLine {
                line_id: "T30n1578_p0268b21".into(),
                work_id: "T1578".into(),
                juan: 1,
                text_raw: "真性有為空".into(),
                lb_n: "0268b21".into(),
            },
            title: "大乘掌珍論".into(),
            author: "清辯菩薩,玄奘".into(),
            citation: "(CBETA 2026.R2, T30, no. 1578, p. 268, b21)".into(),
            cbeta_tag: "2026R2".into(),
        }]
    }

    #[test]
    fn ram_keyword_simplified_hits_traditional() {
        let (index, fields) = create_ram_index().expect("ram");
        let mut writer = index.writer(15_000_000).expect("w");
        add_lines(&mut writer, &fields, &sample(), &GaijiMap::default()).expect("add");
        writer.commit().expect("c");
        let dir = std::env::temp_dir().join(format!(
            "cbeta-search-ut-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).expect("d");
        let art = write_artifact(&dir, "2026R2", "testhash", &sample(), &GaijiMap::default())
            .expect("write");
        fs::write(dir.join("CURRENT"), "2026R2-testhash\n").expect("cur");
        let _ = art;

        let pq = cbeta_core::parse_query("真性有为空").expect("parse");
        let hits = search(&dir, &pq, &Filters::default(), 10).expect("search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line_id, "T30n1578_p0268b21");

        let got = get_line(&dir, "T30n1578_p0268b21").expect("get");
        assert!(got.is_some());
        let miss = get_line(&dir, "T30n1578_p0268a12").expect("miss");
        assert!(miss.is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ram_near_and_before_and_filters() {
        let dir = std::env::temp_dir().join(format!(
            "cbeta-search-near-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        write_artifact(&dir, "2026R2", "nearh", &sample(), &GaijiMap::default()).unwrap();
        fs::write(dir.join("CURRENT"), "2026R2-nearh\n").unwrap();

        let near = cbeta_core::parse_query("真性+有為").expect("near");
        assert_eq!(near.mode, "near");
        let hits = search(&dir, &near, &Filters::default(), 10).unwrap();
        assert_eq!(hits.len(), 1);

        let before = cbeta_core::parse_query("真性*有為").expect("before");
        assert_eq!(before.mode, "before");
        let hits2 = search(&dir, &before, &Filters::default(), 10).unwrap();
        assert!(!hits2.is_empty());

        let filtered = search(
            &dir,
            &near,
            &Filters {
                works: vec!["T0235".into()],
                ..Filters::default()
            },
            10,
        )
        .unwrap();
        assert!(filtered.is_empty());

        assert!(search(&dir, &near, &Filters::default(), 0).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    fn plant_near_lines() -> Vec<IndexableLine> {
        let meta = |line_id: &str, text: &str| IndexableLine {
            line: ParsedLine {
                line_id: line_id.into(),
                work_id: "T1578".into(),
                juan: 1,
                text_raw: text.into(),
                lb_n: "0001a01".into(),
            },
            title: "大乘掌珍論".into(),
            author: "清辯菩薩,玄奘".into(),
            citation: "(CBETA 2026.R2, T30, no. 1578, p. 1, a01)".into(),
            cbeta_tag: "2026R2".into(),
        };
        vec![
            meta("T30n1578_p0001a01", &format!("真如{}缘起", "中".repeat(5))),
            meta("T30n1578_p0001a02", &format!("真如{}缘起", "中".repeat(20))),
            meta("T30n1578_p0001a03", &format!("缘起{}真如", "中".repeat(3))),
            meta("T30n1578_p0001a04", &format!("空性{}缘生", "中".repeat(20))),
            {
                let mut s = sample();
                s.remove(0)
            },
        ]
    }

    #[test]
    fn span_near_16_accepts_via_search() {
        let dir = std::env::temp_dir().join(format!(
            "cbeta-span-ok-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        write_artifact(
            &dir,
            "2026R2",
            "spanok",
            &plant_near_lines(),
            &GaijiMap::default(),
        )
        .unwrap();
        fs::write(dir.join("CURRENT"), "2026R2-spanok\n").unwrap();
        let pq = cbeta_core::parse_query("真如 NEAR/16 缘起").expect("parse");
        let hits = search(&dir, &pq, &Filters::default(), 10).unwrap();
        assert!(hits.iter().any(|h| h.line_id == "T30n1578_p0001a01"));
        assert!(!hits.iter().any(|h| h.line_id == "T30n1578_p0001a02"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_errors_without_index() {
        let dir = std::env::temp_dir().join(format!(
            "cbeta-search-empty-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        let pq = cbeta_core::parse_query("空").unwrap();
        assert!(matches!(
            search(&dir, &pq, &Filters::default(), 5),
            Err(Error::NoIndex(_))
        ));
        assert!(matches!(get_line(&dir, "x"), Err(Error::NoIndex(_))));
        let _ = fs::remove_dir_all(&dir);
    }

    fn line(id: &str, text: &str) -> IndexableLine {
        let lb = id
            .split_once("_p")
            .map(|(_, r)| r.to_string())
            .unwrap_or_default();
        IndexableLine {
            line: ParsedLine {
                line_id: id.into(),
                work_id: "T1578".into(),
                juan: 1,
                text_raw: text.into(),
                lb_n: lb,
            },
            title: "大乘掌珍論".into(),
            author: "清辯菩薩,玄奘".into(),
            citation: format!(
                "(CBETA 2026.R2, T30, no. 1578, p. 268, {})",
                &id[id.len().saturating_sub(3)..]
            ),
            cbeta_tag: "2026R2".into(),
        }
    }

    fn neighbor_fixture() -> Vec<IndexableLine> {
        vec![
            line("T30n1578_p0268b10", "鄰前四"),
            line("T30n1578_p0268b12", "鄰前三"),
            line("T30n1578_p0268b14", "鄰前二"),
            line("T30n1578_p0268b16", "鄰前一"),
            line("T30n1578_p0268b21", "真性有為空"),
            line("T30n1578_p0268b30", "鄰後一"),
            line("T30n1578_p0268b32", "鄰後二"),
            line("T30n1578_p0268b34", "鄰後三"),
            line("T30n1578_p0268b36", "鄰後四"),
            line("T30n1578_p0268b40", "鄰後五"),
        ]
    }

    fn write_fixture(lines: &[IndexableLine], tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cbeta-search-ctx-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        write_artifact(&dir, "2026R2", tag, lines, &GaijiMap::default()).unwrap();
        fs::write(dir.join("CURRENT"), format!("2026R2-{tag}\n")).unwrap();
        dir
    }

    #[test]
    fn get_context_radius_4_includes_neighbors() {
        let dir = write_fixture(&neighbor_fixture(), "nbr");
        let got = get_context(&dir, "T30n1578_p0268b21", 4)
            .expect("ok")
            .expect("found");
        assert_eq!(got.hit.line_id, "T30n1578_p0268b21");
        assert_eq!(got.context.len(), 8);
        let ids: Vec<_> = got.context.iter().map(|h| h.line_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "T30n1578_p0268b10",
                "T30n1578_p0268b12",
                "T30n1578_p0268b14",
                "T30n1578_p0268b16",
                "T30n1578_p0268b30",
                "T30n1578_p0268b32",
                "T30n1578_p0268b34",
                "T30n1578_p0268b36",
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn get_line_missing_is_none() {
        let dir = write_fixture(&neighbor_fixture(), "miss");
        let miss = get_context(&dir, "T30n1578_p0268a12", 4).expect("ok");
        assert!(miss.is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_work_juan_t0235() {
        let mut lines = neighbor_fixture();
        lines.push(IndexableLine {
            line: ParsedLine {
                line_id: "T08n0235_p0748c17".into(),
                work_id: "T0235".into(),
                juan: 1,
                text_raw: "如是我聞".into(),
                lb_n: "0748c17".into(),
            },
            title: "金剛般若波羅蜜經".into(),
            author: "鳩摩羅什".into(),
            citation: "(CBETA 2026.R2, T08, no. 235, p. 748, c17)".into(),
            cbeta_tag: "2026R2".into(),
        });
        lines.push(IndexableLine {
            line: ParsedLine {
                line_id: "T08n0235_p0748c18".into(),
                work_id: "T0235".into(),
                juan: 1,
                text_raw: "一時佛在".into(),
                lb_n: "0748c18".into(),
            },
            title: "金剛般若波羅蜜經".into(),
            author: "鳩摩羅什".into(),
            citation: "(CBETA 2026.R2, T08, no. 235, p. 748, c18)".into(),
            cbeta_tag: "2026R2".into(),
        });
        lines.push(IndexableLine {
            line: ParsedLine {
                line_id: "T08n0235_p0750a01".into(),
                work_id: "T0235".into(),
                juan: 2,
                text_raw: "他卷".into(),
                lb_n: "0750a01".into(),
            },
            title: "金剛般若波羅蜜經".into(),
            author: "鳩摩羅什".into(),
            citation: "(CBETA 2026.R2, T08, no. 235, p. 750, a01)".into(),
            cbeta_tag: "2026R2".into(),
        });
        let dir = write_fixture(&lines, "t0235");
        let hits = list_work_juan(&dir, "T0235", 1).expect("list");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].line_id, "T08n0235_p0748c17");
        assert_eq!(hits[1].line_id, "T08n0235_p0748c18");
        assert!(hits.iter().all(|h| h.work_id == "T0235" && h.juan == 1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_page_wildcard_and_multiword_and_pagination() {
        let lines = vec![
            line("T30n1578_p0001a01", "身如蓮華色"),
            line("T30n1578_p0001a02", "身如青蓮色"),
            line("T30n1578_p0001a03", "真性有為空，如幻緣生故"),
            line("T30n1578_p0001a04", "般若波羅蜜多"),
        ];
        let dir = write_fixture(&lines, "page-wc");
        let open = OpenIndex::open(&dir).expect("open");

        let wc = cbeta_core::parse_query("莲?色").unwrap();
        let wc_page = search_page_open(&open, &wc, &Filters::default(), 0, 10).unwrap();
        assert_eq!(wc_page.total, 1);
        assert_eq!(wc_page.hits[0].line_id, "T30n1578_p0001a01");

        let edge_wc = cbeta_core::parse_query("?色").unwrap();
        let edge_page = search_page_open(&open, &edge_wc, &Filters::default(), 0, 10).unwrap();
        assert_eq!(edge_page.hits.len(), 2);

        let multi = cbeta_core::parse_query("真性 如幻").unwrap();
        let m_page = search_page_open(&open, &multi, &Filters::default(), 0, 10).unwrap();
        assert_eq!(m_page.hits.len(), 1);
        assert_eq!(m_page.hits[0].line_id, "T30n1578_p0001a03");

        let kw = cbeta_core::parse_query("色").unwrap();
        let p1 = search_page_open(&open, &kw, &Filters::default(), 0, 1).unwrap();
        assert_eq!(p1.hits.len(), 1);
        assert_eq!(p1.total, 2);
        let p2 = search_page_open(&open, &kw, &Filters::default(), 1, 1).unwrap();
        assert_eq!(p2.hits.len(), 1);
        assert_ne!(p1.hits[0].line_id, p2.hits[0].line_id);

        // Cover search_open + post-confirm offset>=total + catalog sidecar filter pushdown & Empty.
        let simple_hits = search_open(&open, &kw, &Filters::default(), 10).unwrap();
        assert_eq!(simple_hits.len(), 2);
        let past_wc = search_page_open(&open, &edge_wc, &Filters::default(), 99, 10).unwrap();
        assert!(past_wc.hits.is_empty());
        assert_eq!(past_wc.total, 2);

        let art = open.artifact.clone();
        fs::write(
            art.join("catalog.jsonl"),
            r#"{"work_id":"T1578","canon":"T","title":"大乘掌珍論","author":"玄奘","dynasty":"唐","category":"中觀","work_type":"lun"}"#,
        )
        .unwrap();
        let cat_filter = Filters {
            types: vec!["lun".into()],
            ..Filters::default()
        };
        let cat_page = search_page(&dir, &multi, &cat_filter, 0, 10).unwrap();
        assert_eq!(cat_page.hits.len(), 1);
        let empty_filter = Filters {
            types: vec!["jing".into()],
            ..Filters::default()
        };
        let empty_page = search_page(&dir, &multi, &empty_filter, 0, 10).unwrap();
        assert!(empty_page.hits.is_empty());
        assert_eq!(empty_page.total, 0);

        // Cover post-filter + span_confirm + wildcard confirm reject branches without catalog sidecar.
        let _ = fs::remove_file(art.join("catalog.jsonl"));
        let near_q = cbeta_core::parse_query("真性+缘生").unwrap();
        let reject_author = Filters {
            authors: vec!["不存在作者".into()],
            ..Filters::default()
        };
        let p_rej_auth = search_page(&dir, &near_q, &reject_author, 0, 10).unwrap();
        assert!(p_rej_auth.hits.is_empty());
        let tight_near = cbeta_core::ParsedQuery {
            within_chars: Some(4),
            ..near_q
        };
        let p_rej_span = search_page(&dir, &tight_near, &Filters::default(), 0, 10).unwrap();
        assert!(p_rej_span.hits.is_empty());
        // `?身如` recalls `身如...` via PhraseQuery, then confirm_wildcard rejects index-0 match.
        let miss_wc = cbeta_core::parse_query("?身如").unwrap();
        let p_rej_wc = search_page(&dir, &miss_wc, &Filters::default(), 0, 10).unwrap();
        assert!(p_rej_wc.hits.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
