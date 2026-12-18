//! Content-addressed file tracking that feeds real changes into a [`DiceEngine`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::engine::{DiceEngine, DiceError, DiceKey, hash_bytes};

/// Tracks files by BLAKE3 content digest. mtime-only changes (`touch`) are ignored.
pub struct FileTracker {
    engine: DiceEngine,
    digests: BTreeMap<PathBuf, String>,
}

impl FileTracker {
    pub fn new(engine: DiceEngine) -> Self {
        Self {
            engine,
            digests: BTreeMap::new(),
        }
    }

    /// Start tracking `path`, loading its content into the engine.
    pub fn track(&mut self, path: impl AsRef<Path>) -> Result<DiceKey, DiceError> {
        let path = path.as_ref().to_path_buf();
        let bytes = read(&path)?;
        self.digests.insert(path.clone(), hash_bytes(&bytes));
        let key = DiceKey::FileContent(path);
        self.engine.commit_changes(vec![(key.clone(), bytes)]);
        Ok(key)
    }

    /// Stop tracking `path` (its engine node is left in place).
    pub fn untrack(&mut self, path: &Path) -> bool {
        self.digests.remove(path).is_some()
    }

    /// Currently tracked paths.
    pub fn tracked(&self) -> impl Iterator<Item = &PathBuf> {
        self.digests.keys()
    }

    /// Recompute digests on disk; commit only files whose content truly changed.
    /// Returns the exact invalidated keys (empty for a no-op `touch`).
    pub fn refresh(&mut self) -> Result<Vec<DiceKey>, DiceError> {
        let mut updates = Vec::new();
        for (path, old) in &self.digests {
            let bytes = read(path)?;
            let hash = hash_bytes(&bytes);
            if hash != *old {
                updates.push((path.clone(), hash, bytes));
            }
        }
        let mut batch = Vec::with_capacity(updates.len());
        for (path, hash, bytes) in updates {
            self.digests.insert(path.clone(), hash);
            batch.push((DiceKey::FileContent(path), bytes));
        }
        Ok(self.engine.commit_changes(batch).changed)
    }
}

fn read(path: &Path) -> Result<Vec<u8>, DiceError> {
    std::fs::read(path).map_err(|e| DiceError::Io(format!("{}: {e}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[tokio::test]
    async fn touch_is_noop_real_edit_invalidates_exact_key() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        std::fs::write(&a, "alpha").unwrap();
        std::fs::write(&b, "beta").unwrap();

        let engine = DiceEngine::new();
        let mut tracker = FileTracker::new(engine.clone());
        let ka = tracker.track(&a).unwrap();
        let kb = tracker.track(&b).unwrap();
        assert_eq!(tracker.tracked().count(), 2);
        let epoch0 = engine.epoch();

        let node = DiceKey::EvalNode("len-a".into());
        let runs = Arc::new(AtomicU64::new(0));
        let (r, ka2) = (runs.clone(), ka.clone());
        engine.register_compute(&node, move |ctx| {
            let (r, ka2) = (r.clone(), ka2.clone());
            async move {
                r.fetch_add(1, Ordering::SeqCst);
                Ok(ctx.eval(&ka2).await?.len().to_string().into_bytes())
            }
        });
        assert_eq!(engine.eval(&node).await.unwrap().as_slice(), b"5");

        // touch: rewrite identical content (new mtime).
        std::fs::write(&a, "alpha").unwrap();
        assert!(tracker.refresh().unwrap().is_empty(), "touch must invalidate nothing");
        assert_eq!(engine.epoch(), epoch0);
        engine.eval(&node).await.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // real edit of a only.
        std::fs::write(&a, "alpha!!").unwrap();
        assert_eq!(tracker.refresh().unwrap(), vec![ka]);
        assert_eq!(engine.epoch(), epoch0 + 1);
        assert_eq!(engine.eval(&node).await.unwrap().as_slice(), b"7");
        assert_eq!(runs.load(Ordering::SeqCst), 2);

        // b unchanged and untouched keys stay put.
        assert!(tracker.refresh().unwrap().is_empty());
        assert_eq!(engine.snapshot(&kb).unwrap().changed_at_epoch, epoch0);
    }

    #[test]
    fn missing_file_errors() {
        let mut t = FileTracker::new(DiceEngine::new());
        assert!(matches!(t.track("/definitely/not/here"), Err(DiceError::Io(_))));
    }

    #[test]
    fn deleted_file_fails_refresh_closed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x");
        std::fs::write(&p, "1").unwrap();
        let mut t = FileTracker::new(DiceEngine::new());
        t.track(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert!(matches!(t.refresh(), Err(DiceError::Io(_))));
        assert!(t.untrack(&p));
        assert!(t.refresh().unwrap().is_empty());
    }
}
