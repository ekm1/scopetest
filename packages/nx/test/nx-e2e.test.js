'use strict';

// End to end: real Nx + real scopetest binary + real Jest and Vitest on a
// fixture workspace. Needs `npm ci --prefix test/runner-env` and a built
// scopetest (`cargo build --release` at the repository root); skipped otherwise.

const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');
const { test } = require('node:test');

const { git, write } = require('./helpers');

const ENV_DIR = path.join(__dirname, 'runner-env');
const NX_BIN = path.join(ENV_DIR, 'node_modules', '.bin', 'nx');
const REPO_ROOT = path.resolve(__dirname, '..', '..', '..');
const SCOPETEST_BIN =
  process.env.SCOPETEST_BIN ||
  ['release', 'debug']
    .map((p) => path.join(REPO_ROOT, 'target', p, 'scopetest'))
    .find((p) => fs.existsSync(p));
const skip =
  !fs.existsSync(NX_BIN) ? 'run `npm ci --prefix test/runner-env` first'
  : !SCOPETEST_BIN ? 'build scopetest first (cargo build --release)'
  : false;

function makeWorkspace() {
  const root = fs.mkdtempSync(path.join(ENV_DIR, '.tmp-nx-'));
  const files = {
    'package.json': JSON.stringify({ name: 'fixture', private: true }),
    'nx.json': JSON.stringify({ defaultBase: 'main', plugins: ['@scopetest/nx'] }),
    '.gitignore': 'node_modules\n.nx\nran\n',
    // shared: a barrel over two modules
    'libs/shared/project.json': JSON.stringify({ name: 'shared' }),
    'libs/shared/src/one.js': 'export const one = () => 1;\n',
    'libs/shared/src/two.js': 'export const two = () => 2;\n',
    'libs/shared/src/index.js': "export { one } from './one.js';\nexport { two } from './two.js';\n",
    // a: Vitest, each test uses one export of the barrel
    'libs/a/project.json': JSON.stringify({ name: 'a' }),
    'libs/a/vitest.config.mjs': "export default { test: { include: ['**/*.test.js'] } };\n",
    // b: Jest, self-contained
    'libs/b/project.json': JSON.stringify({ name: 'b' }),
    'libs/b/jest.config.js': "module.exports = { testEnvironment: 'node' };\n",
    'libs/b/src/x.js': 'module.exports = { x: () => 1 };\n',
  };
  const marker = (name) => JSON.stringify(path.join(root, 'ran', name));
  files['libs/a/one.test.js'] =
    "import { test, expect } from 'vitest';\nimport fs from 'node:fs';\nimport { one } from '../shared/src/index.js';\n" +
    `test('one', () => { fs.mkdirSync(${JSON.stringify(path.join(root, 'ran'))}, { recursive: true }); fs.writeFileSync(${marker('a-one')}, ''); expect(one()).toBe(1); });\n`;
  files['libs/a/two.test.js'] =
    "import { test, expect } from 'vitest';\nimport fs from 'node:fs';\nimport { two } from '../shared/src/index.js';\n" +
    `test('two', () => { fs.mkdirSync(${JSON.stringify(path.join(root, 'ran'))}, { recursive: true }); fs.writeFileSync(${marker('a-two')}, ''); expect(two()).toBe(2); });\n`;
  files['libs/b/x.test.js'] =
    "const fs = require('node:fs');\nconst { x } = require('./src/x.js');\n" +
    `test('x', () => { fs.mkdirSync(${JSON.stringify(path.join(root, 'ran'))}, { recursive: true }); fs.writeFileSync(${marker('b-x')}, ''); expect(x()).toBe(1); });\n`;
  for (const [rel, content] of Object.entries(files)) write(root, rel, content);

  fs.mkdirSync(path.join(root, 'node_modules', '@scopetest'), { recursive: true });
  fs.symlinkSync(path.resolve(__dirname, '..'), path.join(root, 'node_modules', '@scopetest', 'nx'));

  git(root, 'init', '-q', '-b', 'main');
  git(root, 'add', '.');
  git(root, '-c', 'user.name=t', '-c', 'user.email=t@t', 'commit', '-q', '-m', 'init');
  git(root, 'checkout', '-q', '-b', 'feature');
  return root;
}

function nx(root, ...args) {
  const env = { ...process.env, SCOPETEST_BIN, NX_DAEMON: 'false', NX_NO_CLOUD: 'true', NX_TUI: 'false' };
  for (const k of ['SCOPETEST_BASE', 'NX_BASE', 'GITHUB_BASE_REF', 'SCOPETEST_NX_QUIET']) delete env[k];
  const r = spawnSync(NX_BIN, args, { cwd: root, env, encoding: 'utf8' });
  return { code: r.status, out: `${r.stdout}\n${r.stderr}` };
}

function ran(root) {
  const dir = path.join(root, 'ran');
  const names = fs.existsSync(dir) ? fs.readdirSync(dir).sort() : [];
  fs.rmSync(dir, { recursive: true, force: true });
  return names;
}

test('nx: plugin infers targets, adds dependencies, selects, caches by selection', { skip, timeout: 300000 }, () => {
  const root = makeWorkspace();
  try {
    // Targets are inferred for both runners.
    const a = JSON.parse(nx(root, 'show', 'project', 'a', '--json').out.trim().split('\n').find((l) => l.startsWith('{')));
    assert.equal(a.targets['test-affected'].options.runner, 'vitest');
    const b = JSON.parse(nx(root, 'show', 'project', 'b', '--json').out.trim().split('\n').find((l) => l.startsWith('{')));
    assert.equal(b.targets['test-affected'].options.runner, 'jest');

    // createDependencies adds a -> shared from scopetest's graph.
    const graphFile = path.join(root, 'graph.json');
    nx(root, 'graph', `--file=${graphFile}`);
    const deps = JSON.parse(fs.readFileSync(graphFile, 'utf8')).graph.dependencies;
    assert.ok(deps.a.some((d) => d.target === 'shared'), JSON.stringify(deps.a));

    // Edit one module behind the barrel: only the test using it runs.
    fs.appendFileSync(path.join(root, 'libs/shared/src/one.js'), 'export const extra = 1;\n');
    let r = nx(root, 'run-many', '-t', 'test-affected', '--outputStyle=static');
    assert.equal(r.code, 0, r.out);
    assert.deepEqual(ran(root), ['a-one'], r.out);
    assert.match(r.out, /scopetest: running 1 of 2 test files/);
    assert.match(r.out, /scopetest: running 0 of 1 test files/);

    // Same state again: both tasks come from the Nx cache.
    r = nx(root, 'run-many', '-t', 'test-affected', '--outputStyle=static');
    assert.equal(r.code, 0, r.out);
    assert.deepEqual(ran(root), [], r.out);
    assert.match(r.out, /local cache|existing outputs match the cache/i);

    // Different selection: the runtime input changes, so the cache misses.
    fs.appendFileSync(path.join(root, 'libs/shared/src/two.js'), 'export const extra2 = 2;\n');
    r = nx(root, 'run-many', '-t', 'test-affected', '--outputStyle=static');
    assert.equal(r.code, 0, r.out);
    assert.deepEqual(ran(root), ['a-one', 'a-two'], r.out);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test('nx: same files, different base never reuses a cached empty run', { skip, timeout: 300000 }, () => {
  const root = makeWorkspace();
  try {
    const originalMain = git(root, 'rev-parse', 'main');
    fs.appendFileSync(path.join(root, 'libs/shared/src/one.js'), 'export const extra = 1;\n');
    git(root, 'add', '.');
    git(root, '-c', 'user.name=t', '-c', 'user.email=t@t', 'commit', '-q', '-m', 'edit one');

    // main already contains the edit: nothing to test, and Nx caches that run.
    git(root, 'branch', '-f', 'main', 'HEAD');
    let r = nx(root, 'run-many', '-t', 'test-affected', '--outputStyle=static');
    assert.equal(r.code, 0, r.out);
    assert.deepEqual(ran(root), [], r.out);

    // Same files, but main no longer has the edit: the test must run, not be
    // replayed from the cached empty run.
    git(root, 'branch', '-f', 'main', originalMain);
    r = nx(root, 'run-many', '-t', 'test-affected', '--outputStyle=static');
    assert.equal(r.code, 0, r.out);
    assert.deepEqual(ran(root), ['a-one'], r.out);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});
