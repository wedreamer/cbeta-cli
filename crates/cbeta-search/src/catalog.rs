//! In-memory catalog cache and filter pushdown resolver.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;

use cbeta_core::{CatalogEntry, Filters};
use cbeta_parse::{normalize_for_search, GaijiMap};
use serde::Deserialize;

fn empty_if_null<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(|v| v.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
struct RawCatalogRow {
    work_id: String,
    canon: String,
    #[serde(default)]
    #[allow(dead_code)]
    path: String,
    #[serde(default, deserialize_with = "empty_if_null")]
    title: String,
    #[serde(default, deserialize_with = "empty_if_null")]
    author: String,
    #[serde(default, deserialize_with = "empty_if_null")]
    dynasty: String,
    #[serde(default, deserialize_with = "empty_if_null")]
    category: String,
    #[serde(default, deserialize_with = "empty_if_null")]
    work_type: String,
}

/// One catalog record with pre-normalized keys for script-agnostic matching.
#[derive(Debug, Clone)]
struct CatalogRecord {
    work_id: String,
    canon: String,
    title: String,
    author: String,
    dynasty: String,
    category: String,
    work_type: String,
    title_norm: String,
    author_norm: String,
    dynasty_norm: String,
    category_norm: String,
}

/// Resolution result for pushing catalog-level filters into Tantivy queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkFilter {
    /// No catalog-level restriction is active.
    All,
    /// Filters matched zero works; search can short-circuit immediately.
    Empty,
    /// Restrict search to these exact `work_id`s.
    Works(Vec<String>),
}

/// Preloaded `catalog.jsonl` index with normalized substring fields.
#[derive(Debug, Clone)]
pub struct CatalogIndex {
    records: Vec<CatalogRecord>,
}

impl CatalogIndex {
    /// Load `{artifact_dir}/catalog.jsonl` if present and valid.
    pub fn load_from_artifact(artifact_dir: &Path) -> Option<Self> {
        let path = artifact_dir.join("catalog.jsonl");
        if !path.is_file() {
            return None;
        }
        Self::load_from_jsonl(&path).ok()
    }

    /// Load catalog rows from a `catalog.jsonl` file.
    pub fn load_from_jsonl(path: &Path) -> std::result::Result<Self, String> {
        let f = fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let gaiji = GaijiMap::default();
        let mut records = Vec::new();
        for (i, line) in BufReader::new(f).lines().enumerate() {
            let line = line.map_err(|e| format!("read {}: {e}", path.display()))?;
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            let row: RawCatalogRow = serde_json::from_str(t)
                .map_err(|e| format!("catalog.jsonl line {}: {e}", i + 1))?;
            let title_norm = normalize_for_search(&row.title, &gaiji);
            let author_norm = normalize_for_search(&row.author, &gaiji);
            let dynasty_norm = normalize_for_search(&row.dynasty, &gaiji);
            let category_norm = normalize_for_search(&row.category, &gaiji);
            records.push(CatalogRecord {
                work_id: row.work_id,
                canon: row.canon,
                title: row.title,
                author: row.author,
                dynasty: row.dynasty,
                category: row.category,
                work_type: row.work_type,
                title_norm,
                author_norm,
                dynasty_norm,
                category_norm,
            });
        }
        Ok(Self { records })
    }

    /// Number of works loaded in this catalog.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Returns `true` when the catalog contains no works.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Return matching [`CatalogEntry`] rows for the given filters.
    pub fn filter_entries(
        &self,
        filters: &Filters,
        cbeta_tag: &str,
        scope_hash: &str,
    ) -> Vec<CatalogEntry> {
        let needles = FilterNeedles::from_filters(filters);
        let mut out = Vec::new();
        for r in &self.records {
            if !r.matches(filters, &needles) {
                continue;
            }
            out.push(CatalogEntry {
                work_id: r.work_id.clone(),
                title: r.title.clone(),
                author: r.author.clone(),
                dynasty: r.dynasty.clone(),
                category: r.category.clone(),
                work_type: r.work_type.clone(),
                cbeta_tag: cbeta_tag.to_string(),
                scope_hash: scope_hash.to_string(),
            });
        }
        out
    }

    /// Resolve catalog-level filters (`canon`/`type`/`author`/`title`/`category`/`dynasty`/`work`)
    /// into an exact set of `work_id`s for Tantivy query pushdown.
    pub fn resolve_work_ids(&self, filters: &Filters) -> WorkFilter {
        let has_catalog_axes = !filters.canons.is_empty()
            || !filters.authors.is_empty()
            || !filters.titles.is_empty()
            || !filters.types.is_empty()
            || !filters.categories.is_empty()
            || !filters.dynasties.is_empty();

        if !has_catalog_axes {
            if filters.works.is_empty() {
                return WorkFilter::All;
            }
            return WorkFilter::Works(filters.works.clone());
        }

        let needles = FilterNeedles::from_filters(filters);
        let works: Vec<String> = self
            .records
            .iter()
            .filter(|r| r.matches(filters, &needles))
            .map(|r| r.work_id.clone())
            .collect();

        if works.is_empty() {
            WorkFilter::Empty
        } else {
            WorkFilter::Works(works)
        }
    }
}

struct FilterNeedles {
    authors: Vec<String>,
    titles: Vec<String>,
    categories: Vec<String>,
    dynasties: Vec<String>,
}

impl FilterNeedles {
    fn from_filters(filters: &Filters) -> Self {
        let gaiji = GaijiMap::default();
        let norm_vec = |items: &[String]| -> Vec<String> {
            items
                .iter()
                .map(|s| normalize_for_search(s, &gaiji))
                .collect()
        };
        Self {
            authors: norm_vec(&filters.authors),
            titles: norm_vec(&filters.titles),
            categories: norm_vec(&filters.categories),
            dynasties: norm_vec(&filters.dynasties),
        }
    }
}

fn contains_any_norm(raw_val: &str, norm_val: &str, raw_q: &[String], norm_q: &[String]) -> bool {
    raw_q.iter().zip(norm_q.iter()).any(|(rq, nq)| {
        if nq.is_empty() {
            raw_val.contains(rq.as_str())
        } else {
            norm_val.contains(nq.as_str()) || raw_val.contains(rq.as_str())
        }
    })
}

impl CatalogRecord {
    fn matches(&self, filters: &Filters, needles: &FilterNeedles) -> bool {
        if !filters.works.is_empty() && !filters.works.iter().any(|w| w == &self.work_id) {
            return false;
        }
        if !filters.canons.is_empty() && !filters.canons.iter().any(|c| c == &self.canon) {
            return false;
        }
        if !filters.types.is_empty() && !filters.types.iter().any(|t| t == &self.work_type) {
            return false;
        }
        if !filters.authors.is_empty()
            && !contains_any_norm(
                &self.author,
                &self.author_norm,
                &filters.authors,
                &needles.authors,
            )
        {
            return false;
        }
        if !filters.titles.is_empty()
            && !contains_any_norm(
                &self.title,
                &self.title_norm,
                &filters.titles,
                &needles.titles,
            )
        {
            return false;
        }
        if !filters.categories.is_empty()
            && !contains_any_norm(
                &self.category,
                &self.category_norm,
                &filters.categories,
                &needles.categories,
            )
        {
            return false;
        }
        if !filters.dynasties.is_empty()
            && !contains_any_norm(
                &self.dynasty,
                &self.dynasty_norm,
                &filters.dynasties,
                &needles.dynasties,
            )
        {
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn sample_jsonl() -> String {
        [
            r#"{"work_id":"T1585","canon":"T","path":"T/T31/T31n1585.xml","title":"成唯識論","author":"護法等造,玄奘譯","dynasty":"唐","category":"瑜伽部類","work_type":"lun"}"#,
            r#"{"work_id":"T0235","canon":"T","path":"T/T08/T08n0235.xml","title":"金剛般若波羅蜜經","author":"鳩摩羅什","dynasty":"後秦","category":"般若部類","work_type":"jing"}"#,
            r#"{"work_id":"T0004","canon":"T","path":"T/T01/T01n0004.xml","title":"七佛父母姓字經","author":null,"dynasty":null,"category":"阿含部類","work_type":"jing"}"#,
        ]
        .join("\n")
    }

    fn write_temp_catalog(prefix: &str, content: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cbeta-cat-{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).expect("mkdir");
        let mut f = fs::File::create(dir.join("catalog.jsonl")).expect("create");
        f.write_all(content.as_bytes()).expect("write");
        dir
    }

    #[test]
    fn simplified_title_and_author_match_traditional_catalog() {
        let dir = write_temp_catalog("simp", &sample_jsonl());
        let idx = CatalogIndex::load_from_artifact(&dir).expect("loaded");
        assert_eq!(idx.len(), 3);
        assert!(!idx.is_empty());

        let f_title = Filters {
            titles: vec!["成唯识".into()],
            ..Filters::default()
        };
        let entries = idx.filter_entries(&f_title, "2026R2", "hash");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].work_id, "T1585");

        let f_author = Filters {
            authors: vec!["鸠摩罗什".into()],
            ..Filters::default()
        };
        assert_eq!(
            idx.resolve_work_ids(&f_author),
            WorkFilter::Works(vec!["T0235".into()])
        );

        let f_cat_dyn = Filters {
            categories: vec!["阿含".into()],
            dynasties: vec!["后秦".into()],
            ..Filters::default()
        };
        assert_eq!(idx.resolve_work_ids(&f_cat_dyn), WorkFilter::Empty);

        let f_dyn = Filters {
            dynasties: vec!["后秦".into()],
            ..Filters::default()
        };
        assert_eq!(
            idx.resolve_work_ids(&f_dyn),
            WorkFilter::Works(vec!["T0235".into()])
        );

        let f_lun = Filters {
            types: vec!["lun".into()],
            ..Filters::default()
        };
        assert_eq!(
            idx.resolve_work_ids(&f_lun),
            WorkFilter::Works(vec!["T1585".into()])
        );

        assert_eq!(idx.resolve_work_ids(&Filters::default()), WorkFilter::All);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_catalog_returns_none_and_works_only_passes_through() {
        let dir = write_temp_catalog("empty", "");
        let idx = CatalogIndex::load_from_artifact(&dir).expect("empty");
        assert!(idx.is_empty());
        let f_works = Filters {
            works: vec!["T9999".into()],
            ..Filters::default()
        };
        assert_eq!(
            idx.resolve_work_ids(&f_works),
            WorkFilter::Works(vec!["T9999".into()])
        );
        let missing_dir = dir.join("missing");
        assert!(CatalogIndex::load_from_artifact(&missing_dir).is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
