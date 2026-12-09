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

fn stderr_str(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn parse_json_stdout(output: &std::process::Output) -> Value {
    let stdout = stdout_str(output);
    serde_json::from_str(&stdout).unwrap_or_else(|err| {
        panic!(
            "failed to parse JSON stdout: {err}\nstdout:\n{stdout}\nstderr:\n{}",
            stderr_str(output)
        )
    })
}

fn collect_import_rewrites<'a>(val: &'a Value, out: &mut Vec<&'a Value>) {
    match val {
        Value::Object(map) => {
            if map.contains_key("original_import") && map.contains_key("rewritten_imports") {
                out.push(val);
            }
            for child in map.values() {
                collect_import_rewrites(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_import_rewrites(item, out);
            }
        }
        _ => {}
    }
}

fn collect_changes_arrays<'a>(val: &'a Value, out: &mut Vec<&'a Vec<Value>>) {
    match val {
        Value::Object(map) => {
            if let Some(Value::Array(changes)) = map.get("changes") {
                out.push(changes);
            }
            for child in map.values() {
                collect_changes_arrays(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_changes_arrays(item, out);
            }
        }
        _ => {}
    }
}

fn json_mentions_string(val: &Value, needle: &str) -> bool {
    match val {
        Value::String(s) => s.contains(needle),
        Value::Array(items) => items.iter().any(|item| json_mentions_string(item, needle)),
        Value::Object(map) => map.values().any(|v| json_mentions_string(v, needle)),
        _ => false,
    }
}

fn assert_zero_rewrite_changes(val: &Value) {
    let mut rewrites = Vec::new();
    collect_import_rewrites(val, &mut rewrites);
    assert!(
        rewrites.is_empty(),
        "expected 0 import rewrites on idempotent run, got: {val}"
    );

    let mut changes_arrays = Vec::new();
    collect_changes_arrays(val, &mut changes_arrays);
    for changes in changes_arrays {
        assert!(
            changes.is_empty(),
            "expected empty changes array on idempotent run, got: {val}"
        );
    }

    if let Value::Object(map) = val {
        for key in [
            "files_changed",
            "files_modified",
            "changed_files",
            "modified_files",
            "total_changes",
            "total_rewrites",
            "rewritten_imports",
            "rewrites_count",
        ] {
            if let Some(count) = map.get(key).and_then(Value::as_u64) {
                assert_eq!(
                    count, 0,
                    "expected {key} to be 0 on idempotent run, got: {val}"
                );
            }
        }
    }
}

fn collect_violation_objects<'a>(val: &'a Value, out: &mut Vec<&'a Value>) {
    match val {
        Value::Object(map) => {
            if map.contains_key("barrel_path") && map.contains_key("reexport_count") {
                out.push(val);
            } else {
                for child in map.values() {
                    collect_violation_objects(child, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_violation_objects(item, out);
            }
        }
        _ => {}
    }
}

fn extract_barrel_violations(val: &Value) -> Vec<&Value> {
    if let Value::Object(map) = val
        && let Some(Value::Array(items)) = map.get("violations")
    {
        return items.iter().collect();
    }
    let mut out = Vec::new();
    collect_violation_objects(val, &mut out);
    out
}

#[test]
fn test_phase3_symbol_level_selects_only_affected_export_consumers() {
    let repo = init_git_repo();
    let root = repo.path();

    let initial_utils = r#"function shared(): number {
  return 10;
}

export function helperA(): number {
  return shared() + 1;
}

export function helperB(): number {
  return 42;
}
"#;

    write_file(root, "src/utils.ts", initial_utils);
    write_file(
        root,
        "src/testA.spec.ts",
        "import { helperA } from './utils';\nexport const runA = () => helperA();\n",
    );
    write_file(
        root,
        "src/testB.spec.ts",
        "import { helperB } from './utils';\nexport const runB = () => helperB();\n",
    );
    write_file(
        root,
        "src/testNs.spec.ts",
        "import * as U from './utils';\nconsole.log(U);\n",
    );

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/symbol-level"]);

    // 1) Edit ONLY helperB:
    //    - Without --symbol-level: selects all 3 tests (testA, testB, testNs)
    //    - With --symbol-level: selects testB and testNs, and skips testA
    let edited_helper_b = r#"function shared(): number {
  return 10;
}

export function helperA(): number {
  return shared() + 1;
}

export function helperB(): number {
  return 4200;
}
"#;
    write_file(root, "src/utils.ts", edited_helper_b);

    let out_file_level = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_file_level.status.success(),
        "affected (file-level) failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_file_level),
        stderr_str(&out_file_level)
    );
    let parsed_file_level = parse_json_stdout(&out_file_level);
    assert_eq!(
        parsed_file_level["tests"],
        serde_json::json!([
            "src/testA.spec.ts",
            "src/testB.spec.ts",
            "src/testNs.spec.ts"
        ])
    );

    let out_helper_b = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--symbol-level", "-b", "main", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_helper_b.status.success(),
        "affected --symbol-level (helperB edit) failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_helper_b),
        stderr_str(&out_helper_b)
    );
    let parsed_helper_b = parse_json_stdout(&out_helper_b);
    assert_eq!(
        parsed_helper_b["tests"],
        serde_json::json!(["src/testB.spec.ts", "src/testNs.spec.ts"])
    );
    assert_eq!(parsed_helper_b["stats"]["affected_tests"], 2);

    // 2) Edit ONLY internal shared() (called only by helperA):
    //    - With --symbol-level: selects testA and testNs, and skips testB
    let edited_shared = r#"function shared(): number {
  return 10000;
}

export function helperA(): number {
  return shared() + 1;
}

export function helperB(): number {
  return 42;
}
"#;
    write_file(root, "src/utils.ts", edited_shared);

    let out_shared = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--symbol-level", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_shared.status.success(),
        "affected --symbol-level (shared edit) failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_shared),
        stderr_str(&out_shared)
    );
    let parsed_shared = parse_json_stdout(&out_shared);
    assert_eq!(
        parsed_shared["tests"],
        serde_json::json!(["src/testA.spec.ts", "src/testNs.spec.ts"])
    );
    assert_eq!(parsed_shared["stats"]["affected_tests"], 2);

    // 3) Reset previous edits and make a comment-only edit:
    //    - With --symbol-level: selects 0 tests
    let comment_only =
        format!("// Comment-only edit that preserves all runtime semantics\n{initial_utils}");
    write_file(root, "src/utils.ts", &comment_only);

    let out_comment = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--symbol-level", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_comment.status.success(),
        "affected --symbol-level (comment-only edit) failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_comment),
        stderr_str(&out_comment)
    );
    let parsed_comment = parse_json_stdout(&out_comment);
    assert_eq!(parsed_comment["tests"], serde_json::json!([]));
    assert_eq!(parsed_comment["stats"]["affected_tests"], 0);

    // 4) Add a top-level side-effect statement:
    //    - With --symbol-level: conservatively falls back to All and selects all 3 tests
    let with_side_effect = format!("console.log('side effect');\n\n{initial_utils}");
    write_file(root, "src/utils.ts", &with_side_effect);

    let out_side_effect = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--symbol-level", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_side_effect.status.success(),
        "affected --symbol-level (top-level side effect) failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_side_effect),
        stderr_str(&out_side_effect)
    );
    let parsed_side_effect = parse_json_stdout(&out_side_effect);
    assert_eq!(
        parsed_side_effect["tests"],
        serde_json::json!([
            "src/testA.spec.ts",
            "src/testB.spec.ts",
            "src/testNs.spec.ts"
        ])
    );
    assert_eq!(parsed_side_effect["stats"]["affected_tests"], 3);
}

#[test]
fn test_phase3_symbol_level_through_barrel_expansion() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(
        root,
        "src/lib/alpha.ts",
        r#"export function alpha1(): string {
  return 'alpha1-v1';
}

export function alpha2(): string {
  return 'alpha2-v1';
}
"#,
    );
    write_file(
        root,
        "src/lib/beta.ts",
        "export function beta(): string {\n  return 'beta-v1';\n}\n",
    );
    write_file(
        root,
        "src/lib/index.ts",
        "export { alpha1, alpha2 } from './alpha';\nexport { beta } from './beta';\n",
    );
    write_file(
        root,
        "src/alpha1.spec.ts",
        "import { alpha1 } from './lib';\nexport const run = () => alpha1();\n",
    );
    write_file(
        root,
        "src/alpha2.spec.ts",
        "import { alpha2 } from './lib';\nexport const run = () => alpha2();\n",
    );
    write_file(
        root,
        "src/beta.spec.ts",
        "import { beta } from './lib';\nexport const run = () => beta();\n",
    );

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/barrel-symbol-level"]);

    // Edit ONLY alpha2 in src/lib/alpha.ts
    write_file(
        root,
        "src/lib/alpha.ts",
        r#"export function alpha1(): string {
  return 'alpha1-v1';
}

export function alpha2(): string {
  return 'alpha2-v2-updated';
}
"#,
    );

    // Without --symbol-level: barrel expansion excludes beta.spec.ts but selects both alpha1 and alpha2 tests
    let out_without = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_without.status.success(),
        "affected (without --symbol-level) failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_without),
        stderr_str(&out_without)
    );
    let parsed_without = parse_json_stdout(&out_without);
    assert_eq!(
        parsed_without["tests"],
        serde_json::json!(["src/alpha1.spec.ts", "src/alpha2.spec.ts"])
    );

    // With --symbol-level: selects ONLY alpha2.spec.ts and skips alpha1.spec.ts (and beta.spec.ts)
    let out_with = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--symbol-level", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_with.status.success(),
        "affected --symbol-level through barrel failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_with),
        stderr_str(&out_with)
    );
    let parsed_with = parse_json_stdout(&out_with);
    assert_eq!(
        parsed_with["tests"],
        serde_json::json!(["src/alpha2.spec.ts"])
    );
    assert_eq!(parsed_with["stats"]["affected_tests"], 1);
}

#[test]
fn test_phase3_symbol_level_via_config_file() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(root, ".scopetestrc.json", "{\n  \"symbolLevel\": true\n}\n");
    write_file(
        root,
        "src/math.ts",
        r#"export function add(a: number, b: number): number {
  return a + b;
}

export function multiply(a: number, b: number): number {
  return a * b;
}
"#,
    );
    write_file(
        root,
        "src/add.spec.ts",
        "import { add } from './math';\nexport const run = () => add(1, 2);\n",
    );
    write_file(
        root,
        "src/multiply.spec.ts",
        "import { multiply } from './math';\nexport const run = () => multiply(2, 3);\n",
    );

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/config-symbol-level"]);

    // Edit ONLY multiply in src/math.ts
    write_file(
        root,
        "src/math.ts",
        r#"export function add(a: number, b: number): number {
  return a + b;
}

export function multiply(a: number, b: number): number {
  return (a * b) + 0;
}
"#,
    );

    // Do NOT pass --symbol-level; .scopetestrc.json enables it automatically
    let out_json = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_json.status.success(),
        "affected with config symbolLevel failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_json),
        stderr_str(&out_json)
    );
    let parsed = parse_json_stdout(&out_json);
    assert_eq!(parsed["tests"], serde_json::json!(["src/multiply.spec.ts"]));
    assert_eq!(parsed["stats"]["affected_tests"], 1);

    let out_paths = scopetest_cmd()
        .current_dir(root)
        .args(["affected"])
        .output()
        .unwrap();
    assert!(
        out_paths.status.success(),
        "affected (paths format) with config symbolLevel failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_paths),
        stderr_str(&out_paths)
    );
    let paths_stdout = stdout_str(&out_paths);
    assert!(
        paths_stdout.contains("src/multiply.spec.ts"),
        "expected src/multiply.spec.ts in output, got: {paths_stdout}"
    );
    assert!(
        !paths_stdout.contains("src/add.spec.ts"),
        "did not expect src/add.spec.ts in output, got: {paths_stdout}"
    );
}

#[test]
fn test_phase3_barrel_rewrite_dry_run_write_and_idempotency() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(
        root,
        "src/ui/Button.tsx",
        r#"export interface ButtonProps {
  label: string;
}

export const Button = (props: ButtonProps) => props.label;
"#,
    );
    write_file(
        root,
        "src/ui/Card.tsx",
        "export default function Card() {\n  return 'card';\n}\n",
    );
    write_file(
        root,
        "src/ui/index.ts",
        "\
export { Button } from './Button';
export type { ButtonProps } from './Button';
export { default as Card } from './Card';
",
    );

    let original_app = "\
import { Button as PrimaryButton, type ButtonProps, Card } from './ui';
import type { ButtonProps as BtnProps } from './ui';

export const App = (props: ButtonProps, alt: BtnProps) => [PrimaryButton(props), Card(), alt];
";
    write_file(root, "src/App.tsx", original_app);

    git_commit_all(root, "initial");

    // 1) Dry-run in JSON mode reports changes while leaving src/App.tsx untouched on disk
    let out_dry = scopetest_cmd()
        .current_dir(root)
        .args(["barrel", "rewrite", "--dry-run", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_dry.status.success(),
        "barrel rewrite --dry-run -f json failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_dry),
        stderr_str(&out_dry)
    );
    let on_disk_after_dry = fs::read_to_string(root.join("src/App.tsx")).unwrap();
    assert_eq!(
        on_disk_after_dry, original_app,
        "src/App.tsx must remain unchanged after --dry-run"
    );

    let parsed_dry = parse_json_stdout(&out_dry);
    let mut dry_rewrites = Vec::new();
    collect_import_rewrites(&parsed_dry, &mut dry_rewrites);
    assert!(
        !dry_rewrites.is_empty(),
        "expected dry-run JSON to report import rewrites, got: {parsed_dry}"
    );
    assert!(
        json_mentions_string(&parsed_dry, "src/App.tsx"),
        "expected dry-run JSON to reference src/App.tsx, got: {parsed_dry}"
    );
    assert!(
        json_mentions_string(&parsed_dry, "./ui/Button"),
        "expected dry-run JSON to include ./ui/Button rewrite, got: {parsed_dry}"
    );
    assert!(
        json_mentions_string(&parsed_dry, "./ui/Card"),
        "expected dry-run JSON to include ./ui/Card rewrite, got: {parsed_dry}"
    );

    // 2) Write mode rewrites src/App.tsx to direct imports preserving `import type` and aliases
    let out_write = scopetest_cmd()
        .current_dir(root)
        .args(["barrel", "rewrite", "--write"])
        .output()
        .unwrap();
    assert!(
        out_write.status.success(),
        "barrel rewrite --write failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_write),
        stderr_str(&out_write)
    );

    let rewritten_app = fs::read_to_string(root.join("src/App.tsx")).unwrap();
    assert_ne!(
        rewritten_app, original_app,
        "src/App.tsx should be modified after --write"
    );
    assert!(
        rewritten_app
            .contains("import { Button as PrimaryButton, type ButtonProps } from './ui/Button';"),
        "expected direct import with alias and inline type from ./ui/Button, got:\n{rewritten_app}"
    );
    assert!(
        rewritten_app.contains("import Card from './ui/Card';"),
        "expected default import from ./ui/Card, got:\n{rewritten_app}"
    );
    assert!(
        rewritten_app.contains("import type { ButtonProps as BtnProps } from './ui/Button';"),
        "expected preserved statement-level `import type` with alias, got:\n{rewritten_app}"
    );
    assert!(
        !rewritten_app.contains("from './ui';"),
        "expected barrel import './ui' to be completely eliminated, got:\n{rewritten_app}"
    );

    // 3) Second dry-run verifies idempotency (0 changes)
    let out_second = scopetest_cmd()
        .current_dir(root)
        .args(["barrel", "rewrite", "--dry-run", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_second.status.success(),
        "second barrel rewrite --dry-run -f json failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_second),
        stderr_str(&out_second)
    );
    let parsed_second = parse_json_stdout(&out_second);
    assert_zero_rewrite_changes(&parsed_second);
}

#[test]
fn test_phase3_barrel_check_max_fanout() {
    let repo = init_git_repo();
    let root = repo.path();

    // Big barrel exporting 4 symbols from 4 leaf files
    write_file(root, "src/big/a.ts", "export const A = 1;\n");
    write_file(root, "src/big/b.ts", "export const B = 2;\n");
    write_file(root, "src/big/c.ts", "export const C = 3;\n");
    write_file(root, "src/big/d.ts", "export const D = 4;\n");
    write_file(
        root,
        "src/big/index.ts",
        "\
export { A } from './a';
export { B } from './b';
export { C } from './c';
export { D } from './d';
",
    );

    // Small barrel exporting 1 symbol
    write_file(root, "src/small/only.ts", "export const Only = 1;\n");
    write_file(
        root,
        "src/small/index.ts",
        "export { Only } from './only';\n",
    );

    write_file(
        root,
        "src/consumer.ts",
        "import { A } from './big';\nimport { Only } from './small';\nexport const val = [A, Only];\n",
    );

    git_commit_all(root, "initial");

    // 1) --max-fanout 2 fails and reports ONLY src/big/index.ts (reexport_count: 4, max_fanout: 2)
    let out_fail = scopetest_cmd()
        .current_dir(root)
        .args(["barrel", "check", "--max-fanout", "2", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        !out_fail.status.success(),
        "expected barrel check --max-fanout 2 to exit non-zero\nstdout: {}\nstderr: {}",
        stdout_str(&out_fail),
        stderr_str(&out_fail)
    );
    let fail_stdout = stdout_str(&out_fail);
    assert!(
        !fail_stdout.contains("src/small/index.ts"),
        "did not expect src/small/index.ts in violations output, got: {fail_stdout}"
    );

    let parsed_fail = parse_json_stdout(&out_fail);
    let violations = extract_barrel_violations(&parsed_fail);
    assert_eq!(
        violations.len(),
        1,
        "expected exactly 1 barrel violation, got: {parsed_fail}"
    );
    assert_eq!(violations[0]["barrel_path"], "src/big/index.ts");
    assert_eq!(violations[0]["reexport_count"], 4);
    assert_eq!(violations[0]["max_fanout"], 2);

    // 2) --max-fanout 5 passes with exit code 0
    let out_pass = scopetest_cmd()
        .current_dir(root)
        .args(["barrel", "check", "--max-fanout", "5"])
        .output()
        .unwrap();
    assert!(
        out_pass.status.success(),
        "expected barrel check --max-fanout 5 to exit 0\nstdout: {}\nstderr: {}",
        stdout_str(&out_pass),
        stderr_str(&out_pass)
    );

    let out_pass_json = scopetest_cmd()
        .current_dir(root)
        .args(["barrel", "check", "--max-fanout", "5", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_pass_json.status.success(),
        "expected barrel check --max-fanout 5 -f json to exit 0\nstdout: {}\nstderr: {}",
        stdout_str(&out_pass_json),
        stderr_str(&out_pass_json)
    );
    let parsed_pass = parse_json_stdout(&out_pass_json);
    let pass_violations = extract_barrel_violations(&parsed_pass);
    assert!(
        pass_violations.is_empty(),
        "expected 0 violations with --max-fanout 5, got: {parsed_pass}"
    );
}
