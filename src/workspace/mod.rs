use std::collections::HashMap;
use std::path::{Path, PathBuf};

use globset::{Glob, GlobMatcher};
use serde::{Deserialize, Serialize};

use crate::graph::DependencyGraph;
use crate::resolver::PathResolver;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspacePackage {
    pub name: String,
    pub rel_dir: PathBuf,
    pub abs_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerGroup {
    pub pattern: String,
    pub command_template: String,
    pub tests: Vec<PathBuf>,
}

/// Discovers workspace packages from the resolver, sorted deterministically by `rel_dir` then `name`.
pub fn discover_workspaces(root: &Path, resolver: &PathResolver) -> Vec<WorkspacePackage> {
    let mut packages: Vec<WorkspacePackage> = resolver
        .workspace_packages()
        .iter()
        .map(|(name, rel_dir)| {
            let norm_rel = DependencyGraph::normalize_rel_path(rel_dir);
            let abs_dir = if norm_rel.as_os_str().is_empty() || norm_rel == Path::new(".") {
                root.to_path_buf()
            } else {
                root.join(&norm_rel)
            };
            WorkspacePackage {
                name: name.clone(),
                rel_dir: norm_rel,
                abs_dir,
            }
        })
        .collect();

    packages.sort_by(|a, b| a.rel_dir.cmp(&b.rel_dir).then_with(|| a.name.cmp(&b.name)));
    packages
}

/// Maps affected file paths to the most specific (longest-prefix) enclosing workspace package.
/// Returns a deduplicated list sorted by `rel_dir`, then `name`.
pub fn map_affected_packages<'a>(
    affected_files: &[PathBuf],
    workspaces: &'a [WorkspacePackage],
) -> Vec<&'a WorkspacePackage> {
    if affected_files.is_empty() || workspaces.is_empty() {
        return Vec::new();
    }

    let normalized_workspaces: Vec<(&'a WorkspacePackage, PathBuf, PathBuf)> = workspaces
        .iter()
        .map(|ws| {
            (
                ws,
                DependencyGraph::normalize_rel_path(&ws.rel_dir),
                DependencyGraph::normalize_rel_path(&ws.abs_dir),
            )
        })
        .collect();

    let mut matched: Vec<&'a WorkspacePackage> = Vec::new();

    for file in affected_files {
        let norm_file = DependencyGraph::normalize_rel_path(file);
        if norm_file.as_os_str().is_empty() {
            continue;
        }

        let mut best: Option<(usize, usize, &'a WorkspacePackage)> = None;

        for (ws, norm_rel, norm_abs) in &normalized_workspaces {
            let specificity = if norm_file.is_absolute() {
                if !norm_abs.as_os_str().is_empty() && norm_file.starts_with(norm_abs) {
                    Some((norm_abs.components().count(), norm_abs.as_os_str().len()))
                } else {
                    None
                }
            } else if norm_rel.as_os_str().is_empty() || norm_rel == Path::new(".") {
                Some((0, 0))
            } else if norm_file.starts_with(norm_rel) {
                Some((norm_rel.components().count(), norm_rel.as_os_str().len()))
            } else {
                None
            };

            let Some((comp_count, byte_len)) = specificity else {
                continue;
            };

            let is_better = match best {
                None => true,
                Some((best_comps, best_len, best_ws)) => {
                    (comp_count, byte_len) > (best_comps, best_len)
                        || ((comp_count, byte_len) == (best_comps, best_len)
                            && (&ws.rel_dir, &ws.name) < (&best_ws.rel_dir, &best_ws.name))
                }
            };

            if is_better {
                best = Some((comp_count, byte_len, *ws));
            }
        }

        if let Some((_, _, ws)) = best {
            matched.push(ws);
        }
    }

    matched.sort_by(|a, b| a.rel_dir.cmp(&b.rel_dir).then_with(|| a.name.cmp(&b.name)));
    matched.dedup_by(|a, b| a.rel_dir == b.rel_dir && a.name == b.name);
    matched
}

struct CompiledRunner {
    pattern: String,
    command_template: String,
    matcher: GlobMatcher,
    prefix: Option<String>,
}

impl CompiledRunner {
    fn compile(pattern: &str, command_template: &str) -> Option<Self> {
        let norm = normalize_pattern(pattern);
        if norm.is_empty() {
            return None;
        }

        let has_wildcards = has_glob_wildcards(&norm);
        let glob = Glob::new(&norm).ok()?;
        let matcher = glob.compile_matcher();
        let prefix = if has_wildcards { None } else { Some(norm) };

        Some(Self {
            pattern: pattern.to_string(),
            command_template: command_template.to_string(),
            matcher,
            prefix,
        })
    }

    fn matches(&self, normalized_test_path: &str) -> bool {
        if let Some(ref prefix) = self.prefix {
            if prefix == "." {
                return !normalized_test_path.is_empty();
            }
            if normalized_test_path == prefix {
                return true;
            }
            if let Some(rest) = normalized_test_path.strip_prefix(prefix.as_str())
                && rest.starts_with('/')
            {
                return true;
            }
        }

        self.matcher.is_match(normalized_test_path)
    }
}

/// Groups test paths by configured runner patterns.
///
/// Patterns are evaluated in descending specificity order (longest pattern first, then
/// lexicographically) so more specific or nested workspace patterns take precedence over broader
/// globs. Returned runner groups are sorted deterministically by `pattern`, and test paths within
/// each group (and in the unmatched list) preserve their input order.
pub fn group_tests_by_runner(
    tests: &[PathBuf],
    runners: &HashMap<String, String>,
) -> (Vec<RunnerGroup>, Vec<PathBuf>) {
    if tests.is_empty() {
        return (Vec::new(), Vec::new());
    }
    if runners.is_empty() {
        return (Vec::new(), tests.to_vec());
    }

    let mut compiled: Vec<CompiledRunner> = runners
        .iter()
        .filter_map(|(pattern, cmd)| CompiledRunner::compile(pattern, cmd))
        .collect();

    // Match in deterministic specificity order: longest pattern first, then lexicographical.
    compiled.sort_by(|a, b| {
        b.pattern
            .len()
            .cmp(&a.pattern.len())
            .then_with(|| a.pattern.cmp(&b.pattern))
    });

    let mut grouped_tests: Vec<Vec<PathBuf>> = vec![Vec::new(); compiled.len()];
    let mut unmatched: Vec<PathBuf> = Vec::new();

    for test in tests {
        let norm_test = to_normalized_slash_string(test);
        if let Some((idx, _)) = compiled
            .iter()
            .enumerate()
            .find(|(_, runner)| runner.matches(&norm_test))
        {
            grouped_tests[idx].push(test.clone());
        } else {
            unmatched.push(test.clone());
        }
    }

    let mut groups: Vec<RunnerGroup> = compiled
        .into_iter()
        .zip(grouped_tests)
        .filter(|(_, bucket)| !bucket.is_empty())
        .map(|(runner, bucket)| RunnerGroup {
            pattern: runner.pattern,
            command_template: runner.command_template,
            tests: bucket,
        })
        .collect();

    groups.sort_by(|a, b| a.pattern.cmp(&b.pattern));

    (groups, unmatched)
}

fn has_glob_wildcards(pattern: &str) -> bool {
    pattern.contains(['*', '?', '[', ']', '{', '}'])
}

fn normalize_pattern(pattern: &str) -> String {
    let replaced = pattern.trim().replace('\\', "/");
    let mut s = replaced.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    if !has_glob_wildcards(s) && s.len() > 1 {
        s = s.trim_end_matches('/');
    }
    s.to_string()
}

fn to_normalized_slash_string(path: &Path) -> String {
    DependencyGraph::normalize_rel_path(path)
        .to_string_lossy()
        .replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_discover_workspaces_sorted_and_populated() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::write(
            root.join("package.json"),
            r#"{"name": "monorepo", "workspaces": ["packages/*", "apps/*"]}"#,
        )
        .unwrap();

        fs::create_dir_all(root.join("packages/ui")).unwrap();
        fs::write(
            root.join("packages/ui/package.json"),
            r#"{"name": "@acme/ui"}"#,
        )
        .unwrap();

        fs::create_dir_all(root.join("packages/core")).unwrap();
        fs::write(
            root.join("packages/core/package.json"),
            r#"{"name": "@acme/core"}"#,
        )
        .unwrap();

        fs::create_dir_all(root.join("apps/web")).unwrap();
        fs::write(
            root.join("apps/web/package.json"),
            r#"{"name": "@acme/web"}"#,
        )
        .unwrap();

        let resolver = PathResolver::new(root.to_path_buf());
        let workspaces = discover_workspaces(root, &resolver);

        assert_eq!(workspaces.len(), 3);
        assert_eq!(
            workspaces
                .iter()
                .map(|w| (w.name.as_str(), w.rel_dir.as_path()))
                .collect::<Vec<_>>(),
            vec![
                ("@acme/web", Path::new("apps/web")),
                ("@acme/core", Path::new("packages/core")),
                ("@acme/ui", Path::new("packages/ui")),
            ]
        );
        assert_eq!(workspaces[0].abs_dir, root.join("apps/web"));
        assert_eq!(workspaces[1].abs_dir, root.join("packages/core"));
        assert_eq!(workspaces[2].abs_dir, root.join("packages/ui"));
    }

    #[test]
    fn test_map_affected_packages_including_nested_and_prefix_boundaries() {
        let root = Path::new("/repo");
        let workspaces = vec![
            WorkspacePackage {
                name: "@acme/ui".to_string(),
                rel_dir: PathBuf::from("packages/ui"),
                abs_dir: root.join("packages/ui"),
            },
            WorkspacePackage {
                name: "@acme/ui-icons".to_string(),
                rel_dir: PathBuf::from("packages/ui/icons"),
                abs_dir: root.join("packages/ui/icons"),
            },
            WorkspacePackage {
                name: "@acme/ui-kit".to_string(),
                rel_dir: PathBuf::from("packages/ui-kit"),
                abs_dir: root.join("packages/ui-kit"),
            },
            WorkspacePackage {
                name: "@acme/api".to_string(),
                rel_dir: PathBuf::from("apps/api"),
                abs_dir: root.join("apps/api"),
            },
        ];

        let affected = vec![
            PathBuf::from("./packages/ui/icons/src/arrow.spec.ts"),
            PathBuf::from("packages/ui/icons/src/star.spec.ts"),
            PathBuf::from("packages\\ui-kit\\src\\button.spec.ts"),
            PathBuf::from("scripts/release.ts"),
        ];

        let mapped = map_affected_packages(&affected, &workspaces);
        let names: Vec<&str> = mapped.iter().map(|w| w.name.as_str()).collect();

        // Nested packages/ui/icons must win over packages/ui (not emit packages/ui),
        // packages/ui-kit must not match packages/ui, and results must be deduped & sorted
        // (Path::cmp is component-wise, so packages/ui/icons sorts before packages/ui-kit).
        assert_eq!(names, vec!["@acme/ui-icons", "@acme/ui-kit"]);

        // Now include a file directly under packages/ui as well.
        let affected_with_parent = vec![
            PathBuf::from("packages/ui/src/modal.spec.ts"),
            PathBuf::from("packages/ui/icons/src/arrow.spec.ts"),
            PathBuf::from("apps/api/src/server.spec.ts"),
        ];
        let mapped_parent = map_affected_packages(&affected_with_parent, &workspaces);
        let parent_names: Vec<&str> = mapped_parent.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(
            parent_names,
            vec!["@acme/api", "@acme/ui", "@acme/ui-icons"]
        );
    }

    #[test]
    fn test_group_tests_by_runner_multi_runner_split_and_unmatched() {
        let mut runners = HashMap::new();
        runners.insert(
            "packages/legacy".to_string(),
            "npx jest --runTestsByPath {}".to_string(),
        );
        runners.insert(
            "packages/web/**".to_string(),
            "npx vitest run {}".to_string(),
        );
        runners.insert(
            "**/*.e2e.ts".to_string(),
            "npx playwright test {}".to_string(),
        );

        let tests = vec![
            PathBuf::from("packages/web/src/b.spec.ts"),
            PathBuf::from("packages/legacy/src/old.test.ts"),
            PathBuf::from("packages/web/src/a.spec.ts"),
            PathBuf::from("e2e/checkout.e2e.ts"),
            PathBuf::from("packages/legacy-v2/src/new.test.ts"),
            PathBuf::from("tools/helper.spec.ts"),
        ];

        let (groups, unmatched) = group_tests_by_runner(&tests, &runners);

        // Groups are sorted deterministically by pattern.
        assert_eq!(
            groups
                .iter()
                .map(|g| g.pattern.as_str())
                .collect::<Vec<_>>(),
            vec!["**/*.e2e.ts", "packages/legacy", "packages/web/**"]
        );

        // Playwright group
        assert_eq!(groups[0].command_template, "npx playwright test {}");
        assert_eq!(groups[0].tests, vec![PathBuf::from("e2e/checkout.e2e.ts")]);

        // Jest group (prefix match must NOT match packages/legacy-v2)
        assert_eq!(groups[1].command_template, "npx jest --runTestsByPath {}");
        assert_eq!(
            groups[1].tests,
            vec![PathBuf::from("packages/legacy/src/old.test.ts")]
        );

        // Vitest group (preserves input order: b.spec.ts before a.spec.ts)
        assert_eq!(groups[2].command_template, "npx vitest run {}");
        assert_eq!(
            groups[2].tests,
            vec![
                PathBuf::from("packages/web/src/b.spec.ts"),
                PathBuf::from("packages/web/src/a.spec.ts"),
            ]
        );

        // Unmatched fallback preserves input order
        assert_eq!(
            unmatched,
            vec![
                PathBuf::from("packages/legacy-v2/src/new.test.ts"),
                PathBuf::from("tools/helper.spec.ts"),
            ]
        );
    }

    #[test]
    fn test_group_tests_by_runner_specificity_nested_override() {
        let mut runners = HashMap::new();
        runners.insert("packages/**".to_string(), "npx vitest run {}".to_string());
        runners.insert("packages/legacy/**".to_string(), "npx jest {}".to_string());
        runners.insert(
            "packages/legacy/e2e/**".to_string(),
            "npx playwright test {}".to_string(),
        );

        let tests = vec![
            PathBuf::from("packages/core/src/math.spec.ts"),
            PathBuf::from("packages/legacy/src/auth.test.ts"),
            PathBuf::from("packages/legacy/e2e/login.spec.ts"),
        ];

        let (groups, unmatched) = group_tests_by_runner(&tests, &runners);
        assert!(unmatched.is_empty());
        assert_eq!(groups.len(), 3);

        assert_eq!(groups[0].pattern, "packages/**");
        assert_eq!(
            groups[0].tests,
            vec![PathBuf::from("packages/core/src/math.spec.ts")]
        );

        assert_eq!(groups[1].pattern, "packages/legacy/**");
        assert_eq!(
            groups[1].tests,
            vec![PathBuf::from("packages/legacy/src/auth.test.ts")]
        );

        assert_eq!(groups[2].pattern, "packages/legacy/e2e/**");
        assert_eq!(
            groups[2].tests,
            vec![PathBuf::from("packages/legacy/e2e/login.spec.ts")]
        );
    }
}
