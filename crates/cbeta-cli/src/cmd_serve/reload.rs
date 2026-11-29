//! Fail-safe hot-reloading index holder for long-lived `serve` processes.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use cbeta_search::{active_artifact, OpenIndex};

/// Minimum interval between `CURRENT` pointer stat checks on hot paths.
const RELOAD_CHECK_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug)]
struct HolderInner {
    root: Option<PathBuf>,
    current_artifact: Option<PathBuf>,
    last_check: Instant,
    index: Option<Arc<OpenIndex>>,
}

/// Thread-safe shared [`OpenIndex`] holder that checks `CURRENT` at most every 2s.
///
/// Fail-safe contract: if `CURRENT` becomes unreadable or points to a broken/missing
/// artifact, the existing loaded [`OpenIndex`] is retained so in-flight and new
/// queries keep serving instead of failing.
#[derive(Debug, Clone)]
pub struct IndexHolder(Arc<RwLock<HolderInner>>);

impl IndexHolder {
    /// Open initial index under `root` (if present); retries automatically later if absent.
    pub fn from_root(root: Option<PathBuf>) -> Self {
        let mut index = None;
        let mut current_artifact = None;
        if let Some(ref r) = root {
            match OpenIndex::open(r) {
                Ok(opened) => {
                    let art = opened.artifact.clone();
                    index = Some(Arc::new(opened));
                    current_artifact = Some(art);
                }
                Err(e) => {
                    eprintln!("index open deferred (POST /search → 503): {e}");
                }
            }
        } else {
            eprintln!("index root unavailable (POST /search → 503)");
        }
        Self(Arc::new(RwLock::new(HolderInner {
            root,
            current_artifact,
            last_check: Instant::now(),
            index,
        })))
    }

    /// Fixed non-reloading holder (unit tests or pre-opened handle).
    pub fn fixed(index: Option<Arc<OpenIndex>>) -> Self {
        let current_artifact = index.as_ref().map(|i| i.artifact.clone());
        Self(Arc::new(RwLock::new(HolderInner {
            root: None,
            current_artifact,
            last_check: Instant::now(),
            index,
        })))
    }

    /// Return active [`OpenIndex`], checking for `CURRENT` artifact updates every 2s.
    pub fn get(&self) -> Option<Arc<OpenIndex>> {
        if let Ok(guard) = self.0.read() {
            if guard.root.is_none()
                || (guard.index.is_some() && guard.last_check.elapsed() < RELOAD_CHECK_INTERVAL)
            {
                return guard.index.clone();
            }
        }

        let mut guard = match self.0.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(root) = guard.root.clone() else {
            return guard.index.clone();
        };
        if guard.index.is_some() && guard.last_check.elapsed() < RELOAD_CHECK_INTERVAL {
            return guard.index.clone();
        }
        guard.last_check = Instant::now();

        let next_art = match active_artifact(&root) {
            Ok(p) => p,
            Err(e) => {
                if guard.index.is_some() {
                    tracing::warn!(error = %e, "active_artifact missing; keeping previous index");
                }
                return guard.index.clone();
            }
        };

        if guard.current_artifact.as_ref() == Some(&next_art) && guard.index.is_some() {
            return guard.index.clone();
        }

        match OpenIndex::open(&root) {
            Ok(opened) => {
                let art = opened.artifact.clone();
                let arc = Arc::new(opened);
                tracing::info!(artifact = %art.display(), "loaded CBETA index artifact");
                guard.current_artifact = Some(art);
                guard.index = Some(arc.clone());
                Some(arc)
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to open updated index; keeping previous index");
                guard.index.clone()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use cbeta_index::{write_artifact, IndexableLine};
    use cbeta_parse::{GaijiMap, ParsedLine};
    use std::fs;

    fn sample_line(text: &str) -> Vec<IndexableLine> {
        vec![IndexableLine {
            line: ParsedLine {
                line_id: "T30n1578_p0268b21".into(),
                work_id: "T1578".into(),
                juan: 1,
                text_raw: text.into(),
                lb_n: "0268b21".into(),
            },
            title: "大乘掌珍論".into(),
            author: "玄奘".into(),
            citation: "(CBETA 2026.R2, T30, no. 1578, p. 268, b21)".into(),
            cbeta_tag: "2026R2".into(),
        }]
    }

    fn temp_dir(prefix: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "cbeta-reload-{prefix}-{}-{}",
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
    fn holder_recovers_from_empty_and_keeps_valid_on_ghost_swap() {
        let root = temp_dir("swap");
        let holder = IndexHolder::from_root(Some(root.clone()));
        assert!(holder.get().is_none());

        let art1 = write_artifact(
            &root,
            "2026R2",
            "h1",
            &sample_line("初版經文"),
            &GaijiMap::default(),
        )
        .unwrap();
        fs::write(root.join("CURRENT"), "2026R2-h1\n").unwrap();
        let idx1 = holder.get().expect("auto-open after build");
        assert_eq!(idx1.artifact, art1);

        // Corrupt CURRENT + move dir outside root → must keep serving idx1.
        fs::write(root.join("CURRENT"), "ghost-missing\n").unwrap();
        let hidden_parent = temp_dir("hidden");
        let hidden = hidden_parent.join("2026R2-h1");
        fs::rename(&art1, &hidden).unwrap();
        if let Ok(mut g) = holder.0.write() {
            g.last_check = Instant::now() - Duration::from_secs(5);
        }
        let kept = holder.get().expect("must retain previous index");
        assert_eq!(kept.artifact, art1);

        // Publish valid second artifact → reloads seamlessly.
        let art2 = write_artifact(
            &root,
            "2026R2",
            "h2",
            &sample_line("新版經文"),
            &GaijiMap::default(),
        )
        .unwrap();
        fs::write(root.join("CURRENT"), "2026R2-h2\n").unwrap();
        if let Ok(mut g) = holder.0.write() {
            g.last_check = Instant::now() - Duration::from_secs(5);
        }
        let idx2 = holder.get().expect("reloaded art2");
        assert_eq!(idx2.artifact, art2);

        // Cached fast-path within 2s RELOAD_CHECK_INTERVAL + identical CURRENT no-op after >2s.
        assert_eq!(holder.get().unwrap().artifact, art2);
        if let Ok(mut g) = holder.0.write() {
            g.last_check = Instant::now() - Duration::from_secs(5);
        }
        assert_eq!(holder.get().unwrap().artifact, art2);

        // CURRENT pointing to an existing directory with broken/empty Tantivy retains idx2.
        let broken_dir = root.join("broken-art");
        fs::create_dir_all(&broken_dir).unwrap();
        fs::write(root.join("CURRENT"), "broken-art\n").unwrap();
        if let Ok(mut g) = holder.0.write() {
            g.last_check = Instant::now() - Duration::from_secs(5);
        }
        assert_eq!(holder.get().unwrap().artifact, art2);

        assert!(IndexHolder::from_root(None).get().is_none());
        assert!(IndexHolder::fixed(Some(idx2.clone())).get().is_some());
        let _ = fs::remove_dir_all(&hidden_parent);
        let _ = fs::remove_dir_all(&root);
    }
}
