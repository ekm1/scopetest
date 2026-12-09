use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::cache::{CacheError, CacheManager};
use crate::config::Config;
use crate::graph::{DependencyGraph, EdgeKind, NodeKind, SymbolSet};
use crate::resolver::PathResolver;

const MAX_TOP_UNRESOLVED: usize = 15;
const MAX_SAMPLE_IMPORTERS: usize = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnresolvedGroup {
    pub specifier: String,
    pub count: usize,
    pub sample_importers: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DoctorReport {
    pub workspace_kind: String,
    pub workspace_packages: Vec<(String, PathBuf)>,
    pub discovered_tsconfigs: Vec<PathBuf>,
    pub total_files: usize,
    pub test_files: usize,
    pub source_files: usize,
    pub asset_files: usize,
    pub total_edges: usize,
    pub barrel_count: usize,
    pub unresolved_count: usize,
    pub top_unresolved: Vec<UnresolvedGroup>,
    pub cache_exists: bool,
    pub cache_valid: bool,
    pub cache_size_bytes: Option<u64>,
    pub cache_status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EdgeEntryReport {
    pub path: PathBuf,
    pub kind: String,
    pub symbols: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileInspection {
    pub path: PathBuf,
    pub kind: String,
    pub is_test: bool,
    pub is_barrel: bool,
    pub dependencies: Vec<EdgeEntryReport>,
    pub dependents: Vec<EdgeEntryReport>,
    pub external_deps: Vec<String>,
    pub unresolved_imports: Vec<String>,
    pub reachable_tests: Vec<PathBuf>,
    pub reachable_test_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VerifyReport {
    pub predicted_count: usize,
    pub baseline_count: usize,
    pub total_tests: usize,
    pub matched_count: usize,
    pub missed_tests: Vec<PathBuf>,
    pub extra_predicted_tests: Vec<PathBuf>,
    pub skipped_count: usize,
    pub savings_pct: f64,
    pub passed: bool,
}

pub fn run_doctor(
    root: &Path,
    config: &Config,
    graph: &DependencyGraph,
    resolver: &PathResolver,
    cache: &CacheManager,
    expected_config_hash: [u8; 32],
) -> DoctorReport {
    let workspace_kind = detect_workspace_kind(root, resolver);

    let mut workspace_packages: Vec<(String, PathBuf)> = resolver
        .workspace_packages()
        .iter()
        .map(|(name, path)| (name.clone(), DependencyGraph::normalize_rel_path(path)))
        .collect();
    workspace_packages.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut discovered_tsconfigs: Vec<PathBuf> = resolver
        .discovered_tsconfigs()
        .into_iter()
        .map(|p| DependencyGraph::normalize_rel_path(&resolver.to_relative(&p)))
        .collect();
    discovered_tsconfigs.sort();
    discovered_tsconfigs.dedup();

    let total_files = graph.file_count();
    let total_edges = graph.edge_count();

    let mut test_files = 0usize;
    let mut source_files = 0usize;
    let mut asset_files = 0usize;
    let mut barrel_paths: HashSet<PathBuf> = graph
        .barrel_importers()
        .keys()
        .map(|p| DependencyGraph::normalize_rel_path(p))
        .collect();

    for id in graph.get_all_files() {
        let Some(node) = graph.get_file_node(id) else {
            continue;
        };
        if node.is_test || node.kind == NodeKind::Test {
            test_files += 1;
        } else if node.kind == NodeKind::Asset {
            asset_files += 1;
        } else {
            source_files += 1;
        }

        if config.is_barrel_filename(&node.path) {
            barrel_paths.insert(DependencyGraph::normalize_rel_path(&node.path));
        }
    }
    let barrel_count = barrel_paths.len();

    let mut unresolved_count = 0usize;
    let mut grouped_unresolved: BTreeMap<String, (usize, BTreeSet<PathBuf>)> = BTreeMap::new();
    for (importer, specifiers) in graph.unresolved_imports() {
        let norm_importer = DependencyGraph::normalize_rel_path(importer);
        for spec in specifiers {
            unresolved_count += 1;
            let entry = grouped_unresolved
                .entry(spec.clone())
                .or_insert_with(|| (0, BTreeSet::new()));
            entry.0 += 1;
            entry.1.insert(norm_importer.clone());
        }
    }

    let mut top_unresolved: Vec<UnresolvedGroup> = grouped_unresolved
        .into_iter()
        .map(|(specifier, (count, importers))| UnresolvedGroup {
            specifier,
            count,
            sample_importers: importers.into_iter().take(MAX_SAMPLE_IMPORTERS).collect(),
        })
        .collect();
    top_unresolved.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.specifier.cmp(&b.specifier))
    });
    top_unresolved.truncate(MAX_TOP_UNRESOLVED);

    let cache_exists = cache.exists();
    let cache_size_bytes = cache.cache_file_size();
    let (cache_valid, cache_status) = match cache.load(Some(expected_config_hash)) {
        Ok(Some(_)) => (true, "valid".to_string()),
        Ok(None) => (false, "missing".to_string()),
        Err(CacheError::ConfigMismatch) => (false, "config_mismatch".to_string()),
        Err(CacheError::VersionMismatch) => (false, "version_mismatch".to_string()),
        Err(CacheError::Corrupted) => (false, "corrupted".to_string()),
        Err(CacheError::ReadError(_)) => (false, "read_error".to_string()),
        Err(CacheError::WriteError(_)) => (false, "write_error".to_string()),
    };

    DoctorReport {
        workspace_kind,
        workspace_packages,
        discovered_tsconfigs,
        total_files,
        test_files,
        source_files,
        asset_files,
        total_edges,
        barrel_count,
        unresolved_count,
        top_unresolved,
        cache_exists,
        cache_valid,
        cache_size_bytes,
        cache_status,
    }
}

pub fn format_doctor_text(report: &DoctorReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Scopetest Doctor Report");
    let _ = writeln!(out, "=======================");
    let _ = writeln!(
        out,
        "Workspace: {} ({} packages)",
        report.workspace_kind,
        report.workspace_packages.len()
    );
    for (name, path) in &report.workspace_packages {
        let _ = writeln!(out, "  - {} -> {}", name, path.display());
    }

    if report.discovered_tsconfigs.is_empty() {
        let _ = writeln!(out, "Tsconfigs: none");
    } else {
        let _ = writeln!(out, "Tsconfigs ({}):", report.discovered_tsconfigs.len());
        for tsconfig in &report.discovered_tsconfigs {
            let _ = writeln!(out, "  - {}", tsconfig.display());
        }
    }

    let _ = writeln!(
        out,
        "Graph: {} files ({} tests, {} sources, {} assets), {} edges, {} barrels",
        report.total_files,
        report.test_files,
        report.source_files,
        report.asset_files,
        report.total_edges,
        report.barrel_count
    );

    let size_display = report
        .cache_size_bytes
        .map_or_else(|| "N/A".to_string(), |bytes| format!("{bytes} bytes"));
    let _ = writeln!(
        out,
        "Cache: {} (exists: {}, valid: {}, size: {})",
        report.cache_status, report.cache_exists, report.cache_valid, size_display
    );

    if report.unresolved_count == 0 {
        let _ = writeln!(out, "Unresolved imports: 0");
    } else {
        let _ = writeln!(
            out,
            "Unresolved imports: {} (showing top {})",
            report.unresolved_count,
            report.top_unresolved.len()
        );
        for group in &report.top_unresolved {
            let importers: Vec<String> = group
                .sample_importers
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            let _ = writeln!(
                out,
                "  - {} ({}x): {}",
                group.specifier,
                group.count,
                importers.join(", ")
            );
        }
    }

    out
}

pub fn inspect_file(
    root: &Path,
    config: &Config,
    graph: &DependencyGraph,
    file: &Path,
) -> Option<FileInspection> {
    let id = graph
        .get_file_id_relative(root, file)
        .or_else(|| graph.get_file_id(file))?;
    let node = graph.get_file_node(id)?;

    let is_test = node.is_test || node.kind == NodeKind::Test;
    let kind = format_node_kind(node.kind);
    let is_barrel =
        graph.get_barrel_importers(&node.path).is_some() || config.is_barrel_filename(&node.path);

    let mut dependencies: Vec<EdgeEntryReport> = graph
        .get_dependencies_with_edges(id)
        .into_iter()
        .filter_map(|(target_id, edge)| {
            let target_path = graph.get_file_path(target_id)?;
            Some(EdgeEntryReport {
                path: target_path.to_path_buf(),
                kind: format_edge_kind(&edge.kind),
                symbols: format_symbol_set(&edge.symbols),
            })
        })
        .collect();
    dependencies.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.symbols.cmp(&b.symbols))
    });

    let mut dependents: Vec<EdgeEntryReport> = graph
        .get_dependents_with_edges(id)
        .into_iter()
        .filter_map(|(source_id, edge)| {
            let source_path = graph.get_file_path(source_id)?;
            Some(EdgeEntryReport {
                path: source_path.to_path_buf(),
                kind: format_edge_kind(&edge.kind),
                symbols: format_symbol_set(&edge.symbols),
            })
        })
        .collect();
    dependents.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.symbols.cmp(&b.symbols))
    });

    let mut external_deps = graph.get_external_deps(&node.path).to_vec();
    external_deps.sort();
    external_deps.dedup();

    let mut unresolved_imports = graph.get_unresolved_imports(&node.path).to_vec();
    unresolved_imports.sort();
    unresolved_imports.dedup();

    let mut reachable_tests: Vec<PathBuf> = graph
        .get_transitive_dependents(&[id])
        .into_iter()
        .filter_map(|dep_id| graph.get_file_node(dep_id))
        .filter(|dep_node| dep_node.is_test || dep_node.kind == NodeKind::Test)
        .map(|dep_node| dep_node.path.clone())
        .collect();
    reachable_tests.sort();
    reachable_tests.dedup();
    let reachable_test_count = reachable_tests.len();

    Some(FileInspection {
        path: node.path.clone(),
        kind,
        is_test,
        is_barrel,
        dependencies,
        dependents,
        external_deps,
        unresolved_imports,
        reachable_tests,
        reachable_test_count,
    })
}

pub fn format_inspection_text(inspection: &FileInspection) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "File: {}", inspection.path.display());
    let _ = writeln!(
        out,
        "Kind: {} (test: {}, barrel: {})",
        inspection.kind, inspection.is_test, inspection.is_barrel
    );

    if inspection.dependencies.is_empty() {
        let _ = writeln!(out, "Dependencies: none");
    } else {
        let _ = writeln!(out, "Dependencies ({}):", inspection.dependencies.len());
        for dep in &inspection.dependencies {
            let _ = writeln!(out, "  - {}", format_edge_entry(dep));
        }
    }

    if inspection.dependents.is_empty() {
        let _ = writeln!(out, "Dependents: none");
    } else {
        let _ = writeln!(out, "Dependents ({}):", inspection.dependents.len());
        for dep in &inspection.dependents {
            let _ = writeln!(out, "  - {}", format_edge_entry(dep));
        }
    }

    if inspection.external_deps.is_empty() {
        let _ = writeln!(out, "External dependencies: none");
    } else {
        let _ = writeln!(
            out,
            "External dependencies ({}):",
            inspection.external_deps.len()
        );
        for ext in &inspection.external_deps {
            let _ = writeln!(out, "  - {ext}");
        }
    }

    if inspection.unresolved_imports.is_empty() {
        let _ = writeln!(out, "Unresolved imports: none");
    } else {
        let _ = writeln!(
            out,
            "Unresolved imports ({}):",
            inspection.unresolved_imports.len()
        );
        for spec in &inspection.unresolved_imports {
            let _ = writeln!(out, "  - {spec}");
        }
    }

    if inspection.reachable_tests.is_empty() {
        let _ = writeln!(out, "Reachable tests: none");
    } else {
        let _ = writeln!(
            out,
            "Reachable tests ({}):",
            inspection.reachable_test_count
        );
        for test in &inspection.reachable_tests {
            let _ = writeln!(out, "  - {}", test.display());
        }
    }

    out
}

pub fn parse_baseline_tests(root: &Path, content: &str) -> Vec<PathBuf> {
    let trimmed = content.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut raw_entries: Vec<String> = Vec::new();
    let mut parsed_as_json = false;

    if (trimmed.starts_with('[') || trimmed.starts_with('{'))
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed)
    {
        match value {
            serde_json::Value::Array(arr) => {
                parsed_as_json = true;
                for item in arr {
                    if let Some(s) = item.as_str() {
                        raw_entries.push(s.to_string());
                    }
                }
            }
            serde_json::Value::Object(obj) => {
                if let Some(serde_json::Value::Array(tests)) = obj.get("tests") {
                    parsed_as_json = true;
                    for item in tests {
                        if let Some(s) = item.as_str() {
                            raw_entries.push(s.to_string());
                        }
                    }
                } else if let Some(serde_json::Value::Array(results)) = obj.get("testResults") {
                    parsed_as_json = true;
                    for item in results {
                        if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                            raw_entries.push(name.to_string());
                        }
                    }
                } else {
                    parsed_as_json = true;
                }
            }
            _ => {}
        }
    }

    if !parsed_as_json {
        for line in trimmed.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            for token in line.split_whitespace() {
                if token.starts_with('#') {
                    break;
                }
                raw_entries.push(token.to_string());
            }
        }
    }

    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for entry in raw_entries {
        let normalized = normalize_path_relative_to_root(root, Path::new(&entry));
        if !normalized.as_os_str().is_empty() && seen.insert(normalized.clone()) {
            result.push(normalized);
        }
    }
    result
}

/// Strictly parses a baseline test list from JSON or line-oriented plain text.
///
/// - Empty or whitespace-only input returns `Ok(Vec::new())`.
/// - Input starting with `{` or `[` must be valid JSON matching one of:
///   - an array of test path strings (`["src/a.spec.ts"]`),
///   - an object with a `"tests"` array of strings, or
///   - Jest JSON output with a `"testResults"` array of objects containing `"name"`.
/// - Plain-text input is parsed line-by-line (preserving spaces in file paths), skipping blank
///   lines, `#` comments, and common npm/yarn/pnpm script banner lines.
pub fn parse_baseline_tests_strict(root: &Path, content: &str) -> Result<Vec<PathBuf>, String> {
    let trimmed = content.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let mut raw_entries: Vec<String> = Vec::new();

    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        let value: serde_json::Value =
            serde_json::from_str(trimmed).map_err(|err| format!("Invalid baseline JSON: {err}"))?;

        match value {
            serde_json::Value::Array(arr) => {
                for (idx, item) in arr.iter().enumerate() {
                    let Some(s) = item.as_str() else {
                        return Err(format!(
                            "Invalid baseline JSON array: expected string at index {idx}"
                        ));
                    };
                    raw_entries.push(s.to_string());
                }
            }
            serde_json::Value::Object(obj) => {
                if let Some(tests_val) = obj.get("tests") {
                    let Some(tests) = tests_val.as_array() else {
                        return Err(
                            "Invalid baseline JSON: expected 'tests' to be an array of strings"
                                .to_string(),
                        );
                    };
                    for (idx, item) in tests.iter().enumerate() {
                        let Some(s) = item.as_str() else {
                            return Err(format!(
                                "Invalid baseline JSON: expected string in 'tests' at index {idx}"
                            ));
                        };
                        raw_entries.push(s.to_string());
                    }
                } else if let Some(results_val) = obj.get("testResults") {
                    let Some(results) = results_val.as_array() else {
                        return Err(
                            "Invalid baseline JSON: expected 'testResults' to be an array of objects"
                                .to_string(),
                        );
                    };
                    for (idx, item) in results.iter().enumerate() {
                        let Some(name) = item.get("name").and_then(|v| v.as_str()) else {
                            return Err(format!(
                                "Invalid baseline JSON: expected object with string 'name' in 'testResults' at index {idx}"
                            ));
                        };
                        raw_entries.push(name.to_string());
                    }
                } else {
                    return Err(
                        "Unrecognized baseline JSON format: expected an array of test paths, an object with 'tests', or Jest output with 'testResults'"
                            .to_string(),
                    );
                }
            }
            _ => {
                return Err(
                    "Unrecognized baseline JSON format: expected an array of test paths, an object with 'tests', or Jest output with 'testResults'"
                        .to_string(),
                );
            }
        }
    } else {
        for line in trimmed.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || is_runner_banner_line(line) {
                continue;
            }
            let whole_rel = normalize_path_relative_to_root(root, Path::new(line));
            let tokens: Vec<&str> = line.split_whitespace().collect();
            if tokens.len() > 1
                && !root.join(&whole_rel).exists()
                && tokens
                    .iter()
                    .all(|tok| !tok.starts_with('#') && Path::new(tok).extension().is_some())
            {
                for tok in tokens {
                    raw_entries.push(tok.to_string());
                }
            } else {
                raw_entries.push(line.to_string());
            }
        }
    }

    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for entry in raw_entries {
        let normalized = normalize_path_relative_to_root(root, Path::new(&entry));
        if !normalized.as_os_str().is_empty() && seen.insert(normalized.clone()) {
            result.push(normalized);
        }
    }
    Ok(result)
}

fn is_runner_banner_line(line: &str) -> bool {
    line == ">"
        || line.starts_with("> ")
        || line.starts_with("npm WARN")
        || line.starts_with("npm warn")
        || line.starts_with("npm notice")
        || line.starts_with("yarn run v")
        || line.starts_with("Done in ")
}

pub fn verify_against_baseline(
    root: &Path,
    predicted: &[PathBuf],
    baseline: &[PathBuf],
    total_tests: usize,
) -> VerifyReport {
    let predicted_set: BTreeSet<PathBuf> = predicted
        .iter()
        .map(|p| normalize_path_relative_to_root(root, p))
        .filter(|p| !p.as_os_str().is_empty())
        .collect();

    let baseline_set: BTreeSet<PathBuf> = baseline
        .iter()
        .map(|p| normalize_path_relative_to_root(root, p))
        .filter(|p| !p.as_os_str().is_empty())
        .collect();

    let missed_tests: Vec<PathBuf> = baseline_set.difference(&predicted_set).cloned().collect();
    let extra_predicted_tests: Vec<PathBuf> =
        predicted_set.difference(&baseline_set).cloned().collect();
    let matched_count = baseline_set.intersection(&predicted_set).count();

    let predicted_count = predicted_set.len();
    let baseline_count = baseline_set.len();
    let skipped_count = total_tests.saturating_sub(predicted_count);
    let savings_pct = if total_tests == 0 {
        0.0
    } else {
        (skipped_count as f64 / total_tests as f64) * 100.0
    };
    let passed = missed_tests.is_empty();

    VerifyReport {
        predicted_count,
        baseline_count,
        total_tests,
        matched_count,
        missed_tests,
        extra_predicted_tests,
        skipped_count,
        savings_pct,
        passed,
    }
}

pub fn format_verify_text(report: &VerifyReport) -> String {
    let mut out = String::new();
    let status = if report.passed { "PASS" } else { "FAIL" };
    let _ = writeln!(out, "Scopetest Shadow Verification: {status}");
    let _ = writeln!(
        out,
        "Predicted: {} / {} tests (skipped: {}, savings: {:.1}%)",
        report.predicted_count, report.total_tests, report.skipped_count, report.savings_pct
    );
    let _ = writeln!(
        out,
        "Baseline:  {} tests (matched: {})",
        report.baseline_count, report.matched_count
    );

    if report.missed_tests.is_empty() {
        let _ = writeln!(out, "Missed tests (0): none");
    } else {
        let _ = writeln!(out, "Missed tests ({}):", report.missed_tests.len());
        for test in &report.missed_tests {
            let _ = writeln!(out, "  - {}", test.display());
        }
    }

    if report.extra_predicted_tests.is_empty() {
        let _ = writeln!(out, "Extra predicted tests (0): none");
    } else {
        let _ = writeln!(
            out,
            "Extra predicted tests ({}):",
            report.extra_predicted_tests.len()
        );
        for test in &report.extra_predicted_tests {
            let _ = writeln!(out, "  - {}", test.display());
        }
    }

    out
}

fn detect_workspace_kind(root: &Path, resolver: &PathResolver) -> String {
    let bases = [root, resolver.canonical_root()];
    for base in bases {
        if base.join("pnpm-workspace.yaml").is_file() {
            return "pnpm".to_string();
        }
    }

    for base in bases {
        let pkg_json_path = base.join("package.json");
        if pkg_json_path.is_file()
            && let Ok(content) = std::fs::read_to_string(&pkg_json_path)
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&content)
            && val
                .get("workspaces")
                .is_some_and(|w| w.is_array() || w.is_object())
        {
            return "npm/yarn".to_string();
        }
    }

    "single-package".to_string()
}

fn format_node_kind(kind: NodeKind) -> String {
    match kind {
        NodeKind::Source => "source".to_string(),
        NodeKind::Test => "test".to_string(),
        NodeKind::Asset => "asset".to_string(),
    }
}

fn format_edge_kind(kind: &EdgeKind) -> String {
    match kind {
        EdgeKind::Direct => "direct".to_string(),
        EdgeKind::BarrelExpanded { via } => {
            let norm_via = DependencyGraph::normalize_rel_path(via);
            format!("barrel_expanded (via {})", norm_via.to_string_lossy())
        }
        EdgeKind::TypeOnly => "type_only".to_string(),
        EdgeKind::Asset => "asset".to_string(),
        EdgeKind::Framework => "framework".to_string(),
        EdgeKind::RuntimeCoverage => "runtime_coverage".to_string(),
    }
}

fn format_symbol_set(symbols: &SymbolSet) -> Vec<String> {
    match symbols {
        SymbolSet::All => vec!["*".to_string()],
        SymbolSet::Named(names) => {
            let mut sorted = names.clone();
            sorted.sort();
            sorted.dedup();
            sorted
        }
    }
}

fn format_edge_entry(entry: &EdgeEntryReport) -> String {
    if entry.symbols.is_empty() {
        format!("{} [{}]", entry.path.display(), entry.kind)
    } else {
        format!(
            "{} [{}: {}]",
            entry.path.display(),
            entry.kind,
            entry.symbols.join(", ")
        )
    }
}

fn normalize_path_relative_to_root(root: &Path, path: &Path) -> PathBuf {
    let raw_str = path.to_string_lossy();
    let trimmed = raw_str.trim();
    if trimmed.is_empty() {
        return PathBuf::new();
    }

    let norm_path = DependencyGraph::normalize_rel_path(Path::new(trimmed));
    if norm_path.as_os_str().is_empty() || norm_path == Path::new(".") {
        return PathBuf::new();
    }

    let norm_root = DependencyGraph::normalize_rel_path(root);
    if !norm_root.as_os_str().is_empty()
        && norm_root != Path::new(".")
        && let Ok(rel) = norm_path.strip_prefix(&norm_root)
    {
        let clean_rel = DependencyGraph::normalize_rel_path(rel);
        return if clean_rel == Path::new(".") {
            PathBuf::new()
        } else {
            clean_rel
        };
    }

    if let Ok(canon_root) = std::fs::canonicalize(root) {
        let norm_canon_root = DependencyGraph::normalize_rel_path(&canon_root);
        if let Ok(rel) = norm_path.strip_prefix(&norm_canon_root) {
            let clean_rel = DependencyGraph::normalize_rel_path(rel);
            return if clean_rel == Path::new(".") {
                PathBuf::new()
            } else {
                clean_rel
            };
        }

        let probe_path = if norm_path.is_absolute() {
            norm_path.clone()
        } else {
            canon_root.join(&norm_path)
        };
        if let Some(canon_file) = canonicalize_with_existing_ancestor(&probe_path) {
            let norm_canon_file = DependencyGraph::normalize_rel_path(&canon_file);
            if let Ok(rel) = norm_canon_file.strip_prefix(&norm_canon_root) {
                let clean_rel = DependencyGraph::normalize_rel_path(rel);
                return if clean_rel == Path::new(".") {
                    PathBuf::new()
                } else {
                    clean_rel
                };
            }
            if !norm_root.as_os_str().is_empty()
                && norm_root != Path::new(".")
                && let Ok(rel) = norm_canon_file.strip_prefix(&norm_root)
            {
                let clean_rel = DependencyGraph::normalize_rel_path(rel);
                return if clean_rel == Path::new(".") {
                    PathBuf::new()
                } else {
                    clean_rel
                };
            }
        }
    }

    norm_path
}

fn canonicalize_with_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let normalized = DependencyGraph::normalize_rel_path(path);
    if let Ok(canonical) = std::fs::canonicalize(&normalized) {
        return Some(canonical);
    }

    let mut tail = Vec::new();
    let mut current = normalized.as_path();
    while let Some(file_name) = current.file_name() {
        tail.push(file_name.to_os_string());
        let Some(parent) = current.parent() else {
            break;
        };
        if let Ok(canonical_parent) = std::fs::canonicalize(parent) {
            let mut out = canonical_parent;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return Some(DependencyGraph::normalize_rel_path(&out));
        }
        current = parent;
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    use crate::cache::CACHE_VERSION;
    use crate::graph::{EdgeData, FileNode, SerializedGraph};

    #[test]
    fn test_run_doctor_pnpm_unresolved_and_cache_statuses() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::write(
            root.join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n",
        )
        .unwrap();
        fs::write(root.join("tsconfig.json"), r#"{"compilerOptions": {}}"#).unwrap();

        let pkg_a = root.join("packages").join("alpha");
        let pkg_b = root.join("packages").join("beta");
        fs::create_dir_all(pkg_a.join("src")).unwrap();
        fs::create_dir_all(pkg_b.join("src")).unwrap();
        fs::write(pkg_a.join("package.json"), r#"{"name": "@repo/alpha"}"#).unwrap();
        fs::write(pkg_b.join("package.json"), r#"{"name": "@repo/beta"}"#).unwrap();
        fs::write(pkg_a.join("tsconfig.json"), r#"{"compilerOptions": {}}"#).unwrap();

        let config = Config::default();
        let resolver = PathResolver::new(root.to_path_buf());
        let cache = CacheManager::new(root);
        let expected_hash = [9u8; 32];

        let mut graph = DependencyGraph::new();
        graph.set_config_hash(expected_hash);

        let idx = graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("packages/alpha/src/index.ts"),
            false,
            NodeKind::Source,
            1,
            0,
            10,
            [1u8; 32],
        ));
        let util = graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("packages/alpha/src/util.ts"),
            false,
            NodeKind::Source,
            1,
            0,
            10,
            [2u8; 32],
        ));
        let asset = graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("packages/alpha/src/logo.svg"),
            false,
            NodeKind::Asset,
            1,
            0,
            10,
            [3u8; 32],
        ));
        let test_a = graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("packages/alpha/src/util.spec.ts"),
            true,
            NodeKind::Test,
            1,
            0,
            10,
            [4u8; 32],
        ));
        let test_b = graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("packages/beta/src/app.test.ts"),
            true,
            NodeKind::Test,
            1,
            0,
            10,
            [5u8; 32],
        ));

        graph.add_dependency(idx, util);
        graph.add_dependency_with_data(
            test_a,
            asset,
            EdgeData {
                kind: EdgeKind::Asset,
                symbols: SymbolSet::All,
            },
        );
        graph.add_dependency(test_b, util);
        graph.add_barrel_importer(
            PathBuf::from("packages/alpha/src/index.ts"),
            PathBuf::from("packages/beta/src/app.test.ts"),
        );

        // Add >15 distinct unresolved specifiers and >3 importers for the top one.
        graph.set_unresolved_imports(
            PathBuf::from("src/z_imp.ts"),
            vec!["./shared-missing".to_string(), "./tie-b".to_string()],
        );
        graph.set_unresolved_imports(
            PathBuf::from("src/a_imp.ts"),
            vec!["./shared-missing".to_string(), "./tie-a".to_string()],
        );
        graph.set_unresolved_imports(
            PathBuf::from("src/c_imp.ts"),
            vec!["./shared-missing".to_string()],
        );
        graph.set_unresolved_imports(
            PathBuf::from("src/b_imp.ts"),
            vec!["./shared-missing".to_string()],
        );
        for i in 1..=15 {
            graph.set_unresolved_imports(
                PathBuf::from(format!("src/extra_{i:02}.ts")),
                vec![format!("./missing-{i:02}")],
            );
        }

        // 1. Missing cache
        let report_missing = run_doctor(root, &config, &graph, &resolver, &cache, expected_hash);
        assert_eq!(report_missing.workspace_kind, "pnpm");
        assert_eq!(
            report_missing.workspace_packages,
            vec![
                ("@repo/alpha".to_string(), PathBuf::from("packages/alpha")),
                ("@repo/beta".to_string(), PathBuf::from("packages/beta")),
            ]
        );
        assert_eq!(
            report_missing.discovered_tsconfigs,
            vec![
                PathBuf::from("packages/alpha/tsconfig.json"),
                PathBuf::from("tsconfig.json"),
            ]
        );
        assert_eq!(report_missing.total_files, 5);
        assert_eq!(report_missing.test_files, 2);
        assert_eq!(report_missing.source_files, 2);
        assert_eq!(report_missing.asset_files, 1);
        assert_eq!(report_missing.total_edges, 3);
        assert_eq!(report_missing.barrel_count, 1);
        assert_eq!(report_missing.unresolved_count, 21);
        assert_eq!(report_missing.top_unresolved.len(), 15);
        assert_eq!(
            report_missing.top_unresolved[0],
            UnresolvedGroup {
                specifier: "./shared-missing".to_string(),
                count: 4,
                sample_importers: vec![
                    PathBuf::from("src/a_imp.ts"),
                    PathBuf::from("src/b_imp.ts"),
                    PathBuf::from("src/c_imp.ts"),
                ],
            }
        );
        // Tie-break at count 1 by specifier ascending
        assert_eq!(report_missing.top_unresolved[1].specifier, "./missing-01");
        assert!(!report_missing.cache_exists);
        assert!(!report_missing.cache_valid);
        assert_eq!(report_missing.cache_size_bytes, None);
        assert_eq!(report_missing.cache_status, "missing");

        // 2. Valid cache
        cache.save(&graph).unwrap();
        let report_valid = run_doctor(root, &config, &graph, &resolver, &cache, expected_hash);
        assert!(report_valid.cache_exists);
        assert!(report_valid.cache_valid);
        assert!(report_valid.cache_size_bytes.is_some_and(|s| s > 0));
        assert_eq!(report_valid.cache_status, "valid");

        // 3. Config mismatch
        let report_mismatch = run_doctor(root, &config, &graph, &resolver, &cache, [77u8; 32]);
        assert!(report_mismatch.cache_exists);
        assert!(!report_mismatch.cache_valid);
        assert_eq!(report_mismatch.cache_status, "config_mismatch");

        // 4. Version mismatch
        let bad_version = SerializedGraph {
            version: CACHE_VERSION + 1,
            config_hash: expected_hash,
            nodes: vec![],
            edges: vec![],
            barrel_importers: vec![],
            external_deps: vec![],
            unresolved_imports: vec![],
            unparsed_files: vec![],
        };
        fs::write(
            root.join(".scopetest").join("cache.bin"),
            postcard::to_allocvec(&bad_version).unwrap(),
        )
        .unwrap();
        let report_ver = run_doctor(root, &config, &graph, &resolver, &cache, expected_hash);
        assert!(report_ver.cache_exists);
        assert!(!report_ver.cache_valid);
        assert_eq!(report_ver.cache_status, "version_mismatch");

        // 5. Corrupted cache
        fs::write(root.join(".scopetest").join("cache.bin"), b"not-postcard").unwrap();
        let report_corrupted = run_doctor(root, &config, &graph, &resolver, &cache, expected_hash);
        assert!(report_corrupted.cache_exists);
        assert!(!report_corrupted.cache_valid);
        assert_eq!(report_corrupted.cache_status, "corrupted");
    }

    #[test]
    fn test_run_doctor_npm_yarn_and_single_package_workspace_detection() {
        let temp_npm = TempDir::new().unwrap();
        let root_npm = temp_npm.path();
        fs::write(
            root_npm.join("package.json"),
            r#"{"name": "root", "workspaces": ["packages/*"]}"#,
        )
        .unwrap();
        fs::create_dir_all(root_npm.join("packages").join("web")).unwrap();
        fs::write(
            root_npm.join("packages").join("web").join("package.json"),
            r#"{"name": "web"}"#,
        )
        .unwrap();

        let config = Config::default();
        let graph = DependencyGraph::new();
        let resolver_npm = PathResolver::new(root_npm.to_path_buf());
        let cache_npm = CacheManager::new(root_npm);

        let report_npm = run_doctor(
            root_npm,
            &config,
            &graph,
            &resolver_npm,
            &cache_npm,
            [0; 32],
        );
        assert_eq!(report_npm.workspace_kind, "npm/yarn");
        assert_eq!(
            report_npm.workspace_packages,
            vec![("web".to_string(), PathBuf::from("packages/web"))]
        );

        let temp_single = TempDir::new().unwrap();
        let root_single = temp_single.path();
        fs::write(root_single.join("package.json"), r#"{"name": "solo"}"#).unwrap();
        let resolver_single = PathResolver::new(root_single.to_path_buf());
        let cache_single = CacheManager::new(root_single);

        let report_single = run_doctor(
            root_single,
            &config,
            &graph,
            &resolver_single,
            &cache_single,
            [0; 32],
        );
        assert_eq!(report_single.workspace_kind, "single-package");
        assert!(report_single.workspace_packages.is_empty());
    }

    #[test]
    fn test_format_doctor_text() {
        let report = DoctorReport {
            workspace_kind: "pnpm".to_string(),
            workspace_packages: vec![("@acme/ui".to_string(), PathBuf::from("packages/ui"))],
            discovered_tsconfigs: vec![PathBuf::from("tsconfig.json")],
            total_files: 12,
            test_files: 4,
            source_files: 7,
            asset_files: 1,
            total_edges: 18,
            barrel_count: 2,
            unresolved_count: 3,
            top_unresolved: vec![UnresolvedGroup {
                specifier: "./missing".to_string(),
                count: 3,
                sample_importers: vec![PathBuf::from("src/a.ts"), PathBuf::from("src/b.ts")],
            }],
            cache_exists: true,
            cache_valid: true,
            cache_size_bytes: Some(2048),
            cache_status: "valid".to_string(),
        };

        let text = format_doctor_text(&report);
        assert!(text.contains("Workspace: pnpm (1 packages)"));
        assert!(text.contains("@acme/ui -> packages/ui"));
        assert!(text.contains("Tsconfigs (1):"));
        assert!(text.contains("tsconfig.json"));
        assert!(text.contains("12 files (4 tests, 7 sources, 1 assets), 18 edges, 2 barrels"));
        assert!(text.contains("Cache: valid (exists: true, valid: true, size: 2048 bytes)"));
        assert!(text.contains("Unresolved imports: 3 (showing top 1)"));
        assert!(text.contains("./missing (3x): src/a.ts, src/b.ts"));
    }

    #[test]
    fn test_inspect_file_and_formatter() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let config = Config::default();

        let mut graph = DependencyGraph::new();
        let leaf = graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("src/leaf.ts"),
            false,
            NodeKind::Source,
            1,
            0,
            10,
            [1u8; 32],
        ));
        graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("src/index.ts"),
            false,
            NodeKind::Source,
            1,
            0,
            10,
            [2u8; 32],
        ));
        let types = graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("src/types.ts"),
            false,
            NodeKind::Source,
            1,
            0,
            10,
            [3u8; 32],
        ));
        let asset = graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("src/logo.svg"),
            false,
            NodeKind::Asset,
            1,
            0,
            10,
            [4u8; 32],
        ));
        let feature = graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("src/feature.ts"),
            false,
            NodeKind::Source,
            1,
            0,
            10,
            [5u8; 32],
        ));
        let spec = graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("src/feature.spec.ts"),
            true,
            NodeKind::Test,
            1,
            0,
            10,
            [6u8; 32],
        ));
        let spec_via_barrel = graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("src/barrel.spec.ts"),
            true,
            NodeKind::Test,
            1,
            0,
            10,
            [7u8; 32],
        ));

        graph.add_dependency_with_data(
            feature,
            leaf,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::Named(vec!["zeta".to_string(), "alpha".to_string()]),
            },
        );
        graph.add_dependency_with_data(
            feature,
            types,
            EdgeData {
                kind: EdgeKind::TypeOnly,
                symbols: SymbolSet::Named(vec!["ConfigType".to_string()]),
            },
        );
        graph.add_dependency_with_data(
            feature,
            asset,
            EdgeData {
                kind: EdgeKind::Asset,
                symbols: SymbolSet::All,
            },
        );
        graph.add_dependency_with_data(
            spec,
            feature,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::All,
            },
        );
        graph.add_dependency_with_data(
            spec_via_barrel,
            leaf,
            EdgeData {
                kind: EdgeKind::BarrelExpanded {
                    via: PathBuf::from("src/index.ts"),
                },
                symbols: SymbolSet::Named(vec!["alpha".to_string()]),
            },
        );
        graph.add_barrel_importer(
            PathBuf::from("src/index.ts"),
            PathBuf::from("src/barrel.spec.ts"),
        );
        graph.set_external_deps(
            PathBuf::from("src/feature.ts"),
            vec!["zod".to_string(), "react".to_string()],
        );
        graph.set_unresolved_imports(PathBuf::from("src/feature.ts"), vec!["./ghost".to_string()]);

        // Lookup works via relative path, ./ prefix, absolute root-relative, and fallback
        let insp_rel = inspect_file(root, &config, &graph, Path::new("src/feature.ts")).unwrap();
        let insp_dot = inspect_file(root, &config, &graph, Path::new("./src/feature.ts")).unwrap();
        let insp_abs = inspect_file(root, &config, &graph, &root.join("src/feature.ts")).unwrap();
        let insp_fallback = inspect_file(
            root,
            &config,
            &graph,
            Path::new("/other/clone/src/feature.ts"),
        )
        .unwrap();
        assert_eq!(insp_rel, insp_dot);
        assert_eq!(insp_rel, insp_abs);
        assert_eq!(insp_rel, insp_fallback);

        assert_eq!(insp_rel.path, PathBuf::from("src/feature.ts"));
        assert_eq!(insp_rel.kind, "source");
        assert!(!insp_rel.is_test);
        assert!(!insp_rel.is_barrel);
        assert_eq!(
            insp_rel.dependencies,
            vec![
                EdgeEntryReport {
                    path: PathBuf::from("src/leaf.ts"),
                    kind: "direct".to_string(),
                    symbols: vec!["alpha".to_string(), "zeta".to_string()],
                },
                EdgeEntryReport {
                    path: PathBuf::from("src/logo.svg"),
                    kind: "asset".to_string(),
                    symbols: vec!["*".to_string()],
                },
                EdgeEntryReport {
                    path: PathBuf::from("src/types.ts"),
                    kind: "type_only".to_string(),
                    symbols: vec!["ConfigType".to_string()],
                },
            ]
        );
        assert_eq!(
            insp_rel.dependents,
            vec![EdgeEntryReport {
                path: PathBuf::from("src/feature.spec.ts"),
                kind: "direct".to_string(),
                symbols: vec!["*".to_string()],
            }]
        );
        assert_eq!(
            insp_rel.external_deps,
            vec!["react".to_string(), "zod".to_string()]
        );
        assert_eq!(insp_rel.unresolved_imports, vec!["./ghost".to_string()]);
        assert_eq!(
            insp_rel.reachable_tests,
            vec![PathBuf::from("src/feature.spec.ts")]
        );
        assert_eq!(insp_rel.reachable_test_count, 1);

        // Leaf file reaches both direct test and barrel-expanded test
        let insp_leaf = inspect_file(root, &config, &graph, Path::new("src/leaf.ts")).unwrap();
        assert_eq!(
            insp_leaf.dependents,
            vec![
                EdgeEntryReport {
                    path: PathBuf::from("src/barrel.spec.ts"),
                    kind: "barrel_expanded (via src/index.ts)".to_string(),
                    symbols: vec!["alpha".to_string()],
                },
                EdgeEntryReport {
                    path: PathBuf::from("src/feature.ts"),
                    kind: "direct".to_string(),
                    symbols: vec!["alpha".to_string(), "zeta".to_string()],
                },
            ]
        );
        assert_eq!(
            insp_leaf.reachable_tests,
            vec![
                PathBuf::from("src/barrel.spec.ts"),
                PathBuf::from("src/feature.spec.ts"),
            ]
        );
        assert_eq!(insp_leaf.reachable_test_count, 2);

        // Barrel file and test file flags
        let insp_barrel = inspect_file(root, &config, &graph, Path::new("src/index.ts")).unwrap();
        assert!(insp_barrel.is_barrel);
        assert!(!insp_barrel.is_test);

        let insp_spec =
            inspect_file(root, &config, &graph, Path::new("src/feature.spec.ts")).unwrap();
        assert_eq!(insp_spec.kind, "test");
        assert!(insp_spec.is_test);
        assert_eq!(
            insp_spec.reachable_tests,
            vec![PathBuf::from("src/feature.spec.ts")]
        );

        // Missing file returns None
        assert!(inspect_file(root, &config, &graph, Path::new("src/nonexistent.ts")).is_none());

        let text = format_inspection_text(&insp_rel);
        assert!(text.contains("File: src/feature.ts"));
        assert!(text.contains("Kind: source (test: false, barrel: false)"));
        assert!(text.contains("src/leaf.ts [direct: alpha, zeta]"));
        assert!(text.contains("src/logo.svg [asset: *]"));
        assert!(text.contains("src/types.ts [type_only: ConfigType]"));
        assert!(text.contains("External dependencies (2):"));
        assert!(text.contains("react"));
        assert!(text.contains("Unresolved imports (1):"));
        assert!(text.contains("./ghost"));
        assert!(text.contains("Reachable tests (1):"));
        assert!(text.contains("src/feature.spec.ts"));
    }

    #[test]
    fn test_parse_baseline_tests_all_formats() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        // 1. JSON array of strings (including absolute, ./, backslashes, duplicate)
        let abs_b = root.join("src").join("b.spec.ts");
        let json_array = format!(
            r#"["./src/a.spec.ts", "{}", "src\\c.test.ts", "src/a.spec.ts"]"#,
            abs_b.to_string_lossy().replace('\\', "\\\\")
        );
        assert_eq!(
            parse_baseline_tests(root, &json_array),
            vec![
                PathBuf::from("src/a.spec.ts"),
                PathBuf::from("src/b.spec.ts"),
                PathBuf::from("src/c.test.ts"),
            ]
        );

        // 2. JSON object with "tests" array (e.g. scopetest --format json)
        let json_obj = r#"{
            "tests": ["src/unit.spec.ts", "./src/int.test.ts"],
            "sources": ["src/index.ts"]
        }"#;
        assert_eq!(
            parse_baseline_tests(root, json_obj),
            vec![
                PathBuf::from("src/unit.spec.ts"),
                PathBuf::from("src/int.test.ts"),
            ]
        );

        // 3. Jest JSON with "testResults"
        let jest_json = format!(
            r#"{{
                "numTotalTests": 2,
                "testResults": [
                    {{"name": "{}", "status": "passed"}},
                    {{"name": "{}", "status": "failed"}}
                ]
            }}"#,
            root.join("packages/ui/Button.spec.tsx")
                .to_string_lossy()
                .replace('\\', "\\\\"),
            root.join("packages/core/math.test.ts")
                .to_string_lossy()
                .replace('\\', "\\\\"),
        );
        assert_eq!(
            parse_baseline_tests(root, &jest_json),
            vec![
                PathBuf::from("packages/ui/Button.spec.tsx"),
                PathBuf::from("packages/core/math.test.ts"),
            ]
        );

        // 4. Empty JSON payloads stay empty (do not fall back to plain token parsing)
        assert!(parse_baseline_tests(root, "[]").is_empty());
        assert!(parse_baseline_tests(root, "{}").is_empty());
        assert!(parse_baseline_tests(root, r#"{"tests": []}"#).is_empty());

        // 5. Plain whitespace/newline list with comments & blank lines
        let plain = "
            # Full-line comment
            ./src/first.spec.ts  src/second.test.ts # trailing comment
            
            src\\third.spec.ts
            # Another comment
            src/first.spec.ts
        ";
        assert_eq!(
            parse_baseline_tests(root, plain),
            vec![
                PathBuf::from("src/first.spec.ts"),
                PathBuf::from("src/second.test.ts"),
                PathBuf::from("src/third.spec.ts"),
            ]
        );
    }

    #[test]
    fn test_parse_baseline_tests_strict_json_validation_banners_and_spaces() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        // Empty input succeeds with empty list
        assert!(
            parse_baseline_tests_strict(root, "   \n  ")
                .unwrap()
                .is_empty()
        );
        assert!(parse_baseline_tests_strict(root, "[]").unwrap().is_empty());
        assert!(
            parse_baseline_tests_strict(root, r#"{"tests": []}"#)
                .unwrap()
                .is_empty()
        );

        // Unrecognized JSON object keys must error
        let empty_obj_err = parse_baseline_tests_strict(root, "{}").unwrap_err();
        assert!(empty_obj_err.contains("Unrecognized baseline JSON format"));

        let wrong_key_err =
            parse_baseline_tests_strict(root, r#"{"files": ["src/a.spec.ts"]}"#).unwrap_err();
        assert!(wrong_key_err.contains("Unrecognized baseline JSON format"));

        // Invalid JSON or non-string array entries must error
        assert!(parse_baseline_tests_strict(root, r#"{"tests": ["#).is_err());
        assert!(parse_baseline_tests_strict(root, r#"[123]"#).is_err());
        assert!(parse_baseline_tests_strict(root, r#"{"tests": [true]}"#).is_err());
        assert!(parse_baseline_tests_strict(root, r#"{"testResults": [{}]}"#).is_err());

        // Valid JSON formats parse and normalize properly
        assert_eq!(
            parse_baseline_tests_strict(root, r#"["./src/a.spec.ts", "src/a.spec.ts"]"#).unwrap(),
            vec![PathBuf::from("src/a.spec.ts")]
        );
        assert_eq!(
            parse_baseline_tests_strict(root, r#"{"tests": ["src/b.spec.ts"]}"#).unwrap(),
            vec![PathBuf::from("src/b.spec.ts")]
        );
        assert_eq!(
            parse_baseline_tests_strict(
                root,
                r#"{"testResults": [{"name": "src/c.spec.ts", "status": "passed"}]}"#
            )
            .unwrap(),
            vec![PathBuf::from("src/c.spec.ts")]
        );

        // npm/yarn/pnpm banner lines are stripped cleanly
        let npm_output = "> pkg@1.0.0 test\n> jest --listTests\nsrc/a.spec.ts\n";
        assert_eq!(
            parse_baseline_tests_strict(root, npm_output).unwrap(),
            vec![PathBuf::from("src/a.spec.ts")]
        );

        let mixed_banners = "\
            # comment line\n\
            npm WARN deprecated foo@1.0.0\n\
            npm notice New minor version available\n\
            yarn run v1.22.19\n\
            > jest --listTests\n\
            \n\
            src/my dir/a.spec.ts\n\
            Done in 0.42s.\n\
        ";
        assert_eq!(
            parse_baseline_tests_strict(root, mixed_banners).unwrap(),
            vec![PathBuf::from("src/my dir/a.spec.ts")]
        );
    }

    #[test]
    fn test_verify_against_baseline_and_formatter() {
        let root = Path::new("/virtual/repo");

        // Passing case (predicted is a superset of baseline)
        let predicted = vec![
            PathBuf::from("src/b.spec.ts"),
            PathBuf::from("./src/a.spec.ts"),
            PathBuf::from("/virtual/repo/src/extra.spec.ts"),
        ];
        let baseline = vec![
            PathBuf::from("/virtual/repo/src/a.spec.ts"),
            PathBuf::from("src\\b.spec.ts"),
        ];

        let pass_report = verify_against_baseline(root, &predicted, &baseline, 10);
        assert!(pass_report.passed);
        assert_eq!(pass_report.predicted_count, 3);
        assert_eq!(pass_report.baseline_count, 2);
        assert_eq!(pass_report.total_tests, 10);
        assert_eq!(pass_report.matched_count, 2);
        assert!(pass_report.missed_tests.is_empty());
        assert_eq!(
            pass_report.extra_predicted_tests,
            vec![PathBuf::from("src/extra.spec.ts")]
        );
        assert_eq!(pass_report.skipped_count, 7);
        assert!((pass_report.savings_pct - 70.0).abs() < f64::EPSILON);

        let pass_text = format_verify_text(&pass_report);
        assert!(pass_text.contains("Scopetest Shadow Verification: PASS"));
        assert!(pass_text.contains("Predicted: 3 / 10 tests (skipped: 7, savings: 70.0%)"));
        assert!(pass_text.contains("Baseline:  2 tests (matched: 2)"));
        assert!(pass_text.contains("Missed tests (0): none"));
        assert!(pass_text.contains("Extra predicted tests (1):"));
        assert!(pass_text.contains("src/extra.spec.ts"));

        // Failing case (baseline test missed by prediction)
        let predicted_incomplete = vec![PathBuf::from("src/a.spec.ts")];
        let baseline_full = vec![
            PathBuf::from("src/c.spec.ts"),
            PathBuf::from("src/a.spec.ts"),
            PathBuf::from("src/b.spec.ts"),
        ];
        let fail_report = verify_against_baseline(root, &predicted_incomplete, &baseline_full, 8);
        assert!(!fail_report.passed);
        assert_eq!(fail_report.predicted_count, 1);
        assert_eq!(fail_report.baseline_count, 3);
        assert_eq!(fail_report.matched_count, 1);
        assert_eq!(
            fail_report.missed_tests,
            vec![
                PathBuf::from("src/b.spec.ts"),
                PathBuf::from("src/c.spec.ts"),
            ]
        );
        assert!(fail_report.extra_predicted_tests.is_empty());
        assert_eq!(fail_report.skipped_count, 7);
        assert!((fail_report.savings_pct - 87.5).abs() < f64::EPSILON);

        let fail_text = format_verify_text(&fail_report);
        assert!(fail_text.contains("Scopetest Shadow Verification: FAIL"));
        assert!(fail_text.contains("Missed tests (2):"));
        assert!(fail_text.contains("src/b.spec.ts"));
        assert!(fail_text.contains("src/c.spec.ts"));

        // Zero total_tests edge case
        let zero_report = verify_against_baseline(root, &[], &[], 0);
        assert!(zero_report.passed);
        assert_eq!(zero_report.skipped_count, 0);
        assert_eq!(zero_report.savings_pct, 0.0);
    }
}
