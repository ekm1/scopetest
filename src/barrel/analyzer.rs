use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::parser::{ExportAllEntry, ExportEntry, ExportEntryKind, FileExports, parse_file_full};
use crate::resolver::{PathResolver, ResolveOutcome};

const DEFAULT_BARREL_FILENAMES: &[&str] = &[
    "index.ts",
    "index.tsx",
    "index.js",
    "index.jsx",
    "index.mts",
    "index.cts",
    "index.mjs",
    "index.cjs",
    "public-api.ts",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportSource {
    pub source_path: PathBuf,
    pub original_name: Option<String>,
    pub is_type_only: bool,
    pub is_namespace: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BarrelInfo {
    pub exports: HashMap<String, ExportSource>,
    pub has_side_effects: bool,
    pub has_local_side_effects: bool,
    pub side_effect_targets: Vec<PathBuf>,
}

#[derive(Debug, Default)]
pub struct BarrelCache {
    infos: HashMap<PathBuf, BarrelInfo>,
    non_barrels: HashSet<PathBuf>,
}

impl BarrelCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, path: &Path) -> Option<&HashMap<String, ExportSource>> {
        self.infos.get(path).map(|info| &info.exports)
    }

    pub fn get_info(&self, path: &Path) -> Option<&BarrelInfo> {
        self.infos.get(path)
    }

    pub fn insert(&mut self, path: PathBuf, exports: HashMap<String, ExportSource>) {
        self.non_barrels.remove(&path);
        self.infos.insert(
            path,
            BarrelInfo {
                exports,
                has_side_effects: false,
                has_local_side_effects: false,
                side_effect_targets: Vec::new(),
            },
        );
    }

    pub fn insert_info(&mut self, path: PathBuf, info: BarrelInfo) {
        self.non_barrels.remove(&path);
        self.infos.insert(path, info);
    }

    pub fn is_known_non_barrel(&self, path: &Path) -> bool {
        self.non_barrels.contains(path)
    }

    pub fn mark_non_barrel(&mut self, path: PathBuf) {
        self.infos.remove(&path);
        self.non_barrels.insert(path);
    }

    pub fn is_barrel(&self, path: &Path) -> bool {
        self.infos.contains_key(path)
    }
}

#[derive(Debug)]
pub struct BarrelAnalyzer {
    resolver: Arc<PathResolver>,
    barrel_filenames: Vec<String>,
    parsed_exports: HashMap<PathBuf, FileExports>,
    cache: BarrelCache,
}

impl BarrelAnalyzer {
    pub fn new(root: PathBuf) -> Self {
        let resolver = Arc::new(PathResolver::new(root));
        let barrel_filenames = DEFAULT_BARREL_FILENAMES
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        Self::with_resolver(resolver, barrel_filenames)
    }

    pub fn with_resolver(resolver: Arc<PathResolver>, barrel_filenames: Vec<String>) -> Self {
        Self {
            resolver,
            barrel_filenames,
            parsed_exports: HashMap::new(),
            cache: BarrelCache::new(),
        }
    }

    pub fn seed_parsed_exports(&mut self, exports: HashMap<PathBuf, FileExports>) {
        for (path, file_exports) in exports {
            let rel = self.resolver.to_relative(&path);
            self.parsed_exports.insert(rel, file_exports);
        }
    }

    pub fn is_barrel_filename(&self, path: &Path) -> bool {
        let raw = path.to_string_lossy();
        let normalized = raw.replace('\\', "/");
        let filename = normalized.rsplit('/').next().unwrap_or(&normalized);
        !filename.is_empty() && self.barrel_filenames.iter().any(|b| b == filename)
    }

    pub fn check_and_cache_barrel(&mut self, path: &Path) -> bool {
        let rel = self.resolver.to_relative(path);
        self.check_and_cache_barrel_rel(&rel)
    }

    pub fn get_barrel_info(&mut self, barrel_path: &Path) -> Option<BarrelInfo> {
        let rel = self.resolver.to_relative(barrel_path);
        if self.check_and_cache_barrel_rel(&rel) {
            self.cache.get_info(&rel).cloned()
        } else {
            None
        }
    }

    pub fn resolve_barrel_imports(
        &mut self,
        barrel_path: &Path,
        imported_names: &[String],
    ) -> HashMap<String, PathBuf> {
        self.resolve_barrel_imports_with_sources(barrel_path, imported_names)
            .into_iter()
            .map(|(name, source)| (name, source.source_path))
            .collect()
    }

    pub fn resolve_barrel_imports_with_sources(
        &mut self,
        barrel_path: &Path,
        imported_names: &[String],
    ) -> HashMap<String, ExportSource> {
        let Some(info) = self.get_barrel_info(barrel_path) else {
            return HashMap::new();
        };

        let mut result = HashMap::new();
        for name in imported_names {
            if let Some(source) = info.exports.get(name) {
                result.insert(name.clone(), source.clone());
            }
        }
        result
    }

    pub fn analyze_barrel(&mut self, barrel_path: &Path) -> HashMap<String, ExportSource> {
        let rel = self.resolver.to_relative(barrel_path);
        if let Some(cached) = self.cache.get(&rel) {
            return cached.clone();
        }

        let mut visited = HashSet::new();
        let mut active_depths = HashMap::new();
        if self.is_barrel_file_by_exports(&rel) {
            let (info, _) = self.analyze_barrel_recursive(&rel, &mut visited, &mut active_depths);
            return info.exports;
        }

        let (info, _) =
            self.collect_file_exports_info(&rel, false, &mut visited, &mut active_depths);
        info.exports
    }

    pub fn get_cached_exports(&self, barrel_path: &Path) -> Option<&HashMap<String, ExportSource>> {
        let rel = self.resolver.to_relative(barrel_path);
        self.cache.get(&rel)
    }

    pub fn find_barrels(&self, dir: &Path) -> Vec<PathBuf> {
        let search_dir = if dir.is_relative() {
            let candidate = self.resolver.canonical_root().join(dir);
            if candidate.exists() {
                candidate
            } else {
                dir.to_path_buf()
            }
        } else {
            dir.to_path_buf()
        };

        let mut barrels = Vec::new();
        let mut visited_dirs = HashSet::new();
        self.find_barrels_recursive(&search_dir, &mut visited_dirs, &mut barrels);
        barrels.sort();
        barrels.dedup();
        barrels
    }

    fn check_and_cache_barrel_rel(&mut self, rel: &Path) -> bool {
        if self.cache.is_barrel(rel) {
            return true;
        }
        if self.cache.is_known_non_barrel(rel) {
            return false;
        }
        if !self.is_barrel_file_by_exports(rel) {
            return false;
        }

        let mut visited = HashSet::new();
        let mut active_depths = HashMap::new();
        let _ = self.analyze_barrel_recursive(rel, &mut visited, &mut active_depths);
        self.cache.is_barrel(rel)
    }

    fn to_abs(&self, rel_or_abs: &Path) -> PathBuf {
        if rel_or_abs.is_relative() {
            self.resolver.canonical_root().join(rel_or_abs)
        } else {
            rel_or_abs.to_path_buf()
        }
    }

    fn get_or_parse_exports(&mut self, rel_path: &Path) -> Option<FileExports> {
        if let Some(exports) = self.parsed_exports.get(rel_path) {
            return Some(exports.clone());
        }
        let abs_path = self.to_abs(rel_path);
        let parsed = parse_file_full(&abs_path).ok()?;
        self.parsed_exports
            .insert(rel_path.to_path_buf(), parsed.exports.clone());
        Some(parsed.exports)
    }

    fn is_barrel_file_by_exports(&mut self, rel_path: &Path) -> bool {
        if self.cache.is_barrel(rel_path) {
            return true;
        }
        if self.cache.is_known_non_barrel(rel_path) {
            return false;
        }
        if !self.is_barrel_filename(rel_path) {
            self.cache.mark_non_barrel(rel_path.to_path_buf());
            return false;
        }
        let Some(file_exports) = self.get_or_parse_exports(rel_path) else {
            self.cache.mark_non_barrel(rel_path.to_path_buf());
            return false;
        };
        if has_reexports(&file_exports) {
            true
        } else {
            self.cache.mark_non_barrel(rel_path.to_path_buf());
            false
        }
    }

    fn analyze_barrel_recursive(
        &mut self,
        rel_path: &Path,
        visited: &mut HashSet<PathBuf>,
        active_depths: &mut HashMap<PathBuf, usize>,
    ) -> (BarrelInfo, usize) {
        if let Some(cached) = self.cache.get_info(rel_path) {
            return (cached.clone(), usize::MAX);
        }
        if visited.contains(rel_path) {
            let depth = active_depths.get(rel_path).copied().unwrap_or(0);
            return (BarrelInfo::default(), depth);
        }

        let my_depth = active_depths.len();
        let (info, min_back) =
            self.collect_file_exports_info(rel_path, true, visited, active_depths);
        if min_back >= my_depth {
            self.cache.insert_info(rel_path.to_path_buf(), info.clone());
        }
        (info, min_back)
    }

    fn collect_file_exports_info(
        &mut self,
        rel_path: &Path,
        is_barrel: bool,
        visited: &mut HashSet<PathBuf>,
        active_depths: &mut HashMap<PathBuf, usize>,
    ) -> (BarrelInfo, usize) {
        if visited.contains(rel_path) {
            let depth = active_depths.get(rel_path).copied().unwrap_or(0);
            return (BarrelInfo::default(), depth);
        }

        let Some(file_exports) = self.get_or_parse_exports(rel_path) else {
            return (BarrelInfo::default(), usize::MAX);
        };

        let my_depth = active_depths.len();
        visited.insert(rel_path.to_path_buf());
        active_depths.insert(rel_path.to_path_buf(), my_depth);

        let abs_from = self.to_abs(rel_path);
        let mut info = BarrelInfo::default();
        let mut min_back = usize::MAX;

        if is_barrel {
            info.has_side_effects = file_exports.has_side_effects;
            info.has_local_side_effects = file_exports.has_local_side_effects;
            for spec in &file_exports.side_effect_imports {
                if let ResolveOutcome::Internal(target_rel) =
                    self.resolver.resolve_outcome(&abs_from, spec)
                {
                    push_unique_path(&mut info.side_effect_targets, target_rel);
                }
            }
        }

        for export_all in &file_exports.export_alls {
            if export_all.exported_alias.is_none() {
                let back = self.process_plain_export_all(
                    &abs_from,
                    export_all,
                    &mut info,
                    visited,
                    active_depths,
                );
                min_back = min_back.min(back);
            }
        }

        for export_all in &file_exports.export_alls {
            if export_all.exported_alias.is_some() {
                let back = self.process_aliased_export_all(
                    &abs_from,
                    export_all,
                    &mut info,
                    visited,
                    active_depths,
                );
                min_back = min_back.min(back);
            }
        }

        for entry in &file_exports.entries {
            let back = self.process_export_entry(
                rel_path,
                &abs_from,
                entry,
                &mut info,
                visited,
                active_depths,
            );
            min_back = min_back.min(back);
        }

        active_depths.remove(rel_path);
        visited.remove(rel_path);
        (info, min_back)
    }

    fn process_plain_export_all(
        &mut self,
        abs_from: &Path,
        export_all: &ExportAllEntry,
        info: &mut BarrelInfo,
        visited: &mut HashSet<PathBuf>,
        active_depths: &mut HashMap<PathBuf, usize>,
    ) -> usize {
        let ResolveOutcome::Internal(target_rel) =
            self.resolver.resolve_outcome(abs_from, &export_all.source)
        else {
            return usize::MAX;
        };

        let target_is_barrel = self.is_barrel_file_by_exports(&target_rel);
        let (nested_info, back) = if target_is_barrel {
            self.analyze_barrel_recursive(&target_rel, visited, active_depths)
        } else {
            self.collect_file_exports_info(&target_rel, false, visited, active_depths)
        };

        if !export_all.is_type_only {
            info.has_side_effects |= nested_info.has_side_effects;
            info.has_local_side_effects |= nested_info.has_local_side_effects;
            for target in nested_info.side_effect_targets {
                push_unique_path(&mut info.side_effect_targets, target);
            }
        }

        for (name, mut source) in nested_info.exports {
            if name == "default" {
                continue;
            }
            source.is_type_only |= export_all.is_type_only;
            info.exports.insert(name, source);
        }

        back
    }

    fn process_aliased_export_all(
        &mut self,
        abs_from: &Path,
        export_all: &ExportAllEntry,
        info: &mut BarrelInfo,
        visited: &mut HashSet<PathBuf>,
        active_depths: &mut HashMap<PathBuf, usize>,
    ) -> usize {
        let Some(alias) = &export_all.exported_alias else {
            return usize::MAX;
        };
        let ResolveOutcome::Internal(target_rel) =
            self.resolver.resolve_outcome(abs_from, &export_all.source)
        else {
            return usize::MAX;
        };

        info.exports.insert(
            alias.clone(),
            ExportSource {
                source_path: target_rel.clone(),
                original_name: None,
                is_type_only: export_all.is_type_only,
                is_namespace: true,
            },
        );

        if !export_all.is_type_only && self.is_barrel_file_by_exports(&target_rel) {
            let (nested_info, back) =
                self.analyze_barrel_recursive(&target_rel, visited, active_depths);
            info.has_side_effects |= nested_info.has_side_effects;
            info.has_local_side_effects |= nested_info.has_local_side_effects;
            for target in nested_info.side_effect_targets {
                push_unique_path(&mut info.side_effect_targets, target);
            }
            return back;
        }

        usize::MAX
    }

    fn process_export_entry(
        &mut self,
        rel_path: &Path,
        abs_from: &Path,
        entry: &ExportEntry,
        info: &mut BarrelInfo,
        visited: &mut HashSet<PathBuf>,
        active_depths: &mut HashMap<PathBuf, usize>,
    ) -> usize {
        match &entry.kind {
            ExportEntryKind::ReExportNamed {
                source,
                local_name,
                is_type_only,
            } => self.resolve_reexport_target(
                abs_from,
                ReExportSpec {
                    exported_name: &entry.exported_name,
                    source_specifier: source,
                    imported_name: Some(local_name.as_str()),
                    is_default_import: false,
                    is_namespace_import: false,
                    is_type_only: *is_type_only,
                },
                info,
                visited,
                active_depths,
            ),
            ExportEntryKind::LocalFromImport {
                source,
                imported_name,
                is_default_import,
                is_namespace_import,
            }
            | ExportEntryKind::DefaultFromImport {
                source,
                imported_name,
                is_default_import,
                is_namespace_import,
            } => self.resolve_reexport_target(
                abs_from,
                ReExportSpec {
                    exported_name: &entry.exported_name,
                    source_specifier: source,
                    imported_name: imported_name.as_deref(),
                    is_default_import: *is_default_import,
                    is_namespace_import: *is_namespace_import,
                    is_type_only: false,
                },
                info,
                visited,
                active_depths,
            ),
            ExportEntryKind::LocalDeclaration | ExportEntryKind::DefaultLocal => {
                info.exports.insert(
                    entry.exported_name.clone(),
                    ExportSource {
                        source_path: rel_path.to_path_buf(),
                        original_name: None,
                        is_type_only: false,
                        is_namespace: false,
                    },
                );
                usize::MAX
            }
        }
    }

    fn resolve_reexport_target(
        &mut self,
        abs_from: &Path,
        spec: ReExportSpec<'_>,
        info: &mut BarrelInfo,
        visited: &mut HashSet<PathBuf>,
        active_depths: &mut HashMap<PathBuf, usize>,
    ) -> usize {
        let ResolveOutcome::Internal(target_rel) = self
            .resolver
            .resolve_outcome(abs_from, spec.source_specifier)
        else {
            return usize::MAX;
        };

        let exported_name = spec.exported_name;
        let is_type_only = spec.is_type_only;
        let target_is_barrel = self.is_barrel_file_by_exports(&target_rel);

        if spec.is_namespace_import {
            info.exports.insert(
                exported_name.to_string(),
                ExportSource {
                    source_path: target_rel.clone(),
                    original_name: None,
                    is_type_only,
                    is_namespace: true,
                },
            );
            if !is_type_only && target_is_barrel {
                let (nested_info, back) =
                    self.analyze_barrel_recursive(&target_rel, visited, active_depths);
                info.has_side_effects |= nested_info.has_side_effects;
                info.has_local_side_effects |= nested_info.has_local_side_effects;
                for target in nested_info.side_effect_targets {
                    push_unique_path(&mut info.side_effect_targets, target);
                }
                return back;
            }
            return usize::MAX;
        }

        let target_symbol = if spec.is_default_import {
            "default".to_string()
        } else {
            spec.imported_name
                .map_or_else(|| exported_name.to_string(), str::to_string)
        };

        if target_is_barrel {
            let (nested_info, back) =
                self.analyze_barrel_recursive(&target_rel, visited, active_depths);
            if !is_type_only {
                info.has_side_effects |= nested_info.has_side_effects;
                info.has_local_side_effects |= nested_info.has_local_side_effects;
                for target in nested_info.side_effect_targets {
                    push_unique_path(&mut info.side_effect_targets, target);
                }
            }

            if let Some(target_source) = nested_info.exports.get(&target_symbol) {
                let original_name = if target_source.is_namespace {
                    None
                } else {
                    let leaf_name = target_source
                        .original_name
                        .clone()
                        .unwrap_or_else(|| target_symbol.clone());
                    if leaf_name != exported_name {
                        Some(leaf_name)
                    } else {
                        None
                    }
                };
                info.exports.insert(
                    exported_name.to_string(),
                    ExportSource {
                        source_path: target_source.source_path.clone(),
                        original_name,
                        is_type_only: is_type_only || target_source.is_type_only,
                        is_namespace: target_source.is_namespace,
                    },
                );
            } else {
                let original_name = if target_symbol != exported_name {
                    Some(target_symbol)
                } else {
                    None
                };
                info.exports.insert(
                    exported_name.to_string(),
                    ExportSource {
                        source_path: target_rel,
                        original_name,
                        is_type_only,
                        is_namespace: false,
                    },
                );
            }
            return back;
        }

        let original_name = if target_symbol != exported_name {
            Some(target_symbol)
        } else {
            None
        };
        info.exports.insert(
            exported_name.to_string(),
            ExportSource {
                source_path: target_rel,
                original_name,
                is_type_only,
                is_namespace: false,
            },
        );
        usize::MAX
    }

    fn find_barrels_recursive(
        &self,
        dir: &Path,
        visited_dirs: &mut HashSet<PathBuf>,
        barrels: &mut Vec<PathBuf>,
    ) {
        let canonical_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if !visited_dirs.insert(canonical_dir) {
            return;
        }

        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };

        let mut subdirs = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name == "node_modules" || name.starts_with('.') {
                continue;
            }

            let is_dir = match entry.file_type() {
                Ok(ft) if ft.is_dir() => true,
                Ok(ft) if ft.is_symlink() => path.is_dir(),
                _ => false,
            };
            if is_dir {
                subdirs.push(path);
            } else if self.is_barrel_file_readonly(&path) {
                barrels.push(self.resolver.to_relative(&path));
            }
        }

        subdirs.sort();
        for subdir in subdirs {
            self.find_barrels_recursive(&subdir, visited_dirs, barrels);
        }
    }

    fn is_barrel_file_readonly(&self, path: &Path) -> bool {
        let rel = self.resolver.to_relative(path);
        if self.cache.is_barrel(&rel) {
            return true;
        }
        if self.cache.is_known_non_barrel(&rel) || !self.is_barrel_filename(&rel) {
            return false;
        }
        if let Some(exports) = self.parsed_exports.get(&rel) {
            return has_reexports(exports);
        }
        parse_file_full(path)
            .ok()
            .is_some_and(|parsed| has_reexports(&parsed.exports))
    }
}

struct ReExportSpec<'a> {
    exported_name: &'a str,
    source_specifier: &'a str,
    imported_name: Option<&'a str>,
    is_default_import: bool,
    is_namespace_import: bool,
    is_type_only: bool,
}

fn has_reexports(exports: &FileExports) -> bool {
    !exports.export_alls.is_empty()
        || exports.entries.iter().any(|entry| {
            matches!(
                entry.kind,
                ExportEntryKind::ReExportNamed { .. }
                    | ExportEntryKind::LocalFromImport { .. }
                    | ExportEntryKind::DefaultFromImport { .. }
            )
        })
}

fn push_unique_path(targets: &mut Vec<PathBuf>, path: PathBuf) {
    if !targets.contains(&path) {
        targets.push(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn write_file(root: &Path, rel: &str, content: &str) {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, content).unwrap();
    }

    #[test]
    fn test_cyclic_export_all_terminates_without_overflow() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(
            root,
            "a/index.ts",
            "export * from '../b';\nexport const FromA = 'a';\n",
        );
        write_file(
            root,
            "b/index.ts",
            "export * from '../a';\nexport const FromB = 'b';\n",
        );

        let mut analyzer = BarrelAnalyzer::new(root.to_path_buf());
        assert!(analyzer.check_and_cache_barrel(Path::new("a/index.ts")));

        let a_exports = analyzer.analyze_barrel(Path::new("a/index.ts"));
        assert_eq!(a_exports["FromA"].source_path, PathBuf::from("a/index.ts"));
        assert_eq!(a_exports["FromB"].source_path, PathBuf::from("b/index.ts"));

        let b_exports = analyzer.analyze_barrel(Path::new("b/index.ts"));
        assert_eq!(b_exports["FromA"].source_path, PathBuf::from("a/index.ts"));
        assert_eq!(b_exports["FromB"].source_path, PathBuf::from("b/index.ts"));
    }

    #[test]
    fn test_cyclic_named_reexport_terminates_without_overflow() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(
            root,
            "a/index.ts",
            "export { X } from '../b';\nexport const A = 1;\n",
        );
        write_file(
            root,
            "b/index.ts",
            "export { X } from '../a';\nexport const B = 2;\n",
        );

        let mut analyzer = BarrelAnalyzer::new(root.to_path_buf());
        assert!(analyzer.check_and_cache_barrel(Path::new("a/index.ts")));
        let exports = analyzer.analyze_barrel(Path::new("a/index.ts"));
        assert_eq!(exports["A"].source_path, PathBuf::from("a/index.ts"));
    }

    #[test]
    fn test_multi_hop_named_reexports() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(
            root,
            "pkg/components/Button.tsx",
            "export const RealButton = () => null;\nexport interface ButtonProps { label: string }\n",
        );
        write_file(
            root,
            "pkg/components/index.ts",
            "export { RealButton as Btn } from './Button';\nexport type { ButtonProps } from './Button';\n",
        );
        write_file(
            root,
            "pkg/index.ts",
            "export { Btn } from './components';\nexport { Btn as PrimaryBtn, ButtonProps as BtnProps } from './components';\n",
        );

        let mut analyzer = BarrelAnalyzer::new(root.to_path_buf());
        let resolved = analyzer.resolve_barrel_imports(
            &root.join("pkg/index.ts"),
            &["Btn".into(), "PrimaryBtn".into(), "BtnProps".into()],
        );
        assert_eq!(
            resolved.get("Btn"),
            Some(&PathBuf::from("pkg/components/Button.tsx"))
        );
        assert_eq!(
            resolved.get("PrimaryBtn"),
            Some(&PathBuf::from("pkg/components/Button.tsx"))
        );
        assert_eq!(
            resolved.get("BtnProps"),
            Some(&PathBuf::from("pkg/components/Button.tsx"))
        );

        let with_sources = analyzer.resolve_barrel_imports_with_sources(
            Path::new("pkg/index.ts"),
            &["Btn".into(), "PrimaryBtn".into(), "BtnProps".into()],
        );
        assert_eq!(
            with_sources["Btn"],
            ExportSource {
                source_path: PathBuf::from("pkg/components/Button.tsx"),
                original_name: Some("RealButton".to_string()),
                is_type_only: false,
                is_namespace: false,
            }
        );
        assert_eq!(
            with_sources["PrimaryBtn"],
            ExportSource {
                source_path: PathBuf::from("pkg/components/Button.tsx"),
                original_name: Some("RealButton".to_string()),
                is_type_only: false,
                is_namespace: false,
            }
        );
        assert_eq!(
            with_sources["BtnProps"],
            ExportSource {
                source_path: PathBuf::from("pkg/components/Button.tsx"),
                original_name: Some("ButtonProps".to_string()),
                is_type_only: true,
                is_namespace: false,
            }
        );
        assert!(
            analyzer
                .get_cached_exports(Path::new("pkg/components/index.ts"))
                .is_some()
        );
    }

    #[test]
    fn test_export_default_through_local_imports_and_sub_barrels() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(
            root,
            "sub/Button.tsx",
            "export default function Button() { return null; }\n",
        );
        write_file(
            root,
            "sub/index.ts",
            "import Button from './Button';\nexport default Button;\n",
        );
        write_file(
            root,
            "pkg/index.ts",
            "import SubButton from '../sub';\nexport default SubButton;\n",
        );

        write_file(
            root,
            "named_sub/Widget.tsx",
            "export const WidgetImpl = () => null;\n",
        );
        write_file(
            root,
            "named_sub/index.ts",
            "import { WidgetImpl } from './Widget';\nexport default WidgetImpl;\n",
        );
        write_file(
            root,
            "top/index.ts",
            "export { default } from '../named_sub';\n",
        );

        let mut analyzer = BarrelAnalyzer::new(root.to_path_buf());

        let pkg_default =
            analyzer.resolve_barrel_imports(Path::new("pkg/index.ts"), &["default".into()]);
        assert_eq!(
            pkg_default.get("default"),
            Some(&PathBuf::from("sub/Button.tsx"))
        );

        let top_default = analyzer
            .resolve_barrel_imports_with_sources(Path::new("top/index.ts"), &["default".into()]);
        assert_eq!(
            top_default["default"],
            ExportSource {
                source_path: PathBuf::from("named_sub/Widget.tsx"),
                original_name: Some("WidgetImpl".to_string()),
                is_type_only: false,
                is_namespace: false,
            }
        );
    }

    #[test]
    fn test_export_star_does_not_propagate_default() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(
            root,
            "a.ts",
            "export const Alpha = 1;\nexport default function DefaultA() {}\n",
        );
        write_file(
            root,
            "sub/index.ts",
            "export const SubVal = 2;\nexport default function DefaultSub() {}\n",
        );
        write_file(
            root,
            "index.ts",
            "export * from './a';\nexport * from './sub';\n",
        );

        let mut analyzer = BarrelAnalyzer::new(root.to_path_buf());
        let exports = analyzer.analyze_barrel(Path::new("index.ts"));

        assert_eq!(exports["Alpha"].source_path, PathBuf::from("a.ts"));
        assert_eq!(exports["SubVal"].source_path, PathBuf::from("sub/index.ts"));
        assert!(
            !exports.contains_key("default"),
            "ESM export * must not propagate default exports"
        );

        let resolved = analyzer
            .resolve_barrel_imports(Path::new("index.ts"), &["default".into(), "Alpha".into()]);
        assert!(!resolved.contains_key("default"));
        assert_eq!(resolved.get("Alpha"), Some(&PathBuf::from("a.ts")));
    }

    #[test]
    fn test_export_star_as_namespace() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(
            root,
            "utils/math.ts",
            "export const add = (a: number, b: number) => a + b;\n",
        );
        write_file(root, "utils/side.ts", "export {};\n");
        write_file(
            root,
            "utils/index.ts",
            "import './side';\nexport * from './math';\n",
        );
        write_file(root, "direct.ts", "export const helper = () => 1;\n");
        write_file(
            root,
            "index.ts",
            "export * as Utils from './utils';\nexport * as Direct from './direct';\n",
        );

        let mut analyzer = BarrelAnalyzer::new(root.to_path_buf());
        let info = analyzer.get_barrel_info(Path::new("index.ts")).unwrap();

        assert_eq!(
            info.exports["Utils"],
            ExportSource {
                source_path: PathBuf::from("utils/index.ts"),
                original_name: None,
                is_type_only: false,
                is_namespace: true,
            }
        );
        assert_eq!(
            info.exports["Direct"],
            ExportSource {
                source_path: PathBuf::from("direct.ts"),
                original_name: None,
                is_type_only: false,
                is_namespace: true,
            }
        );
        assert!(info.has_side_effects);
        assert_eq!(
            info.side_effect_targets,
            vec![PathBuf::from("utils/side.ts")]
        );
    }

    #[test]
    fn test_pure_import_then_export_recognized_as_barrel() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(root, "X.ts", "export const X = 123;\n");
        write_file(
            root,
            "index.ts",
            "import { X } from './X';\nexport { X };\n",
        );

        let mut analyzer = BarrelAnalyzer::new(root.to_path_buf());
        assert!(analyzer.check_and_cache_barrel(Path::new("index.ts")));
        assert!(analyzer.get_cached_exports(Path::new("index.ts")).is_some());

        let resolved = analyzer.resolve_barrel_imports(Path::new("index.ts"), &["X".into()]);
        assert_eq!(resolved.get("X"), Some(&PathBuf::from("X.ts")));
    }

    #[test]
    fn test_mixed_barrel_expands_reexports_and_maps_local_to_barrel() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(root, "a.ts", "export const A = 1;\n");
        write_file(
            root,
            "index.ts",
            "export * from './a';\nexport const LOCAL = 1;\n",
        );

        let mut analyzer = BarrelAnalyzer::new(root.to_path_buf());
        assert!(analyzer.check_and_cache_barrel(Path::new("index.ts")));

        let resolved =
            analyzer.resolve_barrel_imports(Path::new("index.ts"), &["A".into(), "LOCAL".into()]);
        assert_eq!(resolved.get("A"), Some(&PathBuf::from("a.ts")));
        assert_eq!(resolved.get("LOCAL"), Some(&PathBuf::from("index.ts")));
    }

    #[test]
    fn test_side_effectful_barrel_tracks_flag_and_targets() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(root, "polyfills.ts", "console.log('polyfill');\n");
        write_file(root, "a.ts", "export const A = 1;\n");
        write_file(root, "sub/sub-init.ts", "console.log('sub');\n");
        write_file(root, "sub/leaf.ts", "export const B = 2;\n");
        write_file(
            root,
            "sub/index.ts",
            "import './sub-init';\nexport * from './leaf';\n",
        );
        write_file(
            root,
            "index.ts",
            "import './polyfills';\nexport * from './a';\nexport * from './sub';\n",
        );

        let mut analyzer = BarrelAnalyzer::new(root.to_path_buf());
        let info = analyzer.get_barrel_info(Path::new("index.ts")).unwrap();

        assert!(info.has_side_effects);
        assert!(
            info.side_effect_targets
                .contains(&PathBuf::from("polyfills.ts"))
        );
        assert!(
            info.side_effect_targets
                .contains(&PathBuf::from("sub/sub-init.ts"))
        );
        assert_eq!(info.exports["A"].source_path, PathBuf::from("a.ts"));
        assert_eq!(info.exports["B"].source_path, PathBuf::from("sub/leaf.ts"));
    }

    #[test]
    fn test_alias_and_workspace_reexports() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(
            root,
            "tsconfig.json",
            r#"{
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": {
                        "@shared/*": ["packages/shared/src/*"]
                    }
                }
            }"#,
        );
        write_file(
            root,
            "package.json",
            r#"{
                "name": "monorepo",
                "workspaces": ["packages/*"]
            }"#,
        );
        write_file(
            root,
            "packages/ui-core/package.json",
            r#"{
                "name": "@ui/core",
                "main": "./dist/index.js",
                "source": "./src/index.ts"
            }"#,
        );
        write_file(
            root,
            "packages/ui-core/src/Button.tsx",
            "export const Button = () => null;\n",
        );
        write_file(
            root,
            "packages/ui-core/src/index.ts",
            "export { Button } from './Button';\n",
        );
        write_file(
            root,
            "packages/shared/src/format.ts",
            "export const formatDate = () => '';\n",
        );
        write_file(
            root,
            "packages/shared/src/index.ts",
            "export * from './format';\n",
        );
        write_file(
            root,
            "apps/web/src/index.ts",
            "export * from '@ui/core';\nexport { formatDate } from '@shared/index';\n",
        );

        let mut analyzer = BarrelAnalyzer::new(root.to_path_buf());
        assert!(analyzer.check_and_cache_barrel(Path::new("apps/web/src/index.ts")));

        let exports = analyzer.analyze_barrel(Path::new("apps/web/src/index.ts"));
        assert_eq!(
            exports["Button"].source_path,
            PathBuf::from("packages/ui-core/src/Button.tsx")
        );
        assert_eq!(
            exports["formatDate"].source_path,
            PathBuf::from("packages/shared/src/format.ts")
        );
    }

    #[test]
    fn test_diamond_barrel_caches_intermediates_and_uses_seeded_exports() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(root, "shared/util.ts", "export const RealUtil = () => 1;\n");
        // Put different exports on disk to prove seeded FileExports are used without disk re-parse.
        write_file(root, "shared/index.ts", "export const DiskOnly = 1;\n");
        write_file(root, "left/index.ts", "export * from '../shared';\n");
        write_file(root, "right/index.ts", "export * from '../shared';\n");
        write_file(
            root,
            "top/index.ts",
            "export * from '../left';\nexport * from '../right';\n",
        );

        let seeded_shared = FileExports {
            entries: vec![ExportEntry {
                exported_name: "RealUtil".to_string(),
                kind: ExportEntryKind::ReExportNamed {
                    source: "./util".to_string(),
                    local_name: "RealUtil".to_string(),
                    is_type_only: false,
                },
            }],
            export_alls: Vec::new(),
            has_side_effects: false,
            has_local_side_effects: false,
            has_local_declarations: false,
            side_effect_imports: Vec::new(),
        };

        let mut seed_map = HashMap::new();
        seed_map.insert(root.join("shared/index.ts"), seeded_shared);

        let mut analyzer = BarrelAnalyzer::new(root.to_path_buf());
        analyzer.seed_parsed_exports(seed_map);

        assert!(analyzer.check_and_cache_barrel(Path::new("top/index.ts")));
        let exports = analyzer.analyze_barrel(Path::new("top/index.ts"));
        assert_eq!(
            exports["RealUtil"].source_path,
            PathBuf::from("shared/util.ts")
        );
        assert!(!exports.contains_key("DiskOnly"));

        assert!(
            analyzer
                .get_cached_exports(Path::new("left/index.ts"))
                .is_some()
        );
        assert!(
            analyzer
                .get_cached_exports(Path::new("right/index.ts"))
                .is_some()
        );
        assert!(
            analyzer
                .get_cached_exports(Path::new("shared/index.ts"))
                .is_some()
        );
    }

    #[test]
    fn test_non_barrels_type_only_isolation_and_find_barrels() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(root, "plain/index.ts", "export const ONLY_LOCAL = 1;\n");
        write_file(root, "leaf.ts", "export const Leaf = 1;\n");
        write_file(root, "nonbarrel.ts", "export * from './leaf';\n");
        write_file(root, "side_sub/init.ts", "console.log('init');\n");
        write_file(
            root,
            "side_sub/leaf.ts",
            "export interface Props { x: number }\nexport const Val = 1;\n",
        );
        write_file(
            root,
            "side_sub/index.ts",
            "import './init';\nexport * from './leaf';\n",
        );
        write_file(
            root,
            "type_only/index.ts",
            "export type * from '../side_sub';\n",
        );
        write_file(root, "ng/public-api.ts", "export * from '../leaf';\n");
        write_file(root, "node_modules/pkg/index.ts", "export * from './a';\n");

        let mut analyzer = BarrelAnalyzer::new(root.to_path_buf());

        assert!(!analyzer.check_and_cache_barrel(Path::new("plain/index.ts")));
        assert!(
            analyzer
                .get_barrel_info(Path::new("plain/index.ts"))
                .is_none()
        );
        assert!(!analyzer.check_and_cache_barrel(Path::new("nonbarrel.ts")));
        assert!(analyzer.check_and_cache_barrel(Path::new("ng/public-api.ts")));

        let type_only_info = analyzer
            .get_barrel_info(Path::new("type_only/index.ts"))
            .unwrap();
        assert!(!type_only_info.has_side_effects);
        assert!(type_only_info.side_effect_targets.is_empty());
        assert!(type_only_info.exports["Props"].is_type_only);
        assert!(type_only_info.exports["Val"].is_type_only);

        let found = analyzer.find_barrels(root);
        assert!(found.contains(&PathBuf::from("ng/public-api.ts")));
        assert!(found.contains(&PathBuf::from("side_sub/index.ts")));
        assert!(found.contains(&PathBuf::from("type_only/index.ts")));
        assert!(!found.contains(&PathBuf::from("plain/index.ts")));
        assert!(!found.contains(&PathBuf::from("nonbarrel.ts")));
        assert!(!found.contains(&PathBuf::from("node_modules/pkg/index.ts")));
    }

    #[test]
    fn test_namespace_reexport_flag_and_multi_hop_propagation() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(root, "sub/a.ts", "export const x = 1;\n");
        write_file(
            root,
            "sub/index.ts",
            "\
export * as utils from './a';
import * as ns from './a';
export { ns };
export { x } from './a';
",
        );
        write_file(
            root,
            "default_ns/index.ts",
            "\
import * as ns from '../sub/a';
export default ns;
",
        );
        write_file(
            root,
            "index.ts",
            "\
export { utils, utils as renamedUtils, ns, x } from './sub';
export { default as defaultNs } from './default_ns';
",
        );
        write_file(root, "star/index.ts", "export * from '../sub';\n");

        let mut analyzer = BarrelAnalyzer::new(root.to_path_buf());

        let sub_exports = analyzer.analyze_barrel(Path::new("sub/index.ts"));
        assert_eq!(
            sub_exports["utils"],
            ExportSource {
                source_path: PathBuf::from("sub/a.ts"),
                original_name: None,
                is_type_only: false,
                is_namespace: true,
            }
        );
        assert_eq!(
            sub_exports["ns"],
            ExportSource {
                source_path: PathBuf::from("sub/a.ts"),
                original_name: None,
                is_type_only: false,
                is_namespace: true,
            }
        );
        assert_eq!(
            sub_exports["x"],
            ExportSource {
                source_path: PathBuf::from("sub/a.ts"),
                original_name: None,
                is_type_only: false,
                is_namespace: false,
            }
        );

        let default_ns_exports = analyzer.analyze_barrel(Path::new("default_ns/index.ts"));
        assert_eq!(
            default_ns_exports["default"],
            ExportSource {
                source_path: PathBuf::from("sub/a.ts"),
                original_name: None,
                is_type_only: false,
                is_namespace: true,
            }
        );

        // Multi-hop named re-export through nested barrels propagates `is_namespace`
        // and keeps `original_name: None` even when renamed.
        let top_exports = analyzer.analyze_barrel(Path::new("index.ts"));
        for name in ["utils", "renamedUtils", "ns", "defaultNs"] {
            assert_eq!(
                top_exports[name],
                ExportSource {
                    source_path: PathBuf::from("sub/a.ts"),
                    original_name: None,
                    is_type_only: false,
                    is_namespace: true,
                },
                "expected namespace export for `{name}`"
            );
        }
        assert!(!top_exports["x"].is_namespace);

        // Multi-hop `export *` also preserves `is_namespace`.
        let star_exports = analyzer.analyze_barrel(Path::new("star/index.ts"));
        assert!(star_exports["utils"].is_namespace);
        assert_eq!(star_exports["utils"].original_name, None);
        assert!(star_exports["ns"].is_namespace);
        assert_eq!(star_exports["ns"].original_name, None);
        assert!(!star_exports["x"].is_namespace);
    }
}
