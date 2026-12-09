use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

use crate::graph::{DependencyGraph, SerializedGraph};

pub const CACHE_VERSION: u32 = 4;
const CACHE_DIR: &str = ".scopetest";
const CACHE_FILE: &str = "cache.bin";

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum CacheError {
    #[error("Failed to read cache: {0}")]
    ReadError(String),
    #[error("Failed to write cache: {0}")]
    WriteError(String),
    #[error("Cache version mismatch")]
    VersionMismatch,
    #[error("Cache config mismatch")]
    ConfigMismatch,
    #[error("Cache corrupted")]
    Corrupted,
}

#[derive(Debug, Clone)]
pub struct CacheManager {
    cache_dir: PathBuf,
}

impl CacheManager {
    pub fn new(project_root: &Path) -> Self {
        Self {
            cache_dir: project_root.join(CACHE_DIR),
        }
    }

    fn cache_path(&self) -> PathBuf {
        self.cache_dir.join(CACHE_FILE)
    }

    pub fn load(
        &self,
        expected_config_hash: Option<[u8; 32]>,
    ) -> Result<Option<DependencyGraph>, CacheError> {
        let cache_path = self.cache_path();

        if !cache_path.exists() {
            return Ok(None);
        }

        let data = fs::read(&cache_path).map_err(|e| CacheError::ReadError(e.to_string()))?;

        let serialized: SerializedGraph =
            postcard::from_bytes(&data).map_err(|_| CacheError::Corrupted)?;

        if serialized.version != CACHE_VERSION {
            return Err(CacheError::VersionMismatch);
        }

        if let Some(expected_hash) = expected_config_hash
            && serialized.config_hash != expected_hash
        {
            return Err(CacheError::ConfigMismatch);
        }

        let graph = DependencyGraph::deserialize(serialized).map_err(|_| CacheError::Corrupted)?;

        Ok(Some(graph))
    }

    pub fn save(&self, graph: &DependencyGraph) -> Result<(), CacheError> {
        fs::create_dir_all(&self.cache_dir).map_err(|e| CacheError::WriteError(e.to_string()))?;
        self.ensure_gitignore();

        let serialized = graph.serialize();
        let data = postcard::to_allocvec(&serialized)
            .map_err(|e| CacheError::WriteError(e.to_string()))?;

        let pid = std::process::id();
        let tmp_path = self.cache_dir.join(format!("{CACHE_FILE}.tmp.{pid}"));
        let target_path = self.cache_path();

        if let Err(e) = fs::write(&tmp_path, &data) {
            let _ = fs::remove_file(&tmp_path);
            return Err(CacheError::WriteError(e.to_string()));
        }

        if let Err(e) = fs::rename(&tmp_path, &target_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(CacheError::WriteError(e.to_string()));
        }

        Ok(())
    }

    /// Keeps the cache directory out of `git status` and out of untracked-file
    /// change detection. Best effort: a failure here must not fail the save.
    fn ensure_gitignore(&self) {
        let path = self.cache_dir.join(".gitignore");
        if !path.exists() {
            let _ = fs::write(
                &path,
                "# Created by scopetest: the cache is local state.\n*\n",
            );
        }
    }

    pub fn invalidate(&self) -> Result<(), CacheError> {
        let cache_path = self.cache_path();

        match fs::remove_file(&cache_path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(CacheError::WriteError(e.to_string())),
        }
    }

    pub fn exists(&self) -> bool {
        self.cache_path().exists()
    }

    pub fn cache_file_size(&self) -> Option<u64> {
        fs::metadata(self.cache_path()).ok().map(|m| m.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{EdgeData, EdgeKind, FileNode, NodeKind, SymbolSet};
    use tempfile::TempDir;

    #[test]
    fn test_cache_roundtrip() {
        let temp = TempDir::new().unwrap();
        let cache = CacheManager::new(temp.path());

        let config_hash = [7u8; 32];
        let mut graph = DependencyGraph::new();
        graph.set_config_hash(config_hash);
        let a = graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("src/a.ts"),
            false,
            NodeKind::Source,
            100,
            200,
            42,
            [1u8; 32],
        ));
        let b = graph.add_file(PathBuf::from("src/b.spec.ts"), true);
        graph.add_dependency_with_data(
            b,
            a,
            EdgeData {
                kind: EdgeKind::BarrelExpanded {
                    via: PathBuf::from("src/index.ts"),
                },
                symbols: SymbolSet::Named(vec!["alpha".into()]),
            },
        );
        graph.add_barrel_importer(
            PathBuf::from("src/index.ts"),
            PathBuf::from("src/b.spec.ts"),
        );
        graph.set_external_deps(PathBuf::from("src/a.ts"), vec!["react".into()]);
        graph.set_unresolved_imports(PathBuf::from("src/b.spec.ts"), vec!["./missing".into()]);

        cache.save(&graph).unwrap();

        let loaded = cache.load(Some(config_hash)).unwrap().unwrap();
        assert_eq!(loaded.file_count(), 2);
        assert_eq!(loaded.edge_count(), 1);
        assert_eq!(loaded.config_hash(), config_hash);
        assert_eq!(
            loaded.get_external_deps(Path::new("src/a.ts")),
            &["react".to_string()]
        );
        assert_eq!(
            loaded.get_unresolved_imports(Path::new("src/b.spec.ts")),
            &["./missing".to_string()]
        );

        let loaded_none = cache.load(None).unwrap().unwrap();
        assert_eq!(loaded_none.file_count(), 2);
    }

    #[test]
    fn test_cache_version_mismatch() {
        let temp = TempDir::new().unwrap();
        let cache = CacheManager::new(temp.path());
        fs::create_dir_all(temp.path().join(CACHE_DIR)).unwrap();

        let bad_version = SerializedGraph {
            version: CACHE_VERSION + 1,
            config_hash: [0; 32],
            nodes: vec![],
            edges: vec![],
            barrel_importers: vec![],
            external_deps: vec![],
            unresolved_imports: vec![],
            unparsed_files: vec![],
        };
        let bytes = postcard::to_allocvec(&bad_version).unwrap();
        fs::write(temp.path().join(CACHE_DIR).join(CACHE_FILE), bytes).unwrap();

        let err = cache.load(None).unwrap_err();
        assert_eq!(err, CacheError::VersionMismatch);
    }

    #[test]
    fn test_cache_save_writes_gitignore_and_keeps_existing_one() {
        let temp = TempDir::new().unwrap();
        let cache = CacheManager::new(temp.path());
        let graph = DependencyGraph::new();

        cache.save(&graph).unwrap();
        let gitignore = temp.path().join(CACHE_DIR).join(".gitignore");
        let content = fs::read_to_string(&gitignore).unwrap();
        assert!(content.lines().any(|l| l.trim() == "*"));

        fs::write(&gitignore, "custom\n").unwrap();
        cache.save(&graph).unwrap();
        assert_eq!(fs::read_to_string(&gitignore).unwrap(), "custom\n");
    }

    #[test]
    fn test_cache_config_mismatch() {
        let temp = TempDir::new().unwrap();
        let cache = CacheManager::new(temp.path());

        let mut graph = DependencyGraph::new();
        graph.set_config_hash([1u8; 32]);
        cache.save(&graph).unwrap();

        let err = cache.load(Some([2u8; 32])).unwrap_err();
        assert_eq!(err, CacheError::ConfigMismatch);
        assert!(cache.load(Some([1u8; 32])).unwrap().is_some());
    }

    #[test]
    fn test_cache_corrupted_bytes_and_bad_edges() {
        let temp = TempDir::new().unwrap();
        let cache = CacheManager::new(temp.path());
        fs::create_dir_all(temp.path().join(CACHE_DIR)).unwrap();
        let cache_file = temp.path().join(CACHE_DIR).join(CACHE_FILE);

        fs::write(&cache_file, b"\xff\xff\xff").unwrap();
        assert_eq!(cache.load(None).unwrap_err(), CacheError::Corrupted);

        let bad_edges = SerializedGraph {
            version: CACHE_VERSION,
            config_hash: [0; 32],
            nodes: vec![FileNode::new(PathBuf::from("src/a.ts"), false)],
            edges: vec![(0, 99, EdgeData::default())],
            barrel_importers: vec![],
            external_deps: vec![],
            unresolved_imports: vec![],
            unparsed_files: vec![],
        };
        let bytes = postcard::to_allocvec(&bad_edges).unwrap();
        fs::write(&cache_file, bytes).unwrap();
        assert_eq!(cache.load(None).unwrap_err(), CacheError::Corrupted);
    }

    #[test]
    fn test_cache_atomic_save_invalidate_and_size() {
        let temp = TempDir::new().unwrap();
        let cache = CacheManager::new(temp.path());

        assert!(!cache.exists());
        assert_eq!(cache.cache_file_size(), None);
        assert!(cache.load(None).unwrap().is_none());

        let mut graph = DependencyGraph::new();
        graph.add_file(PathBuf::from("src/a.ts"), false);
        cache.save(&graph).unwrap();

        assert!(cache.exists());
        let size = cache.cache_file_size().unwrap();
        assert!(size > 0);

        // Ensure no temporary file remains after atomic rename
        let mut entries: Vec<_> = fs::read_dir(temp.path().join(CACHE_DIR))
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            vec![".gitignore".to_string(), CACHE_FILE.to_string()]
        );

        cache.invalidate().unwrap();
        assert!(!cache.exists());
        assert_eq!(cache.cache_file_size(), None);
        // Invalidating when already absent should succeed cleanly
        cache.invalidate().unwrap();
    }

    #[test]
    fn test_cache_version_is_3() {
        assert_eq!(CACHE_VERSION, 4);
        let graph = DependencyGraph::new();
        assert_eq!(graph.serialize().version, CACHE_VERSION);
    }
}
