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

#[test]
fn test_phase2_global_invalidation_lockfile_and_tsconfig() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(root, "pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
    write_file(
        root,
        "tsconfig.json",
        r#"{"compilerOptions": {"strict": true}}"#,
    );
    write_file(root, "src/alpha.ts", "export const alpha = 1;\n");
    write_file(
        root,
        "src/alpha.spec.ts",
        "import { alpha } from './alpha';\nexport const run = () => alpha;\n",
    );
    write_file(root, "src/beta.ts", "export const beta = 2;\n");
    write_file(
        root,
        "src/beta.spec.ts",
        "import { beta } from './beta';\nexport const run = () => beta;\n",
    );
    write_file(root, "src/gamma.spec.ts", "export const gamma = 3;\n");

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/global-invalidation"]);

    // 1) Editing pnpm-lock.yaml invalidates all tests and sets trigger_reason
    write_file(
        root,
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\n# dependency tree updated\n",
    );
    let out_lock = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_lock.status.success(),
        "affected failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_lock),
        stderr_str(&out_lock)
    );
    let parsed_lock = parse_json_stdout(&out_lock);
    assert_eq!(
        parsed_lock["tests"],
        serde_json::json!(["src/alpha.spec.ts", "src/beta.spec.ts", "src/gamma.spec.ts"])
    );
    assert_eq!(parsed_lock["stats"]["total_tests"], 3);
    assert_eq!(parsed_lock["stats"]["affected_tests"], 3);
    let lock_reason = parsed_lock["trigger_reason"]
        .as_str()
        .expect("expected trigger_reason for pnpm-lock.yaml edit");
    assert!(
        lock_reason.contains("pnpm-lock.yaml"),
        "expected trigger_reason to mention pnpm-lock.yaml, got: {lock_reason}"
    );

    // 2) Reverting pnpm-lock.yaml and editing root tsconfig.json also invalidates all tests
    git_cmd(root, &["checkout", "--", "pnpm-lock.yaml"]);
    write_file(
        root,
        "tsconfig.json",
        r#"{"compilerOptions": {"strict": false}}"#,
    );
    let out_tsconfig = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_tsconfig.status.success(),
        "affected failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_tsconfig),
        stderr_str(&out_tsconfig)
    );
    let parsed_tsconfig = parse_json_stdout(&out_tsconfig);
    assert_eq!(
        parsed_tsconfig["tests"],
        serde_json::json!(["src/alpha.spec.ts", "src/beta.spec.ts", "src/gamma.spec.ts"])
    );
    assert_eq!(parsed_tsconfig["stats"]["affected_tests"], 3);
    let tsconfig_reason = parsed_tsconfig["trigger_reason"]
        .as_str()
        .expect("expected trigger_reason for tsconfig.json edit");
    assert!(
        tsconfig_reason.contains("tsconfig.json"),
        "expected trigger_reason to mention tsconfig.json, got: {tsconfig_reason}"
    );
}

#[test]
fn test_phase2_selective_package_json_dep_diff() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(
        root,
        "package.json",
        r#"{
  "name": "selective-dep-diff",
  "description": "initial description",
  "dependencies": {
    "lodash": "^4.17.20",
    "react": "^18.2.0"
  }
}
"#,
    );
    write_file(
        root,
        "src/uses_lodash.ts",
        "import { chunk } from 'lodash';\nexport const split = (xs: number[]) => chunk(xs, 2);\n",
    );
    write_file(
        root,
        "src/uses_lodash.spec.ts",
        "import { split } from './uses_lodash';\nexport const run = () => split([1, 2]);\n",
    );
    write_file(
        root,
        "src/uses_react.ts",
        "import React from 'react';\nexport const render = () => React.createElement('div');\n",
    );
    write_file(
        root,
        "src/uses_react.spec.ts",
        "import { render } from './uses_react';\nexport const run = () => render();\n",
    );

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/bump-lodash"]);

    // 1) Bump ONLY lodash -> selects uses_lodash.spec.ts, skips uses_react.spec.ts
    write_file(
        root,
        "package.json",
        r#"{
  "name": "selective-dep-diff",
  "description": "initial description",
  "dependencies": {
    "lodash": "^4.17.21",
    "react": "^18.2.0"
  }
}
"#,
    );
    let out_bump = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_bump.status.success(),
        "affected failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_bump),
        stderr_str(&out_bump)
    );
    let parsed_bump = parse_json_stdout(&out_bump);
    assert_eq!(
        parsed_bump["tests"],
        serde_json::json!(["src/uses_lodash.spec.ts"])
    );
    let reason = parsed_bump["trigger_reason"]
        .as_str()
        .expect("expected trigger_reason for lodash bump");
    assert!(
        reason.contains("lodash"),
        "expected trigger_reason to include 'lodash', got: {reason}"
    );
    assert!(
        !reason.contains("react"),
        "did not expect trigger_reason to mention 'react', got: {reason}"
    );

    // 2) Edit ONLY description in package.json -> triggers 0 tests
    write_file(
        root,
        "package.json",
        r#"{
  "name": "selective-dep-diff",
  "description": "docs-only description change",
  "dependencies": {
    "lodash": "^4.17.20",
    "react": "^18.2.0"
  }
}
"#,
    );
    let out_desc = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_desc.status.success(),
        "affected failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_desc),
        stderr_str(&out_desc)
    );
    let parsed_desc = parse_json_stdout(&out_desc);
    assert_eq!(parsed_desc["tests"], serde_json::json!([]));
    assert_eq!(parsed_desc["stats"]["affected_tests"], 0);
    assert!(
        parsed_desc.get("trigger_reason").is_none() || parsed_desc["trigger_reason"].is_null(),
        "expected no trigger_reason for description-only package.json edit, got: {parsed_desc}"
    );
}

#[test]
fn test_phase2_workspace_package_global_invalidation() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(
        root,
        "package.json",
        r#"{"name": "monorepo", "workspaces": ["packages/*"]}"#,
    );

    write_file(root, "packages/ui/package.json", r#"{"name": "@acme/ui"}"#);
    write_file(
        root,
        "packages/ui/vitest.config.ts",
        "export default { test: { globals: false } };\n",
    );
    write_file(
        root,
        "packages/ui/src/button.ts",
        "export const Button = () => 'button';\n",
    );
    write_file(
        root,
        "packages/ui/src/button.spec.ts",
        "import { Button } from './button';\nexport const run = () => Button();\n",
    );
    write_file(
        root,
        "packages/ui/src/badge.spec.ts",
        "export const badge = 'badge';\n",
    );

    write_file(
        root,
        "packages/app/package.json",
        r#"{"name": "@acme/app"}"#,
    );
    write_file(
        root,
        "packages/app/src/app.ts",
        "export const App = () => 'app';\n",
    );
    write_file(
        root,
        "packages/app/src/app.spec.ts",
        "import { App } from './app';\nexport const run = () => App();\n",
    );

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/ui-vitest-config"]);

    write_file(
        root,
        "packages/ui/vitest.config.ts",
        "export default { test: { globals: true } };\n",
    );

    let out = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "affected failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out),
        stderr_str(&out)
    );
    let parsed = parse_json_stdout(&out);
    assert_eq!(
        parsed["tests"],
        serde_json::json!([
            "packages/ui/src/badge.spec.ts",
            "packages/ui/src/button.spec.ts"
        ])
    );
    assert_eq!(parsed["stats"]["total_tests"], 3);
    assert_eq!(parsed["stats"]["affected_tests"], 2);
    let reason = parsed["trigger_reason"]
        .as_str()
        .expect("expected trigger_reason for packages/ui/vitest.config.ts edit");
    assert!(
        reason.contains("packages/ui/vitest.config.ts"),
        "expected trigger_reason to mention packages/ui/vitest.config.ts, got: {reason}"
    );
}

#[test]
fn test_phase2_frameworks_nextjs_snapshots_mocks_angular_vue() {
    let repo = init_git_repo();
    let root = repo.path();

    // 1) Next.js App Router layout
    write_file(
        root,
        "app/layout.tsx",
        "export default function RootLayout({ children }: { children: unknown }) { return children; }\n",
    );
    write_file(
        root,
        "app/dashboard/page.tsx",
        "export default function DashboardPage() { return 'dashboard'; }\n",
    );
    write_file(
        root,
        "app/dashboard/page.spec.tsx",
        "import DashboardPage from './page';\nexport const run = () => DashboardPage();\n",
    );

    // 2) Jest/Vitest co-located snapshot
    write_file(
        root,
        "src/widget.spec.ts",
        "export const testWidget = () => 'widget';\n",
    );
    write_file(
        root,
        "src/__snapshots__/widget.spec.ts.snap",
        "exports[`widget 1`] = `\"v1\"`;\n",
    );

    // 3) External manual mock
    write_file(
        root,
        "__mocks__/axios.ts",
        "export default { get: () => 'mock-v1' };\n",
    );
    write_file(
        root,
        "src/axios.spec.ts",
        "import axios from 'axios';\nexport const run = () => axios.get('/health');\n",
    );

    // 4) Angular @Component templateUrl
    write_file(
        root,
        "src/app.component.ts",
        r#"import { Component } from '@angular/core';

@Component({
  selector: 'app-root',
  templateUrl: './app.component.html',
})
export class AppComponent {}
"#,
    );
    write_file(root, "src/app.component.html", "<div>Hello v1</div>\n");
    write_file(
        root,
        "src/app.component.spec.ts",
        "import { AppComponent } from './app.component';\nexport const run = () => new AppComponent();\n",
    );

    // 5) Vue SFC (<script setup lang="ts">)
    write_file(
        root,
        "src/fmt.ts",
        "export const format = (n: number) => `v1:${n}`;\n",
    );
    write_file(
        root,
        "src/Counter.vue",
        r#"<template>
  <span>{{ label }}</span>
</template>

<script setup lang="ts">
import { format } from './fmt';
const label: string = format(42);
</script>
"#,
    );
    write_file(
        root,
        "src/Counter.spec.ts",
        "import Counter from './Counter.vue';\nexport const run = () => Counter;\n",
    );

    // Control test that should never be selected by any of the edits above
    write_file(root, "src/unrelated.spec.ts", "export const ok = true;\n");

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/frameworks"]);

    // Case 1: Next.js app/layout.tsx -> app/dashboard/page.spec.tsx
    write_file(
        root,
        "app/layout.tsx",
        "export default function RootLayout({ children }: { children: unknown }) { return [children]; }\n",
    );
    let out_next = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_next.status.success(),
        "Next.js affected failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_next),
        stderr_str(&out_next)
    );
    let parsed_next = parse_json_stdout(&out_next);
    assert_eq!(
        parsed_next["tests"],
        serde_json::json!(["app/dashboard/page.spec.tsx"])
    );
    git_cmd(root, &["checkout", "--", "app/layout.tsx"]);

    // Case 2: Snapshot edit -> src/widget.spec.ts
    write_file(
        root,
        "src/__snapshots__/widget.spec.ts.snap",
        "exports[`widget 1`] = `\"v2-updated\"`;\n",
    );
    let out_snap = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_snap.status.success(),
        "Snapshot affected failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_snap),
        stderr_str(&out_snap)
    );
    let parsed_snap = parse_json_stdout(&out_snap);
    assert_eq!(
        parsed_snap["tests"],
        serde_json::json!(["src/widget.spec.ts"])
    );
    git_cmd(
        root,
        &["checkout", "--", "src/__snapshots__/widget.spec.ts.snap"],
    );

    // Case 3: External manual mock __mocks__/axios.ts -> src/axios.spec.ts
    write_file(
        root,
        "__mocks__/axios.ts",
        "export default { get: () => 'mock-v2-updated' };\n",
    );
    let out_mock = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_mock.status.success(),
        "Manual mock affected failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_mock),
        stderr_str(&out_mock)
    );
    let parsed_mock = parse_json_stdout(&out_mock);
    assert_eq!(
        parsed_mock["tests"],
        serde_json::json!(["src/axios.spec.ts"])
    );
    git_cmd(root, &["checkout", "--", "__mocks__/axios.ts"]);

    // Case 4: Angular template src/app.component.html -> src/app.component.spec.ts
    write_file(
        root,
        "src/app.component.html",
        "<div>Hello v2 Angular</div>\n",
    );
    let out_angular = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_angular.status.success(),
        "Angular affected failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_angular),
        stderr_str(&out_angular)
    );
    let parsed_angular = parse_json_stdout(&out_angular);
    assert_eq!(
        parsed_angular["tests"],
        serde_json::json!(["src/app.component.spec.ts"])
    );
    git_cmd(root, &["checkout", "--", "src/app.component.html"]);

    // Case 5: Vue SFC transitive dep src/fmt.ts -> src/Counter.vue -> src/Counter.spec.ts
    write_file(
        root,
        "src/fmt.ts",
        "export const format = (n: number) => `v2:${n}`;\n",
    );
    let out_vue = scopetest_cmd()
        .current_dir(root)
        .args(["affected", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_vue.status.success(),
        "Vue SFC affected failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_vue),
        stderr_str(&out_vue)
    );
    let parsed_vue = parse_json_stdout(&out_vue);
    assert_eq!(
        parsed_vue["tests"],
        serde_json::json!(["src/Counter.spec.ts"])
    );
}

#[test]
fn test_phase2_doctor_and_inspect_commands() {
    let repo = init_git_repo();
    let root = repo.path();

    write_file(root, "pnpm-workspace.yaml", "packages:\n  - 'packages/*'\n");
    write_file(
        root,
        "tsconfig.json",
        r#"{"compilerOptions": {"strict": true}}"#,
    );
    write_file(
        root,
        "packages/shared/package.json",
        r#"{"name": "@acme/shared"}"#,
    );
    write_file(
        root,
        "packages/shared/tsconfig.json",
        r#"{"compilerOptions": {"strict": true}}"#,
    );

    write_file(root, "src/leaf.ts", "export const leaf = () => 'leaf';\n");
    write_file(
        root,
        "src/core.ts",
        r#"import { leaf } from './leaf';
import { ghost } from './does-not-exist';
import lodash from 'lodash';
export const core = () => [leaf(), ghost, lodash];
"#,
    );
    write_file(
        root,
        "src/service.ts",
        r#"import { core } from './core';
import { missing } from './does-not-exist';
export const runService = () => [core(), missing];
"#,
    );
    write_file(
        root,
        "src/core.spec.ts",
        "import { core } from './core';\nexport const run = () => core();\n",
    );
    write_file(
        root,
        "src/service.spec.ts",
        "import { runService } from './service';\nexport const run = () => runService();\n",
    );

    git_commit_all(root, "initial");

    // 1) Doctor before build with --no-cache reports missing cache
    let out_doc_missing = scopetest_cmd()
        .current_dir(root)
        .args(["doctor", "--no-cache", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_doc_missing.status.success(),
        "doctor --no-cache failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_doc_missing),
        stderr_str(&out_doc_missing)
    );
    let doc_missing = parse_json_stdout(&out_doc_missing);
    assert_eq!(doc_missing["cache_exists"], false);
    assert_eq!(doc_missing["cache_valid"], false);
    assert_eq!(doc_missing["cache_status"], "missing");

    // 2) Build cache, then verify doctor -f json and -f text
    let out_build = scopetest_cmd()
        .current_dir(root)
        .args(["build"])
        .output()
        .unwrap();
    assert!(
        out_build.status.success(),
        "build failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_build),
        stderr_str(&out_build)
    );

    let out_doc_json = scopetest_cmd()
        .current_dir(root)
        .args(["doctor", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_doc_json.status.success(),
        "doctor -f json failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_doc_json),
        stderr_str(&out_doc_json)
    );
    let doc_json = parse_json_stdout(&out_doc_json);
    assert_eq!(doc_json["workspace_kind"], "pnpm");
    assert_eq!(
        doc_json["workspace_packages"],
        serde_json::json!([["@acme/shared", "packages/shared"]])
    );
    assert_eq!(
        doc_json["discovered_tsconfigs"],
        serde_json::json!(["packages/shared/tsconfig.json", "tsconfig.json"])
    );
    assert_eq!(doc_json["source_files"], 3);
    assert_eq!(doc_json["test_files"], 2);
    let total_files = doc_json["total_files"].as_u64().unwrap();
    let asset_files = doc_json["asset_files"].as_u64().unwrap();
    assert_eq!(total_files, 3 + 2 + asset_files);
    assert_eq!(doc_json["unresolved_count"], 2);
    assert_eq!(
        doc_json["top_unresolved"],
        serde_json::json!([
            {
                "specifier": "./does-not-exist",
                "count": 2,
                "sample_importers": ["src/core.ts", "src/service.ts"]
            }
        ])
    );
    assert_eq!(doc_json["cache_exists"], true);
    assert_eq!(doc_json["cache_valid"], true);
    assert_eq!(doc_json["cache_status"], "valid");
    assert!(
        doc_json["cache_size_bytes"].as_u64().is_some_and(|n| n > 0),
        "expected positive cache_size_bytes, got: {doc_json}"
    );

    let out_doc_text = scopetest_cmd()
        .current_dir(root)
        .args(["doctor", "-f", "text"])
        .output()
        .unwrap();
    assert!(
        out_doc_text.status.success(),
        "doctor -f text failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_doc_text),
        stderr_str(&out_doc_text)
    );
    let doc_text = stdout_str(&out_doc_text);
    assert!(doc_text.contains("Workspace: pnpm"), "got: {doc_text}");
    assert!(
        doc_text.contains("@acme/shared -> packages/shared"),
        "got: {doc_text}"
    );
    assert!(doc_text.contains("tsconfig.json"), "got: {doc_text}");
    assert!(
        doc_text.contains("./does-not-exist (2x): src/core.ts, src/service.ts"),
        "got: {doc_text}"
    );
    assert!(doc_text.contains("Cache: valid"), "got: {doc_text}");

    // 3) Inspect src/core.ts in JSON and text formats
    let out_insp_json = scopetest_cmd()
        .current_dir(root)
        .args(["inspect", "src/core.ts", "-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_insp_json.status.success(),
        "inspect -f json failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_insp_json),
        stderr_str(&out_insp_json)
    );
    let insp = parse_json_stdout(&out_insp_json);
    assert_eq!(insp["path"], "src/core.ts");
    assert_eq!(insp["kind"], "source");
    assert_eq!(insp["is_test"], false);

    let dep_paths: Vec<&str> = insp["dependencies"]
        .as_array()
        .expect("dependencies array")
        .iter()
        .filter_map(|e| e["path"].as_str())
        .collect();
    assert_eq!(dep_paths, vec!["src/leaf.ts"]);

    let dependent_paths: Vec<&str> = insp["dependents"]
        .as_array()
        .expect("dependents array")
        .iter()
        .filter_map(|e| e["path"].as_str())
        .collect();
    assert_eq!(dependent_paths, vec!["src/core.spec.ts", "src/service.ts"]);

    assert_eq!(insp["external_deps"], serde_json::json!(["lodash"]));
    assert_eq!(
        insp["unresolved_imports"],
        serde_json::json!(["./does-not-exist"])
    );
    assert_eq!(
        insp["reachable_tests"],
        serde_json::json!(["src/core.spec.ts", "src/service.spec.ts"])
    );
    assert_eq!(insp["reachable_test_count"], 2);

    let out_insp_text = scopetest_cmd()
        .current_dir(root)
        .args(["inspect", "src/core.ts", "-f", "text"])
        .output()
        .unwrap();
    assert!(
        out_insp_text.status.success(),
        "inspect -f text failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_insp_text),
        stderr_str(&out_insp_text)
    );
    let insp_text = stdout_str(&out_insp_text);
    assert!(insp_text.contains("File: src/core.ts"), "got: {insp_text}");
    assert!(insp_text.contains("src/leaf.ts"), "got: {insp_text}");
    assert!(insp_text.contains("src/service.ts"), "got: {insp_text}");
    assert!(insp_text.contains("src/core.spec.ts"), "got: {insp_text}");
    assert!(
        insp_text.contains("src/service.spec.ts"),
        "got: {insp_text}"
    );
    assert!(insp_text.contains("lodash"), "got: {insp_text}");
    assert!(insp_text.contains("./does-not-exist"), "got: {insp_text}");

    // 4) Inspecting a file not in the graph exits non-zero
    let out_missing = scopetest_cmd()
        .current_dir(root)
        .args(["inspect", "src/nope.ts"])
        .output()
        .unwrap();
    assert!(
        !out_missing.status.success(),
        "expected inspect src/nope.ts to exit non-zero, got stdout: {}",
        stdout_str(&out_missing)
    );
}

#[test]
fn test_phase2_verify_shadow_mode() {
    let repo = init_git_repo();
    let root = repo.path();
    let baseline_dir = TempDir::new().unwrap();

    write_file(root, "src/a.ts", "export const a = 1;\n");
    write_file(
        root,
        "src/a.spec.ts",
        "import { a } from './a';\nexport const run = () => a;\n",
    );
    write_file(root, "src/b.ts", "export const b = 1;\n");
    write_file(
        root,
        "src/b.spec.ts",
        "import { b } from './b';\nexport const run = () => b;\n",
    );
    write_file(root, "src/c.spec.ts", "export const c = 1;\n");
    write_file(root, "src/d.spec.ts", "export const d = 1;\n");

    git_commit_all(root, "initial");
    git_cmd(root, &["checkout", "-b", "feat/verify-shadow"]);

    // Modify src/a.ts so scopetest predicts only src/a.spec.ts (1 / 4 tests -> 75% savings)
    write_file(root, "src/a.ts", "export const a = 2;\n");

    // 1) Passing baseline via --baseline-file (JSON array)
    let pass_json_path = baseline_dir.path().join("baseline_pass.json");
    fs::write(&pass_json_path, r#"["src/a.spec.ts"]"#).unwrap();

    let out_pass_json = scopetest_cmd()
        .current_dir(root)
        .args(["verify", "--baseline-file"])
        .arg(&pass_json_path)
        .args(["-f", "json"])
        .output()
        .unwrap();
    assert!(
        out_pass_json.status.success(),
        "verify passing baseline failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_pass_json),
        stderr_str(&out_pass_json)
    );
    let pass_report = parse_json_stdout(&out_pass_json);
    assert_eq!(pass_report["passed"], true);
    assert_eq!(pass_report["missed_tests"], serde_json::json!([]));
    assert_eq!(pass_report["extra_predicted_tests"], serde_json::json!([]));
    assert_eq!(pass_report["predicted_count"], 1);
    assert_eq!(pass_report["baseline_count"], 1);
    assert_eq!(pass_report["matched_count"], 1);
    assert_eq!(pass_report["total_tests"], 4);
    assert_eq!(pass_report["skipped_count"], 3);
    let savings = pass_report["savings_pct"]
        .as_f64()
        .expect("savings_pct float");
    assert!(
        savings > 0.0 && (savings - 75.0).abs() < 0.01,
        "expected ~75.0% savings, got: {savings}"
    );

    // 2) Passing baseline via --baseline-file (plain text) and text output
    let pass_txt_path = baseline_dir.path().join("baseline_pass.txt");
    fs::write(&pass_txt_path, "# predicted subset\nsrc/a.spec.ts\n").unwrap();

    let out_pass_txt = scopetest_cmd()
        .current_dir(root)
        .args(["verify", "--baseline-file"])
        .arg(&pass_txt_path)
        .args(["-f", "text"])
        .output()
        .unwrap();
    assert!(
        out_pass_txt.status.success(),
        "verify plain baseline failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_pass_txt),
        stderr_str(&out_pass_txt)
    );
    let pass_txt_stdout = stdout_str(&out_pass_txt);
    assert!(pass_txt_stdout.contains("PASS"), "got: {pass_txt_stdout}");
    assert!(
        pass_txt_stdout.contains("Missed tests (0)"),
        "got: {pass_txt_stdout}"
    );

    // 3) Failing baseline via --baseline-file (contains unpredicted src/b.spec.ts)
    let fail_json_path = baseline_dir.path().join("baseline_fail.json");
    fs::write(&fail_json_path, r#"["src/a.spec.ts", "src/b.spec.ts"]"#).unwrap();

    let out_fail = scopetest_cmd()
        .current_dir(root)
        .args(["verify", "--baseline-file"])
        .arg(&fail_json_path)
        .args(["-f", "json"])
        .output()
        .unwrap();
    assert!(
        !out_fail.status.success(),
        "expected verify to exit non-zero on missed tests, got stdout: {}",
        stdout_str(&out_fail)
    );
    let fail_report = parse_json_stdout(&out_fail);
    assert_eq!(fail_report["passed"], false);
    assert_eq!(
        fail_report["missed_tests"],
        serde_json::json!(["src/b.spec.ts"])
    );
    assert_eq!(fail_report["matched_count"], 1);
    assert_eq!(fail_report["baseline_count"], 2);
    assert_eq!(fail_report["predicted_count"], 1);

    // 4) Passing and failing --baseline-cmd
    let out_cmd_pass = scopetest_cmd()
        .current_dir(root)
        .args([
            "verify",
            "--baseline-cmd",
            "echo src/a.spec.ts",
            "-f",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out_cmd_pass.status.success(),
        "verify --baseline-cmd pass failed:\nstdout: {}\nstderr: {}",
        stdout_str(&out_cmd_pass),
        stderr_str(&out_cmd_pass)
    );
    let cmd_pass_report = parse_json_stdout(&out_cmd_pass);
    assert_eq!(cmd_pass_report["passed"], true);
    assert_eq!(cmd_pass_report["missed_tests"], serde_json::json!([]));
    assert!(
        cmd_pass_report["savings_pct"]
            .as_f64()
            .is_some_and(|s| s > 0.0)
    );

    let out_cmd_fail = scopetest_cmd()
        .current_dir(root)
        .args([
            "verify",
            "--baseline-cmd",
            "echo src/a.spec.ts src/c.spec.ts",
            "-f",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        !out_cmd_fail.status.success(),
        "expected verify --baseline-cmd with missed test to exit non-zero, got stdout: {}",
        stdout_str(&out_cmd_fail)
    );
    let cmd_fail_report = parse_json_stdout(&out_cmd_fail);
    assert_eq!(cmd_fail_report["passed"], false);
    assert_eq!(
        cmd_fail_report["missed_tests"],
        serde_json::json!(["src/c.spec.ts"])
    );
}
