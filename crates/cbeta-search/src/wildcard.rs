//! Single-character `?` wildcard parsing, Tantivy position query, and confirm.

use cbeta_index::LineSchema;
use cbeta_parse::{normalize_query, GaijiMap};
use tantivy::query::{PhraseQuery, Query, TermQuery};
use tantivy::schema::{IndexRecordOption, Term};

/// Parsed single-character `?` wildcard pattern on normalized 汉字 positions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WildcardPattern {
    /// `(char_offset, single_char_str)` anchors along the pattern.
    pub positioned: Vec<(usize, String)>,
    /// Total normalized character length including `?` slots.
    pub total_chars: usize,
    /// True when a post-recall `text_norm` check is needed to verify edge `?` or 1-anchor terms.
    pub needs_confirm: bool,
}

/// Compile a raw wildcard term (e.g. `莲?色`, `?空`, `a?b?c`) into a [`WildcardPattern`].
pub fn compile_wildcard(raw: &str, gaiji: &GaijiMap) -> WildcardPattern {
    let segments: Vec<&str> = raw.split('?').collect();
    let mut positioned = Vec::new();
    let mut pos = 0usize;
    let mut has_leading_or_trailing_qmark = false;

    for (idx, seg) in segments.iter().enumerate() {
        let norm = normalize_query(seg, gaiji);
        if idx == 0 && norm.is_empty() && segments.len() > 1 {
            has_leading_or_trailing_qmark = true;
        }
        if idx + 1 == segments.len() && norm.is_empty() && segments.len() > 1 {
            has_leading_or_trailing_qmark = true;
        }
        for ch in norm.chars() {
            positioned.push((pos, ch.to_string()));
            pos += 1;
        }
        if idx + 1 < segments.len() {
            // Each `?` occupies exactly one normalized character slot.
            pos += 1;
        }
    }

    let needs_confirm = positioned.len() <= 1 || has_leading_or_trailing_qmark;
    WildcardPattern {
        positioned,
        total_chars: pos,
        needs_confirm,
    }
}

/// Build a Tantivy query for a compiled [`WildcardPattern`].
pub fn build_wildcard_query(pat: &WildcardPattern, fields: &LineSchema) -> Box<dyn Query> {
    if pat.positioned.is_empty() {
        let term = Term::from_field_text(fields.text_norm, "");
        return Box::new(TermQuery::new(term, IndexRecordOption::Basic));
    }
    if pat.positioned.len() == 1 {
        let term = Term::from_field_text(fields.text_norm, &pat.positioned[0].1);
        return Box::new(TermQuery::new(
            term,
            IndexRecordOption::WithFreqsAndPositions,
        ));
    }
    let terms: Vec<(usize, Term)> = pat
        .positioned
        .iter()
        .map(|(offset, ch)| (*offset, Term::from_field_text(fields.text_norm, ch)))
        .collect();
    Box::new(PhraseQuery::new_with_offset(terms))
}

/// Confirm that `text_norm` contains a substring matching every `(offset, ch)` in `pat`.
pub fn confirm_wildcard(text_norm: &str, pat: &WildcardPattern) -> bool {
    if pat.total_chars == 0 || pat.positioned.is_empty() {
        return false;
    }
    let hay: Vec<char> = text_norm.chars().collect();
    if hay.len() < pat.total_chars {
        return false;
    }
    let anchors: Vec<(usize, char)> = pat
        .positioned
        .iter()
        .filter_map(|(pos, s)| s.chars().next().map(|c| (*pos, c)))
        .collect();
    if anchors.len() != pat.positioned.len() {
        return false;
    }
    for start in 0..=hay.len() - pat.total_chars {
        if anchors
            .iter()
            .all(|&(offset, ch)| hay[start + offset] == ch)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use cbeta_index::{add_lines, create_ram_index, IndexableLine};
    use cbeta_parse::ParsedLine;
    use tantivy::collector::TopDocs;
    use tantivy::schema::Value;

    #[test]
    fn compile_and_confirm_middle_and_edge_wildcards() {
        let g = GaijiMap::default();
        let pat = compile_wildcard("莲?色", &g);
        assert_eq!(pat.total_chars, 3);
        assert!(!pat.needs_confirm);
        assert!(confirm_wildcard("身如蓮華色", &pat));
        assert!(!confirm_wildcard("身如青蓮色", &pat));

        let edge_r = compile_wildcard("空?", &g);
        assert!(edge_r.needs_confirm);
        assert_eq!(edge_r.total_chars, 2);
        assert!(confirm_wildcard("空性", &edge_r));
        assert!(!confirm_wildcard("空", &edge_r));

        let edge_l = compile_wildcard("?空", &g);
        assert!(edge_l.needs_confirm);
        assert!(confirm_wildcard("有空", &edge_l));
        assert!(!confirm_wildcard("空有", &edge_l));

        let double_q = compile_wildcard("a?b?c", &g);
        assert_eq!(double_q.total_chars, 5);
        assert!(!double_q.needs_confirm);
        assert!(confirm_wildcard("xxa1b2cyy", &double_q));
        assert!(!confirm_wildcard("xxab2cyy", &double_q));

        let empty = compile_wildcard("?", &g);
        assert!(!confirm_wildcard("空", &empty));
    }

    #[test]
    fn phrase_offset_query_matches_exact_gap_only() {
        let g = GaijiMap::default();
        let (index, fields) = create_ram_index().expect("ram");
        let mut writer = index.writer(15_000_000).expect("writer");
        let mk = |id: &str, text: &str| IndexableLine {
            line: ParsedLine {
                line_id: id.into(),
                work_id: "T0001".into(),
                juan: 1,
                text_raw: text.into(),
                lb_n: id.into(),
            },
            title: "t".into(),
            author: "a".into(),
            citation: "c".into(),
            cbeta_tag: "2026R2".into(),
        };
        add_lines(
            &mut writer,
            &fields,
            &[
                mk("L1", "身如蓮華色"),
                mk("L2", "身如青蓮色"),
                mk("L3", "蓮色"),
                mk("L4", "蓮甲乙色"),
            ],
            &g,
        )
        .expect("add");
        writer.commit().expect("commit");

        let reader = index.reader().expect("reader");
        let searcher = reader.searcher();
        let pat = compile_wildcard("莲?色", &g);
        let q = build_wildcard_query(&pat, &fields);
        let top = searcher
            .search(&*q, &TopDocs::with_limit(10).order_by_score())
            .expect("search");
        assert_eq!(top.len(), 1);
        let doc: tantivy::TantivyDocument = searcher.doc(top[0].1).expect("doc");
        let lid = doc
            .get_first(fields.line_id)
            .and_then(|v| v.as_str())
            .unwrap_or("");
        assert_eq!(lid, "L1");
    }
}
