//! Original-text verify: hash + in-line substring + cross-line span, then n-gram + strsim.

use std::path::Path;

use cbeta_core::{Filters, Hit, VerifyReport};
use cbeta_index::{hash_text_norm, LineSchema};
use cbeta_parse::{normalize_query, GaijiMap};
use tantivy::collector::TopDocs;
use tantivy::query::TermQuery;
use tantivy::schema::{IndexRecordOption, TantivyDocument, Term};
use tantivy::Searcher;

use crate::catalog::CatalogIndex;
use crate::error::Result;
use crate::hitmap::{doc_to_hit, has_catalog_filters, passes_filters, resolve_work_scope};
use crate::open::{manual_reader, open_search_index, OpenIndex};
use crate::query_build::{term_or_phrase, wrap_with_filters};
use crate::verify_cross::find_exact_multiline;
use crate::verify_similar::{doc_stored_norm, find_similar};

const SUBSTRING_MAX_CHARS: usize = 48;

/// Check whether `quote` is original CBETA wording under `index_root`.
pub fn verify(index_root: &Path, quote: &str) -> Result<VerifyReport> {
    verify_with_filters(index_root, quote, &Filters::default())
}

/// Check whether `quote` is original CBETA wording within optional `filters`.
pub fn verify_with_filters(
    index_root: &Path,
    quote: &str,
    filters: &Filters,
) -> Result<VerifyReport> {
    let (index, fields, art) = open_search_index(index_root)?;
    let reader = manual_reader(&index)?;
    let catalog = if has_catalog_filters(filters) {
        CatalogIndex::load_from_artifact(&art)
    } else {
        None
    };
    verify_on(&reader, &fields, catalog.as_ref(), quote, filters)
}

/// Verify using an already-open [`OpenIndex`].
pub fn verify_open(index: &OpenIndex, quote: &str) -> Result<VerifyReport> {
    verify_open_with_filters(index, quote, &Filters::default())
}

/// Verify using an already-open [`OpenIndex`] with optional `filters`.
pub fn verify_open_with_filters(
    index: &OpenIndex,
    quote: &str,
    filters: &Filters,
) -> Result<VerifyReport> {
    verify_on(
        &index.reader,
        &index.fields,
        index.catalog.as_deref(),
        quote,
        filters,
    )
}

fn empty_report() -> VerifyReport {
    VerifyReport {
        is_original: false,
        exact_hit: None,
        similar: Vec::new(),
        matched_lines: Vec::new(),
    }
}

fn verify_on(
    reader: &tantivy::IndexReader,
    fields: &LineSchema,
    catalog: Option<&CatalogIndex>,
    quote: &str,
    filters: &Filters,
) -> Result<VerifyReport> {
    let searcher = reader.searcher();
    let gaiji = GaijiMap::default();
    let norm = normalize_query(quote, &gaiji);
    if norm.is_empty() {
        return Ok(empty_report());
    }

    let Some((work_ids, needs_post_filter)) = resolve_work_scope(catalog, filters) else {
        return Ok(empty_report());
    };
    let work_slice = work_ids.as_deref();
    let juans = &filters.juans;

    if let Some(hit) = find_exact_by_hash(
        &searcher,
        fields,
        &norm,
        work_slice,
        juans,
        filters,
        needs_post_filter,
    )? {
        return Ok(VerifyReport {
            is_original: true,
            exact_hit: Some(hit),
            similar: Vec::new(),
            matched_lines: Vec::new(),
        });
    }

    if let Some(hit) = find_exact_substring(
        &searcher,
        fields,
        &norm,
        work_slice,
        juans,
        filters,
        needs_post_filter,
    )? {
        return Ok(VerifyReport {
            is_original: true,
            exact_hit: Some(hit),
            similar: Vec::new(),
            matched_lines: Vec::new(),
        });
    }

    if let Some((first, matched_lines)) = find_exact_multiline(
        &searcher,
        fields,
        &norm,
        work_slice,
        juans,
        filters,
        needs_post_filter,
    )? {
        return Ok(VerifyReport {
            is_original: true,
            exact_hit: Some(first),
            similar: Vec::new(),
            matched_lines,
        });
    }

    let similar = find_similar(
        &searcher,
        fields,
        &norm,
        work_slice,
        juans,
        filters,
        needs_post_filter,
    )?;
    Ok(VerifyReport {
        is_original: false,
        exact_hit: None,
        similar,
        matched_lines: Vec::new(),
    })
}

fn find_exact_by_hash(
    searcher: &Searcher,
    fields: &LineSchema,
    norm: &str,
    work_ids: Option<&[String]>,
    juans: &[u32],
    filters: &Filters,
    needs_post_filter: bool,
) -> Result<Option<Hit>> {
    let hash = hash_text_norm(norm);
    let term = Term::from_field_text(fields.norm_hash, &hash);
    let base: Box<dyn tantivy::query::Query> =
        Box::new(TermQuery::new(term, IndexRecordOption::Basic));
    let query = wrap_with_filters(base, fields, work_ids, juans);
    let top = searcher.search(&*query, &TopDocs::with_limit(8).order_by_score())?;
    for (score, addr) in top {
        let doc: TantivyDocument = searcher.doc(addr)?;
        if doc_stored_norm(&doc, fields) == norm {
            let hit = doc_to_hit(&doc, fields, score);
            if !needs_post_filter || passes_filters(&hit, filters) {
                return Ok(Some(hit));
            }
        }
    }
    Ok(None)
}

fn find_exact_substring(
    searcher: &Searcher,
    fields: &LineSchema,
    norm: &str,
    work_ids: Option<&[String]>,
    juans: &[u32],
    filters: &Filters,
    needs_post_filter: bool,
) -> Result<Option<Hit>> {
    let norm_chars = norm.chars().count();
    if !(2..=SUBSTRING_MAX_CHARS).contains(&norm_chars) {
        return Ok(None);
    }
    let base = term_or_phrase(norm, fields);
    let query = wrap_with_filters(base, fields, work_ids, juans);
    let limit = if needs_post_filter { 24 } else { 8 };
    let top = searcher.search(&*query, &TopDocs::with_limit(limit).order_by_score())?;
    let mut best: Option<(usize, Hit)> = None;
    for (score, addr) in top {
        let doc: TantivyDocument = searcher.doc(addr)?;
        let stored = doc_stored_norm(&doc, fields);
        if !stored.contains(norm) {
            continue;
        }
        let hit = doc_to_hit(&doc, fields, score);
        if needs_post_filter && !passes_filters(&hit, filters) {
            continue;
        }
        let len = stored.chars().count();
        let replace = match &best {
            None => true,
            Some((best_len, best_hit)) => {
                len < *best_len || (len == *best_len && hit.line_id < best_hit.line_id)
            }
        };
        if replace {
            best = Some((len, hit));
        }
    }
    Ok(best.map(|(_, h)| h))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify_similar::unique_char_ngrams;
    use cbeta_index::{write_artifact, IndexableLine};
    use cbeta_parse::{GaijiMap, ParsedLine};
    use std::fs;

    fn sample_b21() -> Vec<IndexableLine> {
        vec![IndexableLine {
            line: ParsedLine {
                line_id: "T30n1578_p0268b21".into(),
                work_id: "T1578".into(),
                juan: 1,
                text_raw: "真性有為空，如幻緣生故".into(),
                lb_n: "0268b21".into(),
            },
            title: "大乘掌珍論".into(),
            author: "清辯菩薩,玄奘".into(),
            citation: "(CBETA 2026.R2, T30, no. 1578, p. 268, b21)".into(),
            cbeta_tag: "2026R2".into(),
        }]
    }

    fn temp_index(prefix: &str, lines: &[IndexableLine]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cbeta-verify-{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).expect("mkdir");
        write_artifact(&dir, "2026R2", "verhash", lines, &GaijiMap::default()).expect("write");
        fs::write(dir.join("CURRENT"), "2026R2-verhash\n").expect("CURRENT");
        dir
    }

    #[test]
    fn verify_exact_norm_is_original() {
        let dir = temp_index("exact", &sample_b21());
        let report = verify(&dir, "真性有為空，如幻緣生故").expect("verify");
        assert!(report.is_original, "expected original; got {report:?}");
        let hit = report.exact_hit.expect("exact_hit");
        assert_eq!(hit.line_id, "T30n1578_p0268b21");
        assert_eq!(hit.work_id, "T1578");
        assert!(report.similar.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_exact_accepts_simplified_quote_and_substring() {
        let dir = temp_index("simp", &sample_b21());
        let report = verify(&dir, "真性有为空，如幻缘生故").expect("verify");
        assert!(report.is_original);
        assert_eq!(
            report.exact_hit.as_ref().map(|h| h.line_id.as_str()),
            Some("T30n1578_p0268b21")
        );

        let sub = verify(&dir, "真性有为空").expect("substring");
        assert!(sub.is_original, "substring must be original: {sub:?}");
        assert_eq!(
            sub.exact_hit.as_ref().map(|h| h.line_id.as_str()),
            Some("T30n1578_p0268b21")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn sample_verse_pair() -> Vec<IndexableLine> {
        vec![
            IndexableLine {
                line: ParsedLine {
                    line_id: "T30n1578_p0268b21".into(),
                    work_id: "T1578".into(),
                    juan: 1,
                    text_raw: "真性有為空，如幻緣生故".into(),
                    lb_n: "0268b21".into(),
                },
                title: "大乘掌珍論".into(),
                author: "清辯菩薩,玄奘".into(),
                citation: "(CBETA 2026.R2, T30, no. 1578, p. 268, b21)".into(),
                cbeta_tag: "2026R2".into(),
            },
            IndexableLine {
                line: ParsedLine {
                    line_id: "T30n1578_p0268b22".into(),
                    work_id: "T1578".into(),
                    juan: 1,
                    text_raw: "無為無有實，不起似空華".into(),
                    lb_n: "0268b22".into(),
                },
                title: "大乘掌珍論".into(),
                author: "清辯菩薩,玄奘".into(),
                citation: "(CBETA 2026.R2, T30, no. 1578, p. 268, b22)".into(),
                cbeta_tag: "2026R2".into(),
            },
            IndexableLine {
                line: ParsedLine {
                    line_id: "T08n0235_p0748c17".into(),
                    work_id: "T0235".into(),
                    juan: 1,
                    text_raw: "色不異空空不異色".into(),
                    lb_n: "0748c17".into(),
                },
                title: "般若波羅蜜多心經".into(),
                author: "玄奘".into(),
                citation: "(CBETA 2026.R2, T08, no. 235, p. 748, c17)".into(),
                cbeta_tag: "2026R2".into(),
            },
        ]
    }

    #[test]
    fn verify_multiline_exact_is_original_with_matched_lines() {
        let dir = temp_index("multi", &sample_verse_pair());
        let report =
            verify(&dir, "真性有為空，如幻緣生故，無為無有實，不起似空華").expect("verify");
        assert!(report.is_original, "multiline must be original: {report:?}");
        assert_eq!(
            report.exact_hit.as_ref().map(|h| h.line_id.as_str()),
            Some("T30n1578_p0268b21")
        );
        assert_eq!(report.matched_lines.len(), 2);
        assert_eq!(report.matched_lines[1].line_id, "T30n1578_p0268b22");

        let filtered = verify_with_filters(
            &dir,
            "真性有為空，如幻緣生故",
            &Filters {
                works: vec!["T0235".into()],
                ..Filters::default()
            },
        )
        .expect("filtered");
        assert!(!filtered.is_original);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_user_verse_not_original_t1578() {
        let dir = temp_index("sim", &sample_verse_pair());
        let quote = "真性有为空，缘生故如幻，无为无起灭，不实若空华。";
        let report = verify(&dir, quote).expect("verify");
        assert!(!report.is_original, "variant must not be original");
        assert!(report.exact_hit.is_none());
        assert!(
            !report.similar.is_empty(),
            "expected similar hits; got {report:?}"
        );
        assert_eq!(
            report.similar[0].work_id, "T1578",
            "top similar work_id; got {:?}",
            report.similar
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn char_ngrams_edges() {
        assert_eq!(unique_char_ngrams("空", 2).len(), 1);
        assert!(unique_char_ngrams("", 2).is_empty());
        assert_eq!(unique_char_ngrams("空空空", 2).len(), 1);
        assert!(strsim::normalized_levenshtein("真性有為空", "真性有為空") > 0.99);
    }

    #[test]
    fn verify_edge_cases_filters_and_multiline_similar_rerank() {
        let mut lines = sample_verse_pair();
        lines.push(IndexableLine {
            line: ParsedLine {
                line_id: "T30n1578_p0268b23".into(),
                work_id: "T1578".into(),
                juan: 1,
                text_raw: "勝義空性法無我理遍一切法界圓成實".into(),
                lb_n: "0268b23".into(),
            },
            title: "大乘掌珍論".into(),
            author: "清辯菩薩,玄奘".into(),
            citation: "c".into(),
            cbeta_tag: "2026R2".into(),
        });
        let dir = temp_index("edges", &lines);

        // Empty query returns non-original quickly.
        let empty = verify(&dir, "   ，。  ").unwrap();
        assert!(!empty.is_original);

        // Long (>24 distinct 2-grams) modified quote spans multiple lines → rarest-24 + multiline similar score.
        let long_mod =
            "真性有为空，如幻缘生故，无为无有实，不起似空花，胜义空性法无我理遍法界圆成。";
        let open = OpenIndex::open(&dir).unwrap();
        let r_long = verify_open(&open, long_mod).unwrap();
        assert!(!r_long.is_original);
        assert!(!r_long.similar.is_empty());

        // Filter pushdown with CatalogIndex returning Empty work list.
        let art = open.artifact.clone();
        fs::write(
            art.join("catalog.jsonl"),
            r#"{"work_id":"T1578","canon":"T","title":"大乘掌珍論","author":"玄奘","dynasty":"唐","category":"中觀","work_type":"lun"}"#,
        )
        .unwrap();
        let open_cat = OpenIndex::open(&dir).unwrap();
        let r_empty_scope = verify_open_with_filters(
            &open_cat,
            "真性有為空，如幻緣生故",
            &Filters {
                canons: vec!["X".into()],
                ..Filters::default()
            },
        )
        .unwrap();
        assert!(!r_empty_scope.is_original);

        // Without catalog sidecar, canons/authors filter runs via needs_post_filter branch.
        let _ = fs::remove_file(art.join("catalog.jsonl"));
        let r_post = verify_with_filters(
            &dir,
            "真性有為空",
            &Filters {
                authors: vec!["鳩摩羅什".into()],
                ..Filters::default()
            },
        )
        .unwrap();
        assert!(!r_post.is_original);

        let _ = fs::remove_dir_all(&dir);
    }
}
