'use strict';

const fs = require('node:fs');
const { computeSelection, forProject, writeFilterFile } = require('../../select');
const { runJest } = require('../../runners/jest');
const { runVitest } = require('../../runners/vitest');

/**
 * `@scopetest/nx:test`: run only the test files of this project that the
 * current change reaches. Falls back to running everything on any doubt.
 */
module.exports = async function scopetestTestExecutor(options, context) {
  const workspaceRoot = context.root;
  const project = context.projectsConfigurations.projects[context.projectName];
  const projectRoot = project.root;
  const log = (msg) => process.stderr.write(`${msg}\n`);

  const selection = forProject(
    computeSelection(workspaceRoot, { base: options.base, log }),
    projectRoot,
  );
  if (selection.mode === 'all') {
    log(`scopetest: running all tests of ${context.projectName} (${selection.reason})`);
  } else {
    log(
      `scopetest: ${selection.selected.length} selected test files in ${context.projectName} ` +
        `(base: ${selection.base})`,
    );
  }

  const filterFile = writeFilterFile(workspaceRoot, selection);
  try {
    const common = { workspaceRoot, projectRoot, config: options.config, filterFile, selection };
    let success;
    if (options.runner === 'jest') {
      success = await runJest({ ...common, args: options.args || [] });
    } else if (options.runner === 'vitest') {
      success = await runVitest({ ...common, options: options.vitestOptions || {} });
    } else {
      log(`scopetest: unknown runner "${options.runner}"`);
      success = false;
    }
    return { success };
  } finally {
    fs.rmSync(filterFile, { force: true });
  }
};
