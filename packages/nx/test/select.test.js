'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { test } = require('node:test');

const {
  computeSelection,
  detectBase,
  forProject,
  makeKeep,
  selectionHash,
  _internal: { underRoot, readPluginOptions },
} = require('../src/select');
const { git, gitRepo, fakeScopetest, tempDir, write } = require('./helpers');

const clean = (extra = {}) => ({ PATH: process.env.PATH, ...extra });

test('detectBase: explicit env vars win, in order', () => {
  const ws = gitRepo();
  git(ws, 'checkout', '-q', '-b', 'feature');
  assert.deepEqual(detectBase(ws, clean({ SCOPETEST_BASE: 'a', NX_BASE: 'b' })), { base: 'a' });
  assert.deepEqual(detectBase(ws, clean({ NX_BASE: 'b', GITHUB_BASE_REF: 'c' })), { base: 'b' });
  assert.deepEqual(detectBase(ws, clean({ GITHUB_BASE_REF: 'c' })), { base: 'origin/c' });
});

test('detectBase: feature branch compares with nx.json defaultBase', () => {
  const ws = gitRepo({ 'nx.json': JSON.stringify({ defaultBase: 'main' }) });
  git(ws, 'checkout', '-q', '-b', 'feature');
  assert.deepEqual(detectBase(ws, clean()), { base: 'main' });
});

test('detectBase: runs everything on the default branch and when disabled', () => {
  const ws = gitRepo();
  assert.match(detectBase(ws, clean()).runAll, /default branch/);
  git(ws, 'checkout', '-q', '-b', 'feature');
  assert.ok(detectBase(ws, clean({ SCOPETEST: 'off', SCOPETEST_BASE: 'main' })).runAll);
  assert.ok(detectBase(ws, clean({ SCOPETEST_RUN_ALL: 'true' })).runAll);
});

test('detectBase: missing base branch runs everything', () => {
  const ws = gitRepo({ 'nx.json': JSON.stringify({ defaultBase: 'develop' }) });
  git(ws, 'checkout', '-q', '-b', 'feature');
  assert.match(detectBase(ws, clean()).runAll, /develop not found/);
});

test('underRoot and forProject keep only files inside the project root', () => {
  assert.ok(underRoot('libs/a/x.spec.ts', 'libs/a'));
  assert.ok(underRoot('libs/a/x.spec.ts', 'libs/a/'));
  assert.ok(!underRoot('libs/ab/x.spec.ts', 'libs/a'));
  assert.ok(underRoot('anything.spec.ts', '.'));

  const sel = {
    mode: 'some',
    base: 'main',
    selected: ['libs/a/1.spec.ts', 'libs/b/2.spec.ts'],
    known: ['libs/a/1.spec.ts', 'libs/a/3.spec.ts', 'libs/b/2.spec.ts'],
  };
  assert.deepEqual(forProject(sel, 'libs/a'), {
    mode: 'some',
    base: 'main',
    selected: ['libs/a/1.spec.ts'],
    known: ['libs/a/1.spec.ts', 'libs/a/3.spec.ts'],
  });
  const all = { mode: 'all', reason: 'x' };
  assert.equal(forProject(all, 'libs/a'), all);
});

test('makeKeep: keeps selected and unknown files, drops known unselected ones', () => {
  const ws = '/ws';
  const keep = makeKeep(
    { mode: 'some', selected: ['a/1.spec.ts'], known: ['a/1.spec.ts', 'a/2.spec.ts'] },
    ws,
  );
  assert.ok(keep('/ws/a/1.spec.ts'));
  assert.ok(!keep('/ws/a/2.spec.ts'));
  assert.ok(keep('/ws/a/3.test-d.ts'), 'files scopetest does not know about always run');
  assert.ok(makeKeep({ mode: 'all' }, ws)('/ws/a/2.spec.ts'));
});

test('selectionHash is stable, depends on the selection, and marks run-all', () => {
  const a = { mode: 'some', selected: ['x', 'y'], known: [] };
  assert.equal(selectionHash(a), selectionHash({ ...a, known: ['z'] }));
  assert.notEqual(selectionHash(a), selectionHash({ ...a, selected: ['x'] }));
  assert.equal(selectionHash({ mode: 'all', reason: 'r' }), 'scopetest:all');
});

test('computeSelection: calls scopetest once per state and memoizes', () => {
  const ws = gitRepo();
  const fake = fakeScopetest(tempDir(), {
    tests: ['libs/a/1.spec.ts'],
    known: ['libs/a/1.spec.ts', 'libs/a/2.spec.ts'],
  });
  const env = clean({ SCOPETEST_BIN: fake.bin, SCOPETEST_BASE: 'main' });

  const first = computeSelection(ws, { env });
  assert.deepEqual(first, {
    mode: 'some',
    base: 'main',
    selected: ['libs/a/1.spec.ts'],
    known: ['libs/a/1.spec.ts', 'libs/a/2.spec.ts'],
  });
  assert.deepEqual(computeSelection(ws, { env }), first);
  assert.equal(fake.calls().length, 2, 'affected + graph, then served from the memo');

  // An uncommitted edit changes the state, so scopetest runs again.
  write(ws, 'README.md', 'changed\n');
  computeSelection(ws, { env });
  assert.equal(fake.calls().length, 4);

  // The memo lives under .scopetest, which ignores itself.
  assert.equal(fs.readFileSync(path.join(ws, '.scopetest', '.gitignore'), 'utf8').includes('*'), true);
  assert.equal(git(ws, 'status', '--porcelain', '--', '.scopetest'), '');
});

test('computeSelection: fails open when scopetest fails', () => {
  const ws = gitRepo();
  const fake = fakeScopetest(tempDir(), { fail: true });
  const logs = [];
  const sel = computeSelection(ws, {
    env: clean({ SCOPETEST_BIN: fake.bin, SCOPETEST_BASE: 'main' }),
    log: (m) => logs.push(m),
  });
  assert.equal(sel.mode, 'all');
  assert.match(sel.reason, /boom/);
  assert.match(logs[0], /running all tests/);
});

test('computeSelection: alwaysRun globs from nx.json force known tests in', () => {
  const ws = gitRepo({
    'nx.json': JSON.stringify({
      plugins: [{ plugin: '@scopetest/nx', options: { alwaysRun: ['**/spec/types/**'] } }],
    }),
  });
  assert.deepEqual(readPluginOptions(ws), { alwaysRun: ['**/spec/types/**'] });
  const fake = fakeScopetest(tempDir(), {
    tests: [],
    known: ['m/spec/a.spec.ts', 'm/spec/types/t.spec.ts'],
  });
  const sel = computeSelection(ws, { env: clean({ SCOPETEST_BIN: fake.bin, SCOPETEST_BASE: 'main' }) });
  assert.deepEqual(sel.selected, ['m/spec/types/t.spec.ts']);
});

test('computeSelection: default branch never calls scopetest', () => {
  const ws = gitRepo();
  const fake = fakeScopetest(tempDir(), { tests: [] });
  const sel = computeSelection(ws, { env: clean({ SCOPETEST_BIN: fake.bin }) });
  assert.equal(sel.mode, 'all');
  assert.equal(fake.calls().length, 0);
});
