//! Neighbor window (FST fast path) around a target `line_id`.

use cbeta_core::Hit;
use cbeta_index::LineSchema;
use tantivy::collector::TopDocs;
use tantivy::query::TermQuery;
use tantivy::schema::{IndexRecordOption, Term};
use tantivy::{Searcher, TantivyDocument};

use crate::error::Result;
use crate::hitmap::{doc_text_norm, doc_to_hit};
use crate::open::{manual_reader, open_search_index, OpenIndex};
use crate::read::collect_work_lines;

/// Center line plus neighbors within `radius` on the sorted `line_id` axis.
#[derive(Debug, Clone, PartialEq)]
pub struct GetContext {
    /// Exact `line_id` hit.
    pub hit: Hit,
    /// Neighbors only (excludes center), sorted by `line_id`.
    pub context: Vec<Hit>,
}

/// Lookup `line_id` and return ±`radius` neighbors within the same `work_id`.
pub fn get_context(
    index_root: &std::path::Path,
    line_id: &str,
    radius: u32,
) -> Result<Option<GetContext>> {
    let (index, fields, _art) = open_search_index(index_root)?;
    let reader = manual_reader(&index)?;
    get_context_on(&reader, &fields, line_id, radius)
}

/// Context using an already-open [`OpenIndex`].
pub fn get_context_open(
    index: &OpenIndex,
    line_id: &str,
    radius: u32,
) -> Result<Option<GetContext>> {
    get_context_on(&index.reader, &index.fields, line_id, radius)
}

fn get_context_on(
    reader: &tantivy::IndexReader,
    fields: &LineSchema,
    line_id: &str,
    radius: u32,
) -> Result<Option<GetContext>> {
    let searcher = reader.searcher();
    let Some(hit) = fetch_line(&searcher, fields, line_id)? else {
        return Ok(None);
    };
    if radius == 0 {
        return Ok(Some(GetContext {
            hit,
            context: Vec::new(),
        }));
    }

    let r = radius as usize;
    if let Some((before_ids, after_ids)) = fst_neighbor_line_ids(&searcher, fields, line_id, r, r)?
    {
        let mut context = Vec::with_capacity(before_ids.len() + after_ids.len());
        for id in before_ids.into_iter().chain(after_ids) {
            if let Some(h) = fetch_line(&searcher, fields, &id)? {
                context.push(h);
            }
        }
        if !context.is_empty() || line_id.contains("_p") {
            return Ok(Some(GetContext { hit, context }));
        }
    }

    let mut lines = collect_work_lines(&searcher, fields, &hit.work_id, Some(hit.juan))?;
    lines.sort_by(|a, b| a.line_id.cmp(&b.line_id));
    let Some(pos) = lines.iter().position(|h| h.line_id == hit.line_id) else {
        return Ok(Some(GetContext {
            hit,
            context: Vec::new(),
        }));
    };
    let start = pos.saturating_sub(r);
    let end = (pos + r + 1).min(lines.len());
    let mut context = Vec::with_capacity(end - start - 1);
    for (i, h) in lines.into_iter().enumerate().take(end).skip(start) {
        if i != pos {
            context.push(h);
        }
    }
    Ok(Some(GetContext { hit, context }))
}

/// Fetch `[before .. center .. after]` `(Hit, text_norm)` pairs sorted by `line_id`.
pub(crate) fn fetch_window_lines(
    searcher: &Searcher,
    fields: &LineSchema,
    center: &Hit,
    before_n: usize,
    after_n: usize,
) -> Result<Vec<(Hit, String)>> {
    let mut out = Vec::new();
    if let Some((before_ids, after_ids)) =
        fst_neighbor_line_ids(searcher, fields, &center.line_id, before_n, after_n)?
    {
        for id in before_ids {
            if let Some(pair) = fetch_line_with_norm(searcher, fields, &id)? {
                out.push(pair);
            }
        }
        if let Some(pair) = fetch_line_with_norm(searcher, fields, &center.line_id)? {
            out.push(pair);
        }
        for id in after_ids {
            if let Some(pair) = fetch_line_with_norm(searcher, fields, &id)? {
                out.push(pair);
            }
        }
        return Ok(out);
    }
    if let Some(pair) = fetch_line_with_norm(searcher, fields, &center.line_id)? {
        out.push(pair);
    }
    Ok(out)
}

/// Range-scan segment FSTs on `line_id` to find exact before/after neighbors in O(radius).
fn fst_neighbor_line_ids(
    searcher: &Searcher,
    fields: &LineSchema,
    center_line_id: &str,
    before_n: usize,
    after_n: usize,
) -> Result<Option<(Vec<String>, Vec<String>)>> {
    let Some((xml_id, _)) = center_line_id.split_once("_p") else {
        return Ok(None);
    };
    let prefix_start = format!("{xml_id}_p");
    let prefix_end = format!("{xml_id}_q");

    let mut before_cands = Vec::new();
    let mut after_cands = Vec::new();

    for seg in searcher.segment_readers() {
        let inv = seg.inverted_index(fields.line_id)?;
        let terms = inv.terms();
        if before_n > 0 {
            let mut stream = terms
                .range()
                .ge(prefix_start.as_bytes())
                .lt(center_line_id.as_bytes())
                .backward()
                .into_stream()?;
            let mut taken = 0usize;
            while taken < before_n && stream.advance() {
                if let Ok(s) = std::str::from_utf8(stream.key()) {
                    before_cands.push(s.to_string());
                    taken += 1;
                }
            }
        }
        if after_n > 0 {
            let mut stream = terms
                .range()
                .gt(center_line_id.as_bytes())
                .lt(prefix_end.as_bytes())
                .into_stream()?;
            let mut taken = 0usize;
            while taken < after_n && stream.advance() {
                if let Ok(s) = std::str::from_utf8(stream.key()) {
                    after_cands.push(s.to_string());
                    taken += 1;
                }
            }
        }
    }

    before_cands.sort_unstable();
    before_cands.dedup();
    if before_cands.len() > before_n {
        let drop_n = before_cands.len() - before_n;
        before_cands.drain(..drop_n);
    }

    after_cands.sort_unstable();
    after_cands.dedup();
    after_cands.truncate(after_n);

    Ok(Some((before_cands, after_cands)))
}

fn fetch_line(searcher: &Searcher, fields: &LineSchema, line_id: &str) -> Result<Option<Hit>> {
    let term = Term::from_field_text(fields.line_id, line_id);
    let q = TermQuery::new(term, IndexRecordOption::Basic);
    let top = searcher.search(&q, &TopDocs::with_limit(1).order_by_score())?;
    if top.is_empty() {
        return Ok(None);
    }
    let doc: TantivyDocument = searcher.doc(top[0].1)?;
    Ok(Some(doc_to_hit(&doc, fields, top[0].0)))
}

fn fetch_line_with_norm(
    searcher: &Searcher,
    fields: &LineSchema,
    line_id: &str,
) -> Result<Option<(Hit, String)>> {
    let term = Term::from_field_text(fields.line_id, line_id);
    let q = TermQuery::new(term, IndexRecordOption::Basic);
    let top = searcher.search(&q, &TopDocs::with_limit(1).order_by_score())?;
    if top.is_empty() {
        return Ok(None);
    }
    let doc: TantivyDocument = searcher.doc(top[0].1)?;
    let hit = doc_to_hit(&doc, fields, top[0].0);
    let norm = doc_text_norm(&doc, fields);
    Ok(Some((hit, norm)))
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
            mk("T30n1578_p0268b19", 1, "前二"),
            mk("T30n1578_p0268b20", 1, "前"),
            mk("T30n1578_p0268b21", 1, "真性有為空"),
            mk("T30n1578_p0268b22", 1, "後"),
            mk("T30n1578_p0268b23", 1, "後二"),
        ]
    }

    fn temp_root() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "cbeta-ctx-{}-{}",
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
    fn get_context_radius_zero_and_neighbors_and_juan_paging() {
        let root = temp_root();
        let _ =
            write_artifact(&root, "2026R2", "c1", &sample_lines(), &GaijiMap::default()).unwrap();
        fs::write(root.join("CURRENT"), "2026R2-c1\n").unwrap();

        let z = get_context(&root, "T30n1578_p0268b21", 0)
            .unwrap()
            .expect("hit");
        assert!(z.context.is_empty());

        let w = get_context(&root, "T30n1578_p0268b21", 2)
            .unwrap()
            .expect("hit");
        assert_eq!(w.context.len(), 4);
        assert_eq!(w.context[0].line_id, "T30n1578_p0268b19");
        assert_eq!(w.context[3].line_id, "T30n1578_p0268b23");

        let open = OpenIndex::open(&root).unwrap();
        let o = get_context_open(&open, "T30n1578_p0268b21", 1)
            .unwrap()
            .expect("hit");
        assert_eq!(o.context.len(), 2);

        assert!(get_context(&root, "ghost-line", 1).unwrap().is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn non_p_line_id_uses_collect_work_lines_and_fetch_window_lines() {
        let root = temp_root();
        let mk = |id: &str, raw: &str| IndexableLine {
            line: ParsedLine {
                line_id: id.into(),
                work_id: "T1578".into(),
                juan: 1,
                text_raw: raw.into(),
                lb_n: id.into(),
            },
            title: "t".into(),
            author: "a".into(),
            citation: "c".into(),
            cbeta_tag: "2026R2".into(),
        };
        let lines = vec![mk("L01", "甲"), mk("L02", "乙"), mk("L03", "丙")];
        let _ = write_artifact(&root, "2026R2", "np1", &lines, &GaijiMap::default()).unwrap();
        fs::write(root.join("CURRENT"), "2026R2-np1\n").unwrap();

        let got = get_context(&root, "L02", 1).unwrap().expect("hit");
        assert_eq!(got.context.len(), 2);
        assert_eq!(got.context[0].line_id, "L01");
        assert_eq!(got.context[1].line_id, "L03");

        let open = OpenIndex::open(&root).unwrap();
        let searcher = open.reader.searcher();
        let win = fetch_window_lines(&searcher, &open.fields, &got.hit, 1, 1).unwrap();
        assert_eq!(win.len(), 1);
        assert_eq!(win[0].0.line_id, "L02");

        let _ = fs::remove_dir_all(&root);
    }
}
