'use strict';

const { spawn } = require('node:child_process');
const path = require('node:path');
const { needsFilter } = require('../select');

/** Run Vitest for one project in a child process (Vitest's API is ESM-only). */
function runVitest({ workspaceRoot, projectRoot, config, options = {}, filters = [], filterFile, selection }) {
  const cwd = path.resolve(workspaceRoot, projectRoot);
  const args = [
    require.resolve('./vitest-runner.mjs'),
    cwd,
    config ? path.resolve(cwd, config) : '',
    needsFilter(selection) ? filterFile : '',
    JSON.stringify(options),
    JSON.stringify(filters),
  ];
  return new Promise((resolve) => {
    const child = spawn(process.execPath, args, {
      cwd,
      // SCOPETEST_NX_QUIET is for this package's own tests.
      stdio: process.env.SCOPETEST_NX_QUIET ? 'ignore' : 'inherit',
      env: process.env,
    });
    child.on('error', (err) => {
      process.stderr.write(`scopetest: failed to start vitest: ${err.message}\n`);
      resolve(false);
    });
    child.on('exit', (code) => resolve(code === 0));
  });
}

module.exports = { runVitest };
