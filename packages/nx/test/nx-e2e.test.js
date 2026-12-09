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

test('nx: nested projects sharing a parent jest config each run only their own tests', { skip, timeout: 300000 }, () => {
  const root = makeWorkspace();
  try {
    const dir = path.join(root, 'ran');
    const markerTest = (name, importPath) =>
      `const fs = require('node:fs');\nconst m = require(${JSON.stringify(importPath)});\n` +
      `test('${name}', () => { fs.mkdirSync(${JSON.stringify(dir)}, { recursive: true }); fs.writeFileSync(${JSON.stringify(path.join(dir, name))}, ''); expect(m.v).toBe(1); });\n`;
    const files = {
      // c: one jest config at the parent, two nested projects without one
      'libs/c/project.json': JSON.stringify({ name: 'c' }),
      'libs/c/jest.config.js': "module.exports = { testEnvironment: 'node' };\n",
      'libs/c/src/own.js': 'module.exports = { v: 1 };\n',
      'libs/c/src/own.test.js': markerTest('c-own', './own.js'),
      'libs/c/n1/project.json': JSON.stringify({ name: 'c-n1' }),
      'libs/c/n1/src/n1.js': 'module.exports = { v: 1 };\n',
      'libs/c/n1/src/n1.test.js': markerTest('c-n1', './n1.js'),
      'libs/c/n2/project.json': JSON.stringify({ name: 'c-n2' }),
      'libs/c/n2/src/n2.js': 'module.exports = { v: 1 };\n',
      'libs/c/n2/src/n2.test.js': markerTest('c-n2', './n2.js'),
    };
    for (const [rel, content] of Object.entries(files)) write(root, rel, content);
    git(root, 'add', '.');
    git(root, '-c', 'user.name=t', '-c', 'user.email=t@t', 'commit', '-q', '-m', 'nested');
    git(root, 'branch', '-f', 'main', 'HEAD');

    const show = (name) =>
      JSON.parse(nx(root, 'show', 'project', name, '--json').out.trim().split('\n').find((l) => l.startsWith('{')));
    const n1 = show('c-n1').targets['test-affected'];
    assert.equal(n1.options.config, '../jest.config.js');
    assert.ok(n1.inputs.includes('{workspaceRoot}/libs/c/jest.config.js'), JSON.stringify(n1.inputs));

    // A change in n1 makes only c-n1 affected, and only its test runs.
    fs.appendFileSync(path.join(root, 'libs/c/n1/src/n1.js'), '// edit\n');
    let r = nx(root, 'affected', '-t', 'test-affected', '--outputStyle=static');
    assert.equal(r.code, 0, r.out);
    assert.deepEqual(ran(root), ['c-n1'], r.out);

    // Running everything: each project runs exactly its own tests, none twice.
    r = nx(root, 'run-many', '-t', 'test-affected', '-p', 'c', 'c-n1', 'c-n2', '--outputStyle=static', '--skip-nx-cache');
    assert.equal(r.code, 0, r.out);
    fs.rmSync(dir, { recursive: true, force: true });
    const env = { ...process.env, SCOPETEST_RUN_ALL: '1' };
    const all = spawnSync(NX_BIN, ['run-many', '-t', 'test-affected', '-p', 'c', 'c-n1', 'c-n2', '--outputStyle=static', '--skip-nx-cache'],
      { cwd: root, env: { ...env, SCOPETEST_BIN, NX_DAEMON: 'false', NX_NO_CLOUD: 'true', NX_TUI: 'false' }, encoding: 'utf8' });
    assert.equal(all.status, 0, all.stdout + all.stderr);
    assert.deepEqual(ran(root), ['c-n1', 'c-n2', 'c-own'], all.stdout + all.stderr);
    assert.equal((all.stderr + all.stdout).match(/scopetest: running 1 of 3 test files/g)?.length, 3, all.stdout + all.stderr);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test('nx: projects sharing the root package.json jest config through @nx/jest:jest targets', { skip, timeout: 300000 }, () => {
  const root = makeWorkspace();
  try {
    const dir = path.join(root, 'ran');
    const markerTest = (name) =>
      `const fs = require('node:fs');\nconst m = require('./m.js');\n` +
      `test('${name}', () => { fs.mkdirSync(${JSON.stringify(dir)}, { recursive: true }); fs.writeFileSync(${JSON.stringify(path.join(dir, name))}, ''); expect(m.v).toBe(1); });\n`;
    const target = { test: { executor: '@nx/jest:jest', options: { jestConfig: 'package.json' } } };
    const files = {
      'package.json': JSON.stringify({ name: 'fixture', private: true, jest: { testEnvironment: 'node', testMatch: ['**/projects/**/*.spec.js'] } }),
      'projects/p1/project.json': JSON.stringify({ name: 'p1', targets: target }),
      'projects/p1/m.js': 'module.exports = { v: 1 };\n',
      'projects/p1/m.spec.js': markerTest('p1'),
      'projects/p2/project.json': JSON.stringify({ name: 'p2', targets: target }),
      'projects/p2/m.js': 'module.exports = { v: 1 };\n',
      'projects/p2/m.spec.js': markerTest('p2'),
    };
    for (const [rel, content] of Object.entries(files)) write(root, rel, content);
    git(root, 'add', '.');
    git(root, '-c', 'user.name=t', '-c', 'user.email=t@t', 'commit', '-q', '-m', 'projects');
    git(root, 'branch', '-f', 'main', 'HEAD');

    const p1 = JSON.parse(nx(root, 'show', 'project', 'p1', '--json').out.trim().split('\n').find((l) => l.startsWith('{')));
    assert.deepEqual(p1.targets['test-affected'].options, { runner: 'jest', config: '../../package.json' });

    fs.appendFileSync(path.join(root, 'projects/p2/m.js'), '// edit\n');
    const r = nx(root, 'run-many', '-t', 'test-affected', '-p', 'p1', 'p2', '--outputStyle=static');
    assert.equal(r.code, 0, r.out);
    assert.deepEqual(ran(root), ['p2'], r.out);
    assert.match(r.out, /scopetest: running 1 of 2 test files/);
    assert.match(r.out, /scopetest: running 0 of 2 test files/);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test('nx: a package whose test script is `vitest run src` with no config file', { skip, timeout: 300000 }, () => {
  const root = makeWorkspace();
  try {
    const dir = path.join(root, 'ran');
    const markerTest = (name, rel) =>
      "import { test, expect } from 'vitest';\nimport fs from 'node:fs';\n" +
      `import { v } from '${rel}';\n` +
      `test('${name}', () => { fs.mkdirSync(${JSON.stringify(dir)}, { recursive: true }); fs.writeFileSync(${JSON.stringify(path.join(dir, name))}, ''); expect(v).toBe(1); });\n`;
    const files = {
      'libs/d/project.json': JSON.stringify({ name: 'd' }),
      'libs/d/package.json': JSON.stringify({ name: 'd', type: 'module', scripts: { test: 'vitest run src' } }),
      'libs/d/src/v.js': 'export const v = 1;\n',
      'libs/d/src/v.test.js': markerTest('d-src', './v.js'),
      // Outside the script's filter: the plain script never runs it.
      'libs/d/other/v.test.js': markerTest('d-other', '../src/v.js'),
    };
    for (const [rel, content] of Object.entries(files)) write(root, rel, content);
    git(root, 'add', '.');
    git(root, '-c', 'user.name=t', '-c', 'user.email=t@t', 'commit', '-q', '-m', 'd');
    git(root, 'branch', '-f', 'main', 'HEAD');

    const d = JSON.parse(nx(root, 'show', 'project', 'd', '--json').out.trim().split('\n').find((l) => l.startsWith('{')));
    assert.deepEqual(d.targets['test-affected'].options, { runner: 'vitest', filters: ['src'] });

    fs.appendFileSync(path.join(root, 'libs/d/src/v.js'), '// edit\n');
    const r = nx(root, 'run', 'd:test-affected', '--outputStyle=static');
    assert.equal(r.code, 0, r.out);
    assert.deepEqual(ran(root), ['d-src'], r.out);
    assert.match(r.out, /scopetest: running 1 of 1 test files/);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});
