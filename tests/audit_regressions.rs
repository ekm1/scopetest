use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::path::Path;
use std::time::{Duration, SystemTime};

use assert_cmd::Command;
use scopetest::cache::CacheManager;
use scopetest::symbol::{ChangedSymbols, diff_exported_symbols};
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

fn run_scopetest(root: &Path, args: &[&str]) -> std::process::Output {
    scopetest_cmd()
        .current_dir(root)
        .args(args)
        .output()
        .unwrap()
}

fn assert_ok(output: &std::process::Output, context: &str) {
    assert!(
        output.status.success(),
        "{context} failed (status: {:?})\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout_str(output),
        stderr_str(output)
    );
}

fn list_lines(output: &std::process::Output) -> Vec<String> {
    stdout_str(output)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn set_mtime(path: &Path, secs: u64, nanos: u32) {
    let ts = SystemTime::UNIX_EPOCH + Duration::new(secs, nanos);
    OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(ts)
        .unwrap();
}

// Item 1: Barrel-only edit selects affected tests across no-cache, cached, symbol-level, and `why`.
#[test]
fn test_audit_item1_barrel_only_edit_selects_and_explains() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(root, ".gitignore", ".scopetest/\n");
    write_file(
        root,
        "src/barrel/v1.ts",
        "export const widget = () => 'v1';\n",
    );
    write_file(
        root,
        "src/barrel/v2.ts",
        "export const widget = () => 'v2';\n",
    );
    write_file(
        root,
        "src/barrel/index.ts",
        "export { widget } from './v1';\n",
    );
    write_file(
        root,
        "src/app.spec.ts",
        "import { widget } from './barrel';\nexport const run = () => widget();\n",
    );
    write_file(root, "src/unrelated.ts", "export const unrelated = 1;\n");
    write_file(
        root,
        "src/unrelated.spec.ts",
        "import { unrelated } from './unrelated';\nexport const runOther = () => unrelated;\n",
    );
    git_commit_all(root, "initial");

    // Warm the cache before editing the barrel.
    let build = run_scopetest(root, &["build"]);
    assert_ok(&build, "scopetest build");
    assert!(root.join(".scopetest/cache.bin").is_file());

    // Edit ONLY src/barrel/index.ts to re-export from v2 instead of v1.
    write_file(
        root,
        "src/barrel/index.ts",
        "export { widget } from './v2';\n",
    );

    let no_cache = run_scopetest(
        root,
        &["affected", "--base", "HEAD", "--no-cache", "-f", "list"],
    );
    assert_ok(&no_cache, "affected --base HEAD --no-cache");
    assert_eq!(list_lines(&no_cache), vec!["src/app.spec.ts"]);

    let cached = run_scopetest(root, &["affected", "--base", "HEAD", "-f", "list"]);
    assert_ok(&cached, "affected --base HEAD (cached)");
    assert_eq!(list_lines(&cached), vec!["src/app.spec.ts"]);

    let sym_level = run_scopetest(
        root,
        &["affected", "--base", "HEAD", "--symbol-level", "-f", "list"],
    );
    assert_ok(&sym_level, "affected --base HEAD --symbol-level");
    assert_eq!(list_lines(&sym_level), vec!["src/app.spec.ts"]);

    let why = run_scopetest(
        root,
        &["why", "src/app.spec.ts", "--base", "HEAD", "-f", "json"],
    );
    assert_ok(&why, "why src/app.spec.ts --base HEAD -f json");
    let why_json = parse_json_stdout(&why);
    assert_eq!(why_json["in_graph"], true);
    assert_eq!(why_json["affected"], true);
    assert_eq!(
        why_json["paths"],
        serde_json::json!([["src/app.spec.ts", "src/barrel/index.ts"]])
    );
}

// Item 2: Namespace re-exports (`export * as` and `import * as; export { ... }`) with `--symbol-level`.
#[test]
fn test_audit_item2_namespace_reexports_with_symbol_level() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(
        root,
        "src/a.ts",
        "export function foo(): number {\n  return 1;\n}\nexport function bar(): number {\n  return 2;\n}\n",
    );
    write_file(
        root,
        "src/barrel1/index.ts",
        "export * as utils from '../a';\n",
    );
    write_file(
        root,
        "src/ns_reexport.spec.ts",
        "import { utils } from './barrel1';\nexport const run = () => utils.foo();\n",
    );
    write_file(
        root,
        "src/barrel2/index.ts",
        "import * as ns from '../a';\nexport { ns };\n",
    );
    write_file(
        root,
        "src/ns_import_export.spec.ts",
        "import { ns } from './barrel2';\nexport const run = () => ns.foo();\n",
    );
    write_file(
        root,
        "src/bar_only.spec.ts",
        "import { bar } from './a';\nexport const run = () => bar();\n",
    );
    git_commit_all(root, "initial");

    // Edit only `foo` body in src/a.ts.
    write_file(
        root,
        "src/a.ts",
        "export function foo(): number {\n  return 999;\n}\nexport function bar(): number {\n  return 2;\n}\n",
    );

    let out = run_scopetest(
        root,
        &["affected", "--base", "HEAD", "--symbol-level", "-f", "json"],
    );
    assert_ok(&out, "affected --base HEAD --symbol-level");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["tests"],
        serde_json::json!(["src/ns_import_export.spec.ts", "src/ns_reexport.spec.ts"])
    );
}

// Items 3 & 4: `barrel rewrite` preserves namespace re-exports and ESM `.js` extensions.
#[test]
fn test_audit_items3_4_barrel_rewrite_namespace_and_esm_js_ext() {
    // Case A: namespace re-export `export * as utils from '../a'` rewrites to `import * as utils`.
    {
        let repo = init_git_repo();
        let root = repo.path();

        write_file(root, "src/a.ts", "export const foo = 1;\n");
        write_file(
            root,
            "src/barrel/index.ts",
            "export * as utils from '../a';\n",
        );
        let original_spec =
            "import { utils } from './barrel';\nexport const run = () => utils.foo;\n";
        write_file(root, "src/consumer.spec.ts", original_spec);

        let out = run_scopetest(
            root,
            &[
                "barrel",
                "rewrite",
                "src/consumer.spec.ts",
                "--dry-run",
                "-f",
                "json",
            ],
        );
        assert_ok(&out, "barrel rewrite namespace dry-run");
        let json = parse_json_stdout(&out);
        let results = json
            .as_array()
            .expect("expected JSON array of rewrite results");
        assert_eq!(results.len(), 1, "expected 1 rewrite result: {json}");
        let rewritten = results[0]["rewritten"].as_str().unwrap();
        assert!(
            rewritten.contains("import * as utils from './a';"),
            "expected namespace import rewrite, got:\n{rewritten}"
        );
        assert!(
            !rewritten.contains("import { utils }"),
            "must not emit invalid named import `import {{ utils }}`, got:\n{rewritten}"
        );

        // Dry run must leave disk file untouched.
        assert_eq!(
            fs::read_to_string(root.join("src/consumer.spec.ts")).unwrap(),
            original_spec
        );
    }

    // Case B: NodeNext/ESM spec importing `./barrel/index.js` preserves `.js` extension.
    {
        let repo = init_git_repo();
        let root = repo.path();

        write_file(
            root,
            "package.json",
            r#"{"name": "esm-app", "type": "module"}"#,
        );
        write_file(
            root,
            "tsconfig.json",
            r#"{"compilerOptions": {"module": "NodeNext", "moduleResolution": "NodeNext"}}"#,
        );
        write_file(root, "src/barrel/widget.ts", "export const widget = 42;\n");
        write_file(
            root,
            "src/barrel/index.ts",
            "export { widget } from './widget.js';\n",
        );
        write_file(
            root,
            "src/esm.spec.ts",
            "import { widget } from './barrel/index.js';\nexport const run = () => widget;\n",
        );

        let out = run_scopetest(
            root,
            &[
                "barrel",
                "rewrite",
                "src/esm.spec.ts",
                "--dry-run",
                "-f",
                "json",
            ],
        );
        assert_ok(&out, "barrel rewrite ESM .js dry-run");
        let json = parse_json_stdout(&out);
        let results = json
            .as_array()
            .expect("expected JSON array of rewrite results");
        assert_eq!(results.len(), 1, "expected 1 rewrite result: {json}");
        let rewritten = results[0]["rewritten"].as_str().unwrap();
        assert!(
            rewritten.contains("import { widget } from './barrel/widget.js';"),
            "expected .js extension to be preserved in rewrite, got:\n{rewritten}"
        );
    }
}

// Item 5: Deleted file selects dependents consistently across Run 1, Run 2 (cached), and `--no-cache`.
#[test]
fn test_audit_item5_deleted_file_across_cached_runs_and_no_cache() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(root, ".gitignore", ".scopetest/\n");
    write_file(root, "src/leaf.ts", "export const leaf = 1;\n");
    write_file(
        root,
        "src/mid.ts",
        "import { leaf } from './leaf';\nexport const mid = () => leaf + 1;\n",
    );
    write_file(
        root,
        "src/mid.spec.ts",
        "import { mid } from './mid';\nexport const run = () => mid();\n",
    );
    write_file(root, "src/unrelated.ts", "export const unrelated = 1;\n");
    write_file(
        root,
        "src/unrelated.spec.ts",
        "import { unrelated } from './unrelated';\nexport const run = () => unrelated;\n",
    );
    git_commit_all(root, "initial");

    let build = run_scopetest(root, &["build"]);
    assert_ok(&build, "scopetest build");

    fs::remove_file(root.join("src/leaf.ts")).unwrap();

    let run1 = run_scopetest(root, &["affected", "--base", "HEAD", "-f", "list"]);
    assert_ok(&run1, "affected Run 1 (cached)");
    assert_eq!(list_lines(&run1), vec!["src/mid.spec.ts"]);

    let run2 = run_scopetest(root, &["affected", "--base", "HEAD", "-f", "list"]);
    assert_ok(&run2, "affected Run 2 (cached)");
    assert_eq!(list_lines(&run2), vec!["src/mid.spec.ts"]);

    let no_cache = run_scopetest(
        root,
        &["affected", "--base", "HEAD", "--no-cache", "-f", "list"],
    );
    assert_ok(&no_cache, "affected Run 3 (--no-cache)");
    assert_eq!(list_lines(&no_cache), vec!["src/mid.spec.ts"]);
}

// Item 6: Delete then restore file in cached mode restores graph edges for subsequent edits.
#[test]
fn test_audit_item6_delete_then_restore_file_in_cached_mode() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(root, ".gitignore", ".scopetest/\n");
    write_file(root, "src/leaf.ts", "export const leaf = 1;\n");
    write_file(
        root,
        "src/mid.ts",
        "import { leaf } from './leaf';\nexport const mid = () => leaf + 1;\n",
    );
    write_file(
        root,
        "src/mid.spec.ts",
        "import { mid } from './mid';\nexport const run = () => mid();\n",
    );
    write_file(root, "src/unrelated.ts", "export const unrelated = 1;\n");
    write_file(
        root,
        "src/unrelated.spec.ts",
        "import { unrelated } from './unrelated';\nexport const run = () => unrelated;\n",
    );
    git_commit_all(root, "initial");

    let build = run_scopetest(root, &["build"]);
    assert_ok(&build, "scopetest build");

    // Delete leaf.ts and run affected to persist the deletion in cache.
    fs::remove_file(root.join("src/leaf.ts")).unwrap();
    let after_delete = run_scopetest(root, &["affected", "--base", "HEAD", "-f", "list"]);
    assert_ok(&after_delete, "affected after delete");
    assert_eq!(list_lines(&after_delete), vec!["src/mid.spec.ts"]);

    // Restore leaf.ts and run affected to persist restoration in cache.
    git_cmd(root, &["checkout", "--", "src/leaf.ts"]);
    let after_restore = run_scopetest(root, &["affected", "--base", "HEAD", "-f", "list"]);
    assert_ok(&after_restore, "affected after restore");
    assert!(
        list_lines(&after_restore).is_empty(),
        "expected no affected tests right after restoring leaf.ts, got: {:?}",
        list_lines(&after_restore)
    );

    // Edit leaf.ts (change both content and length so staleness is unambiguous) and compare cached vs --no-cache.
    write_file(root, "src/leaf.ts", "export const leaf = 123456;\n");
    let cached = run_scopetest(root, &["affected", "--base", "HEAD", "-f", "list"]);
    assert_ok(&cached, "affected after edit (cached)");
    let no_cache = run_scopetest(
        root,
        &["affected", "--base", "HEAD", "--no-cache", "-f", "list"],
    );
    assert_ok(&no_cache, "affected after edit (--no-cache)");

    assert_eq!(list_lines(&cached), list_lines(&no_cache));
    assert_eq!(list_lines(&cached), vec!["src/mid.spec.ts"]);
}

// Item 7: Moving an export between files behind `export *` updates cached barrel-expanded edges.
#[test]
fn test_audit_item7_move_export_behind_export_star_in_cached_mode() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(root, ".gitignore", ".scopetest/\n");
    write_file(root, "src/a.ts", "export const foo = 1;\n");
    write_file(root, "src/b.ts", "export const bar = 2;\n");
    write_file(
        root,
        "src/index.ts",
        "export * from './a';\nexport * from './b';\n",
    );
    write_file(
        root,
        "src/app.spec.ts",
        "import { foo } from './index';\nexport const run = () => foo;\n",
    );
    write_file(
        root,
        "src/bar.spec.ts",
        "import { bar } from './index';\nexport const run = () => bar;\n",
    );
    git_commit_all(root, "initial");

    let build = run_scopetest(root, &["build"]);
    assert_ok(&build, "scopetest build");

    // Move `foo` from src/a.ts to src/b.ts and update the cache incrementally.
    write_file(root, "src/a.ts", "export const onlyA = 0;\n");
    write_file(
        root,
        "src/b.ts",
        "export const bar = 2;\nexport const foo = 10;\n",
    );
    let move_run = run_scopetest(root, &["affected", "--base", "HEAD", "-f", "list"]);
    assert_ok(&move_run, "affected after moving export");

    git_commit_all(root, "move foo from a to b");

    // Now edit `foo` in src/b.ts and confirm cached output matches --no-cache and selects src/app.spec.ts.
    write_file(
        root,
        "src/b.ts",
        "export const bar = 2;\nexport const foo = 99999;\n",
    );
    let cached = run_scopetest(root, &["affected", "--base", "HEAD", "-f", "list"]);
    assert_ok(&cached, "affected after editing moved export (cached)");
    let no_cache = run_scopetest(
        root,
        &["affected", "--base", "HEAD", "--no-cache", "-f", "list"],
    );
    assert_ok(
        &no_cache,
        "affected after editing moved export (--no-cache)",
    );

    let cached_list = list_lines(&cached);
    let no_cache_list = list_lines(&no_cache);
    assert_eq!(cached_list, no_cache_list);
    assert!(
        cached_list.iter().any(|p| p == "src/app.spec.ts"),
        "expected src/app.spec.ts to be selected, got: {cached_list:?}"
    );
}

// Item 8: Nested `package.json` `#imports` and extended `tsconfig.base.json` invalidate the cache.
#[test]
fn test_audit_item8_nested_package_imports_and_tsconfig_extends_cache_invalidation() {
    // Sub-case A: nested sub/package.json `#imports` change invalidates cache.
    {
        let repo = init_git_repo();
        let root = repo.path();

        write_file(root, ".gitignore", ".scopetest/\n");
        write_file(
            root,
            "sub/package.json",
            r##"{"name": "sub", "imports": {"#impl": "./a.ts"}}"##,
        );
        write_file(root, "sub/a.ts", "export const impl = 'a';\n");
        write_file(root, "sub/b.ts", "export const impl = 'b';\n");
        write_file(
            root,
            "sub/app.spec.ts",
            "import { impl } from '#impl';\nexport const run = () => impl;\n",
        );
        write_file(root, "sub/other.ts", "export const other = 1;\n");
        write_file(
            root,
            "sub/other.spec.ts",
            "import { other } from './other';\nexport const run = () => other;\n",
        );
        git_commit_all(root, "initial");

        let build = run_scopetest(root, &["build"]);
        assert_ok(&build, "build before #imports edit");

        // Retarget #impl -> ./b.ts and commit so package.json diffing doesn't trigger package-wide invalidation.
        write_file(
            root,
            "sub/package.json",
            r##"{"name": "sub", "imports": {"#impl": "./b.ts"}}"##,
        );
        git_commit_all(root, "retarget #impl to b.ts");

        write_file(root, "sub/b.ts", "export const impl = 'b-modified';\n");

        let cached = run_scopetest(root, &["affected", "--base", "HEAD", "-f", "list"]);
        assert_ok(&cached, "cached affected after #imports change");
        let no_cache = run_scopetest(
            root,
            &["affected", "--base", "HEAD", "--no-cache", "-f", "list"],
        );
        assert_ok(&no_cache, "no-cache affected after #imports change");

        assert_eq!(list_lines(&cached), list_lines(&no_cache));
        assert_eq!(list_lines(&cached), vec!["sub/app.spec.ts"]);
    }

    // Sub-case B: extended tsconfig.base.json `paths` change invalidates cache.
    {
        let repo = init_git_repo();
        let root = repo.path();

        write_file(root, ".gitignore", ".scopetest/\n");
        write_file(
            root,
            "tsconfig.base.json",
            r#"{"compilerOptions": {"baseUrl": ".", "paths": {"@impl/*": ["src/v1/*"]}}}"#,
        );
        write_file(
            root,
            "tsconfig.json",
            r#"{"extends": "./tsconfig.base.json"}"#,
        );
        write_file(root, "src/v1/mod.ts", "export const val = 'v1';\n");
        write_file(root, "src/v2/mod.ts", "export const val = 'v2';\n");
        write_file(
            root,
            "src/app.spec.ts",
            "import { val } from '@impl/mod';\nexport const run = () => val;\n",
        );
        write_file(root, "src/other.ts", "export const other = 1;\n");
        write_file(
            root,
            "src/other.spec.ts",
            "import { other } from './other';\nexport const run = () => other;\n",
        );
        git_commit_all(root, "initial");

        let build = run_scopetest(root, &["build"]);
        assert_ok(&build, "build before tsconfig.base.json edit");

        // Retarget @impl/* -> src/v2/* in tsconfig.base.json and commit so global-dep invalidation does not mask cache behavior.
        write_file(
            root,
            "tsconfig.base.json",
            r#"{"compilerOptions": {"baseUrl": ".", "paths": {"@impl/*": ["src/v2/*"]}}}"#,
        );
        git_commit_all(root, "retarget tsconfig.base.json paths to v2");

        write_file(root, "src/v2/mod.ts", "export const val = 'v2-modified';\n");

        let cached = run_scopetest(root, &["affected", "--base", "HEAD", "-f", "list"]);
        assert_ok(&cached, "cached affected after tsconfig.base.json change");
        let no_cache = run_scopetest(
            root,
            &["affected", "--base", "HEAD", "--no-cache", "-f", "list"],
        );
        assert_ok(
            &no_cache,
            "no-cache affected after tsconfig.base.json change",
        );

        assert_eq!(list_lines(&cached), list_lines(&no_cache));
        assert_eq!(list_lines(&cached), vec!["src/app.spec.ts"]);
    }
}

// Item 10: Timestamp-only `touch` refreshes persisted cache metadata so subsequent runs don't re-hash.
#[test]
fn test_audit_item10_timestamp_only_touch_refreshes_cache_metadata() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(root, ".gitignore", ".scopetest/\n");
    write_file(root, "src/a.ts", "export const a = 1;\n");
    write_file(
        root,
        "src/a.spec.ts",
        "import { a } from './a';\nexport const run = () => a;\n",
    );
    git_commit_all(root, "initial");

    let a_path = root.join("src/a.ts");
    set_mtime(&a_path, 1_700_000_000, 100_000_000);

    let build = run_scopetest(root, &["build"]);
    assert_ok(&build, "scopetest build");

    let cache_file = root.join(".scopetest/cache.bin");
    let bytes_before = fs::read(&cache_file).unwrap();
    let graph_before = CacheManager::new(root).load(None).unwrap().unwrap();
    let a_id_before = graph_before.get_file_id(Path::new("src/a.ts")).unwrap();
    assert_eq!(
        graph_before.get_file_node(a_id_before).unwrap().mtime_secs,
        1_700_000_000
    );

    // Bump mtime of src/a.ts without changing contents.
    set_mtime(&a_path, 1_700_000_050, 250_000_000);

    let run1 = run_scopetest(root, &["affected", "--base", "HEAD", "--verbose"]);
    assert_ok(&run1, "affected after touch (Run 1)");
    assert!(
        stderr_str(&run1).contains("Refreshed file metadata in cache"),
        "expected verbose metadata refresh notice on Run 1, stderr:\n{}",
        stderr_str(&run1)
    );

    let bytes_after_run1 = fs::read(&cache_file).unwrap();
    assert_ne!(
        bytes_after_run1, bytes_before,
        "cache file should be updated with refreshed mtime metadata"
    );
    let graph_after_run1 = CacheManager::new(root).load(None).unwrap().unwrap();
    let a_id_after = graph_after_run1.get_file_id(Path::new("src/a.ts")).unwrap();
    assert_eq!(
        graph_after_run1
            .get_file_node(a_id_after)
            .unwrap()
            .mtime_secs,
        1_700_000_050
    );

    // Pin cache.bin to a past sentinel mtime and run a second time: cache must NOT be rewritten.
    let sentinel_secs = 1_700_000_010;
    set_mtime(&cache_file, sentinel_secs, 0);

    let run2 = run_scopetest(root, &["affected", "--base", "HEAD", "--verbose"]);
    assert_ok(&run2, "affected after touch (Run 2)");
    assert!(
        !stderr_str(&run2).contains("Refreshed file metadata in cache"),
        "second run should not re-refresh metadata, stderr:\n{}",
        stderr_str(&run2)
    );
    let cache_mtime_after_run2 = fs::metadata(&cache_file)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert_eq!(
        cache_mtime_after_run2, sentinel_secs,
        "cache file should not be rewritten on second run"
    );
    assert_eq!(fs::read(&cache_file).unwrap(), bytes_after_run1);
}

// Item 12: Bumping a toolchain devDependency invalidates all tests; bumping an unused library does not.
#[test]
fn test_audit_item12_toolchain_dev_dependencies_bump_invalidation() {
    let repo = init_git_repo();
    let root = repo.path();

    let base_pkg = r#"{
  "name": "toolchain-test",
  "devDependencies": {
    "jest": "29.0.0",
    "lodash": "4.17.20"
  }
}
"#;
    write_file(root, "package.json", base_pkg);
    write_file(root, "src/a.ts", "export const a = 1;\n");
    write_file(
        root,
        "src/a.spec.ts",
        "import { a } from './a';\nexport const runA = () => a;\n",
    );
    write_file(root, "src/b.ts", "export const b = 2;\n");
    write_file(
        root,
        "src/b.spec.ts",
        "import { b } from './b';\nexport const runB = () => b;\n",
    );
    git_commit_all(root, "initial");

    // Bump jest -> triggers toolchain invalidation and selects all tests.
    let jest_bumped_pkg = r#"{
  "name": "toolchain-test",
  "devDependencies": {
    "jest": "30.0.0",
    "lodash": "4.17.20"
  }
}
"#;
    write_file(root, "package.json", jest_bumped_pkg);

    let out_jest = run_scopetest(
        root,
        &["affected", "--base", "HEAD", "--no-cache", "-f", "json"],
    );
    assert_ok(&out_jest, "affected after jest devDependency bump");
    let json_jest = parse_json_stdout(&out_jest);
    assert_eq!(
        json_jest["tests"],
        serde_json::json!(["src/a.spec.ts", "src/b.spec.ts"])
    );
    let reason = json_jest["trigger_reason"]
        .as_str()
        .expect("expected trigger_reason for toolchain bump");
    assert!(
        reason.contains("jest"),
        "expected trigger_reason to mention jest, got: {reason}"
    );

    // Revert and bump only unused `lodash` -> 0 tests selected.
    let lodash_bumped_pkg = r#"{
  "name": "toolchain-test",
  "devDependencies": {
    "jest": "29.0.0",
    "lodash": "4.17.21"
  }
}
"#;
    write_file(root, "package.json", lodash_bumped_pkg);

    let out_lodash = run_scopetest(
        root,
        &["affected", "--base", "HEAD", "--no-cache", "-f", "json"],
    );
    assert_ok(&out_lodash, "affected after unused lodash bump");
    let json_lodash = parse_json_stdout(&out_lodash);
    assert_eq!(json_lodash["tests"], serde_json::json!([]));
    assert_eq!(json_lodash["stats"]["affected_tests"], 0);
}

// Items 13 & 14: Default global dependency (`vite.config.ts`) and test patterns (`__tests__`, `.test.mts`, excluding `__mocks__`).
#[test]
fn test_audit_items13_14_global_defaults_and_test_patterns() {
    // Item 13: Editing vite.config.ts selects all tests.
    {
        let repo = init_git_repo();
        let root = repo.path();

        write_file(root, "vite.config.ts", "export default {};\n");
        write_file(root, "src/a.ts", "export const a = 1;\n");
        write_file(
            root,
            "src/a.spec.ts",
            "import { a } from './a';\nexport const runA = () => a;\n",
        );
        write_file(root, "src/b.ts", "export const b = 2;\n");
        write_file(
            root,
            "src/b.spec.ts",
            "import { b } from './b';\nexport const runB = () => b;\n",
        );
        git_commit_all(root, "initial");

        write_file(
            root,
            "vite.config.ts",
            "export default { base: '/app/' };\n",
        );

        let out = run_scopetest(
            root,
            &["affected", "--base", "HEAD", "--no-cache", "-f", "json"],
        );
        assert_ok(&out, "affected after vite.config.ts edit");
        let json = parse_json_stdout(&out);
        assert_eq!(
            json["tests"],
            serde_json::json!(["src/a.spec.ts", "src/b.spec.ts"])
        );
        assert!(
            json["trigger_reason"]
                .as_str()
                .is_some_and(|r| r.contains("vite.config.ts")),
            "expected trigger_reason to mention vite.config.ts, got: {json}"
        );
    }

    // Item 14: `__tests__/*.ts` and `*.test.mts` are selected; `__mocks__` is excluded.
    {
        let repo = init_git_repo();
        let root = repo.path();

        write_file(root, "src/a.ts", "export const a = 1;\n");
        write_file(
            root,
            "src/__tests__/helper.ts",
            "import { a } from '../a';\nexport const h = () => a;\n",
        );
        write_file(
            root,
            "src/__tests__/__mocks__/mock.ts",
            "import { a } from '../../a';\nexport const m = () => a;\n",
        );
        write_file(
            root,
            "src/math.test.mts",
            "import { a } from './a';\nexport const t = () => a;\n",
        );

        let out = run_scopetest(
            root,
            &[
                "affected",
                "--files",
                "src/a.ts",
                "--no-cache",
                "-f",
                "json",
            ],
        );
        assert_ok(&out, "affected --files src/a.ts");
        let json = parse_json_stdout(&out);
        assert_eq!(
            json["tests"],
            serde_json::json!(["src/__tests__/helper.ts", "src/math.test.mts"])
        );
    }
}

// Item 15: Explicit `.js` import specifier next to a sibling `.d.ts` resolves to the `.js` runtime file.
#[test]
fn test_audit_item15_js_specifier_next_to_d_ts() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(root, "src/lib/j.js", "export const val = 42;\n");
    write_file(
        root,
        "src/lib/j.d.ts",
        "export declare const val: number;\n",
    );
    write_file(
        root,
        "src/j.spec.ts",
        "import { val } from './lib/j.js';\nexport const run = () => val;\n",
    );
    write_file(root, "src/other.ts", "export const o = 1;\n");
    write_file(
        root,
        "src/other.spec.ts",
        "import { o } from './other';\nexport const run = () => o;\n",
    );

    let out = run_scopetest(
        root,
        &[
            "affected",
            "--files",
            "src/lib/j.js",
            "--no-cache",
            "-f",
            "json",
        ],
    );
    assert_ok(&out, "affected --files src/lib/j.js");
    let json = parse_json_stdout(&out);
    assert_eq!(json["tests"], serde_json::json!(["src/j.spec.ts"]));
}

// Item 16: Standalone `new URL('./fixture.json', import.meta.url)` creates an asset dependency edge.
#[test]
fn test_audit_item16_standalone_new_url_import_meta_url() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(root, "src/fixture.json", "{\"ok\": true}\n");
    write_file(
        root,
        "src/url.spec.ts",
        "const fixtureUrl = new URL('./fixture.json', import.meta.url);\nexport const run = () => fixtureUrl.href;\n",
    );
    write_file(root, "src/other.ts", "export const o = 1;\n");
    write_file(
        root,
        "src/other.spec.ts",
        "import { o } from './other';\nexport const run = () => o;\n",
    );

    let out = run_scopetest(
        root,
        &[
            "affected",
            "--files",
            "src/fixture.json",
            "--no-cache",
            "-f",
            "json",
        ],
    );
    assert_ok(&out, "affected --files src/fixture.json");
    let json = parse_json_stdout(&out);
    assert_eq!(json["tests"], serde_json::json!(["src/url.spec.ts"]));
}

// Items 18, 19, 20: Symbol-level diffing detects ASI line breaks, JSX text spacing, and module side effects.
#[test]
fn test_audit_items18_19_20_symbol_diff_regressions() {
    let ts_path = Path::new("src/mod.ts");
    let tsx_path = Path::new("src/Comp.tsx");

    // Item 18: ASI `return 1;` -> `return\n1;` changes runtime semantics.
    let asi_diff = diff_exported_symbols(
        "export function f() { return 1; }\nexport function other() { return 0; }\n",
        "export function f() { return\n1; }\nexport function other() { return 0; }\n",
        ts_path,
    );
    assert_eq!(
        asi_diff,
        ChangedSymbols::Named(HashSet::from(["f".to_string()]))
    );

    // Item 19: JSX text whitespace `<p>Hello {name}</p>` -> `<p>Hello{name}</p>`.
    let jsx_diff = diff_exported_symbols(
        "export function Comp({ name }: { name: string }) { return <p>Hello {name}</p>; }\nexport function Other() { return <span />; }\n",
        "export function Comp({ name }: { name: string }) { return <p>Hello{name}</p>; }\nexport function Other() { return <span />; }\n",
        tsx_path,
    );
    assert_eq!(
        jsx_diff,
        ChangedSymbols::Named(HashSet::from(["Comp".to_string()]))
    );

    // Item 20: Top-level impure declaration & static class field side effects conservatively return All.
    let init_side_effect = diff_exported_symbols(
        "const _init = register(1);\nexport function helper() { return 1; }\n",
        "const _init = register(2);\nexport function helper() { return 1; }\n",
        ts_path,
    );
    assert_eq!(init_side_effect, ChangedSymbols::All);

    let static_field_side_effect = diff_exported_symbols(
        "export class C { static x = register(1); }\nexport function helper() { return 1; }\n",
        "export class C { static x = register(2); }\nexport function helper() { return 1; }\n",
        ts_path,
    );
    assert_eq!(static_field_side_effect, ChangedSymbols::All);
}

// Items 21 & 22: `--run-workspace-runners` fails on unmatched/invalid globs and expands `{rel}`.
#[test]
fn test_audit_items21_22_workspace_runners_exit_codes_and_rel_placeholder() {
    // Sub-case A: Unmatched test fails by default, succeeds with --allow-unmatched-runners.
    {
        let repo = init_git_repo();
        let root = repo.path();

        write_file(
            root,
            ".scopetestrc.json",
            r#"{"runners": {"packages/*": "echo {}"}}"#,
        );
        write_file(root, "src/a.ts", "export const a = 1;\n");
        write_file(
            root,
            "src/a.spec.ts",
            "import { a } from './a';\nexport const run = () => a;\n",
        );

        let strict_out = run_scopetest(
            root,
            &[
                "affected",
                "--files",
                "src/a.ts",
                "--no-cache",
                "--run-workspace-runners",
            ],
        );
        assert!(
            !strict_out.status.success(),
            "expected non-zero exit when affected test matches no runner\nstdout:\n{}\nstderr:\n{}",
            stdout_str(&strict_out),
            stderr_str(&strict_out)
        );

        let allowed_out = run_scopetest(
            root,
            &[
                "affected",
                "--files",
                "src/a.ts",
                "--no-cache",
                "--run-workspace-runners",
                "--allow-unmatched-runners",
            ],
        );
        assert_ok(
            &allowed_out,
            "--run-workspace-runners --allow-unmatched-runners",
        );
    }

    // Sub-case B: Invalid runner glob `"packages/["` fails with non-zero exit code.
    {
        let repo = init_git_repo();
        let root = repo.path();

        write_file(
            root,
            ".scopetestrc.json",
            r#"{"runners": {"packages/[": "echo {}"}}"#,
        );
        write_file(root, "src/a.ts", "export const a = 1;\n");
        write_file(
            root,
            "src/a.spec.ts",
            "import { a } from './a';\nexport const run = () => a;\n",
        );

        let invalid_glob_out = run_scopetest(
            root,
            &[
                "affected",
                "--files",
                "src/a.ts",
                "--no-cache",
                "--run-workspace-runners",
            ],
        );
        assert!(
            !invalid_glob_out.status.success(),
            "expected non-zero exit for invalid runner glob\nstdout:\n{}\nstderr:\n{}",
            stdout_str(&invalid_glob_out),
            stderr_str(&invalid_glob_out)
        );
    }

    // Sub-case C: `{rel}` placeholder expands to package-relative path (`src/a.spec.ts`).
    {
        let repo = init_git_repo();
        let root = repo.path();

        write_file(
            root,
            "package.json",
            r#"{"name": "monorepo", "workspaces": ["packages/*"]}"#,
        );
        write_file(
            root,
            "packages/pkg-a/package.json",
            r#"{"name": "@acme/pkg-a"}"#,
        );
        write_file(
            root,
            ".scopetestrc.json",
            r#"{"runners": {"packages/pkg-a/**": "echo {rel}"}}"#,
        );
        write_file(root, "packages/pkg-a/src/a.ts", "export const a = 1;\n");
        write_file(
            root,
            "packages/pkg-a/src/a.spec.ts",
            "import { a } from './a';\nexport const run = () => a;\n",
        );

        let rel_out = run_scopetest(
            root,
            &[
                "affected",
                "--files",
                "packages/pkg-a/src/a.ts",
                "--no-cache",
                "--run-workspace-runners",
            ],
        );
        assert_ok(&rel_out, "--run-workspace-runners with {rel}");
        let stdout = stdout_str(&rel_out);
        assert_eq!(
            stdout.trim(),
            "src/a.spec.ts",
            "expected package-relative path from {{rel}}, got stdout:\n{stdout}"
        );
    }
}

// Item 24: `verify` rejects invalid `{}` JSON and empty baselines (unless `--allow-empty-baseline`),
// and skips npm script banner lines.
#[test]
fn test_audit_item24_verify_strict_baseline_parsing() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(root, "src/a.ts", "export const a = 1;\n");
    write_file(
        root,
        "src/a.spec.ts",
        "import { a } from './a';\nexport const run = () => a;\n",
    );

    // 1) Baseline `{}` fails with non-zero exit code.
    write_file(root, "baseline_bad.json", "{}\n");
    let bad_json_out = run_scopetest(
        root,
        &[
            "verify",
            "--baseline-file",
            "baseline_bad.json",
            "--files",
            "src/a.ts",
            "--no-cache",
        ],
    );
    assert!(
        !bad_json_out.status.success(),
        "expected verify to fail on {{}} baseline JSON\nstdout:\n{}\nstderr:\n{}",
        stdout_str(&bad_json_out),
        stderr_str(&bad_json_out)
    );

    // 2) Empty baseline fails by default, passes with --allow-empty-baseline.
    write_file(root, "baseline_empty.txt", "");
    let empty_out = run_scopetest(
        root,
        &[
            "verify",
            "--baseline-file",
            "baseline_empty.txt",
            "--files",
            "src/a.ts",
            "--no-cache",
        ],
    );
    assert!(
        !empty_out.status.success(),
        "expected verify to fail on empty baseline\nstdout:\n{}\nstderr:\n{}",
        stdout_str(&empty_out),
        stderr_str(&empty_out)
    );

    let empty_allowed_out = run_scopetest(
        root,
        &[
            "verify",
            "--baseline-file",
            "baseline_empty.txt",
            "--files",
            "src/a.ts",
            "--no-cache",
            "--allow-empty-baseline",
        ],
    );
    assert_ok(&empty_allowed_out, "verify --allow-empty-baseline");

    // 3) Baseline with npm banner lines + test path passes cleanly without treating banner as missed.
    write_file(
        root,
        "baseline_npm.txt",
        "> my-app@1.0.0 test\n> jest --listTests\n\nsrc/a.spec.ts\n",
    );
    let banner_out = run_scopetest(
        root,
        &[
            "verify",
            "--baseline-file",
            "baseline_npm.txt",
            "--files",
            "src/a.ts",
            "--no-cache",
            "-f",
            "json",
        ],
    );
    assert_ok(&banner_out, "verify with npm banner lines");
    let report = parse_json_stdout(&banner_out);
    assert_eq!(report["passed"], true);
    assert_eq!(report["baseline_count"], 1);
    assert_eq!(report["matched_count"], 1);
    assert_eq!(report["missed_tests"], serde_json::json!([]));
}

// Item 32: Gitignored `dist/tsconfig.json` is excluded from `doctor` and does not invalidate the cache.
#[test]
fn test_audit_item32_gitignored_dist_tsconfig_ignored() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(root, ".gitignore", ".scopetest/\ndist/\n");
    write_file(
        root,
        "tsconfig.json",
        r#"{"compilerOptions": {"strict": true}}"#,
    );
    write_file(root, "src/a.ts", "export const a = 1;\n");
    write_file(
        root,
        "src/a.spec.ts",
        "import { a } from './a';\nexport const run = () => a;\n",
    );
    write_file(
        root,
        "dist/tsconfig.json",
        r#"{"compilerOptions": {"target": "ES2020"}}"#,
    );
    git_commit_all(root, "initial");

    let build = run_scopetest(root, &["build"]);
    assert_ok(&build, "scopetest build");

    let doctor_before = run_scopetest(root, &["doctor", "--no-cache", "-f", "json"]);
    assert_ok(&doctor_before, "doctor before dist/tsconfig.json edit");
    let json_before = parse_json_stdout(&doctor_before);
    assert_eq!(
        json_before["discovered_tsconfigs"],
        serde_json::json!(["tsconfig.json"])
    );
    assert_eq!(json_before["cache_valid"], true);
    assert_eq!(json_before["cache_status"], "valid");

    // Modify gitignored dist/tsconfig.json: doctor must still ignore it and cache must remain valid.
    write_file(
        root,
        "dist/tsconfig.json",
        r#"{"compilerOptions": {"target": "ESNext", "paths": {"@x/*": ["src/*"]}}}"#,
    );

    let doctor_after = run_scopetest(root, &["doctor", "--no-cache", "-f", "json"]);
    assert_ok(&doctor_after, "doctor after dist/tsconfig.json edit");
    let json_after = parse_json_stdout(&doctor_after);
    assert_eq!(
        json_after["discovered_tsconfigs"],
        serde_json::json!(["tsconfig.json"])
    );
    assert_eq!(json_after["cache_valid"], true);
    assert_eq!(json_after["cache_status"], "valid");

    let affected = run_scopetest(root, &["affected", "--base", "HEAD", "--verbose"]);
    assert_ok(
        &affected,
        "affected --verbose after dist/tsconfig.json edit",
    );
    let stderr = stderr_str(&affected);
    assert!(
        stderr.contains("Loaded cached graph"),
        "expected cache hit after dist/tsconfig.json edit, stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("Cache invalidated"),
        "dist/tsconfig.json must not invalidate the cache, stderr:\n{stderr}"
    );
}
