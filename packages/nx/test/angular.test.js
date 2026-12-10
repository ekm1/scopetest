'use strict';

const assert = require('node:assert/strict');
const path = require('node:path');
const { test } = require('node:test');

const { runAngular, _internal } = require('../src/runners/angular');
const { tempDir, write } = require('./helpers');

// Layout of RxAngular: specs in src/ and in a sibling spec/ folder, reached
// through an include relative to the source root.
function workspace() {
  const ws = tempDir();
  for (const f of [
    'libs/state/src/lib/a.spec.ts',
    'libs/state/src/lib/b.spec.ts',
    'libs/state/src/lib/slow.perf.spec.ts',
    'libs/state/src/lib/c.ts',
    'libs/state/spec/d.spec.ts',
    'libs/state/node_modules/x/e.spec.ts',
    'libs/other/src/f.spec.ts',
  ]) {
    write(ws, f, '');
  }
  return ws;
}

const project = { root: 'libs/state', sourceRoot: 'libs/state/src' };
const options = { include: ['../**/*.spec.ts'], exclude: ['**/*.perf.spec.ts'] };

test('candidateSpecs follows the builder: source-root-relative globs, exclude, static paths', () => {
  const ws = workspace();
  const { candidateSpecs, toWorkspaceGlob } = _internal;
  assert.deepEqual(candidateSpecs(ws, 'libs/state/src', options.include, options.exclude), [
    'libs/state/spec/d.spec.ts',
    'libs/state/src/lib/a.spec.ts',
    'libs/state/src/lib/b.spec.ts',
  ]);
  // Default include, a workspace-relative pattern, a directory and a source file.
  assert.deepEqual(candidateSpecs(ws, 'libs/state/src', ['**/*.spec.ts'], []).length, 3);
  assert.equal(toWorkspaceGlob('libs/state/src/lib/*.spec.ts', 'libs/state/src', ws), 'libs/state/src/lib/*.spec.ts');
  assert.equal(toWorkspaceGlob('lib', 'libs/state/src', ws), 'libs/state/src/lib/**/*.{spec,test}.{ts,tsx}');
  assert.equal(toWorkspaceGlob('lib/a.ts', 'libs/state/src', ws), 'libs/state/src/lib/a.spec.ts');
  assert.equal(_internal.sourceRootOf({ root: 'libs/x' }), 'libs/x/src');
});

test('includeFor: selected and unknown specs only; null when every test runs', () => {
  const ws = workspace();
  const { includeFor } = _internal;
  const some = {
    mode: 'some',
    selected: ['libs/state/src/lib/a.spec.ts', 'libs/state/src/lib/slow.perf.spec.ts'],
    // d.spec.ts is unknown to scopetest: it runs (fail open).
    known: ['libs/state/src/lib/a.spec.ts', 'libs/state/src/lib/b.spec.ts', 'libs/state/src/lib/slow.perf.spec.ts'],
  };
  assert.deepEqual(includeFor({ workspaceRoot: ws, project, targetOptions: options, selection: some }), [
    path.join(ws, 'libs/state/spec/d.spec.ts'),
    path.join(ws, 'libs/state/src/lib/a.spec.ts'),
  ]);
  assert.equal(includeFor({ workspaceRoot: ws, project, targetOptions: options, selection: { mode: 'all' } }), null);
  // Scope still applies when every test runs (nested projects).
  const scoped = { mode: 'all', scope: { root: 'libs/state', exclude: ['libs/state/spec'] } };
  assert.equal(includeFor({ workspaceRoot: ws, project, targetOptions: options, selection: scoped }).length, 2);
  // Glob syntax the matcher cannot read: run the whole target.
  const logs = [];
  const extglob = { include: ['**/*.@(spec|test).ts'] };
  assert.equal(includeFor({ workspaceRoot: ws, project, targetOptions: extglob, selection: some, log: (m) => logs.push(m) }), null);
  assert.match(logs[0], /not supported/);
});

test('runAngular runs the project target with the include override, or not at all', async () => {
  const ws = workspace();
  const calls = [];
  const runExecutor = async (target, overrides) => {
    calls.push({ target, overrides });
    return (async function* () {
      yield { success: true };
    })();
  };
  const context = {
    projectName: 'state',
    configurationName: 'ci',
    projectsConfigurations: {
      projects: { state: { ...project, targets: { test: { options, configurations: { ci: { coverage: true } } } } } },
    },
  };
  const known = ['libs/state/src/lib/a.spec.ts', 'libs/state/src/lib/b.spec.ts', 'libs/state/spec/d.spec.ts'];

  assert.equal(await runAngular({ workspaceRoot: ws, context, targetName: 'test', selection: { mode: 'some', selected: [], known }, runExecutor }), true);
  assert.equal(calls.length, 0, 'nothing selected: the builder does not start');

  await runAngular({ workspaceRoot: ws, context, targetName: 'test', selection: { mode: 'some', selected: [known[1]], known }, runExecutor });
  assert.deepEqual(calls[0].target, { project: 'state', target: 'test', configuration: 'ci' });
  assert.deepEqual(calls[0].overrides, { watch: false, include: [path.join(ws, known[1])] });

  await runAngular({ workspaceRoot: ws, context, targetName: 'test', selection: { mode: 'all' }, runExecutor });
  assert.deepEqual(calls[1].overrides, { watch: false });

  const failing = async () =>
    (async function* () {
      yield { success: false };
    })();
  assert.equal(await runAngular({ workspaceRoot: ws, context, targetName: 'test', selection: { mode: 'all' }, runExecutor: failing }), false);
  assert.equal(await runAngular({ workspaceRoot: ws, context, targetName: 'nope', selection: { mode: 'all' }, runExecutor }), false);
});
