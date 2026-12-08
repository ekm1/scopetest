# `next` branch: things to check

Target: `origin/next` at `294cb34`, compared with `master` (`66a15a1`).

This is a list of **leads to check, not confirmed bugs**. Each item says where to look, what question to answer and how to test it. Some may turn out to be intended behaviour or not worth changing. Decide each one from your own evidence.

## Setup

- The crate needs Rust 1.98 (`rust-version` in Cargo.toml): `rustup toolchain install 1.98 && cargo +1.98 build`.
- Binary: `target/debug/scopetest`.
- Most checks use a throwaway git repo: `git init`, a `package.json` containing `{"name":"x"}`, a few `src/*.ts` files and `*.spec.ts` tests, then commit. Make the change and run `scopetest affected --base HEAD -f list`.
- Many cache questions come down to one comparison: **does the cached run give the same answer as `--no-cache`?** A small harness that applies a series of edits and compares both after each step would test items 5–9 together.

---

## A. Barrels and re-exports

### 1. Editing only a barrel file
- **Where:** `src/builder/mod.rs` ~535–650 (barrel expansion). `barrel_importers` is recorded at ~545; check where (or whether) it's read when picking affected tests.
- **Question:** When only a barrel's re-export target changes (`export { widget } from '../v1'` → `'../v2'`) and the leaf files are untouched, are tests that import `{ widget }` from the barrel selected?
- **How to check:** Create `src/v1.ts` and `src/v2.ts` (both export `widget`), `src/barrel/index.ts` re-exporting from v1, and a spec importing from `./barrel`. Commit, edit only the barrel, run `affected --base HEAD --no-cache`. Also see whether the existing CLI test `test_cli_incremental_cache_barrel_edit_and_deleted_source` covers a barrel-only edit or edits a leaf at the same time.

### 2. Namespace re-exports with `--symbol-level`
- **Where:** `src/barrel/analyzer.rs` ~431 and ~541 (`original_name: None` for namespace re-exports); `src/builder/mod.rs` ~584–596 (the leaf edge gets `SymbolSet::Named([requested name])`); `src/affected/mod.rs` pass 2 (symbol matching).
- **Question:** For `export * as utils from './a'` or `import * as ns from './a'; export { ns }`, the edge from the importer to `a.ts` seems to carry the name `utils`, but `a.ts`'s changed-symbol set holds names like `foo`. Is the test still selected in symbol-level mode when `a.ts` changes?
- **How to check:** `a.ts` exports `foo` and `bar`, `index.ts` has `export * as utils from './a'`, and the spec does `import { utils } from './index'`. Change `foo`'s body and compare `affected` with `affected --symbol-level`.

### 3. `barrel rewrite` with namespace re-exports
- **Where:** `src/barrel/rewriter.rs` ~160–215.
- **Question:** With the barrel from item 2, what does the rewrite produce for `import { utils } from './index'`, and is the result valid (does the target module actually export that name)?
- **How to check:** `scopetest barrel rewrite src/<spec>.ts` (dry run) and inspect the output. Also try `import * as ns from './a'; export { ns }` and `export { default as X } from './y'`.

### 4. `barrel rewrite` and import extensions
- **Where:** `src/barrel/rewriter.rs` `compute_relative_import` / `strip_js_ts_extension` (~534–613).
- **Question:** Rewritten specifiers drop the file extension. In ESM projects (`"type": "module"`, `moduleResolution: node16/nodenext`) relative imports need an explicit `.js`. Does the rewrite keep the project's extension style? Is a rewritten import still resolvable by tsc/Node?
- **How to check:** Use a NodeNext project whose barrel is imported as `./barrel/index.js`. Run the rewrite and then `tsc --noEmit`, or check the new specifier with the resolver.

---

## B. Incremental cache and watch mode

### 5. Dependents of deleted files across runs
- **Where:** `src/main.rs` `load_graph_with_builder` (~717–820) returns `deleted_dependents` only from the incremental path; it's used in `prepare_affected` (~1146). Same pattern in `napi/src/lib.rs` `find_affected`.
- **Question:** After deleting a file that others import, are its dependents selected on every run? Check repeated runs, a cold cache (typical CI), and `--no-cache`, not just the first run after the deletion.
- **How to check:** `leaf.ts` ← `mid.ts` ← `mid.spec.ts`. Run `scopetest build`, delete `leaf.ts`, then run `affected --base HEAD` twice and then with `--no-cache`. Compare.

### 6. A file deleted and later restored
- **Where:** `src/builder/mod.rs` `update_incremental` (~214–356). Check whether the importers of a deleted file are re-parsed, and whether `unresolved_imports` is used to re-resolve when new files appear.
- **Question:** After a file is deleted (run) and then restored (run), does the cached graph have the same incoming edges to it as a fresh build?
- **How to check:** Same repo as item 5: delete `leaf.ts`, run, `git checkout -- src/leaf.ts`, run, edit `leaf.ts`, then compare the cached `affected` with `--no-cache`.

### 7. Moving an export between files behind `export *`
- **Where:** `src/builder/mod.rs` ~292–308 and `collect_barrel_importers_for` (~358). Importers are re-parsed only when the stale file is itself a barrel.
- **Question:** When a name moves from `a.ts` to `b.ts` and `index.ts` has `export * from './a'; export * from './b'`, are the importers' edges updated in the cache?
- **How to check:** The spec imports `{ foo }` from `./index`. Move `foo` from `a.ts` to `b.ts` and run (to update the cache). Then edit `foo` in `b.ts` and compare the cached run with `--no-cache`.

### 8. Files that affect resolution but not the cache fingerprint
- **Where:** `src/resolver/mod.rs` `tsconfig_fingerprint` (~228–280) and `src/builder/mod.rs` `config_and_tsconfig_hash` (~93).
- **Question:** The fingerprint covers root-level tsconfig/package.json/pnpm-workspace.yaml, discovered tsconfigs and workspace `package.json`s. Can resolution change through a file outside that set without invalidating the cached edges of unchanged importers? For example: a tsconfig `extends` target in `node_modules` or outside the discovered set, a nested non-workspace `package.json` with `imports` (`#alias`) or `exports`, or newly installed dependencies that change what is internal or external.
- **How to check:** Build the cache, change one of those files so an import resolves somewhere else, touch only the target file, then compare the cached run with `--no-cache`.

### 9. Cache reuse across scopetest versions
- **Where:** `src/cache/mod.rs` (`CACHE_VERSION = 2` is a constant, not tied to the crate version). `action.yml` restore-keys (`scopetest-${{ runner.os }}-`) together with `version: latest`.
- **Question:** If a newer scopetest changes how edges are built (new framework adapters, symbol sets, barrel handling) without bumping `CACHE_VERSION`, will a cache written by an older version be loaded and incrementally updated? Will unchanged files keep the old edges?
- **How to check:** Look through the history for edge-semantics changes that didn't bump `CACHE_VERSION`. Optionally build two versions and load one's cache with the other.

### 10. Timestamp-only changes
- **Where:** `src/graph/mod.rs` `get_stale_files` (~627–666).
- **Question:** When a file's mtime changes but its content doesn't (after `git checkout`, a CI cache restore or `touch`), is the stored mtime updated, or is the file re-read and re-hashed on every later run?
- **How to check:** `touch` many files, run twice with `--verbose --timings`, and compare `load_graph` times and the update count.

### 11. Watch-mode freshness
- **Where:** `src/watch/mod.rs`. `run_watch` builds one `GraphBuilder`/resolver for the whole session. `is_watch_relevant_path` filters by source/asset/snapshot extension. `process_watch_batch` runs no invalidation step.
- **Questions:**
  - oxc_resolver caches filesystem lookups internally. Does a file created during a watch session resolve for importers that are re-parsed afterwards, or is a cached "not found" reused?
  - Are changes to `package.json`, tsconfig, lockfiles or jest/vitest configs during a watch session reflected (resolver rebuild, global or package invalidation)?
  - If the `--exec` test run writes files under watched paths (snapshots, fixtures), does that start another cycle, possibly repeatedly?
- **How to check:** Run `scopetest watch --verbose` in a scratch repo and try each scenario.

---

## C. Change classification and invalidation

### 12. Dependency bumps for packages no file imports
- **Where:** `src/invalidation/mod.rs` ~127–142 (`DepsChanged` only seeds files whose `external_deps` include the package).
- **Question:** When a devDependency that no file imports changes (jest, vitest, ts-jest, babel presets, `@types/*`) and no lockfile is in the diff (repos that don't commit one), what gets selected? Is that the intended behaviour for test-runner or toolchain packages?
- **How to check:** Commit `package.json` with `devDependencies.jest = 29.0.0`, change it to `30.0.0`, and run `affected --base HEAD --no-cache -f json`.

### 13. Default global-dependency list
- **Where:** `src/config/mod.rs` `default_global_dependencies` / `default_package_global_dependencies` (~227–248).
- **Question:** Should other files that change test behaviour be in the defaults? Candidates: `vite.config.*` (Vitest reads it when there is no `vitest.config.*`), `playwright.config.*`, `.babelrc`, `.swcrc`, `tsconfig.*.json` at the root (e.g. `tsconfig.spec.json`), `.scopetestrc.json` itself, and `jest.setup.*` (check whether `frameworks::apply_test_config_edges` already covers setup files).
- **How to check:** Commit, change only `vite.config.ts` (or another candidate), and run `affected`.

### 14. Default test-file patterns
- **Where:** `src/config/mod.rs` `default_test_patterns` (~163).
- **Question:** The defaults cover `*.spec|test.{ts,tsx,js,jsx}`. Are `__tests__/**/*.{ts,js}` files without a `.test` suffix (Jest's default `testMatch`), `*.test.{mts,cts,mjs,cjs}` and `*.spec.vue` treated as tests?
- **How to check:** Create `src/__tests__/a.ts` and `src/a.test.mts`, both importing `src/a.ts`, then run `scopetest stats` (test count) and `affected --files src/a.ts`.

### 15. A `.js` specifier when both `.js` and `.d.ts` exist
- **Where:** `src/resolver/mod.rs` `build_oxc_resolver` `extension_alias` (~632): `.js` → `[.ts, .tsx, .d.ts, .js]`.
- **Question:** In a JS package that ships `foo.js` next to `foo.d.ts`, does `import './foo.js'` resolve to `foo.d.ts`? If so, does editing `foo.js` still select its importers?
- **How to check:** Create `src/lib/j.js` and `src/lib/j.d.ts`, and a spec importing `./lib/j.js`. Look at `scopetest inspect` or `stats` to see the edge target, then run `affected --files src/lib/j.js`.

### 16. Imports the parser can't see
- **Where:** `src/parser/import_extractor.rs` (dynamic import handling; `visit_new_expression` ~574 only handles the `new Worker(new URL(...))` pattern).
- **Question:** How are these treated: template-literal dynamic imports (`` import(`./${name}`) ``), `new URL('./x', import.meta.url)` outside a Worker, and `fs.readFileSync(path.join(__dirname, 'fixture.json'))`? Are they ignored, reported as unresolved, or handled conservatively? Should `doctor`/`inspect` report them?
- **How to check:** Put each pattern in a spec, change the target file, and run `affected` and `scopetest inspect <spec>`.

### 17. No merge base (shallow clones)
- **Where:** `src/git/mod.rs` `merge_base` (~173–193) falls back to `base_ref` when `git merge-base` finds nothing.
- **Question:** In a shallow CI clone the merge base may be missing, so the diff runs against the base branch tip. Changes made only on the base branch then show up as changes. Is that acceptable (it only adds tests)? Should a warning be printed?
- **How to check:** Create a branch `feat` with one change and `main` with a different change. Clone with `--depth 1 --branch feat`, fetch `main` with depth 1, run `affected --base origin/main --verbose`, and compare with a full clone.

---

## D. Symbol-level diffing (`src/symbol/mod.rs`)

### 18. Line breaks that change meaning
- **Where:** `CodeNormalizer::normalize_span` (~996 onward) with `needs_space` / `is_delimiter_char` (~1093–1136).
- **Question:** Normalization collapses whitespace outside literals. Some line breaks change meaning through automatic semicolon insertion. Does the diff still report a change for:
  - `return 1;` → `return` followed by `1;` on the next line,
  - the same with `throw`, and with `break`/`continue` plus a label,
  - moving a postfix `++` or `--` onto the next line,
  - a line break between `async` and `function`, or between arrow parameters and `=>`?
- **How to check:** Make each edit to an exported function in a committed file and compare `affected` with `affected --symbol-level`. You can also unit-test `diff_exported_symbols(old, new, path)` directly.

### 19. Whitespace inside JSX text
- **Where:** `CodeNormalizer::new` (~957). Preserved spans are `StringLiteral`, `RegExpLiteral` and `TemplateElement`; `JSXText` isn't listed.
- **Question:** Is a whitespace-only change inside JSX text that shows up in rendered output (e.g. `<p>a  b</p>` vs `<p>a b</p>`) treated as no change? Does that matter for snapshot tests?
- **How to check:** Unit-test `diff_exported_symbols` on two `.tsx` sources that differ only that way.

### 20. Other symbol-level edge cases
- **Question:** Check the analysis gives the conservative answer for: exported objects mutated by another exported function, `export =`/CommonJS, class field initializers, `declare` and `const enum`, overloaded functions and declaration merging (interface + namespace + function with one name). The existing tests cover several of these; look for gaps.

---

## E. Running tests and CI integration

### 21. Exit code of `--run-workspace-runners`
- **Where:** `src/main.rs` `execute_workspace_runners` (~1328–1396); `src/workspace/mod.rs` `group_tests_by_runner` (an invalid runner glob is dropped by `filter_map`).
- **Question:** When some or all affected tests match no runner, or a runner pattern is an invalid glob, what is the exit code? Could CI pass without running those tests?
- **How to check:** Set `.scopetestrc.json` to `{"runners":{"packages/*":"npx jest {}"}}`, make a change that affects `src/*.spec.ts`, then run `affected --run-workspace-runners; echo $?`. Repeat with an invalid glob such as `"packages/[":"..."`.

### 22. Paths passed to runner commands
- **Where:** `execute_workspace_runners` (paths are formatted relative to the repo root; the command runs in the repo root).
- **Question:** For a runner like `pnpm --filter pkg-a exec jest {}`, which runs inside the package directory, are root-relative paths what the tool expects? Is there a way to get package-relative paths?

### 23. GitHub Action outputs
- **Where:** `action.yml` "Run scopetest affected" step.
- **Questions:**
  - In the `paths` format, tests are joined with spaces without quoting. What happens with file paths that contain spaces?
  - With `shard` set, do `affected-count` and `has-affected` describe the shard or all affected tests, and is that what users of those outputs expect?
  - With the default `version: latest`, the action's flags and the CLI's flags can drift apart (the PR-comment step already feature-detects `--coverage-map`). Should the default be pinned?

### 24. `verify` with an unusual baseline
- **Where:** `src/diagnostics/mod.rs` `parse_baseline_tests` (~417) and `verify_against_baseline` (~487).
- **Question:** A JSON object without `tests` or `testResults` (e.g. `{}`), or empty output, gives an empty baseline. Does `verify` then report PASS? Also, does `--baseline-cmd` output with extra lines (npm script banners, warnings) get parsed as test paths and produce false FAILs?
- **How to check:** Run `verify --baseline-file` with `{}`, with an empty file, and with npm-banner text.

---

## F. Release and packaging

### 25. Prerelease publishing
- **Where:** `.github/workflows/release.yml` ~261 (platform packages) and ~269 (main package) run `npm publish` without `--tag`. The tag-push job also syncs the version to the default branch.
- **Question:** For versions like `1.0.0-next.0`, which npm dist-tag gets updated? (npm 10 vs npm 11 behave differently; check which the runner's Node 22 ships.) Should prerelease versions be written back to the default branch?

### 26. Re-running a partly failed release
- **Where:** The "Publish platform packages" step loops over packages and publishes each one.
- **Question:** If one publish fails partway through, does re-running the workflow fail on packages that were already published? Should the loop skip versions that already exist?

### 27. Workflow-dispatch input used in shell
- **Where:** release.yml "Determine version": `VERSION="${{ github.event.inputs.version }}"` is put into the script before the semver check.
- **Question:** Should the input go through `env:` instead? This only matters for people who can dispatch the workflow.

### 28. NAPI package
- **Where:** `napi/` (`package.json` `main: index.js`; there's no `index.js`, no `@napi-rs/cli` dependency and no build script). Cargo.toml `exclude` lists `napi/`, and no workflow mentions it.
- **Question:** Is `@scopetest/core` meant to be publishable from this branch? How is the native binary built and loaded? Is the crate compiled anywhere in CI, so API changes in the main crate can't break it unnoticed? It also copies `load_graph_with_builder` from `main.rs` without the coverage-map support; should the two share code?

### 29. Toolchain version
- **Where:** `ci.yml` and `release.yml` use `dtolnay/rust-toolchain@stable`; Cargo.toml requires `rust-version = "1.98"`.
- **Question:** Is that fine, or should CI pin 1.98 so builds can be reproduced?

---

## G. Performance

### 30. `stats` on large graphs
- **Where:** `src/analytics/mod.rs` `compute_graph_stats` (~46) computes transitive dependents for every source file.
- **Question:** How does `scopetest stats` scale on a repo with tens of thousands of files? `examples/bench.rs` may help.

### 31. Markdown impact report on large PRs
- **Where:** `src/analytics/mod.rs` `compute_change_drivers` (~476) runs a full affected traversal for each changed file. It's used by `-f markdown` and `impact` (the action's PR comment).
- **Question:** How long does it take on a PR that changes hundreds of files?

### 32. tsconfig discovery walk
- **Where:** `src/resolver/mod.rs` `discover_tsconfigs` / `walk_tsconfigs` (~1154–1200).
- **Question:** The walk runs on every command and skips only `node_modules` and VCS folders, not `.gitignore`d or output folders (`dist`, `.next`, `.turbo`, `coverage`). Does a tsconfig*.json under build output end up in the fingerprint and invalidate the cache? What does the walk cost on large repos?

### 33. Work per watch cycle
- **Where:** `src/watch/mod.rs` `process_watch_batch` → `update_incremental`, which runs a full `discover_files` walk and a stat of every file.
- **Question:** On a large repo, how long does a cycle take for a single file change? Could the cycle use the paths from the watch events instead?
