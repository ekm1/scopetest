use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use serde_json::{Map as JsonMap, Value as JsonValue};

use crate::config::Config;
use crate::git::{ChangeSet, GitChangeDetector};
use crate::graph::DependencyGraph;
use crate::resolver::PathResolver;

const STRUCTURAL_PACKAGE_KEYS: &[&str] = &[
    "exports",
    "imports",
    "main",
    "module",
    "source",
    "types",
    "browser",
    "workspaces",
    "scripts",
    "jest",
    "vitest",
];

const DEPENDENCY_PACKAGE_KEYS: &[&str] = &[
    "dependencies",
    "devDependencies",
    "peerDependencies",
    "optionalDependencies",
];

const TOOLCHAIN_EXACT_DEPS: &[&str] = &[
    "jest",
    "vitest",
    "typescript",
    "ts-jest",
    "ts-node",
    "tsx",
    "swc-node",
    "jsdom",
    "happy-dom",
    "playwright",
    "cypress",
    "vite",
    "webpack",
    "rspack",
    "esbuild",
    "rollup",
    "babel-jest",
    "@swc/core",
    "@swc/jest",
];

const TOOLCHAIN_DEP_PREFIXES: &[&str] = &[
    "@types/",
    "@jest/",
    "@vitest/",
    "@babel/",
    "babel-",
    "@swc/",
    "@playwright/",
    "@testing-library/",
    "jest-",
    "vitest-",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InvalidationResult {
    pub run_all: bool,
    pub reason: Option<String>,
    pub affected_packages: Vec<PathBuf>,
    pub extra_affected_files: HashSet<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OwnerPackage {
    Root,
    Workspace(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PackageJsonDiff {
    NoChanges,
    DepsChanged(HashSet<String>),
    StructuralChange(Vec<String>),
    InvalidJson(String),
}

pub fn evaluate_invalidation(
    root: &Path,
    config: &Config,
    graph: &DependencyGraph,
    resolver: &PathResolver,
    git: Option<&GitChangeDetector>,
    changes: &ChangeSet,
    base_ref: Option<&str>,
) -> InvalidationResult {
    let changed_entries = collect_normalized_changes(root, resolver, changes);
    if changed_entries.is_empty() {
        return InvalidationResult::default();
    }

    // 1. Global rules: any match invalidates the whole repository.
    for (rel_path, _) in &changed_entries {
        if config.is_global_dependency(rel_path) {
            return InvalidationResult {
                run_all: true,
                reason: Some(format!("Global dependency changed: {}", rel_path.display())),
                affected_packages: Vec::new(),
                extra_affected_files: HashSet::new(),
            };
        }
    }

    let mut result = InvalidationResult::default();
    let mut reasons: Vec<String> = Vec::new();
    let mut handled_package_globals: HashSet<PathBuf> = HashSet::new();

    // 2. Package-global rules: invalidate all files in the owning package.
    for (rel_path, _) in &changed_entries {
        if config.is_package_global_dependency(rel_path) {
            let owner = find_owning_package_for_package_global(root, resolver, rel_path);
            invalidate_package_files(root, resolver, graph, &owner, &mut result);
            push_unique_reason(
                &mut reasons,
                format!("Package global dependency changed: {}", rel_path.display()),
            );
            handled_package_globals.insert(rel_path.clone());
        }
    }

    // 3. Smart package.json dependency diffing.
    let mut resolved_base_ref: Option<Option<String>> = None;

    for (rel_path, is_modified_only) in &changed_entries {
        if rel_path.file_name() != Some(OsStr::new("package.json")) {
            continue;
        }
        if handled_package_globals.contains(rel_path) {
            continue;
        }

        let owner = find_owning_package_for_package_json(resolver, rel_path);

        if *is_modified_only {
            let base = resolved_base_ref.get_or_insert_with(|| {
                git.and_then(|detector| {
                    base_ref
                        .map(str::trim)
                        .filter(|r| !r.is_empty())
                        .map(|r| detector.merge_base(r).unwrap_or_else(|_| r.to_string()))
                })
            });

            if let (Some(detector), Some(ref_str)) = (git, base.as_deref())
                && let Some(old_str) = detector.get_file_at_ref(ref_str, rel_path)
                && let Ok(new_str) = std::fs::read_to_string(root.join(rel_path))
            {
                match diff_package_json_deps(&old_str, &new_str) {
                    PackageJsonDiff::NoChanges => {}
                    PackageJsonDiff::DepsChanged(changed_npm_pkgs) => {
                        let mut matched: Vec<String> = changed_npm_pkgs
                            .iter()
                            .filter(|pkg| is_toolchain_dependency(pkg))
                            .cloned()
                            .collect();
                        matched.sort();

                        if !matched.is_empty() {
                            match owner {
                                OwnerPackage::Root => {
                                    return InvalidationResult {
                                        run_all: true,
                                        reason: Some(format!(
                                            "Toolchain/test dependency updated in package.json: {}",
                                            matched.join(", ")
                                        )),
                                        affected_packages: Vec::new(),
                                        extra_affected_files: HashSet::new(),
                                    };
                                }
                                OwnerPackage::Workspace(_) => {
                                    invalidate_package_files(
                                        root,
                                        resolver,
                                        graph,
                                        &owner,
                                        &mut result,
                                    );
                                    push_unique_reason(
                                        &mut reasons,
                                        format!(
                                            "Toolchain/test dependency updated in {}: {}",
                                            rel_path.display(),
                                            matched.join(", ")
                                        ),
                                    );
                                }
                            }
                        } else {
                            let matched_any = add_external_dep_affected_files(
                                root,
                                resolver,
                                graph,
                                &owner,
                                &changed_npm_pkgs,
                                &mut result,
                            );
                            if matched_any {
                                let mut sorted_pkgs: Vec<String> =
                                    changed_npm_pkgs.into_iter().collect();
                                sorted_pkgs.sort();
                                push_unique_reason(
                                    &mut reasons,
                                    format!(
                                        "Updated package dependencies: {}",
                                        sorted_pkgs.join(", ")
                                    ),
                                );
                            }
                        }
                    }
                    PackageJsonDiff::StructuralChange(keys) => {
                        let reason = format!(
                            "Structural package.json change in {} ({})",
                            rel_path.display(),
                            keys.join(", ")
                        );
                        match owner {
                            OwnerPackage::Root => {
                                return InvalidationResult {
                                    run_all: true,
                                    reason: Some(reason),
                                    affected_packages: Vec::new(),
                                    extra_affected_files: HashSet::new(),
                                };
                            }
                            OwnerPackage::Workspace(_) => {
                                invalidate_package_files(
                                    root,
                                    resolver,
                                    graph,
                                    &owner,
                                    &mut result,
                                );
                                push_unique_reason(&mut reasons, reason);
                            }
                        }
                    }
                    PackageJsonDiff::InvalidJson(err) => {
                        let reason =
                            format!("Package manifest changed in {} ({err})", rel_path.display());
                        match owner {
                            OwnerPackage::Root => {
                                return InvalidationResult {
                                    run_all: true,
                                    reason: Some(reason),
                                    affected_packages: Vec::new(),
                                    extra_affected_files: HashSet::new(),
                                };
                            }
                            OwnerPackage::Workspace(_) => {
                                invalidate_package_files(
                                    root,
                                    resolver,
                                    graph,
                                    &owner,
                                    &mut result,
                                );
                                push_unique_reason(&mut reasons, reason);
                            }
                        }
                    }
                }
                continue;
            }
        }

        // Safe fallback when package.json is added/deleted/renamed or git diff is unavailable.
        let reason = format!("Package manifest changed: {}", rel_path.display());
        match owner {
            OwnerPackage::Root => {
                return InvalidationResult {
                    run_all: true,
                    reason: Some(reason),
                    affected_packages: Vec::new(),
                    extra_affected_files: HashSet::new(),
                };
            }
            OwnerPackage::Workspace(_) => {
                invalidate_package_files(root, resolver, graph, &owner, &mut result);
                push_unique_reason(&mut reasons, reason);
            }
        }
    }

    result.affected_packages.sort();
    result.affected_packages.dedup();
    if !reasons.is_empty() {
        result.reason = Some(reasons.join("; "));
    }

    result
}

fn diff_package_json_deps(old_str: &str, new_str: &str) -> PackageJsonDiff {
    let Ok(old_val) = serde_json::from_str::<JsonValue>(old_str) else {
        return PackageJsonDiff::InvalidJson("failed to parse base package.json".to_string());
    };
    let Ok(new_val) = serde_json::from_str::<JsonValue>(new_str) else {
        return PackageJsonDiff::InvalidJson("failed to parse current package.json".to_string());
    };

    let (Some(old_obj), Some(new_obj)) = (old_val.as_object(), new_val.as_object()) else {
        return PackageJsonDiff::InvalidJson("package.json must be a JSON object".to_string());
    };

    let mut changed_structural = Vec::new();
    for &key in STRUCTURAL_PACKAGE_KEYS {
        if old_obj.get(key) != new_obj.get(key) {
            changed_structural.push(key.to_string());
        }
    }
    if !changed_structural.is_empty() {
        return PackageJsonDiff::StructuralChange(changed_structural);
    }

    let mut changed_npm_pkgs = HashSet::new();
    for &key in DEPENDENCY_PACKAGE_KEYS {
        let old_deps = match extract_dep_map(old_obj, key) {
            Ok(map) => map,
            Err(err) => return PackageJsonDiff::InvalidJson(err),
        };
        let new_deps = match extract_dep_map(new_obj, key) {
            Ok(map) => map,
            Err(err) => return PackageJsonDiff::InvalidJson(err),
        };

        match (old_deps, new_deps) {
            (None, None) => {}
            (Some(old_map), None) => {
                changed_npm_pkgs.extend(old_map.keys().cloned());
            }
            (None, Some(new_map)) => {
                changed_npm_pkgs.extend(new_map.keys().cloned());
            }
            (Some(old_map), Some(new_map)) => {
                for (pkg, old_ver) in old_map {
                    if new_map.get(pkg) != Some(old_ver) {
                        changed_npm_pkgs.insert(pkg.clone());
                    }
                }
                for pkg in new_map.keys() {
                    if !old_map.contains_key(pkg) {
                        changed_npm_pkgs.insert(pkg.clone());
                    }
                }
            }
        }
    }

    if changed_npm_pkgs.is_empty() {
        PackageJsonDiff::NoChanges
    } else {
        PackageJsonDiff::DepsChanged(changed_npm_pkgs)
    }
}

fn extract_dep_map<'a>(
    obj: &'a JsonMap<String, JsonValue>,
    key: &str,
) -> Result<Option<&'a JsonMap<String, JsonValue>>, String> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Object(map)) => Ok(Some(map)),
        Some(_) => Err(format!("invalid non-object '{key}' field")),
    }
}

fn collect_normalized_changes(
    root: &Path,
    resolver: &PathResolver,
    changes: &ChangeSet,
) -> Vec<(PathBuf, bool)> {
    let mut entries: Vec<(PathBuf, bool)> = Vec::new();
    let mut seen: HashMap<PathBuf, usize> = HashMap::new();

    let mut push_entry = |raw_path: &Path, is_modified_only: bool| {
        let norm = normalize_to_root(root, resolver, raw_path);
        if norm.as_os_str().is_empty() || is_in_node_modules(&norm) || is_in_git_dir(&norm) {
            return;
        }
        if let Some(&idx) = seen.get(&norm) {
            entries[idx].1 &= is_modified_only;
        } else {
            seen.insert(norm.clone(), entries.len());
            entries.push((norm, is_modified_only));
        }
    };

    for path in &changes.modified {
        push_entry(path, true);
    }
    for path in &changes.added {
        push_entry(path, false);
    }
    for path in &changes.deleted {
        push_entry(path, false);
    }
    for (old_path, new_path) in &changes.renamed {
        push_entry(old_path, false);
        push_entry(new_path, false);
    }

    entries
}

fn normalize_to_root(root: &Path, resolver: &PathResolver, path: &Path) -> PathBuf {
    let clean = DependencyGraph::normalize_rel_path(path);
    if clean.as_os_str().is_empty() || clean == Path::new(".") {
        return PathBuf::new();
    }

    if !clean.is_absolute() {
        return clean;
    }

    let norm_root = DependencyGraph::normalize_rel_path(root);
    if let Ok(rel) = clean.strip_prefix(&norm_root) {
        return DependencyGraph::normalize_rel_path(rel);
    }

    let canon_root = std::fs::canonicalize(root)
        .map(|p| DependencyGraph::normalize_rel_path(&p))
        .ok();
    if let Some(ref cr) = canon_root
        && let Ok(rel) = clean.strip_prefix(cr)
    {
        return DependencyGraph::normalize_rel_path(rel);
    }

    let resolver_canon = DependencyGraph::normalize_rel_path(resolver.canonical_root());
    if let Ok(rel) = clean.strip_prefix(&resolver_canon) {
        return DependencyGraph::normalize_rel_path(rel);
    }

    if let Some(canon_path) = canonicalize_with_existing_ancestor(&clean) {
        if let Ok(rel) = canon_path.strip_prefix(&norm_root) {
            return DependencyGraph::normalize_rel_path(rel);
        }
        if let Some(ref cr) = canon_root
            && let Ok(rel) = canon_path.strip_prefix(cr)
        {
            return DependencyGraph::normalize_rel_path(rel);
        }
        if let Ok(rel) = canon_path.strip_prefix(&resolver_canon) {
            return DependencyGraph::normalize_rel_path(rel);
        }
    }

    clean
}

fn canonicalize_with_existing_ancestor(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return Some(DependencyGraph::normalize_rel_path(&canon));
    }

    let mut tail = Vec::new();
    let mut current = path;
    while let Some(file_name) = current.file_name() {
        tail.push(file_name.to_os_string());
        let parent = current.parent()?;
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            let mut out = canon_parent;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return Some(DependencyGraph::normalize_rel_path(&out));
        }
        current = parent;
    }

    None
}

fn longest_workspace_package_match(resolver: &PathResolver, rel_path: &Path) -> Option<PathBuf> {
    resolver
        .workspace_packages()
        .values()
        .filter_map(|pkg_dir| {
            let norm = DependencyGraph::normalize_rel_path(pkg_dir);
            if norm.as_os_str().is_empty() || norm == Path::new(".") {
                return None;
            }
            if rel_path.starts_with(&norm) {
                let comp_count = norm.components().count();
                let byte_len = norm.as_os_str().len();
                Some((comp_count, byte_len, norm))
            } else {
                None
            }
        })
        .max()
        .map(|(_, _, norm)| norm)
}

fn find_owning_package_for_package_global(
    root: &Path,
    resolver: &PathResolver,
    rel_path: &Path,
) -> OwnerPackage {
    if let Some(pkg_dir) = longest_workspace_package_match(resolver, rel_path) {
        return OwnerPackage::Workspace(pkg_dir);
    }

    let mut cursor = rel_path.parent();
    while let Some(dir) = cursor {
        if dir.as_os_str().is_empty() || dir == Path::new(".") {
            break;
        }
        if root.join(dir).join("package.json").is_file() {
            return OwnerPackage::Workspace(dir.to_path_buf());
        }
        cursor = dir.parent();
    }

    if let Some(parent) = rel_path.parent()
        && !parent.as_os_str().is_empty()
        && parent != Path::new(".")
    {
        return OwnerPackage::Workspace(parent.to_path_buf());
    }

    OwnerPackage::Root
}

fn find_owning_package_for_package_json(resolver: &PathResolver, rel_path: &Path) -> OwnerPackage {
    if rel_path == Path::new("package.json") {
        return OwnerPackage::Root;
    }

    if let Some(pkg_dir) = longest_workspace_package_match(resolver, rel_path) {
        return OwnerPackage::Workspace(pkg_dir);
    }

    if let Some(parent) = rel_path.parent()
        && !parent.as_os_str().is_empty()
        && parent != Path::new(".")
    {
        return OwnerPackage::Workspace(parent.to_path_buf());
    }

    OwnerPackage::Root
}

fn invalidate_package_files(
    root: &Path,
    resolver: &PathResolver,
    graph: &DependencyGraph,
    owner: &OwnerPackage,
    result: &mut InvalidationResult,
) {
    match owner {
        OwnerPackage::Root => {
            result.affected_packages.push(PathBuf::from("."));
            for id in graph.get_all_files() {
                let Some(node) = graph.get_file_node(id) else {
                    continue;
                };
                if node.kind == crate::graph::NodeKind::Asset || is_in_node_modules(&node.path) {
                    continue;
                }
                result.extra_affected_files.insert(node.path.clone());
            }
        }
        OwnerPackage::Workspace(pkg_dir) => {
            result.affected_packages.push(pkg_dir.clone());
            for id in graph.get_all_files() {
                let Some(node) = graph.get_file_node(id) else {
                    continue;
                };
                if node.kind == crate::graph::NodeKind::Asset || is_in_node_modules(&node.path) {
                    continue;
                }
                let norm_file = normalize_to_root(root, resolver, &node.path);
                if norm_file.starts_with(pkg_dir) {
                    result.extra_affected_files.insert(node.path.clone());
                }
            }
        }
    }
}

fn add_external_dep_affected_files(
    root: &Path,
    resolver: &PathResolver,
    graph: &DependencyGraph,
    owner: &OwnerPackage,
    changed_npm_pkgs: &HashSet<String>,
    result: &mut InvalidationResult,
) -> bool {
    let mut matched_any = false;
    for (file_rel, ext_pkgs) in graph.external_deps() {
        if !ext_pkgs.iter().any(|p| changed_npm_pkgs.contains(p)) {
            continue;
        }
        let in_scope = match owner {
            OwnerPackage::Root => true,
            OwnerPackage::Workspace(pkg_dir) => {
                let norm_file = normalize_to_root(root, resolver, file_rel);
                norm_file.starts_with(pkg_dir)
            }
        };
        if in_scope {
            result.extra_affected_files.insert(file_rel.clone());
            matched_any = true;
        }
    }
    matched_any
}

fn push_unique_reason(reasons: &mut Vec<String>, reason: String) {
    if !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

fn is_toolchain_dependency(pkg: &str) -> bool {
    TOOLCHAIN_EXACT_DEPS.contains(&pkg)
        || TOOLCHAIN_DEP_PREFIXES
            .iter()
            .any(|prefix| pkg.starts_with(prefix))
}

fn is_in_node_modules(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(part) if part == "node_modules"))
}

fn is_in_git_dir(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(part) if part == ".git"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use tempfile::TempDir;

    use crate::affected::{AffectedTestFinder, FindOptions};
    use crate::builder::GraphBuilder;

    fn git_cmd(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("failed to run git");
        assert!(
            output.status.success(),
            "git {:?} failed in {}:\nstdout: {}\nstderr: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn init_repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        git_cmd(dir.path(), &["init"]);
        git_cmd(dir.path(), &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git_cmd(dir.path(), &["config", "user.email", "test@example.com"]);
        git_cmd(dir.path(), &["config", "user.name", "Test User"]);
        git_cmd(dir.path(), &["config", "commit.gpgsign", "false"]);
        dir
    }

    #[test]
    fn test_global_dependency_lockfile_and_root_tsconfig_triggers_run_all() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let config = Config::default();
        let mut graph = DependencyGraph::new();
        graph.add_file(PathBuf::from("src/a.ts"), false);
        graph.add_file(PathBuf::from("src/a.spec.ts"), true);
        let resolver = PathResolver::new(root.to_path_buf());

        for global_file in [
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "tsconfig.json",
            "./tsconfig.base.json",
            "vitest.config.ts",
        ] {
            let changes = ChangeSet {
                modified: vec![PathBuf::from(global_file)],
                ..Default::default()
            };
            let inv = evaluate_invalidation(root, &config, &graph, &resolver, None, &changes, None);
            assert!(inv.run_all, "expected run_all for {global_file}");
            let reason = inv.reason.expect("expected global reason");
            assert!(
                reason.contains("Global dependency changed"),
                "unexpected reason for {global_file}: {reason}"
            );
        }
    }

    #[test]
    fn test_workspace_package_global_invalidates_only_owning_package() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::write(
            root.join("package.json"),
            r#"{"name": "monorepo", "workspaces": ["packages/*"]}"#,
        )
        .unwrap();

        let ui_dir = root.join("packages/ui");
        let ui_extra_dir = root.join("packages/ui-extra");
        let app_dir = root.join("packages/app");
        fs::create_dir_all(ui_dir.join("src")).unwrap();
        fs::create_dir_all(ui_extra_dir.join("src")).unwrap();
        fs::create_dir_all(app_dir.join("src")).unwrap();

        fs::write(ui_dir.join("package.json"), r#"{"name": "@acme/ui"}"#).unwrap();
        fs::write(ui_dir.join("vitest.config.ts"), "export default {};").unwrap();
        fs::write(
            ui_dir.join("src/button.ts"),
            "export const Button = () => null;",
        )
        .unwrap();
        fs::write(
            ui_dir.join("src/button.test.ts"),
            "import { Button } from './button'; export const t = Button;",
        )
        .unwrap();

        fs::write(
            ui_extra_dir.join("package.json"),
            r#"{"name": "@acme/ui-extra"}"#,
        )
        .unwrap();
        fs::write(
            ui_extra_dir.join("src/extra.test.ts"),
            "export const extra = 1;",
        )
        .unwrap();

        fs::write(app_dir.join("package.json"), r#"{"name": "@acme/app"}"#).unwrap();
        fs::write(app_dir.join("src/app.ts"), "export const App = () => null;").unwrap();
        fs::write(
            app_dir.join("src/app.test.ts"),
            "import { App } from './app'; export const t = App;",
        )
        .unwrap();

        let config = Config::default();
        let graph = GraphBuilder::new(root.to_path_buf(), config.clone())
            .build()
            .unwrap();
        let resolver = PathResolver::new(root.to_path_buf());

        let changes = ChangeSet {
            modified: vec![PathBuf::from("packages/ui/vitest.config.ts")],
            ..Default::default()
        };
        let inv = evaluate_invalidation(root, &config, &graph, &resolver, None, &changes, None);

        assert!(!inv.run_all);
        assert_eq!(inv.affected_packages, vec![PathBuf::from("packages/ui")]);
        assert!(
            inv.reason
                .as_deref()
                .is_some_and(|r| r.contains("packages/ui/vitest.config.ts"))
        );
        assert!(
            inv.extra_affected_files
                .contains(&PathBuf::from("packages/ui/src/button.ts"))
        );
        assert!(
            inv.extra_affected_files
                .contains(&PathBuf::from("packages/ui/src/button.test.ts"))
        );
        assert!(
            !inv.extra_affected_files
                .contains(&PathBuf::from("packages/ui-extra/src/extra.test.ts"))
        );
        assert!(
            !inv.extra_affected_files
                .contains(&PathBuf::from("packages/app/src/app.test.ts"))
        );

        let finder = AffectedTestFinder::new(&graph);
        let affected = finder.find_affected_with_options(
            &changes,
            &FindOptions {
                extra_affected_files: inv.extra_affected_files,
                trigger_reason: inv.reason,
                run_all: inv.run_all,
                ..Default::default()
            },
        );
        assert_eq!(
            affected.tests,
            vec![PathBuf::from("packages/ui/src/button.test.ts")]
        );
    }

    #[test]
    fn test_package_global_owner_resolution_ancestors_and_parent_fallback() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        // Root package.json has NO workspaces field.
        fs::write(root.join("package.json"), r#"{"name": "repo"}"#).unwrap();

        // Package with nested config and package.json at packages/ui.
        fs::create_dir_all(root.join("packages/ui/config")).unwrap();
        fs::create_dir_all(root.join("packages/ui/src")).unwrap();
        fs::write(root.join("packages/ui/package.json"), r#"{"name": "ui"}"#).unwrap();
        fs::write(
            root.join("packages/ui/config/vitest.config.ts"),
            "export default {};",
        )
        .unwrap();

        // Isolated dir without its own package.json should still scope to rel_path.parent(), not root.
        fs::create_dir_all(root.join("packages/isolated")).unwrap();
        fs::write(
            root.join("packages/isolated/vitest.config.ts"),
            "export default {};",
        )
        .unwrap();

        let mut graph = DependencyGraph::new();
        graph.add_file(PathBuf::from("packages/ui/src/btn.test.ts"), true);
        graph.add_file(PathBuf::from("packages/isolated/iso.test.ts"), true);
        graph.add_file(PathBuf::from("packages/app/app.test.ts"), true);

        let config = Config::default();
        let resolver = PathResolver::new(root.to_path_buf());

        let changes_nested = ChangeSet {
            modified: vec![PathBuf::from("packages/ui/config/vitest.config.ts")],
            ..Default::default()
        };
        let inv_nested = evaluate_invalidation(
            root,
            &config,
            &graph,
            &resolver,
            None,
            &changes_nested,
            None,
        );
        assert!(!inv_nested.run_all);
        assert_eq!(
            inv_nested.affected_packages,
            vec![PathBuf::from("packages/ui")]
        );
        assert_eq!(
            inv_nested.extra_affected_files,
            HashSet::from([PathBuf::from("packages/ui/src/btn.test.ts")])
        );

        let changes_parent = ChangeSet {
            modified: vec![PathBuf::from("packages/isolated/vitest.config.ts")],
            ..Default::default()
        };
        let inv_parent = evaluate_invalidation(
            root,
            &config,
            &graph,
            &resolver,
            None,
            &changes_parent,
            None,
        );
        assert!(!inv_parent.run_all);
        assert_eq!(
            inv_parent.affected_packages,
            vec![PathBuf::from("packages/isolated")]
        );
        assert_eq!(
            inv_parent.extra_affected_files,
            HashSet::from([PathBuf::from("packages/isolated/iso.test.ts")])
        );
    }

    #[test]
    fn test_smart_package_json_dep_diff_in_real_git_repo_workspace_and_root() {
        let repo = init_repo();
        let root = repo.path();

        fs::write(
            root.join("package.json"),
            r#"{
                "name": "monorepo",
                "workspaces": ["packages/*"],
                "dependencies": {
                    "lodash": "^4.17.20",
                    "react": "^18.0.0"
                }
            }"#,
        )
        .unwrap();

        let ui_dir = root.join("packages/ui");
        let app_dir = root.join("packages/app");
        fs::create_dir_all(ui_dir.join("src")).unwrap();
        fs::create_dir_all(app_dir.join("src")).unwrap();

        fs::write(
            ui_dir.join("package.json"),
            r#"{
                "name": "@acme/ui",
                "dependencies": {
                    "lodash": "^4.17.20",
                    "react": "^18.0.0"
                }
            }"#,
        )
        .unwrap();
        fs::write(
            ui_dir.join("src/lodash_user.ts"),
            "import { debounce } from 'lodash'; export const f = debounce;",
        )
        .unwrap();
        fs::write(
            ui_dir.join("src/lodash_user.spec.ts"),
            "import { f } from './lodash_user'; export const t = f;",
        )
        .unwrap();
        fs::write(
            ui_dir.join("src/react_user.ts"),
            "import React from 'react'; export const r = React;",
        )
        .unwrap();
        fs::write(
            ui_dir.join("src/react_user.spec.ts"),
            "import { r } from './react_user'; export const t = r;",
        )
        .unwrap();

        fs::write(
            app_dir.join("package.json"),
            r#"{
                "name": "@acme/app",
                "dependencies": {
                    "lodash": "^4.17.20",
                    "react": "^18.0.0"
                }
            }"#,
        )
        .unwrap();
        fs::write(
            app_dir.join("src/app_lodash.ts"),
            "import { cloneDeep } from 'lodash'; export const c = cloneDeep;",
        )
        .unwrap();
        fs::write(
            app_dir.join("src/app_react.ts"),
            "import React from 'react'; export const ar = React;",
        )
        .unwrap();

        git_cmd(root, &["add", "."]);
        git_cmd(root, &["commit", "-m", "base commit"]);

        // Fork feature branch, then advance main with an unrelated react bump to verify merge-base.
        git_cmd(root, &["checkout", "-b", "feature"]);
        fs::write(
            ui_dir.join("package.json"),
            r#"{
                "name": "@acme/ui",
                "dependencies": {
                    "lodash": "^4.17.21",
                    "react": "^18.0.0"
                }
            }"#,
        )
        .unwrap();
        git_cmd(root, &["add", "packages/ui/package.json"]);
        git_cmd(root, &["commit", "-m", "bump lodash in ui"]);

        git_cmd(root, &["checkout", "main"]);
        fs::write(
            ui_dir.join("package.json"),
            r#"{
                "name": "@acme/ui",
                "dependencies": {
                    "lodash": "^4.17.20",
                    "react": "^18.3.0"
                }
            }"#,
        )
        .unwrap();
        git_cmd(root, &["add", "packages/ui/package.json"]);
        git_cmd(root, &["commit", "-m", "bump react on main"]);

        git_cmd(root, &["checkout", "feature"]);

        let config = Config::default();
        let graph = GraphBuilder::new(root.to_path_buf(), config.clone())
            .build()
            .unwrap();
        let resolver = PathResolver::new(root.to_path_buf());
        let detector = GitChangeDetector::new(root.to_path_buf()).unwrap();

        // 1. Workspace package.json bump of lodash affects ONLY packages/ui files importing lodash.
        let ws_changes = detector.detect_changes("main").unwrap();
        assert_eq!(
            ws_changes.modified,
            vec![PathBuf::from("packages/ui/package.json")]
        );
        let ws_inv = evaluate_invalidation(
            root,
            &config,
            &graph,
            &resolver,
            Some(&detector),
            &ws_changes,
            Some("main"),
        );

        assert!(!ws_inv.run_all);
        assert!(ws_inv.affected_packages.is_empty());
        assert_eq!(
            ws_inv.extra_affected_files,
            HashSet::from([PathBuf::from("packages/ui/src/lodash_user.ts")])
        );
        assert!(
            ws_inv
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("lodash") && !r.contains("react"))
        );

        let finder = AffectedTestFinder::new(&graph);
        let affected = finder.find_affected_with_options(
            &ws_changes,
            &FindOptions {
                extra_affected_files: ws_inv.extra_affected_files,
                trigger_reason: ws_inv.reason,
                run_all: ws_inv.run_all,
                ..Default::default()
            },
        );
        assert_eq!(
            affected.tests,
            vec![PathBuf::from("packages/ui/src/lodash_user.spec.ts")]
        );

        // 2. Root package.json bump of lodash affects lodash importers across repo, NOT react-only files.
        fs::write(
            root.join("package.json"),
            r#"{
                "name": "monorepo",
                "workspaces": ["packages/*"],
                "dependencies": {
                    "lodash": "^4.17.21",
                    "react": "^18.0.0"
                }
            }"#,
        )
        .unwrap();
        let root_changes = ChangeSet {
            modified: vec![PathBuf::from("package.json")],
            ..Default::default()
        };
        let root_inv = evaluate_invalidation(
            root,
            &config,
            &graph,
            &resolver,
            Some(&detector),
            &root_changes,
            Some("main"),
        );

        assert!(!root_inv.run_all);
        assert_eq!(
            root_inv.extra_affected_files,
            HashSet::from([
                PathBuf::from("packages/ui/src/lodash_user.ts"),
                PathBuf::from("packages/app/src/app_lodash.ts"),
            ])
        );
        assert!(
            !root_inv
                .extra_affected_files
                .contains(&PathBuf::from("packages/ui/src/react_user.ts"))
        );
        assert!(
            !root_inv
                .extra_affected_files
                .contains(&PathBuf::from("packages/app/src/app_react.ts"))
        );
        assert_eq!(
            root_inv.reason.as_deref(),
            Some("Updated package dependencies: lodash")
        );
    }

    #[test]
    fn test_package_json_formatting_and_description_only_change_triggers_nothing() {
        let repo = init_repo();
        let root = repo.path();

        fs::write(
            root.join("package.json"),
            r#"{"name":"app","version":"1.0.0","description":"old","dependencies":{"lodash":"^4.17.20"},"scripts":{"test":"vitest"}}"#,
        )
        .unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/index.ts"),
            "import { debounce } from 'lodash'; export const f = debounce;",
        )
        .unwrap();
        git_cmd(root, &["add", "."]);
        git_cmd(root, &["commit", "-m", "initial"]);

        // Reorder keys, change whitespace/formatting, version, description, author.
        fs::write(
            root.join("package.json"),
            r#"{
                "description": "updated docs only",
                "version": "1.0.1",
                "author": "Team",
                "scripts": {
                    "test": "vitest"
                },
                "dependencies": {
                    "lodash": "^4.17.20"
                },
                "name": "app"
            }
            "#,
        )
        .unwrap();

        let config = Config::default();
        let graph = GraphBuilder::new(root.to_path_buf(), config.clone())
            .build()
            .unwrap();
        let resolver = PathResolver::new(root.to_path_buf());
        let detector = GitChangeDetector::new(root.to_path_buf()).unwrap();
        let changes = detector.detect_changes("HEAD").unwrap();

        let inv = evaluate_invalidation(
            root,
            &config,
            &graph,
            &resolver,
            Some(&detector),
            &changes,
            Some("HEAD"),
        );

        assert!(!inv.run_all);
        assert_eq!(inv.reason, None);
        assert!(inv.affected_packages.is_empty());
        assert!(inv.extra_affected_files.is_empty());
    }

    #[test]
    fn test_package_json_structural_change_exports_and_main_fallback() {
        let repo = init_repo();
        let root = repo.path();

        fs::write(
            root.join("package.json"),
            r#"{"name": "monorepo", "workspaces": ["packages/*"], "main": "./index.js"}"#,
        )
        .unwrap();

        let ui_dir = root.join("packages/ui");
        let app_dir = root.join("packages/app");
        fs::create_dir_all(ui_dir.join("src")).unwrap();
        fs::create_dir_all(app_dir.join("src")).unwrap();

        fs::write(
            ui_dir.join("package.json"),
            r#"{
                "name": "@acme/ui",
                "main": "./dist/index.js",
                "exports": {
                    ".": "./dist/index.js"
                }
            }"#,
        )
        .unwrap();
        fs::write(ui_dir.join("src/index.ts"), "export const ui = 1;").unwrap();
        fs::write(
            ui_dir.join("src/index.test.ts"),
            "import { ui } from './index'; export const t = ui;",
        )
        .unwrap();

        fs::write(app_dir.join("package.json"), r#"{"name": "@acme/app"}"#).unwrap();
        fs::write(app_dir.join("src/app.test.ts"), "export const app = 1;").unwrap();

        git_cmd(root, &["add", "."]);
        git_cmd(root, &["commit", "-m", "base"]);

        // 1. Workspace package.json changing "exports" -> package-wide invalidation for packages/ui only.
        fs::write(
            ui_dir.join("package.json"),
            r#"{
                "name": "@acme/ui",
                "main": "./dist/index.js",
                "exports": {
                    ".": "./dist/index.js",
                    "./sub": "./dist/sub.js"
                }
            }"#,
        )
        .unwrap();

        let config = Config::default();
        let graph = GraphBuilder::new(root.to_path_buf(), config.clone())
            .build()
            .unwrap();
        let resolver = PathResolver::new(root.to_path_buf());
        let detector = GitChangeDetector::new(root.to_path_buf()).unwrap();
        let ws_changes = detector.detect_changes("HEAD").unwrap();

        let ws_inv = evaluate_invalidation(
            root,
            &config,
            &graph,
            &resolver,
            Some(&detector),
            &ws_changes,
            Some("HEAD"),
        );

        assert!(!ws_inv.run_all);
        assert_eq!(ws_inv.affected_packages, vec![PathBuf::from("packages/ui")]);
        assert_eq!(
            ws_inv.extra_affected_files,
            HashSet::from([
                PathBuf::from("packages/ui/src/index.ts"),
                PathBuf::from("packages/ui/src/index.test.ts"),
            ])
        );
        assert!(
            ws_inv
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("exports"))
        );

        // 2. Root package.json changing "main" -> run_all = true.
        fs::write(
            root.join("package.json"),
            r#"{"name": "monorepo", "workspaces": ["packages/*"], "main": "./dist/main.js"}"#,
        )
        .unwrap();
        let root_changes = ChangeSet {
            modified: vec![PathBuf::from("package.json")],
            ..Default::default()
        };
        let root_inv = evaluate_invalidation(
            root,
            &config,
            &graph,
            &resolver,
            Some(&detector),
            &root_changes,
            Some("HEAD"),
        );

        assert!(root_inv.run_all);
        assert!(
            root_inv
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("main"))
        );
    }

    #[test]
    fn test_package_json_fallbacks_added_deleted_invalid_or_no_git() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::write(
            root.join("package.json"),
            r#"{"name": "monorepo", "workspaces": ["packages/*"]}"#,
        )
        .unwrap();
        fs::create_dir_all(root.join("packages/ui/src")).unwrap();
        fs::create_dir_all(root.join("packages/app/src")).unwrap();
        fs::write(
            root.join("packages/ui/package.json"),
            r#"{"name": "@acme/ui"}"#,
        )
        .unwrap();
        fs::write(
            root.join("packages/ui/src/a.test.ts"),
            "export const a = 1;",
        )
        .unwrap();
        fs::write(
            root.join("packages/app/package.json"),
            r#"{"name": "@acme/app"}"#,
        )
        .unwrap();
        fs::write(
            root.join("packages/app/src/b.test.ts"),
            "export const b = 1;",
        )
        .unwrap();

        let config = Config::default();
        let graph = GraphBuilder::new(root.to_path_buf(), config.clone())
            .build()
            .unwrap();
        let resolver = PathResolver::new(root.to_path_buf());

        // Without git, workspace package.json modification falls back to package-wide invalidation.
        let ws_mod = ChangeSet {
            modified: vec![PathBuf::from("packages/ui/package.json")],
            ..Default::default()
        };
        let inv_no_git =
            evaluate_invalidation(root, &config, &graph, &resolver, None, &ws_mod, None);
        assert!(!inv_no_git.run_all);
        assert_eq!(
            inv_no_git.affected_packages,
            vec![PathBuf::from("packages/ui")]
        );
        assert_eq!(
            inv_no_git.extra_affected_files,
            HashSet::from([PathBuf::from("packages/ui/src/a.test.ts")])
        );

        // Added or deleted workspace package.json falls back to package-wide invalidation.
        for changes in [
            ChangeSet {
                added: vec![PathBuf::from("packages/ui/package.json")],
                ..Default::default()
            },
            ChangeSet {
                deleted: vec![PathBuf::from("packages/ui/package.json")],
                ..Default::default()
            },
        ] {
            let inv = evaluate_invalidation(root, &config, &graph, &resolver, None, &changes, None);
            assert!(!inv.run_all);
            assert_eq!(inv.affected_packages, vec![PathBuf::from("packages/ui")]);
            assert_eq!(
                inv.extra_affected_files,
                HashSet::from([PathBuf::from("packages/ui/src/a.test.ts")])
            );
        }

        // Without git, root package.json falls back safely to run_all.
        let root_mod = ChangeSet {
            modified: vec![PathBuf::from("package.json")],
            ..Default::default()
        };
        let inv_root =
            evaluate_invalidation(root, &config, &graph, &resolver, None, &root_mod, None);
        assert!(inv_root.run_all);
        assert!(inv_root.reason.is_some());
    }

    #[test]
    fn test_diff_package_json_deps_edge_cases() {
        let old = r#"{
            "name": "pkg",
            "dependencies": { "lodash": "^4.17.20", "removed": "1.0.0" },
            "devDependencies": { "vitest": "^1.0.0" },
            "peerDependencies": { "react": "^18.0.0" },
            "optionalDependencies": { "fsevents": "^2.3.0" }
        }"#;
        let new = r#"{
            "name": "pkg",
            "dependencies": { "lodash": "^4.17.21", "added": "2.0.0" },
            "devDependencies": { "vitest": "^1.0.0" },
            "peerDependencies": { "react": "^19.0.0" },
            "optionalDependencies": null
        }"#;
        assert_eq!(
            diff_package_json_deps(old, new),
            PackageJsonDiff::DepsChanged(HashSet::from([
                "lodash".to_string(),
                "removed".to_string(),
                "added".to_string(),
                "react".to_string(),
                "fsevents".to_string(),
            ]))
        );

        for key in STRUCTURAL_PACKAGE_KEYS {
            let s_old = format!(r#"{{"name": "pkg", "{key}": "a"}}"#);
            let s_new = format!(r#"{{"name": "pkg", "{key}": "b"}}"#);
            assert_eq!(
                diff_package_json_deps(&s_old, &s_new),
                PackageJsonDiff::StructuralChange(vec![(*key).to_string()])
            );
        }

        assert!(matches!(
            diff_package_json_deps("{invalid", "{}"),
            PackageJsonDiff::InvalidJson(_)
        ));
        assert!(matches!(
            diff_package_json_deps("[]", "{}"),
            PackageJsonDiff::InvalidJson(_)
        ));
    }

    #[test]
    fn test_normalization_absolute_backslashes_and_renames() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::write(
            root.join("package.json"),
            r#"{"name": "mono", "workspaces": ["packages/*"]}"#,
        )
        .unwrap();
        fs::create_dir_all(root.join("packages/ui/src")).unwrap();
        fs::create_dir_all(root.join("packages/app/src")).unwrap();
        fs::write(
            root.join("packages/ui/package.json"),
            r#"{"name": "@acme/ui"}"#,
        )
        .unwrap();
        fs::write(
            root.join("packages/app/package.json"),
            r#"{"name": "@acme/app"}"#,
        )
        .unwrap();

        let mut graph = DependencyGraph::new();
        graph.add_file(PathBuf::from("packages/ui/src/btn.test.ts"), true);
        graph.add_file(PathBuf::from("packages/app/src/app.test.ts"), true);

        let config = Config::default();
        let resolver = PathResolver::new(root.to_path_buf());

        // Backslash-separated path and renamed config path both normalize properly.
        let changes = ChangeSet {
            modified: vec![PathBuf::from("packages\\ui\\vitest.config.ts")],
            renamed: vec![(
                root.join("packages/app/old.ts"),
                root.join("packages/app/tsconfig.json"),
            )],
            ..Default::default()
        };

        let inv = evaluate_invalidation(root, &config, &graph, &resolver, None, &changes, None);
        assert!(!inv.run_all);
        assert_eq!(
            inv.affected_packages,
            vec![PathBuf::from("packages/app"), PathBuf::from("packages/ui")]
        );
        assert_eq!(
            inv.extra_affected_files,
            HashSet::from([
                PathBuf::from("packages/ui/src/btn.test.ts"),
                PathBuf::from("packages/app/src/app.test.ts"),
            ])
        );
    }

    #[test]
    fn test_is_toolchain_dependency_matches_exact_and_prefixes() {
        for pkg in [
            "jest",
            "vitest",
            "typescript",
            "ts-jest",
            "ts-node",
            "tsx",
            "swc-node",
            "jsdom",
            "happy-dom",
            "playwright",
            "cypress",
            "vite",
            "webpack",
            "rspack",
            "esbuild",
            "rollup",
            "babel-jest",
            "@swc/core",
            "@swc/jest",
            "@types/node",
            "@types/react",
            "@jest/globals",
            "@vitest/coverage-v8",
            "@babel/core",
            "babel-loader",
            "@swc/helpers",
            "@playwright/test",
            "@testing-library/react",
            "jest-environment-jsdom",
            "vitest-canvas-mock",
        ] {
            assert!(
                is_toolchain_dependency(pkg),
                "expected toolchain dep: {pkg}"
            );
        }

        for pkg in ["lodash", "react", "eslint", "prettier", "zod", "axios"] {
            assert!(
                !is_toolchain_dependency(pkg),
                "did not expect toolchain dep: {pkg}"
            );
        }
    }

    #[test]
    fn test_toolchain_dev_dependency_bump_in_root_triggers_run_all_while_lodash_stays_selective() {
        let repo = init_repo();
        let root = repo.path();

        fs::write(
            root.join("package.json"),
            r#"{
                "name": "app",
                "dependencies": {
                    "lodash": "^4.17.20",
                    "react": "^18.0.0"
                },
                "devDependencies": {
                    "jest": "^29.0.0",
                    "@types/node": "^20.0.0",
                    "typescript": "^5.4.0",
                    "eslint": "^9.0.0",
                    "prettier": "^3.0.0"
                }
            }"#,
        )
        .unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/lodash_user.ts"),
            "import { debounce } from 'lodash'; export const f = debounce;",
        )
        .unwrap();
        fs::write(
            root.join("src/lodash_user.spec.ts"),
            "import { f } from './lodash_user'; export const t = f;",
        )
        .unwrap();
        fs::write(
            root.join("src/react_user.ts"),
            "import React from 'react'; export const r = React;",
        )
        .unwrap();
        fs::write(
            root.join("src/react_user.spec.ts"),
            "import { r } from './react_user'; export const t = r;",
        )
        .unwrap();

        git_cmd(root, &["add", "."]);
        git_cmd(root, &["commit", "-m", "initial"]);

        let config = Config::default();
        let graph = GraphBuilder::new(root.to_path_buf(), config.clone())
            .build()
            .unwrap();
        let resolver = PathResolver::new(root.to_path_buf());
        let detector = GitChangeDetector::new(root.to_path_buf()).unwrap();
        let pkg_changes = ChangeSet {
            modified: vec![PathBuf::from("package.json")],
            ..Default::default()
        };

        // 1. Bumping jest, @types/node, or typescript in root package.json triggers run_all = true.
        for (dep_name, updated_json) in [
            (
                "jest",
                r#"{
                    "name": "app",
                    "dependencies": { "lodash": "^4.17.20", "react": "^18.0.0" },
                    "devDependencies": { "jest": "^29.7.0", "@types/node": "^20.0.0", "typescript": "^5.4.0", "eslint": "^9.0.0", "prettier": "^3.0.0" }
                }"#,
            ),
            (
                "@types/node",
                r#"{
                    "name": "app",
                    "dependencies": { "lodash": "^4.17.20", "react": "^18.0.0" },
                    "devDependencies": { "jest": "^29.0.0", "@types/node": "^22.0.0", "typescript": "^5.4.0", "eslint": "^9.0.0", "prettier": "^3.0.0" }
                }"#,
            ),
            (
                "typescript",
                r#"{
                    "name": "app",
                    "dependencies": { "lodash": "^4.17.20", "react": "^18.0.0" },
                    "devDependencies": { "jest": "^29.0.0", "@types/node": "^20.0.0", "typescript": "^5.6.0", "eslint": "^9.0.0", "prettier": "^3.0.0" }
                }"#,
            ),
        ] {
            fs::write(root.join("package.json"), updated_json).unwrap();
            let inv = evaluate_invalidation(
                root,
                &config,
                &graph,
                &resolver,
                Some(&detector),
                &pkg_changes,
                Some("HEAD"),
            );
            assert!(inv.run_all, "expected run_all for root bump of {dep_name}");
            let expected_reason =
                format!("Toolchain/test dependency updated in package.json: {dep_name}");
            assert_eq!(inv.reason.as_deref(), Some(expected_reason.as_str()));
        }

        // 2. Bumping unrelated unused devDependencies (eslint, prettier) triggers 0 tests.
        fs::write(
            root.join("package.json"),
            r#"{
                "name": "app",
                "dependencies": { "lodash": "^4.17.20", "react": "^18.0.0" },
                "devDependencies": { "jest": "^29.0.0", "@types/node": "^20.0.0", "typescript": "^5.4.0", "eslint": "^9.1.0", "prettier": "^3.3.0" }
            }"#,
        )
        .unwrap();
        let inv_unused = evaluate_invalidation(
            root,
            &config,
            &graph,
            &resolver,
            Some(&detector),
            &pkg_changes,
            Some("HEAD"),
        );
        assert!(!inv_unused.run_all);
        assert!(inv_unused.extra_affected_files.is_empty());
        assert_eq!(inv_unused.reason, None);

        // 3. Bumping dependencies.lodash STILL selectively triggers only lodash importers.
        fs::write(
            root.join("package.json"),
            r#"{
                "name": "app",
                "dependencies": { "lodash": "^4.17.21", "react": "^18.0.0" },
                "devDependencies": { "jest": "^29.0.0", "@types/node": "^20.0.0", "typescript": "^5.4.0", "eslint": "^9.0.0", "prettier": "^3.0.0" }
            }"#,
        )
        .unwrap();
        let inv_lodash = evaluate_invalidation(
            root,
            &config,
            &graph,
            &resolver,
            Some(&detector),
            &pkg_changes,
            Some("HEAD"),
        );
        assert!(!inv_lodash.run_all);
        assert_eq!(
            inv_lodash.extra_affected_files,
            HashSet::from([PathBuf::from("src/lodash_user.ts")])
        );
        assert_eq!(
            inv_lodash.reason.as_deref(),
            Some("Updated package dependencies: lodash")
        );

        let finder = AffectedTestFinder::new(&graph);
        let affected = finder.find_affected_with_options(
            &pkg_changes,
            &FindOptions {
                extra_affected_files: inv_lodash.extra_affected_files,
                trigger_reason: inv_lodash.reason,
                run_all: inv_lodash.run_all,
                ..Default::default()
            },
        );
        assert_eq!(
            affected.tests,
            vec![PathBuf::from("src/lodash_user.spec.ts")]
        );
    }

    #[test]
    fn test_toolchain_dev_dependency_bump_in_workspace_invalidates_only_owning_package() {
        let repo = init_repo();
        let root = repo.path();

        fs::write(
            root.join("package.json"),
            r#"{"name": "monorepo", "workspaces": ["packages/*"]}"#,
        )
        .unwrap();

        let ui_dir = root.join("packages/ui");
        let app_dir = root.join("packages/app");
        fs::create_dir_all(ui_dir.join("src")).unwrap();
        fs::create_dir_all(app_dir.join("src")).unwrap();

        fs::write(
            ui_dir.join("package.json"),
            r#"{
                "name": "@acme/ui",
                "devDependencies": {
                    "vitest": "^1.0.0"
                }
            }"#,
        )
        .unwrap();
        fs::write(ui_dir.join("src/button.ts"), "export const Button = 1;").unwrap();
        fs::write(
            ui_dir.join("src/button.test.ts"),
            "import { Button } from './button'; export const t = Button;",
        )
        .unwrap();

        fs::write(
            app_dir.join("package.json"),
            r#"{
                "name": "@acme/app",
                "devDependencies": {
                    "vitest": "^1.0.0"
                }
            }"#,
        )
        .unwrap();
        fs::write(app_dir.join("src/app.ts"), "export const App = 1;").unwrap();
        fs::write(
            app_dir.join("src/app.test.ts"),
            "import { App } from './app'; export const t = App;",
        )
        .unwrap();

        git_cmd(root, &["add", "."]);
        git_cmd(root, &["commit", "-m", "initial"]);

        // Bump devDependencies.vitest in packages/ui/package.json (no file directly imports vitest).
        fs::write(
            ui_dir.join("package.json"),
            r#"{
                "name": "@acme/ui",
                "devDependencies": {
                    "vitest": "^2.0.0"
                }
            }"#,
        )
        .unwrap();

        let config = Config::default();
        let graph = GraphBuilder::new(root.to_path_buf(), config.clone())
            .build()
            .unwrap();
        let resolver = PathResolver::new(root.to_path_buf());
        let detector = GitChangeDetector::new(root.to_path_buf()).unwrap();
        let changes = detector.detect_changes("HEAD").unwrap();

        let inv = evaluate_invalidation(
            root,
            &config,
            &graph,
            &resolver,
            Some(&detector),
            &changes,
            Some("HEAD"),
        );

        assert!(!inv.run_all);
        assert_eq!(inv.affected_packages, vec![PathBuf::from("packages/ui")]);
        assert_eq!(
            inv.reason.as_deref(),
            Some("Toolchain/test dependency updated in packages/ui/package.json: vitest")
        );
        assert!(
            inv.extra_affected_files
                .contains(&PathBuf::from("packages/ui/src/button.ts"))
        );
        assert!(
            inv.extra_affected_files
                .contains(&PathBuf::from("packages/ui/src/button.test.ts"))
        );
        assert!(
            !inv.extra_affected_files
                .contains(&PathBuf::from("packages/app/src/app.ts"))
        );
        assert!(
            !inv.extra_affected_files
                .contains(&PathBuf::from("packages/app/src/app.test.ts"))
        );

        let finder = AffectedTestFinder::new(&graph);
        let affected = finder.find_affected_with_options(
            &changes,
            &FindOptions {
                extra_affected_files: inv.extra_affected_files,
                trigger_reason: inv.reason,
                run_all: inv.run_all,
                ..Default::default()
            },
        );
        assert_eq!(
            affected.tests,
            vec![PathBuf::from("packages/ui/src/button.test.ts")]
        );
    }
}
