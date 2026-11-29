//! Cross-line exact passage matching for `verify` via anchor recall + FST neighbor windows.

use std::collections::HashSet;

use cbeta_core::{Filters, Hit};
use cbeta_index::LineSchema;
use tantivy::collector::TopDocs;
use tantivy::{DocAddress, Searcher, TantivyDocument};

use crate::context::fetch_window_lines;
use crate::error::Result;
use crate::hitmap::{doc_to_hit, passes_filters};
use crate::query_build::{term_or_phrase, wrap_with_filters};

const ANCHOR_LEN: usize = 6;
const SHORT_ANCHOR_MIN: usize = 4;
const MULTILINE_ANCHOR_TOP: usize = 12;

/// Try matching `norm` across consecutive neighbor lines fetched around anchor hits.
pub(crate) fn find_exact_multiline(
    searcher: &Searcher,
    fields: &LineSchema,
    norm: &str,
    work_ids: Option<&[String]>,
    juans: &[u32],
    filters: &Filters,
    needs_post_filter: bool,
) -> Result<Option<(Hit, Vec<Hit>)>> {
    let chars: Vec<char> = norm.chars().collect();
    if chars.len() < SHORT_ANCHOR_MIN * 2 {
        return Ok(None);
    }
    let anchor_len = if chars.len() < ANCHOR_LEN * 2 + 4 {
        (chars.len() / 2).clamp(SHORT_ANCHOR_MIN, ANCHOR_LEN)
    } else {
        ANCHOR_LEN
    };
    let max_span = (chars.len() / 6).clamp(2, 12);
    let head: String = chars[..anchor_len].iter().collect();
    let tail: String = chars[chars.len() - anchor_len..].iter().collect();
    let mut anchors: Vec<(String, usize, usize)> =
        vec![(head, 0usize, max_span), (tail, max_span, 0usize)];
    if chars.len() >= ANCHOR_LEN * 2 + 2 {
        let mid_start = chars.len() / 2 - ANCHOR_LEN / 2;
        let mid: String = chars[mid_start..mid_start + ANCHOR_LEN].iter().collect();
        anchors.insert(
            1,
            (
                mid,
                (chars.len() / 10).clamp(1, 5),
                (chars.len() / 10).clamp(2, 8),
            ),
        );
    }

    let mut seen_addrs: HashSet<DocAddress> = HashSet::new();
    for (anchor, before_n, after_n) in anchors {
        let base = term_or_phrase(&anchor, fields);
        let query = wrap_with_filters(base, fields, work_ids, juans);
        let top = searcher.search(
            &*query,
            &TopDocs::with_limit(MULTILINE_ANCHOR_TOP).order_by_score(),
        )?;
        for (score, addr) in top {
            if !seen_addrs.insert(addr) {
                continue;
            }
            let doc: TantivyDocument = searcher.doc(addr)?;
            let center = doc_to_hit(&doc, fields, score);
            if needs_post_filter && !passes_filters(&center, filters) {
                continue;
            }
            let window = fetch_window_lines(searcher, fields, &center, before_n, after_n)?;
            if window.is_empty() {
                continue;
            }
            if let Some(matched) = match_across_window(&window, norm) {
                let first = matched[0].clone();
                return Ok(Some((first, matched)));
            }
        }
    }
    Ok(None)
}

fn match_across_window(window: &[(Hit, String)], norm: &str) -> Option<Vec<Hit>> {
    let mut joined = String::new();
    let mut spans: Vec<(usize, usize)> = Vec::with_capacity(window.len());
    for (_, text_norm) in window {
        let start = joined.len();
        joined.push_str(text_norm);
        let end = joined.len();
        spans.push((start, end));
    }
    let byte_start = joined.find(norm)?;
    let byte_end = byte_start + norm.len();
    let matched: Vec<Hit> = window
        .iter()
        .zip(spans.iter())
        .filter(|(_, (s, e))| *e > byte_start && *s < byte_end)
        .map(|((h, _), _)| h.clone())
        .collect();
    if matched.is_empty() {
        None
    } else {
        Some(matched)
    }
}
