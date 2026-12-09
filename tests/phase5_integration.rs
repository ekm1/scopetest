use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;

use scopetest::affected::{AffectedTestFinder, WhyResult};
use scopetest::builder::GraphBuilder;
use scopetest::cache::CacheManager;
use scopetest::config::Config;
use scopetest::frontend::{FrontendRegistry, LanguageFrontend};
use scopetest::git::ChangeSet;
use scopetest::graph::{DependencyGraph, EdgeKind};
use scopetest::parser::{FileExports, ImportInfo, ImportType, ParseError, ParsedFile};
use scopetest::resolver::{PathResolver, ResolveOutcome};

fn scopetest_cmd() -> Command {
    assert_cmd::cargo::cargo_bin_cmd!("scopetest")
}

fn git_cmd(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("failed to execute git");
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

fn init_git_repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    git_cmd(dir.path(), &["init", "-b", "main"]);
    git_cmd(dir.path(), &["config", "user.email", "test@example.com"]);
    git_cmd(dir.path(), &["config", "user.name", "Test User"]);
    git_cmd(dir.path(), &["config", "commit.gpgsign", "false"]);
    dir
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(full, content).unwrap();
}

fn git_commit_all(dir: &Path, msg: &str) {
    git_cmd(dir, &["add", "-A"]);
    git_cmd(dir, &["commit", "-m", msg]);
}

fn stdout_str(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn test_phase5_coverage_map_catches_runtime_only_dependency_end_to_end() {
    let repo = init_git_repo();
    let root = repo.path();

    // `src/di_plugin.ts` is loaded dynamically via a DI container at runtime.
    // `src/di_plugin.spec.ts` has ZERO static import/require of `src/di_plugin.ts`.
    write_file(
        root,
        "src/di_plugin.ts",
        "export class DiPlugin {\n  execute(): string {\n    return 'v1';\n  }\n}\n",
    );
    write_file(
        root,
        "src/di_plugin.spec.ts",
        "declare function resolveFromContainer(token: string): { execute(): string };\nexport const testDiPlugin = () => resolveFromContainer('DI_PLUGIN').execute();\n",
    );
    write_file(
        root,
        "src/unrelated.spec.ts",
        "export const testUnrelated = () => 42;\n",
    );

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/di-plugin-update"]);

    // Modify the runtime-only plugin source.
    write_file(
        root,
        "src/di_plugin.ts",
        "export class DiPlugin {\n  execute(): string {\n    return 'v2';\n  }\n}\n",
    );

    // 1) Without --coverage-map: zero affected tests (no static edge exists).
    let out_no_cov = scopetest_cmd()
        .current_dir(root)
        .args(["affected"])
        .output()
        .unwrap();
    assert!(
        out_no_cov.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_no_cov.stderr)
    );
    let stdout_no_cov = stdout_str(&out_no_cov);
    assert!(
        stdout_no_cov.trim().is_empty(),
        "expected 0 affected tests without coverage map, got: {stdout_no_cov}"
    );

    // Without --coverage-map: stats lists `src/di_plugin.ts` as an orphan source.
    let stats_no_cov = scopetest_cmd()
        .current_dir(root)
        .args(["stats", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        stats_no_cov.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&stats_no_cov.stderr)
    );
    let stats_no_cov_json: Value = serde_json::from_slice(&stats_no_cov.stdout).unwrap();
    let orphans_before = stats_no_cov_json["orphan_sources"]
        .as_array()
        .expect("orphan_sources should be an array");
    assert!(
        orphans_before
            .iter()
            .any(|v| v.as_str() == Some("src/di_plugin.ts")),
        "expected src/di_plugin.ts in orphan_sources before coverage map, got: {stats_no_cov_json}"
    );

    // Write per-test coverage map JSON in a separate TempDir so it does not pollute git status.
    let cov_dir = TempDir::new().unwrap();
    let cov_path = cov_dir.path().join("coverage-map.json");
    let cov_payload = serde_json::json!({
        "src/di_plugin.spec.ts": ["src/di_plugin.ts"]
    });
    fs::write(
        &cov_path,
        serde_json::to_string_pretty(&cov_payload).unwrap(),
    )
    .unwrap();

    // 2) `scopetest affected --coverage-map <cov.json>` selects `src/di_plugin.spec.ts` only.
    let out_with_cov = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--coverage-map"])
        .arg(&cov_path)
        .output()
        .unwrap();
    assert!(
        out_with_cov.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_with_cov.stderr)
    );
    let stdout_with_cov = stdout_str(&out_with_cov);
    assert!(
        stdout_with_cov.contains("src/di_plugin.spec.ts"),
        "expected src/di_plugin.spec.ts to be selected with coverage map, got: {stdout_with_cov}"
    );
    assert!(
        !stdout_with_cov.contains("src/unrelated.spec.ts"),
        "unexpected src/unrelated.spec.ts in output: {stdout_with_cov}"
    );

    // 3) `scopetest why src/di_plugin.spec.ts --coverage-map <cov.json>` reports IS affected with runtime edge path.
    let why_out = scopetest_cmd()
        .current_dir(root)
        .args(["why", "src/di_plugin.spec.ts", "--coverage-map"])
        .arg(&cov_path)
        .output()
        .unwrap();
    assert!(
        why_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&why_out.stderr)
    );
    let why_stdout = stdout_str(&why_out);
    assert!(
        why_stdout.contains("IS affected"),
        "expected 'IS affected' in why output, got: {why_stdout}"
    );
    assert!(
        why_stdout.contains("src/di_plugin.spec.ts → src/di_plugin.ts"),
        "expected dependency path in why output, got: {why_stdout}"
    );

    // 4) `scopetest stats --coverage-map <cov.json> -f json` removes orphan & reports reachable_tests >= 1.
    let stats_with_cov = scopetest_cmd()
        .current_dir(root)
        .args(["stats", "--coverage-map"])
        .arg(&cov_path)
        .args(["-f", "json"])
        .output()
        .unwrap();
    assert!(
        stats_with_cov.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&stats_with_cov.stderr)
    );
    let stats_with_cov_json: Value = serde_json::from_slice(&stats_with_cov.stdout).unwrap();
    let orphans_after = stats_with_cov_json["orphan_sources"]
        .as_array()
        .expect("orphan_sources should be an array");
    assert!(
        !orphans_after
            .iter()
            .any(|v| v.as_str() == Some("src/di_plugin.ts")),
        "did not expect src/di_plugin.ts in orphan_sources with coverage map, got: {stats_with_cov_json}"
    );
    let blast_entries = stats_with_cov_json["top_blast_radius"]
        .as_array()
        .expect("top_blast_radius should be an array");
    let di_entry = blast_entries
        .iter()
        .find(|entry| entry["path"].as_str() == Some("src/di_plugin.ts"))
        .unwrap_or_else(|| {
            panic!("expected src/di_plugin.ts in top_blast_radius, got: {stats_with_cov_json}")
        });
    assert!(
        di_entry["reachable_tests"].as_u64().unwrap_or(0) >= 1,
        "expected reachable_tests >= 1 for src/di_plugin.ts, got: {di_entry}"
    );

    // 5) `scopetest impact --coverage-map <cov.json>` includes `src/di_plugin.spec.ts`.
    let impact_out = scopetest_cmd()
        .current_dir(root)
        .args(["impact", "--coverage-map"])
        .arg(&cov_path)
        .output()
        .unwrap();
    assert!(
        impact_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&impact_out.stderr)
    );
    let impact_stdout = stdout_str(&impact_out);
    assert!(
        impact_stdout.contains("src/di_plugin.spec.ts"),
        "expected src/di_plugin.spec.ts in impact output, got: {impact_stdout}"
    );
    assert!(
        !impact_stdout.contains("src/unrelated.spec.ts"),
        "unexpected src/unrelated.spec.ts in impact output: {impact_stdout}"
    );

    // 6) `scopetest verify --baseline-file <baseline> --coverage-map <cov.json>` passes against baseline.
    let baseline_path = cov_dir.path().join("baseline.txt");
    fs::write(&baseline_path, "src/di_plugin.spec.ts\n").unwrap();
    let verify_out = scopetest_cmd()
        .current_dir(root)
        .args(["verify", "--baseline-file"])
        .arg(&baseline_path)
        .arg("--coverage-map")
        .arg(&cov_path)
        .args(["-f", "json"])
        .output()
        .unwrap();
    assert!(
        verify_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&verify_out.stderr)
    );
    let verify_json: Value = serde_json::from_slice(&verify_out.stdout).unwrap();
    assert_eq!(verify_json["passed"], Value::Bool(true));
}

#[test]
fn test_phase5_v8_coverage_map_and_build_cache_persistence() {
    let repo = init_git_repo();
    let root = repo.path();
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());

    write_file(
        root,
        "src/plugin.ts",
        "export const runPlugin = () => 'v1';\n",
    );
    write_file(
        root,
        "src/unexecuted.ts",
        "export const unusedPlugin = () => 'never';\n",
    );
    // Zero static imports of `src/plugin.ts` or `src/unexecuted.ts`.
    write_file(
        root,
        "src/plugin.spec.ts",
        "export const testPlugin = () => true;\n",
    );
    write_file(
        root,
        "src/other.spec.ts",
        "export const testOther = () => true;\n",
    );

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/v8-coverage"]);

    let norm_root = DependencyGraph::normalize_rel_path(&canon_root);
    let root_str = norm_root.to_string_lossy();
    let file_prefix = if root_str.starts_with('/') {
        format!("file://{root_str}")
    } else {
        format!("file:///{root_str}")
    };

    // Write V8 coverage JSON in a separate TempDir.
    let cov_dir = TempDir::new().unwrap();
    let v8_cov_path = cov_dir.path().join("v8-coverage.json");
    let v8_payload = serde_json::json!({
        "test": "src/plugin.spec.ts",
        "result": [
            {
                "url": format!("{file_prefix}/src/plugin.ts"),
                "functions": [
                    { "ranges": [{ "startOffset": 0, "endOffset": 36, "count": 1 }] }
                ]
            },
            {
                "url": format!("{file_prefix}/src/unexecuted.ts"),
                "functions": [
                    { "ranges": [{ "startOffset": 0, "endOffset": 42, "count": 0 }] }
                ]
            },
            {
                "url": "node:internal/modules/cjs/loader",
                "functions": [
                    { "ranges": [{ "startOffset": 0, "endOffset": 10, "count": 5 }] }
                ]
            }
        ]
    });
    fs::write(
        &v8_cov_path,
        serde_json::to_string_pretty(&v8_payload).unwrap(),
    )
    .unwrap();

    // Build and persist graph with V8 coverage edges into `.scopetest/cache.bin`.
    let build_out = scopetest_cmd()
        .current_dir(root)
        .args(["build", "--coverage-map"])
        .arg(&v8_cov_path)
        .output()
        .unwrap();
    assert!(
        build_out.status.success(),
        "build --coverage-map failed:\nstderr: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );
    assert!(
        root.join(".scopetest/cache.bin").is_file(),
        "expected .scopetest/cache.bin to exist after build"
    );

    // Inspect persisted cache directly to verify EdgeKind::RuntimeCoverage was serialized.
    let cached_graph = CacheManager::new(&canon_root)
        .load(None)
        .expect("cache load should succeed")
        .expect("cached graph should exist");
    let spec_id = cached_graph
        .get_file_id(Path::new("src/plugin.spec.ts"))
        .expect("plugin.spec.ts should be in cached graph");
    let plugin_id = cached_graph
        .get_file_id(Path::new("src/plugin.ts"))
        .expect("plugin.ts should be in cached graph");
    let unexecuted_id = cached_graph
        .get_file_id(Path::new("src/unexecuted.ts"))
        .expect("unexecuted.ts should be in cached graph");

    let edge_idx = cached_graph
        .inner_graph()
        .find_edge(spec_id, plugin_id)
        .expect("expected persisted runtime coverage edge from plugin.spec.ts to plugin.ts");
    let edge_data = cached_graph
        .inner_graph()
        .edge_weight(edge_idx)
        .expect("edge weight should exist");
    assert_eq!(edge_data.kind, EdgeKind::RuntimeCoverage);
    assert!(
        cached_graph
            .inner_graph()
            .find_edge(spec_id, unexecuted_id)
            .is_none(),
        "V8 entry with count=0 must not produce a coverage edge"
    );

    // Edit `src/plugin.ts` and run `scopetest affected` WITHOUT `--coverage-map`.
    write_file(
        root,
        "src/plugin.ts",
        "export const runPlugin = () => 'v2-changed';\n",
    );
    let affected_out = scopetest_cmd()
        .current_dir(root)
        .args(["affected"])
        .output()
        .unwrap();
    assert!(
        affected_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&affected_out.stderr)
    );
    let affected_stdout = stdout_str(&affected_out);
    assert!(
        affected_stdout.contains("src/plugin.spec.ts"),
        "expected cached RuntimeCoverage edge to select src/plugin.spec.ts without --coverage-map, got: {affected_stdout}"
    );
    assert!(
        !affected_stdout.contains("src/other.spec.ts"),
        "unexpected src/other.spec.ts in output: {affected_stdout}"
    );

    // Confirm unexecuted script (count=0) still selects no tests.
    let unexec_out = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--files", "src/unexecuted.ts"])
        .output()
        .unwrap();
    assert!(unexec_out.status.success());
    let unexec_stdout = stdout_str(&unexec_out);
    assert!(
        unexec_stdout.trim().is_empty(),
        "expected 0 affected tests for count=0 V8 file, got: {unexec_stdout}"
    );
}

struct MockPyFrontend {
    root: PathBuf,
    extensions: Vec<String>,
}

impl MockPyFrontend {
    fn new(root: PathBuf) -> Self {
        let canonical_root = fs::canonicalize(&root).unwrap_or(root);
        Self {
            root: canonical_root,
            extensions: vec![".py".to_string()],
        }
    }

    fn to_project_relative(&self, abs_candidate: &Path) -> Option<PathBuf> {
        if let Ok(rel) = abs_candidate.strip_prefix(&self.root) {
            return Some(DependencyGraph::normalize_rel_path(rel));
        }
        let canon = fs::canonicalize(abs_candidate).ok()?;
        let rel = canon.strip_prefix(&self.root).ok()?;
        Some(DependencyGraph::normalize_rel_path(rel))
    }

    fn resolve_module_in_dir(&self, base_dir: &Path, dotted_mod: &str) -> Option<PathBuf> {
        if dotted_mod.is_empty() {
            let init_file = base_dir.join("__init__.py");
            return init_file
                .is_file()
                .then(|| self.to_project_relative(&init_file))
                .flatten();
        }

        let mut mod_path = base_dir.to_path_buf();
        for seg in dotted_mod.split('.') {
            if !seg.is_empty() {
                mod_path.push(seg);
            }
        }

        let py_file = mod_path.with_extension("py");
        if py_file.is_file() {
            return self.to_project_relative(&py_file);
        }

        let pkg_init = mod_path.join("__init__.py");
        if pkg_init.is_file() {
            return self.to_project_relative(&pkg_init);
        }

        None
    }
}

impl LanguageFrontend for MockPyFrontend {
    fn name(&self) -> &'static str {
        "mock-python"
    }

    fn extensions(&self) -> &[String] {
        &self.extensions
    }

    fn parse_file(&self, _rel_path: &Path, source: &str) -> Result<ParsedFile, ParseError> {
        let mut imports = Vec::new();

        for raw_line in source.lines() {
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }

            if let Some(rest) = line.strip_prefix("from ")
                && let Some((module_part, names_part)) = rest.split_once(" import ")
            {
                let module = module_part.trim();
                let named_imports: Vec<String> = names_part
                    .split(',')
                    .map(|item| item.split(" as ").next().unwrap_or("").trim().to_string())
                    .filter(|name| !name.is_empty() && name != "*")
                    .collect();
                let is_namespace = names_part.trim() == "*";
                imports.push(ImportInfo {
                    source: module.to_string(),
                    import_type: ImportType::StaticImport,
                    named_imports,
                    type_only_named_imports: Vec::new(),
                    is_namespace,
                    has_default: false,
                    is_type_only: false,
                    span: (0, 0),
                });
            } else if let Some(rest) = line.strip_prefix("import ") {
                for item in rest.split(',') {
                    let module = item.split(" as ").next().unwrap_or("").trim();
                    if !module.is_empty() {
                        imports.push(ImportInfo {
                            source: module.to_string(),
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
            }
        }

        Ok(ParsedFile {
            imports,
            exports: FileExports::default(),
            warnings: Vec::new(),
            framework_assets: Vec::new(),
            recovered: false,
        })
    }

    fn resolve_import(&self, from_abs: &Path, specifier: &str) -> ResolveOutcome {
        let from_dir = from_abs.parent().unwrap_or(&self.root);

        if specifier.starts_with('.') {
            let dots = specifier.bytes().take_while(|&b| b == b'.').count();
            let rest = &specifier[dots..];
            let mut base_dir = from_dir.to_path_buf();
            for _ in 1..dots {
                if let Some(parent) = base_dir.parent() {
                    base_dir = parent.to_path_buf();
                }
            }
            if let Some(rel) = self.resolve_module_in_dir(&base_dir, rest) {
                return ResolveOutcome::Internal(rel);
            }
            return ResolveOutcome::Unresolved(specifier.to_string());
        }

        if let Some(rel) = self.resolve_module_in_dir(from_dir, specifier) {
            return ResolveOutcome::Internal(rel);
        }
        if let Some(rel) = self.resolve_module_in_dir(&self.root, specifier) {
            return ResolveOutcome::Internal(rel);
        }

        ResolveOutcome::External(specifier.to_string())
    }

    fn is_barrel_filename(&self, path: &Path) -> bool {
        path.file_name().and_then(|n| n.to_str()) == Some("__init__.py")
    }
}

#[test]
fn test_phase5_custom_language_frontend_with_graph_builder() {
    let temp = TempDir::new().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap_or_else(|_| temp.path().to_path_buf());

    // Python dependency chain: py_app_test.py -> py_app.py -> py_lib.py
    write_file(
        &root,
        "src/py_lib.py",
        "def compute(x):\n    return x * 2\n",
    );
    write_file(
        &root,
        "src/py_app.py",
        "from .py_lib import compute\n\ndef run(x):\n    return compute(x) + 1\n",
    );
    write_file(
        &root,
        "src/py_app_test.py",
        "import py_app\nimport pytest\n\ndef test_run():\n    assert py_app.run(2) == 5\n",
    );
    write_file(
        &root,
        "src/py_unrelated_test.py",
        "def test_unrelated():\n    assert True\n",
    );

    // TypeScript dependency chain: ts_app.spec.ts -> ts_app.ts -> ts_lib.ts
    write_file(
        &root,
        "src/ts_lib.ts",
        "export const double = (n: number) => n * 2;\n",
    );
    write_file(
        &root,
        "src/ts_app.ts",
        "import { double } from './ts_lib';\nexport const runTs = (n: number) => double(n) + 1;\n",
    );
    write_file(
        &root,
        "src/ts_app.spec.ts",
        "import { runTs } from './ts_app';\nexport const testTs = () => runTs(2);\n",
    );
    write_file(
        &root,
        "src/ts_unrelated.spec.ts",
        "export const testUnrelated = () => 1;\n",
    );

    let mut config = Config {
        test_patterns: vec!["**/*_test.py".to_string(), "**/*.spec.ts".to_string()],
        ..Config::default()
    };
    config.compile().unwrap();

    let resolver = Arc::new(PathResolver::with_extensions(
        root.clone(),
        config.extensions.clone(),
        config.asset_extensions.clone(),
    ));
    let mut registry = FrontendRegistry::with_default_js_ts(Arc::clone(&resolver), &config);
    registry.register(Arc::new(MockPyFrontend::new(root.clone())));

    let builder = GraphBuilder::with_registry(root.clone(), config, resolver, registry);
    let graph = builder
        .build()
        .expect("mixed TS + Python graph should build");

    assert!(graph.contains_file(Path::new("src/py_lib.py")));
    assert!(graph.contains_file(Path::new("src/py_app.py")));
    assert!(graph.contains_file(Path::new("src/py_app_test.py")));
    assert!(graph.contains_file(Path::new("src/ts_lib.ts")));
    assert!(graph.contains_file(Path::new("src/ts_app.ts")));
    assert!(graph.contains_file(Path::new("src/ts_app.spec.ts")));

    let finder = AffectedTestFinder::new(&graph);

    // 1) Changing `src/py_lib.py` affects `src/py_app_test.py` (and NOT TS or unrelated tests).
    let py_changes = ChangeSet::from_files(&root, vec![PathBuf::from("src/py_lib.py")]);
    let py_affected = finder.find_affected(&py_changes);
    assert_eq!(py_affected.tests, vec![PathBuf::from("src/py_app_test.py")]);
    assert!(
        py_affected
            .sources
            .contains(&PathBuf::from("src/py_lib.py"))
    );
    assert!(
        py_affected
            .sources
            .contains(&PathBuf::from("src/py_app.py"))
    );
    assert!(
        !py_affected
            .sources
            .contains(&PathBuf::from("src/ts_lib.ts"))
    );

    // Verify full Python dependency path via `explain_why`.
    let py_why = finder.explain_why(Path::new("src/py_app_test.py"), &py_changes, false, false);
    match py_why {
        WhyResult::Affected(paths) => {
            assert_eq!(paths.len(), 1);
            assert_eq!(
                paths[0].format(),
                "src/py_app_test.py → src/py_app.py → src/py_lib.py"
            );
        }
        other => panic!("expected Affected why result for py_app_test.py, got: {other:?}"),
    }

    // 2) Changing `src/ts_lib.ts` affects `src/ts_app.spec.ts` (and NOT Python or unrelated tests).
    let ts_changes = ChangeSet::from_files(&root, vec![PathBuf::from("src/ts_lib.ts")]);
    let ts_affected = finder.find_affected(&ts_changes);
    assert_eq!(ts_affected.tests, vec![PathBuf::from("src/ts_app.spec.ts")]);
    assert!(
        ts_affected
            .sources
            .contains(&PathBuf::from("src/ts_lib.ts"))
    );
    assert!(
        ts_affected
            .sources
            .contains(&PathBuf::from("src/ts_app.ts"))
    );
    assert!(
        !ts_affected
            .sources
            .contains(&PathBuf::from("src/py_lib.py"))
    );
}
