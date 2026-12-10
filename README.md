# scopetest

[![npm version](https://img.shields.io/npm/v/scopetest-cli.svg)](https://www.npmjs.com/package/scopetest-cli)
[![npm downloads](https://img.shields.io/npm/dm/scopetest-cli.svg)](https://www.npmjs.com/package/scopetest-cli)
[![license](https://img.shields.io/npm/l/scopetest-cli.svg)](https://github.com/ekm1/scopetest/blob/main/LICENSE)
[![Rust](https://img.shields.io/badge/built%20with-Rust%20%2B%20Oxc-orange.svg)](https://oxc.rs)

**Run only the tests that matter.** A blazing-fast, dependency-aware test selector, barrel analyzer, and CI sharding engine for JavaScript & TypeScript monorepos—written in Rust.

```bash
# Find and run only affected tests against main
npx scopetest-cli affected --base origin/main -x "vitest run {}"
```

---

## Quickstart

Install globally or run on demand with `npx`:

```bash
# Global install (ships prebuilt native binaries for macOS, Linux glibc/musl, Windows)
npm install -g scopetest-cli

# Or run without installing
npx scopetest-cli affected --base origin/main
```

Common workflows:

```bash
# Print affected tests (space-separated, ready for Jest / Vitest)
scopetest affected --base origin/main

# Execute affected tests directly with automatic shell quoting & OS arg-length chunking
scopetest affected --base origin/main -x "jest --runTestsByPath {} --colors"
scopetest affected --base origin/main -x "vitest run {}"

# Enable symbol-level AST diffing for surgical precision
scopetest affected --base origin/main --symbol-level -x "vitest run {}"

# Explain why a specific test was selected
scopetest why src/utils/calc.spec.ts --base origin/main

# Generate a PR-ready Markdown impact report
scopetest impact --base origin/main

# Watch files locally and re-run only affected tests on save
scopetest watch -x "vitest run {}"
```

---

## Key Highlights

- **Oxc 0.162 + `oxc_resolver` 11 Engine** — Parallel Rayon parsing across `.ts`, `.tsx`, `.mts`, `.cts`, `.js`, `.jsx`, `.mjs`, `.cjs`, `.vue`, and `.svelte` files, with full TypeScript `tsconfig.json` `paths`/`extends`/project references, `package.json` `exports`/`imports`, and npm/yarn/pnpm/Nx/Turborepo workspace resolution.
- **Barrel Expansion & Codemod** — Traces re-exports through `index.ts` / `public-api.ts` barrels (including `export *` and aliased re-exports) directly to originating source modules so editing one leaf file doesn't trigger the entire barrel's importers. Includes `scopetest barrel rewrite` to codemod barrel imports into direct imports and `barrel check` to enforce fanout budgets in CI.
- **Symbol-Level AST Diffing** — With `--symbol-level`, `scopetest` diffs exported AST symbols between the git base and working tree using Oxc semantic analysis, skipping tests that only import untouched exports from a modified file.
- **Zero-Blind-Spot Invalidation & Framework Adapters** — Automatically handles global config/lockfile changes, package-scoped config changes, smart `package.json` dependency diffs, deleted-file dependents, imported static assets (`.json`, `.css`, `.scss`, `.svg`, `.graphql`, `.yaml`), and convention/metadata edges for Next.js, SvelteKit, Angular, NestJS, Vue, and Svelte.
- **CI Sharding & Risk Ordering** — Balance affected tests across parallel CI workers with `--shard K/N` and duration-aware Longest Processing Time (LPT) scheduling from Jest JSON or JUnit XML reports (`--timing-report`), and prioritize closest-to-change tests first with `--order distance`.
- **Hybrid Runtime Coverage** — Combine static import graph edges with runtime test-to-file coverage maps (`--coverage-map`) to catch dynamic dispatch, dependency injection, and reflection edges.
- **Portable Atomic Cache** — Stores a compact `postcard`-serialized dependency graph in `.scopetest/cache.bin` with BLAKE3 content hashing, atomic writes, and automatic invalidation on config or `tsconfig.json` changes.

---

## Command Reference

### `scopetest affected`

Find tests (or source files / workspace packages) affected by git or explicit file changes, and optionally execute them.

```bash
scopetest affected [OPTIONS]
```

| Flag | Description |
| --- | --- |
| `-b, --base <REF>` | Git reference to compare against (branch, commit, tag). Defaults to `defaultBase` in `.scopetestrc.json` (auto-detects `origin/main` / `main`). |
| `--since <REF>` | Find changes in the `commit..HEAD` range (conflicts with `--base`). |
| `--staged` | Detect only staged git changes (conflicts with `--base`, `--since`). |
| `--files <PATH>...` | Explicitly specify changed files instead of querying git (conflicts with `--base`, `--since`, `--staged`). |
| `--no-untracked` | Exclude untracked files from git change detection. |
| `-f, --format <FMT>` | Output format: `paths` (aliases: `jest`, `vitest`), `list`, `json`, or `markdown` (alias: `md`). Default: `paths`. |
| `-x, --exec <CMD>` | Execute `<CMD>` with `{}` replaced by shell-quoted affected files (automatically batches to stay within OS command-line limits). |
| `--fail-fast` | Stop on first failure (used with `--exec` or `--run-workspace-runners`). |
| `--batch-size <N>` | Maximum number of affected files per `--exec` invocation. |
| `--threshold <VALUE>` | Blast-radius fallback: if affected count exceeds `<N>` (e.g. `100`) or percentage `<N%>` (e.g. `50%`), select all tests/sources. |
| `--order <ORDER>` | Test ordering: `alpha` or `distance` (defaults to `distance` with `--exec` / `--run-workspace-runners`, otherwise `alpha`). |
| `--shard <K/N>` | Split affected tests into 1-indexed CI shard `K/N` (e.g. `1/4`). |
| `--timing-report <PATH>` | Path to Jest JSON or JUnit XML timing report for duration-balanced sharding (aliases: `--junit`, `--jest-timings`). |
| `--packages` | Output affected workspace package names instead of file paths. |
| `--run-workspace-runners` | Execute workspace-specific test runners configured under `"runners"` in `.scopetestrc.json` (conflicts with `--exec`). Fails if any affected test does not match a runner unless `--allow-unmatched-runners` is set. |
| `--allow-unmatched-runners` | Allow affected tests that do not match any configured runner in `"runners"` instead of exiting non-zero (used with `--run-workspace-runners`). |
| `--symbol-level` | Enable intra-file symbol-level AST diffing. |
| `--ignore-type-imports` | Ignore TypeScript `import type` / type-only imports when propagating affected files. |
| `--coverage-map <PATH>` | Merge a runtime coverage map (V8 / Istanbul / LCOV / JSON test-to-file map) with static graph edges. |
| `--no-barrel-expand` | Disable barrel import expansion (treat barrel files directly as dependencies). |
| `--absolute` | Output absolute file paths instead of project-root-relative paths. |
| `--sources` | Output affected source files instead of tests. |
| `--no-cache` | Skip `.scopetest/cache.bin` and rebuild the graph from scratch. |
| `-r, --root <PATH>` | Project root directory (defaults to current working directory). |
| `--verbose` | Print verbose diagnostics to stderr. |
| `--timings` | Print per-phase timing breakdown to stderr. |

**Test files scopetest cannot parse** run on every change: their imports are unknown, so skipping them could miss a failure. scopetest names a few of them and counts the rest on stderr, and `scopetest why <TEST>` says so for each one.

**Output Formats (`-f` / `--format`):**

| Format | Description | Example |
| --- | --- | --- |
| `paths` (`jest`, `vitest`) | Space-separated paths (default) | `src/a.spec.ts src/b.spec.ts` |
| `list` | Newline-separated paths | `src/a.spec.ts`<br>`src/b.spec.ts` |
| `json` | Structured JSON (`tests`, `sources`, `stats`, optional `trigger_reason` & `packages`) | `{"tests": [...], "sources": [...], "stats": {...}}` |
| `markdown` (`md`) | PR-ready Markdown summary with stats, top drivers, and collapsible file lists | `## Scopetest Affected Summary ...` |

---

### `scopetest why <TEST>`

Explain why a test file is (or is not) in the affected set by tracing dependency chains from changed files.

```bash
scopetest why src/utils/calc.spec.ts --base origin/main
scopetest why src/utils/calc.spec.ts --all --format mermaid
```

| Flag | Description |
| --- | --- |
| `<TEST>` | Path to the test file to explain. |
| `-b, --base <REF>` | Git reference to compare against. |
| `--since <REF>` | Find changes since this commit (`commit..HEAD`; conflicts with `--base`). |
| `--staged` | Detect only staged git changes. |
| `--all` | Show all dependency paths rather than only the shortest path. |
| `-f, --format <FMT>` | Output format: `text`, `json`, or `mermaid` (default: `text`). |
| `--ignore-type-imports` | Ignore type-only imports when tracing paths. |
| `--no-barrel-expand` | Disable barrel import expansion. |
| `--no-cache` | Skip cache and rebuild. |
| `-r, --root <PATH>` | Project root directory. |

---

### `scopetest build`

Build or refresh the cached dependency graph (`.scopetest/cache.bin`).

```bash
scopetest build --timings
```

| Flag | Description |
| --- | --- |
| `-r, --root <PATH>` | Project root directory. |
| `--no-barrel-expand` | Disable barrel import expansion. |
| `--timings` | Print phase timings to stderr. |

---

### `scopetest barrel`

Inspect, codemod, and lint barrel (`index.ts`, `public-api.ts`) files across your repository.

```bash
# Inspect all resolved exports of a barrel file
scopetest barrel analyze src/components/index.ts

# Discover all barrel files and their re-export counts
scopetest barrel find --dir packages/ui

# Preview rewriting barrel imports to direct imports (dry-run by default)
scopetest barrel rewrite src/ --dry-run

# Apply barrel import rewrites to disk
scopetest barrel rewrite src/ --write

# Fail CI if any barrel exceeds a re-export fanout threshold
scopetest barrel check --max-fanout 15
```

| Subcommand | Options |
| --- | --- |
| `barrel analyze <FILE>` | `-r, --root <PATH>` |
| `barrel find` | `-d, --dir <PATH>`, `-r, --root <PATH>` |
| `barrel rewrite [PATH]` | `--dry-run` (default), `--write`, `-f, --format <text\|json>`, `-r, --root <PATH>` |
| `barrel check` | `-d, --dir <PATH>`, `--max-fanout <N>` (default: `10`), `--no-cache`, `-f, --format <text\|json>`, `-r, --root <PATH>` |

---

### `scopetest doctor`

Diagnose workspace discovery, `tsconfig.json` resolution, dependency graph health, and cache validity.

```bash
scopetest doctor
scopetest doctor --format json
```

Options: `-f, --format <text|json>`, `--no-cache`, `--no-barrel-expand`, `-r, --root <PATH>`.

---

### `scopetest inspect <FILE>`

Inspect a single file's direct dependencies, reverse dependents, exported symbols, and reachable tests.

```bash
scopetest inspect src/auth/session.ts
scopetest inspect src/auth/session.ts --format json
```

Options: `-f, --format <text|json>`, `--no-cache`, `--no-barrel-expand`, `-r, --root <PATH>`.

---

### `scopetest verify`

Validate `scopetest`'s predicted affected tests against a baseline test list or runner command (reports recall/precision and exits non-zero if any baseline test was missed).

```bash
# Verify against a baseline file (paths, JSON array, or Jest/Vitest JSON)
scopetest verify --baseline-file baseline-tests.json --base origin/main

# Verify against a live baseline command
scopetest verify --baseline-cmd "npx jest --listTests --findRelatedTests src/a.ts" --files src/a.ts
```

Options: `--baseline-file <PATH>` / `--baseline-cmd <CMD>` (mutually exclusive), `--allow-empty-baseline` (allow an empty baseline instead of failing), `-b, --base <REF>`, `--since <REF>`, `--staged`, `--files <PATH>...`, `--no-untracked`, `--symbol-level`, `--ignore-type-imports`, `--no-barrel-expand`, `--no-cache`, `-f, --format <text|json>`, `-r, --root <PATH>`.

---

### `scopetest stats`

Compute graph-wide analytics: file/edge totals, highest blast-radius files, largest barrels, circular dependency cycles, and orphaned files.

```bash
scopetest stats --top 15
scopetest stats --format json
```

Options: `--top <N>` (default: `10`), `-f, --format <text|json>`, `--no-cache`, `--no-barrel-expand`, `-r, --root <PATH>`.

---

### `scopetest graph`

Export the dependency graph for visualization or tooling integration.

```bash
scopetest graph --format mermaid --max-nodes 50
scopetest graph --format dot > deps.dot
scopetest graph --format json > graph.json
```

Options: `-f, --format <dot|mermaid|json>` (default: `mermaid`; `graphviz` aliases `dot`), `--max-nodes <N>`, `--no-cache`, `--no-barrel-expand`, `-r, --root <PATH>`.

---

### `scopetest impact`

Generate a PR-ready Markdown impact summary showing affected test/source percentages, invalidation triggers, top change drivers, and collapsible file lists.

```bash
scopetest impact --base origin/main --symbol-level
```

Options: `-b, --base <REF>`, `--since <REF>`, `--staged`, `--files <PATH>...`, `--no-untracked`, `--symbol-level`, `--ignore-type-imports`, `--no-barrel-expand`, `--no-cache`, `-r, --root <PATH>`.

---

### `scopetest watch`

Watch the repository for filesystem edits and incrementally update the in-memory graph to report or execute affected tests in real time.

```bash
scopetest watch --debounce-ms 150 -x "vitest run {}"
```

Options: `-x, --exec <CMD>`, `--debounce-ms <MS>` (default: `150`), `--ignore-type-imports`, `--no-barrel-expand`, `--verbose`, `-r, --root <PATH>`.

---

## Configuration (`.scopetestrc.json`)

Place an optional `.scopetestrc.json` file in your project root. All fields are optional and fall back to sensible defaults:

```json
{
  "testPatterns": [
    "**/*.spec.ts",
    "**/*.spec.tsx",
    "**/*.test.ts",
    "**/*.test.tsx",
    "**/*.spec.js",
    "**/*.spec.jsx",
    "**/*.test.js",
    "**/*.test.jsx"
  ],
  "ignorePatterns": [
    "**/node_modules/**",
    "**/dist/**",
    "**/build/**",
    "**/.git/**",
    "**/coverage/**"
  ],
  "extensions": [
    ".ts",
    ".tsx",
    ".mts",
    ".cts",
    ".js",
    ".jsx",
    ".mjs",
    ".cjs",
    ".vue",
    ".svelte"
  ],
  "assetExtensions": [
    ".json",
    ".css",
    ".scss",
    ".sass",
    ".less",
    ".svg",
    ".graphql",
    ".gql",
    ".yaml",
    ".yml"
  ],
  "barrelFilenames": [
    "index.ts",
    "index.tsx",
    "index.js",
    "index.jsx",
    "index.mts",
    "index.cts",
    "index.mjs",
    "index.cjs",
    "public-api.ts"
  ],
  "expandBarrels": true,
  "ignoreTypeImports": false,
  "symbolLevel": false,
  "globalDependencies": [
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lockb",
    "bun.lock",
    "tsconfig.json",
    "tsconfig.base.json",
    "jest.config.*",
    "vitest.config.*",
    "babel.config.*"
  ],
  "packageGlobalDependencies": [
    "**/tsconfig.json",
    "**/jest.config.*",
    "**/vitest.config.*"
  ],
  "runners": {
    "apps/web/**": "pnpm --filter web exec vitest run {rel}",
    "packages/api/**": "pnpm --filter api exec jest --runTestsByPath {rel}"
  },
  "cacheEnabled": true,
  "defaultBase": "main"
}
```

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `testPatterns` | `string[]` | `**/*.{spec,test}.{ts,tsx,js,jsx}` | Glob patterns identifying test files. |
| `ignorePatterns` | `string[]` | `node_modules`, `dist`, `build`, `.git`, `coverage` | Glob patterns excluded from graph scanning. |
| `extensions` | `string[]` | `.ts`, `.tsx`, `.mts`, `.cts`, `.js`, `.jsx`, `.mjs`, `.cjs`, `.vue`, `.svelte` | Source file extensions parsed into the dependency graph. |
| `assetExtensions` | `string[]` | `.json`, `.css`, `.scss`, `.sass`, `.less`, `.svg`, `.graphql`, `.gql`, `.yaml`, `.yml` | Non-JS/TS asset extensions tracked as leaf dependency nodes. |
| `barrelFilenames` | `string[]` | `index.{ts,tsx,js,jsx,mts,cts,mjs,cjs}`, `public-api.ts` | Filenames treated as barrel entrypoints during barrel expansion and analysis. |
| `expandBarrels` | `boolean` | `true` | Expand barrel re-exports directly to originating modules. |
| `ignoreTypeImports` | `boolean` | `false` | Skip `import type` / type-only edges during affected propagation. |
| `symbolLevel` | `boolean` | `false` | Enable intra-file symbol-level AST diffing by default. |
| `globalDependencies` | `string[]` | Lockfiles, root `tsconfig*.json`, `jest`/`vitest`/`babel` configs | Files whose modification invalidates and runs all tests in the repository. |
| `packageGlobalDependencies` | `string[]` | `**/tsconfig.json`, `**/jest.config.*`, `**/vitest.config.*` | Files whose modification invalidates all tests within their owning workspace package. |
| `runners` | `Record<string, string>` | `{}` | Glob-to-command map used by `scopetest affected --run-workspace-runners`. Supported placeholders: `{}` (project-root-relative paths, or absolute with `--absolute`), `{rel}` (paths relativized to the matched workspace package/runner directory — recommended for commands like `pnpm --filter ... exec`), and `{abs}` (absolute paths). Unmatched tests fail by default unless `--allow-unmatched-runners` is passed. |
| `cacheEnabled` | `boolean` | `true` | Enable reading/writing `.scopetest/cache.bin`. |
| `defaultBase` | `string` | `"main"` | Default git base ref when neither `--base` nor `--since` is provided. |

---

## GitHub Action

Use the official composite Action (`ekm1/scopetest@v1`) with automatic `.scopetest/cache.bin` caching, matrix CI sharding, and sticky PR impact comments:

```yaml
name: Affected Tests

on:
  pull_request:
    branches: [main]

permissions:
  contents: read
  pull-requests: write

jobs:
  impact:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0

      - name: Post PR impact report
        id: impact
        uses: ekm1/scopetest@v1
        with:
          base: origin/${{ github.base_ref }}
          symbol-level: 'true'
          comment-pr: 'true'

  test:
    runs-on: ubuntu-latest
    strategy:
      fail-fast: false
      matrix:
        shard: [1, 2, 3, 4]
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0

      - uses: actions/setup-node@v4
        with:
          node-version: '22'

      - run: npm ci

      - name: Select affected tests (shard ${{ matrix.shard }}/4)
        id: scope
        uses: ekm1/scopetest@v1
        with:
          base: origin/${{ github.base_ref }}
          format: json
          shard: ${{ matrix.shard }}/4
          order: distance
          threshold: 75%
          symbol-level: 'true'
          ignore-type-imports: 'true'
          timing-report: junit.xml

      - name: Run affected tests
        if: steps.scope.outputs.has-affected == 'true'
        env:
          AFFECTED_TESTS_JSON: ${{ steps.scope.outputs.tests }}
        run: |
          mapfile -d '' -t TEST_FILES < <(printf '%s' "$AFFECTED_TESTS_JSON" | jq -j '.[] + "\u0000"')
          npx vitest run "${TEST_FILES[@]}"
```

> **Security & reproducibility note:** The Action pins `version` to a specific `scopetest-cli` release by default (override with `version:` if needed). Pass `steps.scope.outputs.tests` through `env:` with `format: json` rather than interpolating `${{ ... }}` directly inside a `run:` block. When using `format: paths` (the default), `tests`, `sources`, and `packages` outputs are shell-quoted (`@sh`).

### Action Outputs

| Output | Description |
| --- | --- |
| `tests` | Affected test files formatted according to `format` (`paths` is shell-quoted; `list`, `json`, or `markdown`). |
| `sources` | Affected source files formatted according to `format` (`paths` is shell-quoted). |
| `packages` | Affected workspace package names formatted according to `format` (`paths` is shell-quoted). |
| `affected-count` | Number of affected test files (in the current shard, if sharded). |
| `total-count` | Total number of test files in the dependency graph. |
| `has-affected` | `"true"` if `affected-count > 0`, otherwise `"false"`. |
| `trigger-reason` | Global/package invalidation or threshold fallback reason, if any. |

---

## Nx Plugin (`@scopetest/nx`)

For Nx workspaces, `@scopetest/nx` adds a `test-affected` target to every Jest or Vitest project. It runs only the test files the change reaches, inside the projects `nx affected` selects, and adds project dependencies Nx's own analysis misses.

```jsonc
// nx.json
{ "plugins": ["@scopetest/nx"] }
```

```bash
nx affected -t test-affected
```

Replaying the last 30 commits of twenty-two Nx workspaces, it ran 94% fewer spec files than `nx affected -t test` on spartan and SAP Fundamental NGX, 91% fewer on Twenty, 75% fewer on Storybook, 50% fewer on RxAngular (through Angular's own unit-test builder) and 31% fewer on Nx itself. Its extra dependencies also caught tests Nx's graph missed in Storybook, Taiga UI, typescript-eslint, TanStack Router and Nx. See [`packages/nx/README.md`](packages/nx/README.md) for options, caching, and limits.

## Programmatic Node.js API (`@scopetest/core`)

For custom test orchestrators, monorepo tooling, or IDE integrations, use the native NAPI bindings in `@scopetest/core`:

```ts
import {
  buildGraph,
  findAffected,
  why,
  doctor,
  stats,
} from '@scopetest/core';

const root = process.cwd();

// 1. Build (or refresh) the cached dependency graph
const graphInfo = buildGraph(root);
console.log(`Indexed ${graphInfo.fileCount} files (${graphInfo.edgeCount} edges)`);

// 2. Query affected tests with symbol-level diffing, coverage, and sharding
const affected = findAffected({
  root,
  base: 'origin/main',
  symbolLevel: true,
  ignoreTypeImports: true,
  coverageMap: 'coverage/test-map.json',
  shard: '1/4',
  order: 'distance',
  timingReport: 'junit.xml',
});
console.log(affected.tests, affected.packages, affected.triggerReason);

// 3. Explain why a specific test is affected
const explanation = why({
  root,
  test: 'packages/app/src/checkout.spec.ts',
  base: 'origin/main',
  coverageMap: 'coverage/test-map.json',
  all: true,
});
console.log(explanation.affected, explanation.paths);

// 4. Inspect graph health and analytics
const health = doctor(root);
const graphStats = stats(root, 10);
console.log(health.cache_status, health.unresolved_count, graphStats.top_blast_radius);
```

---

## Architecture & Benchmarks

`scopetest` is built around a multi-stage Rust pipeline designed for sub-second CI feedback loops:

1. **Discovery & Parsing** — Walks the repository with `ignore` (respecting `.gitignore` and `ignorePatterns`) and parses JS/TS/JSX/Vue/Svelte files in parallel with [Oxc](https://oxc.rs) (`oxc_parser` + `oxc_semantic` 0.162) via `rayon`.
2. **Resolution & Barrel Expansion** — Resolves relative imports, `tsconfig.json` `paths`/`references`, `package.json` `exports`/`imports`, and workspace packages using `oxc_resolver` 11, then rewrites barrel hops directly to source exports and injects framework convention edges.
3. **Graph & Cache** — Stores the directed dependency graph in `petgraph` 0.8 and serializes it compactly with `postcard` + BLAKE3 file/config hashes to `.scopetest/cache.bin` via atomic temp-file rename.
4. **Query & Execution** — Evaluates git diffs (`--base`, `--since`, `--staged`, or `--files`), invalidation rules, symbol-level AST diffs, optional runtime coverage maps, threshold fallbacks, risk ordering, and LPT sharding.

### Synthetic 2,000-File Monorepo Benchmark

Measured with `cargo run --release --example bench -- 2000` (10 workspace packages, barrel entrypoints, TypeScript path aliases, 25% test files):

| Operation | Time / Size |
| --- | --- |
| Cold full graph build | **~594 ms** |
| Incremental update (cached) | **~62 ms** |
| Affected test query | **~0.13 ms** |
| Serialized cache (`.scopetest/cache.bin`) | **~330 KB** |

Reproduce locally at any scale:

```bash
cargo run --release --example bench -- 2000
cargo run --release --example bench -- 10000
```

---

## License

MIT
