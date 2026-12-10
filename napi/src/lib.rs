use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use napi_derive::napi;
use scopetest::affected::{AffectedTestFinder, FindOptions, WhyResult, compute_changed_symbols};
use scopetest::analytics;
use scopetest::builder::GraphBuilder;
use scopetest::cache::CacheManager;
use scopetest::config::Config;
use scopetest::coverage;
use scopetest::diagnostics;
use scopetest::git::{ChangeSet, GitChangeDetector};
use scopetest::graph::DependencyGraph;
use scopetest::invalidation::evaluate_invalidation;
use scopetest::shard::{self, ShardSpec, TestOrder, TimingData};
use scopetest::workspace;

#[napi(object)]
#[derive(Debug, Clone)]
pub struct JsBuildResult {
    pub file_count: u32,
    pub edge_count: u32,
    pub test_count: u32,
    pub source_count: u32,
}

#[napi(object)]
#[derive(Debug, Clone)]
pub struct JsFindAffectedOptions {
    pub root: String,
    pub base: Option<String>,
    pub since: Option<String>,
    pub staged: Option<bool>,
    pub files: Option<Vec<String>>,
    pub no_cache: Option<bool>,
    pub no_barrel_expand: Option<bool>,
    pub ignore_type_imports: Option<bool>,
    pub symbol_level: Option<bool>,
    pub coverage_map: Option<String>,
    pub shard: Option<String>,
    pub order: Option<String>,
    pub timing_report: Option<String>,
}

#[napi(object)]
#[derive(Debug, Clone)]
pub struct JsAffectedResult {
    pub tests: Vec<String>,
    pub sources: Vec<String>,
    pub packages: Vec<String>,
    pub total_tests: u32,
    pub total_sources: u32,
    pub trigger_reason: Option<String>,
}

#[napi(object)]
#[derive(Debug, Clone)]
pub struct JsWhyOptions {
    pub root: String,
    pub test: String,
    pub base: Option<String>,
    pub since: Option<String>,
    pub staged: Option<bool>,
    pub all: Option<bool>,
    pub no_cache: Option<bool>,
    pub no_barrel_expand: Option<bool>,
    pub ignore_type_imports: Option<bool>,
    pub coverage_map: Option<String>,
}

#[napi(object)]
#[derive(Debug, Clone)]
pub struct JsWhyResult {
    pub in_graph: bool,
    pub affected: bool,
    pub paths: Vec<Vec<String>>,
}

fn resolve_root(root: &str) -> napi::Result<PathBuf> {
    if root.trim().is_empty() {
        return Err(napi::Error::from_reason("root directory must not be empty"));
    }

    let path = PathBuf::from(root);
    std::fs::canonicalize(&path).map_err(|e| {
        napi::Error::from_reason(format!(
            "Failed to resolve project root '{}': {e}",
            path.display()
        ))
    })
}

fn load_config(root: &Path, no_barrel_expand: Option<bool>) -> napi::Result<Config> {
    let mut config = Config::load(root).map_err(|e| napi::Error::from_reason(e.to_string()))?;
    if no_barrel_expand.unwrap_or(false) {
        config.expand_barrels = false;
    }
    Ok(config)
}

fn load_graph_with_builder(
    builder: &GraphBuilder,
    config: &Config,
    cache: &CacheManager,
    no_cache: bool,
) -> napi::Result<(DependencyGraph, HashMap<PathBuf, HashSet<PathBuf>>)> {
    let expected_hash = builder.config_and_tsconfig_hash();

    if !no_cache && config.cache_enabled {
        if let Ok(Some(mut graph)) = cache.load(Some(expected_hash)) {
            let update = builder
                .update_incremental(&mut graph)
                .map_err(|e| napi::Error::from_reason(e.to_string()))?;
            if update.updated_count > 0
                || !update.deleted_dependents.is_empty()
                || update.metadata_refreshed
            {
                let _ = cache.save(&graph);
            }
            return Ok((graph, update.deleted_dependents_by_file));
        }

        let graph = builder
            .build()
            .map_err(|e| napi::Error::from_reason(e.to_string()))?;
        let _ = cache.save(&graph);
        Ok((graph, HashMap::new()))
    } else {
        let graph = builder
            .build()
            .map_err(|e| napi::Error::from_reason(e.to_string()))?;
        Ok((graph, HashMap::new()))
    }
}

fn detect_git_changes(
    root: &Path,
    config: &Config,
    base: Option<&str>,
    since: Option<&str>,
    staged: bool,
) -> napi::Result<(ChangeSet, GitChangeDetector, String)> {
    if staged && (base.is_some() || since.is_some()) {
        return Err(napi::Error::from_reason(
            "Cannot combine 'staged' with 'base' or 'since'",
        ));
    }
    if base.is_some() && since.is_some() {
        return Err(napi::Error::from_reason(
            "Cannot combine 'base' and 'since'",
        ));
    }

    let git = GitChangeDetector::new(root.to_path_buf())
        .map_err(|e| napi::Error::from_reason(e.to_string()))?;

    if staged {
        let changes = git
            .detect_changes_staged()
            .map_err(|e| napi::Error::from_reason(e.to_string()))?;
        Ok((changes, git, "HEAD".to_string()))
    } else if let Some(since_ref) = since {
        let changes = git
            .detect_changes_since(since_ref)
            .map_err(|e| napi::Error::from_reason(e.to_string()))?;
        Ok((changes, git, since_ref.to_string()))
    } else {
        let base_ref = base.map_or_else(
            || git.get_default_base(Some(&config.default_base)),
            str::to_string,
        );
        let changes = git
            .detect_changes_with_options(&base_ref, true)
            .map_err(|e| napi::Error::from_reason(e.to_string()))?;
        Ok((changes, git, base_ref))
    }
}

fn usize_to_u32(val: usize) -> u32 {
    u32::try_from(val).unwrap_or(u32::MAX)
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn resolve_existing_or_root_path(root: &Path, input: &Path) -> PathBuf {
    if input.is_absolute() {
        return input.to_path_buf();
    }

    let from_root = root.join(input);
    if from_root.exists() {
        return from_root;
    }

    if let Ok(cwd) = std::env::current_dir() {
        let from_cwd = cwd.join(input);
        if from_cwd.exists() {
            return from_cwd;
        }
    }

    from_root
}

fn apply_coverage_map(
    root: &Path,
    graph: &mut DependencyGraph,
    coverage_map: Option<&str>,
) -> napi::Result<()> {
    let Some(raw_path) = coverage_map else {
        return Ok(());
    };
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err(napi::Error::from_reason(
            "coverageMap path must not be empty",
        ));
    }
    let resolved = resolve_existing_or_root_path(root, Path::new(trimmed));
    let edges = coverage::load_coverage_edges(&resolved, root)
        .map_err(|e| napi::Error::from_reason(e.to_string()))?;
    coverage::merge_coverage_into_graph(graph, root, &edges);
    Ok(())
}

/// Builds the full dependency graph for `root`, saves the cache, and returns summary counts.
#[napi]
pub fn build_graph(root: String, no_barrel_expand: Option<bool>) -> napi::Result<JsBuildResult> {
    let root = resolve_root(&root)?;
    let config = load_config(&root, no_barrel_expand)?;
    let cache = CacheManager::new(&root);
    let builder = GraphBuilder::new(root, config);

    let graph = builder
        .build()
        .map_err(|e| napi::Error::from_reason(e.to_string()))?;
    cache
        .save(&graph)
        .map_err(|e| napi::Error::from_reason(e.to_string()))?;

    let finder = AffectedTestFinder::new(&graph);
    let (test_count, source_count) = finder.get_totals();

    Ok(JsBuildResult {
        file_count: usize_to_u32(graph.file_count()),
        edge_count: usize_to_u32(graph.edge_count()),
        test_count: usize_to_u32(test_count),
        source_count: usize_to_u32(source_count),
    })
}

/// Finds tests, source files, and workspace packages affected by git or explicit file changes.
#[napi]
pub fn find_affected(options: JsFindAffectedOptions) -> napi::Result<JsAffectedResult> {
    let test_order: TestOrder = match options.order.as_deref() {
        Some(raw) => raw.parse().map_err(napi::Error::from_reason)?,
        None => TestOrder::Alpha,
    };
    let shard_spec: Option<ShardSpec> = options
        .shard
        .as_deref()
        .map(|s| s.parse::<ShardSpec>().map_err(napi::Error::from_reason))
        .transpose()?;

    let root = resolve_root(&options.root)?;
    let config = load_config(&root, options.no_barrel_expand)?;
    let no_cache = options.no_cache.unwrap_or(false);
    let ignore_type_only =
        config.ignore_type_imports || options.ignore_type_imports.unwrap_or(false);
    let use_symbol_level = config.symbol_level || options.symbol_level.unwrap_or(false);
    let staged = options.staged.unwrap_or(false);

    let cache = CacheManager::new(&root);
    let builder = GraphBuilder::new(root.clone(), config.clone());
    let (mut graph, deleted_dependents) =
        load_graph_with_builder(&builder, &config, &cache, no_cache)?;
    apply_coverage_map(&root, &mut graph, options.coverage_map.as_deref())?;

    let (changes, git_opt, effective_base_ref) = if let Some(files) = options.files {
        if staged || options.base.is_some() || options.since.is_some() {
            return Err(napi::Error::from_reason(
                "Cannot combine 'files' with 'base', 'since', or 'staged'",
            ));
        }
        let file_paths: Vec<PathBuf> = files.into_iter().map(PathBuf::from).collect();
        (ChangeSet::from_files(&root, file_paths), None, None)
    } else {
        let (changes, git, base_ref) = detect_git_changes(
            &root,
            &config,
            options.base.as_deref(),
            options.since.as_deref(),
            staged,
        )?;
        (changes, Some(git), Some(base_ref))
    };

    let invalidation = evaluate_invalidation(
        &root,
        &config,
        &graph,
        builder.resolver(),
        git_opt.as_ref(),
        &changes,
        effective_base_ref.as_deref(),
    );

    // Only deletions in this change set: the cache may come from another commit.
    let changed_paths: Vec<PathBuf> = changes
        .all_changed()
        .into_iter()
        .chain(changes.all_deleted_or_renamed_old())
        .collect();
    let mut extra_affected_files =
        scopetest::builder::deleted_dependents_among(&deleted_dependents, &changed_paths);
    extra_affected_files.extend(invalidation.extra_affected_files);

    let changed_symbols = if use_symbol_level
        && !invalidation.run_all
        && let (Some(git), Some(base_ref)) = (git_opt.as_ref(), effective_base_ref.as_deref())
    {
        compute_changed_symbols(&root, git, base_ref, &changes)
    } else {
        HashMap::new()
    };

    let finder = AffectedTestFinder::new(&graph);
    let find_options = FindOptions {
        ignore_type_only,
        extra_affected_files,
        run_all: invalidation.run_all,
        trigger_reason: invalidation.reason,
        changed_symbols,
    };
    let mut result = finder.find_affected_with_options(&changes, &find_options);
    let (total_tests, total_sources) = finder.get_totals();

    result.tests = shard::order_tests(&result.tests, &result.distances, test_order);

    if let Some(spec) = shard_spec {
        let timing_data = if let Some(ref timing_path) = options.timing_report {
            let trimmed = timing_path.trim();
            if trimmed.is_empty() {
                return Err(napi::Error::from_reason(
                    "timingReport path must not be empty",
                ));
            }
            let resolved = resolve_existing_or_root_path(&root, Path::new(trimmed));
            Some(TimingData::from_file(&resolved, &root).map_err(napi::Error::from_reason)?)
        } else {
            None
        };
        result.tests = shard::shard_tests(&result.tests, spec, timing_data.as_ref());
    }

    let workspaces = workspace::discover_workspaces(&root, builder.resolver());
    let mut package_files = Vec::with_capacity(result.tests.len() + result.sources.len());
    package_files.extend(result.tests.iter().cloned());
    package_files.extend(result.sources.iter().cloned());
    let packages: Vec<String> = workspace::map_affected_packages(&package_files, &workspaces)
        .into_iter()
        .map(|ws| ws.name.clone())
        .collect();

    Ok(JsAffectedResult {
        tests: result.tests.iter().map(|p| path_to_string(p)).collect(),
        sources: result.sources.iter().map(|p| path_to_string(p)).collect(),
        packages,
        total_tests: usize_to_u32(total_tests),
        total_sources: usize_to_u32(total_sources),
        trigger_reason: result.trigger_reason,
    })
}

/// Explains why a specific test file is (or is not) affected by current git changes.
#[napi]
pub fn why(options: JsWhyOptions) -> napi::Result<JsWhyResult> {
    let root = resolve_root(&options.root)?;
    let config = load_config(&root, options.no_barrel_expand)?;
    let no_cache = options.no_cache.unwrap_or(false);
    let ignore_type_only =
        config.ignore_type_imports || options.ignore_type_imports.unwrap_or(false);
    let all = options.all.unwrap_or(false);
    let staged = options.staged.unwrap_or(false);

    let cache = CacheManager::new(&root);
    let builder = GraphBuilder::new(root.clone(), config.clone());
    let (mut graph, _) = load_graph_with_builder(&builder, &config, &cache, no_cache)?;
    apply_coverage_map(&root, &mut graph, options.coverage_map.as_deref())?;

    let (changes, _, _) = detect_git_changes(
        &root,
        &config,
        options.base.as_deref(),
        options.since.as_deref(),
        staged,
    )?;

    let Some(test_id) = graph.get_file_id_relative(&root, Path::new(&options.test)) else {
        return Ok(JsWhyResult {
            in_graph: false,
            affected: false,
            paths: Vec::new(),
        });
    };

    let graph_test_path = graph
        .get_file_path(test_id)
        .map_or_else(|| PathBuf::from(&options.test), Path::to_path_buf);

    let finder = AffectedTestFinder::new(&graph);
    let result = finder.explain_why(&graph_test_path, &changes, all, ignore_type_only);

    match result {
        WhyResult::NotInGraph => Ok(JsWhyResult {
            in_graph: false,
            affected: false,
            paths: Vec::new(),
        }),
        WhyResult::NotAffected => Ok(JsWhyResult {
            in_graph: true,
            affected: false,
            paths: Vec::new(),
        }),
        // The parser could not read the test: affected on every change, no known path.
        WhyResult::Unparsed => Ok(JsWhyResult {
            in_graph: true,
            affected: true,
            paths: Vec::new(),
        }),
        WhyResult::Affected(dep_paths) => {
            let paths = dep_paths
                .into_iter()
                .map(|dp| dp.chain.iter().map(|p| path_to_string(p)).collect())
                .collect();
            Ok(JsWhyResult {
                in_graph: true,
                affected: true,
                paths,
            })
        }
    }
}

/// Runs workspace, tsconfig, dependency graph, and cache diagnostics and returns a JSON report.
#[napi]
pub fn doctor(root: String, no_cache: Option<bool>) -> napi::Result<serde_json::Value> {
    let root = resolve_root(&root)?;
    let config = load_config(&root, None)?;
    let no_cache = no_cache.unwrap_or(false);

    let cache = CacheManager::new(&root);
    let builder = GraphBuilder::new(root.clone(), config.clone());
    let (graph, _) = load_graph_with_builder(&builder, &config, &cache, no_cache)?;

    let report = diagnostics::run_doctor(
        &root,
        &config,
        &graph,
        builder.resolver(),
        &cache,
        builder.config_and_tsconfig_hash(),
    );

    serde_json::to_value(&report).map_err(|e| napi::Error::from_reason(e.to_string()))
}

/// Computes structural dependency graph statistics (blast radius, barrels, cycles, orphans).
#[napi]
pub fn stats(
    root: String,
    top: Option<u32>,
    no_cache: Option<bool>,
) -> napi::Result<serde_json::Value> {
    let root = resolve_root(&root)?;
    let config = load_config(&root, None)?;
    let no_cache = no_cache.unwrap_or(false);
    let top_n = top.map_or(10usize, |n| n as usize);

    let cache = CacheManager::new(&root);
    let builder = GraphBuilder::new(root, config.clone());
    let (graph, _) = load_graph_with_builder(&builder, &config, &cache, no_cache)?;

    let report = analytics::compute_graph_stats(&graph, top_n);

    serde_json::to_value(&report).map_err(|e| napi::Error::from_reason(e.to_string()))
}
