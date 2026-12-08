use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use ignore::WalkBuilder;
use rayon::prelude::*;
use thiserror::Error;

use crate::barrel::BarrelAnalyzer;
use crate::config::Config;
use crate::frontend::FrontendRegistry;
use crate::graph::{DependencyGraph, EdgeData, EdgeKind, FileId, FileNode, NodeKind, SymbolSet};
use crate::parser::{self, FileExports, ImportInfo, ImportType, ParsedFile};
use crate::resolver::{PathResolver, ResolveOutcome};

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum BuildError {
    #[error("Failed to walk directory: {0}")]
    WalkError(String),
    #[error("Failed to build graph: {0}")]
    GraphError(String),
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct IncrementalUpdate {
    pub updated_count: usize,
    pub deleted_dependents: HashSet<PathBuf>,
}

struct ParsedEntry {
    rel_path: PathBuf,
    node: FileNode,
    parsed: ParsedFile,
    is_supported: bool,
}

pub struct GraphBuilder {
    root: PathBuf,
    config: Config,
    resolver: Arc<PathResolver>,
    registry: FrontendRegistry,
}

impl GraphBuilder {
    pub fn new(root: PathBuf, config: Config) -> Self {
        let canonical_root = std::fs::canonicalize(&root).unwrap_or(root);
        let resolver = Arc::new(PathResolver::with_extensions(
            canonical_root.clone(),
            config.extensions.clone(),
            config.asset_extensions.clone(),
        ));
        let registry = FrontendRegistry::with_default_js_ts(resolver.clone(), &config);

        Self {
            root: canonical_root,
            config,
            resolver,
            registry,
        }
    }

    pub fn with_registry(
        root: PathBuf,
        config: Config,
        resolver: Arc<PathResolver>,
        registry: FrontendRegistry,
    ) -> Self {
        let canonical_root = std::fs::canonicalize(&root).unwrap_or(root);

        Self {
            root: canonical_root,
            config,
            resolver,
            registry,
        }
    }

    pub fn registry(&self) -> &FrontendRegistry {
        &self.registry
    }

    pub fn resolver(&self) -> &Arc<PathResolver> {
        &self.resolver
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn config_and_tsconfig_hash(&self) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&self.config.fingerprint());
        hasher.update(&self.resolver.tsconfig_fingerprint());
        *hasher.finalize().as_bytes()
    }

    pub fn discover_files(&self) -> Result<Vec<PathBuf>, BuildError> {
        let mut files = Vec::new();
        let walk_root = self.root.clone();
        let filter_config = self.config.clone();

        let walker = WalkBuilder::new(&self.root)
            .hidden(true)
            .git_ignore(true)
            .filter_entry(move |entry| {
                if entry.depth() == 0 {
                    return true;
                }

                let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
                if is_dir
                    && let Some(name) = entry.file_name().to_str()
                    && matches!(
                        name,
                        "node_modules" | "dist" | "build" | ".git" | "coverage" | ".scopetest"
                    )
                {
                    return false;
                }

                let rel = entry
                    .path()
                    .strip_prefix(&walk_root)
                    .unwrap_or(entry.path());
                let norm_rel = DependencyGraph::normalize_rel_path(rel);
                if filter_config.should_ignore(&norm_rel) {
                    return false;
                }

                if is_dir && filter_config.should_ignore(&norm_rel.join("__scopetest_dir_probe__"))
                {
                    return false;
                }

                true
            })
            .build();

        for entry in walker {
            let entry = entry.map_err(|e| BuildError::WalkError(e.to_string()))?;
            let path = entry.path();

            if !path.is_file() {
                continue;
            }

            let rel = path.strip_prefix(&self.root).unwrap_or(path);
            let norm_rel = DependencyGraph::normalize_rel_path(rel);

            if !(self.registry.is_supported(&norm_rel)
                || self.config.is_supported_extension(&norm_rel)
                || self.config.is_asset_extension(&norm_rel))
            {
                continue;
            }

            if self.config.should_ignore(&norm_rel) {
                continue;
            }

            files.push(norm_rel);
        }

        files.sort();
        files.dedup();
        Ok(files)
    }

    pub fn build(&self) -> Result<DependencyGraph, BuildError> {
        let files = self.discover_files()?;
        let parsed_entries = self.read_and_parse_files(&files);

        let mut graph = DependencyGraph::new();
        graph.set_config_hash(self.config_and_tsconfig_hash());

        let mut exports_map: HashMap<PathBuf, FileExports> = HashMap::new();
        let mut files_with_imports: Vec<(PathBuf, Vec<ImportInfo>)> =
            Vec::with_capacity(parsed_entries.len());

        for entry in parsed_entries {
            graph.add_file_node(entry.node);
            if entry.is_supported {
                exports_map.insert(entry.rel_path.clone(), entry.parsed.exports);
                if !entry.parsed.imports.is_empty() {
                    files_with_imports.push((entry.rel_path, entry.parsed.imports));
                }
            }
        }

        let mut analyzer = BarrelAnalyzer::with_resolver(
            self.resolver.clone(),
            self.config.barrel_filenames.clone(),
        );
        analyzer.seed_parsed_exports(exports_map);

        let resolved_files = self.resolve_imports_parallel(files_with_imports);
        for (file_rel, resolved_imports) in resolved_files {
            self.apply_file_resolutions(&mut graph, &mut analyzer, &file_rel, resolved_imports);
        }

        crate::frameworks::apply_framework_edges(
            &self.root,
            &self.config,
            &mut graph,
            &self.resolver,
        );

        Ok(graph)
    }

    pub fn update_incremental(
        &self,
        graph: &mut DependencyGraph,
    ) -> Result<IncrementalUpdate, BuildError> {
        let current_files = self.discover_files()?;
        let current_set: HashSet<PathBuf> = current_files.iter().cloned().collect();
        let existing_set: HashSet<PathBuf> = graph
            .get_all_paths()
            .into_iter()
            .map(|p| DependencyGraph::normalize_rel_path(&p))
            .collect();

        let stale_existing: Vec<PathBuf> = graph
            .get_stale_files(&self.root)
            .into_iter()
            .map(|p| DependencyGraph::normalize_rel_path(&p))
            .filter(|p| {
                current_set.contains(p)
                    || (graph
                        .get_file_id(p)
                        .and_then(|id| graph.get_file_node(id))
                        .is_some_and(|n| n.kind == NodeKind::Asset)
                        && self.root.join(p).exists())
            })
            .collect();

        let new_files: Vec<PathBuf> = current_files
            .iter()
            .filter(|f| !existing_set.contains(*f))
            .cloned()
            .collect();

        let deleted_files: Vec<PathBuf> = existing_set
            .iter()
            .filter(|f| {
                if current_set.contains(*f) {
                    return false;
                }
                // Preserve framework-added asset nodes (e.g. .snap, Angular .html) while they still exist on disk.
                let is_existing_framework_asset = graph
                    .get_file_id(f)
                    .and_then(|id| graph.get_file_node(id))
                    .is_some_and(|n| n.kind == NodeKind::Asset)
                    && self.root.join(f).exists();
                !is_existing_framework_asset
            })
            .cloned()
            .collect();

        if stale_existing.is_empty() && new_files.is_empty() && deleted_files.is_empty() {
            return Ok(IncrementalUpdate::default());
        }

        // Collect transitive dependents of deleted files BEFORE removing them from the graph.
        let mut deleted_ids: Vec<FileId> = Vec::new();
        let mut deleted_dep_seeds: Vec<FileId> = Vec::new();
        for del_path in &deleted_files {
            if let Some(id) = graph.get_file_id_relative(&self.root, del_path) {
                deleted_ids.push(id);
                deleted_dep_seeds.push(id);
            }
        }
        let deleted_barrel_importers =
            self.collect_barrel_importers_for(graph, &deleted_files, &current_set);
        for imp_path in &deleted_barrel_importers {
            if let Some(imp_id) = graph.get_file_id_relative(&self.root, imp_path) {
                deleted_dep_seeds.push(imp_id);
            }
        }

        let deleted_id_set: HashSet<FileId> = deleted_ids.iter().copied().collect();
        let deleted_dependents: HashSet<PathBuf> = graph
            .get_transitive_dependents(&deleted_dep_seeds)
            .into_iter()
            .filter(|id| !deleted_id_set.contains(id))
            .filter_map(|id| graph.get_file_path(id).map(Path::to_path_buf))
            .collect();

        // Collect all importers of stale or deleted barrel files before mutating the graph.
        let barrel_triggers: Vec<PathBuf> = stale_existing
            .iter()
            .chain(deleted_files.iter())
            .cloned()
            .collect();
        let affected_barrel_importers =
            self.collect_barrel_importers_for(graph, &barrel_triggers, &current_set);

        for id in deleted_ids {
            graph.remove_file(id);
        }

        let mut reparse_set: HashSet<PathBuf> = HashSet::new();
        reparse_set.extend(stale_existing);
        reparse_set.extend(new_files);
        reparse_set.extend(affected_barrel_importers);

        let mut files_to_reparse: Vec<PathBuf> = reparse_set.into_iter().collect();
        files_to_reparse.sort();

        let updated_count = files_to_reparse.len() + deleted_files.len();

        let parsed_entries = self.read_and_parse_files(&files_to_reparse);
        let mut exports_map: HashMap<PathBuf, FileExports> = HashMap::new();
        let mut files_with_imports: Vec<(PathBuf, Vec<ImportInfo>)> =
            Vec::with_capacity(parsed_entries.len());

        for entry in parsed_entries {
            if graph.contains_file(&entry.rel_path) {
                graph.update_file_node(entry.node);
                graph.clear_barrel_importers_for(&entry.rel_path);
            } else {
                graph.add_file_node(entry.node);
            }

            if entry.is_supported {
                exports_map.insert(entry.rel_path.clone(), entry.parsed.exports);
                files_with_imports.push((entry.rel_path, entry.parsed.imports));
            } else {
                graph.set_external_deps(entry.rel_path.clone(), Vec::new());
                graph.set_unresolved_imports(entry.rel_path, Vec::new());
            }
        }

        let mut analyzer = BarrelAnalyzer::with_resolver(
            self.resolver.clone(),
            self.config.barrel_filenames.clone(),
        );
        analyzer.seed_parsed_exports(exports_map);

        let resolved_files = self.resolve_imports_parallel(files_with_imports);
        for (file_rel, resolved_imports) in resolved_files {
            self.apply_file_resolutions(graph, &mut analyzer, &file_rel, resolved_imports);
        }

        crate::frameworks::apply_framework_edges(&self.root, &self.config, graph, &self.resolver);

        graph.set_config_hash(self.config_and_tsconfig_hash());

        Ok(IncrementalUpdate {
            updated_count,
            deleted_dependents,
        })
    }

    fn collect_barrel_importers_for(
        &self,
        graph: &DependencyGraph,
        triggers: &[PathBuf],
        current_set: &HashSet<PathBuf>,
    ) -> HashSet<PathBuf> {
        let mut affected_importers = HashSet::new();
        let mut queued_barrels = HashSet::new();
        let mut queue = VecDeque::new();

        for path in triggers {
            if (graph.barrel_importers().contains_key(path)
                || self.registry.is_barrel_filename(path)
                || self.config.is_barrel_filename(path))
                && queued_barrels.insert(path.clone())
            {
                queue.push_back(path.clone());
            }
        }

        while let Some(barrel_path) = queue.pop_front() {
            if let Some(importers) = graph.get_barrel_importers(&barrel_path) {
                for imp in importers {
                    if current_set.contains(imp) {
                        affected_importers.insert(imp.clone());
                    }
                }
            }

            if let Some(barrel_id) = graph.get_file_id_relative(&self.root, &barrel_path) {
                for dep_id in graph.get_dependents(barrel_id) {
                    if let Some(dep_path) = graph.get_file_path(dep_id) {
                        let dep_path = dep_path.to_path_buf();
                        if (graph.barrel_importers().contains_key(&dep_path)
                            || self.registry.is_barrel_filename(&dep_path)
                            || self.config.is_barrel_filename(&dep_path))
                            && queued_barrels.insert(dep_path.clone())
                        {
                            queue.push_back(dep_path);
                        }
                    }
                }
            }
        }

        affected_importers
    }

    fn read_and_parse_files(&self, rel_files: &[PathBuf]) -> Vec<ParsedEntry> {
        rel_files
            .par_iter()
            .filter_map(|rel_path| {
                let norm_rel = DependencyGraph::normalize_rel_path(rel_path);
                let abs_path = self.root.join(&norm_rel);
                let FileReadData {
                    bytes,
                    mtime_secs,
                    mtime_nanos,
                    size,
                    content_hash,
                } = match read_file_and_metadata(&abs_path) {
                    Ok(data) => data,
                    Err(e) => {
                        eprintln!("Warning: Failed to read {}: {}", norm_rel.display(), e);
                        return None;
                    }
                };

                let is_supported = self.registry.is_supported(&norm_rel)
                    || self.config.is_supported_extension(&norm_rel);
                let (is_test, kind, parsed) = if is_supported {
                    let is_test = self.config.is_test_file(&norm_rel);
                    let kind = if is_test {
                        NodeKind::Test
                    } else {
                        NodeKind::Source
                    };
                    let text = String::from_utf8_lossy(&bytes);
                    let parsed = match self
                        .registry
                        .parse_file(&norm_rel, &text)
                        .unwrap_or_else(|| parser::parse_source_full(&text, &abs_path))
                    {
                        Ok(p) => p,
                        Err(e) => {
                            eprintln!("Warning: Failed to parse {}: {}", norm_rel.display(), e);
                            ParsedFile::default()
                        }
                    };
                    (is_test, kind, parsed)
                } else {
                    (false, NodeKind::Asset, ParsedFile::default())
                };

                let node = FileNode::with_metadata(
                    norm_rel.clone(),
                    is_test,
                    kind,
                    mtime_secs,
                    mtime_nanos,
                    size,
                    content_hash,
                );

                Some(ParsedEntry {
                    rel_path: norm_rel,
                    node,
                    parsed,
                    is_supported,
                })
            })
            .collect()
    }

    fn resolve_imports_parallel(
        &self,
        files_with_imports: Vec<(PathBuf, Vec<ImportInfo>)>,
    ) -> Vec<(PathBuf, Vec<(ImportInfo, ResolveOutcome)>)> {
        files_with_imports
            .into_par_iter()
            .map(|(rel_path, imports)| {
                let abs_path = self.root.join(&rel_path);
                let resolved = imports
                    .into_iter()
                    .map(|import| {
                        let outcome = self.registry.resolve_import(&abs_path, &import.source);
                        (import, outcome)
                    })
                    .collect();
                (rel_path, resolved)
            })
            .collect()
    }

    fn apply_file_resolutions(
        &self,
        graph: &mut DependencyGraph,
        analyzer: &mut BarrelAnalyzer,
        file_rel: &Path,
        resolved_imports: Vec<(ImportInfo, ResolveOutcome)>,
    ) {
        let Some(from_id) = graph.get_file_id_relative(&self.root, file_rel) else {
            return;
        };

        let mut external_deps = Vec::new();
        let mut unresolved_imports = Vec::new();

        for (import, outcome) in resolved_imports {
            match outcome {
                ResolveOutcome::External(pkg_name) => {
                    external_deps.push(pkg_name);
                }
                ResolveOutcome::Unresolved(specifier) => {
                    unresolved_imports.push(specifier);
                }
                ResolveOutcome::Internal(target_rel) => {
                    let target_rel = DependencyGraph::normalize_rel_path(&target_rel);
                    let to_id = graph.get_file_id_relative(&self.root, &target_rel);

                    let target_is_asset = to_id
                        .and_then(|id| graph.get_file_node(id))
                        .is_some_and(|node| node.kind == NodeKind::Asset);

                    if target_is_asset {
                        if let Some(tid) = to_id {
                            graph.add_dependency_with_data(
                                from_id,
                                tid,
                                EdgeData {
                                    kind: EdgeKind::Asset,
                                    symbols: SymbolSet::All,
                                },
                            );
                        }
                        continue;
                    }

                    let has_specific_targets = !import.named_imports.is_empty()
                        || !import.type_only_named_imports.is_empty()
                        || import.has_default;

                    if self.config.expand_barrels
                        && !import.is_namespace
                        && has_specific_targets
                        && analyzer.check_and_cache_barrel(&target_rel)
                    {
                        graph.add_barrel_importer(target_rel.clone(), file_rel.to_path_buf());

                        let mut requested: Vec<(String, bool)> = Vec::new();
                        let mut seen_names: HashSet<String> = HashSet::new();

                        for name in &import.named_imports {
                            if seen_names.insert(name.clone()) {
                                requested.push((name.clone(), import.is_type_only));
                            }
                        }
                        for name in &import.type_only_named_imports {
                            if seen_names.insert(name.clone()) {
                                requested.push((name.clone(), true));
                            }
                        }
                        if import.has_default && seen_names.insert("default".to_string()) {
                            requested.push(("default".to_string(), import.is_type_only));
                        }

                        let requested_names: Vec<String> =
                            requested.iter().map(|(n, _)| n.clone()).collect();
                        let resolved_sources = analyzer
                            .resolve_barrel_imports_with_sources(&target_rel, &requested_names);
                        let barrel_info = analyzer.get_barrel_info(&target_rel);

                        let mut any_unresolved = requested.is_empty();
                        let mut any_resolved = false;

                        for (req_name, req_type_only) in &requested {
                            if let Some(exp) = resolved_sources.get(req_name) {
                                let leaf_symbol = exp
                                    .original_name
                                    .clone()
                                    .unwrap_or_else(|| req_name.clone());
                                let is_type = *req_type_only || exp.is_type_only;
                                let kind = if is_type {
                                    EdgeKind::TypeOnly
                                } else {
                                    EdgeKind::BarrelExpanded {
                                        via: target_rel.clone(),
                                    }
                                };

                                if let Some(leaf_id) =
                                    graph.get_file_id_relative(&self.root, &exp.source_path)
                                {
                                    graph.add_dependency_with_data(
                                        from_id,
                                        leaf_id,
                                        EdgeData {
                                            kind,
                                            symbols: SymbolSet::Named(vec![leaf_symbol]),
                                        },
                                    );
                                    any_resolved = true;
                                } else {
                                    any_unresolved = true;
                                }
                            } else {
                                any_unresolved = true;
                            }
                        }

                        if let Some(info) = barrel_info
                            && info.has_side_effects
                        {
                            let se_kind = if import.is_type_only {
                                EdgeKind::TypeOnly
                            } else {
                                EdgeKind::Direct
                            };
                            if info.has_local_side_effects
                                && let Some(barrel_id) = to_id
                            {
                                graph.add_dependency_with_data(
                                    from_id,
                                    barrel_id,
                                    EdgeData {
                                        kind: se_kind.clone(),
                                        symbols: SymbolSet::All,
                                    },
                                );
                            }
                            for se_target in &info.side_effect_targets {
                                if let Some(se_id) =
                                    graph.get_file_id_relative(&self.root, se_target)
                                {
                                    graph.add_dependency_with_data(
                                        from_id,
                                        se_id,
                                        EdgeData {
                                            kind: se_kind.clone(),
                                            symbols: SymbolSet::All,
                                        },
                                    );
                                }
                            }
                        }

                        if (any_unresolved || !any_resolved)
                            && let Some(barrel_id) = to_id
                        {
                            let kind = if import.is_type_only {
                                EdgeKind::TypeOnly
                            } else {
                                EdgeKind::Direct
                            };
                            let symbols = build_symbol_set(&import);
                            graph.add_dependency_with_data(
                                from_id,
                                barrel_id,
                                EdgeData { kind, symbols },
                            );
                        }

                        continue;
                    }

                    if let Some(tid) = to_id {
                        let kind = if import.is_type_only {
                            EdgeKind::TypeOnly
                        } else {
                            EdgeKind::Direct
                        };
                        let symbols = build_symbol_set(&import);
                        graph.add_dependency_with_data(from_id, tid, EdgeData { kind, symbols });
                    }
                }
            }
        }

        graph.set_external_deps(file_rel.to_path_buf(), external_deps);
        graph.set_unresolved_imports(file_rel.to_path_buf(), unresolved_imports);
    }
}

struct FileReadData {
    bytes: Vec<u8>,
    mtime_secs: u64,
    mtime_nanos: u32,
    size: u64,
    content_hash: [u8; 32],
}

fn read_file_and_metadata(abs_path: &Path) -> std::io::Result<FileReadData> {
    let mut file = File::open(abs_path)?;
    let meta = file.metadata()?;
    let (mtime_secs, mtime_nanos) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or((0, 0), |d| (d.as_secs(), d.subsec_nanos()));
    let size = meta.len();
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    file.read_to_end(&mut bytes)?;
    let content_hash = *blake3::hash(&bytes).as_bytes();
    Ok(FileReadData {
        bytes,
        mtime_secs,
        mtime_nanos,
        size,
        content_hash,
    })
}

fn build_symbol_set(import: &ImportInfo) -> SymbolSet {
    if !import.is_namespace
        && !import.has_default
        && import.import_type != ImportType::Require
        && import.import_type != ImportType::DynamicImport
        && (!import.named_imports.is_empty() || !import.type_only_named_imports.is_empty())
    {
        let mut names =
            Vec::with_capacity(import.named_imports.len() + import.type_only_named_imports.len());
        for name in import
            .named_imports
            .iter()
            .chain(import.type_only_named_imports.iter())
        {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        SymbolSet::Named(names)
    } else {
        SymbolSet::All
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::time::Duration;
    use tempfile::TempDir;

    fn bump_mtime(path: &Path, secs: u64, nanos: u32) {
        let ts = SystemTime::UNIX_EPOCH + Duration::new(secs, nanos);
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(ts)
            .unwrap();
    }

    #[test]
    fn test_discover_files() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(&src).unwrap();

        fs::write(src.join("a.ts"), "export const a = 1;").unwrap();
        fs::write(src.join("b.tsx"), "export const b = 2;").unwrap();
        fs::write(src.join("c.css"), "body {}").unwrap();
        fs::write(src.join("notes.md"), "# docs").unwrap();

        let builder = GraphBuilder::new(temp.path().to_path_buf(), Config::default());
        let files = builder.discover_files().unwrap();

        assert_eq!(
            files,
            vec![
                PathBuf::from("src/a.ts"),
                PathBuf::from("src/b.tsx"),
                PathBuf::from("src/c.css"),
            ]
        );
    }

    #[test]
    fn test_discover_files_prunes_ignored_directories() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(root.join("packages/app/node_modules/dep")).unwrap();
        fs::create_dir_all(root.join("dist")).unwrap();
        fs::create_dir_all(root.join("build")).unwrap();
        fs::create_dir_all(root.join(".git/hooks")).unwrap();
        fs::create_dir_all(root.join("coverage")).unwrap();
        fs::create_dir_all(root.join(".scopetest")).unwrap();
        fs::create_dir_all(root.join("src/generated")).unwrap();

        fs::write(root.join("src/ok.ts"), "export const ok = 1;").unwrap();
        fs::write(root.join("node_modules/pkg/index.ts"), "export {};").unwrap();
        fs::write(
            root.join("packages/app/node_modules/dep/x.ts"),
            "export {};",
        )
        .unwrap();
        fs::write(root.join("dist/bundle.js"), "export {};").unwrap();
        fs::write(root.join("build/out.ts"), "export {};").unwrap();
        fs::write(root.join(".git/hooks/pre.js"), "export {};").unwrap();
        fs::write(root.join("coverage/lcov.js"), "export {};").unwrap();
        fs::write(root.join(".scopetest/cache.json"), "{}").unwrap();
        fs::write(root.join("src/generated/types.ts"), "export {};").unwrap();

        let mut config = Config::default();
        config.ignore_patterns.push("**/generated/**".to_string());
        config.compile().unwrap();

        let builder = GraphBuilder::new(root.to_path_buf(), config);
        let files = builder.discover_files().unwrap();

        assert_eq!(files, vec![PathBuf::from("src/ok.ts")]);
    }

    #[test]
    fn test_build_graph() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(&src).unwrap();

        fs::write(src.join("a.ts"), r#"import { b } from './b';"#).unwrap();
        fs::write(src.join("b.ts"), "export const b = 1;").unwrap();
        fs::write(src.join("a.spec.ts"), r#"import { a } from './a';"#).unwrap();

        let builder = GraphBuilder::new(temp.path().to_path_buf(), Config::default());
        let graph = builder.build().unwrap();

        assert_eq!(graph.file_count(), 3);
        assert!(graph.edge_count() > 0);
        assert_eq!(graph.config_hash(), builder.config_and_tsconfig_hash());
        assert!(graph.contains_file(Path::new("src/a.ts")));
        assert!(graph.contains_file(Path::new("src/a.spec.ts")));
    }

    #[test]
    fn test_build_tracks_assets_type_only_external_and_unresolved() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(&src).unwrap();

        fs::write(src.join("styles.css"), ".btn { color: red; }").unwrap();
        fs::write(
            src.join("types.ts"),
            "export interface Props { id: string; }",
        )
        .unwrap();
        fs::write(
            src.join("app.ts"),
            r#"
import './styles.css';
import type { Props } from './types';
import React from 'react';
import { ghost } from './missing';
export const app = (p: Props) => [React, p, ghost];
"#,
        )
        .unwrap();
        fs::write(src.join("app.spec.ts"), r#"import { app } from './app';"#).unwrap();

        let builder = GraphBuilder::new(temp.path().to_path_buf(), Config::default());
        let graph = builder.build().unwrap();

        let css_id = graph.get_file_id(Path::new("src/styles.css")).unwrap();
        assert_eq!(graph.get_file_node(css_id).unwrap().kind, NodeKind::Asset);

        let types_id = graph.get_file_id(Path::new("src/types.ts")).unwrap();
        let app_id = graph.get_file_id(Path::new("src/app.ts")).unwrap();

        let edges = graph.get_dependencies_with_edges(app_id);
        let css_edge = edges.iter().find(|(id, _)| *id == css_id).unwrap().1;
        assert_eq!(css_edge.kind, EdgeKind::Asset);

        let types_edge = edges.iter().find(|(id, _)| *id == types_id).unwrap().1;
        assert_eq!(types_edge.kind, EdgeKind::TypeOnly);

        assert_eq!(
            graph.get_external_deps(Path::new("src/app.ts")),
            &["react".to_string()]
        );
        assert_eq!(
            graph.get_unresolved_imports(Path::new("src/app.ts")),
            &["./missing".to_string()]
        );
    }

    #[test]
    fn test_incremental_update() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(&src).unwrap();

        fs::write(src.join("a.ts"), "export const a = 1;").unwrap();
        fs::write(src.join("b.ts"), "export const b = 2;").unwrap();

        let builder = GraphBuilder::new(temp.path().to_path_buf(), Config::default());
        let mut graph = builder.build().unwrap();

        assert_eq!(graph.file_count(), 2);

        fs::write(src.join("c.ts"), r#"import { a } from './a';"#).unwrap();

        let update = builder.update_incremental(&mut graph).unwrap();

        assert_eq!(update.updated_count, 1);
        assert!(update.deleted_dependents.is_empty());
        assert_eq!(graph.file_count(), 3);
        assert!(graph.contains_file(&src.join("c.ts")));
    }

    #[test]
    fn test_incremental_detects_modified_file() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(&src).unwrap();

        fs::write(src.join("a.ts"), "export const a = 1;").unwrap();
        fs::write(src.join("b.ts"), "export const b = 2;").unwrap();
        bump_mtime(&src.join("b.ts"), 1_700_000_000, 100_000_000);

        let builder = GraphBuilder::new(temp.path().to_path_buf(), Config::default());
        let mut graph = builder.build().unwrap();

        assert_eq!(graph.edge_count(), 0);

        // Modify b.ts with sub-second mtime change and different content
        fs::write(
            src.join("b.ts"),
            r#"import { a } from './a'; export const b = a;"#,
        )
        .unwrap();
        bump_mtime(&src.join("b.ts"), 1_700_000_000, 200_000_000);

        let update = builder.update_incremental(&mut graph).unwrap();

        assert!(update.updated_count > 0, "should detect modified file");
        assert_eq!(graph.file_count(), 2);
        assert!(
            graph.edge_count() > 0,
            "should have new dependency edge after modification"
        );
    }

    #[test]
    fn test_incremental_detects_deleted_file() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(&src).unwrap();

        fs::write(src.join("a.ts"), "export const a = 1;").unwrap();
        fs::write(src.join("b.ts"), "export const b = 2;").unwrap();

        let builder = GraphBuilder::new(temp.path().to_path_buf(), Config::default());
        let mut graph = builder.build().unwrap();

        assert_eq!(graph.file_count(), 2);

        fs::remove_file(src.join("b.ts")).unwrap();

        let update = builder.update_incremental(&mut graph).unwrap();

        assert!(update.updated_count > 0, "should detect deleted file");
        assert_eq!(graph.file_count(), 1);
        assert!(!graph.contains_file(&src.join("b.ts")));
    }

    #[test]
    fn test_incremental_no_changes_returns_zero() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(&src).unwrap();

        fs::write(src.join("a.ts"), "export const a = 1;").unwrap();

        let builder = GraphBuilder::new(temp.path().to_path_buf(), Config::default());
        let mut graph = builder.build().unwrap();

        let update = builder.update_incremental(&mut graph).unwrap();

        assert_eq!(update.updated_count, 0, "no changes should return 0");
        assert!(update.deleted_dependents.is_empty());
    }

    #[test]
    fn test_incremental_updates_dependencies_after_edit() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(&src).unwrap();

        fs::write(src.join("a.ts"), "export const a = 1;").unwrap();
        fs::write(src.join("b.ts"), "export const b = 2;").unwrap();
        fs::write(src.join("test.spec.ts"), r#"import { b } from './b';"#).unwrap();
        bump_mtime(&src.join("test.spec.ts"), 1_700_000_000, 100_000_000);

        let builder = GraphBuilder::new(temp.path().to_path_buf(), Config::default());
        let mut graph = builder.build().unwrap();

        let test_id = graph
            .get_file_id(&std::fs::canonicalize(src.join("test.spec.ts")).unwrap())
            .unwrap();
        let a_id = graph
            .get_file_id(&std::fs::canonicalize(src.join("a.ts")).unwrap())
            .unwrap();
        let b_id = graph
            .get_file_id(&std::fs::canonicalize(src.join("b.ts")).unwrap())
            .unwrap();
        assert!(!graph.get_dependencies(test_id).contains(&a_id));
        assert!(graph.get_dependencies(test_id).contains(&b_id));

        // Change test to import from a instead of b
        fs::write(src.join("test.spec.ts"), r#"import { a } from './a';"#).unwrap();
        bump_mtime(&src.join("test.spec.ts"), 1_700_000_000, 200_000_000);

        let update = builder.update_incremental(&mut graph).unwrap();
        assert!(update.updated_count > 0);

        let deps_after = graph.get_dependencies(test_id);
        assert!(
            deps_after.contains(&a_id),
            "test should depend on a.ts after edit"
        );
        assert!(
            !deps_after.contains(&b_id),
            "test should no longer depend on b.ts after edit"
        );
    }

    #[test]
    fn test_incremental_barrel_edit_propagates_to_importer() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(&src).unwrap();

        fs::write(src.join("a.ts"), "export const widget = 'A';").unwrap();
        fs::write(src.join("b.ts"), "export const widget = 'B';").unwrap();
        fs::write(src.join("index.ts"), "export { widget } from './a';").unwrap();
        fs::write(
            src.join("app.spec.ts"),
            "import { widget } from './index';\nexport const v = widget;\n",
        )
        .unwrap();
        bump_mtime(&src.join("index.ts"), 1_700_000_000, 100_000_000);

        let builder = GraphBuilder::new(temp.path().to_path_buf(), Config::default());
        let mut graph = builder.build().unwrap();

        let a_id = graph.get_file_id(Path::new("src/a.ts")).unwrap();
        let b_id = graph.get_file_id(Path::new("src/b.ts")).unwrap();
        let app_id = graph.get_file_id(Path::new("src/app.spec.ts")).unwrap();

        assert!(graph.get_dependencies(app_id).contains(&a_id));
        assert!(!graph.get_dependencies(app_id).contains(&b_id));
        assert!(
            graph
                .get_barrel_importers(Path::new("src/index.ts"))
                .is_some_and(|set| set.contains(Path::new("src/app.spec.ts")))
        );

        // Retarget barrel export from ./a to ./b without touching app.spec.ts
        fs::write(src.join("index.ts"), "export { widget } from './b';").unwrap();
        bump_mtime(&src.join("index.ts"), 1_700_000_000, 300_000_000);

        let update = builder.update_incremental(&mut graph).unwrap();
        assert!(
            update.updated_count >= 2,
            "expected both barrel and importer to be updated, got {}",
            update.updated_count
        );

        let deps_after = graph.get_dependencies(app_id);
        assert!(
            deps_after.contains(&b_id),
            "app.spec.ts should now depend on b.ts via updated barrel"
        );
        assert!(
            !deps_after.contains(&a_id),
            "app.spec.ts should no longer depend on a.ts"
        );
    }

    #[test]
    fn test_incremental_deleted_file_returns_deleted_dependents_without_corrupting_graph() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(&src).unwrap();

        fs::write(src.join("leaf.ts"), "export const leaf = 1;").unwrap();
        fs::write(
            src.join("mid.ts"),
            "import { leaf } from './leaf'; export const mid = leaf;",
        )
        .unwrap();
        fs::write(
            src.join("mid.spec.ts"),
            "import { mid } from './mid'; export const t = mid;",
        )
        .unwrap();
        fs::write(src.join("unrelated.spec.ts"), "export const u = 1;").unwrap();

        let builder = GraphBuilder::new(temp.path().to_path_buf(), Config::default());
        let mut graph = builder.build().unwrap();

        assert_eq!(graph.file_count(), 4);

        fs::remove_file(src.join("leaf.ts")).unwrap();

        let update = builder.update_incremental(&mut graph).unwrap();
        assert_eq!(update.updated_count, 1);
        assert!(update.deleted_dependents.contains(Path::new("src/mid.ts")));
        assert!(
            update
                .deleted_dependents
                .contains(Path::new("src/mid.spec.ts"))
        );
        assert!(!update.deleted_dependents.contains(Path::new("src/leaf.ts")));
        assert!(
            !update
                .deleted_dependents
                .contains(Path::new("src/unrelated.spec.ts"))
        );

        assert_eq!(graph.file_count(), 3);
        assert!(!graph.contains_file(Path::new("src/leaf.ts")));

        let mid_id = graph.get_file_id(Path::new("src/mid.ts")).unwrap();
        let spec_id = graph.get_file_id(Path::new("src/mid.spec.ts")).unwrap();
        assert_eq!(graph.get_dependencies(spec_id), vec![mid_id]);
        assert!(graph.get_dependencies(mid_id).is_empty());

        let second = builder.update_incremental(&mut graph).unwrap();
        assert_eq!(second.updated_count, 0);
        assert!(second.deleted_dependents.is_empty());
    }

    struct CustomPythonFrontend {
        extensions: Vec<String>,
        modules: HashMap<String, PathBuf>,
    }

    impl CustomPythonFrontend {
        fn new(modules: HashMap<String, PathBuf>) -> Self {
            Self {
                extensions: vec![".py".to_string()],
                modules,
            }
        }
    }

    impl crate::frontend::LanguageFrontend for CustomPythonFrontend {
        fn name(&self) -> &'static str {
            "python"
        }

        fn extensions(&self) -> &[String] {
            &self.extensions
        }

        fn parse_file(
            &self,
            _rel_path: &Path,
            source: &str,
        ) -> Result<ParsedFile, crate::parser::ParseError> {
            let mut imports = Vec::new();
            for line in source.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("from ")
                    && let Some((module, imported)) = rest.split_once(" import ")
                {
                    let named_imports: Vec<String> = imported
                        .split(',')
                        .map(|part| part.trim().to_string())
                        .filter(|name| !name.is_empty())
                        .collect();
                    imports.push(ImportInfo {
                        source: module.trim().to_string(),
                        import_type: ImportType::StaticImport,
                        named_imports,
                        type_only_named_imports: Vec::new(),
                        is_namespace: false,
                        has_default: false,
                        is_type_only: false,
                        span: (0, 0),
                    });
                } else if let Some(module) = trimmed.strip_prefix("import ") {
                    imports.push(ImportInfo {
                        source: module.trim().to_string(),
                        import_type: ImportType::StaticImport,
                        named_imports: Vec::new(),
                        type_only_named_imports: Vec::new(),
                        is_namespace: true,
                        has_default: false,
                        is_type_only: false,
                        span: (0, 0),
                    });
                }
            }

            Ok(ParsedFile {
                imports,
                exports: FileExports::default(),
                warnings: Vec::new(),
            })
        }

        fn resolve_import(&self, _from_abs: &Path, specifier: &str) -> ResolveOutcome {
            if let Some(target) = self.modules.get(specifier) {
                ResolveOutcome::Internal(target.clone())
            } else if specifier.starts_with('.') {
                ResolveOutcome::Unresolved(specifier.to_string())
            } else {
                ResolveOutcome::External(specifier.to_string())
            }
        }

        fn is_barrel_filename(&self, path: &Path) -> bool {
            path.file_name().and_then(|n| n.to_str()) == Some("__init__.py")
        }
    }

    #[test]
    fn test_with_registry_custom_python_frontend_alongside_ts() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        let py = temp.path().join("py");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&py).unwrap();

        fs::write(src.join("helper.ts"), "export const answer = 42;\n").unwrap();
        fs::write(
            src.join("app.spec.ts"),
            "import { answer } from './helper';\nexport const check = answer;\n",
        )
        .unwrap();

        fs::write(
            py.join("math_utils.py"),
            "def double(x):\n    return x * 2\n",
        )
        .unwrap();
        fs::write(
            py.join("service.py"),
            "from py.math_utils import double\nimport requests\nfrom .missing import nope\n",
        )
        .unwrap();
        fs::write(py.join("test_service.py"), "from py.service import run\n").unwrap();

        let mut config = Config::default();
        config.test_patterns.push("**/test_*.py".to_string());
        config.compile().unwrap();

        let resolver = Arc::new(PathResolver::with_extensions(
            temp.path().to_path_buf(),
            config.extensions.clone(),
            config.asset_extensions.clone(),
        ));
        let mut registry = FrontendRegistry::with_default_js_ts(Arc::clone(&resolver), &config);
        let mut py_modules = HashMap::new();
        py_modules.insert(
            "py.math_utils".to_string(),
            PathBuf::from("py/math_utils.py"),
        );
        py_modules.insert("py.service".to_string(), PathBuf::from("py/service.py"));
        registry.register(Arc::new(CustomPythonFrontend::new(py_modules)));

        let builder =
            GraphBuilder::with_registry(temp.path().to_path_buf(), config, resolver, registry);

        assert_eq!(builder.registry().frontend_names(), vec!["js-ts", "python"]);
        assert!(builder.registry().is_supported(Path::new("py/service.py")));
        assert!(
            builder
                .registry()
                .is_barrel_filename(Path::new("py/__init__.py"))
        );

        let discovered = builder.discover_files().unwrap();
        assert_eq!(
            discovered,
            vec![
                PathBuf::from("py/math_utils.py"),
                PathBuf::from("py/service.py"),
                PathBuf::from("py/test_service.py"),
                PathBuf::from("src/app.spec.ts"),
                PathBuf::from("src/helper.ts"),
            ]
        );

        let graph = builder.build().unwrap();
        assert_eq!(graph.file_count(), 5);

        let py_math_id = graph.get_file_id(Path::new("py/math_utils.py")).unwrap();
        let py_service_id = graph.get_file_id(Path::new("py/service.py")).unwrap();
        let py_test_id = graph.get_file_id(Path::new("py/test_service.py")).unwrap();
        let ts_helper_id = graph.get_file_id(Path::new("src/helper.ts")).unwrap();
        let ts_test_id = graph.get_file_id(Path::new("src/app.spec.ts")).unwrap();

        assert_eq!(
            graph.get_file_node(py_math_id).unwrap().kind,
            NodeKind::Source
        );
        assert_eq!(
            graph.get_file_node(py_service_id).unwrap().kind,
            NodeKind::Source
        );
        assert_eq!(
            graph.get_file_node(py_test_id).unwrap().kind,
            NodeKind::Test
        );
        assert_eq!(
            graph.get_file_node(ts_helper_id).unwrap().kind,
            NodeKind::Source
        );
        assert_eq!(
            graph.get_file_node(ts_test_id).unwrap().kind,
            NodeKind::Test
        );

        let py_service_edges = graph.get_dependencies_with_edges(py_service_id);
        let py_math_edge = py_service_edges
            .iter()
            .find(|(id, _)| *id == py_math_id)
            .unwrap()
            .1;
        assert_eq!(py_math_edge.kind, EdgeKind::Direct);
        assert_eq!(
            py_math_edge.symbols,
            SymbolSet::Named(vec!["double".to_string()])
        );

        let py_test_edges = graph.get_dependencies_with_edges(py_test_id);
        let py_service_edge = py_test_edges
            .iter()
            .find(|(id, _)| *id == py_service_id)
            .unwrap()
            .1;
        assert_eq!(py_service_edge.kind, EdgeKind::Direct);
        assert_eq!(
            py_service_edge.symbols,
            SymbolSet::Named(vec!["run".to_string()])
        );

        assert_eq!(
            graph.get_external_deps(Path::new("py/service.py")),
            &["requests".to_string()]
        );
        assert_eq!(
            graph.get_unresolved_imports(Path::new("py/service.py")),
            &[".missing".to_string()]
        );

        let ts_test_edges = graph.get_dependencies_with_edges(ts_test_id);
        let ts_helper_edge = ts_test_edges
            .iter()
            .find(|(id, _)| *id == ts_helper_id)
            .unwrap()
            .1;
        assert_eq!(ts_helper_edge.kind, EdgeKind::Direct);
        assert_eq!(
            ts_helper_edge.symbols,
            SymbolSet::Named(vec!["answer".to_string()])
        );

        let py_dependents = graph.get_transitive_dependents(&[py_math_id]);
        assert!(py_dependents.contains(&py_service_id));
        assert!(py_dependents.contains(&py_test_id));
        assert!(!py_dependents.contains(&ts_test_id));

        let ts_dependents = graph.get_transitive_dependents(&[ts_helper_id]);
        assert!(ts_dependents.contains(&ts_test_id));
        assert!(!ts_dependents.contains(&py_test_id));
    }
}
