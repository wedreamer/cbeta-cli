//! Similar-line recall and cross-line Levenshtein reranking for `verify`.

use std::collections::{HashMap, HashSet};

use cbeta_core::{Filters, Hit};
use cbeta_index::LineSchema;
use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, Occur, Query, TermQuery};
use tantivy::schema::{IndexRecordOption, TantivyDocument, Term, Value};
use tantivy::Searcher;

use crate::context::fetch_window_lines;
use crate::error::Result;
use crate::hitmap::{doc_text_norm, doc_to_hit, passes_filters};
use crate::query_build::wrap_with_filters;

/// Candidate pool size for similar n-gram recall.
const SIMILAR_RECALL: usize = 60;
/// Cap on unique 2-gram clauses (rarest by `doc_freq`).
const MAX_SIMILAR_GRAMS: usize = 24;
/// Top BM25 candidates eligible for multi-line concatenation scoring.
const MULTILINE_WINDOW_CANDS: usize = 12;
/// Max similar hits returned.
const SIMILAR_LIMIT: usize = 5;

/// 2-gram OR recall (rarest 24 grams by `doc_freq`), ranked by char-level normalized Levenshtein.
pub(crate) fn find_similar(
    searcher: &Searcher,
    fields: &LineSchema,
    norm: &str,
    work_ids: Option<&[String]>,
    juans: &[u32],
    filters: &Filters,
    needs_post_filter: bool,
) -> Result<Vec<Hit>> {
    let unique_grams = unique_char_ngrams(norm, 2);
    if unique_grams.is_empty() {
        return Ok(Vec::new());
    }

    let selected = select_rarest_grams(searcher, fields, &unique_grams)?;
    if selected.is_empty() {
        return Ok(Vec::new());
    }

    let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::with_capacity(selected.len());
    for g in &selected {
        let term = Term::from_field_text(fields.text_norm, g);
        clauses.push((
            Occur::Should,
            Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
        ));
    }
    let or_query: Box<dyn Query> = Box::new(BooleanQuery::new(clauses));
    let query = wrap_with_filters(or_query, fields, work_ids, juans);
    let fetch = if needs_post_filter {
        SIMILAR_RECALL * 3
    } else {
        SIMILAR_RECALL
    };
    let top = searcher.search(&*query, &TopDocs::with_limit(fetch).order_by_score())?;

    let norm_chars = norm.chars().count();
    let mut best: HashMap<String, Hit> = HashMap::new();
    let mut evaluated = 0usize;

    for (_bm25, addr) in top {
        let doc: TantivyDocument = searcher.doc(addr)?;
        let stored = doc_text_norm(&doc, fields);
        if stored.is_empty() {
            continue;
        }
        let mut hit = doc_to_hit(&doc, fields, 0.0);
        if needs_post_filter && !passes_filters(&hit, filters) {
            continue;
        }
        let mut score = strsim::normalized_levenshtein(norm, &stored) as f32;
        let stored_chars = stored.chars().count();
        if evaluated < MULTILINE_WINDOW_CANDS && norm_chars > stored_chars.saturating_add(4) {
            let extra = multiline_best_score(searcher, fields, &hit, norm, norm_chars)?;
            if extra > score {
                score = extra;
            }
        }
        evaluated += 1;
        if score <= 0.0 {
            continue;
        }
        hit.score = score;
        match best.get(&hit.line_id) {
            Some(prev) if prev.score >= score => {}
            _ => {
                best.insert(hit.line_id.clone(), hit);
            }
        }
    }

    let mut ranked: Vec<Hit> = best.into_values().collect();
    ranked.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.line_id.cmp(&b.line_id))
    });
    ranked.truncate(SIMILAR_LIMIT);
    Ok(ranked)
}

fn multiline_best_score(
    searcher: &Searcher,
    fields: &LineSchema,
    center: &Hit,
    norm: &str,
    norm_chars: usize,
) -> Result<f32> {
    let lines = fetch_window_lines(searcher, fields, center, 0, 4)?;
    if lines.len() <= 1 {
        return Ok(0.0);
    }
    let mut joined = String::new();
    let mut best = 0.0_f32;
    let mut char_acc = 0usize;
    for (_, text_norm) in lines {
        joined.push_str(&text_norm);
        char_acc += text_norm.chars().count();
        let s = strsim::normalized_levenshtein(norm, &joined) as f32;
        if s > best {
            best = s;
        }
        if char_acc >= norm_chars {
            break;
        }
    }
    Ok(best)
}

fn select_rarest_grams<'a>(
    searcher: &Searcher,
    fields: &LineSchema,
    grams: &'a [String],
) -> Result<Vec<&'a str>> {
    if grams.len() <= MAX_SIMILAR_GRAMS {
        return Ok(grams.iter().map(String::as_str).collect());
    }
    let mut scored: Vec<(u64, &str)> = Vec::with_capacity(grams.len());
    for g in grams {
        let term = Term::from_field_text(fields.text_norm, g);
        let df = searcher.doc_freq(&term)?;
        if df > 0 {
            scored.push((df, g.as_str()));
        }
    }
    scored.sort_by_key(|(df, _)| *df);
    scored.truncate(MAX_SIMILAR_GRAMS);
    Ok(scored.into_iter().map(|(_, g)| g).collect())
}

/// Deduplicated character n-grams preserving first appearance order.
pub(crate) fn unique_char_ngrams(text: &str, n: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    if chars.len() < n {
        return vec![chars.iter().collect()];
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for w in chars.windows(n) {
        let g: String = w.iter().collect();
        if seen.insert(g.clone()) {
            out.push(g);
        }
    }
    out
}

/// Stored normalized text helper shared across `verify`.
pub(crate) fn doc_stored_norm(doc: &TantivyDocument, fields: &LineSchema) -> String {
    doc.get_first(fields.text_norm)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}
