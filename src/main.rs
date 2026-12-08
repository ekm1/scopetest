use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};
use ignore::WalkBuilder;
use serde::Serialize;

use scopetest::ChangedSymbols;
use scopetest::affected::{AffectedTestFinder, FindOptions, WhyResult, compute_changed_symbols};
use scopetest::barrel::{BarrelAnalyzer, BarrelRewriter, BarrelViolation, RewriteResult};
use scopetest::builder::GraphBuilder;
use scopetest::cache::{CacheError, CacheManager};
use scopetest::config::Config;
use scopetest::diagnostics::{self, DoctorReport, FileInspection, VerifyReport};
use scopetest::git::{ChangeSet, GitChangeDetector};
use scopetest::graph::{DependencyGraph, NodeKind};
use scopetest::invalidation::evaluate_invalidation;
use scopetest::output::{OutputFormat, OutputFormatter};
use scopetest::resolver::PathResolver;

#[cfg(windows)]
const MAX_CMD_LEN: usize = 6_000;
#[cfg(not(windows))]
const MAX_CMD_LEN: usize = 32_000;

#[derive(Parser)]
#[command(name = "scopetest")]
#[command(about = "Smart test selector - run only tests affected by code changes")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Args, Debug, Clone)]
struct AffectedArgs {
    /// Git reference to compare against (branch, commit, tag)
    #[arg(short, long, value_name = "REF")]
    base: Option<String>,

    /// Find changes since this commit (commit..HEAD range)
    #[arg(long, value_name = "REF", conflicts_with = "base")]
    since: Option<String>,

    /// Detect only staged git changes
    #[arg(long, conflicts_with_all = ["base", "since"])]
    staged: bool,

    /// Explicitly specify changed files instead of querying git
    #[arg(
        long,
        num_args = 1..,
        value_name = "PATH",
        conflicts_with_all = ["base", "since", "staged"]
    )]
    files: Vec<PathBuf>,

    /// Exclude untracked files from git change detection
    #[arg(long)]
    no_untracked: bool,

    /// Output format: paths (jest, vitest), list, json, markdown (md)
    #[arg(short, long, default_value = "paths", value_name = "FMT")]
    format: String,

    /// Output affected source files instead of tests
    #[arg(long)]
    sources: bool,

    /// Disable cache
    #[arg(long)]
    no_cache: bool,

    /// Project root directory
    #[arg(short, long, value_name = "PATH")]
    root: Option<PathBuf>,

    /// Execute command with {} replaced by affected files
    #[arg(short = 'x', long, value_name = "CMD")]
    exec: Option<String>,

    /// Stop on first failure (only with --exec)
    #[arg(long)]
    fail_fast: bool,

    /// Maximum number of affected files per --exec invocation
    #[arg(long, value_name = "N")]
    batch_size: Option<usize>,

    /// If affected files exceed threshold (count e.g. "100" or percentage e.g. "50%"), select all
    #[arg(long, value_name = "VALUE")]
    threshold: Option<String>,

    /// Disable barrel import expansion (use barrel file as dependency instead of actual sources)
    #[arg(long)]
    no_barrel_expand: bool,

    /// Output absolute file paths instead of project-root-relative paths
    #[arg(long)]
    absolute: bool,

    /// Ignore type-only imports when propagating affected files
    #[arg(long)]
    ignore_type_imports: bool,

    /// Enable intra-file symbol-level change analysis
    #[arg(long)]
    symbol_level: bool,

    /// Print verbose diagnostics to stderr
    #[arg(long)]
    verbose: bool,

    /// Print phase timings to stderr
    #[arg(long)]
    timings: bool,
}

#[derive(Args, Debug, Clone)]
struct WhyArgs {
    /// The test file to explain
    test: PathBuf,

    /// Git reference to compare against (branch, commit, tag)
    #[arg(short, long, value_name = "REF")]
    base: Option<String>,

    /// Find changes since this commit (commit..HEAD range)
    #[arg(long, value_name = "REF", conflicts_with = "base")]
    since: Option<String>,

    /// Detect only staged git changes
    #[arg(long, conflicts_with_all = ["base", "since"])]
    staged: bool,

    /// Project root directory
    #[arg(short, long, value_name = "PATH")]
    root: Option<PathBuf>,

    /// Disable cache
    #[arg(long)]
    no_cache: bool,

    /// Disable barrel import expansion (use barrel file as dependency instead of actual sources)
    #[arg(long)]
    no_barrel_expand: bool,

    /// Ignore type-only imports when tracing dependency paths
    #[arg(long)]
    ignore_type_imports: bool,

    /// Show all paths, not just the shortest
    #[arg(long)]
    all: bool,

    /// Output format: text or json
    #[arg(short, long, default_value = "text", value_name = "FMT")]
    format: String,
}

#[derive(Args, Debug, Clone)]
struct DoctorArgs {
    /// Project root directory
    #[arg(short, long, value_name = "PATH")]
    root: Option<PathBuf>,

    /// Output format: text or json
    #[arg(short, long, default_value = "text", value_name = "FMT")]
    format: String,

    /// Disable cache
    #[arg(long)]
    no_cache: bool,

    /// Disable barrel import expansion
    #[arg(long)]
    no_barrel_expand: bool,
}

#[derive(Args, Debug, Clone)]
struct InspectArgs {
    /// File path to inspect in the dependency graph
    file: PathBuf,

    /// Project root directory
    #[arg(short, long, value_name = "PATH")]
    root: Option<PathBuf>,

    /// Output format: text or json
    #[arg(short, long, default_value = "text", value_name = "FMT")]
    format: String,

    /// Disable cache
    #[arg(long)]
    no_cache: bool,

    /// Disable barrel import expansion
    #[arg(long)]
    no_barrel_expand: bool,
}

#[derive(Args, Debug, Clone)]
struct VerifyArgs {
    /// File containing baseline test output (newline/whitespace paths, JSON array, or Jest/Vitest JSON)
    #[arg(long, value_name = "PATH", conflicts_with = "baseline_cmd")]
    baseline_file: Option<PathBuf>,

    /// Shell command whose stdout lists baseline tests
    #[arg(long, value_name = "CMD", conflicts_with = "baseline_file")]
    baseline_cmd: Option<String>,

    /// Git reference to compare against (branch, commit, tag)
    #[arg(short, long, value_name = "REF")]
    base: Option<String>,

    /// Find changes since this commit (commit..HEAD range)
    #[arg(long, value_name = "REF", conflicts_with = "base")]
    since: Option<String>,

    /// Detect only staged git changes
    #[arg(long, conflicts_with_all = ["base", "since"])]
    staged: bool,

    /// Explicitly specify changed files instead of querying git
    #[arg(
        long,
        num_args = 1..,
        value_name = "PATH",
        conflicts_with_all = ["base", "since", "staged"]
    )]
    files: Vec<PathBuf>,

    /// Exclude untracked files from git change detection
    #[arg(long)]
    no_untracked: bool,

    /// Project root directory
    #[arg(short, long, value_name = "PATH")]
    root: Option<PathBuf>,

    /// Disable cache
    #[arg(long)]
    no_cache: bool,

    /// Disable barrel import expansion
    #[arg(long)]
    no_barrel_expand: bool,

    /// Ignore type-only imports when propagating affected files
    #[arg(long)]
    ignore_type_imports: bool,

    /// Enable intra-file symbol-level change analysis
    #[arg(long)]
    symbol_level: bool,

    /// Output format: text or json
    #[arg(short, long, default_value = "text", value_name = "FMT")]
    format: String,
}

#[derive(Subcommand)]
enum Commands {
    /// Find tests affected by changes
    Affected(AffectedArgs),

    /// Explain why a test is affected by changes
    Why(WhyArgs),

    /// Build or rebuild the dependency graph
    Build {
        /// Project root directory
        #[arg(short, long, value_name = "PATH")]
        root: Option<PathBuf>,

        /// Disable barrel import expansion
        #[arg(long)]
        no_barrel_expand: bool,

        /// Print phase timings to stderr
        #[arg(long)]
        timings: bool,
    },

    /// Analyze and rewrite barrel imports to direct imports
    Barrel {
        #[command(subcommand)]
        action: BarrelAction,
    },

    /// Diagnose workspace, tsconfig, dependency graph, and cache health
    Doctor(DoctorArgs),

    /// Inspect a file's dependencies, dependents, and reachable tests
    Inspect(InspectArgs),

    /// Verify predicted affected tests against a baseline test list or command
    Verify(VerifyArgs),
}

#[derive(Subcommand)]
enum BarrelAction {
    /// Analyze a barrel file and show its exports
    Analyze {
        /// Path to the barrel file (index.ts)
        file: PathBuf,

        /// Project root directory
        #[arg(short, long, value_name = "PATH")]
        root: Option<PathBuf>,
    },

    /// Find all barrel files in a directory
    Find {
        /// Directory to search
        #[arg(short, long, value_name = "PATH")]
        dir: Option<PathBuf>,

        /// Project root directory
        #[arg(short, long, value_name = "PATH")]
        root: Option<PathBuf>,
    },

    /// Rewrite barrel imports to direct imports
    Rewrite {
        /// File or directory to rewrite (defaults to project root)
        path: Option<PathBuf>,

        /// Project root directory
        #[arg(short, long, value_name = "PATH")]
        root: Option<PathBuf>,

        /// Apply rewrites to files on disk
        #[arg(long, conflicts_with = "dry_run")]
        write: bool,

        /// Preview rewrites without modifying files (default when --write is omitted)
        #[arg(long, conflicts_with = "write")]
        dry_run: bool,

        /// Output format: text or json
        #[arg(short, long, default_value = "text", value_name = "FMT")]
        format: String,
    },

    /// Check barrel files for excessive re-export fanout
    Check {
        /// Directory to search (defaults to project root)
        #[arg(short, long, value_name = "PATH")]
        dir: Option<PathBuf>,

        /// Project root directory
        #[arg(short, long, value_name = "PATH")]
        root: Option<PathBuf>,

        /// Maximum allowed re-exports per barrel file
        #[arg(long, default_value_t = 10, value_name = "N")]
        max_fanout: usize,

        /// Disable cache
        #[arg(long)]
        no_cache: bool,

        /// Output format: text or json
        #[arg(short, long, default_value = "text", value_name = "FMT")]
        format: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ThresholdSpec {
    Count(usize),
    Percent(f64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextJsonFormat {
    Text,
    Json,
}

impl std::str::FromStr for TextJsonFormat {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_lowercase().as_str() {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            _ => Err(format!("Unknown format: {s}. Use: text, json")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct WhyJsonOutput {
    test: String,
    in_graph: bool,
    affected: bool,
    paths: Vec<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct InspectNotFoundJson {
    found: bool,
    file: String,
    error: String,
}

struct EvaluatedInspect {
    display_path: String,
    inspection: Option<FileInspection>,
}

struct PreparedAffected {
    root: PathBuf,
    output_format: OutputFormat,
    display_tests: Vec<PathBuf>,
    display_sources: Vec<PathBuf>,
    total_tests: usize,
    total_sources: usize,
    trigger_reason: Option<String>,
    top_drivers: Vec<(PathBuf, usize)>,
}

struct EvaluatedWhy {
    test_display: String,
    result: WhyResult,
    changed_files: Vec<PathBuf>,
    no_changes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BarrelFindEntry {
    path: PathBuf,
    re_exports: usize,
    has_side_effects: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    let result = match cli.command {
        Commands::Affected(args) => run_affected(&args),
        Commands::Why(args) => run_why(&args),
        Commands::Build {
            root,
            no_barrel_expand,
            timings,
        } => run_build(root, no_barrel_expand, timings),
        Commands::Barrel { action } => run_barrel(action),
        Commands::Doctor(args) => run_doctor(&args),
        Commands::Inspect(args) => run_inspect(&args),
        Commands::Verify(args) => run_verify(&args),
    };

    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn get_root(root: Option<PathBuf>) -> PathBuf {
    let p = root.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    std::fs::canonicalize(&p).unwrap_or(p)
}

fn load_graph(
    root: &Path,
    config: &Config,
    cache: &CacheManager,
    no_cache: bool,
    verbose: bool,
    timings: bool,
) -> Result<(DependencyGraph, HashSet<PathBuf>)> {
    let builder = GraphBuilder::new(root.to_path_buf(), config.clone());
    load_graph_with_builder(&builder, config, cache, no_cache, verbose, timings)
}

fn load_graph_with_builder(
    builder: &GraphBuilder,
    config: &Config,
    cache: &CacheManager,
    no_cache: bool,
    verbose: bool,
    timings: bool,
) -> Result<(DependencyGraph, HashSet<PathBuf>)> {
    let start = Instant::now();
    let expected_hash = builder.config_and_tsconfig_hash();

    if !no_cache && config.cache_enabled {
        match cache.load(Some(expected_hash)) {
            Ok(Some(mut g)) => {
                if verbose {
                    eprintln!(
                        "Loaded cached graph ({} files, {} edges)",
                        g.file_count(),
                        g.edge_count()
                    );
                }
                let update = builder.update_incremental(&mut g)?;
                if verbose {
                    eprintln!(
                        "Incremental update: {} updated, {} deleted dependents",
                        update.updated_count,
                        update.deleted_dependents.len()
                    );
                }
                if (update.updated_count > 0 || !update.deleted_dependents.is_empty())
                    && let Err(e) = cache.save(&g)
                    && verbose
                {
                    eprintln!("Warning: Failed to save cache: {e}");
                }
                if timings {
                    eprintln!("[timing] load_graph (cached): {:.2?}", start.elapsed());
                }
                return Ok((g, update.deleted_dependents));
            }
            Ok(None) => {
                if verbose {
                    eprintln!("Cache miss, building dependency graph...");
                }
            }
            Err(CacheError::ConfigMismatch) => {
                if verbose {
                    eprintln!("Cache invalidated (config or tsconfig changed), rebuilding...");
                }
            }
            Err(CacheError::VersionMismatch) => {
                if verbose {
                    eprintln!("Cache invalidated (version mismatch), rebuilding...");
                }
            }
            Err(CacheError::Corrupted) => {
                if verbose {
                    eprintln!("Cache corrupted, rebuilding...");
                }
            }
            Err(e) => {
                if verbose {
                    eprintln!("Cache load failed ({e}), rebuilding...");
                }
            }
        }

        let g = builder.build()?;
        if let Err(e) = cache.save(&g)
            && verbose
        {
            eprintln!("Warning: Failed to save cache: {e}");
        }
        if verbose {
            eprintln!(
                "Built dependency graph ({} files, {} edges)",
                g.file_count(),
                g.edge_count()
            );
        }
        if timings {
            eprintln!("[timing] load_graph (build): {:.2?}", start.elapsed());
        }
        Ok((g, HashSet::new()))
    } else {
        if verbose {
            eprintln!("Cache disabled, building dependency graph...");
        }
        let g = builder.build()?;
        if verbose {
            eprintln!(
                "Built dependency graph ({} files, {} edges)",
                g.file_count(),
                g.edge_count()
            );
        }
        if timings {
            eprintln!(
                "[timing] load_graph (no-cache build): {:.2?}",
                start.elapsed()
            );
        }
        Ok((g, HashSet::new()))
    }
}

fn parse_threshold(raw: &str) -> Result<ThresholdSpec> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Invalid threshold '{raw}': value cannot be empty");
    }

    if let Some(pct_str) = trimmed.strip_suffix('%') {
        let pct: f64 = pct_str.trim().parse().map_err(|_| {
            anyhow::anyhow!(
                "Invalid threshold percentage '{raw}': expected a number between 0 and 100 followed by '%'"
            )
        })?;
        if !pct.is_finite() || !(0.0..=100.0).contains(&pct) {
            bail!("Invalid threshold percentage '{raw}': value must be between 0% and 100%");
        }
        Ok(ThresholdSpec::Percent(pct))
    } else {
        let count: usize = trimmed.parse().map_err(|_| {
            anyhow::anyhow!(
                "Invalid threshold '{raw}': expected a non-negative integer count or a percentage like '50%'"
            )
        })?;
        Ok(ThresholdSpec::Count(count))
    }
}

fn check_threshold_exceeded(
    spec: ThresholdSpec,
    count: usize,
    total: usize,
    sources_mode: bool,
) -> Option<String> {
    let target_label = if sources_mode { "sources" } else { "tests" };
    match spec {
        ThresholdSpec::Count(max) => {
            if count > max {
                Some(format!(
                    "Threshold exceeded: {count} affected {target_label} > {max} max"
                ))
            } else {
                None
            }
        }
        ThresholdSpec::Percent(pct) => {
            if total > 0 && (count as f64) > ((total as f64) * pct / 100.0) {
                let actual_pct = (count as f64 / total as f64) * 100.0;
                Some(format!(
                    "Threshold exceeded: {count}/{total} affected {target_label} ({actual_pct:.1}%) > {pct}%"
                ))
            } else {
                None
            }
        }
    }
}

fn clean_lexically(path: &Path) -> PathBuf {
    let mut components: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match components.last() {
                Some(Component::Normal(_)) => {
                    components.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                Some(Component::ParentDir | Component::CurDir) | None => {
                    components.push(Component::ParentDir);
                }
            },
            c => components.push(c),
        }
    }
    if components.is_empty() {
        PathBuf::from(".")
    } else {
        components.iter().collect()
    }
}

fn resolve_cli_path_for_root(root: &Path, cwd: &Path, input: PathBuf) -> PathBuf {
    if input.is_absolute() {
        return input;
    }

    let from_root = root.join(&input);
    if from_root.exists() {
        return from_root;
    }

    let from_cwd = cwd.join(&input);
    if from_cwd.exists() {
        return from_cwd;
    }

    if let Ok(canon_cwd) = std::fs::canonicalize(cwd) {
        let clean_joined = clean_lexically(&canon_cwd.join(&input));
        if clean_joined.starts_with(root) {
            return clean_joined;
        }
    }

    input
}

fn resolve_existing_or_root_path(root: &Path, cwd: &Path, input: &Path) -> PathBuf {
    if input.is_absolute() {
        return input.to_path_buf();
    }

    let from_root = root.join(input);
    if from_root.exists() {
        return from_root;
    }

    let from_cwd = cwd.join(input);
    if from_cwd.exists() {
        return from_cwd;
    }

    from_root
}

fn normalize_relative_to_root(root: &Path, path: &Path) -> PathBuf {
    let canon_or_clean = std::fs::canonicalize(path).unwrap_or_else(|_| clean_lexically(path));
    if let Ok(rel) = canon_or_clean.strip_prefix(root) {
        return DependencyGraph::normalize_rel_path(rel);
    }
    if let Ok(rel) = clean_lexically(path).strip_prefix(root) {
        return DependencyGraph::normalize_rel_path(rel);
    }
    DependencyGraph::normalize_rel_path(path)
}

fn detect_git_changes_with_context(
    root: &Path,
    config: &Config,
    base: Option<&str>,
    since: Option<&str>,
    staged: bool,
    include_untracked: bool,
) -> Result<(ChangeSet, GitChangeDetector, String)> {
    let git = GitChangeDetector::new(root.to_path_buf())?;
    if staged {
        let changes = git.detect_changes_staged()?;
        Ok((changes, git, "HEAD".to_string()))
    } else if let Some(since_ref) = since {
        let changes = git.detect_changes_since(since_ref)?;
        Ok((changes, git, since_ref.to_string()))
    } else {
        let base_ref = base.map_or_else(
            || git.get_default_base(Some(&config.default_base)),
            str::to_string,
        );
        let changes = git.detect_changes_with_options(&base_ref, include_untracked)?;
        Ok((changes, git, base_ref))
    }
}

fn detect_git_changes(
    root: &Path,
    config: &Config,
    base: Option<&str>,
    since: Option<&str>,
    staged: bool,
    include_untracked: bool,
) -> Result<ChangeSet> {
    let (changes, _, _) =
        detect_git_changes_with_context(root, config, base, since, staged, include_untracked)?;
    Ok(changes)
}

fn is_in_node_modules(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(part) if part == "node_modules"))
}

fn format_paths_for_output(paths: &[PathBuf], root: &Path, absolute: bool) -> Vec<PathBuf> {
    if absolute {
        paths
            .iter()
            .map(|p| {
                if p.is_absolute() {
                    p.clone()
                } else {
                    root.join(p)
                }
            })
            .collect()
    } else {
        paths.to_vec()
    }
}

fn compute_top_drivers(
    finder: &AffectedTestFinder<'_>,
    changes: &ChangeSet,
    ignore_type_only: bool,
    changed_symbols: &HashMap<PathBuf, ChangedSymbols>,
    root: &Path,
    absolute: bool,
) -> Vec<(PathBuf, usize)> {
    let opts = FindOptions {
        ignore_type_only,
        changed_symbols: changed_symbols.clone(),
        ..Default::default()
    };
    let mut seen = HashSet::new();
    let mut drivers = Vec::new();

    for changed_path in changes
        .all_changed()
        .into_iter()
        .chain(changes.all_deleted_or_renamed_old())
    {
        if !seen.insert(changed_path.clone()) {
            continue;
        }
        let single = ChangeSet {
            modified: vec![changed_path.clone()],
            ..Default::default()
        };
        let res = finder.find_affected_with_options(&single, &opts);
        if !res.tests.is_empty() {
            let display_path = if absolute && !changed_path.is_absolute() {
                root.join(&changed_path)
            } else {
                changed_path
            };
            drivers.push((display_path, res.tests.len()));
        }
    }

    drivers.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    drivers.truncate(10);
    drivers
}

fn prepare_affected(args: &AffectedArgs) -> Result<PreparedAffected> {
    let output_format: OutputFormat = args.format.parse().map_err(anyhow::Error::msg)?;
    let threshold_spec = args.threshold.as_deref().map(parse_threshold).transpose()?;

    if let Some(ref cmd_template) = args.exec
        && !cmd_template.contains("{}")
    {
        bail!("--exec command must contain '{{}}' placeholder");
    }
    if args.batch_size == Some(0) {
        bail!("--batch-size must be greater than 0");
    }

    let root = get_root(args.root.clone());
    let mut config = Config::load(&root)?;
    if args.no_barrel_expand {
        config.expand_barrels = false;
    }
    let ignore_type_only = config.ignore_type_imports || args.ignore_type_imports;
    let cache = CacheManager::new(&root);
    let builder = GraphBuilder::new(root.clone(), config.clone());

    let (graph, deleted_dependents) = load_graph_with_builder(
        &builder,
        &config,
        &cache,
        args.no_cache,
        args.verbose,
        args.timings,
    )?;

    let changes_start = Instant::now();
    let (changes, git_opt, effective_base_ref) = if !args.files.is_empty() {
        let cwd = std::env::current_dir()?;
        let resolved: Vec<PathBuf> = args
            .files
            .iter()
            .cloned()
            .map(|f| resolve_cli_path_for_root(&root, &cwd, f))
            .collect();
        (ChangeSet::from_files(&root, resolved), None, None)
    } else {
        let (changes, git, base_ref) = detect_git_changes_with_context(
            &root,
            &config,
            args.base.as_deref(),
            args.since.as_deref(),
            args.staged,
            !args.no_untracked,
        )?;
        (changes, Some(git), Some(base_ref))
    };

    if args.verbose {
        eprintln!(
            "Detected changes: {} modified, {} added, {} deleted, {} renamed",
            changes.modified.len(),
            changes.added.len(),
            changes.deleted.len(),
            changes.renamed.len()
        );
    }
    if args.timings {
        eprintln!("[timing] change_detection: {:.2?}", changes_start.elapsed());
    }

    let invalidation_start = Instant::now();
    let invalidation = evaluate_invalidation(
        &root,
        &config,
        &graph,
        builder.resolver(),
        git_opt.as_ref(),
        &changes,
        effective_base_ref.as_deref(),
    );
    if (invalidation.run_all || invalidation.reason.is_some()) && args.verbose {
        if let Some(ref reason) = invalidation.reason {
            eprintln!("Invalidation triggered: {reason}");
        } else {
            eprintln!("Invalidation triggered: running all tests");
        }
    }
    if args.timings {
        eprintln!(
            "[timing] invalidation: {:.2?}",
            invalidation_start.elapsed()
        );
    }

    let mut extra_affected_files = deleted_dependents;
    extra_affected_files.extend(invalidation.extra_affected_files);

    let use_symbol_level = config.symbol_level || args.symbol_level;
    let changed_symbols = if use_symbol_level
        && !invalidation.run_all
        && let (Some(git), Some(base_ref)) = (git_opt.as_ref(), effective_base_ref.as_deref())
    {
        let sym_start = Instant::now();
        let syms = compute_changed_symbols(&root, git, base_ref, &changes);
        if args.verbose {
            eprintln!("Symbol-level analysis: {} files analyzed", syms.len());
        }
        if args.timings {
            eprintln!("[timing] symbol_analysis: {:.2?}", sym_start.elapsed());
        }
        syms
    } else {
        HashMap::new()
    };

    let find_start = Instant::now();
    let finder = AffectedTestFinder::new(&graph);
    let options = FindOptions {
        ignore_type_only,
        extra_affected_files,
        run_all: invalidation.run_all,
        trigger_reason: invalidation.reason,
        changed_symbols,
    };
    let mut result = finder.find_affected_with_options(&changes, &options);
    let (total_tests, total_sources) = finder.get_totals();
    if args.timings {
        eprintln!("[timing] find_affected: {:.2?}", find_start.elapsed());
    }

    if !invalidation.run_all
        && let Some(spec) = threshold_spec
    {
        let count = if args.sources {
            result.sources.len()
        } else {
            result.tests.len()
        };
        let total = if args.sources {
            total_sources
        } else {
            total_tests
        };

        if let Some(reason) = check_threshold_exceeded(spec, count, total, args.sources) {
            let target_label = if args.sources { "sources" } else { "tests" };
            eprintln!("{reason}. Using all {target_label}.");
            result.trigger_reason = Some(reason);

            if args.sources {
                let mut all_sources: Vec<PathBuf> = graph
                    .get_all_files()
                    .into_iter()
                    .filter_map(|id| graph.get_file_node(id))
                    .filter(|node| {
                        !node.is_test
                            && node.kind == NodeKind::Source
                            && !is_in_node_modules(&node.path)
                    })
                    .map(|node| node.path.clone())
                    .collect();
                all_sources.sort();
                all_sources.dedup();
                result.sources = all_sources;
            } else {
                let mut all_tests: Vec<PathBuf> = graph
                    .get_test_files()
                    .into_iter()
                    .filter_map(|id| graph.get_file_path(id).map(Path::to_path_buf))
                    .collect();
                all_tests.sort();
                all_tests.dedup();
                result.tests = all_tests;
            }
        }
    }

    let display_tests = format_paths_for_output(&result.tests, &root, args.absolute);
    let display_sources = format_paths_for_output(&result.sources, &root, args.absolute);
    let top_drivers = if output_format == OutputFormat::Markdown && args.exec.is_none() {
        compute_top_drivers(
            &finder,
            &changes,
            ignore_type_only,
            &options.changed_symbols,
            &root,
            args.absolute,
        )
    } else {
        Vec::new()
    };

    Ok(PreparedAffected {
        root,
        output_format,
        display_tests,
        display_sources,
        total_tests,
        total_sources,
        trigger_reason: result.trigger_reason,
        top_drivers,
    })
}

fn run_affected(args: &AffectedArgs) -> Result<ExitCode> {
    let total_start = Instant::now();
    let prepared = prepare_affected(args)?;
    let target_files: &[PathBuf] = if args.sources {
        &prepared.display_sources
    } else {
        &prepared.display_tests
    };

    if let Some(ref cmd_template) = args.exec {
        let code = execute_affected_command(
            target_files,
            cmd_template,
            args.fail_fast,
            args.batch_size,
            &prepared.root,
        )?;
        if args.timings {
            eprintln!("[timing] total: {:.2?}", total_start.elapsed());
        }
        return Ok(code);
    }

    let output = match prepared.output_format {
        OutputFormat::Paths => OutputFormatter::format_paths(target_files),
        OutputFormat::List => OutputFormatter::format_list(target_files),
        OutputFormat::Json => OutputFormatter::format_json(
            &prepared.display_tests,
            &prepared.display_sources,
            prepared.total_tests,
            prepared.total_sources,
            prepared.trigger_reason,
            Vec::new(),
        ),
        OutputFormat::Markdown => OutputFormatter::format_markdown(
            &prepared.display_tests,
            &prepared.display_sources,
            prepared.total_tests,
            prepared.total_sources,
            prepared.trigger_reason.as_deref(),
            &prepared.top_drivers,
        ),
    };

    if !output.is_empty() {
        println!("{output}");
    }

    if args.timings {
        eprintln!("[timing] total: {:.2?}", total_start.elapsed());
    }

    Ok(ExitCode::SUCCESS)
}

fn chunk_files_for_exec(
    files: &[PathBuf],
    cmd_template: &str,
    max_files_per_chunk: Option<usize>,
    max_cmd_len: usize,
) -> Vec<Vec<PathBuf>> {
    if files.is_empty() {
        return Vec::new();
    }

    let raw_placeholders = cmd_template.matches("{}").count();
    let placeholder_count = raw_placeholders.max(1);
    let base_len = cmd_template.len().saturating_sub(raw_placeholders * 2);

    let mut chunks = Vec::new();
    let mut current: Vec<PathBuf> = Vec::new();
    let mut current_args_len = 0usize;

    for file in files {
        let q_len = OutputFormatter::format_paths_quoted(std::slice::from_ref(file)).len();
        let next_args_len = if current.is_empty() {
            q_len
        } else {
            current_args_len + 1 + q_len
        };
        let next_cmd_len = base_len + placeholder_count * next_args_len;

        let exceeds_count = max_files_per_chunk.is_some_and(|max| current.len() >= max);
        let exceeds_len = next_cmd_len > max_cmd_len;

        if !current.is_empty() && (exceeds_count || exceeds_len) {
            chunks.push(std::mem::take(&mut current));
            current.push(file.clone());
            current_args_len = q_len;
        } else {
            current.push(file.clone());
            current_args_len = next_args_len;
        }
    }

    if !current.is_empty() {
        chunks.push(current);
    }

    chunks
}

fn run_shell_command(cmd_str: &str, root: &Path) -> std::io::Result<std::process::ExitStatus> {
    #[cfg(windows)]
    {
        Command::new("cmd")
            .args(["/C", cmd_str])
            .current_dir(root)
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .status()
    }
    #[cfg(not(windows))]
    {
        Command::new("sh")
            .args(["-c", cmd_str])
            .current_dir(root)
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .status()
    }
}

fn run_shell_command_capture(cmd_str: &str, root: &Path) -> std::io::Result<std::process::Output> {
    #[cfg(windows)]
    {
        Command::new("cmd")
            .args(["/C", cmd_str])
            .current_dir(root)
            .output()
    }
    #[cfg(not(windows))]
    {
        Command::new("sh")
            .args(["-c", cmd_str])
            .current_dir(root)
            .output()
    }
}

fn exit_code_from_status(status: std::process::ExitStatus) -> ExitCode {
    match status.code() {
        Some(0) => ExitCode::SUCCESS,
        Some(code) => {
            let byte = u8::try_from(code).unwrap_or(1);
            if byte == 0 {
                ExitCode::from(1)
            } else {
                ExitCode::from(byte)
            }
        }
        None => ExitCode::FAILURE,
    }
}

fn execute_affected_command(
    files: &[PathBuf],
    cmd_template: &str,
    fail_fast: bool,
    batch_size: Option<usize>,
    root: &Path,
) -> Result<ExitCode> {
    if !cmd_template.contains("{}") {
        bail!("--exec command must contain '{{}}' placeholder");
    }
    if batch_size == Some(0) {
        bail!("--batch-size must be greater than 0");
    }

    if files.is_empty() {
        eprintln!("No affected files found.");
        return Ok(ExitCode::SUCCESS);
    }

    let max_per_chunk = if let Some(n) = batch_size {
        Some(n)
    } else if fail_fast {
        eprintln!(
            "Warning: --fail-fast without --batch-size spawns one command per file; pass --batch-size or a test-runner bail flag for faster execution."
        );
        Some(1)
    } else {
        None
    };

    let chunks = chunk_files_for_exec(files, cmd_template, max_per_chunk, MAX_CMD_LEN);
    let total_chunks = chunks.len();
    let mut first_failure: Option<ExitCode> = None;

    for (idx, chunk) in chunks.iter().enumerate() {
        let quoted_files = OutputFormatter::format_paths_quoted(chunk);
        let cmd_str = cmd_template.replace("{}", &quoted_files);

        if total_chunks > 1 {
            eprintln!("Running batch {}/{}: {}", idx + 1, total_chunks, cmd_str);
        } else {
            eprintln!("Running: {cmd_str}");
        }

        let status = run_shell_command(&cmd_str, root)?;
        if !status.success() {
            let code = exit_code_from_status(status);
            if fail_fast || total_chunks == 1 {
                if fail_fast && total_chunks > 1 {
                    eprintln!("Test failed, stopping (--fail-fast)");
                }
                return Ok(code);
            }
            if first_failure.is_none() {
                first_failure = Some(code);
            }
        }
    }

    Ok(first_failure.unwrap_or(ExitCode::SUCCESS))
}

fn evaluate_why(args: &WhyArgs) -> Result<EvaluatedWhy> {
    let root = get_root(args.root.clone());
    let mut config = Config::load(&root)?;
    if args.no_barrel_expand {
        config.expand_barrels = false;
    }
    let ignore_type_only = config.ignore_type_imports || args.ignore_type_imports;
    let cache = CacheManager::new(&root);

    let (graph, _) = load_graph(&root, &config, &cache, args.no_cache, false, false)?;

    let cwd = std::env::current_dir()?;
    let candidate = resolve_existing_or_root_path(&root, &cwd, &args.test);
    let normalized_test = normalize_relative_to_root(&root, &candidate);

    let changes = detect_git_changes(
        &root,
        &config,
        args.base.as_deref(),
        args.since.as_deref(),
        args.staged,
        true,
    )?;

    let Some(test_id) = graph.get_file_id_relative(&root, &candidate) else {
        return Ok(EvaluatedWhy {
            test_display: normalized_test.to_string_lossy().into_owned(),
            result: WhyResult::NotInGraph,
            changed_files: Vec::new(),
            no_changes: changes.is_empty(),
        });
    };

    let graph_test_path = graph
        .get_file_path(test_id)
        .unwrap_or(&normalized_test)
        .to_path_buf();
    let test_display = graph_test_path.to_string_lossy().into_owned();

    let changed_files: Vec<PathBuf> = changes
        .all_changed()
        .into_iter()
        .chain(changes.all_deleted_or_renamed_old())
        .collect();
    let no_changes = changes.is_empty();

    let finder = AffectedTestFinder::new(&graph);
    let result = finder.explain_why(&graph_test_path, &changes, args.all, ignore_type_only);

    Ok(EvaluatedWhy {
        test_display,
        result,
        changed_files,
        no_changes,
    })
}

fn run_why(args: &WhyArgs) -> Result<ExitCode> {
    let output_format: TextJsonFormat = args.format.parse().map_err(anyhow::Error::msg)?;
    let evaluated = evaluate_why(args)?;

    match evaluated.result {
        WhyResult::NotInGraph => {
            if output_format == TextJsonFormat::Json {
                let json = WhyJsonOutput {
                    test: evaluated.test_display,
                    in_graph: false,
                    affected: false,
                    paths: Vec::new(),
                };
                println!("{}", serde_json::to_string_pretty(&json)?);
            } else {
                eprintln!(
                    "Test '{}' was not found in the dependency graph.",
                    evaluated.test_display
                );
            }
            Ok(ExitCode::FAILURE)
        }
        WhyResult::NotAffected => {
            if output_format == TextJsonFormat::Json {
                let json = WhyJsonOutput {
                    test: evaluated.test_display,
                    in_graph: true,
                    affected: false,
                    paths: Vec::new(),
                };
                println!("{}", serde_json::to_string_pretty(&json)?);
            } else if evaluated.no_changes {
                eprintln!(
                    "No changes detected. Test '{}' is NOT affected.",
                    evaluated.test_display
                );
            } else {
                eprintln!(
                    "Test '{}' is NOT affected by current changes.",
                    evaluated.test_display
                );
                eprintln!("\nChanged files:");
                for f in &evaluated.changed_files {
                    eprintln!("  - {}", f.display());
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        WhyResult::Affected(paths) => {
            if output_format == TextJsonFormat::Json {
                let json_paths = paths
                    .iter()
                    .map(|p| {
                        p.chain
                            .iter()
                            .map(|node| node.to_string_lossy().into_owned())
                            .collect()
                    })
                    .collect();
                let json = WhyJsonOutput {
                    test: evaluated.test_display,
                    in_graph: true,
                    affected: true,
                    paths: json_paths,
                };
                println!("{}", serde_json::to_string_pretty(&json)?);
            } else {
                println!(
                    "Test '{}' IS affected by changes.\n",
                    evaluated.test_display
                );
                if args.all {
                    println!("Dependency paths ({} found):\n", paths.len());
                    for (i, path) in paths.iter().enumerate() {
                        println!("  {}. {}", i + 1, path.format());
                    }
                } else if let Some(path) = paths.first() {
                    println!("Shortest dependency path:\n");
                    println!("  {}", path.format());
                    println!("\nUse --all to see all paths.");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn run_build(root: Option<PathBuf>, no_barrel_expand: bool, timings: bool) -> Result<ExitCode> {
    let start = Instant::now();
    let root = get_root(root);
    let mut config = Config::load(&root)?;
    if no_barrel_expand {
        config.expand_barrels = false;
    }
    let cache = CacheManager::new(&root);

    eprintln!("Building dependency graph...");

    let builder = GraphBuilder::new(root, config);
    let graph = builder.build()?;

    eprintln!(
        "Found {} files with {} dependencies",
        graph.file_count(),
        graph.edge_count()
    );

    cache.save(&graph)?;
    eprintln!("Cache saved.");

    if timings {
        eprintln!("[timing] build: {:.2?}", start.elapsed());
    }

    Ok(ExitCode::SUCCESS)
}

fn find_barrels_with_reexports(
    root: &Path,
    dir: Option<&Path>,
) -> Result<(PathBuf, Vec<BarrelFindEntry>)> {
    let config = Config::load(root)?;
    let resolver = Arc::new(PathResolver::with_extensions(
        root.to_path_buf(),
        config.extensions.clone(),
        config.asset_extensions.clone(),
    ));
    let mut analyzer =
        BarrelAnalyzer::with_resolver(Arc::clone(&resolver), config.barrel_filenames);

    let search_dir = match dir {
        Some(d) => {
            let cwd = std::env::current_dir()?;
            resolve_existing_or_root_path(root, &cwd, d)
        }
        None => root.to_path_buf(),
    };

    let barrels = analyzer.find_barrels(&search_dir);
    let mut entries = Vec::new();

    for barrel in barrels {
        let barrel_rel = resolver.to_relative(&barrel);
        let Some(info) = analyzer.get_barrel_info(&barrel_rel) else {
            continue;
        };
        let re_exports = info
            .exports
            .values()
            .filter(|s| s.source_path != barrel_rel)
            .count();

        if re_exports > 0 || info.has_side_effects {
            entries.push(BarrelFindEntry {
                path: barrel_rel,
                re_exports,
                has_side_effects: info.has_side_effects,
            });
        }
    }

    Ok((search_dir, entries))
}

fn collect_rewrite_candidates(root: &Path, target: &Path, config: &Config) -> Result<Vec<PathBuf>> {
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canonical_target = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    if canonical_target.is_file() {
        return Ok(vec![canonical_target]);
    }

    let walk_root = canonical_root.clone();
    let filter_config = config.clone();
    let walker = WalkBuilder::new(&canonical_target)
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

            if is_dir && filter_config.should_ignore(&norm_rel.join("__scopetest_dir_probe__")) {
                return false;
            }

            true
        })
        .build();

    let mut files = Vec::new();
    for entry in walker {
        let entry = entry.map_err(|e| anyhow::anyhow!("Failed to walk directory: {e}"))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let rel = path.strip_prefix(&canonical_root).unwrap_or(path);
        let norm_rel = DependencyGraph::normalize_rel_path(rel);
        if !config.is_supported_extension(&norm_rel) || config.should_ignore(&norm_rel) {
            continue;
        }
        files.push(path.to_path_buf());
    }

    files.sort();
    files.dedup();
    Ok(files)
}

fn evaluate_barrel_rewrite(
    root: &Path,
    path: Option<&Path>,
    write: bool,
) -> Result<Vec<RewriteResult>> {
    let config = Config::load(root)?;
    let target = match path {
        Some(p) => {
            let cwd = std::env::current_dir()?;
            resolve_existing_or_root_path(root, &cwd, p)
        }
        None => root.to_path_buf(),
    };
    if !target.exists() {
        bail!("Target path not found: {}", target.display());
    }

    let resolver = Arc::new(PathResolver::with_extensions(
        root.to_path_buf(),
        config.extensions.clone(),
        config.asset_extensions.clone(),
    ));
    let mut analyzer =
        BarrelAnalyzer::with_resolver(Arc::clone(&resolver), config.barrel_filenames.clone());

    let candidates = collect_rewrite_candidates(root, &target, &config)?;
    let mut results = Vec::new();

    for abs_path in candidates {
        let source = std::fs::read_to_string(&abs_path)
            .map_err(|e| anyhow::anyhow!("Failed to read '{}': {e}", abs_path.display()))?;
        let rel_path = DependencyGraph::normalize_rel_path(&resolver.to_relative(&abs_path));
        let result =
            BarrelRewriter::rewrite_file(&rel_path, &source, root, &resolver, &mut analyzer);
        if result.has_changes() {
            if write {
                std::fs::write(&abs_path, &result.rewritten).map_err(|e| {
                    anyhow::anyhow!("Failed to write '{}': {e}", abs_path.display())
                })?;
            }
            results.push(result);
        }
    }

    Ok(results)
}

fn evaluate_barrel_check(
    root: &Path,
    dir: Option<&Path>,
    max_fanout: usize,
    no_cache: bool,
) -> Result<Vec<BarrelViolation>> {
    let config = Config::load(root)?;
    let search_dir = match dir {
        Some(d) => {
            let cwd = std::env::current_dir()?;
            resolve_existing_or_root_path(root, &cwd, d)
        }
        None => root.to_path_buf(),
    };
    if !search_dir.exists() {
        bail!("Directory not found: {}", search_dir.display());
    }

    let cache = CacheManager::new(root);
    let builder = GraphBuilder::new(root.to_path_buf(), config.clone());
    let (graph, _) = load_graph_with_builder(&builder, &config, &cache, no_cache, false, false)?;
    let mut analyzer = BarrelAnalyzer::with_resolver(
        Arc::clone(builder.resolver()),
        config.barrel_filenames.clone(),
    );

    Ok(BarrelRewriter::check_barrels(
        &search_dir,
        &config,
        &graph,
        builder.resolver(),
        &mut analyzer,
        max_fanout,
    ))
}

fn run_barrel(action: BarrelAction) -> Result<ExitCode> {
    match action {
        BarrelAction::Analyze { file, root } => {
            let root = get_root(root);
            let config = Config::load(&root)?;
            let resolver = Arc::new(PathResolver::with_extensions(
                root.clone(),
                config.extensions,
                config.asset_extensions,
            ));
            let mut analyzer = BarrelAnalyzer::with_resolver(resolver, config.barrel_filenames);

            let cwd = std::env::current_dir()?;
            let file_path = resolve_existing_or_root_path(&root, &cwd, &file);
            if !file_path.exists() {
                bail!("Barrel file not found: {}", file_path.display());
            }

            let exports = analyzer.analyze_barrel(&file_path);

            if exports.is_empty() {
                eprintln!("No exports found in {}", file_path.display());
                return Ok(ExitCode::SUCCESS);
            }

            println!("Exports from {}:\n", file_path.display());

            let mut sorted: Vec<_> = exports.iter().collect();
            sorted.sort_by_key(|(name, _)| *name);

            for (name, source) in sorted {
                let source_display = source.source_path.display();
                if let Some(ref orig) = source.original_name {
                    println!("  {name} (as {orig}) <- {source_display}");
                } else {
                    println!("  {name} <- {source_display}");
                }
            }

            println!("\nTotal: {} exports", exports.len());
            Ok(ExitCode::SUCCESS)
        }

        BarrelAction::Find { dir, root } => {
            let root = get_root(root);
            let (search_dir, entries) = find_barrels_with_reexports(&root, dir.as_deref())?;

            if entries.is_empty() {
                eprintln!("No barrel files found in {}", search_dir.display());
                return Ok(ExitCode::SUCCESS);
            }

            println!("Found {} barrel files:\n", entries.len());

            for entry in entries {
                if entry.has_side_effects && entry.re_exports == 0 {
                    println!("  {} (side-effects only)", entry.path.display());
                } else if entry.has_side_effects {
                    println!(
                        "  {} ({} re-exports, side-effects)",
                        entry.path.display(),
                        entry.re_exports
                    );
                } else {
                    println!(
                        "  {} ({} re-exports)",
                        entry.path.display(),
                        entry.re_exports
                    );
                }
            }

            Ok(ExitCode::SUCCESS)
        }

        BarrelAction::Rewrite {
            path,
            root,
            write,
            dry_run: _,
            format,
        } => {
            let output_format: TextJsonFormat = format.parse().map_err(anyhow::Error::msg)?;
            let root = get_root(root);
            let results = evaluate_barrel_rewrite(&root, path.as_deref(), write)?;

            match output_format {
                TextJsonFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&results)?);
                }
                TextJsonFormat::Text => {
                    if results.is_empty() {
                        println!("No barrel imports to rewrite.");
                    } else {
                        let mode_label = if write { "written" } else { "dry-run" };
                        let total_imports: usize = results.iter().map(|r| r.changes.len()).sum();
                        println!(
                            "[{mode_label}] Rewrote {total_imports} barrel import(s) across {} file(s):\n",
                            results.len()
                        );
                        for result in &results {
                            println!("  {} [{mode_label}]", result.file_path.display());
                            for change in &result.changes {
                                println!("    - {}", change.original_import);
                                for rewritten in &change.rewritten_imports {
                                    println!("    + {rewritten}");
                                }
                            }
                        }
                    }
                }
            }

            Ok(ExitCode::SUCCESS)
        }

        BarrelAction::Check {
            dir,
            root,
            max_fanout,
            no_cache,
            format,
        } => {
            let output_format: TextJsonFormat = format.parse().map_err(anyhow::Error::msg)?;
            let root = get_root(root);
            let violations = evaluate_barrel_check(&root, dir.as_deref(), max_fanout, no_cache)?;

            match output_format {
                TextJsonFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&violations)?);
                }
                TextJsonFormat::Text => {
                    if violations.is_empty() {
                        println!("No barrel fanout violations found (max fanout: {max_fanout}).");
                    } else {
                        println!(
                            "Found {} barrel fanout violation(s) (max fanout: {max_fanout}):\n",
                            violations.len()
                        );
                        for v in &violations {
                            println!(
                                "  {} ({} re-exports > {} max, {} importer(s))",
                                v.barrel_path.display(),
                                v.reexport_count,
                                v.max_fanout,
                                v.importer_count
                            );
                        }
                    }
                }
            }

            if violations.is_empty() {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::FAILURE)
            }
        }
    }
}

fn evaluate_doctor(args: &DoctorArgs) -> Result<DoctorReport> {
    let root = get_root(args.root.clone());
    let mut config = Config::load(&root)?;
    if args.no_barrel_expand {
        config.expand_barrels = false;
    }
    let cache = CacheManager::new(&root);
    let builder = GraphBuilder::new(root.clone(), config.clone());
    let (graph, _) =
        load_graph_with_builder(&builder, &config, &cache, args.no_cache, false, false)?;

    Ok(diagnostics::run_doctor(
        &root,
        &config,
        &graph,
        builder.resolver(),
        &cache,
        builder.config_and_tsconfig_hash(),
    ))
}

fn run_doctor(args: &DoctorArgs) -> Result<ExitCode> {
    let output_format: TextJsonFormat = args.format.parse().map_err(anyhow::Error::msg)?;
    let report = evaluate_doctor(args)?;

    match output_format {
        TextJsonFormat::Text => print!("{}", diagnostics::format_doctor_text(&report)),
        TextJsonFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
    }

    Ok(ExitCode::SUCCESS)
}

fn evaluate_inspect(args: &InspectArgs) -> Result<EvaluatedInspect> {
    let root = get_root(args.root.clone());
    let mut config = Config::load(&root)?;
    if args.no_barrel_expand {
        config.expand_barrels = false;
    }
    let cache = CacheManager::new(&root);
    let builder = GraphBuilder::new(root.clone(), config.clone());
    let (graph, _) =
        load_graph_with_builder(&builder, &config, &cache, args.no_cache, false, false)?;

    let cwd = std::env::current_dir()?;
    let target = resolve_cli_path_for_root(&root, &cwd, args.file.clone());
    let display_path = normalize_relative_to_root(&root, &target)
        .to_string_lossy()
        .into_owned();
    let inspection = diagnostics::inspect_file(&root, &config, &graph, &target);

    Ok(EvaluatedInspect {
        display_path,
        inspection,
    })
}

fn run_inspect(args: &InspectArgs) -> Result<ExitCode> {
    let output_format: TextJsonFormat = args.format.parse().map_err(anyhow::Error::msg)?;
    let evaluated = evaluate_inspect(args)?;

    match evaluated.inspection {
        Some(inspection) => {
            match output_format {
                TextJsonFormat::Text => {
                    print!("{}", diagnostics::format_inspection_text(&inspection))
                }
                TextJsonFormat::Json => println!("{}", serde_json::to_string_pretty(&inspection)?),
            }
            Ok(ExitCode::SUCCESS)
        }
        None => {
            match output_format {
                TextJsonFormat::Text => {
                    eprintln!(
                        "File '{}' was not found in the dependency graph.",
                        evaluated.display_path
                    );
                }
                TextJsonFormat::Json => {
                    let error = format!(
                        "File '{}' was not found in the dependency graph.",
                        evaluated.display_path
                    );
                    let json = InspectNotFoundJson {
                        found: false,
                        file: evaluated.display_path,
                        error,
                    };
                    println!("{}", serde_json::to_string_pretty(&json)?);
                }
            }
            Ok(ExitCode::FAILURE)
        }
    }
}

fn evaluate_verify(args: &VerifyArgs) -> Result<VerifyReport> {
    if args.baseline_file.is_none() && args.baseline_cmd.is_none() {
        bail!("Either --baseline-file or --baseline-cmd must be provided");
    }

    let affected_args = AffectedArgs {
        base: args.base.clone(),
        since: args.since.clone(),
        staged: args.staged,
        files: args.files.clone(),
        no_untracked: args.no_untracked,
        format: "paths".to_string(),
        sources: false,
        no_cache: args.no_cache,
        root: args.root.clone(),
        exec: None,
        fail_fast: false,
        batch_size: None,
        threshold: None,
        no_barrel_expand: args.no_barrel_expand,
        absolute: false,
        ignore_type_imports: args.ignore_type_imports,
        symbol_level: args.symbol_level,
        verbose: false,
        timings: false,
    };
    let prepared = prepare_affected(&affected_args)?;

    let baseline_text = if let Some(ref baseline_file) = args.baseline_file {
        let cwd = std::env::current_dir()?;
        let resolved_path = resolve_existing_or_root_path(&prepared.root, &cwd, baseline_file);
        std::fs::read_to_string(&resolved_path).map_err(|e| {
            anyhow::anyhow!(
                "Failed to read baseline file '{}': {e}",
                resolved_path.display()
            )
        })?
    } else if let Some(ref cmd) = args.baseline_cmd {
        let output = run_shell_command_capture(cmd, &prepared.root)
            .map_err(|e| anyhow::anyhow!("Failed to execute --baseline-cmd '{cmd}': {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stderr_trimmed = stderr.trim();
            if stderr_trimmed.is_empty() {
                bail!("--baseline-cmd exited with status {}", output.status);
            }
            bail!(
                "--baseline-cmd exited with status {}: {stderr_trimmed}",
                output.status
            );
        }
        String::from_utf8_lossy(&output.stdout).into_owned()
    } else {
        bail!("Either --baseline-file or --baseline-cmd must be provided");
    };

    let baseline_tests = diagnostics::parse_baseline_tests(&prepared.root, &baseline_text);
    Ok(diagnostics::verify_against_baseline(
        &prepared.root,
        &prepared.display_tests,
        &baseline_tests,
        prepared.total_tests,
    ))
}

fn run_verify(args: &VerifyArgs) -> Result<ExitCode> {
    let output_format: TextJsonFormat = args.format.parse().map_err(anyhow::Error::msg)?;
    let report = evaluate_verify(args)?;

    match output_format {
        TextJsonFormat::Text => print!("{}", diagnostics::format_verify_text(&report)),
        TextJsonFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
    }

    if report.passed {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;
    use std::fs;
    use tempfile::TempDir;

    fn git_cmd(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("failed to invoke git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_git_repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        git_cmd(dir.path(), &["init"]);
        git_cmd(dir.path(), &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git_cmd(dir.path(), &["config", "user.email", "test@example.com"]);
        git_cmd(dir.path(), &["config", "user.name", "Test User"]);
        git_cmd(dir.path(), &["config", "commit.gpgsign", "false"]);
        dir
    }

    #[test]
    fn test_cli_parsing_flags_and_conflicts() {
        let cli = Cli::try_parse_from([
            "scopetest",
            "affected",
            "--files",
            "src/a.ts",
            "src/b.ts",
            "-f",
            "markdown",
            "--no-untracked",
            "--batch-size",
            "10",
            "--threshold",
            "50%",
            "--no-barrel-expand",
            "--absolute",
            "--ignore-type-imports",
            "--verbose",
            "--timings",
        ])
        .unwrap();

        match cli.command {
            Commands::Affected(args) => {
                assert_eq!(
                    args.files,
                    vec![PathBuf::from("src/a.ts"), PathBuf::from("src/b.ts")]
                );
                assert_eq!(args.format, "markdown");
                assert!(args.no_untracked);
                assert_eq!(args.batch_size, Some(10));
                assert_eq!(args.threshold.as_deref(), Some("50%"));
                assert!(args.no_barrel_expand);
                assert!(args.absolute);
                assert!(args.ignore_type_imports);
                assert!(args.verbose);
                assert!(args.timings);
            }
            _ => panic!("expected Affected command"),
        }

        // Conflicts on `affected`
        let err = Cli::try_parse_from(["scopetest", "affected", "--staged", "--base", "main"])
            .err()
            .unwrap();
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);

        let err = Cli::try_parse_from(["scopetest", "affected", "--staged", "--since", "HEAD~1"])
            .err()
            .unwrap();
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);

        let err = Cli::try_parse_from(["scopetest", "affected", "--files", "a.ts", "--staged"])
            .err()
            .unwrap();
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);

        let err =
            Cli::try_parse_from(["scopetest", "affected", "--files", "a.ts", "--base", "main"])
                .err()
                .unwrap();
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);

        // `why` parsing and conflicts
        let why_cli = Cli::try_parse_from([
            "scopetest",
            "why",
            "src/a.spec.ts",
            "--staged",
            "--no-barrel-expand",
            "--ignore-type-imports",
            "--all",
            "-f",
            "json",
        ])
        .unwrap();
        match why_cli.command {
            Commands::Why(args) => {
                assert_eq!(args.test, PathBuf::from("src/a.spec.ts"));
                assert!(args.staged);
                assert!(args.no_barrel_expand);
                assert!(args.ignore_type_imports);
                assert!(args.all);
                assert_eq!(args.format, "json");
            }
            _ => panic!("expected Why command"),
        }

        let err = Cli::try_parse_from([
            "scopetest",
            "why",
            "a.spec.ts",
            "--staged",
            "--since",
            "HEAD~1",
        ])
        .err()
        .unwrap();
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);

        // `build` flags
        let build_cli =
            Cli::try_parse_from(["scopetest", "build", "--no-barrel-expand", "--timings"]).unwrap();
        match build_cli.command {
            Commands::Build {
                no_barrel_expand,
                timings,
                ..
            } => {
                assert!(no_barrel_expand);
                assert!(timings);
            }
            _ => panic!("expected Build command"),
        }
    }

    #[test]
    fn test_threshold_parsing_and_evaluation() {
        assert_eq!(parse_threshold("100").unwrap(), ThresholdSpec::Count(100));
        assert_eq!(parse_threshold("0").unwrap(), ThresholdSpec::Count(0));
        assert_eq!(
            parse_threshold("50%").unwrap(),
            ThresholdSpec::Percent(50.0)
        );
        assert_eq!(
            parse_threshold(" 33.5 % ").unwrap(),
            ThresholdSpec::Percent(33.5)
        );
        assert_eq!(parse_threshold("0%").unwrap(), ThresholdSpec::Percent(0.0));
        assert_eq!(
            parse_threshold("100%").unwrap(),
            ThresholdSpec::Percent(100.0)
        );

        assert!(parse_threshold("").is_err());
        assert!(parse_threshold("-1").is_err());
        assert!(parse_threshold("-5%").is_err());
        assert!(parse_threshold("101%").is_err());
        assert!(parse_threshold("NaN%").is_err());
        assert!(parse_threshold("inf%").is_err());
        assert!(parse_threshold("abc").is_err());
        assert!(parse_threshold("%").is_err());

        // 5 of 8 = 62.5% > 50%
        assert!(check_threshold_exceeded(ThresholdSpec::Percent(50.0), 5, 8, false).is_some());
        // 4 of 8 = 50.0% <= 50%
        assert!(check_threshold_exceeded(ThresholdSpec::Percent(50.0), 4, 8, false).is_none());
        // 0 of 0 does not trigger
        assert!(check_threshold_exceeded(ThresholdSpec::Percent(0.0), 0, 0, false).is_none());
        // Count check
        assert!(
            check_threshold_exceeded(ThresholdSpec::Count(2), 3, 10, true)
                .unwrap()
                .contains("sources")
        );
        assert!(check_threshold_exceeded(ThresholdSpec::Count(2), 2, 10, false).is_none());
    }

    #[test]
    fn test_chunk_files_for_exec_respects_count_and_length() {
        let files = vec![
            PathBuf::from("src/a.spec.ts"),
            PathBuf::from("app/(auth)/[id]/page.spec.tsx"),
            PathBuf::from("src/my component/b.spec.ts"),
            PathBuf::from("src/c.spec.ts"),
            PathBuf::from("src/d.spec.ts"),
        ];

        // Batch size of 2
        let by_count = chunk_files_for_exec(&files, "npx vitest run {}", Some(2), 32_000);
        assert_eq!(by_count.len(), 3);
        assert_eq!(by_count[0].len(), 2);
        assert_eq!(by_count[1].len(), 2);
        assert_eq!(by_count[2].len(), 1);

        // Fail-fast chunks of 1
        let by_one = chunk_files_for_exec(&files, "npx vitest run {}", Some(1), 32_000);
        assert_eq!(by_one.len(), 5);

        // Length limit forces splitting
        let by_len = chunk_files_for_exec(&files, "run {}", None, 55);
        assert!(by_len.len() > 1);
        for chunk in &by_len {
            let cmd = format!("run {}", OutputFormatter::format_paths_quoted(chunk));
            assert!(cmd.len() <= 55 || chunk.len() == 1);
        }
        let flattened: Vec<PathBuf> = by_len.into_iter().flatten().collect();
        assert_eq!(flattened, files);
    }

    #[test]
    fn test_resolve_cli_path_for_root_handles_cwd_and_root_relative() {
        let temp = TempDir::new().unwrap();
        let repo = std::fs::canonicalize(temp.path()).unwrap();
        let pkg = repo.join("packages/app");
        fs::create_dir_all(pkg.join("src")).unwrap();
        fs::write(pkg.join("src/a.ts"), "export const a = 1;").unwrap();

        // Root-relative existing file
        let r1 = resolve_cli_path_for_root(&pkg, &repo, PathBuf::from("src/a.ts"));
        let cs1 = ChangeSet::from_files(&pkg, vec![r1]);
        assert_eq!(cs1.modified, vec![PathBuf::from("src/a.ts")]);

        // Cwd-relative existing file when cwd is monorepo root and --root is packages/app
        let r2 = resolve_cli_path_for_root(&pkg, &repo, PathBuf::from("packages/app/src/a.ts"));
        let cs2 = ChangeSet::from_files(&pkg, vec![r2]);
        assert_eq!(cs2.modified, vec![PathBuf::from("src/a.ts")]);

        // Cwd-relative deleted file inside pkg
        let r3 =
            resolve_cli_path_for_root(&pkg, &repo, PathBuf::from("packages/app/src/deleted.ts"));
        let cs3 = ChangeSet::from_files(&pkg, vec![r3]);
        assert_eq!(cs3.modified, vec![PathBuf::from("src/deleted.ts")]);
    }

    #[test]
    fn test_load_graph_config_invalidation_and_deleted_dependents() {
        let temp = TempDir::new().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();

        fs::write(root.join("src/leaf.ts"), "export const x = 1;").unwrap();
        fs::write(
            root.join("src/leaf.spec.ts"),
            "import { x } from './leaf'; export const t = x;",
        )
        .unwrap();
        fs::write(root.join("src/other.spec.ts"), "export const o = 1;").unwrap();

        let config = Config::default();
        let cache = CacheManager::new(&root);

        let (g1, del1) = load_graph(&root, &config, &cache, false, false, false).unwrap();
        assert_eq!(g1.file_count(), 3);
        assert!(del1.is_empty());
        assert!(cache.exists());

        // Delete leaf.ts -> incremental update returns leaf.spec.ts as deleted dependent
        fs::remove_file(root.join("src/leaf.ts")).unwrap();
        let (g2, del2) = load_graph(&root, &config, &cache, false, false, false).unwrap();
        assert_eq!(g2.file_count(), 2);
        assert!(del2.contains(Path::new("src/leaf.spec.ts")));

        // Changing config (e.g., expand_barrels = false) triggers ConfigMismatch rebuild
        let mut config2 = config.clone();
        config2.expand_barrels = false;
        let (g3, del3) = load_graph(&root, &config2, &cache, false, false, false).unwrap();
        assert_eq!(g3.file_count(), 2);
        assert!(del3.is_empty());
    }

    #[test]
    fn test_affected_preserves_config_expand_barrels_false_and_formats_json_and_threshold() {
        let repo = init_git_repo();
        let root = std::fs::canonicalize(repo.path()).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();

        // Write config with expandBarrels: false
        fs::write(
            root.join(".scopetestrc.json"),
            r#"{"expandBarrels": false, "cacheEnabled": false}"#,
        )
        .unwrap();

        fs::write(root.join("src/a.ts"), "export const a = 1;").unwrap();
        fs::write(root.join("src/b.ts"), "export const b = 2;").unwrap();
        fs::write(
            root.join("src/index.ts"),
            "export { a } from './a';\nexport { b } from './b';\n",
        )
        .unwrap();
        // Imports ONLY `a`, through barrel `index.ts`.
        // With expandBarrels=false, changing `b.ts` does NOT affect `t_a.spec.ts`,
        // whereas changing `index.ts` DOES affect it. Wait: changing `a.ts` reaches `index.ts` -> `t_a.spec.ts`,
        // AND changing `b.ts` also reaches `index.ts` -> `t_a.spec.ts` when expandBarrels=false!
        fs::write(
            root.join("src/t_a.spec.ts"),
            "import { a } from './index'; export const t1 = a;",
        )
        .unwrap();
        fs::write(root.join("src/t_b.spec.ts"), "export const t2 = 1;").unwrap();
        fs::write(
            root.join("src/types.ts"),
            "export interface T { x: number }",
        )
        .unwrap();
        fs::write(
            root.join("src/t_type.spec.ts"),
            "import type { T } from './types'; export type X = T;",
        )
        .unwrap();

        git_cmd(&root, &["add", "."]);
        git_cmd(&root, &["commit", "-m", "init"]);

        // Modify b.ts: if config.expand_barrels=false was preserved (NOT overwritten!),
        // t_a.spec.ts depends on index.ts which depends on b.ts, so t_a.spec.ts IS affected.
        let args_barrel = AffectedArgs {
            base: None,
            since: None,
            staged: false,
            files: vec![PathBuf::from("src/b.ts")],
            no_untracked: false,
            format: "json".to_string(),
            sources: false,
            no_cache: true,
            root: Some(root.clone()),
            exec: None,
            fail_fast: false,
            batch_size: None,
            threshold: None,
            no_barrel_expand: false,
            absolute: false,
            ignore_type_imports: false,
            symbol_level: false,
            verbose: false,
            timings: false,
        };
        let prep = prepare_affected(&args_barrel).unwrap();
        assert_eq!(prep.display_tests, vec![PathBuf::from("src/t_a.spec.ts")]);
        assert!(prep.display_sources.contains(&PathBuf::from("src/b.ts")));
        assert!(
            prep.display_sources
                .contains(&PathBuf::from("src/index.ts"))
        );
        // JSON must not duplicate tests into sources
        assert_ne!(prep.display_tests, prep.display_sources);

        // --ignore-type-imports filters out TypeOnly edge to t_type.spec.ts
        let args_type = AffectedArgs {
            files: vec![PathBuf::from("src/types.ts")],
            ignore_type_imports: true,
            ..args_barrel.clone()
        };
        let prep_type = prepare_affected(&args_type).unwrap();
        assert!(prep_type.display_tests.is_empty());

        // --threshold 0 forces all 3 tests sorted deterministically and sets trigger_reason
        let args_thresh = AffectedArgs {
            files: vec![PathBuf::from("src/b.ts")],
            threshold: Some("0".to_string()),
            ..args_barrel.clone()
        };
        let prep_thresh = prepare_affected(&args_thresh).unwrap();
        assert_eq!(
            prep_thresh.display_tests,
            vec![
                PathBuf::from("src/t_a.spec.ts"),
                PathBuf::from("src/t_b.spec.ts"),
                PathBuf::from("src/t_type.spec.ts"),
            ]
        );
        assert!(
            prep_thresh
                .trigger_reason
                .as_deref()
                .is_some_and(|r| r.starts_with("Threshold exceeded:"))
        );

        // --absolute maps paths under root
        let args_abs = AffectedArgs {
            files: vec![PathBuf::from("src/b.ts")],
            absolute: true,
            ..args_barrel
        };
        let prep_abs = prepare_affected(&args_abs).unwrap();
        assert_eq!(prep_abs.display_tests, vec![root.join("src/t_a.spec.ts")]);
    }

    #[test]
    fn test_exec_validation_and_batch_execution() {
        let temp = TempDir::new().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();

        let missing_placeholder =
            execute_affected_command(&[PathBuf::from("a.spec.ts")], "echo hi", false, None, &root);
        assert!(missing_placeholder.is_err());

        let zero_batch = execute_affected_command(
            &[PathBuf::from("a.spec.ts")],
            "echo {}",
            false,
            Some(0),
            &root,
        );
        assert!(zero_batch.is_err());

        let empty = execute_affected_command(&[], "echo {}", false, None, &root).unwrap();
        assert_eq!(empty, ExitCode::SUCCESS);

        // Batch execution with special characters in file paths
        let out_file = root.join("ran.txt");
        let files = vec![
            PathBuf::from("src/a.spec.ts"),
            PathBuf::from("app/(auth)/[id]/page.spec.tsx"),
            PathBuf::from("src/my file.spec.ts"),
        ];
        let cmd = format!("printf '%s\\n' {{}} >> \"{}\"", out_file.display());
        let code = execute_affected_command(&files, &cmd, false, Some(2), &root).unwrap();
        assert_eq!(code, ExitCode::SUCCESS);

        let content = fs::read_to_string(&out_file).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(
            lines,
            vec![
                "src/a.spec.ts",
                "app/(auth)/[id]/page.spec.tsx",
                "src/my file.spec.ts",
            ]
        );
    }

    #[test]
    fn test_why_evaluation_and_barrel_find_filtering() {
        let repo = init_git_repo();
        let root = std::fs::canonicalize(repo.path()).unwrap();
        fs::create_dir_all(root.join("src/empty_barrel")).unwrap();
        fs::create_dir_all(root.join("src/real_barrel")).unwrap();

        fs::write(root.join("src/real_barrel/util.ts"), "export const u = 1;").unwrap();
        fs::write(
            root.join("src/real_barrel/index.ts"),
            "export { u } from './util';",
        )
        .unwrap();
        // Empty barrel (export * from empty file => 0 re-exports)
        fs::write(root.join("src/empty_barrel/empty.ts"), "").unwrap();
        fs::write(
            root.join("src/empty_barrel/index.ts"),
            "export * from './empty';",
        )
        .unwrap();
        fs::write(
            root.join("src/app.spec.ts"),
            "import { u } from './real_barrel'; export const t = u;",
        )
        .unwrap();

        git_cmd(&root, &["add", "."]);
        git_cmd(&root, &["commit", "-m", "init"]);

        fs::write(root.join("src/real_barrel/util.ts"), "export const u = 2;").unwrap();

        let why_args = WhyArgs {
            test: PathBuf::from("src/app.spec.ts"),
            base: Some("main".to_string()),
            since: None,
            staged: false,
            root: Some(root.clone()),
            no_cache: true,
            no_barrel_expand: false,
            ignore_type_imports: false,
            all: false,
            format: "json".to_string(),
        };
        let evaluated = evaluate_why(&why_args).unwrap();
        assert_eq!(evaluated.test_display, "src/app.spec.ts");
        assert!(matches!(evaluated.result, WhyResult::Affected(_)));

        let missing_why = WhyArgs {
            test: PathBuf::from("src/missing.spec.ts"),
            ..why_args
        };
        let evaluated_missing = evaluate_why(&missing_why).unwrap();
        assert_eq!(evaluated_missing.result, WhyResult::NotInGraph);

        // Barrel find filters out empty_barrel/index.ts which has 0 actual re-exports
        let (_search_dir, barrels) = find_barrels_with_reexports(&root, None).unwrap();
        assert_eq!(
            barrels,
            vec![BarrelFindEntry {
                path: PathBuf::from("src/real_barrel/index.ts"),
                re_exports: 1,
                has_side_effects: false,
            }]
        );
    }

    #[test]
    fn test_cli_parsing_doctor_inspect_verify_and_conflicts() {
        let doctor_cli = Cli::try_parse_from([
            "scopetest",
            "doctor",
            "-r",
            "/tmp/project",
            "-f",
            "json",
            "--no-cache",
            "--no-barrel-expand",
        ])
        .unwrap();
        match doctor_cli.command {
            Commands::Doctor(args) => {
                assert_eq!(args.root, Some(PathBuf::from("/tmp/project")));
                assert_eq!(args.format, "json");
                assert!(args.no_cache);
                assert!(args.no_barrel_expand);
            }
            _ => panic!("expected Doctor command"),
        }

        let inspect_cli = Cli::try_parse_from([
            "scopetest",
            "inspect",
            "src/utils.ts",
            "-r",
            "/tmp/project",
            "-f",
            "json",
            "--no-cache",
            "--no-barrel-expand",
        ])
        .unwrap();
        match inspect_cli.command {
            Commands::Inspect(args) => {
                assert_eq!(args.file, PathBuf::from("src/utils.ts"));
                assert_eq!(args.root, Some(PathBuf::from("/tmp/project")));
                assert_eq!(args.format, "json");
                assert!(args.no_cache);
                assert!(args.no_barrel_expand);
            }
            _ => panic!("expected Inspect command"),
        }

        let verify_cli = Cli::try_parse_from([
            "scopetest",
            "verify",
            "--baseline-file",
            "baseline.json",
            "--files",
            "src/a.ts",
            "src/b.ts",
            "--no-untracked",
            "-r",
            "/tmp/project",
            "--no-cache",
            "--no-barrel-expand",
            "--ignore-type-imports",
            "-f",
            "json",
        ])
        .unwrap();
        match verify_cli.command {
            Commands::Verify(args) => {
                assert_eq!(args.baseline_file, Some(PathBuf::from("baseline.json")));
                assert!(args.baseline_cmd.is_none());
                assert_eq!(
                    args.files,
                    vec![PathBuf::from("src/a.ts"), PathBuf::from("src/b.ts")]
                );
                assert!(args.no_untracked);
                assert_eq!(args.root, Some(PathBuf::from("/tmp/project")));
                assert!(args.no_cache);
                assert!(args.no_barrel_expand);
                assert!(args.ignore_type_imports);
                assert_eq!(args.format, "json");
            }
            _ => panic!("expected Verify command"),
        }

        let verify_cmd_cli = Cli::try_parse_from([
            "scopetest",
            "verify",
            "--baseline-cmd",
            "echo src/a.spec.ts",
            "--staged",
        ])
        .unwrap();
        match verify_cmd_cli.command {
            Commands::Verify(args) => {
                assert!(args.baseline_file.is_none());
                assert_eq!(args.baseline_cmd.as_deref(), Some("echo src/a.spec.ts"));
                assert!(args.staged);
                assert_eq!(args.format, "text");
            }
            _ => panic!("expected Verify command"),
        }

        // Conflicts on `verify`
        let err = Cli::try_parse_from([
            "scopetest",
            "verify",
            "--baseline-file",
            "a.txt",
            "--baseline-cmd",
            "echo hi",
        ])
        .err()
        .unwrap();
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);

        let err = Cli::try_parse_from([
            "scopetest",
            "verify",
            "--baseline-file",
            "a.txt",
            "--staged",
            "--base",
            "main",
        ])
        .err()
        .unwrap();
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);

        let err = Cli::try_parse_from([
            "scopetest",
            "verify",
            "--baseline-file",
            "a.txt",
            "--since",
            "HEAD~1",
            "--base",
            "main",
        ])
        .err()
        .unwrap();
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);

        let err = Cli::try_parse_from([
            "scopetest",
            "verify",
            "--baseline-file",
            "a.txt",
            "--files",
            "src/a.ts",
            "--staged",
        ])
        .err()
        .unwrap();
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
    }

    #[test]
    fn test_prepare_affected_wires_invalidation_global_and_smart_package_json() {
        let repo = init_git_repo();
        let root = std::fs::canonicalize(repo.path()).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();

        fs::write(
            root.join("package.json"),
            r#"{"name":"app","dependencies":{"lodash":"^4.17.20","dayjs":"^1.11.0"}}"#,
        )
        .unwrap();
        fs::write(root.join("package-lock.json"), "{}").unwrap();
        fs::write(
            root.join("src/use_lodash.ts"),
            "import _ from 'lodash'; export const f = () => _;",
        )
        .unwrap();
        fs::write(
            root.join("src/use_lodash.spec.ts"),
            "import { f } from './use_lodash'; export const t = f;",
        )
        .unwrap();
        fs::write(
            root.join("src/unrelated.spec.ts"),
            "import dayjs from 'dayjs'; export const d = dayjs;",
        )
        .unwrap();

        git_cmd(&root, &["add", "."]);
        git_cmd(&root, &["commit", "-m", "init"]);

        // 1. Smart package.json dep bump for lodash only -> only use_lodash.spec.ts affected
        fs::write(
            root.join("package.json"),
            r#"{"name":"app","dependencies":{"lodash":"^4.17.21","dayjs":"^1.11.0"}}"#,
        )
        .unwrap();

        let git_args = AffectedArgs {
            base: Some("main".to_string()),
            since: None,
            staged: false,
            files: Vec::new(),
            no_untracked: false,
            format: "json".to_string(),
            sources: false,
            no_cache: true,
            root: Some(root.clone()),
            exec: None,
            fail_fast: false,
            batch_size: None,
            threshold: None,
            no_barrel_expand: false,
            absolute: false,
            ignore_type_imports: false,
            symbol_level: false,
            verbose: false,
            timings: false,
        };
        let prep_dep = prepare_affected(&git_args).unwrap();
        assert_eq!(
            prep_dep.display_tests,
            vec![PathBuf::from("src/use_lodash.spec.ts")]
        );
        assert!(
            prep_dep
                .trigger_reason
                .as_deref()
                .is_some_and(|r| r.contains("lodash"))
        );

        // 2. Global dependency change via --files -> run_all selects all tests
        let global_args = AffectedArgs {
            base: None,
            files: vec![PathBuf::from("package-lock.json")],
            ..git_args
        };
        let prep_global = prepare_affected(&global_args).unwrap();
        assert_eq!(
            prep_global.display_tests,
            vec![
                PathBuf::from("src/unrelated.spec.ts"),
                PathBuf::from("src/use_lodash.spec.ts"),
            ]
        );
        assert!(
            prep_global
                .trigger_reason
                .as_deref()
                .is_some_and(|r| r.contains("Global dependency changed"))
        );
    }

    #[test]
    fn test_doctor_inspect_and_verify_commands() {
        let temp = TempDir::new().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();

        fs::write(
            root.join("src/math.ts"),
            "export const add = (a: number, b: number) => a + b;",
        )
        .unwrap();
        fs::write(
            root.join("src/math.spec.ts"),
            "import { add } from './math'; export const t = add(1, 2);",
        )
        .unwrap();
        fs::write(root.join("src/other.spec.ts"), "export const ok = true;").unwrap();

        // Doctor
        let doctor_args = DoctorArgs {
            root: Some(root.clone()),
            format: "text".to_string(),
            no_cache: true,
            no_barrel_expand: false,
        };
        let doc = evaluate_doctor(&doctor_args).unwrap();
        assert_eq!(doc.total_files, 3);
        assert_eq!(doc.test_files, 2);
        assert_eq!(doc.source_files, 1);
        assert_eq!(doc.cache_status, "missing");

        // Inspect found & missing
        let inspect_found = InspectArgs {
            file: PathBuf::from("src/math.ts"),
            root: Some(root.clone()),
            format: "json".to_string(),
            no_cache: true,
            no_barrel_expand: false,
        };
        let eval_found = evaluate_inspect(&inspect_found).unwrap();
        let inspection = eval_found.inspection.expect("expected math.ts in graph");
        assert_eq!(inspection.path, PathBuf::from("src/math.ts"));
        assert_eq!(
            inspection.reachable_tests,
            vec![PathBuf::from("src/math.spec.ts")]
        );
        assert_eq!(run_inspect(&inspect_found).unwrap(), ExitCode::SUCCESS);

        let inspect_missing = InspectArgs {
            file: PathBuf::from("src/does_not_exist.ts"),
            ..inspect_found
        };
        assert!(
            evaluate_inspect(&inspect_missing)
                .unwrap()
                .inspection
                .is_none()
        );
        assert_eq!(run_inspect(&inspect_missing).unwrap(), ExitCode::FAILURE);

        // Verify requires either --baseline-file or --baseline-cmd
        let verify_missing_baseline = VerifyArgs {
            baseline_file: None,
            baseline_cmd: None,
            base: None,
            since: None,
            staged: false,
            files: vec![PathBuf::from("src/math.ts")],
            no_untracked: false,
            root: Some(root.clone()),
            no_cache: true,
            no_barrel_expand: false,
            ignore_type_imports: false,
            symbol_level: false,
            format: "text".to_string(),
        };
        assert!(evaluate_verify(&verify_missing_baseline).is_err());

        // Verify pass with --baseline-file
        let pass_file = root.join("baseline_pass.txt");
        fs::write(&pass_file, "src/math.spec.ts\n").unwrap();
        let verify_pass = VerifyArgs {
            baseline_file: Some(pass_file),
            ..verify_missing_baseline.clone()
        };
        let pass_report = evaluate_verify(&verify_pass).unwrap();
        assert!(pass_report.passed);
        assert!(pass_report.missed_tests.is_empty());
        assert_eq!(pass_report.total_tests, 2);
        assert_eq!(run_verify(&verify_pass).unwrap(), ExitCode::SUCCESS);

        // Verify fail with --baseline-file when baseline contains unpredicted test
        let fail_file = root.join("baseline_fail.txt");
        fs::write(&fail_file, "src/math.spec.ts\nsrc/other.spec.ts\n").unwrap();
        let verify_fail = VerifyArgs {
            baseline_file: Some(fail_file),
            ..verify_missing_baseline.clone()
        };
        let fail_report = evaluate_verify(&verify_fail).unwrap();
        assert!(!fail_report.passed);
        assert_eq!(
            fail_report.missed_tests,
            vec![PathBuf::from("src/other.spec.ts")]
        );
        assert_eq!(run_verify(&verify_fail).unwrap(), ExitCode::FAILURE);

        // Verify pass with --baseline-cmd
        let verify_cmd = VerifyArgs {
            baseline_cmd: Some("echo src/math.spec.ts".to_string()),
            ..verify_missing_baseline
        };
        let cmd_report = evaluate_verify(&verify_cmd).unwrap();
        assert!(cmd_report.passed);
        assert_eq!(cmd_report.matched_count, 1);
    }

    #[test]
    fn test_cli_parsing_symbol_level_and_barrel_rewrite_check() {
        // `affected --symbol-level`
        let affected_cli =
            Cli::try_parse_from(["scopetest", "affected", "--symbol-level", "--staged"]).unwrap();
        match affected_cli.command {
            Commands::Affected(args) => {
                assert!(args.symbol_level);
                assert!(args.staged);
            }
            _ => panic!("expected Affected command"),
        }

        // `verify --symbol-level`
        let verify_cli = Cli::try_parse_from([
            "scopetest",
            "verify",
            "--baseline-file",
            "baseline.txt",
            "--symbol-level",
        ])
        .unwrap();
        match verify_cli.command {
            Commands::Verify(args) => {
                assert!(args.symbol_level);
            }
            _ => panic!("expected Verify command"),
        }

        // `barrel rewrite` defaults
        let rewrite_default = Cli::try_parse_from(["scopetest", "barrel", "rewrite"]).unwrap();
        match rewrite_default.command {
            Commands::Barrel {
                action:
                    BarrelAction::Rewrite {
                        path,
                        root,
                        write,
                        dry_run,
                        format,
                    },
            } => {
                assert!(path.is_none());
                assert!(root.is_none());
                assert!(!write);
                assert!(!dry_run);
                assert_eq!(format, "text");
            }
            _ => panic!("expected Barrel Rewrite command"),
        }

        // `barrel rewrite` with options
        let rewrite_write = Cli::try_parse_from([
            "scopetest",
            "barrel",
            "rewrite",
            "src/App.tsx",
            "-r",
            "/tmp/project",
            "--write",
            "-f",
            "json",
        ])
        .unwrap();
        match rewrite_write.command {
            Commands::Barrel {
                action:
                    BarrelAction::Rewrite {
                        path,
                        root,
                        write,
                        dry_run,
                        format,
                    },
            } => {
                assert_eq!(path, Some(PathBuf::from("src/App.tsx")));
                assert_eq!(root, Some(PathBuf::from("/tmp/project")));
                assert!(write);
                assert!(!dry_run);
                assert_eq!(format, "json");
            }
            _ => panic!("expected Barrel Rewrite command"),
        }

        // `barrel rewrite --dry-run`
        let rewrite_dry =
            Cli::try_parse_from(["scopetest", "barrel", "rewrite", "--dry-run"]).unwrap();
        match rewrite_dry.command {
            Commands::Barrel {
                action: BarrelAction::Rewrite { write, dry_run, .. },
            } => {
                assert!(!write);
                assert!(dry_run);
            }
            _ => panic!("expected Barrel Rewrite command"),
        }

        // Conflict: `--write` and `--dry-run`
        let err = Cli::try_parse_from(["scopetest", "barrel", "rewrite", "--write", "--dry-run"])
            .err()
            .unwrap();
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);

        // `barrel check` defaults
        let check_default = Cli::try_parse_from(["scopetest", "barrel", "check"]).unwrap();
        match check_default.command {
            Commands::Barrel {
                action:
                    BarrelAction::Check {
                        dir,
                        root,
                        max_fanout,
                        no_cache,
                        format,
                    },
            } => {
                assert!(dir.is_none());
                assert!(root.is_none());
                assert_eq!(max_fanout, 10);
                assert!(!no_cache);
                assert_eq!(format, "text");
            }
            _ => panic!("expected Barrel Check command"),
        }

        // `barrel check` with custom flags
        let check_custom = Cli::try_parse_from([
            "scopetest",
            "barrel",
            "check",
            "-d",
            "src/components",
            "-r",
            "/tmp/project",
            "--max-fanout",
            "5",
            "--no-cache",
            "-f",
            "json",
        ])
        .unwrap();
        match check_custom.command {
            Commands::Barrel {
                action:
                    BarrelAction::Check {
                        dir,
                        root,
                        max_fanout,
                        no_cache,
                        format,
                    },
            } => {
                assert_eq!(dir, Some(PathBuf::from("src/components")));
                assert_eq!(root, Some(PathBuf::from("/tmp/project")));
                assert_eq!(max_fanout, 5);
                assert!(no_cache);
                assert_eq!(format, "json");
            }
            _ => panic!("expected Barrel Check command"),
        }
    }

    #[test]
    fn test_barrel_rewrite_and_check_execution() {
        let temp = TempDir::new().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        fs::create_dir_all(root.join("src/components")).unwrap();

        fs::write(
            root.join("src/components/Button.tsx"),
            "export const Button = () => null;\n",
        )
        .unwrap();
        fs::write(
            root.join("src/components/Input.tsx"),
            "export const Input = () => null;\n",
        )
        .unwrap();
        fs::write(
            root.join("src/components/index.ts"),
            "export { Button } from './Button';\nexport { Input } from './Input';\n",
        )
        .unwrap();
        let app_path = root.join("src/App.tsx");
        let app_original =
            "import { Button, Input } from './components';\nexport const x = [Button, Input];\n";
        fs::write(&app_path, app_original).unwrap();

        // Dry-run rewrite previews changes without modifying disk
        let dry_results = evaluate_barrel_rewrite(&root, None, false).unwrap();
        assert_eq!(dry_results.len(), 1);
        assert_eq!(dry_results[0].file_path, PathBuf::from("src/App.tsx"));
        assert_eq!(fs::read_to_string(&app_path).unwrap(), app_original);

        // Check fails when max_fanout < reexport_count (2 > 1)
        let violations = evaluate_barrel_check(&root, None, 1, true).unwrap();
        assert_eq!(violations.len(), 1);
        assert_eq!(
            violations[0].barrel_path,
            PathBuf::from("src/components/index.ts")
        );
        assert_eq!(violations[0].reexport_count, 2);
        assert_eq!(violations[0].importer_count, 1);

        let check_fail = run_barrel(BarrelAction::Check {
            dir: None,
            root: Some(root.clone()),
            max_fanout: 1,
            no_cache: true,
            format: "json".to_string(),
        })
        .unwrap();
        assert_eq!(check_fail, ExitCode::FAILURE);

        // Check passes when max_fanout >= reexport_count (2 <= 2)
        let check_pass = run_barrel(BarrelAction::Check {
            dir: None,
            root: Some(root.clone()),
            max_fanout: 2,
            no_cache: true,
            format: "text".to_string(),
        })
        .unwrap();
        assert_eq!(check_pass, ExitCode::SUCCESS);

        // Write mode applies rewrites on disk
        let write_results =
            evaluate_barrel_rewrite(&root, Some(Path::new("src/App.tsx")), true).unwrap();
        assert_eq!(write_results.len(), 1);
        let rewritten_on_disk = fs::read_to_string(&app_path).unwrap();
        assert!(rewritten_on_disk.contains("from './components/Button'"));
        assert!(rewritten_on_disk.contains("from './components/Input'"));

        // Second rewrite run finds no remaining barrel imports
        let second_results = evaluate_barrel_rewrite(&root, None, false).unwrap();
        assert!(second_results.is_empty());
    }
}
