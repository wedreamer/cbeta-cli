//! Open the active on-disk Tantivy artifact.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cbeta_core::IndexInfo;
use cbeta_index::{build_line_schema, register_tokenizers, LineSchema};
use serde::Deserialize;
use tantivy::directory::MmapDirectory;
use tantivy::{Index, IndexReader, ReloadPolicy};

use crate::catalog::CatalogIndex;
use crate::error::{Error, Result};

/// Resolve `{root}/CURRENT` (or the sole artifact dir) to an absolute path.
pub fn active_artifact(root: &Path) -> Result<PathBuf> {
    let current = root.join("CURRENT");
    if current.is_file() {
        let name = fs::read_to_string(&current)?;
        let name = name.trim();
        if cbeta_index::require_path_segment(name).is_ok() {
            let p = root.join(name);
            if p.is_dir() {
                return Ok(p);
            }
        }
    }
    // Fallback: exactly one `{tag}-{hash}` child directory.
    if root.is_dir() {
        let mut dirs = Vec::new();
        for ent in fs::read_dir(root)? {
            let ent = ent?;
            if ent.file_type()?.is_dir() {
                let name = ent.file_name().to_string_lossy().into_owned();
                if name.contains('-') && !name.ends_with(".tmp") {
                    dirs.push(ent.path());
                }
            }
        }
        if dirs.len() == 1 {
            return Ok(dirs.remove(0));
        }
    }
    Err(Error::NoIndex(root.display().to_string()))
}

/// Open mmap index + register CJK tokenizer; return field handles.
pub fn open_search_index(root: &Path) -> Result<(Index, LineSchema, PathBuf)> {
    let art = active_artifact(root)?;
    let dir = MmapDirectory::open(&art)?;
    let index = Index::open(dir)?;
    register_tokenizers(&index);
    let fields = fields_from_index(&index)?;
    Ok((index, fields, art))
}

/// Build a manual-reload reader (avoids background file-watcher threads on immutable artifacts).
pub(crate) fn manual_reader(index: &Index) -> Result<IndexReader> {
    Ok(index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?)
}

/// Shared open index + reloading reader for multi-request serve / MCP paths.
///
/// WHY: opening mmap once avoids per-request open cost and lets concurrent
/// searches share one reader without a Mutex.
pub struct OpenIndex {
    _index: Index,
    /// Reloading reader (clone is cheap; concurrent searchers are safe).
    pub reader: tantivy::IndexReader,
    /// Field handles for the open schema.
    pub fields: LineSchema,
    /// Index root that was opened (`CBETA_INDEX`).
    pub root: PathBuf,
    /// Active artifact directory under `root`.
    pub artifact: PathBuf,
    /// Preloaded catalog sidecar for O(1) metadata queries and filter pushdown.
    pub catalog: Option<Arc<CatalogIndex>>,
    /// Cached index metadata loaded once from `cbeta-meta.json` / `MANIFEST.json`.
    pub meta: Option<IndexInfo>,
}

impl std::fmt::Debug for OpenIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenIndex")
            .field("root", &self.root)
            .field("artifact", &self.artifact)
            .finish_non_exhaustive()
    }
}

impl OpenIndex {
    /// Open the active artifact under `root` once.
    pub fn open(root: &Path) -> Result<Self> {
        let (index, fields, artifact) = open_search_index(root)?;
        let reader = manual_reader(&index)?;
        let catalog = CatalogIndex::load_from_artifact(&artifact).map(Arc::new);
        let meta = load_artifact_meta(&artifact);
        Ok(Self {
            _index: index,
            reader,
            fields,
            root: root.to_path_buf(),
            artifact,
            catalog,
            meta,
        })
    }
}

#[derive(Deserialize)]
struct ManifestFallback {
    cbeta_tag: String,
    scope: String,
    scope_hash: String,
    #[serde(default)]
    work_count: u64,
}

fn load_artifact_meta(artifact: &Path) -> Option<IndexInfo> {
    let meta_path = artifact.join("cbeta-meta.json");
    if meta_path.is_file() {
        if let Ok(raw) = fs::read_to_string(&meta_path) {
            if let Ok(mut info) = serde_json::from_str::<IndexInfo>(&raw) {
                info.index_path = artifact.display().to_string();
                return Some(info);
            }
        }
    }
    let man_path = artifact.join("MANIFEST.json");
    if man_path.is_file() {
        if let Ok(raw) = fs::read_to_string(&man_path) {
            if let Ok(m) = serde_json::from_str::<ManifestFallback>(&raw) {
                return Some(IndexInfo {
                    cbeta_tag: m.cbeta_tag.clone(),
                    scope: m.scope,
                    artifact_id: format!("{}+{}", m.cbeta_tag, m.scope_hash),
                    work_count: m.work_count,
                    index_path: artifact.display().to_string(),
                });
            }
        }
    }
    None
}

fn fields_from_index(index: &Index) -> Result<LineSchema> {
    let schema = index.schema();
    let get = |name: &str| {
        schema
            .get_field(name)
            .map_err(|_| Error::Schema(format!("missing field `{name}`")))
    };
    // Keep a full schema object for callers that need it; field ids match the open index.
    let _built = build_line_schema();
    Ok(LineSchema {
        schema: schema.clone(),
        line_id: get("line_id")?,
        work_id: get("work_id")?,
        title: get("title")?,
        author: get("author")?,
        cbeta_tag: get("cbeta_tag")?,
        juan: get("juan")?,
        text_raw: get("text_raw")?,
        text_norm: get("text_norm")?,
        norm_hash: get("norm_hash")?,
        citation: get("citation")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cbeta_index::{write_artifact, IndexableLine};
    use cbeta_parse::{GaijiMap, ParsedLine};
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
            title: "t".into(),
            author: "a".into(),
            citation: "c".into(),
            cbeta_tag: "2026R2".into(),
        }]
    }

    fn temp_root() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "cbeta-open-{}-{}",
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
    fn active_artifact_current_and_single_dir_fallback() {
        let root = temp_root();
        assert!(matches!(active_artifact(&root), Err(Error::NoIndex(_))));

        let art = write_artifact(&root, "2026R2", "h1", &sample(), &GaijiMap::default()).unwrap();
        let got = active_artifact(&root).unwrap();
        assert_eq!(got, art);

        fs::write(root.join("CURRENT"), "\n").unwrap();
        let got2 = active_artifact(&root).unwrap();
        assert_eq!(got2, art);

        fs::write(root.join("CURRENT"), "2026R2-h1\n").unwrap();
        assert_eq!(active_artifact(&root).unwrap(), art);

        fs::write(root.join("CURRENT"), "missing-name\n").unwrap();
        assert_eq!(active_artifact(&root).unwrap(), art);

        let _ = write_artifact(&root, "2026R2", "h2", &sample(), &GaijiMap::default());
        fs::write(root.join("CURRENT"), "nope\n").unwrap();
        assert!(matches!(active_artifact(&root), Err(Error::NoIndex(_))));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn open_search_index_ok() {
        let root = temp_root();
        let _ = write_artifact(&root, "2026R2", "hx", &sample(), &GaijiMap::default()).unwrap();
        fs::write(root.join("CURRENT"), "2026R2-hx\n").unwrap();
        let (idx, fields, art) = open_search_index(&root).unwrap();
        assert!(art.ends_with("2026R2-hx"));
        let _ = idx;
        let _ = fields;
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn open_index_debug_shows_paths() {
        let root = temp_root();
        let _ = write_artifact(&root, "2026R2", "dbg", &sample(), &GaijiMap::default()).unwrap();
        fs::write(root.join("CURRENT"), "2026R2-dbg\n").unwrap();
        let open = OpenIndex::open(&root).unwrap();
        let s = format!("{open:?}");
        assert!(s.contains("OpenIndex"));
        assert!(s.contains("root") || s.contains("artifact"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_artifact_meta_manifest_fallback_and_corrupt_meta() {
        let root = temp_root();
        let art = write_artifact(&root, "2026R2", "meta", &sample(), &GaijiMap::default()).unwrap();
        fs::write(root.join("CURRENT"), "2026R2-meta\n").unwrap();

        fs::write(art.join("cbeta-meta.json"), "{bad-json").unwrap();
        fs::write(
            art.join("MANIFEST.json"),
            r#"{"cbeta_tag":"2026R2","scope":"taisho","scope_hash":"abcd1234","work_count":2}"#,
        )
        .unwrap();
        let open = OpenIndex::open(&root).unwrap();
        let meta = open.meta.as_ref().expect("manifest fallback meta");
        assert_eq!(meta.artifact_id, "2026R2+abcd1234");
        assert_eq!(meta.work_count, 2);

        let _ = fs::remove_file(art.join("MANIFEST.json"));
        let _ = fs::remove_file(art.join("cbeta-meta.json"));
        let open2 = OpenIndex::open(&root).unwrap();
        assert!(open2.meta.is_none());

        let _ = fs::remove_dir_all(&root);
    }
}
