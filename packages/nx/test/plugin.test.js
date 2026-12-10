'use strict';

const assert = require('node:assert/strict');
const { test } = require('node:test');

const plugin = require('..');
const {
  _internal: { dependenciesFromGraph, ownerLookup },
} = require('../src/plugin');
const { tempDir, write } = require('./helpers');

const [glob, createNodesFn] = plugin.createNodes;

async function nodesFor(files, { rootDeps = {}, namedInputs = {}, options = {} } = {}) {
  const ws = tempDir();
  write(ws, 'package.json', JSON.stringify({ workspaces: ['libs/*', 'apps/*'], devDependencies: rootDeps }));
  for (const [rel, content] of Object.entries(files)) write(ws, rel, content);
  const configFiles = Object.keys(files).filter((f) => /(jest|vitest|vite)\.config\./.test(f));
  const results = await createNodesFn(configFiles, options, {
    workspaceRoot: ws,
    nxJsonConfiguration: { namedInputs },
  });
  return Object.fromEntries(
    results.map(([file, r]) => {
      const [root, project] = Object.entries(r.projects)[0];
      return [root, { file, target: project.targets[options.targetName || 'test-affected'] }];
    }),
  );
}

test('exports the Nx 23+ createNodes shape with a v2 alias and createDependencies', () => {
  assert.equal(plugin.createNodesV2, plugin.createNodes);
  assert.equal(typeof glob, 'string');
  assert.equal(typeof createNodesFn, 'function');
  assert.equal(typeof plugin.createDependencies, 'function');
});

test('infers one target per project with the right runner', async () => {
  const nodes = await nodesFor({
    'libs/a/project.json': '{}',
    'libs/a/jest.config.ts': '',
    'libs/b/package.json': '{}',
    'libs/b/vitest.config.mts': '',
    'libs/both/project.json': '{}',
    'libs/both/jest.config.js': '',
    'libs/both/vitest.config.ts': '',
    'not-a-project/jest.config.js': '',
    'jest.config.ts': '',
  });
  assert.deepEqual(Object.keys(nodes).sort(), ['libs/a', 'libs/b', 'libs/both']);
  assert.deepEqual(nodes['libs/a'].target.options, { runner: 'jest', config: 'jest.config.ts' });
  assert.deepEqual(nodes['libs/b'].target.options, { runner: 'vitest', config: 'vitest.config.mts' });
  assert.equal(nodes['libs/both'].target.options.runner, 'vitest', 'Vitest wins when both exist');
  assert.equal(nodes['libs/a'].target.executor, '@scopetest/nx:test');
  assert.equal(nodes['libs/a'].target.cache, true);
});

test('vite.config counts only with a test block; vitest.config wins over it', async () => {
  const nodes = await nodesFor({
    'apps/web/project.json': '{}',
    'apps/web/vite.config.ts': 'export default defineConfig({ plugins: [], test: { globals: true } });',
    'apps/site/project.json': '{}',
    'apps/site/vite.config.ts': 'export default defineConfig({ plugins: [] });',
    'libs/c/package.json': '{}',
    'libs/c/vite.config.mts': 'export default { test: {} };',
    'libs/c/vitest.config.mts': 'export default { test: {} };',
    'libs/d/project.json': '{}',
    'libs/d/jest.config.ts': '',
    'libs/d/vite.config.ts': 'export default { test: {} };',
  });
  assert.deepEqual(Object.keys(nodes).sort(), ['apps/web', 'libs/c', 'libs/d']);
  assert.deepEqual(nodes['apps/web'].target.options, { runner: 'vitest', config: 'vite.config.ts' });
  assert.equal(nodes['libs/c'].target.options.config, 'vitest.config.mts');
  assert.equal(nodes['libs/d'].target.options.runner, 'vitest');
});

test('inputs: named inputs, runner dependency, selection hash and env', async () => {
  const withProd = await nodesFor(
    { 'libs/a/project.json': '{}', 'libs/a/jest.config.ts': '' },
    { rootDeps: { jest: '30' }, namedInputs: { production: [] } },
  );
  const inputs = withProd['libs/a'].target.inputs;
  assert.deepEqual(inputs.slice(0, 3), ['default', '^production', { externalDependencies: ['jest'] }]);
  assert.deepEqual(inputs[3], {
    runtime: 'node node_modules/@scopetest/nx/bin/scopetest-nx.js hash libs/a',
  });
  assert.ok(inputs.some((i) => i.env === 'SCOPETEST_BASE'));

  const plain = await nodesFor({ 'libs/a/project.json': '{}', 'libs/a/jest.config.ts': '' });
  assert.deepEqual(plain['libs/a'].target.inputs.slice(0, 2), ['default', '^default']);
  assert.ok(
    !plain['libs/a'].target.inputs.some((i) => i.externalDependencies),
    'no externalDependencies entry when the runner is not a root dependency',
  );
});

test('options: target name, workspace root and dependsOn', async () => {
  const nodes = await nodesFor(
    { 'project.json': '{}', 'jest.config.ts': '' },
    { options: { targetName: 'tst', includeWorkspaceRoot: true, dependsOn: ['build'] } },
  );
  assert.deepEqual(nodes['.'].target.dependsOn, ['build']);
});

test('nested projects without a config of their own share the parent config', async () => {
  const ws = tempDir();
  write(ws, 'package.json', '{}');
  const files = {
    'libs/c/project.json': '{}',
    'libs/c/jest.config.ts': 'export default {};',
    'libs/c/n1/project.json': '{}',
    'libs/c/n1/deep/project.json': '{}',
    'libs/c/n2/project.json': '{}',
    'libs/c/n2/jest.config.ts': 'export default {};',
    'libs/c/n2/inner/project.json': '{}',
    'libs/c/node_modules/x/project.json': '{}',
    'libs/c/.hidden/project.json': '{}',
    'libs/c/src/index.ts': '',
  };
  for (const [rel, content] of Object.entries(files)) write(ws, rel, content);
  const run = (options) =>
    createNodesFn(['libs/c/jest.config.ts', 'libs/c/n2/jest.config.ts'], options, {
      workspaceRoot: ws,
      nxJsonConfiguration: {},
    });
  const byFile = Object.fromEntries((await run({})).map(([file, r]) => [file, r.projects]));

  const parent = byFile['libs/c/jest.config.ts'];
  assert.deepEqual(Object.keys(parent).sort(), ['libs/c', 'libs/c/n1', 'libs/c/n1/deep']);
  assert.equal(parent['libs/c'].targets['test-affected'].options.config, 'jest.config.ts');
  const n1 = parent['libs/c/n1'].targets['test-affected'];
  assert.equal(n1.options.config, '../jest.config.ts');
  assert.equal(parent['libs/c/n1/deep'].targets['test-affected'].options.config, '../../jest.config.ts');
  assert.ok(n1.inputs.includes('{workspaceRoot}/libs/c/jest.config.ts'));
  assert.ok(!parent['libs/c'].targets['test-affected'].inputs.some((i) => typeof i === 'string' && i.startsWith('{workspaceRoot}')));

  // n2 has its own config: its own target, and its nested project inherits from it.
  assert.deepEqual(Object.keys(byFile['libs/c/n2/jest.config.ts']).sort(), ['libs/c/n2', 'libs/c/n2/inner']);
});

test('a project whose test target names a config elsewhere gets a target', async () => {
  const ws = tempDir();
  write(ws, 'package.json', JSON.stringify({ jest: { preset: 'x' } }));
  const files = {
    // Taiga UI style: every project points at the root package.json.
    'projects/core/project.json': JSON.stringify({
      targets: { test: { executor: '@nx/jest:jest', options: { jestConfig: 'package.json' } } },
    }),
    // Executor and config both from targetDefaults.
    'projects/kit/project.json': JSON.stringify({ targets: { test: {} } }),
    // Token in the path; vitest executor.
    'libs/v/project.json': JSON.stringify({
      targets: { unit: { executor: '@nx/vite:test', options: { configFile: '{projectRoot}/vite.unit.ts' } } },
    }),
    'libs/v/vite.unit.ts': '',
    // Own config file wins over the target.
    'libs/own/project.json': JSON.stringify({
      targets: { test: { executor: '@nx/jest:jest', options: { jestConfig: 'package.json' } } },
    }),
    'libs/own/jest.config.ts': 'export default {};',
    // Missing config, other executors: nothing.
    'libs/gone/project.json': JSON.stringify({
      targets: { test: { executor: '@nx/jest:jest', options: { jestConfig: 'libs/gone/jest.config.ts' } } },
    }),
    'libs/e2e/project.json': JSON.stringify({ targets: { e2e: { executor: '@nx/playwright:playwright' } } }),
  };
  for (const [rel, content] of Object.entries(files)) write(ws, rel, content);
  const nxJsonConfiguration = {
    targetDefaults: { test: { executor: '@nx/jest:jest', options: { jestConfig: 'package.json' } } },
  };
  const all = Object.keys(files).filter((f) => /project\.json$|jest\.config\./.test(f));
  const run = (options) => createNodesFn(all, options, { workspaceRoot: ws, nxJsonConfiguration });
  const targets = {};
  for (const [, r] of await run({})) {
    for (const [root, p] of Object.entries(r.projects)) targets[root] = p.targets['test-affected'];
  }
  assert.deepEqual(Object.keys(targets).sort(), ['libs/own', 'libs/v', 'projects/core', 'projects/kit']);
  assert.deepEqual(targets['projects/core'].options, { runner: 'jest', config: '../../package.json' });
  assert.ok(targets['projects/core'].inputs.includes('{workspaceRoot}/package.json'));
  assert.deepEqual(targets['projects/kit'].options, { runner: 'jest', config: '../../package.json' });
  assert.deepEqual(targets['libs/v'].options, { runner: 'vitest', config: 'vite.unit.ts' });
  assert.equal(targets['libs/own'].options.config, 'jest.config.ts');
});

test('a package.json outside the package-manager workspaces is not a project', async () => {
  for (const [manifest, extra] of [
    [{ workspaces: ['packages/*', '!packages/skip'] }, {}],
    [{ workspaces: { packages: ['packages/*', '!packages/skip'] } }, {}],
    [{}, { 'pnpm-workspace.yaml': "packages:\n  - 'packages/*'\n  - \"!packages/skip\" # no\ncatalog:\n  x: 1\n" }],
  ]) {
    const ws = tempDir();
    write(ws, 'package.json', JSON.stringify(manifest));
    const files = {
      ...extra,
      'packages/a/package.json': '{}',
      'packages/a/vitest.config.ts': '',
      'packages/skip/package.json': '{}',
      'packages/skip/vitest.config.ts': '',
      'apps/examples/x/package.json': '{}',
      'apps/examples/x/vitest.config.ts': '',
      'apps/withproject/project.json': '{}',
      'apps/withproject/vitest.config.ts': '',
    };
    for (const [rel, content] of Object.entries(files)) write(ws, rel, content);
    const configs = Object.keys(files).filter((f) => f.endsWith('vitest.config.ts'));
    const results = await createNodesFn(configs, {}, { workspaceRoot: ws, nxJsonConfiguration: {} });
    const roots = results.flatMap(([, r]) => Object.keys(r.projects)).sort();
    assert.deepEqual(roots, ['apps/withproject', 'packages/a'], JSON.stringify(manifest));
  }
  // As Nx: no workspaces declared means no package.json projects; lerna.json
  // declares `packages/*` by default; only negative patterns mean all others.
  const { workspacePackages } = require('../src/plugin')._internal;
  const ws = tempDir();
  write(ws, 'package.json', '{}');
  assert.equal(workspacePackages(ws)('tools/t'), false);
  assert.equal(workspacePackages(ws, { NX_INFER_ALL_PACKAGE_JSONS: 'true' }), null);
  write(ws, 'lerna.json', '{}');
  assert.equal(workspacePackages(ws)('packages/p'), true);
  assert.equal(workspacePackages(ws)('tools/t'), false);
  const neg = tempDir();
  write(neg, 'package.json', JSON.stringify({ workspaces: ['!tools/t'] }));
  assert.equal(workspacePackages(neg)('libs/x'), true);
  assert.equal(workspacePackages(neg)('tools/t'), false);
});

test('parseTestScript accepts only plain vitest/jest commands', () => {
  const { parseTestScript } = require('../src/plugin')._internal;
  assert.deepEqual(parseTestScript('vitest run'), { runner: 'vitest', config: undefined, filters: [] });
  assert.deepEqual(parseTestScript('yarn vitest run src'), { runner: 'vitest', config: undefined, filters: ['src'] });
  assert.deepEqual(parseTestScript('pnpm exec jest -c jest.unit.js --ci test/a'), {
    runner: 'jest',
    config: 'jest.unit.js',
    filters: ['test/a'],
  });
  assert.equal(parseTestScript('vitest run --config=vitest.unit.ts').config, 'vitest.unit.ts');
  for (const script of [
    'NODE_ENV=test vitest',
    'cross-env A=1 jest',
    'yarn build && vitest run',
    'vitest --pool forks',
    'vitest run --dir src',
    'vitest watch',
    'mocha src',
    'npm run test:unit',
    undefined,
  ]) {
    assert.equal(parseTestScript(script), null, String(script));
  }
});

test('config-less workspace packages whose test script runs vitest or jest', async () => {
  const ws = tempDir();
  write(ws, 'package.json', JSON.stringify({ workspaces: ['packages/*'] }));
  const pkg = (test) => JSON.stringify({ name: 'x', scripts: { test } });
  const files = {
    'packages/plain/package.json': pkg('vitest run'),
    'packages/filtered/package.json': pkg('yarn vitest run src'),
    'packages/jestcfg/package.json': pkg('jest --config jest.unit.js'),
    'packages/jestcfg/jest.unit.js': 'module.exports = {};',
    'packages/missingcfg/package.json': pkg('jest --config nope.js'),
    'packages/env/package.json': pkg('NODE_ENV=test vitest'),
    'packages/own/package.json': pkg('vitest run'),
    'packages/own/vitest.config.ts': '',
    'outside/x/package.json': pkg('vitest run'),
  };
  for (const [rel, content] of Object.entries(files)) write(ws, rel, content);
  const all = Object.keys(files).filter((f) => /package\.json$|vitest\.config\./.test(f));
  const run = (options) => createNodesFn(all, options, { workspaceRoot: ws, nxJsonConfiguration: {} });
  const targets = {};
  for (const [, r] of await run({})) {
    for (const [root, p] of Object.entries(r.projects)) targets[root] = p.targets['test-affected'];
  }
  assert.deepEqual(Object.keys(targets).sort(), [
    'packages/filtered',
    'packages/jestcfg',
    'packages/own',
    'packages/plain',
  ]);
  assert.deepEqual(targets['packages/plain'].options, { runner: 'vitest' });
  assert.deepEqual(targets['packages/filtered'].options, { runner: 'vitest', filters: ['src'] });
  assert.deepEqual(targets['packages/jestcfg'].options, { runner: 'jest', config: 'jest.unit.js' });
  assert.deepEqual(targets['packages/own'].options, { runner: 'vitest', config: 'vitest.config.ts' });
});

test('mirrors dependsOn and inputs of the target that runs the tests today', async () => {
  const ws = tempDir();
  write(ws, 'package.json', JSON.stringify({ workspaces: ['packages/*'] }));
  const files = {
    // Script target (TanStack Router): targetDefaults by target name.
    'packages/script/package.json': JSON.stringify({ name: 's', scripts: { 'test:unit': 'vitest', test: 'pnpm lint && pnpm test:unit' } }),
    'packages/script/vite.config.ts': 'export default { test: {} }',
    // project.json executor target (Ghostfolio): targetDefaults by executor win over name.
    'libs/jest/project.json': JSON.stringify({ targets: { test: { executor: '@nx/jest:jest', options: { jestConfig: 'libs/jest/jest.config.ts' } } } }),
    'libs/jest/jest.config.ts': '',
    // project.json target overrides targetDefaults.
    'libs/own/project.json': JSON.stringify({ targets: { test: { executor: '@analogjs/vitest-angular:test', dependsOn: ['prep'] } } }),
    'libs/own/vitest.config.mts': '',
    // Inferred by @nx/jest/plugin under a custom name.
    'libs/inferred/project.json': '{}',
    'libs/inferred/jest.config.ts': '',
  };
  for (const [rel, content] of Object.entries(files)) write(ws, rel, content);
  const nxJsonConfiguration = {
    plugins: [{ plugin: '@nx/jest/plugin', options: { targetName: 'unit' } }],
    targetDefaults: {
      'test:unit': { dependsOn: ['^build'], inputs: ['default', '^production', 'dependentTaskOutputs'] },
      '@nx/jest:jest': { inputs: ['default', '^production', { env: 'TEST_TZ' }] },
      test: { dependsOn: ['never-used-for-jest-executor'] },
      unit: { dependsOn: ['^compile'] },
    },
  };
  const run = (options) =>
    createNodesFn(Object.keys(files), options, { workspaceRoot: ws, nxJsonConfiguration });
  const targets = {};
  for (const [, r] of await run({})) {
    for (const [root, p] of Object.entries(r.projects)) targets[root] = p.targets['test-affected'];
  }
  assert.deepEqual(targets['packages/script'].dependsOn, ['^build']);
  assert.deepEqual(targets['packages/script'].inputs.slice(0, 3), ['default', '^production', 'dependentTaskOutputs']);
  assert.ok(targets['packages/script'].inputs.some((i) => i.runtime), 'selection hash still an input');

  assert.equal(targets['libs/jest'].dependsOn, undefined);
  assert.ok(targets['libs/jest'].inputs.some((i) => i.env === 'TEST_TZ'));
  assert.deepEqual(targets['libs/own'].dependsOn, ['prep']);
  assert.deepEqual(targets['libs/inferred'].dependsOn, ['^compile']);

  // An explicit dependsOn option wins.
  const explicit = await run({ dependsOn: ['x'] });
  const scriptTarget = explicit.flatMap(([, r]) => Object.entries(r.projects)).find(([root]) => root === 'packages/script')[1];
  assert.deepEqual(scriptTarget.targets['test-affected'].dependsOn, ['x']);
});

test('mirroring follows Nx layering: "..." spreads, partial targets, inferred targets', async () => {
  const { testTargetLike } = require('../src/plugin')._internal;
  const ws = tempDir();
  const files = {
    // package.json nx.targets extends targetDefaults with "..." (TanStack Router).
    'packages/p/package.json': JSON.stringify({
      scripts: { 'test:unit': 'vitest' },
      nx: { targets: { 'test:unit': { inputs: ['...', '{workspaceRoot}/extra.json'] } } },
    }),
    // A partial project.json target over the target @nx/jest/plugin infers (Fundamental NGX).
    'libs/i18n/project.json': JSON.stringify({ targets: { test: { dependsOn: ['i18n-sync'] } } }),
  };
  for (const [rel, content] of Object.entries(files)) write(ws, rel, content);
  const nxJson = {
    plugins: ['@nx/jest/plugin'],
    targetDefaults: { 'test:unit': { inputs: ['default', 'dependentTaskOutputs'], dependsOn: ['^build'] } },
  };
  assert.deepEqual(testTargetLike(ws, 'packages/p', 'vitest', nxJson), {
    name: 'test:unit',
    dependsOn: ['^build'],
    inputs: ['default', 'dependentTaskOutputs', '{workspaceRoot}/extra.json'],
  });
  assert.deepEqual(testTargetLike(ws, 'libs/i18n', 'jest', nxJson).dependsOn, ['i18n-sync']);
  // A nested project without a config of its own gets no inferred target.
  assert.equal(testTargetLike(ws, 'libs/i18n', 'jest', nxJson, { hasOwnConfig: false }), null);
  // "..." with nothing below it falls back to the plugin's own default inputs.
  write(ws, 'libs/x/project.json', JSON.stringify({ targets: { test: { executor: '@nx/vitest:test', inputs: ['...', '{projectRoot}/x'] } } }));
  write(ws, 'libs/x/vitest.config.ts', '');
  const [[, r]] = await createNodesFn(['libs/x/vitest.config.ts'], {}, { workspaceRoot: ws, nxJsonConfiguration: {} });
  assert.deepEqual(r.projects['libs/x'].targets['test-affected'].inputs.slice(0, 3), ['default', '^default', '{projectRoot}/x']);
});

test('Angular unit-test targets: the target runs that builder, not vitest', async () => {
  const ws = tempDir();
  write(ws, 'package.json', '{}');
  const files = {
    'libs/state/project.json': JSON.stringify({
      sourceRoot: 'libs/state/src',
      targets: {
        build: { executor: '@nx/angular:package' },
        test: { executor: '@nx/angular:unit-test', options: { buildTarget: 'state:build' } },
      },
    }),
    'libs/state/vitest.config.mts': '',
    // Executor given by targetDefaults only.
    'libs/cdk/project.json': JSON.stringify({ targets: { unit: {} } }),
    'libs/plain/project.json': '{}',
    'libs/plain/vitest.config.ts': '',
  };
  for (const [rel, content] of Object.entries(files)) write(ws, rel, content);
  const nxJsonConfiguration = {
    targetDefaults: {
      unit: { executor: '@angular/build:unit-test' },
      '@nx/angular:unit-test': { dependsOn: ['^build'] },
    },
  };
  const targets = {};
  for (const [, r] of await createNodesFn(Object.keys(files), {}, { workspaceRoot: ws, nxJsonConfiguration })) {
    for (const [root, p] of Object.entries(r.projects)) targets[root] = p.targets['test-affected'];
  }
  assert.deepEqual(targets['libs/state'].options, { runner: 'angular', target: 'test' });
  assert.deepEqual(targets['libs/state'].dependsOn, ['^build']);
  assert.deepEqual(targets['libs/cdk'].options, { runner: 'angular', target: 'unit' });
  assert.equal(targets['libs/plain'].options.runner, 'vitest');
});

test('executor scope: excludes nested projects with a scopetest target; set for shared configs', () => {
  const { testScope } = require('../src/executors/test/executor');
  const st = { t: { executor: '@scopetest/nx:test' } };
  const ctx = (projectName) => ({
    projectName,
    projectsConfigurations: {
      projects: {
        c: { root: 'libs/c', targets: st },
        n1: { root: 'libs/c/n1', targets: st },
        n3: { root: 'libs/c/n3', targets: { test: { executor: '@nx/jest:jest' } } },
        cc: { root: 'libs/cc', targets: st },
        a: { root: 'libs/a', targets: st },
      },
    },
  });
  assert.deepEqual(testScope(ctx('c'), 'libs/c', 'jest.config.ts'), { root: 'libs/c', exclude: ['libs/c/n1'] });
  assert.deepEqual(testScope(ctx('n1'), 'libs/c/n1', '../jest.config.ts'), { root: 'libs/c/n1', exclude: [] });
  assert.equal(testScope(ctx('a'), 'libs/a', 'jest.config.ts'), undefined);
});

test('ownerLookup picks the deepest project root', () => {
  const owner = ownerLookup({ a: { root: 'libs/a' }, b: { root: 'libs/a/b' }, w: { root: '.' } });
  assert.equal(owner('libs/a/x.ts'), 'a');
  assert.equal(owner('libs/a/b/x.ts'), 'b');
  assert.equal(owner('tools/x.ts'), null);
});

test('dependenciesFromGraph: static when Nx tracks the file, implicit otherwise', () => {
  const context = {
    projects: { app: { root: 'apps/app' }, lib: { root: 'libs/lib' }, other: { root: 'libs/other' } },
    fileMap: {
      projectFileMap: {
        app: [{ file: 'apps/app/src/main.ts' }],
        lib: [{ file: 'libs/lib/src/index.ts' }],
        other: [],
      },
    },
  };
  const graph = {
    edges: [
      { from: 'apps/app/src/main.ts', to: 'libs/lib/src/index.ts' },
      { from: 'apps/app/src/main.spec.ts', to: 'libs/lib/src/index.ts' },
      { from: 'libs/other/spec/x.spec.ts', to: 'libs/lib/src/util.ts' },
      { from: 'libs/lib/src/a.ts', to: 'libs/lib/src/b.ts' },
      { from: 'tools/script.ts', to: 'libs/lib/src/a.ts' },
    ],
  };
  assert.deepEqual(dependenciesFromGraph(graph, context), [
    { source: 'app', target: 'lib', sourceFile: 'apps/app/src/main.ts', type: 'static' },
    { source: 'other', target: 'lib', type: 'implicit' },
  ]);
});

test('createDependencies never breaks the graph when scopetest is missing', async () => {
  const ws = tempDir();
  const saved = process.env.SCOPETEST_BIN;
  process.env.SCOPETEST_BIN = `${ws}/does-not-exist`;
  const originalWrite = process.stderr.write;
  process.stderr.write = () => true;
  try {
    const deps = await plugin.createDependencies({}, { workspaceRoot: ws, projects: {}, fileMap: {} });
    assert.deepEqual(deps, []);
  } finally {
    process.stderr.write = originalWrite;
    if (saved === undefined) delete process.env.SCOPETEST_BIN;
    else process.env.SCOPETEST_BIN = saved;
  }
  assert.deepEqual(await plugin.createDependencies({ dependencies: false }, {}), []);
});
