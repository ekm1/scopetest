use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use notify::{Event, EventKind, RecursiveMode, Watcher};

use crate::affected::{AffectedTestFinder, FindOptions};
use crate::builder::{BuildError, GraphBuilder};
use crate::config::Config;
use crate::git::ChangeSet;
use crate::graph::DependencyGraph;
use crate::output::OutputFormatter;

const WATCH_IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    ".scopetest",
    "dist",
    "build",
    "coverage",
];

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

/// Returns `true` when `abs_path` is inside `root`, not under ignored directories,
/// and has a supported source, asset, or `.snap` snapshot extension.
pub fn is_watch_relevant_path(root: &Path, config: &Config, abs_path: &Path) -> bool {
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
    let config = builder.config();
    let mut normalized_changed = BTreeSet::new();

    for path in changed_abs_paths {
        if !is_watch_relevant_path(root, config, path) {
            continue;
        }
        if let Some(rel) = strip_root(root, path) {
            normalized_changed.insert(rel);
        }
    }

    if normalized_changed.is_empty() {
        return Ok(WatchCycleResult::default());
    }

    let changed_files: Vec<PathBuf> = normalized_changed.into_iter().collect();
    let update = builder.update_incremental(graph)?;

    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut changes = ChangeSet::default();
    for rel in &changed_files {
        if canonical_root.join(rel).exists() || root.join(rel).exists() {
            changes.modified.push(rel.clone());
        } else {
            changes.deleted.push(rel.clone());
        }
    }

    let finder = AffectedTestFinder::new(graph);
    let result = finder.find_affected_with_options(
        &changes,
        &FindOptions {
            ignore_type_only,
            extra_affected_files: update.deleted_dependents,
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
    let builder = GraphBuilder::new(root.clone(), options.config.clone());
    let mut graph = builder.build()?;

    let test_count = graph.get_test_files().len();
    eprintln!(
        "Watching {} ({} files, {} tests)...",
        root.display(),
        graph.file_count(),
        test_count
    );

    let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
    let mut watcher = notify::recommended_watcher(tx)?;
    watcher.watch(&root, RecursiveMode::Recursive)?;

    let debounce = Duration::from_millis(options.debounce_ms);
    let max_debounce_window = debounce.saturating_mul(10).max(Duration::from_secs(2));

    while let Ok(first_event) = rx.recv() {
        let mut pending_paths = Vec::new();
        collect_relevant_event_paths(&root, &options.config, first_event, &mut pending_paths);

        if pending_paths.is_empty() {
            continue;
        }

        if debounce.is_zero() {
            while let Ok(ev) = rx.try_recv() {
                collect_relevant_event_paths(&root, &options.config, ev, &mut pending_paths);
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
                        collect_relevant_event_paths(
                            &root,
                            &options.config,
                            ev,
                            &mut pending_paths,
                        );
                        if pending_paths.len() > prev_len {
                            deadline = Instant::now() + debounce;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => {
                        break;
                    }
                }
            }
        }

        let cycle_start = Instant::now();
        match process_watch_batch(
            &root,
            &builder,
            &mut graph,
            &pending_paths,
            options.ignore_type_only,
        ) {
            Ok(cycle) => {
                if cycle.changed_files.is_empty() {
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

fn collect_relevant_event_paths(
    root: &Path,
    config: &Config,
    event_result: notify::Result<Event>,
    out: &mut Vec<PathBuf>,
) {
    match event_result {
        Ok(event) => {
            if !is_mutating_event_kind(event.kind) {
                return;
            }
            for path in event.paths {
                if is_watch_relevant_path(root, config, &path) {
                    out.push(path);
                }
            }
        }
        Err(err) => {
            eprintln!("[watch] File watcher error: {err}");
        }
    }
}

fn is_mutating_event_kind(kind: EventKind) -> bool {
    match kind {
        EventKind::Access(_)
        | EventKind::Other
        | EventKind::Modify(notify::event::ModifyKind::Metadata(
            notify::event::MetadataKind::AccessTime,
        )) => false,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) | EventKind::Any => true,
    }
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
        assert_eq!(cycle.updated_count, 1);
        assert_eq!(
            cycle.affected_tests,
            vec![PathBuf::from("src/helper.spec.ts")]
        );
    }
}
