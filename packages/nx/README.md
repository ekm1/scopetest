# @scopetest/nx

An Nx plugin that runs only the Jest or Vitest test files your change actually
reaches, using scopetest's file-level dependency graph.

`nx affected` works per project: if any file in a library changes, every
project that depends on the library runs all of its tests. This plugin keeps
Nx's project-level step and narrows each project's run down to the test files
that import, directly or through barrel files, something that changed.

## What it adds

- **A `test-affected` target** on every project that has a `jest.config.*`,
  a `vitest.config.*`, or a `vite.config.*` with a `test` block next to its
  `project.json` or `package.json`. It runs that
  project's tests through Jest or Vitest, keeping only the selected files.
  Projects nested under that directory with a `project.json` but no config of
  their own get the target too. They run their own tests through the parent
  config, the way `@nx/jest:jest` targets that share one `jestConfig` do, and
  the parent skips their tests.
- Projects with no config file of their own get the target too when an
  existing `@nx/jest:jest`, `@nx/vite:test` or `@nx/vitest:test` target names
  a config elsewhere, for example `"jestConfig": "package.json"` shared by
  every project. Options from `targetDefaults` count. The project runs only
  its own test files through that config.
- Workspace packages with no config file get the target when their
  `package.json` `test` script is a plain `vitest` or `jest` command, such as
  `vitest run src`. Path filters in the script are kept.
- **Angular unit-test projects.** A project with an `@nx/angular:unit-test` or
  `@angular/build:unit-test` target gets a target that runs that target, with
  `include` set to the selected spec files. Angular's builder compiles the
  specs itself, so running `vitest` directly would not work. The spec list
  follows the target's own `include` and `exclude`, relative to the source
  root, as the builder reads them.
- **The same `dependsOn` and `inputs` as today's test target.** The plugin
  finds the target that runs the project's tests today: a `project.json`
  target, a `package.json` `test` or `test:unit` script, or the target
  `@nx/jest`, `@nx/vite` or `@nx/vitest` infers. It copies that target's
  `dependsOn` and `inputs`, layered the way Nx layers them: `targetDefaults`
  by executor, then by name, then `package.json`, then `project.json`, with
  `"..."` spreading the layer below. So when tests import other packages'
  build output (`dependsOn: ["^build"]`), the target builds them first, and an
  input such as `{ "env": "TEST_TZ" }` keeps invalidating the cache.
- Directories with only a `package.json` count as projects when Nx would read
  them as projects: inside `package.json` `workspaces`, `pnpm-workspace.yaml`
  or `lerna.json` `packages`.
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
| `dependsOn` | mirrored | `dependsOn` for the target. By default it is copied from the project's existing test target. |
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
| `SCOPETEST_RUN_ALL=true` (or `1`) or `SCOPETEST=off` | Run every test. |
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

These numbers come from selection only: they compare which spec files would
run. The tests of these repositories were not run here.

**Replaying recent history.** For each of the last 30 non-merge commits, Nx
decides which projects are affected (`nx show projects --affected`), and
scopetest selects tests for the same diff. The baseline counts every spec file
in the affected projects. The plugin counts the selected spec files in the
projects it would run: the ones Nx marks affected, plus the ones the plugin's
extra dependencies add.

| Workspace | Runner | Spec files run by `nx affected -t test` | With this plugin | Fewer |
|---|---|---|---|---|
| spartan (`spartan-ng/spartan`) | Vitest | 4513 | 268 | 94% |
| Twenty (`twentyhq/twenty`) | Jest, Vitest | 63540 | 5675 | 91% |
| Analog (`analogjs/analog`) | Vitest | 6432 | 960 | 85% |
| Storybook (`storybookjs/storybook`) | Vitest | 27414 | 6907 | 75% |
| Novu (`novuhq/novu`) | Vitest, Jest | 2798 | 807 | 71% |
| Taiga UI (`taiga-family/taiga-ui`) | Jest | 5656 | 1844 | 67% |
| Bitwarden (`bitwarden/clients`) | Jest | 26188 | 10867 | 59% |
| TanStack Query (`TanStack/query`) | Vitest | 6215 | 2682 | 57% |
| typescript-eslint (`typescript-eslint/typescript-eslint`) | Vitest | 7317 | 4446 | 39% |
| Nx (`nrwl/nx`) | Jest, Vitest | 38257 | 26261 | 31% |
| angular-eslint (`angular-eslint/angular-eslint`) | Vitest | 1240 | 1063 | 14% |
| Nx Console (`nrwl/nx-console`) | Jest | 1040 | 896 | 14% |
| Lerna (`lerna/lerna`) | Vitest | 6238 | 6007 | 4% |
| Redwood (`redwoodjs/redwood`) | Jest, Vitest | 2883 | 2876 | 0% |
| ngxtension (`ngxtension/ngxtension-platform`) | Jest | 32 | 32 | 0% |

Measured later, after a scopetest fix that matters for this replay: a cached
graph from another commit no longer counts that checkout's deletions as
changes. That bug only ever added tests, so the rows above overstate what the
plugin runs.

| Workspace | Runner | Spec files run by `nx affected -t test` | With this plugin | Fewer |
|---|---|---|---|---|
| SAP Fundamental NGX (`SAP/fundamental-ngx`) | Jest | 14091 | 850 | 94% |
| Ghostfolio (`ghostfolio/ghostfolio`) | Jest | 2569 | 1264 | 51% |
| RxAngular (`rx-angular/rx-angular`) | Angular unit-test, Vitest | 1669 | 832 | 50% |
| NgRx (`ngrx/platform`) | Vitest | 3321 | 1897 | 43% |
| NGXS (`ngxs/store`) | Jest | 2426 | 1722 | 29% |
| Angular Three (`angular-threejs/angular-three`) | Vitest | 452 | 387 | 14% |
| TanStack Router (`TanStack/router`) | Vitest | 8980 | 7815 | 13% |

Most of TanStack Router's recent commits bump dependencies or versions, so
every test runs either way. On its other commits, the plugin's extra
dependencies brought in `react-router` and `router-core` tests on 5 commits
that Nx left out. NgRx's `.nxignore` excludes `*.spec.ts`, so a commit that
only changes specs marks no project affected in Nx, and a plugin cannot change
that. A change to the root `package.json` `scripts` makes scopetest run every
test (one NgRx commit, where Nx ran none).

The gain depends on project size and on what the commits change. ngxtension
already has one Nx project per utility, often with a single spec file, so Nx
alone is exact. angular-eslint's rule tests each import most of the rule
utilities, so most changes reach most tests. Most of Lerna's and Redwood's
recent commits are dependency bumps: a lockfile change makes scopetest run
every test, and Nx marks every project affected, so neither narrows anything.

Where scopetest selected a test in a project Nx left out, the plugin's extra
dependencies brought that project in:

- Storybook, 6 commits: the portable-stories kitchen sinks import
  `@storybook/react`, which resolves to the workspace's own renderer and core
  sources. Nx's graph gives those projects no dependencies, so a change in
  `code/core` did not test them.
- Taiga UI, 1 commit: a `cdk` spec imports a `core` component, an edge Nx's
  graph does not have.
- typescript-eslint, 4 commits: `ast-spec`'s fixture test imports
  `typescript-estree`'s parser through a test utility.
- Nx, 11 commits: tests in `devkit`, `workspace-plugin` and other projects
  reach changed `nx` sources through imports Nx's graph leaves out. Five
  `eslint-rules` tests on two of those commits are the lockfile case below.

When a commit changes the lockfile, scopetest selects every test, while Nx
marks only the projects that use the changed packages (none, on two Novu
commits; most, on two Nx commits). The plugin follows Nx there.

Tests outside any Nx project are out of reach for any Nx plugin: Bitwarden runs
most of `bitwarden_license/*` through the root Jest `projects` list, and Twenty's
example apps are not workspace packages. Novu's API and worker use Mocha, and
Taiga UI's `demo-playwright` uses Playwright; the plugin handles Jest and
Vitest only. Nx Console's VS Code e2e suite also uses Playwright.

For Analog, the replay removed `@nx/vite` and `@nx/vitest` from `nx.json`,
because their configs import Analog's own packages from build output; for Nx,
it removed `@nx/dotnet`, which needs the .NET CLI. Those plugins only add
targets or .NET projects, so the affected JavaScript projects do not change.

With the plugin enabled, each workspace's Nx graph kept the same projects and
every dependency, gained only the plugin's extra edges, and every inferred
target pointed at an existing config. The runtime input that keys Nx's cache
took 0.2 to 6 seconds for a workspace's first task and 0.1 to 0.4 seconds for
each one after.

**Synthetic edits.** Each edit appends one export to a source file.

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
