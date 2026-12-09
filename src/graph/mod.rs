use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use petgraph::Direction;
use petgraph::stable_graph::{NodeIndex, StableDiGraph};
use petgraph::visit::EdgeRef;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub type FileId = NodeIndex<u32>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum NodeKind {
    #[default]
    Source,
    Test,
    Asset,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum EdgeKind {
    #[default]
    Direct,
    BarrelExpanded {
        via: PathBuf,
    },
    TypeOnly,
    Asset,
    Framework,
    RuntimeCoverage,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum SymbolSet {
    #[default]
    All,
    Named(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EdgeData {
    pub kind: EdgeKind,
    pub symbols: SymbolSet,
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum GraphError {
    #[error("Invalid edge node index ({from} -> {to}) for {node_count} nodes")]
    InvalidEdgeIndex {
        from: u32,
        to: u32,
        node_count: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileNode {
    pub path: PathBuf,
    pub is_test: bool,
    pub kind: NodeKind,
    pub mtime_secs: u64,
    pub mtime_nanos: u32,
    pub size: u64,
    pub content_hash: [u8; 32],
}

impl FileNode {
    pub fn with_metadata(
        path: PathBuf,
        is_test: bool,
        kind: NodeKind,
        mtime_secs: u64,
        mtime_nanos: u32,
        size: u64,
        content_hash: [u8; 32],
    ) -> Self {
        Self {
            path: DependencyGraph::normalize_rel_path(&path),
            is_test,
            kind,
            mtime_secs,
            mtime_nanos,
            size,
            content_hash,
        }
    }

    pub fn from_disk(root: &Path, rel_path: PathBuf, is_test: bool, kind: NodeKind) -> Self {
        let norm_path = DependencyGraph::normalize_rel_path(&rel_path);
        let disk_path = if rel_path.is_absolute() {
            rel_path
        } else {
            root.join(&rel_path)
        };
        let (mtime_secs, mtime_nanos, size, content_hash) = Self::read_disk_metadata(&disk_path);
        Self {
            path: norm_path,
            is_test,
            kind,
            mtime_secs,
            mtime_nanos,
            size,
            content_hash,
        }
    }

    pub fn new(path: PathBuf, is_test: bool) -> Self {
        let kind = if is_test {
            NodeKind::Test
        } else {
            NodeKind::Source
        };
        let norm_path = DependencyGraph::normalize_rel_path(&path);
        let (mtime_secs, mtime_nanos, size, content_hash) = Self::read_disk_metadata(&path);
        Self {
            path: norm_path,
            is_test,
            kind,
            mtime_secs,
            mtime_nanos,
            size,
            content_hash,
        }
    }

    fn read_disk_metadata(disk_path: &Path) -> (u64, u32, u64, [u8; 32]) {
        let Ok(meta) = std::fs::metadata(disk_path) else {
            return (0, 0, 0, [0; 32]);
        };
        let (mtime_secs, mtime_nanos) = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map_or((0, 0), |d| (d.as_secs(), d.subsec_nanos()));
        let size = meta.len();
        let content_hash =
            std::fs::read(disk_path).map_or([0; 32], |bytes| *blake3::hash(&bytes).as_bytes());
        (mtime_secs, mtime_nanos, size, content_hash)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerializedGraph {
    pub version: u32,
    pub config_hash: [u8; 32],
    pub nodes: Vec<FileNode>,
    pub edges: Vec<(u32, u32, EdgeData)>,
    pub barrel_importers: Vec<(PathBuf, Vec<PathBuf>)>,
    pub external_deps: Vec<(PathBuf, Vec<String>)>,
    pub unresolved_imports: Vec<(PathBuf, Vec<String>)>,
    /// Files the parser could not read imports from.
    pub unparsed_files: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct DependencyGraph {
    graph: StableDiGraph<FileNode, EdgeData>,
    path_to_id: HashMap<PathBuf, FileId>,
    barrel_importers: HashMap<PathBuf, HashSet<PathBuf>>,
    external_deps: HashMap<PathBuf, Vec<String>>,
    unresolved_imports: HashMap<PathBuf, Vec<String>>,
    unparsed_files: HashSet<PathBuf>,
    config_hash: [u8; 32],
}

impl DependencyGraph {
    pub fn normalize_rel_path(path: &Path) -> PathBuf {
        let raw = path.to_string_lossy();
        if raw.is_empty() {
            return PathBuf::new();
        }

        let replaced: Cow<'_, str> = if raw.contains('\\') {
            Cow::Owned(raw.replace('\\', "/"))
        } else {
            Cow::Borrowed(raw.as_ref())
        };

        let bytes = replaced.as_bytes();
        let drive_prefix: Option<&str> =
            if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                Some(&replaced[..2])
            } else {
                None
            };

        let rest = if let Some(prefix) = drive_prefix {
            &replaced[prefix.len()..]
        } else {
            replaced.as_ref()
        };
        let is_absolute = rest.starts_with('/');

        let mut parts: Vec<&str> = Vec::new();
        for seg in rest.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    if let Some(&last) = parts.last() {
                        if last != ".." {
                            parts.pop();
                        } else if !is_absolute {
                            parts.push("..");
                        }
                    } else if !is_absolute {
                        parts.push("..");
                    }
                }
                other => parts.push(other),
            }
        }

        let mut out = String::with_capacity(replaced.len());
        if let Some(prefix) = drive_prefix {
            out.push_str(prefix);
        }
        if is_absolute {
            out.push('/');
        }

        if parts.is_empty() {
            if out.is_empty() {
                out.push('.');
            }
        } else {
            for (i, part) in parts.iter().enumerate() {
                if i > 0 {
                    out.push('/');
                }
                out.push_str(part);
            }
        }

        PathBuf::from(out)
    }

    pub fn new() -> Self {
        Self {
            graph: StableDiGraph::new(),
            path_to_id: HashMap::new(),
            barrel_importers: HashMap::new(),
            external_deps: HashMap::new(),
            unresolved_imports: HashMap::new(),
            unparsed_files: HashSet::new(),
            config_hash: [0; 32],
        }
    }

    pub fn add_file(&mut self, path: PathBuf, is_test: bool) -> FileId {
        let norm_path = Self::normalize_rel_path(&path);
        if let Some(&id) = self.path_to_id.get(&norm_path) {
            return id;
        }

        let mut node = FileNode::new(path, is_test);
        node.path = norm_path.clone();
        let id = self.graph.add_node(node);
        self.path_to_id.insert(norm_path, id);
        id
    }

    pub fn add_file_node(&mut self, mut node: FileNode) -> FileId {
        let norm_path = Self::normalize_rel_path(&node.path);
        if let Some(&id) = self.path_to_id.get(&norm_path) {
            return id;
        }

        node.path = norm_path.clone();
        let id = self.graph.add_node(node);
        self.path_to_id.insert(norm_path, id);
        id
    }

    pub fn add_dependency(&mut self, from: FileId, to: FileId) {
        self.add_dependency_with_data(from, to, EdgeData::default());
    }

    pub fn add_dependency_with_data(&mut self, from: FileId, to: FileId, data: EdgeData) {
        if !self.graph.contains_node(from) || !self.graph.contains_node(to) {
            return;
        }

        if let Some(edge_id) = self.graph.find_edge(from, to) {
            if let Some(existing) = self.graph.edge_weight_mut(edge_id) {
                Self::merge_edge_data(existing, data);
            }
        } else {
            self.graph.add_edge(from, to, data);
        }
    }

    fn merge_edge_data(existing: &mut EdgeData, incoming: EdgeData) {
        match (&existing.kind, &incoming.kind) {
            (EdgeKind::TypeOnly, EdgeKind::TypeOnly) => {}
            (EdgeKind::TypeOnly, _) => {
                existing.kind = incoming.kind;
            }
            (EdgeKind::BarrelExpanded { .. }, EdgeKind::Direct)
            | (EdgeKind::RuntimeCoverage, EdgeKind::Direct) => {
                existing.kind = EdgeKind::Direct;
            }
            _ => {}
        }

        match (&mut existing.symbols, incoming.symbols) {
            (SymbolSet::All, _) => {}
            (syms, SymbolSet::All) => {
                *syms = SymbolSet::All;
            }
            (SymbolSet::Named(existing_names), SymbolSet::Named(new_names)) => {
                for name in new_names {
                    if !existing_names.contains(&name) {
                        existing_names.push(name);
                    }
                }
            }
        }
    }

    pub fn get_file_id_exact(&self, path: &Path) -> Option<FileId> {
        if let Some(&id) = self.path_to_id.get(path) {
            return Some(id);
        }

        let norm = Self::normalize_rel_path(path);
        self.path_to_id.get(&norm).copied()
    }

    fn has_root_or_drive(norm: &Path) -> bool {
        if norm.is_absolute() {
            return true;
        }
        let raw = norm.to_string_lossy();
        let bytes = raw.as_bytes();
        bytes.starts_with(b"/")
            || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
    }

    pub fn get_file_id(&self, path: &Path) -> Option<FileId> {
        if let Some(&id) = self.path_to_id.get(path) {
            return Some(id);
        }

        let norm = Self::normalize_rel_path(path);
        if let Some(&id) = self.path_to_id.get(&norm) {
            return Some(id);
        }

        // Relative queries that missed exact + normalized lookup cannot benefit from
        // suffix matching against stored relative paths; skip canonicalize and O(V) scans.
        if !Self::has_root_or_drive(&norm) {
            return None;
        }

        let norm_canon = std::fs::canonicalize(path)
            .ok()
            .map(|canon| (Self::normalize_rel_path(&canon), canon));
        if let Some((ref nc, ref canon)) = norm_canon {
            if let Some(&id) = self.path_to_id.get(canon) {
                return Some(id);
            }
            if let Some(&id) = self.path_to_id.get(nc) {
                return Some(id);
            }
        }

        // Normalized suffix fallback when project `root` is unknown:
        // match relative stored paths that are a component-wise suffix of `norm` (picking longest).
        let mut best_match: Option<(usize, usize, FileId)> = None;
        for (stored_path, &id) in &self.path_to_id {
            if Self::has_root_or_drive(stored_path)
                || stored_path.as_os_str().is_empty()
                || stored_path == Path::new(".")
            {
                continue;
            }
            let matches = norm.ends_with(stored_path)
                || norm_canon
                    .as_ref()
                    .is_some_and(|(nc, _)| nc.ends_with(stored_path));
            if matches {
                let comp_count = stored_path.components().count();
                let byte_len = stored_path.as_os_str().len();
                let is_better = match best_match {
                    None => true,
                    Some((best_comps, best_len, _)) => {
                        (comp_count, byte_len) > (best_comps, best_len)
                    }
                };
                if is_better {
                    best_match = Some((comp_count, byte_len, id));
                }
            }
        }

        best_match.map(|(_, _, id)| id)
    }

    pub fn get_file_id_relative(&self, root: &Path, path: &Path) -> Option<FileId> {
        if let Some(&id) = self.path_to_id.get(path) {
            return Some(id);
        }

        let norm_path = Self::normalize_rel_path(path);
        if let Some(&id) = self.path_to_id.get(&norm_path) {
            return Some(id);
        }

        if let Ok(rel) = path.strip_prefix(root) {
            let norm_rel = Self::normalize_rel_path(rel);
            if let Some(&id) = self.path_to_id.get(&norm_rel) {
                return Some(id);
            }
        }

        let norm_root = Self::normalize_rel_path(root);
        if let Ok(rel) = norm_path.strip_prefix(&norm_root) {
            let norm_rel = Self::normalize_rel_path(rel);
            if let Some(&id) = self.path_to_id.get(&norm_rel) {
                return Some(id);
            }
        }

        if let Ok(canon_root) = std::fs::canonicalize(root) {
            let norm_canon_root = Self::normalize_rel_path(&canon_root);
            if let Ok(rel) = norm_path.strip_prefix(&norm_canon_root) {
                let norm_rel = Self::normalize_rel_path(rel);
                if let Some(&id) = self.path_to_id.get(&norm_rel) {
                    return Some(id);
                }
            }
            if let Ok(canon_path) = std::fs::canonicalize(path) {
                let norm_canon_path = Self::normalize_rel_path(&canon_path);
                if let Ok(rel) = norm_canon_path.strip_prefix(&norm_canon_root) {
                    let norm_rel = Self::normalize_rel_path(rel);
                    if let Some(&id) = self.path_to_id.get(&norm_rel) {
                        return Some(id);
                    }
                }
                if let Ok(rel) = norm_canon_path.strip_prefix(&norm_root) {
                    let norm_rel = Self::normalize_rel_path(rel);
                    if let Some(&id) = self.path_to_id.get(&norm_rel) {
                        return Some(id);
                    }
                }
            }
        }

        if !norm_path.is_absolute() {
            let joined = Self::normalize_rel_path(&norm_root.join(&norm_path));
            if let Some(&id) = self.path_to_id.get(&joined) {
                return Some(id);
            }
            if let Ok(canon_root) = std::fs::canonicalize(root) {
                let joined_canon = Self::normalize_rel_path(&canon_root.join(&norm_path));
                if let Some(&id) = self.path_to_id.get(&joined_canon) {
                    return Some(id);
                }
            }
        }

        None
    }

    pub fn get_file_path(&self, id: FileId) -> Option<&Path> {
        self.graph.node_weight(id).map(|n| n.path.as_path())
    }

    pub fn get_file_node(&self, id: FileId) -> Option<&FileNode> {
        self.graph.node_weight(id)
    }

    pub fn get_dependents(&self, file: FileId) -> Vec<FileId> {
        self.graph
            .neighbors_directed(file, Direction::Incoming)
            .collect()
    }

    pub fn get_dependencies(&self, file: FileId) -> Vec<FileId> {
        self.graph
            .neighbors_directed(file, Direction::Outgoing)
            .collect()
    }

    pub fn get_dependents_with_edges(&self, file: FileId) -> Vec<(FileId, &EdgeData)> {
        self.graph
            .edges_directed(file, Direction::Incoming)
            .map(|edge| (edge.source(), edge.weight()))
            .collect()
    }

    pub fn get_dependencies_with_edges(&self, file: FileId) -> Vec<(FileId, &EdgeData)> {
        self.graph
            .edges_directed(file, Direction::Outgoing)
            .map(|edge| (edge.target(), edge.weight()))
            .collect()
    }

    pub fn get_transitive_dependents(&self, files: &[FileId]) -> HashSet<FileId> {
        let mut visited = HashSet::new();
        let mut stack = Vec::new();

        for &start in files {
            if self.graph.contains_node(start) && visited.insert(start) {
                stack.push(start);
            }
        }

        while let Some(current) = stack.pop() {
            for dependent in self.graph.neighbors_directed(current, Direction::Incoming) {
                if visited.insert(dependent) {
                    stack.push(dependent);
                }
            }
        }

        visited
    }

    pub fn get_transitive_dependents_filtered(
        &self,
        files: &[FileId],
        ignore_type_only: bool,
    ) -> HashMap<FileId, usize> {
        let mut distances = HashMap::new();
        let mut queue = VecDeque::new();

        for &start in files {
            if self.graph.contains_node(start)
                && let Entry::Vacant(entry) = distances.entry(start)
            {
                entry.insert(0);
                queue.push_back((start, 0));
            }
        }

        while let Some((current, dist)) = queue.pop_front() {
            for edge in self.graph.edges_directed(current, Direction::Incoming) {
                if ignore_type_only && matches!(edge.weight().kind, EdgeKind::TypeOnly) {
                    continue;
                }
                let dependent = edge.source();
                if let Entry::Vacant(entry) = distances.entry(dependent) {
                    let next_dist = dist + 1;
                    entry.insert(next_dist);
                    queue.push_back((dependent, next_dist));
                }
            }
        }

        distances
    }

    pub fn get_test_files(&self) -> Vec<FileId> {
        self.graph
            .node_indices()
            .filter(|&id| {
                self.graph
                    .node_weight(id)
                    .is_some_and(|n| n.is_test || n.kind == NodeKind::Test)
            })
            .collect()
    }

    pub fn get_all_files(&self) -> Vec<FileId> {
        self.graph.node_indices().collect()
    }

    pub fn get_all_paths(&self) -> Vec<PathBuf> {
        self.path_to_id.keys().cloned().collect()
    }

    pub fn file_count(&self) -> usize {
        self.graph.node_count()
    }

    pub fn edge_count(&self) -> usize {
        self.graph.edge_count()
    }

    pub fn remove_file(&mut self, id: FileId) {
        if let Some(node) = self.graph.remove_node(id) {
            self.path_to_id.remove(&node.path);
            self.external_deps.remove(&node.path);
            self.unresolved_imports.remove(&node.path);
            self.unparsed_files.remove(&node.path);
            self.barrel_importers.remove(&node.path);
            self.barrel_importers.retain(|_, importers| {
                importers.remove(&node.path);
                !importers.is_empty()
            });
        }
    }

    pub fn contains_file(&self, path: &Path) -> bool {
        self.get_file_id(path).is_some()
    }

    pub fn clear_dependencies(&mut self, id: FileId) {
        let edge_ids: Vec<_> = self
            .graph
            .edges_directed(id, Direction::Outgoing)
            .map(|edge| edge.id())
            .collect();
        for edge_id in edge_ids {
            self.graph.remove_edge(edge_id);
        }
    }

    pub fn update_file(&mut self, path: &Path, is_test: bool) -> Option<FileId> {
        let id = self.get_file_id(path)?;
        let stored_path = self.graph.node_weight(id)?.path.clone();
        let mut new_node = FileNode::new(path.to_path_buf(), is_test);
        new_node.path = stored_path;
        if let Some(node) = self.graph.node_weight_mut(id) {
            *node = new_node;
        }
        self.clear_dependencies(id);
        Some(id)
    }

    pub fn update_file_node(&mut self, mut node: FileNode) -> Option<FileId> {
        node.path = Self::normalize_rel_path(&node.path);
        let id = self.get_file_id(&node.path)?;
        let stored_path = self.graph.node_weight(id)?.path.clone();
        node.path = stored_path;
        if let Some(existing) = self.graph.node_weight_mut(id) {
            *existing = node;
        }
        self.clear_dependencies(id);
        Some(id)
    }

    pub fn get_stale_files(&self, root: &Path) -> Vec<PathBuf> {
        let mut stale = Vec::new();

        for (rel_path, &id) in &self.path_to_id {
            let Some(node) = self.graph.node_weight(id) else {
                continue;
            };

            let disk_path = if rel_path.is_absolute() {
                rel_path.clone()
            } else {
                root.join(rel_path)
            };

            let Ok(meta) = std::fs::metadata(&disk_path) else {
                continue;
            };

            let (cur_secs, cur_nanos) = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map_or((0, 0), |d| (d.as_secs(), d.subsec_nanos()));
            let cur_size = meta.len();

            if (cur_secs, cur_nanos, cur_size) == (node.mtime_secs, node.mtime_nanos, node.size) {
                continue;
            }

            let Ok(bytes) = std::fs::read(&disk_path) else {
                continue;
            };
            let cur_hash = *blake3::hash(&bytes).as_bytes();
            if cur_hash != node.content_hash {
                stale.push(rel_path.clone());
            }
        }

        stale
    }

    pub fn refresh_and_get_stale_files(&mut self, root: &Path) -> (Vec<PathBuf>, bool) {
        struct NodeSnapshot<'a> {
            id: FileId,
            rel_path: &'a Path,
            mtime_secs: u64,
            mtime_nanos: u32,
            size: u64,
            content_hash: [u8; 32],
        }

        enum CheckOutcome {
            MetadataOnly(FileId, u64, u32, u64),
            Stale(PathBuf),
        }

        let snapshots: Vec<NodeSnapshot<'_>> = self
            .path_to_id
            .iter()
            .filter_map(|(rel_path, &id)| {
                let node = self.graph.node_weight(id)?;
                Some(NodeSnapshot {
                    id,
                    rel_path: rel_path.as_path(),
                    mtime_secs: node.mtime_secs,
                    mtime_nanos: node.mtime_nanos,
                    size: node.size,
                    content_hash: node.content_hash,
                })
            })
            .collect();

        let outcomes: Vec<CheckOutcome> = snapshots
            .par_iter()
            .filter_map(|snap| {
                let abs: Cow<'_, Path> = if snap.rel_path.is_absolute() {
                    Cow::Borrowed(snap.rel_path)
                } else {
                    Cow::Owned(root.join(snap.rel_path))
                };

                let Ok(meta) = std::fs::metadata(abs.as_ref()) else {
                    return None;
                };

                let (cur_secs, cur_nanos) = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .map_or((0, 0), |d| (d.as_secs(), d.subsec_nanos()));
                let cur_size = meta.len();

                if (cur_secs, cur_nanos, cur_size) == (snap.mtime_secs, snap.mtime_nanos, snap.size)
                {
                    return None;
                }

                let Ok(bytes) = std::fs::read(abs.as_ref()) else {
                    return None;
                };
                let cur_hash = *blake3::hash(&bytes).as_bytes();
                if cur_hash == snap.content_hash {
                    Some(CheckOutcome::MetadataOnly(
                        snap.id, cur_secs, cur_nanos, cur_size,
                    ))
                } else {
                    Some(CheckOutcome::Stale(snap.rel_path.to_path_buf()))
                }
            })
            .collect();

        let mut stale_paths = Vec::new();
        let mut metadata_refreshed = false;

        for outcome in outcomes {
            match outcome {
                CheckOutcome::MetadataOnly(id, cur_secs, cur_nanos, cur_size) => {
                    if let Some(node) = self.graph.node_weight_mut(id) {
                        node.mtime_secs = cur_secs;
                        node.mtime_nanos = cur_nanos;
                        node.size = cur_size;
                        metadata_refreshed = true;
                    }
                }
                CheckOutcome::Stale(rel_path) => {
                    stale_paths.push(rel_path);
                }
            }
        }

        stale_paths.sort();
        (stale_paths, metadata_refreshed)
    }

    pub fn config_hash(&self) -> [u8; 32] {
        self.config_hash
    }

    pub fn set_config_hash(&mut self, hash: [u8; 32]) {
        self.config_hash = hash;
    }

    pub fn inner_graph(&self) -> &StableDiGraph<FileNode, EdgeData> {
        &self.graph
    }

    pub fn barrel_importers(&self) -> &HashMap<PathBuf, HashSet<PathBuf>> {
        &self.barrel_importers
    }

    pub fn barrel_importers_mut(&mut self) -> &mut HashMap<PathBuf, HashSet<PathBuf>> {
        &mut self.barrel_importers
    }

    pub fn add_barrel_importer(&mut self, barrel: PathBuf, importer: PathBuf) {
        let norm_barrel = Self::normalize_rel_path(&barrel);
        let norm_importer = Self::normalize_rel_path(&importer);
        self.barrel_importers
            .entry(norm_barrel)
            .or_default()
            .insert(norm_importer);
    }

    pub fn get_barrel_importers(&self, barrel: &Path) -> Option<&HashSet<PathBuf>> {
        if let Some(importers) = self.barrel_importers.get(barrel) {
            return Some(importers);
        }
        let norm = Self::normalize_rel_path(barrel);
        self.barrel_importers.get(&norm)
    }

    pub fn remove_barrel_importer(&mut self, barrel: &Path, importer: &Path) {
        let norm_barrel = Self::normalize_rel_path(barrel);
        let norm_importer = Self::normalize_rel_path(importer);
        if let Some(set) = self.barrel_importers.get_mut(&norm_barrel) {
            set.remove(&norm_importer);
            if set.is_empty() {
                self.barrel_importers.remove(&norm_barrel);
            }
        }
    }

    pub fn clear_barrel_importers_for(&mut self, importer: &Path) {
        let norm_importer = Self::normalize_rel_path(importer);
        self.barrel_importers.retain(|_, importers| {
            importers.remove(&norm_importer);
            !importers.is_empty()
        });
    }

    pub fn external_deps(&self) -> &HashMap<PathBuf, Vec<String>> {
        &self.external_deps
    }

    pub fn external_deps_mut(&mut self) -> &mut HashMap<PathBuf, Vec<String>> {
        &mut self.external_deps
    }

    pub fn set_external_deps(&mut self, path: PathBuf, mut deps: Vec<String>) {
        let norm_path = Self::normalize_rel_path(&path);
        deps.sort();
        deps.dedup();
        if deps.is_empty() {
            self.external_deps.remove(&norm_path);
        } else {
            self.external_deps.insert(norm_path, deps);
        }
    }

    pub fn get_external_deps(&self, path: &Path) -> &[String] {
        if let Some(deps) = self.external_deps.get(path) {
            return deps.as_slice();
        }
        let norm = Self::normalize_rel_path(path);
        self.external_deps.get(&norm).map_or(&[], Vec::as_slice)
    }

    pub fn unresolved_imports(&self) -> &HashMap<PathBuf, Vec<String>> {
        &self.unresolved_imports
    }

    pub fn unresolved_imports_mut(&mut self) -> &mut HashMap<PathBuf, Vec<String>> {
        &mut self.unresolved_imports
    }

    pub fn set_unresolved_imports(&mut self, path: PathBuf, mut imports: Vec<String>) {
        let norm_path = Self::normalize_rel_path(&path);
        imports.sort();
        imports.dedup();
        if imports.is_empty() {
            self.unresolved_imports.remove(&norm_path);
        } else {
            self.unresolved_imports.insert(norm_path, imports);
        }
    }

    /// Record whether the parser failed on a file. Its imports are unknown, so
    /// a test among them must not be skipped for lack of dependencies.
    pub fn set_unparsed(&mut self, path: &Path, failed: bool) {
        let norm_path = Self::normalize_rel_path(path);
        if failed {
            self.unparsed_files.insert(norm_path);
        } else {
            self.unparsed_files.remove(&norm_path);
        }
    }

    pub fn is_unparsed(&self, path: &Path) -> bool {
        self.unparsed_files
            .contains(&Self::normalize_rel_path(path))
    }

    pub fn unparsed_files(&self) -> &HashSet<PathBuf> {
        &self.unparsed_files
    }

    pub fn get_unresolved_imports(&self, path: &Path) -> &[String] {
        if let Some(imports) = self.unresolved_imports.get(path) {
            return imports.as_slice();
        }
        let norm = Self::normalize_rel_path(path);
        self.unresolved_imports
            .get(&norm)
            .map_or(&[], Vec::as_slice)
    }

    pub fn serialize(&self) -> SerializedGraph {
        let mut nodes = Vec::with_capacity(self.graph.node_count());
        let mut index_map: HashMap<FileId, u32> = HashMap::with_capacity(self.graph.node_count());

        for id in self.graph.node_indices() {
            if let Some(node) = self.graph.node_weight(id) {
                let compact_idx = nodes.len() as u32;
                index_map.insert(id, compact_idx);
                nodes.push(node.clone());
            }
        }

        let edges: Vec<(u32, u32, EdgeData)> = self
            .graph
            .edge_indices()
            .filter_map(|e| {
                let (from, to) = self.graph.edge_endpoints(e)?;
                let data = self.graph.edge_weight(e)?;
                let from_compact = *index_map.get(&from)?;
                let to_compact = *index_map.get(&to)?;
                Some((from_compact, to_compact, data.clone()))
            })
            .collect();

        let mut barrel_importers: Vec<(PathBuf, Vec<PathBuf>)> = self
            .barrel_importers
            .iter()
            .map(|(k, v)| {
                let mut importers: Vec<PathBuf> = v.iter().cloned().collect();
                importers.sort();
                (k.clone(), importers)
            })
            .collect();
        barrel_importers.sort_by(|a, b| a.0.cmp(&b.0));

        let mut external_deps: Vec<(PathBuf, Vec<String>)> = self
            .external_deps
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        external_deps.sort_by(|a, b| a.0.cmp(&b.0));

        let mut unresolved_imports: Vec<(PathBuf, Vec<String>)> = self
            .unresolved_imports
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        unresolved_imports.sort_by(|a, b| a.0.cmp(&b.0));

        let mut unparsed_files: Vec<PathBuf> = self.unparsed_files.iter().cloned().collect();
        unparsed_files.sort();

        SerializedGraph {
            version: crate::cache::CACHE_VERSION,
            config_hash: self.config_hash,
            nodes,
            edges,
            barrel_importers,
            external_deps,
            unresolved_imports,
            unparsed_files,
        }
    }

    pub fn deserialize(data: SerializedGraph) -> Result<Self, GraphError> {
        let node_count = data.nodes.len();
        for &(from, to, _) in &data.edges {
            if (from as usize) >= node_count || (to as usize) >= node_count {
                return Err(GraphError::InvalidEdgeIndex {
                    from,
                    to,
                    node_count,
                });
            }
        }

        let mut graph = StableDiGraph::with_capacity(node_count, data.edges.len());
        let mut path_to_id = HashMap::with_capacity(node_count);
        let mut ids = Vec::with_capacity(node_count);

        for mut node in data.nodes {
            node.path = Self::normalize_rel_path(&node.path);
            let path = node.path.clone();
            let id = graph.add_node(node);
            path_to_id.insert(path, id);
            ids.push(id);
        }

        for (from, to, edge_data) in data.edges {
            let from_id = ids[from as usize];
            let to_id = ids[to as usize];
            graph.add_edge(from_id, to_id, edge_data);
        }

        let barrel_importers = data
            .barrel_importers
            .into_iter()
            .map(|(k, v)| {
                let norm_k = Self::normalize_rel_path(&k);
                let norm_v: HashSet<PathBuf> = v
                    .into_iter()
                    .map(|p| Self::normalize_rel_path(&p))
                    .collect();
                (norm_k, norm_v)
            })
            .collect();

        let external_deps = data
            .external_deps
            .into_iter()
            .map(|(k, v)| (Self::normalize_rel_path(&k), v))
            .collect();

        let unresolved_imports = data
            .unresolved_imports
            .into_iter()
            .map(|(k, v)| (Self::normalize_rel_path(&k), v))
            .collect();

        let unparsed_files = data
            .unparsed_files
            .into_iter()
            .map(|p| Self::normalize_rel_path(&p))
            .collect();

        Ok(Self {
            graph,
            path_to_id,
            barrel_importers,
            external_deps,
            unresolved_imports,
            unparsed_files,
            config_hash: data.config_hash,
        })
    }
}

impl Default for DependencyGraph {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::time::Duration;
    use tempfile::TempDir;

    #[test]
    fn test_add_file() {
        let mut graph = DependencyGraph::new();
        let id = graph.add_file(PathBuf::from("/test/a.ts"), false);

        assert_eq!(graph.file_count(), 1);
        assert_eq!(graph.get_file_path(id), Some(Path::new("/test/a.ts")));
    }

    #[test]
    fn test_add_dependency() {
        let mut graph = DependencyGraph::new();
        let a = graph.add_file(PathBuf::from("/test/a.ts"), false);
        let b = graph.add_file(PathBuf::from("/test/b.ts"), false);

        graph.add_dependency(a, b);

        assert_eq!(graph.edge_count(), 1);
        assert_eq!(graph.get_dependencies(a), vec![b]);
        assert_eq!(graph.get_dependents(b), vec![a]);
    }

    #[test]
    fn test_transitive_dependents() {
        let mut graph = DependencyGraph::new();
        let a = graph.add_file(PathBuf::from("/test/a.ts"), false);
        let b = graph.add_file(PathBuf::from("/test/b.ts"), false);
        let c = graph.add_file(PathBuf::from("/test/c.ts"), true);

        graph.add_dependency(b, a);
        graph.add_dependency(c, b);

        let dependents = graph.get_transitive_dependents(&[a]);

        assert!(dependents.contains(&a));
        assert!(dependents.contains(&b));
        assert!(dependents.contains(&c));
    }

    #[test]
    fn test_get_test_files() {
        let mut graph = DependencyGraph::new();
        graph.add_file(PathBuf::from("/test/a.ts"), false);
        graph.add_file(PathBuf::from("/test/a.spec.ts"), true);
        graph.add_file(PathBuf::from("/test/b.ts"), false);
        graph.add_file(PathBuf::from("/test/b.test.ts"), true);

        let tests = graph.get_test_files();
        assert_eq!(tests.len(), 2);
    }

    #[test]
    fn test_serialize_deserialize() {
        let mut graph = DependencyGraph::new();
        let a = graph.add_file(PathBuf::from("/test/a.ts"), false);
        let b = graph.add_file(PathBuf::from("/test/b.ts"), true);
        graph.add_dependency(a, b);

        let serialized = graph.serialize();
        let restored = DependencyGraph::deserialize(serialized).unwrap();

        assert_eq!(restored.file_count(), 2);
        assert_eq!(restored.edge_count(), 1);
    }

    #[test]
    fn test_remove_file_preserves_remaining_ids_and_edges() {
        let mut graph = DependencyGraph::new();
        let a = graph.add_file(PathBuf::from("src/a.ts"), false);
        let b = graph.add_file(PathBuf::from("src/b.ts"), false);
        let c = graph.add_file(PathBuf::from("src/c.ts"), false);
        let d = graph.add_file(PathBuf::from("src/d.spec.ts"), true);

        graph.add_dependency(b, a);
        graph.add_dependency(c, a);
        graph.add_dependency(d, c);

        graph.add_barrel_importer(PathBuf::from("src/index.ts"), PathBuf::from("src/b.ts"));
        graph.add_barrel_importer(
            PathBuf::from("src/index.ts"),
            PathBuf::from("src/d.spec.ts"),
        );
        graph.set_external_deps(PathBuf::from("src/b.ts"), vec!["react".to_string()]);
        graph.set_unresolved_imports(PathBuf::from("src/b.ts"), vec!["./missing".to_string()]);

        // Remove middle node `b`
        graph.remove_file(b);

        assert_eq!(graph.file_count(), 3);
        assert!(!graph.contains_file(Path::new("src/b.ts")));
        assert!(graph.get_file_node(b).is_none());

        // Remaining FileIds MUST remain valid and unchanged in path_to_id
        assert_eq!(graph.get_file_id(Path::new("src/a.ts")), Some(a));
        assert_eq!(graph.get_file_id(Path::new("src/c.ts")), Some(c));
        assert_eq!(graph.get_file_id(Path::new("src/d.spec.ts")), Some(d));
        assert_eq!(graph.get_file_path(a), Some(Path::new("src/a.ts")));
        assert_eq!(graph.get_file_path(c), Some(Path::new("src/c.ts")));
        assert_eq!(graph.get_file_path(d), Some(Path::new("src/d.spec.ts")));

        // Remaining edges between a, c, d remain intact
        assert_eq!(graph.edge_count(), 2);
        assert_eq!(graph.get_dependents(a), vec![c]);
        assert_eq!(graph.get_dependents(c), vec![d]);
        let transitive = graph.get_transitive_dependents(&[a]);
        assert_eq!(transitive.len(), 3);
        assert!(transitive.contains(&d));

        // Metadata cleaned up for removed node, preserved for others
        assert!(graph.get_external_deps(Path::new("src/b.ts")).is_empty());
        assert!(
            graph
                .get_unresolved_imports(Path::new("src/b.ts"))
                .is_empty()
        );
        let barrel_imps = graph
            .get_barrel_importers(Path::new("src/index.ts"))
            .unwrap();
        assert!(!barrel_imps.contains(Path::new("src/b.ts")));
        assert!(barrel_imps.contains(Path::new("src/d.spec.ts")));
    }

    #[test]
    fn test_serialize_deserialize_roundtrip_with_holes() {
        let mut graph = DependencyGraph::new();
        graph.set_config_hash([42u8; 32]);

        let n0 = graph.add_file(PathBuf::from("src/n0.ts"), false);
        let n1 = graph.add_file(PathBuf::from("src/n1.ts"), false);
        let n2 = graph.add_file(PathBuf::from("src/n2.ts"), false);
        let n3 = graph.add_file(PathBuf::from("src/n3.spec.ts"), true);

        graph.add_dependency_with_data(
            n2,
            n0,
            EdgeData {
                kind: EdgeKind::BarrelExpanded {
                    via: PathBuf::from("src/index.ts"),
                },
                symbols: SymbolSet::Named(vec!["foo".into(), "bar".into()]),
            },
        );
        graph.add_dependency_with_data(
            n3,
            n2,
            EdgeData {
                kind: EdgeKind::TypeOnly,
                symbols: SymbolSet::Named(vec!["MyType".into()]),
            },
        );
        graph.add_dependency(n1, n0);

        graph.add_barrel_importer(PathBuf::from("src/index.ts"), PathBuf::from("src/n2.ts"));
        graph.set_external_deps(
            PathBuf::from("src/n2.ts"),
            vec!["zod".into(), "lodash".into(), "zod".into()],
        );
        graph.set_unresolved_imports(PathBuf::from("src/n3.spec.ts"), vec!["./ghost".into()]);

        // Delete n1 to create a hole in StableDiGraph
        graph.remove_file(n1);

        let serialized = graph.serialize();
        assert_eq!(serialized.version, crate::cache::CACHE_VERSION);
        assert_eq!(serialized.nodes.len(), 3);
        assert_eq!(serialized.edges.len(), 2);

        let restored = DependencyGraph::deserialize(serialized).unwrap();
        assert_eq!(restored.file_count(), 3);
        assert_eq!(restored.edge_count(), 2);
        assert_eq!(restored.config_hash(), [42u8; 32]);
        assert!(!restored.contains_file(Path::new("src/n1.ts")));

        let r0 = restored.get_file_id(Path::new("src/n0.ts")).unwrap();
        let r2 = restored.get_file_id(Path::new("src/n2.ts")).unwrap();
        let r3 = restored.get_file_id(Path::new("src/n3.spec.ts")).unwrap();

        let r2_deps = restored.get_dependencies_with_edges(r2);
        assert_eq!(r2_deps.len(), 1);
        assert_eq!(r2_deps[0].0, r0);
        assert_eq!(
            r2_deps[0].1.kind,
            EdgeKind::BarrelExpanded {
                via: PathBuf::from("src/index.ts")
            }
        );
        assert_eq!(
            r2_deps[0].1.symbols,
            SymbolSet::Named(vec!["foo".into(), "bar".into()])
        );

        let r3_deps = restored.get_dependencies_with_edges(r3);
        assert_eq!(r3_deps[0].0, r2);
        assert_eq!(r3_deps[0].1.kind, EdgeKind::TypeOnly);

        assert_eq!(
            restored.get_external_deps(Path::new("src/n2.ts")),
            &["lodash".to_string(), "zod".to_string()]
        );
        assert_eq!(
            restored.get_unresolved_imports(Path::new("src/n3.spec.ts")),
            &["./ghost".to_string()]
        );
        assert!(
            restored
                .get_barrel_importers(Path::new("src/index.ts"))
                .unwrap()
                .contains(Path::new("src/n2.ts"))
        );
    }

    #[test]
    fn test_deserialize_rejects_out_of_bounds_edges() {
        let node = FileNode::new(PathBuf::from("src/a.ts"), false);
        let bad_from = SerializedGraph {
            version: crate::cache::CACHE_VERSION,
            config_hash: [0; 32],
            nodes: vec![node.clone()],
            edges: vec![(1, 0, EdgeData::default())],
            barrel_importers: vec![],
            external_deps: vec![],
            unresolved_imports: vec![],
            unparsed_files: vec![],
        };
        let err = DependencyGraph::deserialize(bad_from).unwrap_err();
        assert_eq!(
            err,
            GraphError::InvalidEdgeIndex {
                from: 1,
                to: 0,
                node_count: 1
            }
        );

        let bad_to = SerializedGraph {
            version: crate::cache::CACHE_VERSION,
            config_hash: [0; 32],
            nodes: vec![node],
            edges: vec![(0, 5, EdgeData::default())],
            barrel_importers: vec![],
            external_deps: vec![],
            unresolved_imports: vec![],
            unparsed_files: vec![],
        };
        let err = DependencyGraph::deserialize(bad_to).unwrap_err();
        assert_eq!(
            err,
            GraphError::InvalidEdgeIndex {
                from: 0,
                to: 5,
                node_count: 1
            }
        );
    }

    #[test]
    fn test_type_only_filtering_and_shortest_distance_bfs() {
        let mut graph = DependencyGraph::new();
        let a = graph.add_file(PathBuf::from("src/a.ts"), false);
        let b = graph.add_file(PathBuf::from("src/b.ts"), false);
        let c = graph.add_file(PathBuf::from("src/c.ts"), false);
        let d = graph.add_file(PathBuf::from("src/d.spec.ts"), true);
        let t = graph.add_file(PathBuf::from("src/t.spec.ts"), true);

        // b -> a (Direct), c -> b (Direct), d -> c (Direct), d -> a (Direct shortcut)
        graph.add_dependency(b, a);
        graph.add_dependency(c, b);
        graph.add_dependency(d, c);
        graph.add_dependency(d, a);

        // t -> a (TypeOnly)
        graph.add_dependency_with_data(
            t,
            a,
            EdgeData {
                kind: EdgeKind::TypeOnly,
                symbols: SymbolSet::Named(vec!["Foo".into()]),
            },
        );

        // When ignore_type_only = true, t is excluded and shortest distance to d is 1 (via shortcut)
        let filtered = graph.get_transitive_dependents_filtered(&[a], true);
        assert_eq!(filtered.get(&a), Some(&0));
        assert_eq!(filtered.get(&b), Some(&1));
        assert_eq!(filtered.get(&c), Some(&2));
        assert_eq!(filtered.get(&d), Some(&1));
        assert!(!filtered.contains_key(&t));

        // When ignore_type_only = false, t is included at distance 1
        let unfiltered = graph.get_transitive_dependents_filtered(&[a], false);
        assert_eq!(unfiltered.get(&t), Some(&1));

        // Upgrading TypeOnly edge with Direct edge + merging symbols
        graph.add_dependency_with_data(
            t,
            a,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::Named(vec!["bar".into(), "Foo".into()]),
            },
        );
        let filtered_after = graph.get_transitive_dependents_filtered(&[a], true);
        assert_eq!(filtered_after.get(&t), Some(&1));
        let t_edges = graph.get_dependencies_with_edges(t);
        assert_eq!(t_edges[0].1.kind, EdgeKind::Direct);
        assert_eq!(
            t_edges[0].1.symbols,
            SymbolSet::Named(vec!["Foo".into(), "bar".into()])
        );
    }

    #[test]
    fn test_stale_files_subsecond_mtime_and_blake3() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();

        let rel_a = PathBuf::from("src/a.ts");
        let rel_b = PathBuf::from("src/b.ts");
        let abs_a = root.join(&rel_a);
        let abs_b = root.join(&rel_b);

        fs::write(&abs_a, "export const a = 1;").unwrap();
        fs::write(&abs_b, "export const b = 2;").unwrap();

        let t_initial = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 100_000_000);
        OpenOptions::new()
            .write(true)
            .open(&abs_a)
            .unwrap()
            .set_modified(t_initial)
            .unwrap();
        OpenOptions::new()
            .write(true)
            .open(&abs_b)
            .unwrap()
            .set_modified(t_initial)
            .unwrap();

        let mut graph = DependencyGraph::new();
        graph.add_file_node(FileNode::from_disk(
            root,
            rel_a.clone(),
            false,
            NodeKind::Source,
        ));
        graph.add_file_node(FileNode::from_disk(
            root,
            rel_b.clone(),
            false,
            NodeKind::Source,
        ));

        // Unchanged -> no stale files
        assert!(graph.get_stale_files(root).is_empty());

        // Touch `a.ts` with sub-second mtime change but IDENTICAL content -> NOT stale (blake3 matches)
        let t_subsec_touch = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 400_000_000);
        OpenOptions::new()
            .write(true)
            .open(&abs_a)
            .unwrap()
            .set_modified(t_subsec_touch)
            .unwrap();
        assert!(graph.get_stale_files(root).is_empty());

        // Modify `b.ts` with same length & same mtime_secs, different sub-second nanos -> IS stale
        fs::write(&abs_b, "export const b = 9;").unwrap();
        let t_subsec_edit = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 700_000_000);
        OpenOptions::new()
            .write(true)
            .open(&abs_b)
            .unwrap()
            .set_modified(t_subsec_edit)
            .unwrap();
        let stale = graph.get_stale_files(root);
        assert_eq!(stale, vec![rel_b.clone()]);

        // Missing/deleted file is NOT reported as stale by get_stale_files
        fs::remove_file(&abs_b).unwrap();
        assert!(graph.get_stale_files(root).is_empty());
    }

    #[test]
    fn test_normalize_and_relative_lookup() {
        assert_eq!(
            DependencyGraph::normalize_rel_path(Path::new("./src/utils/../a.ts")),
            PathBuf::from("src/a.ts")
        );
        assert_eq!(
            DependencyGraph::normalize_rel_path(Path::new("src\\components\\Button.tsx")),
            PathBuf::from("src/components/Button.tsx")
        );
        assert_eq!(
            DependencyGraph::normalize_rel_path(Path::new("/test/sub/../a.ts")),
            PathBuf::from("/test/a.ts")
        );

        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("packages/app/src")).unwrap();
        fs::write(root.join("packages/app/src/index.ts"), "export {};").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/index.ts"), "export {};").unwrap();

        let mut graph = DependencyGraph::new();
        let pkg_id = graph.add_file(PathBuf::from("packages/app/src/index.ts"), false);
        let root_src_id = graph.add_file(PathBuf::from("src/index.ts"), false);

        assert_eq!(
            graph.get_file_id_relative(root, &root.join("packages/app/src/index.ts")),
            Some(pkg_id)
        );
        assert_eq!(
            graph.get_file_id_relative(root, &root.join("src/index.ts")),
            Some(root_src_id)
        );
        assert_eq!(
            graph.get_file_id_relative(root, Path::new("/other/root/packages/app/src/index.ts")),
            None
        );

        // Unknown-root suffix fallback should pick the longest relative match
        assert_eq!(
            graph.get_file_id(Path::new("/unknown/root/packages/app/src/index.ts")),
            Some(pkg_id)
        );
    }

    #[test]
    fn test_refresh_and_get_stale_files_updates_mtime_in_place() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();

        let rel_a = PathBuf::from("src/a.ts");
        let rel_b = PathBuf::from("src/b.ts");
        let abs_a = root.join(&rel_a);
        let abs_b = root.join(&rel_b);

        fs::write(&abs_a, "export const a = 1;").unwrap();
        fs::write(&abs_b, "export const b = 2;").unwrap();

        let t_initial = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 100_000_000);
        OpenOptions::new()
            .write(true)
            .open(&abs_a)
            .unwrap()
            .set_modified(t_initial)
            .unwrap();
        OpenOptions::new()
            .write(true)
            .open(&abs_b)
            .unwrap()
            .set_modified(t_initial)
            .unwrap();

        let mut graph = DependencyGraph::new();
        let id_a = graph.add_file_node(FileNode::from_disk(
            root,
            rel_a.clone(),
            false,
            NodeKind::Source,
        ));
        graph.add_file_node(FileNode::from_disk(
            root,
            rel_b.clone(),
            false,
            NodeKind::Source,
        ));

        // Clean initial state
        let (stale, refreshed) = graph.refresh_and_get_stale_files(root);
        assert!(stale.is_empty());
        assert!(!refreshed);

        // Touch `a.ts` without changing content -> mtime refreshed in-place, not stale
        let t_touched = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_050, 500_000_000);
        OpenOptions::new()
            .write(true)
            .open(&abs_a)
            .unwrap()
            .set_modified(t_touched)
            .unwrap();
        let disk_meta_a = fs::metadata(&abs_a).unwrap();
        let disk_dur_a = disk_meta_a
            .modified()
            .unwrap()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();

        let (stale, refreshed) = graph.refresh_and_get_stale_files(root);
        assert!(stale.is_empty());
        assert!(refreshed);
        let node_a = graph.get_file_node(id_a).unwrap();
        assert_eq!(node_a.mtime_secs, disk_dur_a.as_secs());
        assert_eq!(node_a.mtime_nanos, disk_dur_a.subsec_nanos());
        assert_eq!(node_a.size, disk_meta_a.len());

        // Immediate second call sees matching mtime -> metadata_refreshed == false
        let (stale, refreshed) = graph.refresh_and_get_stale_files(root);
        assert!(stale.is_empty());
        assert!(!refreshed);

        // Edit both `b.ts` and `a.ts` -> returned stale paths are sorted
        fs::write(&abs_b, "export const b = 99;").unwrap();
        fs::write(&abs_a, "export const a = 42;").unwrap();
        let t_edited = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_100, 250_000_000);
        OpenOptions::new()
            .write(true)
            .open(&abs_a)
            .unwrap()
            .set_modified(t_edited)
            .unwrap();
        OpenOptions::new()
            .write(true)
            .open(&abs_b)
            .unwrap()
            .set_modified(t_edited)
            .unwrap();

        let (stale, refreshed) = graph.refresh_and_get_stale_files(root);
        assert_eq!(stale, vec![rel_a.clone(), rel_b.clone()]);
        assert!(!refreshed);

        // Deleted file is skipped rather than reported as stale
        fs::remove_file(&abs_b).unwrap();
        let (stale, refreshed) = graph.refresh_and_get_stale_files(root);
        assert_eq!(stale, vec![rel_a]);
        assert!(!refreshed);
    }

    #[test]
    fn test_get_file_id_exact_and_relative_lookup_fast_miss() {
        let mut graph = DependencyGraph::new();
        let a_id = graph.add_file(PathBuf::from("src/a.ts"), false);
        let pkg_id = graph.add_file(PathBuf::from("packages/app/src/index.ts"), false);
        let abs_id = graph.add_file(PathBuf::from("/abs/only/file.ts"), false);

        // Exact and normalized O(1) hits
        assert_eq!(graph.get_file_id_exact(Path::new("src/a.ts")), Some(a_id));
        assert_eq!(
            graph.get_file_id_exact(Path::new("./src/utils/../a.ts")),
            Some(a_id)
        );
        assert_eq!(graph.get_file_id_exact(Path::new("src\\a.ts")), Some(a_id));

        // Exact lookup performs no suffix scan for absolute paths
        assert_eq!(
            graph.get_file_id_exact(Path::new("/unknown/root/packages/app/src/index.ts")),
            None
        );
        // Full get_file_id still performs suffix scan for absolute paths
        assert_eq!(
            graph.get_file_id(Path::new("/unknown/root/packages/app/src/index.ts")),
            Some(pkg_id)
        );

        // Relative misses skip O(V) suffix scans in both get_file_id_exact and get_file_id
        assert_eq!(graph.get_file_id_exact(Path::new("docs/page_0.md")), None);
        assert_eq!(graph.get_file_id(Path::new("docs/page_0.md")), None);
        assert_eq!(graph.get_file_id(Path::new("file.ts")), None);
        assert_eq!(
            graph.get_file_id_exact(Path::new("/abs/only/file.ts")),
            Some(abs_id)
        );
    }

    #[test]
    fn test_serialize_uses_cache_version_4() {
        // 4 added the list of files that failed to parse.
        assert_eq!(crate::cache::CACHE_VERSION, 4);
        let graph = DependencyGraph::new();
        assert_eq!(graph.serialize().version, 4);
    }
}
