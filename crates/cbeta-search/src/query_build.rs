//! Build Tantivy queries from [`cbeta_core::ParsedQuery`].

use cbeta_core::ParsedQuery;
use cbeta_index::LineSchema;
use cbeta_parse::{normalize_query, GaijiMap};
use tantivy::query::{
    BooleanQuery, ConstScoreQuery, Occur, PhraseQuery, Query, TermQuery, TermSetQuery,
};
use tantivy::schema::{IndexRecordOption, Term};

use crate::error::Result;
use crate::wildcard::{build_wildcard_query, compile_wildcard};

/// Build a Tantivy query. near/before = Boolean AND of 2-grams; char-span confirm lives in `span`.
pub fn build_query(
    parsed: &ParsedQuery,
    fields: &LineSchema,
    gaiji: &GaijiMap,
) -> Result<Box<dyn Query>> {
    if parsed.mode == "wildcard" {
        let raw_pat = parsed
            .terms
            .first()
            .map(String::as_str)
            .unwrap_or(&parsed.raw);
        let pat = compile_wildcard(raw_pat, gaiji);
        let wq = build_wildcard_query(&pat, fields);
        let excluded: Vec<String> = parsed
            .excluded
            .iter()
            .map(|t| normalize_query(t, gaiji))
            .filter(|t| !t.is_empty())
            .collect();
        return if excluded.is_empty() {
            Ok(wq)
        } else {
            Ok(boolean_with_excluded(
                vec![wq],
                Occur::Must,
                &excluded,
                fields,
            ))
        };
    }

    let norms: Vec<String> = parsed
        .terms
        .iter()
        .map(|t| normalize_query(t, gaiji))
        .filter(|t| !t.is_empty())
        .collect();
    let excluded: Vec<String> = parsed
        .excluded
        .iter()
        .map(|t| normalize_query(t, gaiji))
        .filter(|t| !t.is_empty())
        .collect();
    if norms.is_empty() {
        let raw = normalize_query(&parsed.raw, gaiji);
        return Ok(term_or_phrase(&raw, fields));
    }
    match parsed.mode.as_str() {
        "keyword" => {
            if norms.len() == 1 && excluded.is_empty() {
                Ok(term_or_phrase(&norms[0], fields))
            } else {
                Ok(boolean_with_excluded(
                    norms.iter().map(|t| term_or_phrase(t, fields)).collect(),
                    Occur::Must,
                    &excluded,
                    fields,
                ))
            }
        }
        "phrase" => {
            let joined = norms.concat();
            if excluded.is_empty() {
                Ok(term_or_phrase(&joined, fields))
            } else {
                Ok(boolean_with_excluded(
                    vec![term_or_phrase(&joined, fields)],
                    Occur::Must,
                    &excluded,
                    fields,
                ))
            }
        }
        "near" | "before" => {
            // Recall: Boolean AND of each term's consecutive char 2-grams
            // (1-char → unigram). Char-span confirm lives in `span`.
            let positives: Vec<Box<dyn Query>> =
                norms.iter().map(|t| term_char_ngrams(t, fields)).collect();
            Ok(boolean_with_excluded(
                positives,
                Occur::Must,
                &excluded,
                fields,
            ))
        }
        "boolean" => {
            let occur = match parsed.bool_op.as_deref() {
                Some("or") => Occur::Should,
                _ => Occur::Must,
            };
            let positives: Vec<Box<dyn Query>> =
                norms.iter().map(|t| term_or_phrase(t, fields)).collect();
            Ok(boolean_with_excluded(positives, occur, &excluded, fields))
        }
        _ => Ok(term_or_phrase(&norms[0], fields)),
    }
}

/// Push `work_id` and `juan` filters into Tantivy using zero-score Must clauses
/// so filter matching happens before TopDocs cut without altering BM25 scores.
pub(crate) fn wrap_with_filters(
    base: Box<dyn Query>,
    fields: &LineSchema,
    work_ids: Option<&[String]>,
    juans: &[u32],
) -> Box<dyn Query> {
    let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::with_capacity(3);
    let mut has_filter = false;

    if let Some(works) = work_ids {
        if !works.is_empty() {
            has_filter = true;
            let q: Box<dyn Query> = if works.len() == 1 {
                Box::new(TermQuery::new(
                    Term::from_field_text(fields.work_id, &works[0]),
                    IndexRecordOption::Basic,
                ))
            } else {
                let terms = works
                    .iter()
                    .map(|w| Term::from_field_text(fields.work_id, w));
                Box::new(TermSetQuery::new(terms))
            };
            clauses.push((Occur::Must, Box::new(ConstScoreQuery::new(q, 0.0))));
        }
    }

    if !juans.is_empty() {
        has_filter = true;
        let q: Box<dyn Query> = if juans.len() == 1 {
            Box::new(TermQuery::new(
                Term::from_field_u64(fields.juan, u64::from(juans[0])),
                IndexRecordOption::Basic,
            ))
        } else {
            let terms = juans
                .iter()
                .map(|j| Term::from_field_u64(fields.juan, u64::from(*j)));
            Box::new(TermSetQuery::new(terms))
        };
        clauses.push((Occur::Must, Box::new(ConstScoreQuery::new(q, 0.0))));
    }

    if !has_filter {
        return base;
    }
    clauses.insert(0, (Occur::Must, base));
    Box::new(BooleanQuery::new(clauses))
}

fn boolean_with_excluded(
    positives: Vec<Box<dyn Query>>,
    positive_occur: Occur,
    excluded: &[String],
    fields: &LineSchema,
) -> Box<dyn Query> {
    let mut clauses: Vec<(Occur, Box<dyn Query>)> =
        positives.into_iter().map(|q| (positive_occur, q)).collect();
    for t in excluded {
        clauses.push((Occur::MustNot, term_or_phrase(t, fields)));
    }
    if clauses.len() == 1 && matches!(clauses[0].0, Occur::Must | Occur::Should) {
        let (_, q) = clauses.remove(0);
        return q;
    }
    Box::new(BooleanQuery::new(clauses))
}

/// Build an exact unigram or consecutive unigram phrase query for `norm`.
pub(crate) fn term_or_phrase(norm: &str, fields: &LineSchema) -> Box<dyn Query> {
    let chars: Vec<char> = norm.chars().collect();
    if chars.is_empty() {
        let term = Term::from_field_text(fields.text_norm, "");
        return Box::new(TermQuery::new(term, IndexRecordOption::Basic));
    }
    if chars.len() == 1 {
        let s: String = chars.iter().collect();
        let term = Term::from_field_text(fields.text_norm, &s);
        return Box::new(TermQuery::new(
            term,
            IndexRecordOption::WithFreqsAndPositions,
        ));
    }
    // Phrase of successive unigrams — tokenizer positions are char indices 0..n-1.
    let terms: Vec<Term> = chars
        .iter()
        .map(|c| {
            let mut s = String::new();
            s.push(*c);
            Term::from_field_text(fields.text_norm, &s)
        })
        .collect();
    Box::new(PhraseQuery::new(terms))
}

/// Near/before recall for one normalized term: consecutive char 2-gram AND.
///
/// Single-char terms stay a unigram [`TermQuery`]. Multi-char terms do **not**
/// use PhraseQuery slop — each adjacent 2-gram is a Must TermQuery (tokenizer
/// already indexes 2-grams on `text_norm`).
fn term_char_ngrams(norm: &str, fields: &LineSchema) -> Box<dyn Query> {
    let chars: Vec<char> = norm.chars().collect();
    if chars.is_empty() {
        let term = Term::from_field_text(fields.text_norm, "");
        return Box::new(TermQuery::new(term, IndexRecordOption::Basic));
    }
    if chars.len() == 1 {
        let s: String = chars.iter().collect();
        let term = Term::from_field_text(fields.text_norm, &s);
        return Box::new(TermQuery::new(
            term,
            IndexRecordOption::WithFreqsAndPositions,
        ));
    }
    let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::with_capacity(chars.len() - 1);
    for i in 0..chars.len() - 1 {
        let bigram: String = chars[i..i + 2].iter().collect();
        let term = Term::from_field_text(fields.text_norm, &bigram);
        clauses.push((
            Occur::Must,
            Box::new(TermQuery::new(
                term,
                IndexRecordOption::WithFreqsAndPositions,
            )),
        ));
    }
    if clauses.len() == 1 {
        let (_, q) = clauses.remove(0);
        return q;
    }
    Box::new(BooleanQuery::new(clauses))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cbeta_core::ParsedQuery;
    use cbeta_index::build_line_schema;
    use cbeta_parse::GaijiMap;

    fn fields() -> cbeta_index::LineSchema {
        build_line_schema()
    }

    fn pq(
        raw: &str,
        mode: &str,
        terms: Vec<&str>,
        within_chars: Option<u32>,
        wildcard: Option<bool>,
    ) -> ParsedQuery {
        ParsedQuery {
            raw: raw.into(),
            mode: mode.into(),
            terms: terms.into_iter().map(str::to_string).collect(),
            within_chars,
            wildcard,
            ordered: None,
            bool_op: None,
            excluded: Vec::new(),
        }
    }

    #[test]
    fn empty_norms_falls_back_to_raw() {
        let mut q = pq("空", "keyword", vec![""], None, None);
        q.terms = vec![String::new()];
        let built = build_query(&q, &fields(), &GaijiMap::default()).unwrap();
        let _ = built;
    }

    #[test]
    fn near_and_before_build_boolean_and() {
        for mode in ["near", "before"] {
            let q = pq("a+b", mode, vec!["空", "性"], Some(30), None);
            let built = build_query(&q, &fields(), &GaijiMap::default()).unwrap();
            let _ = built;
        }
        let q = pq("真如+缘起", "near", vec!["真如", "缘起"], Some(16), None);
        let _ = build_query(&q, &fields(), &GaijiMap::default()).unwrap();
        let _ = term_char_ngrams("空", &fields());
        let _ = term_char_ngrams("空性缘", &fields());
    }

    #[test]
    fn unknown_mode_uses_first_term() {
        let q = pq("x", "fuzzy", vec!["空性"], None, None);
        let _ = build_query(&q, &fields(), &GaijiMap::default()).unwrap();
    }

    #[test]
    fn term_or_phrase_empty_and_single_char() {
        let f = fields();
        let _ = term_or_phrase("", &f);
        let _ = term_or_phrase("空", &f);
        let _ = term_or_phrase("空性", &f);
    }

    #[test]
    fn keyword_mode_phrase() {
        let q = pq("真性有為空", "keyword", vec!["真性有為空"], None, None);
        let _ = build_query(&q, &fields(), &GaijiMap::default()).unwrap();
    }

    #[test]
    fn phrase_mode_uses_term_or_phrase() {
        let q = pq("缘生故如幻", "phrase", vec!["缘生故如幻"], None, None);
        let _ = build_query(&q, &fields(), &GaijiMap::default()).unwrap();
    }

    #[test]
    fn boolean_or_builds() {
        let mut q = pq("a,b", "boolean", vec!["空", "性"], None, None);
        q.bool_op = Some("or".into());
        let _ = build_query(&q, &fields(), &GaijiMap::default()).unwrap();
    }

    #[test]
    fn excluded_terms_build_must_not() {
        let mut q = pq("空-外", "keyword", vec!["空"], None, None);
        q.excluded = vec!["外".into()];
        let _ = build_query(&q, &fields(), &GaijiMap::default()).unwrap();

        let mut kw_multi = pq("般若 波罗蜜", "keyword", vec!["般若", "波罗蜜"], None, None);
        let _ = build_query(&kw_multi, &fields(), &GaijiMap::default()).unwrap();
        kw_multi.excluded = vec!["外".into()];
        let _ = build_query(&kw_multi, &fields(), &GaijiMap::default()).unwrap();

        let mut phr = pq("真性有為", "phrase", vec!["真性", "有為"], None, None);
        let _ = build_query(&phr, &fields(), &GaijiMap::default()).unwrap();
        phr.excluded = vec!["外".into()];
        let _ = build_query(&phr, &fields(), &GaijiMap::default()).unwrap();

        let mut wc = pq("莲?色", "wildcard", vec!["莲?色"], None, Some(true));
        let _ = build_query(&wc, &fields(), &GaijiMap::default()).unwrap();
        wc.excluded = vec!["青".into()];
        let _ = build_query(&wc, &fields(), &GaijiMap::default()).unwrap();

        let f = fields();
        let base = term_or_phrase("空", &f);
        let _ = wrap_with_filters(base, &f, Some(&["T0235".into()]), &[1]);
        let base2 = term_or_phrase("空", &f);
        let _ = wrap_with_filters(base2, &f, Some(&["T0235".into(), "T1578".into()]), &[1, 2]);
        let base3 = term_or_phrase("空", &f);
        let _ = wrap_with_filters(base3, &f, None, &[]);
    }
}
