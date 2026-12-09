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
  write(ws, 'package.json', JSON.stringify({ devDependencies: rootDeps }));
  for (const [rel, content] of Object.entries(files)) write(ws, rel, content);
  const configFiles = Object.keys(files).filter((f) => /(jest|vitest)\.config\./.test(f));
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
