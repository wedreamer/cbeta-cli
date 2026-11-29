//! Paginated work+juan line listing (`read` path) and full-juan scan fallback.

use cbeta_core::Hit;
use cbeta_index::LineSchema;
use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, Occur, Query, TermQuery};
use tantivy::schema::{IndexRecordOption, Term, Value};
use tantivy::{Searcher, TantivyDocument};

use crate::error::Result;
use crate::hitmap::doc_to_hit;
use crate::open::{manual_reader, open_search_index, OpenIndex};

/// Paginated lines of one `(work_id, juan)`.
#[derive(Debug, Clone, PartialEq)]
pub struct JuanPage {
    /// Slice of lines in `line_id` order.
    pub hits: Vec<Hit>,
    /// Total lines in the juan (or remaining from `start_line_id`).
    pub total: usize,
    /// Applied offset within the ordered slice.
    pub offset: usize,
    /// Applied limit (0 means unbounded).
    pub limit: usize,
}

/// Cap on lines collected for one work (or work+juan) window.
const WORK_LINE_CAP: usize = 50_000;

/// All lines for `work_id` + `juan`, sorted by `line_id`.
pub fn list_work_juan(index_root: &std::path::Path, work_id: &str, juan: u32) -> Result<Vec<Hit>> {
    let (index, fields, _art) = open_search_index(index_root)?;
    let reader = manual_reader(&index)?;
    Ok(list_work_juan_page_on(&reader, &fields, work_id, juan, 0, None, None)?.hits)
}

/// Juan listing using an already-open [`OpenIndex`].
pub fn list_work_juan_open(index: &OpenIndex, work_id: &str, juan: u32) -> Result<Vec<Hit>> {
    Ok(list_work_juan_page_on(&index.reader, &index.fields, work_id, juan, 0, None, None)?.hits)
}

/// Paginated lines for `work_id` + `juan` (CLI `--limit`/`--offset`/`--start-line`).
pub fn list_work_juan_page(
    index_root: &std::path::Path,
    work_id: &str,
    juan: u32,
    offset: usize,
    limit: Option<usize>,
    start_line_id: Option<&str>,
) -> Result<JuanPage> {
    let (index, fields, _art) = open_search_index(index_root)?;
    let reader = manual_reader(&index)?;
    list_work_juan_page_on(
        &reader,
        &fields,
        work_id,
        juan,
        offset,
        limit,
        start_line_id,
    )
}

/// Paginated juan listing using an already-open [`OpenIndex`].
pub fn list_work_juan_page_open(
    index: &OpenIndex,
    work_id: &str,
    juan: u32,
    offset: usize,
    limit: Option<usize>,
    start_line_id: Option<&str>,
) -> Result<JuanPage> {
    list_work_juan_page_on(
        &index.reader,
        &index.fields,
        work_id,
        juan,
        offset,
        limit,
        start_line_id,
    )
}

fn list_work_juan_page_on(
    reader: &tantivy::IndexReader,
    fields: &LineSchema,
    work_id: &str,
    juan: u32,
    offset: usize,
    limit: Option<usize>,
    start_line_id: Option<&str>,
) -> Result<JuanPage> {
    let searcher = reader.searcher();
    let mut lines = collect_work_lines(&searcher, fields, work_id, Some(u64::from(juan)))?;
    lines.sort_by(|a, b| a.line_id.cmp(&b.line_id));

    let start_pos = start_line_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| lines.partition_point(|h| h.line_id.as_str() < s))
        .unwrap_or(0);
    if start_pos > 0 {
        lines.drain(..start_pos);
    }

    let total = lines.len();
    let end = match limit {
        Some(lim) if lim > 0 => offset.saturating_add(lim).min(total),
        Some(_) => offset.min(total),
        None => total,
    };
    let hits = if offset >= total {
        Vec::new()
    } else {
        lines[offset..end].to_vec()
    };
    let applied_limit = limit.unwrap_or(total);
    Ok(JuanPage {
        hits,
        total,
        offset,
        limit: applied_limit,
    })
}

/// Collect all stored lines matching `work_id` and optional `juan`.
pub(crate) fn collect_work_lines(
    searcher: &Searcher,
    fields: &LineSchema,
    work_id: &str,
    juan: Option<u64>,
) -> Result<Vec<Hit>> {
    let work_term = Term::from_field_text(fields.work_id, work_id);
    let work_q = TermQuery::new(work_term, IndexRecordOption::Basic);
    let query: Box<dyn Query> = match juan {
        Some(j) => {
            let juan_term = Term::from_field_u64(fields.juan, j);
            let juan_q = TermQuery::new(juan_term, IndexRecordOption::Basic);
            Box::new(BooleanQuery::new(vec![
                (Occur::Must, Box::new(work_q) as Box<dyn Query>),
                (Occur::Must, Box::new(juan_q) as Box<dyn Query>),
            ]))
        }
        None => Box::new(work_q),
    };
    let top = searcher.search(
        &*query,
        &TopDocs::with_limit(WORK_LINE_CAP).order_by_score(),
    )?;
    let mut hits = Vec::with_capacity(top.len());
    for (score, addr) in top {
        let doc: TantivyDocument = searcher.doc(addr)?;
        let wid = doc
            .get_first(fields.work_id)
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if wid != work_id {
            continue;
        }
        hits.push(doc_to_hit(&doc, fields, score));
    }
    Ok(hits)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use cbeta_index::{write_artifact, IndexableLine};
    use cbeta_parse::{GaijiMap, ParsedLine};
    use std::fs;
    use std::path::PathBuf;

    fn sample_lines() -> Vec<IndexableLine> {
        let mk = |id: &str, juan: u64, raw: &str| IndexableLine {
            line: ParsedLine {
                line_id: id.into(),
                work_id: "T1578".into(),
                juan,
                text_raw: raw.into(),
                lb_n: id.rsplit('_').next().unwrap_or("").into(),
            },
            title: "t".into(),
            author: "a".into(),
            citation: "c".into(),
            cbeta_tag: "2026R2".into(),
        };
        vec![
            mk("T30n1578_p0268b19", 1, "一"),
            mk("T30n1578_p0268b20", 1, "二"),
            mk("T30n1578_p0268b21", 1, "三"),
            mk("T30n1578_p0268b22", 1, "四"),
            mk("T30n1578_p0268b23", 1, "五"),
        ]
    }

    fn temp_root() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "cbeta-read-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn juan_listing_and_pagination_contracts() {
        let root = temp_root();
        let _ =
            write_artifact(&root, "2026R2", "r1", &sample_lines(), &GaijiMap::default()).unwrap();
        fs::write(root.join("CURRENT"), "2026R2-r1\n").unwrap();

        let open = OpenIndex::open(&root).unwrap();
        let page = list_work_juan_page_open(&open, "T1578", 1, 1, Some(2), None).unwrap();
        assert_eq!(page.total, 5);
        assert_eq!(page.hits.len(), 2);
        assert_eq!(page.hits[0].line_id, "T30n1578_p0268b20");

        let zero_limit = list_work_juan_page_open(&open, "T1578", 1, 0, Some(0), None).unwrap();
        assert!(zero_limit.hits.is_empty());
        let past_end = list_work_juan_page_open(&open, "T1578", 1, 99, Some(2), None).unwrap();
        assert!(past_end.hits.is_empty());

        let from_line =
            list_work_juan_page(&root, "T1578", 1, 0, Some(2), Some("T30n1578_p0268b21")).unwrap();
        assert_eq!(from_line.total, 3);
        assert_eq!(from_line.hits[0].line_id, "T30n1578_p0268b21");

        let listed = list_work_juan(&root, "T1578", 1).unwrap();
        assert_eq!(listed.len(), 5);
        let listed2 = list_work_juan_open(&open, "T1578", 1).unwrap();
        assert_eq!(listed2.len(), 5);

        let _ = fs::remove_dir_all(&root);
    }
}
