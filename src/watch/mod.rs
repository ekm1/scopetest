use std::collections::{BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ignore::WalkBuilder;
use notify::event::{CreateKind, MetadataKind, ModifyKind, RemoveKind};
use notify::{Event, EventKind, PathOp, Watcher};

use crate::affected::{AffectedTestFinder, FindOptions};
use crate::builder::{BuildError, GraphBuilder};
use crate::config::Config;
use crate::git::ChangeSet;
use crate::graph::{DependencyGraph, FileNode};
use crate::invalidation;
use crate::output::OutputFormatter;
use crate::resolver::ResolveOutcome;

const WATCH_IGNORED_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    ".scopetest",
    "dist",
    "build",
    "out",
    "coverage",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".turbo",
    ".cache",
    "target",
];

const LOCKFILE_NAMES: &[&str] = &[
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lock",
    "bun.lockb",
];

const EXEC_SETTLE_WINDOW: Duration = Duration::from_millis(120);

#[derive(Debug, Clone)]
pub struct WatchOptions {
    pub root: PathBuf,
    pub config: Config,
    pub exec: Option<String>,
    pub debounce_ms: u64,
    pub ignore_type_only: bool,
    pub verbose: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchCycleResult {
    pub changed_files: Vec<PathBuf>,
    pub affected_tests: Vec<PathBuf>,
    pub updated_count: usize,
}

/// Returns `true` when `rel_path` (project-root-relative) is a configuration, module
/// resolution, manifest, lockfile, extra resolver config, or global-dependency file that
/// requires reloading/rebuilding or invalidation evaluation in watch mode.
///
/// `extra_config_files` should contain project-root-relative paths (e.g., normalized from
/// `PathResolver::extra_config_files()`).
pub fn is_config_or_invalidation_path(
    rel_path: &Path,
    config: &Config,
    extra_config_files: &[PathBuf],
) -> bool {
    let norm = DependencyGraph::normalize_rel_path(rel_path);
    if norm.as_os_str().is_empty() || norm == Path::new(".") {
        return false;
    }

    if norm == Path::new(".scopetestrc.json") {
        return true;
    }

    if let Some(name) = norm.file_name().and_then(|n| n.to_str())
        && (is_tsconfig_or_jsconfig_filename(name)
            || name == "package.json"
            || name == "pnpm-workspace.yaml"
            || is_lockfile_filename(name))
    {
        return true;
    }

    if config.is_global_dependency(&norm) || config.is_package_global_dependency(&norm) {
        return true;
    }

    extra_config_files
        .iter()
        .any(|extra| DependencyGraph::normalize_rel_path(extra) == norm)
}

/// Returns `true` when `abs_path` is inside `root`, not under ignored directories,
/// and is a supported source, asset, `.snap` snapshot, or config/invalidation file.
pub fn is_watch_relevant_path(root: &Path, config: &Config, abs_path: &Path) -> bool {
    is_watch_relevant_path_with_extras(root, config, &[], abs_path)
}

fn is_watch_relevant_path_with_extras(
    root: &Path,
    config: &Config,
    extra_config_files: &[PathBuf],
    abs_path: &Path,
) -> bool {
    let disk_path = if abs_path.is_absolute() {
        abs_path.to_path_buf()
    } else {
        root.join(abs_path)
    };
    if disk_path.is_dir() {
        return false;
    }

    let Some(rel) = strip_root(root, abs_path) else {
        return false;
    };

    if has_watch_ignored_component(&rel) {
        return false;
    }

    if config.should_ignore(&rel) {
        return false;
    }

    config.is_supported_extension(&rel)
        || config.is_asset_extension(&rel)
        || is_snapshot_extension(&rel)
        || is_config_or_invalidation_path(&rel, config, extra_config_files)
}

/// Filters and normalizes a batch of changed paths, incrementally updates the in-memory graph,
/// and computes the affected tests for this watch cycle.
pub fn process_watch_batch(
    root: &Path,
    builder: &GraphBuilder,
    graph: &mut DependencyGraph,
    changed_abs_paths: &[PathBuf],
    ignore_type_only: bool,
) -> Result<WatchCycleResult, BuildError> {
    builder.resolver().clear_cache();

    let config = builder.config();
    let extra_configs =
        normalized_extra_config_files(root, builder.resolver().extra_config_files());
    let changed_files = normalize_relevant_paths(root, config, &extra_configs, changed_abs_paths);

    if changed_files.is_empty() {
        return Ok(WatchCycleResult::default());
    }

    process_incremental_watch_update(root, builder, graph, changed_files, ignore_type_only, false)
}

/// Processes a watch batch, reloading `.scopetestrc.json`, rebuilding the `GraphBuilder`
/// and `DependencyGraph`, and evaluating invalidation rules whenever a config, tsconfig,
/// manifest, lockfile, or global-dependency file changes.
///
/// For normal file edits, uses the fast path `builder.update_paths`. When `needs_full_scan`
/// is `true` (e.g., after a directory creation/rename/removal or a watcher rescan notice),
/// falls back to `builder.update_incremental`.
pub fn process_watch_batch_with_reload(
    root: &Path,
    config: &mut Config,
    builder: &mut GraphBuilder,
    graph: &mut DependencyGraph,
    changed_abs_paths: &[PathBuf],
    ignore_type_only: bool,
    needs_full_scan: bool,
) -> Result<WatchCycleResult, BuildError> {
    builder.resolver().clear_cache();

    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let extra_configs =
        normalized_extra_config_files(root, builder.resolver().extra_config_files());
    let changed_files = normalize_relevant_paths(root, config, &extra_configs, changed_abs_paths);

    if changed_files.is_empty() && !needs_full_scan {
        return Ok(WatchCycleResult::default());
    }

    let triggers_reload = changed_files
        .iter()
        .any(|rel| is_config_or_invalidation_path(rel, config, &extra_configs));

    if !triggers_reload {
        return process_incremental_watch_update(
            root,
            builder,
            graph,
            changed_files,
            ignore_type_only,
            needs_full_scan,
        );
    }

    // Reload .scopetestrc.json when changed or present, falling back to the existing config
    // if the edited file is temporarily invalid JSON mid-save.
    let scopetestrc_changed = changed_files
        .iter()
        .any(|rel| rel == Path::new(".scopetestrc.json"));
    if scopetestrc_changed || canonical_root.join(".scopetestrc.json").is_file() {
        match Config::load(&canonical_root) {
            Ok(loaded) => *config = loaded,
            Err(err) => {
                eprintln!(
                    "[watch] Warning: failed to reload .scopetestrc.json ({err}); keeping existing config"
                );
            }
        }
    }

    let new_builder = GraphBuilder::new(canonical_root.clone(), config.clone());
    new_builder.resolver().clear_cache();
    let new_graph = new_builder.build()?;
    let updated_count = new_graph.file_count();
    *builder = new_builder;
    *graph = new_graph;

    let changes = build_change_set(root, &canonical_root, &changed_files);
    let mut inv = invalidation::evaluate_invalidation(
        &canonical_root,
        config,
        graph,
        builder.resolver().as_ref(),
        None,
        &changes,
        None,
    );

    // Ensure resolution/config files not matched by default global/package-global patterns
    // (e.g. pnpm-workspace.yaml, jsconfig*.json, extended ancestor tsconfigs, or
    // .scopetestrc.json when omitted from globalDependencies) still invalidate safely.
    if !inv.run_all && inv.extra_affected_files.is_empty() && inv.affected_packages.is_empty() {
        let updated_extra_configs =
            normalized_extra_config_files(root, builder.resolver().extra_config_files());
        let has_global_resolution_change = changed_files.iter().any(|rel| {
            rel == Path::new(".scopetestrc.json")
                || rel
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| {
                        name == "pnpm-workspace.yaml"
                            || is_tsconfig_or_jsconfig_filename(name)
                            || is_lockfile_filename(name)
                    })
                || extra_configs
                    .iter()
                    .chain(updated_extra_configs.iter())
                    .any(|extra| DependencyGraph::normalize_rel_path(extra) == *rel)
        });
        if has_global_resolution_change {
            inv.run_all = true;
            inv.reason = Some("Configuration or module resolution file changed".to_string());
        }
    }

    let effective_ignore_type_only = ignore_type_only || config.ignore_type_imports;
    let finder = AffectedTestFinder::new(graph);
    let result = finder.find_affected_with_options(
        &changes,
        &FindOptions {
            ignore_type_only: effective_ignore_type_only,
            extra_affected_files: inv.extra_affected_files,
            trigger_reason: inv.reason,
            run_all: inv.run_all,
            ..Default::default()
        },
    );

    Ok(WatchCycleResult {
        changed_files,
        affected_tests: result.tests,
        updated_count,
    })
}

fn process_incremental_watch_update(
    root: &Path,
    builder: &GraphBuilder,
    graph: &mut DependencyGraph,
    changed_files: Vec<PathBuf>,
    ignore_type_only: bool,
    needs_full_scan: bool,
) -> Result<WatchCycleResult, BuildError> {
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());

    let had_new_files = needs_full_scan
        || changed_files.iter().any(|rel| {
            !graph.contains_file(rel)
                && (canonical_root.join(rel).is_file() || root.join(rel).is_file())
        });

    let (mut changed_files, mut update, changes) = if needs_full_scan {
        let before_paths: HashSet<PathBuf> = graph
            .get_all_paths()
            .into_iter()
            .map(|p| DependencyGraph::normalize_rel_path(&p))
            .collect();
        let stale_before: Vec<PathBuf> = graph
            .get_stale_files(&canonical_root)
            .into_iter()
            .map(|p| DependencyGraph::normalize_rel_path(&p))
            .collect();

        let update = builder.update_incremental(graph)?;

        let after_paths: HashSet<PathBuf> = graph
            .get_all_paths()
            .into_iter()
            .map(|p| DependencyGraph::normalize_rel_path(&p))
            .collect();

        let mut merged_changed: BTreeSet<PathBuf> = changed_files.into_iter().collect();
        for p in stale_before {
            merged_changed.insert(p);
        }
        for p in after_paths.difference(&before_paths) {
            merged_changed.insert(p.clone());
        }
        for p in before_paths.difference(&after_paths) {
            merged_changed.insert(p.clone());
        }

        let merged_vec: Vec<PathBuf> = merged_changed.into_iter().collect();
        let changes = build_change_set(root, &canonical_root, &merged_vec);
        (merged_vec, update, changes)
    } else {
        let update = builder.update_paths(graph, &changed_files)?;
        let changes = build_change_set(root, &canonical_root, &changed_files);
        (changed_files, update, changes)
    };

    // If new files were created, re-parse any existing importers whose previously unresolved
    // imports now resolve (after clearing oxc_resolver's negative cache).
    if had_new_files && !graph.unresolved_imports().is_empty() {
        let retry_importers = find_now_resolvable_importers(&canonical_root, builder, graph);
        if !retry_importers.is_empty() {
            mark_files_stale_for_reparse(graph, &retry_importers);
            let retry_update = builder.update_paths(graph, &retry_importers)?;
            update.updated_count += retry_update.updated_count;
            update
                .deleted_dependents
                .extend(retry_update.deleted_dependents);
        }
    }

    if changed_files.is_empty() && update.deleted_dependents.is_empty() {
        return Ok(WatchCycleResult::default());
    }

    changed_files.sort();
    changed_files.dedup();

    let inv = invalidation::evaluate_invalidation(
        &canonical_root,
        builder.config(),
        graph,
        builder.resolver().as_ref(),
        None,
        &changes,
        None,
    );

    let mut extra_affected_files = update.deleted_dependents;
    extra_affected_files.extend(inv.extra_affected_files);

    let finder = AffectedTestFinder::new(graph);
    let result = finder.find_affected_with_options(
        &changes,
        &FindOptions {
            ignore_type_only,
            extra_affected_files,
            trigger_reason: inv.reason,
            run_all: inv.run_all,
            ..Default::default()
        },
    );

    Ok(WatchCycleResult {
        changed_files,
        affected_tests: result.tests,
        updated_count: update.updated_count,
    })
}

/// Runs the interactive watch loop, maintaining the dependency graph in memory and either
/// executing `options.exec` on affected tests or printing affected test paths to stdout.
pub fn run_watch(options: WatchOptions) -> anyhow::Result<()> {
    let root = std::fs::canonicalize(&options.root).unwrap_or_else(|_| options.root.clone());
    let mut config = options.config;
    let mut builder = GraphBuilder::new(root.clone(), config.clone());
    let mut graph = builder.build()?;
    let mut extra_configs =
        normalized_extra_config_files(&root, builder.resolver().extra_config_files());

    let test_count = graph.get_test_files().len();
    eprintln!(
        "Watching {} ({} files, {} tests)...",
        root.display(),
        graph.file_count(),
        test_count
    );

    let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
    let mut watcher = notify::recommended_watcher(tx)?;
    watch_non_ignored_dirs(&mut watcher, &root, &root, &config)?;

    let debounce = Duration::from_millis(options.debounce_ms);
    let max_debounce_window = debounce.saturating_mul(10).max(Duration::from_secs(2));

    while let Ok(first_event) = rx.recv() {
        let mut pending_paths = Vec::new();
        let mut needs_full_scan = false;
        collect_watch_event(
            &root,
            &config,
            &extra_configs,
            &mut watcher,
            first_event,
            &mut pending_paths,
            &mut needs_full_scan,
        );

        if pending_paths.is_empty() && !needs_full_scan {
            continue;
        }

        if debounce.is_zero() {
            while let Ok(ev) = rx.try_recv() {
                collect_watch_event(
                    &root,
                    &config,
                    &extra_configs,
                    &mut watcher,
                    ev,
                    &mut pending_paths,
                    &mut needs_full_scan,
                );
            }
        } else {
            let batch_start = Instant::now();
            let mut deadline = batch_start + debounce;
            let hard_deadline = batch_start + max_debounce_window;

            loop {
                let now = Instant::now();
                let effective_deadline = deadline.min(hard_deadline);
                let Some(remaining) = effective_deadline.checked_duration_since(now) else {
                    break;
                };

                match rx.recv_timeout(remaining) {
                    Ok(ev) => {
                        let prev_len = pending_paths.len();
                        let prev_full_scan = needs_full_scan;
                        collect_watch_event(
                            &root,
                            &config,
                            &extra_configs,
                            &mut watcher,
                            ev,
                            &mut pending_paths,
                            &mut needs_full_scan,
                        );
                        if pending_paths.len() > prev_len || (!prev_full_scan && needs_full_scan) {
                            deadline = Instant::now() + debounce;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => {
                        break;
                    }
                }
            }
        }

        let prev_config_fingerprint = config.fingerprint();
        let cycle_start = Instant::now();
        match process_watch_batch_with_reload(
            &root,
            &mut config,
            &mut builder,
            &mut graph,
            &pending_paths,
            options.ignore_type_only,
            needs_full_scan,
        ) {
            Ok(cycle) => {
                extra_configs =
                    normalized_extra_config_files(&root, builder.resolver().extra_config_files());
                if config.fingerprint() != prev_config_fingerprint
                    && let Err(err) = watch_non_ignored_dirs(&mut watcher, &root, &root, &config)
                {
                    eprintln!("[watch] Warning: failed to refresh watched directories: {err}");
                }

                if cycle.changed_files.is_empty() && cycle.affected_tests.is_empty() {
                    continue;
                }

                if options.verbose {
                    eprintln!(
                        "[watch] {} changed, {} graph node(s) updated, {} affected test(s) in {:.2?}",
                        cycle.changed_files.len(),
                        cycle.updated_count,
                        cycle.affected_tests.len(),
                        cycle_start.elapsed()
                    );
                }

                if cycle.affected_tests.is_empty() {
                    eprintln!(
                        "[watch] No affected tests ({} file(s) changed, {:.2?})",
                        cycle.changed_files.len(),
                        cycle_start.elapsed()
                    );
                    continue;
                }

                if let Some(ref cmd_template) = options.exec {
                    let cmd_str = build_exec_command(cmd_template, &cycle.affected_tests);
                    eprintln!(
                        "[watch] Running {} affected test(s) ({:.2?})...",
                        cycle.affected_tests.len(),
                        cycle_start.elapsed()
                    );
                    match run_shell_command(&cmd_str, &root) {
                        Ok(status) if status.success() => {
                            eprintln!("[watch] Tests passed.");
                        }
                        Ok(status) => match status.code() {
                            Some(code) => {
                                eprintln!("[watch] Tests failed (exit code {code}).");
                            }
                            None => {
                                eprintln!("[watch] Tests terminated by signal.");
                            }
                        },
                        Err(err) => {
                            eprintln!("[watch] Failed to execute command: {err}");
                        }
                    }

                    if !drain_post_exec_events(
                        &rx,
                        &root,
                        &config,
                        &mut watcher,
                        &mut graph,
                        EXEC_SETTLE_WINDOW,
                    ) {
                        break;
                    }
                } else {
                    let formatted = OutputFormatter::format_paths(&cycle.affected_tests);
                    if !formatted.is_empty() {
                        println!("{formatted}");
                    }
                }
            }
            Err(err) => {
                eprintln!("[watch] Incremental update failed: {err}");
            }
        }
    }

    Ok(())
}

fn collect_watchable_dirs(root: &Path, start_dir: &Path, config: &Config) -> Vec<PathBuf> {
    if !start_dir.is_dir() {
        return Vec::new();
    }

    let walk_root = root.to_path_buf();
    let filter_config = config.clone();
    let mut dirs = Vec::new();

    let walker = WalkBuilder::new(start_dir)
        .hidden(false)
        .git_ignore(true)
        .filter_entry(move |entry| {
            if !entry.file_type().is_some_and(|ft| ft.is_dir()) {
                return false;
            }
            if entry.depth() == 0 && entry.path() == walk_root {
                return true;
            }
            should_watch_dir(&walk_root, &filter_config, entry.path())
        })
        .build();

    for entry in walker.flatten() {
        let path = entry.path();
        if path.is_dir() {
            dirs.push(path.to_path_buf());
        }
    }

    dirs
}

fn watch_non_ignored_dirs(
    watcher: &mut impl Watcher,
    root: &Path,
    start_dir: &Path,
    config: &Config,
) -> notify::Result<usize> {
    let dirs = collect_watchable_dirs(root, start_dir, config);
    if dirs.is_empty() {
        return Ok(0);
    }

    let mut pending: Vec<PathOp> = dirs.into_iter().map(PathOp::watch_non_recursive).collect();
    let mut watched_count = 0usize;

    while !pending.is_empty() {
        let total = pending.len();
        match watcher.update_paths(pending) {
            Ok(()) => {
                watched_count += total;
                break;
            }
            Err(err) => {
                let remaining_len = err.remaining.len();
                let failed_is_root = err.origin.as_ref().is_some_and(|op| op.as_path() == root);
                if failed_is_root || err.origin.is_none() {
                    return Err(err.source);
                }
                let applied = total.saturating_sub(remaining_len + 1);
                watched_count += applied;
                if matches!(err.source.kind, notify::ErrorKind::MaxFilesWatch) {
                    return Err(err.source);
                }
                if let Some(origin) = err.origin {
                    eprintln!(
                        "[watch] Warning: failed to watch directory {}: {}",
                        origin.as_path().display(),
                        err.source
                    );
                }
                pending = err.remaining;
            }
        }
    }

    Ok(watched_count)
}

fn should_watch_dir(root: &Path, config: &Config, dir: &Path) -> bool {
    let Some(rel) = strip_root(root, dir) else {
        return dir == root;
    };

    if has_watch_ignored_component(&rel) {
        return false;
    }

    if config.should_ignore(&rel) {
        return false;
    }

    if config.should_ignore(&rel.join("__scopetest_dir_probe__")) {
        return false;
    }

    true
}

fn drain_post_exec_events(
    rx: &mpsc::Receiver<notify::Result<Event>>,
    root: &Path,
    config: &Config,
    watcher: &mut impl Watcher,
    graph: &mut DependencyGraph,
    settle_window: Duration,
) -> bool {
    let mut drained_any = false;

    let mut handle_drained = |ev_res: notify::Result<Event>| match ev_res {
        Ok(event) => {
            drained_any = true;
            for path in event.paths {
                if path.is_dir() && should_watch_dir(root, config, &path) {
                    let _ = watch_non_ignored_dirs(watcher, root, &path, config);
                }
            }
        }
        Err(err) => {
            eprintln!("[watch] File watcher error: {err}");
        }
    };

    if !settle_window.is_zero() {
        let deadline = Instant::now() + settle_window;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(remaining) {
                Ok(ev) => handle_drained(ev),
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => return false,
            }
        }
    }

    loop {
        match rx.try_recv() {
            Ok(ev) => handle_drained(ev),
            Err(mpsc::TryRecvError::Empty) => break,
            Err(mpsc::TryRecvError::Disconnected) => return false,
        }
    }

    if drained_any {
        let _ = graph.refresh_and_get_stale_files(root);
    }

    true
}

fn collect_watch_event(
    root: &Path,
    config: &Config,
    extra_config_files: &[PathBuf],
    watcher: &mut impl Watcher,
    event_result: notify::Result<Event>,
    out_paths: &mut Vec<PathBuf>,
    needs_full_scan: &mut bool,
) {
    let event = match event_result {
        Ok(event) => event,
        Err(err) => {
            eprintln!("[watch] File watcher error: {err}");
            return;
        }
    };

    if event.need_rescan() {
        *needs_full_scan = true;
        if let Err(err) = watch_non_ignored_dirs(watcher, root, root, config) {
            eprintln!("[watch] Warning: failed to refresh watches after rescan: {err}");
        }
    }

    if !is_mutating_event_kind(event.kind) {
        return;
    }

    let is_folder_or_rename_event = matches!(
        event.kind,
        EventKind::Create(CreateKind::Folder)
            | EventKind::Remove(RemoveKind::Folder)
            | EventKind::Modify(ModifyKind::Name(_))
    );

    for path in event.paths {
        let Some(rel) = strip_root(root, &path) else {
            continue;
        };

        if has_watch_ignored_component(&rel) || config.should_ignore(&rel) {
            continue;
        }

        if path.is_dir() {
            *needs_full_scan = true;
            if should_watch_dir(root, config, &path)
                && let Err(err) = watch_non_ignored_dirs(watcher, root, &path, config)
            {
                eprintln!(
                    "[watch] Warning: failed to watch new directory {}: {err}",
                    path.display()
                );
            }
            continue;
        }

        if is_folder_or_rename_event {
            *needs_full_scan = true;
            if matches!(event.kind, EventKind::Remove(RemoveKind::Folder)) {
                let _ = watcher.unwatch(&path);
            }
        }

        if is_watch_relevant_path_with_extras(root, config, extra_config_files, &path) {
            out_paths.push(path);
        }
    }
}

fn normalize_relevant_paths(
    root: &Path,
    config: &Config,
    extra_config_files: &[PathBuf],
    changed_abs_paths: &[PathBuf],
) -> Vec<PathBuf> {
    let mut normalized_changed = BTreeSet::new();

    for path in changed_abs_paths {
        if !is_watch_relevant_path_with_extras(root, config, extra_config_files, path) {
            continue;
        }
        if let Some(rel) = strip_root(root, path) {
            normalized_changed.insert(rel);
        }
    }

    normalized_changed.into_iter().collect()
}

fn normalized_extra_config_files(root: &Path, extra_config_files: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = BTreeSet::new();
    for path in extra_config_files {
        if let Some(rel) = strip_root(root, path) {
            out.insert(rel);
        }
    }
    out.into_iter().collect()
}

fn build_change_set(root: &Path, canonical_root: &Path, changed_files: &[PathBuf]) -> ChangeSet {
    let mut changes = ChangeSet::default();
    for rel in changed_files {
        if canonical_root.join(rel).exists() || root.join(rel).exists() {
            changes.modified.push(rel.clone());
        } else {
            changes.deleted.push(rel.clone());
        }
    }
    changes
}

fn find_now_resolvable_importers(
    canonical_root: &Path,
    builder: &GraphBuilder,
    graph: &DependencyGraph,
) -> Vec<PathBuf> {
    let mut importers = Vec::new();
    for (importer_rel, specifiers) in graph.unresolved_imports() {
        let abs_importer = canonical_root.join(importer_rel);
        if !abs_importer.is_file() {
            continue;
        }
        let any_now_resolved = specifiers.iter().any(|spec| {
            matches!(
                builder.registry().resolve_import(&abs_importer, spec),
                ResolveOutcome::Internal(_)
            )
        });
        if any_now_resolved {
            importers.push(importer_rel.clone());
        }
    }
    importers.sort();
    importers.dedup();
    importers
}

fn mark_files_stale_for_reparse(graph: &mut DependencyGraph, rel_paths: &[PathBuf]) {
    for rel in rel_paths {
        if let Some(id) = graph.get_file_id(rel)
            && let Some(existing) = graph.get_file_node(id).cloned()
        {
            let stale_node = FileNode::with_metadata(
                existing.path,
                existing.is_test,
                existing.kind,
                0,
                0,
                0,
                [0; 32],
            );
            graph.update_file_node(stale_node);
        }
    }
}

fn is_mutating_event_kind(kind: EventKind) -> bool {
    match kind {
        EventKind::Access(_)
        | EventKind::Other
        | EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime)) => false,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) | EventKind::Any => true,
    }
}

fn is_tsconfig_or_jsconfig_filename(name: &str) -> bool {
    name == "tsconfig.json"
        || name == "jsconfig.json"
        || (name.starts_with("tsconfig.") && name.ends_with(".json"))
        || (name.starts_with("jsconfig.") && name.ends_with(".json"))
}

fn is_lockfile_filename(name: &str) -> bool {
    LOCKFILE_NAMES.contains(&name)
}

fn has_watch_ignored_component(rel: &Path) -> bool {
    rel.components().any(|c| {
        matches!(
            c,
            Component::Normal(name)
                if name.to_str().is_some_and(|s| WATCH_IGNORED_DIRS.contains(&s))
        )
    })
}

fn is_snapshot_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("snap"))
}

fn strip_root(root: &Path, path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        let norm = DependencyGraph::normalize_rel_path(path);
        return sanitize_relative_path(norm);
    }

    if let Ok(rel) = path.strip_prefix(root) {
        return sanitize_relative_path(DependencyGraph::normalize_rel_path(rel));
    }

    let canon_root = canonicalize_with_existing_ancestor(root);
    if let Ok(rel) = path.strip_prefix(&canon_root) {
        return sanitize_relative_path(DependencyGraph::normalize_rel_path(rel));
    }

    let canon_path = canonicalize_with_existing_ancestor(path);
    if let Ok(rel) = canon_path.strip_prefix(&canon_root) {
        return sanitize_relative_path(DependencyGraph::normalize_rel_path(rel));
    }

    None
}

fn sanitize_relative_path(norm: PathBuf) -> Option<PathBuf> {
    if norm.as_os_str().is_empty()
        || norm == Path::new(".")
        || norm.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        None
    } else {
        Some(norm)
    }
}

fn canonicalize_with_existing_ancestor(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }

    let mut tail = Vec::new();
    let mut current = path;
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
            return out;
        }
        current = parent;
    }

    path.to_path_buf()
}

fn build_exec_command(template: &str, tests: &[PathBuf]) -> String {
    let quoted = OutputFormatter::format_paths_quoted(tests);
    if template.contains("{}") {
        template.replace("{}", &quoted)
    } else {
        format!("{template} {quoted}")
    }
}

fn run_shell_command(cmd_str: &str, root: &Path) -> std::io::Result<ExitStatus> {
    #[cfg(windows)]
    {
        Command::new("cmd")
            .args(["/C", cmd_str])
            .current_dir(root)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
    }
    #[cfg(not(windows))]
    {
        Command::new("sh")
            .args(["-c", cmd_str])
            .current_dir(root)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_is_watch_relevant_path_filters_ignored_and_accepts_sources_assets_snaps() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        let mut config = Config::default();
        config.ignore_patterns.push("**/generated/**".to_string());
        config.compile().unwrap();

        // Hardcoded ignored directories
        assert!(!is_watch_relevant_path(
            root,
            &config,
            &root.join(".git/index.ts")
        ));
        assert!(!is_watch_relevant_path(
            root,
            &config,
            &root.join("node_modules/pkg/index.js")
        ));
        assert!(!is_watch_relevant_path(
            root,
            &config,
            &root.join(".scopetest/graph.json")
        ));
        assert!(!is_watch_relevant_path(
            root,
            &config,
            &root.join("dist/bundle.js")
        ));
        assert!(!is_watch_relevant_path(
            root,
            &config,
            &root.join("build/output.ts")
        ));
        assert!(!is_watch_relevant_path(
            root,
            &config,
            &root.join("coverage/report.js")
        ));
        assert!(!is_watch_relevant_path(
            root,
            &config,
            &root.join(".next/cache/app.js")
        ));
        assert!(!is_watch_relevant_path(
            root,
            &config,
            &root.join("target/debug/out.js")
        ));

        // Config ignore patterns
        assert!(!is_watch_relevant_path(
            root,
            &config,
            &root.join("src/generated/schema.ts")
        ));

        // Unsupported extensions & outside-root paths
        assert!(!is_watch_relevant_path(
            root,
            &config,
            &root.join("README.md")
        ));
        assert!(!is_watch_relevant_path(
            root,
            &config,
            &root.join("src/app.ts.swp")
        ));
        assert!(!is_watch_relevant_path(
            root,
            &config,
            Path::new("/completely/outside/project/file.ts")
        ));

        // Directories should not be treated as relevant files
        fs::create_dir_all(root.join("src")).unwrap();
        assert!(!is_watch_relevant_path(root, &config, &root.join("src")));

        // Supported source extensions, asset extensions, and .snap files
        assert!(is_watch_relevant_path(
            root,
            &config,
            &root.join("src/utils.ts")
        ));
        assert!(is_watch_relevant_path(
            root,
            &config,
            &root.join("src/Button.tsx")
        ));
        assert!(is_watch_relevant_path(
            root,
            &config,
            &root.join("src/styles.css")
        ));
        assert!(is_watch_relevant_path(
            root,
            &config,
            &root.join("src/schema.graphql")
        ));
        assert!(is_watch_relevant_path(
            root,
            &config,
            &root.join("src/__snapshots__/Button.spec.tsx.snap")
        ));
    }

    #[test]
    fn test_is_watch_relevant_and_config_or_invalidation_paths() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let config = Config::default();

        for rel in [
            ".scopetestrc.json",
            "tsconfig.json",
            "tsconfig.base.json",
            "packages/app/tsconfig.spec.json",
            "jsconfig.json",
            "packages/app/jsconfig.build.json",
            "package.json",
            "packages/app/package.json",
            "pnpm-workspace.yaml",
            "package-lock.json",
            "yarn.lock",
            "pnpm-lock.yaml",
            "bun.lock",
            "bun.lockb",
            "vite.config.ts",
            "vitest.config.mts",
            "packages/app/jest.config.js",
        ] {
            assert!(
                is_watch_relevant_path(root, &config, &root.join(rel)),
                "expected {rel} to be watch-relevant"
            );
            assert!(
                is_config_or_invalidation_path(Path::new(rel), &config, &[]),
                "expected {rel} to trigger config/invalidation reload"
            );
        }

        // Extra resolver config files (e.g. custom extended base tsconfig)
        let extras = vec![PathBuf::from("configs/base-compiler.jsonc")];
        assert!(is_config_or_invalidation_path(
            Path::new("configs/base-compiler.jsonc"),
            &config,
            &extras
        ));
        assert!(is_watch_relevant_path_with_extras(
            root,
            &config,
            &extras,
            &root.join("configs/base-compiler.jsonc")
        ));

        // Ignored directories remain filtered even for manifest/config files
        for ignored in [
            "node_modules/pkg/package.json",
            "dist/tsconfig.json",
            ".next/package.json",
            "target/package-lock.json",
        ] {
            assert!(
                !is_watch_relevant_path(root, &config, &root.join(ignored)),
                "expected {ignored} to be ignored"
            );
        }
    }

    #[test]
    fn test_process_watch_batch_incremental_edit_and_ignore_type_only() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();

        fs::write(
            src.join("math.ts"),
            "export type Num = number;\nexport const add = (a: number, b: number) => a + b;\n",
        )
        .unwrap();
        fs::write(
            src.join("math.spec.ts"),
            "import { add } from './math';\nconsole.log(add(1, 2));\n",
        )
        .unwrap();
        fs::write(
            src.join("types.spec.ts"),
            "import type { Num } from './math';\nexport const x: Num = 1;\n",
        )
        .unwrap();
        fs::write(
            src.join("unrelated.spec.ts"),
            "export const unrelated = true;\n",
        )
        .unwrap();

        let config = Config::default();
        let builder = GraphBuilder::new(root.to_path_buf(), config);
        let mut graph = builder.build().unwrap();
        assert_eq!(graph.file_count(), 4);

        // Edit src/math.ts with a different file length so mtime+size check triggers deterministically
        // without any sleep.
        fs::write(
            src.join("math.ts"),
            "export type Num = number;\nexport const add = (a: number, b: number) => a + b + 1000;\n",
        )
        .unwrap();

        let batch = vec![
            root.join(".git/index"),
            src.join("math.ts"),
            src.join("math.ts"), // duplicate should be deduped
            root.join("README.md"),
        ];

        let start = Instant::now();
        let cycle = process_watch_batch(root, &builder, &mut graph, &batch, false).unwrap();
        let elapsed = start.elapsed();

        assert_eq!(cycle.changed_files, vec![PathBuf::from("src/math.ts")]);
        assert_eq!(cycle.updated_count, 1);
        assert_eq!(
            cycle.affected_tests,
            vec![
                PathBuf::from("src/math.spec.ts"),
                PathBuf::from("src/types.spec.ts"),
            ]
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "incremental watch batch took unexpectedly long: {elapsed:?}"
        );

        // Verify ignore_type_only excludes type-only dependents.
        fs::write(
            src.join("math.ts"),
            "export type Num = number;\nexport const add = (a: number, b: number) => a + b + 200000;\n",
        )
        .unwrap();
        let type_filtered =
            process_watch_batch(root, &builder, &mut graph, &[src.join("math.ts")], true).unwrap();
        assert_eq!(
            type_filtered.affected_tests,
            vec![PathBuf::from("src/math.spec.ts")]
        );
    }

    #[test]
    fn test_process_watch_batch_deleted_file_and_irrelevant_batch() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();

        fs::write(src.join("helper.ts"), "export const h = 1;\n").unwrap();
        fs::write(
            src.join("helper.spec.ts"),
            "import { h } from './helper';\nconsole.log(h);\n",
        )
        .unwrap();

        let builder = GraphBuilder::new(root.to_path_buf(), Config::default());
        let mut graph = builder.build().unwrap();

        // Batch containing only ignored paths should be a no-op.
        let noop = process_watch_batch(
            root,
            &builder,
            &mut graph,
            &[
                root.join("node_modules/a/index.js"),
                root.join("dist/out.js"),
            ],
            false,
        )
        .unwrap();
        assert_eq!(noop, WatchCycleResult::default());

        // Delete src/helper.ts and process the removal event.
        fs::remove_file(src.join("helper.ts")).unwrap();
        let cycle =
            process_watch_batch(root, &builder, &mut graph, &[src.join("helper.ts")], false)
                .unwrap();

        assert_eq!(cycle.changed_files, vec![PathBuf::from("src/helper.ts")]);
        // 1 deleted file (`src/helper.ts`) + 1 re-parsed direct dependent (`src/helper.spec.ts`).
        assert_eq!(cycle.updated_count, 2);
        assert_eq!(
            cycle.affected_tests,
            vec![PathBuf::from("src/helper.spec.ts")]
        );
    }

    #[test]
    fn test_process_watch_batch_clears_negative_resolver_cache_for_new_file() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();

        // Importer references ./greeter before src/greeter.ts exists so oxc_resolver caches a miss.
        fs::write(
            src.join("consumer.spec.ts"),
            "import { greet } from './greeter';\nconsole.log(greet());\n",
        )
        .unwrap();

        let builder = GraphBuilder::new(root.to_path_buf(), Config::default());
        let mut graph = builder.build().unwrap();

        assert_eq!(
            graph.get_unresolved_imports(Path::new("src/consumer.spec.ts")),
            &["./greeter".to_string()]
        );
        assert!(matches!(
            builder
                .resolver()
                .resolve_outcome(&src.join("consumer.spec.ts"), "./greeter"),
            ResolveOutcome::Unresolved(_)
        ));

        // Now create src/greeter.ts and run a watch batch.
        fs::write(src.join("greeter.ts"), "export const greet = () => 'hi';\n").unwrap();

        let cycle =
            process_watch_batch(root, &builder, &mut graph, &[src.join("greeter.ts")], false)
                .unwrap();

        assert_eq!(cycle.changed_files, vec![PathBuf::from("src/greeter.ts")]);
        assert_eq!(
            cycle.affected_tests,
            vec![PathBuf::from("src/consumer.spec.ts")]
        );
        assert!(
            graph
                .get_unresolved_imports(Path::new("src/consumer.spec.ts"))
                .is_empty()
        );
        let consumer_id = graph
            .get_file_id(Path::new("src/consumer.spec.ts"))
            .unwrap();
        let greeter_id = graph.get_file_id(Path::new("src/greeter.ts")).unwrap();
        assert!(graph.get_dependencies(consumer_id).contains(&greeter_id));
    }

    #[test]
    fn test_process_watch_batch_with_reload_tsconfig_vite_and_scopetestrc() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();

        fs::write(root.join("tsconfig.json"), r#"{"compilerOptions": {}}"#).unwrap();
        fs::write(root.join("vite.config.ts"), "export default {};\n").unwrap();
        fs::write(src.join("a.ts"), "export const a = 1;\n").unwrap();
        fs::write(
            src.join("a.spec.ts"),
            "import { a } from './a';\nconsole.log(a);\n",
        )
        .unwrap();
        fs::write(src.join("b.spec.ts"), "export const b = 2;\n").unwrap();
        fs::write(src.join("extra.custom.ts"), "export const extra = 3;\n").unwrap();

        let mut config = Config::default();
        let mut builder = GraphBuilder::new(root.to_path_buf(), config.clone());
        let mut graph = builder.build().unwrap();

        // 1. Editing tsconfig.json triggers global invalidation and rebuilds resolver aliases.
        fs::write(
            root.join("tsconfig.json"),
            r#"{"compilerOptions": {"baseUrl": ".", "paths": {"@lib/*": ["src/*"]}}}"#,
        )
        .unwrap();
        let tsconfig_cycle = process_watch_batch_with_reload(
            root,
            &mut config,
            &mut builder,
            &mut graph,
            &[root.join("tsconfig.json")],
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            tsconfig_cycle.changed_files,
            vec![PathBuf::from("tsconfig.json")]
        );
        assert_eq!(
            tsconfig_cycle.affected_tests,
            vec![
                PathBuf::from("src/a.spec.ts"),
                PathBuf::from("src/b.spec.ts")
            ]
        );
        assert_eq!(
            builder
                .resolver()
                .resolve_outcome(&src.join("b.spec.ts"), "@lib/a"),
            ResolveOutcome::Internal(PathBuf::from("src/a.ts"))
        );

        // 2. Editing vite.config.ts triggers global invalidation.
        fs::write(
            root.join("vite.config.ts"),
            "export default { define: { __DEV__: true } };\n",
        )
        .unwrap();
        let vite_cycle = process_watch_batch_with_reload(
            root,
            &mut config,
            &mut builder,
            &mut graph,
            &[root.join("vite.config.ts")],
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            vite_cycle.affected_tests,
            vec![
                PathBuf::from("src/a.spec.ts"),
                PathBuf::from("src/b.spec.ts")
            ]
        );

        // 3. Creating/editing .scopetestrc.json reloads config and picks up new test patterns.
        fs::write(
            root.join(".scopetestrc.json"),
            r#"{"testPatterns": ["**/*.spec.ts", "**/*.custom.ts"]}"#,
        )
        .unwrap();
        let rc_cycle = process_watch_batch_with_reload(
            root,
            &mut config,
            &mut builder,
            &mut graph,
            &[root.join(".scopetestrc.json")],
            false,
            false,
        )
        .unwrap();
        assert!(config.is_test_file(Path::new("src/extra.custom.ts")));
        assert_eq!(
            rc_cycle.affected_tests,
            vec![
                PathBuf::from("src/a.spec.ts"),
                PathBuf::from("src/b.spec.ts"),
                PathBuf::from("src/extra.custom.ts"),
            ]
        );

        // 4. Temporarily invalid JSON mid-save falls back to existing config without failing.
        fs::write(root.join(".scopetestrc.json"), "{ invalid json").unwrap();
        let invalid_rc_cycle = process_watch_batch_with_reload(
            root,
            &mut config,
            &mut builder,
            &mut graph,
            &[root.join(".scopetestrc.json")],
            false,
            false,
        )
        .unwrap();
        assert!(config.is_test_file(Path::new("src/extra.custom.ts")));
        assert_eq!(
            invalid_rc_cycle.affected_tests,
            vec![
                PathBuf::from("src/a.spec.ts"),
                PathBuf::from("src/b.spec.ts"),
                PathBuf::from("src/extra.custom.ts"),
            ]
        );
    }

    #[test]
    fn test_update_paths_fast_watch_cycle_and_watchable_dirs_exclude_ignored() {
        let temp = TempDir::new().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();

        fs::create_dir_all(root.join("src/utils")).unwrap();
        fs::create_dir_all(root.join("packages/app/src")).unwrap();
        fs::create_dir_all(root.join("packages/app/node_modules/dep")).unwrap();
        fs::create_dir_all(root.join("packages/app/dist")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(root.join(".git/objects")).unwrap();
        fs::create_dir_all(root.join("dist/bundle")).unwrap();
        fs::create_dir_all(root.join(".next/cache")).unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();

        fs::write(root.join("src/utils/calc.ts"), "export const n = 1;\n").unwrap();
        fs::write(
            root.join("src/utils/calc.spec.ts"),
            "import { n } from './calc';\nconsole.log(n);\n",
        )
        .unwrap();
        fs::write(root.join("packages/app/src/other.spec.ts"), "export {};\n").unwrap();

        let config = Config::default();
        let watchable: HashSet<PathBuf> = collect_watchable_dirs(&root, &root, &config)
            .into_iter()
            .collect();

        assert!(watchable.contains(&root));
        assert!(watchable.contains(&root.join("src")));
        assert!(watchable.contains(&root.join("src/utils")));
        assert!(watchable.contains(&root.join("packages/app/src")));
        assert!(!watchable.contains(&root.join("node_modules")));
        assert!(!watchable.contains(&root.join("node_modules/pkg")));
        assert!(!watchable.contains(&root.join(".git")));
        assert!(!watchable.contains(&root.join("dist")));
        assert!(!watchable.contains(&root.join(".next")));
        assert!(!watchable.contains(&root.join("target")));
        assert!(!watchable.contains(&root.join("packages/app/node_modules")));
        assert!(!watchable.contains(&root.join("packages/app/dist")));

        // Modify src/utils/calc.ts and confirm fast update_paths picks it up accurately.
        let builder = GraphBuilder::new(root.clone(), config);
        let mut graph = builder.build().unwrap();

        fs::write(
            root.join("src/utils/calc.ts"),
            "export const n = 1 + 9999;\n",
        )
        .unwrap();

        let cycle = process_watch_batch(
            &root,
            &builder,
            &mut graph,
            &[root.join("src/utils/calc.ts")],
            false,
        )
        .unwrap();
        assert_eq!(
            cycle.changed_files,
            vec![PathBuf::from("src/utils/calc.ts")]
        );
        assert_eq!(cycle.updated_count, 1);
        assert_eq!(
            cycle.affected_tests,
            vec![PathBuf::from("src/utils/calc.spec.ts")]
        );
    }

    #[test]
    fn test_drain_post_exec_events_discards_self_triggered_events() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let config = Config::default();
        let mut graph = DependencyGraph::new();
        let mut watcher = notify::NullWatcher;

        let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
        let mut ev = Event::new(EventKind::Modify(ModifyKind::Any));
        ev.paths
            .push(root.join("src/__snapshots__/Button.spec.tsx.snap"));
        tx.send(Ok(ev)).unwrap();

        let alive =
            drain_post_exec_events(&rx, root, &config, &mut watcher, &mut graph, Duration::ZERO);
        assert!(alive);
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

        drop(tx);
        let alive_after_drop =
            drain_post_exec_events(&rx, root, &config, &mut watcher, &mut graph, Duration::ZERO);
        assert!(!alive_after_drop);
    }
}
