'use strict';

const { spawn } = require('node:child_process');
const path = require('node:path');
const { needsFilter } = require('../select');

function resolveFrom(request, dirs) {
  return require.resolve(request, { paths: dirs });
}

/**
 * Run Jest for one project with scopetest's selection applied through
 * Jest's documented `--filter` hook.
 */
function runJest({ workspaceRoot, projectRoot, config, args = [], filters = [], filterFile, selection }) {
  const cwd = path.resolve(workspaceRoot, projectRoot);
  const dirs = [cwd, workspaceRoot];
  const jestBin = resolveFrom('jest/bin/jest', dirs);
  const jestMajor = Number(require(resolveFrom('jest/package.json', dirs)).version.split('.')[0]);

  const jestArgs = [jestBin, '--passWithNoTests'];
  if (config) jestArgs.push('--config', config);
  if (needsFilter(selection)) {
    jestArgs.push(`--filter=${require.resolve('./jest-filter.js')}`);
  }
  // Path filters from the project's test script, as Jest's own positional patterns.
  jestArgs.push(...args, ...filters);

  return new Promise((resolve) => {
    const child = spawn(process.execPath, jestArgs, {
      cwd,
      // SCOPETEST_NX_QUIET is for this package's own tests.
      stdio: process.env.SCOPETEST_NX_QUIET ? 'ignore' : 'inherit',
      env: {
        ...process.env,
        SCOPETEST_NX_FILTER: filterFile,
        SCOPETEST_NX_JEST_MAJOR: String(jestMajor),
        // Same override @nx/jest/plugin uses so TypeScript jest configs load as CommonJS.
        TS_NODE_COMPILER_OPTIONS:
          process.env.TS_NODE_COMPILER_OPTIONS ||
          JSON.stringify({ moduleResolution: 'node10', module: 'commonjs', customConditions: null }),
      },
    });
    child.on('error', (err) => {
      process.stderr.write(`scopetest: failed to start jest: ${err.message}\n`);
      resolve(false);
    });
    child.on('exit', (code) => resolve(code === 0));
  });
}

module.exports = { runJest };
