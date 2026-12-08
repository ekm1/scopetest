use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;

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

fn non_empty_lines(s: &str) -> Vec<String> {
    s.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(not(windows))]
fn append_paths_cmd(log_file: &Path) -> String {
    let escaped = log_file.to_string_lossy().replace('\'', "'\\''");
    format!("for f in {{}}; do printf '%s\\n' \"$f\" >> '{escaped}'; done")
}

#[cfg(windows)]
fn append_paths_cmd(log_file: &Path) -> String {
    let path = log_file.to_string_lossy();
    format!("echo {{}} >> \"{path}\"")
}

#[test]
fn test_phase4_order_distance_and_sharding_with_timings() {
    let repo = init_git_repo();
    let root = repo.path();

    // Dependency chain:
    //   src/core.ts <- src/direct.spec.ts (distance 1)
    //   src/core.ts <- src/mid.ts <- src/mid.spec.ts (distance 2)
    //   src/core.ts <- src/mid.ts <- src/top.ts <- src/deep.spec.ts (distance 3)
    //   src/core.ts <- src/mid.ts <- src/top.ts <- src/aaa_deep.spec.ts (distance 3, alphabetically first)
    write_file(root, "src/core.ts", "export const core = 1;\n");
    write_file(
        root,
        "src/mid.ts",
        "import { core } from './core';\nexport const mid = core + 1;\n",
    );
    write_file(
        root,
        "src/top.ts",
        "import { mid } from './mid';\nexport const top = mid + 1;\n",
    );
    write_file(
        root,
        "src/direct.spec.ts",
        "import { core } from './core';\nexport const tDirect = core;\n",
    );
    write_file(
        root,
        "src/mid.spec.ts",
        "import { mid } from './mid';\nexport const tMid = mid;\n",
    );
    write_file(
        root,
        "src/deep.spec.ts",
        "import { top } from './top';\nexport const tDeep = top;\n",
    );
    write_file(
        root,
        "src/aaa_deep.spec.ts",
        "import { top } from './top';\nexport const tAaaDeep = top;\n",
    );

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/order-shard"]);
    write_file(root, "src/core.ts", "export const core = 2;\n");

    let expected_all: BTreeSet<String> = [
        "src/aaa_deep.spec.ts",
        "src/deep.spec.ts",
        "src/direct.spec.ts",
        "src/mid.spec.ts",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();

    // 1) `--order alpha` puts `src/aaa_deep.spec.ts` first
    let out_alpha = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--order", "alpha", "-f", "list"])
        .output()
        .unwrap();
    assert!(
        out_alpha.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_alpha.stderr)
    );
    let alpha_lines = non_empty_lines(&stdout_str(&out_alpha));
    assert_eq!(
        alpha_lines,
        [
            "src/aaa_deep.spec.ts",
            "src/deep.spec.ts",
            "src/direct.spec.ts",
            "src/mid.spec.ts",
        ]
    );

    // 2) `--order distance` puts distance 1 first, then distance 2, then distance 3
    let out_dist = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--order", "distance", "-f", "list"])
        .output()
        .unwrap();
    assert!(
        out_dist.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_dist.stderr)
    );
    let dist_lines = non_empty_lines(&stdout_str(&out_dist));
    assert_eq!(
        dist_lines,
        [
            "src/direct.spec.ts",
            "src/mid.spec.ts",
            "src/aaa_deep.spec.ts",
            "src/deep.spec.ts",
        ]
    );

    // 3) `--shard 1/2` and `--shard 2/2` partition all 4 tests disjointly
    let out_s1 = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--shard", "1/2", "-f", "list"])
        .output()
        .unwrap();
    assert!(
        out_s1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_s1.stderr)
    );
    let out_s2 = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--shard", "2/2", "-f", "list"])
        .output()
        .unwrap();
    assert!(
        out_s2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_s2.stderr)
    );

    let set1: BTreeSet<String> = non_empty_lines(&stdout_str(&out_s1)).into_iter().collect();
    let set2: BTreeSet<String> = non_empty_lines(&stdout_str(&out_s2)).into_iter().collect();
    assert!(!set1.is_empty(), "shard 1/2 should not be empty");
    assert!(!set2.is_empty(), "shard 2/2 should not be empty");
    assert!(
        set1.is_disjoint(&set2),
        "shards must be disjoint: {set1:?} vs {set2:?}"
    );
    let union: BTreeSet<String> = set1.union(&set2).cloned().collect();
    assert_eq!(union, expected_all);

    // 4) Jest JSON timing report in a separate TempDir -> LPT balances 5000ms vs 3x1000ms
    let timing_dir = TempDir::new().unwrap();
    let canon_root = fs::canonicalize(root).unwrap();
    let jest_report = timing_dir.path().join("jest-timings.json");
    let jest_payload = serde_json::json!({
        "testResults": [
            {
                "name": canon_root.join("src/direct.spec.ts").to_string_lossy(),
                "perfStats": { "runtime": 5000 }
            },
            {
                "name": canon_root.join("src/mid.spec.ts").to_string_lossy(),
                "perfStats": { "runtime": 1000 }
            },
            {
                "name": canon_root.join("src/deep.spec.ts").to_string_lossy(),
                "perfStats": { "runtime": 1000 }
            },
            {
                "name": canon_root.join("src/aaa_deep.spec.ts").to_string_lossy(),
                "perfStats": { "runtime": 1000 }
            }
        ]
    });
    fs::write(
        &jest_report,
        serde_json::to_string_pretty(&jest_payload).unwrap(),
    )
    .unwrap();

    let out_jest_s1 = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--shard", "1/2", "--timing-report"])
        .arg(&jest_report)
        .args(["-f", "list"])
        .output()
        .unwrap();
    assert!(
        out_jest_s1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_jest_s1.stderr)
    );
    let out_jest_s2 = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--shard", "2/2", "--timing-report"])
        .arg(&jest_report)
        .args(["-f", "list"])
        .output()
        .unwrap();
    assert!(
        out_jest_s2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_jest_s2.stderr)
    );

    let jest_s1 = non_empty_lines(&stdout_str(&out_jest_s1));
    let jest_s2 = non_empty_lines(&stdout_str(&out_jest_s2));
    let jest_set1: BTreeSet<String> = jest_s1.iter().cloned().collect();
    let jest_set2: BTreeSet<String> = jest_s2.iter().cloned().collect();
    assert!(jest_set1.is_disjoint(&jest_set2));
    assert_eq!(
        jest_set1
            .union(&jest_set2)
            .cloned()
            .collect::<BTreeSet<_>>(),
        expected_all
    );
    assert!(
        (jest_s1 == ["src/direct.spec.ts"] && jest_s2.len() == 3)
            || (jest_s2 == ["src/direct.spec.ts"] && jest_s1.len() == 3),
        "expected LPT to isolate direct.spec.ts (5000ms) from the 3x1000ms tests, got s1={jest_s1:?}, s2={jest_s2:?}"
    );

    // 5) JUnit XML timing report also LPT-balances cleanly
    let junit_report = timing_dir.path().join("junit-timings.xml");
    fs::write(
        &junit_report,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites>
  <testsuite name="src/direct.spec.ts" file="src/direct.spec.ts" time="5.0">
    <testcase classname="direct" name="slow suite" time="5.0" />
  </testsuite>
  <testsuite name="src/mid.spec.ts" file="src/mid.spec.ts" time="1.0">
    <testcase classname="mid" name="fast suite" time="1.0" />
  </testsuite>
  <testsuite name="src/deep.spec.ts" file="src/deep.spec.ts" time="1.0">
    <testcase classname="deep" name="fast suite" time="1.0" />
  </testsuite>
  <testsuite name="src/aaa_deep.spec.ts" file="src/aaa_deep.spec.ts" time="1.0">
    <testcase classname="aaa_deep" name="fast suite" time="1.0" />
  </testsuite>
</testsuites>
"#,
    )
    .unwrap();

    let out_junit_s1 = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--shard", "1/2", "--timing-report"])
        .arg(&junit_report)
        .args(["-f", "list"])
        .output()
        .unwrap();
    assert!(
        out_junit_s1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_junit_s1.stderr)
    );
    let out_junit_s2 = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--shard", "2/2", "--timing-report"])
        .arg(&junit_report)
        .args(["-f", "list"])
        .output()
        .unwrap();
    assert!(
        out_junit_s2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_junit_s2.stderr)
    );

    let junit_s1 = non_empty_lines(&stdout_str(&out_junit_s1));
    let junit_s2 = non_empty_lines(&stdout_str(&out_junit_s2));
    let junit_set1: BTreeSet<String> = junit_s1.iter().cloned().collect();
    let junit_set2: BTreeSet<String> = junit_s2.iter().cloned().collect();
    assert!(junit_set1.is_disjoint(&junit_set2));
    assert_eq!(
        junit_set1
            .union(&junit_set2)
            .cloned()
            .collect::<BTreeSet<_>>(),
        expected_all
    );
    assert!(
        (junit_s1 == ["src/direct.spec.ts"] && junit_s2.len() == 3)
            || (junit_s2 == ["src/direct.spec.ts"] && junit_s1.len() == 3),
        "expected JUnit LPT to isolate direct.spec.ts (5.0s) from the 3x1.0s tests, got s1={junit_s1:?}, s2={junit_s2:?}"
    );
}

#[test]
fn test_phase4_packages_mode_and_multi_runner_execution() {
    let repo = init_git_repo();
    let root = repo.path();
    let logs_dir = TempDir::new().unwrap();
    let legacy_log = logs_dir.path().join("legacy_runner.log");
    let core_log = logs_dir.path().join("core_runner.log");

    write_file(
        root,
        "package.json",
        r#"{"name": "monorepo", "workspaces": ["packages/*"]}"#,
    );

    let rc_json = serde_json::json!({
        "runners": {
            "packages/legacy/**": append_paths_cmd(&legacy_log),
            "packages/core/**": append_paths_cmd(&core_log)
        }
    });
    write_file(
        root,
        ".scopetestrc.json",
        &serde_json::to_string_pretty(&rc_json).unwrap(),
    );

    // @acme/core
    write_file(
        root,
        "packages/core/package.json",
        r#"{"name": "@acme/core", "main": "src/index.ts"}"#,
    );
    write_file(
        root,
        "packages/core/src/shared.ts",
        "export const sharedValue = 1;\n",
    );
    write_file(
        root,
        "packages/core/src/index.ts",
        "export { sharedValue } from './shared';\n",
    );
    write_file(
        root,
        "packages/core/src/core.spec.ts",
        "import { sharedValue } from './shared';\nexport const tCore = sharedValue;\n",
    );

    // @acme/legacy depends on @acme/core
    write_file(
        root,
        "packages/legacy/package.json",
        r#"{"name": "@acme/legacy", "main": "src/index.ts"}"#,
    );
    write_file(
        root,
        "packages/legacy/src/adapter.ts",
        "import { sharedValue } from '@acme/core';\nexport const adapted = sharedValue + 1;\n",
    );
    write_file(
        root,
        "packages/legacy/src/legacy_a.test.ts",
        "import { adapted } from './adapter';\nexport const tLegacyA = adapted;\n",
    );
    write_file(
        root,
        "packages/legacy/src/legacy_b.test.ts",
        "import { adapted } from './adapter';\nexport const tLegacyB = adapted * 2;\n",
    );

    // @acme/unrelated has no dependency on @acme/core
    write_file(
        root,
        "packages/unrelated/package.json",
        r#"{"name": "@acme/unrelated", "main": "src/index.ts"}"#,
    );
    write_file(
        root,
        "packages/unrelated/src/other.ts",
        "export const other = 42;\n",
    );
    write_file(
        root,
        "packages/unrelated/src/unrelated.spec.ts",
        "import { other } from './other';\nexport const tUnrelated = other;\n",
    );

    git_commit_all(root, "initial monorepo");
    git_cmd(root, &["checkout", "-b", "feat/monorepo-runners"]);

    // Edit shared file in @acme/core affecting both core and legacy tests
    write_file(
        root,
        "packages/core/src/shared.ts",
        "export const sharedValue = 2;\n",
    );

    // 1) `scopetest affected --packages` outputs @acme/core and @acme/legacy (not @acme/unrelated)
    let out_pkgs = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--packages"])
        .output()
        .unwrap();
    assert!(
        out_pkgs.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_pkgs.stderr)
    );
    let s_pkgs = stdout_str(&out_pkgs);
    let pkg_tokens: Vec<&str> = s_pkgs.split_whitespace().collect();
    assert_eq!(
        pkg_tokens,
        ["@acme/core", "@acme/legacy"],
        "unexpected --packages output: {s_pkgs}"
    );
    assert!(!s_pkgs.contains("@acme/unrelated"), "got: {s_pkgs}");

    // 2) `scopetest affected -f json` includes `"packages": ["@acme/core", "@acme/legacy"]`
    let out_json = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_json.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out_json.stdout).unwrap();
    assert_eq!(
        parsed["packages"],
        serde_json::json!(["@acme/core", "@acme/legacy"]),
        "got json: {parsed}"
    );

    // 3) `scopetest affected --run-workspace-runners` dispatches each package's tests to its own runner
    let out_run = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--run-workspace-runners"])
        .output()
        .unwrap();
    assert!(
        out_run.status.success(),
        "multi-runner execution failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out_run.stdout),
        String::from_utf8_lossy(&out_run.stderr)
    );

    let legacy_contents = fs::read_to_string(&legacy_log)
        .expect("legacy runner should have created its marker log file");
    let core_contents =
        fs::read_to_string(&core_log).expect("core runner should have created its marker log file");

    assert!(
        legacy_contents.contains("packages/legacy/src/legacy_a.test.ts"),
        "legacy log missing legacy_a: {legacy_contents}"
    );
    assert!(
        legacy_contents.contains("packages/legacy/src/legacy_b.test.ts"),
        "legacy log missing legacy_b: {legacy_contents}"
    );
    assert!(
        !legacy_contents.contains("packages/core/src/core.spec.ts"),
        "legacy runner should not receive core tests: {legacy_contents}"
    );
    assert!(
        !legacy_contents.contains("packages/unrelated/src/unrelated.spec.ts"),
        "legacy runner should not receive unrelated tests: {legacy_contents}"
    );

    assert!(
        core_contents.contains("packages/core/src/core.spec.ts"),
        "core log missing core.spec.ts: {core_contents}"
    );
    assert!(
        !core_contents.contains("packages/legacy/src/legacy_a.test.ts"),
        "core runner should not receive legacy tests: {core_contents}"
    );
    assert!(
        !core_contents.contains("packages/legacy/src/legacy_b.test.ts"),
        "core runner should not receive legacy tests: {core_contents}"
    );
    assert!(
        !core_contents.contains("packages/unrelated/src/unrelated.spec.ts"),
        "core runner should not receive unrelated tests: {core_contents}"
    );
}

#[test]
fn test_phase4_stats_command_cycles_orphans_and_blast_radius() {
    let proj = TempDir::new().unwrap();
    let root = proj.path();
    let caller_cwd = TempDir::new().unwrap();

    // High-fanout hub reaching 3 tests across 5 dependent files
    write_file(root, "src/hub.ts", "export const hub = 1;\n");
    write_file(
        root,
        "src/svc1.ts",
        "import { hub } from './hub';\nexport const svc1 = hub + 1;\n",
    );
    write_file(
        root,
        "src/svc2.ts",
        "import { hub } from './hub';\nexport const svc2 = hub + 2;\n",
    );
    write_file(
        root,
        "src/hub.spec.ts",
        "import { hub } from './hub';\nexport const tHub = hub;\n",
    );
    write_file(
        root,
        "src/svc1.spec.ts",
        "import { svc1 } from './svc1';\nexport const tSvc1 = svc1;\n",
    );
    write_file(
        root,
        "src/svc2.spec.ts",
        "import { svc2 } from './svc2';\nexport const tSvc2 = svc2;\n",
    );

    // Cyclic pair src/cyc_a.ts <-> src/cyc_b.ts (covered by a test so only orphan.ts is uncovered)
    write_file(
        root,
        "src/cyc_a.ts",
        "import { cycB } from './cyc_b';\nexport const cycA = () => cycB;\n",
    );
    write_file(
        root,
        "src/cyc_b.ts",
        "import { cycA } from './cyc_a';\nexport const cycB = () => cycA;\n",
    );
    write_file(
        root,
        "src/cyc.spec.ts",
        "import { cycA } from './cyc_a';\nexport const tCyc = cycA;\n",
    );

    // Untested orphan source file
    write_file(root, "src/orphan.ts", "export const orphan = 'unused';\n");

    // 1) `scopetest stats -f json --top 3 -r <ROOT> --no-cache`
    let out_json = scopetest_cmd()
        .current_dir(caller_cwd.path())
        .args(["stats", "-f", "json", "--top", "3", "-r"])
        .arg(root)
        .args(["--no-cache"])
        .output()
        .unwrap();
    assert!(
        out_json.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out_json.stdout).unwrap();

    let top_blast = parsed["top_blast_radius"].as_array().unwrap();
    assert!(
        !top_blast.is_empty(),
        "top_blast_radius should not be empty"
    );
    assert!(
        top_blast.len() <= 3,
        "expected --top 3 truncation, got: {top_blast:?}"
    );
    assert_eq!(top_blast[0]["path"], "src/hub.ts", "got: {parsed}");
    assert_eq!(top_blast[0]["reachable_tests"], 3, "got: {parsed}");

    let cycles = parsed["circular_dependencies"].as_array().unwrap();
    assert!(
        cycles.contains(&serde_json::json!(["src/cyc_a.ts", "src/cyc_b.ts"])),
        "expected cycle [src/cyc_a.ts, src/cyc_b.ts], got: {cycles:?}"
    );

    let orphans = parsed["orphan_sources"].as_array().unwrap();
    assert!(
        orphans.contains(&serde_json::json!("src/orphan.ts")),
        "expected src/orphan.ts in orphan_sources, got: {orphans:?}"
    );

    // 2) `scopetest stats -f text --no-cache`
    let out_text = scopetest_cmd()
        .current_dir(root)
        .args(["stats", "-f", "text", "--no-cache"])
        .output()
        .unwrap();
    assert!(
        out_text.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_text.stderr)
    );
    let s_text = stdout_str(&out_text);
    assert!(
        s_text.contains("Dependency Graph Statistics"),
        "got: {s_text}"
    );
    assert!(s_text.contains("Top Blast Radius:"), "got: {s_text}");
    assert!(s_text.contains("1. src/hub.ts"), "got: {s_text}");
    assert!(s_text.contains("Circular Dependencies:"), "got: {s_text}");
    assert!(
        s_text.contains("src/cyc_a.ts <-> src/cyc_b.ts"),
        "got: {s_text}"
    );
    assert!(s_text.contains("Orphan Sources"), "got: {s_text}");
    assert!(s_text.contains("src/orphan.ts"), "got: {s_text}");
}

#[test]
fn test_phase4_graph_exporters_and_why_mermaid() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(root, "src/base.ts", "export const baseVal = 1;\n");
    write_file(
        root,
        "src/mid.ts",
        "import { baseVal } from './base';\nexport const midVal = baseVal + 1;\n",
    );
    write_file(
        root,
        "src/a.spec.ts",
        "import { midVal } from './mid';\nexport const testA = midVal;\n",
    );
    write_file(root, "src/other.spec.ts", "export const other = 1;\n");

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/graph-why"]);
    write_file(root, "src/base.ts", "export const baseVal = 2;\n");

    // 1) `scopetest graph -f dot`
    let out_dot = scopetest_cmd()
        .current_dir(root)
        .args(["graph", "-f", "dot", "--no-cache"])
        .output()
        .unwrap();
    assert!(
        out_dot.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_dot.stderr)
    );
    let s_dot = stdout_str(&out_dot);
    assert!(s_dot.contains("digraph scopetest"), "got: {s_dot}");
    assert!(s_dot.contains("->"), "got: {s_dot}");
    assert!(s_dot.contains("src/a.spec.ts"), "got: {s_dot}");
    assert!(s_dot.contains("src/base.ts"), "got: {s_dot}");

    // 2) `scopetest graph -f mermaid`
    let out_mermaid = scopetest_cmd()
        .current_dir(root)
        .args(["graph", "-f", "mermaid", "--no-cache"])
        .output()
        .unwrap();
    assert!(
        out_mermaid.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_mermaid.stderr)
    );
    let s_mermaid = stdout_str(&out_mermaid);
    assert!(s_mermaid.contains("flowchart LR"), "got: {s_mermaid}");
    assert!(s_mermaid.contains("-->"), "got: {s_mermaid}");
    assert!(s_mermaid.contains("src/a.spec.ts"), "got: {s_mermaid}");
    assert!(s_mermaid.contains("src/base.ts"), "got: {s_mermaid}");

    // 3) `scopetest graph -f json --max-nodes 2`
    let out_json = scopetest_cmd()
        .current_dir(root)
        .args(["graph", "-f", "json", "--max-nodes", "2", "--no-cache"])
        .output()
        .unwrap();
    assert!(
        out_json.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out_json.stdout).unwrap();
    let nodes = parsed["nodes"].as_array().unwrap();
    assert!(
        nodes.len() <= 2,
        "expected --max-nodes 2 to cap nodes, got {}: {parsed}",
        nodes.len()
    );
    assert!(parsed["edges"].is_array(), "expected edges array: {parsed}");

    // 4) `scopetest why src/a.spec.ts -f mermaid`
    let out_why_mermaid = scopetest_cmd()
        .current_dir(root)
        .args(["why", "src/a.spec.ts", "-f", "mermaid"])
        .output()
        .unwrap();
    assert!(
        out_why_mermaid.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_why_mermaid.stderr)
    );
    let s_why = stdout_str(&out_why_mermaid);
    assert!(
        s_why.trim_start().starts_with("flowchart LR"),
        "expected mermaid flowchart LR header, got: {s_why}"
    );
    assert!(s_why.contains("src/a.spec.ts"), "got: {s_why}");
    assert!(s_why.contains("src/mid.ts"), "got: {s_why}");
    assert!(s_why.contains("src/base.ts"), "got: {s_why}");
    assert!(s_why.contains("-->"), "got: {s_why}");
}

#[test]
fn test_phase4_impact_markdown_report() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(root, "src/driver.ts", "export const driver = 1;\n");
    write_file(
        root,
        "src/layer.ts",
        "import { driver } from './driver';\nexport const layer = driver + 1;\n",
    );
    write_file(
        root,
        "src/direct.spec.ts",
        "import { driver } from './driver';\nexport const tDirect = driver;\n",
    );
    write_file(
        root,
        "src/transitive.spec.ts",
        "import { layer } from './layer';\nexport const tTransitive = layer;\n",
    );
    write_file(root, "src/unrelated_a.ts", "export const ua = 1;\n");
    write_file(
        root,
        "src/unrelated_a.spec.ts",
        "import { ua } from './unrelated_a';\nexport const tUa = ua;\n",
    );
    write_file(root, "src/unrelated_b.ts", "export const ub = 1;\n");
    write_file(
        root,
        "src/unrelated_b.spec.ts",
        "import { ub } from './unrelated_b';\nexport const tUb = ub;\n",
    );

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/impact"]);
    write_file(root, "src/driver.ts", "export const driver = 2;\n");

    // 1) `scopetest impact` (git diff against main)
    let out_impact = scopetest_cmd()
        .current_dir(root)
        .args(["impact"])
        .output()
        .unwrap();
    assert!(
        out_impact.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_impact.stderr)
    );
    let md = stdout_str(&out_impact);
    assert!(md.contains("Affected"), "expected summary table: {md}");
    assert!(md.contains("Skipped"), "expected skipped summary: {md}");
    assert!(
        md.contains("### Impact Breakdown"),
        "expected Impact Breakdown section: {md}"
    );
    assert!(
        md.contains("### Top Drivers"),
        "expected Top Drivers section: {md}"
    );
    assert!(
        md.contains("`src/driver.ts`"),
        "expected top changed driver file src/driver.ts: {md}"
    );
    assert!(
        md.contains("src/direct.spec.ts") && md.contains("src/transitive.spec.ts"),
        "expected affected tests in report: {md}"
    );
    assert!(
        !md.contains("src/unrelated_a.spec.ts") && !md.contains("src/unrelated_b.spec.ts"),
        "unrelated tests should not be listed as affected: {md}"
    );

    // 2) `scopetest impact --files src/driver.ts`
    let out_files = scopetest_cmd()
        .current_dir(root)
        .args(["impact", "--files", "src/driver.ts"])
        .output()
        .unwrap();
    assert!(
        out_files.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_files.stderr)
    );
    let md_files = stdout_str(&out_files);
    assert!(md_files.contains("### Impact Breakdown"), "got: {md_files}");
    assert!(md_files.contains("`src/driver.ts`"), "got: {md_files}");
}
