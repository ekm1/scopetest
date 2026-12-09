# @scopetest/nx

An Nx plugin that runs only the Jest or Vitest test files your change actually
reaches, using scopetest's file-level dependency graph.

`nx affected` works per project: if any file in a library changes, every
project that depends on the library runs all of its tests. This plugin keeps
Nx's project-level step and narrows each project's run down to the test files
that import, directly or through barrel files, something that changed.

## What it adds

- **A `test-affected` target** on every project that has a `jest.config.*` or
  `vitest.config.*` next to its `project.json` or `package.json`. It runs that
  project's tests through Jest or Vitest, keeping only the selected files.
- **Extra project dependencies** from scopetest's graph (`createDependencies`).
  This covers imports Nx does not see, for example spec files excluded by
  `.nxignore`, mocks, `import.meta.glob`, workers and imported assets. Nx
  plugins can only add dependencies, so this makes `nx affected` more careful,
  never less.

## Setup

```sh
npm install -D @scopetest/nx
```

```jsonc
// nx.json
{
  "plugins": ["@scopetest/nx"]
}
```

Then:

```sh
nx affected -t test-affected
```

`nx show project <name>` lists the new target.

## How a run decides what to test

1. **Base commit**, the same way CI tools pick it: `SCOPETEST_BASE`, then
   `NX_BASE` (as set by `nrwl/nx-set-shas`), then `origin/$GITHUB_BASE_REF`,
   then `defaultBase` from `nx.json` (default `main`).
2. **Default branch:** with no explicit base, a run on the default branch runs
   every test.
3. scopetest lists the affected test files across the workspace. The result is
   computed once per git state and reused by every task in the same `nx`
   command.
4. Each project runs the selected files that belong to it. Test files that
   scopetest does not know about (for example a pattern it does not treat as a
   test) always run.
5. **Fail open:** if scopetest is missing or fails, the project runs all tests.

Runners:

- **Jest** through its `--filter` hook. Jest 30 expects a different return
  shape from earlier versions; the filter answers in the shape of the
  installed version (tested against Jest 30).
- **Vitest** through its programmatic API (`createVitest`, then
  `runTestSpecifications` with the kept files). This avoids the Vitest CLI's
  substring matching of file arguments.

## Caching

The target is cacheable. Besides the usual project inputs, its inputs include
a hash of the files it will run (a `runtime` input). So two runs only share a
cache entry when they would run the same test files against the same code. A
cached run that tested nothing is never replayed for a run that should test
something, for example after the base branch moves. The test suite checks this.

## Options

```jsonc
// nx.json
{
  "plugins": [
    {
      "plugin": "@scopetest/nx",
      "options": {
        "targetName": "test-affected",
        "dependsOn": ["build"],
        "alwaysRun": ["**/spec/types/**"],
        "dependencies": true,
        "includeWorkspaceRoot": false
      }
    }
  ]
}
```

| Option | Default | Meaning |
|---|---|---|
| `targetName` | `test-affected` | Name of the inferred target. |
| `dependsOn` | none | `dependsOn` for the target, for example when tests need a build first. |
| `alwaysRun` | `[]` | Globs of test files that always run when their project runs. Use it for tests static analysis cannot see into, such as type tests that compile code from strings. |
| `dependencies` | `true` | Set to `false` to skip adding dependencies from scopetest's graph. |
| `includeWorkspaceRoot` | `false` | Also add a target for a config file at the workspace root. |

Executor options (set them in `targetDefaults` or `project.json`): `args`
(extra Jest CLI arguments, for example `["--ci"]`), `vitestOptions` (extra
options for `createVitest`), and `base`.

Environment variables:

| Variable | Effect |
|---|---|
| `SCOPETEST_BASE` | Git ref to compare against. |
| `SCOPETEST_RUN_ALL=true` or `SCOPETEST=off` | Run every test. |
| `SCOPETEST_BIN` | Path to the scopetest binary. Default: `node_modules/.bin/scopetest`, then `scopetest` on `PATH`. |
| `SCOPETEST_ARGS` | Extra arguments for `scopetest affected`, for example `--symbol-level`. |

## CI

```yaml
- uses: nrwl/nx-set-shas@v4
- run: npx nx affected -t test-affected
```

Keep a full run (`nx run-many -t test`) on the default branch or nightly as a
safety net, at least until you trust the selection on your repository.

`scopetest-nx list <projectRoot>` prints what a project would run, without
running anything.

## Measured on real workspaces

These numbers come from selection only, comparing which spec files would run.
Each edit appends one export to a source file. The tests of these repositories
were not run here.

| Workspace | Edits | Spec files run by `nx affected -t test` | With this plugin |
|---|---|---|---|
| NgRx (`ngrx/platform`, Vitest) | 6 | 630 | 167 |
| Nx examples (`nrwl/nx-examples`, Jest) | 5 | 42 | 26 |

In NgRx, the plugin also found a dependency Nx misses. `.nxignore` excludes
`*.spec.ts`, so Nx never sees that `component-store`'s tests import
`@ngrx/store`, and a change to `store` did not test `component-store`. With the
plugin, it does. NgRx's type tests compile code from strings, so they need
`"alwaysRun": ["**/spec/types/**"]`.

## Limits

- Supports Jest and Vitest. Playwright, Cypress and Karma projects keep their
  own targets.
- Static analysis does not see runtime-only dependencies, such as files read
  with `fs` or bundles built at test time. Use `alwaysRun`, or scopetest's
  coverage maps.
- Nx still schedules every affected project. A project with nothing selected
  finishes in about a second, or comes from the cache.

## Development

```sh
cargo build --release                    # at the repository root
npm ci --prefix test/runner-env          # real Jest, Vitest and Nx
npm test
```
