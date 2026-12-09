'use strict';

// Runs real Jest and Vitest on small fixtures. Needs the runner environment:
//   npm ci --prefix test/runner-env
// and is skipped without it.

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { test } = require('node:test');

const executor = require('../src/executors/test/executor');
const jestFilter = require('../src/runners/jest-filter');
const { writeFilterFile } = require('../src/select');
const { fakeScopetest, git, write } = require('./helpers');

const ENV_DIR = path.join(__dirname, 'runner-env');
const HAS_RUNNERS = fs.existsSync(path.join(ENV_DIR, 'node_modules', 'jest')) &&
  fs.existsSync(path.join(ENV_DIR, 'node_modules', 'vitest'));
const skip = HAS_RUNNERS ? false : 'run `npm ci --prefix test/runner-env` first';

// Keep runner output out of the node:test report stream.
process.env.SCOPETEST_NX_QUIET = '1';

/**
 * Fixture workspace inside runner-env (so Jest and Vitest resolve) with:
 *   a: selected, passes   b: known but not selected, fails   c: unknown to scopetest, passes
 * Each test that runs writes a marker file.
 */
function fixture(runner) {
  const root = fs.mkdtempSync(path.join(ENV_DIR, '.tmp-'));
  const ext = runner === 'jest' ? 'js' : 'mjs';
  const head = runner === 'jest' ? '' : "import { test } from 'vitest';\nimport fs from 'node:fs';\n";
  const fsReq = runner === 'jest' ? "const fs = require('node:fs');\n" : '';
  for (const [name, ok] of [['a', true], ['b', false], ['c', true]]) {
    write(
      root,
      `proj/${name}.test.${ext}`,
      `${head}${fsReq}test('${name}', () => {\n` +
        `  fs.writeFileSync(${JSON.stringify(path.join(root, `ran-${name}`))}, '');\n` +
        (ok ? '' : "  throw new Error('b should not run');\n") +
        '});\n',
    );
  }
  write(root, 'proj/project.json', '{}');
  if (runner === 'jest') write(root, 'proj/jest.config.js', "module.exports = { testEnvironment: 'node' };\n");
  else write(root, 'proj/vitest.config.mjs', "export default { test: { include: ['**/*.test.mjs'] } };\n");
  const ran = () => ['a', 'b', 'c'].filter((n) => fs.existsSync(path.join(root, `ran-${n}`)));
  const reset = () => ['a', 'b', 'c'].forEach((n) => fs.rmSync(path.join(root, `ran-${n}`), { force: true }));
  return { root, ext, ran, reset, cleanup: () => fs.rmSync(root, { recursive: true, force: true }) };
}

// Mute the plugin's own stderr logs. Never touch stdout: node:test reports
// results through it while later tests are running.
const quiet = async (fn) => {
  const err = process.stderr.write;
  process.stderr.write = () => true;
  try {
    return await fn();
  } finally {
    process.stderr.write = err;
  }
};

function context(root) {
  return {
    root,
    projectName: 'proj',
    projectsConfigurations: { projects: { proj: { root: 'proj' } } },
  };
}

for (const runner of ['jest', 'vitest']) {
  test(`${runner}: runs selected and unknown files only, all files when selection is "all"`, { skip }, async () => {
    const fx = fixture(runner);
    try {
      const { runJest } = require('../src/runners/jest');
      const { runVitest } = require('../src/runners/vitest');
      const run = runner === 'jest' ? runJest : runVitest;
      const config = runner === 'jest' ? 'jest.config.js' : 'vitest.config.mjs';
      const some = {
        mode: 'some',
        base: 'main',
        selected: [`proj/a.test.${fx.ext}`],
        known: [`proj/a.test.${fx.ext}`, `proj/b.test.${fx.ext}`],
      };
      const filterFile = writeFilterFile(fx.root, some);
      const okSome = await quiet(() =>
        run({ workspaceRoot: fx.root, projectRoot: 'proj', config, filterFile, selection: some }),
      );
      assert.deepEqual(fx.ran(), ['a', 'c']);
      assert.equal(okSome, true);

      fx.reset();
      const all = { mode: 'all', reason: 'test' };
      const okAll = await quiet(() =>
        run({ workspaceRoot: fx.root, projectRoot: 'proj', config, filterFile, selection: all }),
      );
      assert.deepEqual(fx.ran(), ['a', 'b', 'c']);
      assert.equal(okAll, false, 'b fails, so the full run fails');

      fx.reset();
      const none = { mode: 'some', base: 'main', selected: [], known: some.known.concat(`proj/c.test.${fx.ext}`) };
      const okNone = await quiet(() =>
        run({
          workspaceRoot: fx.root,
          projectRoot: 'proj',
          config,
          filterFile: writeFilterFile(fx.root, none),
          selection: none,
        }),
      );
      assert.deepEqual(fx.ran(), []);
      assert.equal(okNone, true, 'an empty selection passes');
    } finally {
      fx.cleanup();
    }
  });

  test(`${runner}: executor end to end with git and a scopetest CLI`, { skip }, async () => {
    const fx = fixture(runner);
    try {
      git(fx.root, 'init', '-q', '-b', 'main');
      git(fx.root, 'add', '.');
      git(fx.root, '-c', 'user.name=t', '-c', 'user.email=t@t', 'commit', '-q', '-m', 'init');
      git(fx.root, 'checkout', '-q', '-b', 'feature');
      const fake = fakeScopetest(fx.root, {
        tests: [`proj/a.test.${fx.ext}`],
        known: [`proj/a.test.${fx.ext}`, `proj/b.test.${fx.ext}`],
      });
      const saved = { ...process.env };
      process.env.SCOPETEST_BIN = fake.bin;
      delete process.env.SCOPETEST_BASE;
      delete process.env.NX_BASE;
      delete process.env.GITHUB_BASE_REF;
      try {
        const config = runner === 'jest' ? 'jest.config.js' : 'vitest.config.mjs';
        const result = await quiet(() => executor({ runner, config }, context(fx.root)));
        assert.deepEqual(result, { success: true });
        assert.deepEqual(fx.ran(), ['a', 'c']);
        assert.ok(fake.calls()[0].startsWith('affected --base main'));
        const leftovers = fs.readdirSync(path.join(fx.root, '.scopetest', 'nx'));
        assert.ok(!leftovers.some((f) => f.startsWith('filter-')), 'filter file is removed');
      } finally {
        process.env = saved;
      }
    } finally {
      fx.cleanup();
    }
  });
}

test('jest filter: return shape follows the Jest major version', async () => {
  const fx = { root: fs.mkdtempSync(path.join(require('node:os').tmpdir(), 'stnx-')) };
  const file = writeFilterFile(fx.root, { mode: 'some', selected: ['a.js'], known: ['a.js', 'b.js'] });
  const paths = ['a.js', 'b.js', 'c.js'].map((f) => path.join(fx.root, f));
  const saved = { ...process.env };
  process.env.SCOPETEST_NX_FILTER = file;
  try {
    process.env.SCOPETEST_NX_JEST_MAJOR = '30';
    const v30 = await quiet(() => jestFilter(paths));
    assert.deepEqual(v30, { filtered: [paths[0], paths[2]] });
    process.env.SCOPETEST_NX_JEST_MAJOR = '29';
    const v29 = await quiet(() => jestFilter(paths));
    assert.deepEqual(v29, { filtered: [{ test: paths[0] }, { test: paths[2] }] });
  } finally {
    process.env = saved;
    fs.rmSync(fx.root, { recursive: true, force: true });
  }
});
