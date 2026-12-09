use std::fs;
use std::path::Path;

use assert_cmd::Command;
use predicates::prelude::*;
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

fn contains_json_string_array(val: &Value, expected: &[&str]) -> bool {
    match val {
        Value::Array(items) => {
            if items.len() == expected.len()
                && items
                    .iter()
                    .zip(expected.iter())
                    .all(|(item, exp)| item.as_str() == Some(*exp))
            {
                return true;
            }
            items
                .iter()
                .any(|item| contains_json_string_array(item, expected))
        }
        Value::Object(map) => map
            .values()
            .any(|v| contains_json_string_array(v, expected)),
        _ => false,
    }
}

#[test]
fn test_cli_dotted_filenames_and_esm_extension_alias() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(
        root,
        "src/auth.service.ts",
        "export class AuthService {\n  login() { return true; }\n}\n",
    );
    write_file(
        root,
        "src/auth.controller.ts",
        "import { AuthService } from './auth.service';\nexport const checkAuth = () => new AuthService().login();\n",
    );
    write_file(
        root,
        "src/auth.controller.spec.ts",
        "import { checkAuth } from './auth.controller';\nexport const testAuth = () => checkAuth();\n",
    );

    write_file(
        root,
        "src/helper.ts",
        "export const formatToken = (token: string) => token.trim();\n",
    );
    write_file(
        root,
        "src/token.util.ts",
        "import { formatToken } from './helper.js';\nexport const clean = (s: string) => formatToken(s);\n",
    );
    write_file(
        root,
        "src/token.util.spec.ts",
        "import { clean } from './token.util';\nexport const testToken = () => clean('x');\n",
    );

    write_file(root, "src/unrelated.ts", "export const unrelated = 1;\n");
    write_file(
        root,
        "src/unrelated.spec.ts",
        "import { unrelated } from './unrelated';\nexport const testUnrelated = () => unrelated;\n",
    );

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/dotted-esm"]);

    // 1) Dotted filename import `./auth.service` -> `src/auth.service.ts`
    write_file(
        root,
        "src/auth.service.ts",
        "export class AuthService {\n  login() { return false; }\n}\n",
    );
    let out_dotted = scopetest_cmd()
        .current_dir(root)
        .args(["affected"])
        .output()
        .unwrap();
    assert!(out_dotted.status.success());
    let s_dotted = stdout_str(&out_dotted);
    assert!(
        s_dotted.contains("src/auth.controller.spec.ts"),
        "got: {s_dotted}"
    );
    assert!(
        !s_dotted.contains("src/token.util.spec.ts"),
        "got: {s_dotted}"
    );
    assert!(
        !s_dotted.contains("src/unrelated.spec.ts"),
        "got: {s_dotted}"
    );

    // 2) ESM `.js` import `./helper.js` -> `src/helper.ts`
    write_file(
        root,
        "src/helper.ts",
        "export const formatToken = (token: string) => token.toUpperCase();\n",
    );
    let out_esm = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--base", "main"])
        .output()
        .unwrap();
    assert!(out_esm.status.success());
    let s_esm = stdout_str(&out_esm);
    assert!(
        s_esm.contains("src/auth.controller.spec.ts"),
        "got: {s_esm}"
    );
    assert!(s_esm.contains("src/token.util.spec.ts"), "got: {s_esm}");
    assert!(!s_esm.contains("src/unrelated.spec.ts"), "got: {s_esm}");

    // 3) `--since` checks committed range commit..HEAD
    git_commit_all(root, "modify auth and helper");
    write_file(root, "src/unrelated.ts", "export const unrelated = 2;\n");
    git_commit_all(root, "modify unrelated");

    let out_since = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--since", "HEAD~1"])
        .output()
        .unwrap();
    assert!(out_since.status.success());
    let s_since = stdout_str(&out_since);
    assert!(s_since.contains("src/unrelated.spec.ts"), "got: {s_since}");
    assert!(
        !s_since.contains("src/auth.controller.spec.ts"),
        "got: {s_since}"
    );
    assert!(
        !s_since.contains("src/token.util.spec.ts"),
        "got: {s_since}"
    );
}

#[test]
fn test_cli_workspace_package_main_dist_ignored() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(root, ".gitignore", "dist/\n");
    write_file(
        root,
        "package.json",
        r#"{"name": "monorepo", "workspaces": ["packages/*"]}"#,
    );
    write_file(
        root,
        "packages/ui/package.json",
        r#"{"name": "@acme/ui", "main": "dist/index.js"}"#,
    );
    // Present and ignored dist artifacts
    write_file(
        root,
        "packages/ui/dist/Button.js",
        "export const Button = () => 'dist';\n",
    );
    write_file(
        root,
        "packages/ui/dist/index.js",
        "export { Button } from './Button';\n",
    );
    // Actual workspace sources
    write_file(
        root,
        "packages/ui/src/Button.tsx",
        "export const Button = () => 'button';\n",
    );
    write_file(
        root,
        "packages/ui/src/index.ts",
        "export { Button } from './Button';\n",
    );

    write_file(
        root,
        "packages/app/package.json",
        r#"{"name": "@acme/app"}"#,
    );
    write_file(
        root,
        "packages/app/src/App.tsx",
        "import { Button } from '@acme/ui';\nexport const App = () => Button();\n",
    );
    write_file(
        root,
        "packages/app/src/App.spec.tsx",
        "import { App } from './App';\nexport const spec = () => App();\n",
    );

    write_file(
        root,
        "packages/other/package.json",
        r#"{"name": "@acme/other"}"#,
    );
    write_file(
        root,
        "packages/other/src/Other.spec.tsx",
        "export const other = 1;\n",
    );

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/ui-button"]);

    write_file(
        root,
        "packages/ui/src/Button.tsx",
        "export const Button = () => 'updated-button';\n",
    );

    let out = scopetest_cmd()
        .current_dir(root)
        .args(["affected"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = stdout_str(&out);
    assert!(
        stdout.contains("packages/app/src/App.spec.tsx"),
        "expected App.spec.tsx to be affected via workspace main->src mapping, got: {stdout}"
    );
    assert!(
        !stdout.contains("packages/other/src/Other.spec.tsx"),
        "got: {stdout}"
    );
    assert!(!stdout.contains("dist/"), "got: {stdout}");
}

#[test]
fn test_cli_cyclic_multi_hop_default_and_side_effect_barrels() {
    let repo = init_git_repo();
    let root = repo.path();

    // Cyclic barrels
    write_file(
        root,
        "src/cycle_a/index.ts",
        "export * from '../cycle_b';\nexport const FromA = 1;\n",
    );
    write_file(
        root,
        "src/cycle_b/index.ts",
        "export * from '../cycle_a';\nexport const FromB = 2;\n",
    );
    write_file(
        root,
        "src/cycle_a.spec.ts",
        "import { FromA } from './cycle_a';\nexport const a = FromA;\n",
    );
    write_file(
        root,
        "src/cycle_b.spec.ts",
        "import { FromB } from './cycle_a';\nexport const b = FromB;\n",
    );

    // Multi-hop + export default barrel
    write_file(
        root,
        "src/components/Card.tsx",
        "export default function Card() { return 'card'; }\n",
    );
    write_file(
        root,
        "src/components/index.ts",
        "import Card from './Card';\nexport default Card;\n",
    );
    write_file(
        root,
        "src/ui/index.ts",
        "export { default as DefaultCard } from '../components';\nexport { default } from '../components';\n",
    );
    write_file(
        root,
        "src/card_named.spec.ts",
        "import { DefaultCard } from './ui';\nexport const n = DefaultCard;\n",
    );
    write_file(
        root,
        "src/card_default.spec.ts",
        "import Card from './ui';\nexport const d = Card;\n",
    );

    // Side-effect barrel
    write_file(root, "src/polyfills.ts", "export {};\n");
    write_file(root, "src/feature/leaf_a.ts", "export const leafA = 1;\n");
    write_file(root, "src/feature/leaf_b.ts", "export const leafB = 2;\n");
    write_file(
        root,
        "src/feature/index.ts",
        "import '../polyfills';\nexport { leafA } from './leaf_a';\nexport { leafB } from './leaf_b';\n",
    );
    write_file(
        root,
        "src/feature_a.spec.ts",
        "import { leafA } from './feature';\nexport const fa = leafA;\n",
    );
    write_file(
        root,
        "src/feature_b.spec.ts",
        "import { leafB } from './feature';\nexport const fb = leafB;\n",
    );

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/barrel-cases"]);

    // 1) Cyclic barrels terminate without hang/overflow
    let out_cycle = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--files", "src/cycle_b/index.ts"])
        .output()
        .unwrap();
    assert!(out_cycle.status.success());
    let s_cycle = stdout_str(&out_cycle);
    assert!(s_cycle.contains("src/cycle_b.spec.ts"), "got: {s_cycle}");
    assert!(
        !s_cycle.contains("src/card_named.spec.ts"),
        "got: {s_cycle}"
    );

    // 2) Multi-hop export default edit propagates to both default and renamed consumers
    write_file(
        root,
        "src/components/Card.tsx",
        "export default function Card() { return 'card-v2'; }\n",
    );
    let out_default = scopetest_cmd()
        .current_dir(root)
        .args(["affected"])
        .output()
        .unwrap();
    assert!(out_default.status.success());
    let s_default = stdout_str(&out_default);
    assert!(
        s_default.contains("src/card_named.spec.ts"),
        "got: {s_default}"
    );
    assert!(
        s_default.contains("src/card_default.spec.ts"),
        "got: {s_default}"
    );
    assert!(
        !s_default.contains("src/feature_a.spec.ts"),
        "got: {s_default}"
    );
    assert!(
        !s_default.contains("src/cycle_a.spec.ts"),
        "got: {s_default}"
    );

    // 3) Side-effect barrel still keeps leaf exports isolated while tracking polyfills
    let out_leaf = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--files", "src/feature/leaf_a.ts"])
        .output()
        .unwrap();
    assert!(out_leaf.status.success());
    let s_leaf = stdout_str(&out_leaf);
    assert!(s_leaf.contains("src/feature_a.spec.ts"), "got: {s_leaf}");
    assert!(!s_leaf.contains("src/feature_b.spec.ts"), "got: {s_leaf}");

    let out_side = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--files", "src/polyfills.ts"])
        .output()
        .unwrap();
    assert!(out_side.status.success());
    let s_side = stdout_str(&out_side);
    assert!(s_side.contains("src/feature_a.spec.ts"), "got: {s_side}");
    assert!(s_side.contains("src/feature_b.spec.ts"), "got: {s_side}");
    assert!(!s_side.contains("src/card_named.spec.ts"), "got: {s_side}");
}

#[test]
fn test_cli_incremental_cache_barrel_edit_and_deleted_source() {
    // Sub-test A: barrel edit invalidates importer test in cache without touching importer test
    let repo_barrel = init_git_repo();
    let root_a = repo_barrel.path();

    write_file(root_a, "src/v1.ts", "export const widget = 'v1';\n");
    write_file(root_a, "src/v2.ts", "export const widget = 'v2';\n");
    write_file(
        root_a,
        "src/barrel/index.ts",
        "export { widget } from '../v1';\n",
    );
    write_file(
        root_a,
        "src/consumer.spec.ts",
        "import { widget } from './barrel';\nexport const run = () => widget;\n",
    );
    write_file(
        root_a,
        "src/v1_direct.spec.ts",
        "import { widget } from './v1';\nexport const run = () => widget;\n",
    );
    write_file(
        root_a,
        "src/v2_direct.spec.ts",
        "import { widget } from './v2';\nexport const run = () => widget;\n",
    );
    git_commit_all(root_a, "initial");

    scopetest_cmd()
        .current_dir(root_a)
        .args(["build", "--timings"])
        .assert()
        .success();
    assert!(root_a.join(".scopetest/cache.bin").is_file());

    // Initially v2 only affects v2_direct.spec.ts
    let out_before = scopetest_cmd()
        .current_dir(root_a)
        .args(["affected", "--files", "src/v2.ts"])
        .output()
        .unwrap();
    assert!(out_before.status.success());
    let s_before = stdout_str(&out_before);
    assert!(
        s_before.contains("src/v2_direct.spec.ts"),
        "got: {s_before}"
    );
    assert!(
        !s_before.contains("src/consumer.spec.ts"),
        "got: {s_before}"
    );

    // Edit barrel to point to v2 (different byte length + content) without touching consumer.spec.ts
    git_cmd(root_a, &["checkout", "-b", "feat/retarget-barrel"]);
    write_file(
        root_a,
        "src/barrel/index.ts",
        "export { widget } from '../v2'; // retargeted to v2\n",
    );
    write_file(root_a, "src/v2.ts", "export const widget = 'v2-updated';\n");

    let out_after = scopetest_cmd()
        .current_dir(root_a)
        .args(["affected"])
        .output()
        .unwrap();
    assert!(out_after.status.success());
    let s_after = stdout_str(&out_after);
    assert!(
        s_after.contains("src/consumer.spec.ts"),
        "cache should invalidate barrel importer and select consumer.spec.ts, got: {s_after}"
    );
    assert!(s_after.contains("src/v2_direct.spec.ts"), "got: {s_after}");
    assert!(!s_after.contains("src/v1_direct.spec.ts"), "got: {s_after}");

    // Verify consumer.spec.ts no longer depends on v1.ts in the updated cache
    let out_v1 = scopetest_cmd()
        .current_dir(root_a)
        .args(["affected", "--files", "src/v1.ts"])
        .output()
        .unwrap();
    assert!(out_v1.status.success());
    let s_v1 = stdout_str(&out_v1);
    assert!(s_v1.contains("src/v1_direct.spec.ts"), "got: {s_v1}");
    assert!(!s_v1.contains("src/consumer.spec.ts"), "got: {s_v1}");

    // Sub-test B: deleted imported source file preserves affected reporting and does not corrupt cache
    let repo_del = init_git_repo();
    let root_b = repo_del.path();

    write_file(root_b, "src/doomed.ts", "export const doomed = 1;\n");
    write_file(
        root_b,
        "src/doomed.spec.ts",
        "import { doomed } from './doomed';\nexport const run = () => doomed;\n",
    );
    write_file(root_b, "src/keeper.ts", "export const keeper = 1;\n");
    write_file(
        root_b,
        "src/keeper.spec.ts",
        "import { keeper } from './keeper';\nexport const run = () => keeper;\n",
    );
    git_commit_all(root_b, "initial");

    scopetest_cmd()
        .current_dir(root_b)
        .args(["build"])
        .assert()
        .success();

    git_cmd(root_b, &["checkout", "-b", "feat/delete-source"]);
    fs::remove_file(root_b.join("src/doomed.ts")).unwrap();

    let out_del = scopetest_cmd()
        .current_dir(root_b)
        .args(["affected"])
        .output()
        .unwrap();
    assert!(out_del.status.success());
    let s_del = stdout_str(&out_del);
    assert!(
        s_del.contains("src/doomed.spec.ts"),
        "expected doomed.spec.ts to be reported when its imported source was deleted, got: {s_del}"
    );
    assert!(!s_del.contains("src/keeper.spec.ts"), "got: {s_del}");

    // Subsequent run after edit verifies cache was saved cleanly without corruption
    write_file(root_b, "src/keeper.ts", "export const keeper = 2;\n");
    let out_subsequent = scopetest_cmd()
        .current_dir(root_b)
        .args(["affected"])
        .output()
        .unwrap();
    assert!(out_subsequent.status.success());
    let s_subsequent = stdout_str(&out_subsequent);
    assert!(
        s_subsequent.contains("src/keeper.spec.ts"),
        "got: {s_subsequent}"
    );
}

#[test]
fn test_cli_root_subdir_untracked_staged_and_files() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(root, "packages/web/src/util.ts", "export const util = 1;\n");
    write_file(
        root,
        "packages/web/src/util.spec.ts",
        "import { util } from './util';\nexport const u = util;\n",
    );
    write_file(
        root,
        "packages/web/src/staged.ts",
        "export const staged = 1;\n",
    );
    write_file(
        root,
        "packages/web/src/staged.spec.ts",
        "import { staged } from './staged';\nexport const s = staged;\n",
    );
    write_file(
        root,
        "packages/web/src/clean.ts",
        "export const clean = 1;\n",
    );
    write_file(
        root,
        "packages/web/src/clean.spec.ts",
        "import { clean } from './clean';\nexport const c = clean;\n",
    );
    write_file(
        root,
        "packages/api/src/server.ts",
        "export const server = 1;\n",
    );
    write_file(
        root,
        "packages/api/src/server.spec.ts",
        "import { server } from './server';\nexport const api = server;\n",
    );

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/subdir"]);

    // Modify outside subdir + inside subdir + stage one file + add untracked files
    write_file(
        root,
        "packages/api/src/server.ts",
        "export const server = 2;\n",
    );
    write_file(root, "packages/web/src/util.ts", "export const util = 2;\n");
    write_file(
        root,
        "packages/web/src/staged.ts",
        "export const staged = 2;\n",
    );
    git_cmd(root, &["add", "packages/web/src/staged.ts"]);

    write_file(
        root,
        "packages/web/src/untracked.spec.ts",
        "export const untracked = true;\n",
    );
    write_file(
        root,
        "packages/web/src/fresh.ts",
        "export const fresh = 1;\n",
    );
    write_file(
        root,
        "packages/web/src/fresh.spec.ts",
        "import { fresh } from './fresh';\nexport const f = fresh;\n",
    );

    // Default includes untracked and scopes to --root packages/web
    let out_with_untracked = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--root", "packages/web"])
        .output()
        .unwrap();
    assert!(out_with_untracked.status.success());
    let s_untracked = stdout_str(&out_with_untracked);
    assert!(
        s_untracked.contains("src/util.spec.ts"),
        "got: {s_untracked}"
    );
    assert!(
        s_untracked.contains("src/staged.spec.ts"),
        "got: {s_untracked}"
    );
    assert!(
        s_untracked.contains("src/untracked.spec.ts"),
        "got: {s_untracked}"
    );
    assert!(
        s_untracked.contains("src/fresh.spec.ts"),
        "got: {s_untracked}"
    );
    assert!(
        !s_untracked.contains("server.spec.ts"),
        "got: {s_untracked}"
    );
    assert!(
        !s_untracked.contains("src/clean.spec.ts"),
        "got: {s_untracked}"
    );

    // `--no-untracked` excludes untracked files
    let out_no_untracked = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "-r", "packages/web", "--no-untracked"])
        .output()
        .unwrap();
    assert!(out_no_untracked.status.success());
    let s_no_untracked = stdout_str(&out_no_untracked);
    assert!(
        s_no_untracked.contains("src/util.spec.ts"),
        "got: {s_no_untracked}"
    );
    assert!(
        s_no_untracked.contains("src/staged.spec.ts"),
        "got: {s_no_untracked}"
    );
    assert!(
        !s_no_untracked.contains("src/untracked.spec.ts"),
        "got: {s_no_untracked}"
    );
    assert!(
        !s_no_untracked.contains("src/fresh.spec.ts"),
        "got: {s_no_untracked}"
    );

    // `--staged` checks only staged changes inside `--root`
    let out_staged = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--root", "packages/web", "--staged"])
        .output()
        .unwrap();
    assert!(out_staged.status.success());
    let s_staged = stdout_str(&out_staged);
    assert!(s_staged.contains("src/staged.spec.ts"), "got: {s_staged}");
    assert!(!s_staged.contains("src/util.spec.ts"), "got: {s_staged}");
    assert!(
        !s_staged.contains("src/untracked.spec.ts"),
        "got: {s_staged}"
    );

    // `--files` accepts explicit relative or absolute file paths
    let util_abs = root.join("packages/web/src/util.ts");
    let out_files = scopetest_cmd()
        .current_dir(root)
        .args([
            "affected",
            "--root",
            "packages/web",
            "--files",
            "src/clean.ts",
            "--files",
        ])
        .arg(&util_abs)
        .output()
        .unwrap();
    assert!(out_files.status.success());
    let s_files = stdout_str(&out_files);
    assert!(s_files.contains("src/clean.spec.ts"), "got: {s_files}");
    assert!(s_files.contains("src/util.spec.ts"), "got: {s_files}");
    assert!(!s_files.contains("src/staged.spec.ts"), "got: {s_files}");
    assert!(!s_files.contains("server.spec.ts"), "got: {s_files}");
}

#[test]
fn test_cli_json_threshold_config_preserve_and_ignore_type_imports() {
    // A) `-f json` distinct `tests` and `sources`, `--sources`, `--absolute`, `-f markdown`, `--verbose`, `--timings`
    let repo_json = init_git_repo();
    let root_a = repo_json.path();

    write_file(root_a, "src/a.ts", "export const a = 1;\n");
    write_file(
        root_a,
        "src/b.ts",
        "import { a } from './a';\nexport const b = a + 1;\n",
    );
    write_file(
        root_a,
        "src/b.spec.ts",
        "import { b } from './b';\nexport const testB = () => b;\n",
    );
    write_file(root_a, "src/other.spec.ts", "export const other = 1;\n");
    git_commit_all(root_a, "initial");
    git_cmd(root_a, &["checkout", "-b", "feat/json"]);
    write_file(root_a, "src/a.ts", "export const a = 2;\n");

    let out_json = scopetest_cmd()
        .current_dir(root_a)
        .args(["affected", "-f", "json", "--timings"])
        .output()
        .unwrap();
    assert!(out_json.status.success());
    let parsed: Value = serde_json::from_slice(&out_json.stdout).unwrap();
    assert_eq!(parsed["tests"], serde_json::json!(["src/b.spec.ts"]));
    assert_eq!(
        parsed["sources"],
        serde_json::json!(["src/a.ts", "src/b.ts"])
    );
    assert_eq!(parsed["stats"]["total_tests"], 2);
    assert_eq!(parsed["stats"]["affected_tests"], 1);
    assert_eq!(parsed["stats"]["total_sources"], 2);
    assert_eq!(parsed["stats"]["affected_sources"], 2);

    let out_sources = scopetest_cmd()
        .current_dir(root_a)
        .args(["affected", "--sources", "-f", "list"])
        .output()
        .unwrap();
    assert!(out_sources.status.success());
    let s_sources = stdout_str(&out_sources);
    assert!(s_sources.contains("src/a.ts"), "got: {s_sources}");
    assert!(s_sources.contains("src/b.ts"), "got: {s_sources}");
    assert!(!s_sources.contains("src/b.spec.ts"), "got: {s_sources}");

    let canon_root_a = fs::canonicalize(root_a).unwrap();
    let expected_abs = canon_root_a.join("src/b.spec.ts");
    let expected_abs_str = expected_abs.to_string_lossy();
    let out_abs = scopetest_cmd()
        .current_dir(root_a)
        .args(["affected", "--absolute", "--verbose"])
        .output()
        .unwrap();
    assert!(out_abs.status.success());
    let s_abs = stdout_str(&out_abs);
    assert!(
        s_abs.contains(expected_abs_str.as_ref()),
        "expected absolute path {}, got: {s_abs}",
        expected_abs.display()
    );

    let out_md = scopetest_cmd()
        .current_dir(root_a)
        .args(["affected", "-f", "markdown"])
        .output()
        .unwrap();
    assert!(out_md.status.success());
    let s_md = stdout_str(&out_md);
    assert!(
        s_md.contains("## Scopetest Affected Summary"),
        "got: {s_md}"
    );
    assert!(s_md.contains("src/b.spec.ts"), "got: {s_md}");

    // B) `--threshold 50%` and numeric `--threshold`
    let repo_thresh = init_git_repo();
    let root_b = repo_thresh.path();

    write_file(root_b, "src/shared.ts", "export const shared = 1;\n");
    write_file(
        root_b,
        "src/t1.spec.ts",
        "import { shared } from './shared';\nexport const t = shared;\n",
    );
    write_file(
        root_b,
        "src/t2.spec.ts",
        "import { shared } from './shared';\nexport const t = shared;\n",
    );
    write_file(
        root_b,
        "src/t3.spec.ts",
        "import { shared } from './shared';\nexport const t = shared;\n",
    );
    write_file(root_b, "src/isolated.ts", "export const isolated = 1;\n");
    write_file(
        root_b,
        "src/t4.spec.ts",
        "import { isolated } from './isolated';\nexport const t = isolated;\n",
    );
    git_commit_all(root_b, "initial");
    git_cmd(root_b, &["checkout", "-b", "feat/threshold"]);
    write_file(root_b, "src/shared.ts", "export const shared = 2;\n");

    // 3 of 4 = 75% > 50% -> threshold triggers run all (4 tests)
    let out_pct_hit = scopetest_cmd()
        .current_dir(root_b)
        .args(["affected", "--threshold", "50%", "-f", "json"])
        .output()
        .unwrap();
    assert!(out_pct_hit.status.success());
    let v_pct_hit: Value = serde_json::from_slice(&out_pct_hit.stdout).unwrap();
    let hit_tests = v_pct_hit["tests"].as_array().unwrap();
    assert_eq!(hit_tests.len(), 4, "got: {v_pct_hit}");

    // 3 of 4 = 75% <= 80% -> threshold NOT exceeded (only 3 tests)
    let out_pct_miss = scopetest_cmd()
        .current_dir(root_b)
        .args(["affected", "--threshold", "80%", "-f", "json"])
        .output()
        .unwrap();
    assert!(out_pct_miss.status.success());
    let v_pct_miss: Value = serde_json::from_slice(&out_pct_miss.stdout).unwrap();
    let miss_tests = v_pct_miss["tests"].as_array().unwrap();
    assert_eq!(miss_tests.len(), 3, "got: {v_pct_miss}");

    // Numeric threshold 2 -> 3 > 2 -> all 4 tests
    let out_num_hit = scopetest_cmd()
        .current_dir(root_b)
        .args(["affected", "--threshold", "2", "-f", "json"])
        .output()
        .unwrap();
    assert!(out_num_hit.status.success());
    let v_num_hit: Value = serde_json::from_slice(&out_num_hit.stdout).unwrap();
    assert_eq!(v_num_hit["tests"].as_array().unwrap().len(), 4);

    // C) `--no-barrel-expand` absence must NOT override `.scopetestrc.json` `"expandBarrels": false`
    let repo_cfg = init_git_repo();
    let root_c = repo_cfg.path();

    write_file(root_c, ".scopetestrc.json", r#"{"expandBarrels": false}"#);
    write_file(root_c, "src/barrel/a.ts", "export const A = 1;\n");
    write_file(root_c, "src/barrel/b.ts", "export const B = 2;\n");
    write_file(
        root_c,
        "src/barrel/index.ts",
        "export { A } from './a';\nexport { B } from './b';\n",
    );
    write_file(
        root_c,
        "src/a.spec.ts",
        "import { A } from './barrel';\nexport const ta = A;\n",
    );
    write_file(
        root_c,
        "src/b.spec.ts",
        "import { B } from './barrel';\nexport const tb = B;\n",
    );
    git_commit_all(root_c, "initial");
    git_cmd(root_c, &["checkout", "-b", "feat/barrel-config"]);
    write_file(root_c, "src/barrel/a.ts", "export const A = 99;\n");

    let out_cfg_false = scopetest_cmd()
        .current_dir(root_c)
        .args(["affected", "--no-cache"])
        .output()
        .unwrap();
    assert!(out_cfg_false.status.success());
    let s_cfg_false = stdout_str(&out_cfg_false);
    assert!(s_cfg_false.contains("src/a.spec.ts"), "got: {s_cfg_false}");
    assert!(
        s_cfg_false.contains("src/b.spec.ts"),
        "config expandBarrels=false must be preserved without --no-barrel-expand, got: {s_cfg_false}"
    );

    write_file(root_c, ".scopetestrc.json", r#"{"expandBarrels": true}"#);
    // Use `--files` so editing `.scopetestrc.json` (which is a global dependency in git diffs)
    // does not trigger global invalidation while we specifically test `expandBarrels: true`.
    let out_cfg_true = scopetest_cmd()
        .current_dir(root_c)
        .args(["affected", "--no-cache", "--files", "src/barrel/a.ts"])
        .output()
        .unwrap();
    assert!(out_cfg_true.status.success());
    let s_cfg_true = stdout_str(&out_cfg_true);
    assert!(s_cfg_true.contains("src/a.spec.ts"), "got: {s_cfg_true}");
    assert!(!s_cfg_true.contains("src/b.spec.ts"), "got: {s_cfg_true}");

    let out_flag_override = scopetest_cmd()
        .current_dir(root_c)
        .args([
            "affected",
            "--no-cache",
            "--no-barrel-expand",
            "--files",
            "src/barrel/a.ts",
        ])
        .output()
        .unwrap();
    assert!(out_flag_override.status.success());
    let s_flag_override = stdout_str(&out_flag_override);
    assert!(
        s_flag_override.contains("src/a.spec.ts"),
        "got: {s_flag_override}"
    );
    assert!(
        s_flag_override.contains("src/b.spec.ts"),
        "got: {s_flag_override}"
    );

    // D) `--ignore-type-imports` skips pure `import type` edges
    let repo_types = init_git_repo();
    let root_d = repo_types.path();

    write_file(
        root_d,
        "src/models.ts",
        "export interface Item { id: string; }\nexport const DEFAULT_ID = '0';\n",
    );
    write_file(
        root_d,
        "src/type_only.spec.ts",
        "import type { Item } from './models';\nexport const readId = (item: Item) => item.id;\n",
    );
    write_file(
        root_d,
        "src/runtime.spec.ts",
        "import { DEFAULT_ID } from './models';\nexport const id = DEFAULT_ID;\n",
    );
    git_commit_all(root_d, "initial");
    git_cmd(root_d, &["checkout", "-b", "feat/ignore-types"]);
    write_file(
        root_d,
        "src/models.ts",
        "export interface Item { id: string; label?: string; }\nexport const DEFAULT_ID = '1';\n",
    );

    let out_with_types = scopetest_cmd()
        .current_dir(root_d)
        .args(["affected"])
        .output()
        .unwrap();
    assert!(out_with_types.status.success());
    let s_with_types = stdout_str(&out_with_types);
    assert!(
        s_with_types.contains("src/type_only.spec.ts"),
        "got: {s_with_types}"
    );
    assert!(
        s_with_types.contains("src/runtime.spec.ts"),
        "got: {s_with_types}"
    );

    let out_ignore_types = scopetest_cmd()
        .current_dir(root_d)
        .args(["affected", "--ignore-type-imports"])
        .output()
        .unwrap();
    assert!(out_ignore_types.status.success());
    let s_ignore_types = stdout_str(&out_ignore_types);
    assert!(
        !s_ignore_types.contains("src/type_only.spec.ts"),
        "got: {s_ignore_types}"
    );
    assert!(
        s_ignore_types.contains("src/runtime.spec.ts"),
        "got: {s_ignore_types}"
    );
}

#[test]
fn test_cli_exec_special_path_quoting_and_missing_placeholder() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(
        root,
        "app/(auth)/[id]/page.tsx",
        "export const Page = () => 'id';\n",
    );
    write_file(
        root,
        "app/(auth)/[id]/page.spec.tsx",
        "import { Page } from './page';\nexport const spec = () => Page();\n",
    );
    write_file(
        root,
        "app/(auth)/[id]/with space.spec.tsx",
        "import { Page } from './page';\nexport const specSpace = () => Page();\n",
    );

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/exec"]);
    write_file(
        root,
        "app/(auth)/[id]/page.tsx",
        "export const Page = () => 'updated';\n",
    );

    #[cfg(not(windows))]
    {
        let out_exec = scopetest_cmd()
            .current_dir(root)
            .args([
                "affected",
                "--exec",
                "for f in {}; do test -f \"$f\" || exit 1; printf 'EXEC:%s\\n' \"$f\"; done",
            ])
            .output()
            .unwrap();
        assert!(
            out_exec.status.success(),
            "exec failed: stdout={}, stderr={}",
            String::from_utf8_lossy(&out_exec.stdout),
            String::from_utf8_lossy(&out_exec.stderr)
        );
        let s_exec = stdout_str(&out_exec);
        assert!(
            s_exec.contains("EXEC:app/(auth)/[id]/page.spec.tsx"),
            "got: {s_exec}"
        );
        assert!(
            s_exec.contains("EXEC:app/(auth)/[id]/with space.spec.tsx"),
            "got: {s_exec}"
        );

        let out_batch = scopetest_cmd()
            .current_dir(root)
            .args([
                "affected",
                "-x",
                "test -f {} && printf 'ONE:%s\\n' {}",
                "--batch-size",
                "1",
            ])
            .output()
            .unwrap();
        assert!(out_batch.status.success());
        let s_batch = stdout_str(&out_batch);
        assert!(
            s_batch.contains("ONE:app/(auth)/[id]/page.spec.tsx"),
            "got: {s_batch}"
        );
        assert!(
            s_batch.contains("ONE:app/(auth)/[id]/with space.spec.tsx"),
            "got: {s_batch}"
        );

        scopetest_cmd()
            .current_dir(root)
            .args(["affected", "--fail-fast", "-x", "false {}"])
            .assert()
            .failure();
    }

    #[cfg(windows)]
    {
        let out_exec = scopetest_cmd()
            .current_dir(root)
            .args(["affected", "--exec", "echo {}"])
            .output()
            .unwrap();
        assert!(out_exec.status.success());
        let s_exec = stdout_str(&out_exec);
        assert!(s_exec.contains("page.spec.tsx"), "got: {s_exec}");
    }

    // Missing `{}` placeholder must error cleanly
    scopetest_cmd()
        .current_dir(root)
        .args(["affected", "--exec", "echo hello"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("{}"));
}

#[test]
fn test_cli_why_and_why_all_and_json() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(root, "src/core.ts", "export const core = 1;\n");
    write_file(
        root,
        "src/left.ts",
        "import { core } from './core';\nexport const left = core;\n",
    );
    write_file(
        root,
        "src/right.ts",
        "import { core } from './core';\nexport const right = core;\n",
    );
    write_file(
        root,
        "src/app.spec.ts",
        "import { left } from './left';\nimport { right } from './right';\nexport const app = [left, right];\n",
    );
    write_file(
        root,
        "src/type_only.ts",
        "export interface Meta { id: string; }\n",
    );
    write_file(
        root,
        "src/typed.spec.ts",
        "import type { Meta } from './type_only';\nexport const useMeta = (m: Meta) => m.id;\n",
    );
    write_file(root, "src/unrelated.spec.ts", "export const u = 1;\n");

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/why"]);
    write_file(root, "src/core.ts", "export const core = 2;\n");
    write_file(
        root,
        "src/type_only.ts",
        "export interface Meta { id: string; tag?: string; }\n",
    );

    // 1) `why` shortest path has consistent `test -> ... -> changed` direction
    let out_why = scopetest_cmd()
        .current_dir(root)
        .args(["why", "src/app.spec.ts"])
        .output()
        .unwrap();
    assert!(out_why.status.success());
    let s_why = stdout_str(&out_why);
    assert!(
        s_why.contains("src/app.spec.ts → src/left.ts → src/core.ts")
            || s_why.contains("src/app.spec.ts → src/right.ts → src/core.ts"),
        "expected `test → ... → changed` chain, got: {s_why}"
    );

    // 2) `why --all` includes both diamond branches in `test -> ... -> changed` direction
    let out_all = scopetest_cmd()
        .current_dir(root)
        .args(["why", "src/app.spec.ts", "--all"])
        .output()
        .unwrap();
    assert!(out_all.status.success());
    let s_all = stdout_str(&out_all);
    assert!(
        s_all.contains("src/app.spec.ts → src/left.ts → src/core.ts"),
        "got: {s_all}"
    );
    assert!(
        s_all.contains("src/app.spec.ts → src/right.ts → src/core.ts"),
        "got: {s_all}"
    );

    // 3) `why -f json` and `why --all -f json`
    let out_json = scopetest_cmd()
        .current_dir(root)
        .args(["why", "src/app.spec.ts", "-f", "json"])
        .output()
        .unwrap();
    assert!(out_json.status.success());
    let val_json: Value = serde_json::from_slice(&out_json.stdout).unwrap();
    assert!(
        contains_json_string_array(
            &val_json,
            &["src/app.spec.ts", "src/left.ts", "src/core.ts"]
        ) || contains_json_string_array(
            &val_json,
            &["src/app.spec.ts", "src/right.ts", "src/core.ts"]
        ),
        "unexpected why json output: {val_json}"
    );

    let out_all_json = scopetest_cmd()
        .current_dir(root)
        .args(["why", "src/app.spec.ts", "--all", "-f", "json"])
        .output()
        .unwrap();
    assert!(out_all_json.status.success());
    let val_all_json: Value = serde_json::from_slice(&out_all_json.stdout).unwrap();
    assert!(
        contains_json_string_array(
            &val_all_json,
            &["src/app.spec.ts", "src/left.ts", "src/core.ts"]
        ),
        "missing left path in why --all json: {val_all_json}"
    );
    assert!(
        contains_json_string_array(
            &val_all_json,
            &["src/app.spec.ts", "src/right.ts", "src/core.ts"]
        ),
        "missing right path in why --all json: {val_all_json}"
    );

    // 4) `NotInGraph` exits non-zero
    scopetest_cmd()
        .current_dir(root)
        .args(["why", "src/does_not_exist.spec.ts"])
        .assert()
        .failure();

    // 5) `NotAffected` exits zero
    scopetest_cmd()
        .current_dir(root)
        .args(["why", "src/unrelated.spec.ts"])
        .assert()
        .success();

    // 6) `--ignore-type-imports` skips pure type-only dependency in `why`
    let out_ignore_type = scopetest_cmd()
        .current_dir(root)
        .args(["why", "src/typed.spec.ts", "--ignore-type-imports"])
        .output()
        .unwrap();
    assert!(out_ignore_type.status.success());
    let s_ignore_type = stdout_str(&out_ignore_type);
    assert!(
        !s_ignore_type.contains("src/typed.spec.ts → src/type_only.ts"),
        "got: {s_ignore_type}"
    );
}

#[test]
fn test_cli_barrel_analyze_and_find_with_root() {
    let proj = TempDir::new().unwrap();
    let root = proj.path();
    let caller_cwd = TempDir::new().unwrap();

    write_file(
        root,
        "packages/ui/src/Button.tsx",
        "export const Button = () => null;\n",
    );
    write_file(
        root,
        "packages/ui/src/index.ts",
        "export { Button } from './Button';\n",
    );

    write_file(
        root,
        "packages/core/src/math.ts",
        "export const add = (a: number, b: number) => a + b;\n",
    );
    write_file(
        root,
        "packages/core/src/index.ts",
        "export * from './math';\nexport const VERSION = 1;\n",
    );

    // Non-barrel index.ts (local declarations only)
    write_file(
        root,
        "packages/plain/src/index.ts",
        "export const LOCAL_ONLY = 1;\n",
    );

    // Barrel with unresolved re-export (tests header count == printed entry count)
    write_file(
        root,
        "packages/broken/src/index.ts",
        "export { Missing } from './missing';\n",
    );

    // Run `barrel analyze` from a completely different working directory using `--root`
    let out_analyze_ui = scopetest_cmd()
        .current_dir(caller_cwd.path())
        .args(["barrel", "analyze", "packages/ui/src/index.ts", "--root"])
        .arg(root)
        .output()
        .unwrap();
    assert!(
        out_analyze_ui.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_analyze_ui.stderr)
    );
    let s_ui = stdout_str(&out_analyze_ui);
    assert!(s_ui.contains("Button"), "got: {s_ui}");
    assert!(s_ui.contains("packages/ui/src/Button.tsx"), "got: {s_ui}");

    let out_analyze_core = scopetest_cmd()
        .current_dir(caller_cwd.path())
        .args(["barrel", "analyze", "packages/core/src/index.ts", "-r"])
        .arg(root)
        .output()
        .unwrap();
    assert!(out_analyze_core.status.success());
    let s_core = stdout_str(&out_analyze_core);
    assert!(s_core.contains("add"), "got: {s_core}");
    assert!(
        s_core.contains("packages/core/src/math.ts"),
        "got: {s_core}"
    );
    assert!(s_core.contains("VERSION"), "got: {s_core}");
    assert!(
        s_core.contains("packages/core/src/index.ts"),
        "got: {s_core}"
    );

    // Run `barrel find --root` from `caller_cwd` and verify header count == printed entries
    let out_find_all = scopetest_cmd()
        .current_dir(caller_cwd.path())
        .args(["barrel", "find", "--root"])
        .arg(root)
        .output()
        .unwrap();
    assert!(out_find_all.status.success());
    let s_find_all = stdout_str(&out_find_all);
    let (header_count_all, entries_all) = parse_barrel_find_output(&s_find_all);
    assert_eq!(
        header_count_all,
        entries_all.len(),
        "barrel find header count ({header_count_all}) must match printed entries ({}):\n{s_find_all}",
        entries_all.len()
    );
    assert!(header_count_all >= 2, "got: {s_find_all}");
    assert!(
        s_find_all.contains("packages/ui/src/index.ts"),
        "got: {s_find_all}"
    );
    assert!(
        s_find_all.contains("packages/core/src/index.ts"),
        "got: {s_find_all}"
    );
    assert!(
        !s_find_all.contains("packages/plain/src/index.ts"),
        "non-barrel plain/src/index.ts must not be listed, got: {s_find_all}"
    );

    // Run `barrel find -d <subdir> -r <root>` from `caller_cwd`
    let out_find_sub = scopetest_cmd()
        .current_dir(caller_cwd.path())
        .args(["barrel", "find", "-d", "packages/ui", "-r"])
        .arg(root)
        .output()
        .unwrap();
    assert!(out_find_sub.status.success());
    let s_find_sub = stdout_str(&out_find_sub);
    let (header_count_sub, entries_sub) = parse_barrel_find_output(&s_find_sub);
    assert_eq!(header_count_sub, 1, "got: {s_find_sub}");
    assert_eq!(entries_sub.len(), 1, "got: {s_find_sub}");
    assert!(
        s_find_sub.contains("packages/ui/src/index.ts"),
        "got: {s_find_sub}"
    );
    assert!(
        !s_find_sub.contains("packages/core/src/index.ts"),
        "got: {s_find_sub}"
    );
}

fn parse_barrel_find_output(stdout: &str) -> (usize, Vec<String>) {
    let mut lines = stdout.lines();
    let mut header_count = None;
    let mut entries = Vec::new();

    for line in &mut lines {
        let trimmed = line.trim();
        if trimmed.starts_with("Found ") && trimmed.contains("barrel") {
            let count = trimmed
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or_else(|| panic!("failed to parse header count from '{trimmed}'"));
            header_count = Some(count);
            break;
        }
    }

    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("Total:") {
            continue;
        }
        entries.push(trimmed.to_string());
    }

    (
        header_count.unwrap_or_else(|| panic!("missing barrel find header in:\n{stdout}")),
        entries,
    )
}
