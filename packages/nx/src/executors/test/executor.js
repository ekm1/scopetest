'use strict';

const fs = require('node:fs');
const path = require('node:path');
const { computeSelection, forProject, writeFilterFile } = require('../../select');
const { runJest } = require('../../runners/jest');
const { runVitest } = require('../../runners/vitest');
const { runAngular } = require('../../runners/angular');

const posix = (p) => p.split(path.sep).join('/').replace(/\/+$/, '');

/**
 * Which test files this project owns, when its runner can see others' files:
 * nested projects with their own scopetest target run their own tests, and a
 * config shared from a parent directory finds the parent's tests too.
 */
function testScope(context, projectRoot, config) {
  const root = posix(projectRoot);
  const projects = context.projectsConfigurations.projects;
  const exclude = Object.entries(projects)
    .filter(([name, p]) => name !== context.projectName && p.root)
    .map(([, p]) => p)
    .filter((p) => {
      const r = posix(p.root);
      return r !== root && (root === '.' || root === '' || r.startsWith(`${root}/`));
    })
    .filter((p) => Object.values(p.targets || {}).some((t) => t.executor === '@scopetest/nx:test'))
    .map((p) => posix(p.root));
  const shared = Boolean(config) && path.normalize(config).startsWith('..');
  return exclude.length || shared ? { root, exclude } : undefined;
}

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
    testScope(context, projectRoot, options.config),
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
    const common = {
      workspaceRoot,
      projectRoot,
      config: options.config,
      filters: options.filters || [],
      filterFile,
      selection,
    };
    let success;
    if (options.runner === 'jest') {
      success = await runJest({ ...common, args: options.args || [] });
    } else if (options.runner === 'vitest') {
      success = await runVitest({ ...common, options: options.vitestOptions || {} });
    } else if (options.runner === 'angular') {
      success = await runAngular({ workspaceRoot, context, targetName: options.target || 'test', selection, log });
    } else {
      log(`scopetest: unknown runner "${options.runner}"`);
      success = false;
    }
    return { success };
  } finally {
    fs.rmSync(filterFile, { force: true });
  }
};

module.exports.testScope = testScope;
