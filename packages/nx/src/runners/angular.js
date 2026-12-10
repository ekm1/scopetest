'use strict';

// Angular's unit-test builder (`@nx/angular:unit-test`, `@angular/build:unit-test`)
// compiles the specs with Angular's application builder before Vitest runs
// them, so plain `vitest` cannot run them. Instead, run the project's own
// target through Nx with `include` set to the selected spec files.

const fs = require('node:fs');
const path = require('node:path');
const { makeKeep, needsFilter, _internal } = require('../select');

const { globToRegExp } = _internal;
const posix = (p) => p.split(path.sep).join('/').replace(/\/+$/, '');
const TEST_INFIXES = ['.spec', '.test'];
const SKIP = new Set(['node_modules', '.git']);
// Glob syntax the minimal matcher does not read: run the whole target instead.
const UNSUPPORTED = /[[\]]|[@!+]\(/;

/** The builder's source root: `sourceRoot`, else `<root>/src`. */
function sourceRootOf(project) {
  return posix(project.sourceRoot ?? path.posix.join(project.root || '', 'src'));
}

function isDirectory(file) {
  try {
    return fs.statSync(file).isDirectory();
  } catch {
    return false;
  }
}

/**
 * A builder `include`/`exclude` pattern (relative to the source root, or
 * workspace-relative with the source root as prefix, or absolute) as a
 * workspace-relative glob. Static paths follow the builder: a directory means
 * its spec files, a source file means its spec sibling.
 */
function toWorkspaceGlob(pattern, sourceRoot, workspaceRoot) {
  let p = posix(pattern);
  if (path.isAbsolute(pattern)) {
    p = posix(path.relative(workspaceRoot, pattern));
  } else {
    if (sourceRoot && p.startsWith(`${sourceRoot}/`)) p = p.slice(sourceRoot.length + 1);
    p = path.posix.normalize(sourceRoot ? `${sourceRoot}/${p}` : p);
  }
  if (!/[*?{]/.test(p)) {
    const abs = path.join(workspaceRoot, p);
    if (isDirectory(abs)) return `${p}/**/*.{spec,test}.{ts,tsx}`;
    const ext = path.posix.extname(p);
    const stem = p.slice(0, p.length - ext.length);
    for (const infix of TEST_INFIXES) {
      if (fs.existsSync(path.join(workspaceRoot, `${stem}${infix}${ext}`))) return `${stem}${infix}${ext}`;
    }
  }
  return p;
}

function staticPrefix(glob) {
  const out = [];
  for (const segment of glob.split('/')) {
    if (/[*?{]/.test(segment)) break;
    out.push(segment);
  }
  return out.join('/');
}

/** Workspace-relative files the builder would test, from its include/exclude. */
function candidateSpecs(workspaceRoot, sourceRoot, include, exclude) {
  const includes = include.map((p) => toWorkspaceGlob(p, sourceRoot, workspaceRoot));
  const excludes = exclude.map((p) => globToRegExp(toWorkspaceGlob(p, sourceRoot, workspaceRoot)));
  const found = new Set();
  for (const glob of includes) {
    const re = globToRegExp(glob);
    const prefix = staticPrefix(glob);
    if (prefix === glob) {
      if (fs.existsSync(path.join(workspaceRoot, glob))) found.add(glob);
      continue;
    }
    const walk = (dir) => {
      let entries;
      try {
        entries = fs.readdirSync(path.join(workspaceRoot, dir), { withFileTypes: true });
      } catch {
        return;
      }
      for (const entry of entries) {
        if (SKIP.has(entry.name)) continue;
        const rel = dir ? `${dir}/${entry.name}` : entry.name;
        if (entry.isDirectory()) walk(rel);
        else if (re.test(rel)) found.add(rel);
      }
    };
    walk(prefix);
  }
  return [...found].filter((f) => !excludes.some((re) => re.test(f))).sort();
}

/**
 * The `include` override for the selection, or null to run the target as it
 * is (every test runs, or a pattern this cannot read).
 */
function includeFor({ workspaceRoot, project, targetOptions, selection, log = () => {} }) {
  if (!needsFilter(selection)) return null;
  const include = targetOptions.include?.length ? targetOptions.include : ['**/*.spec.ts'];
  const exclude = targetOptions.exclude || [];
  if ([...include, ...exclude].some((p) => UNSUPPORTED.test(p))) {
    log('scopetest: include/exclude pattern not supported, running every test of the target');
    return null;
  }
  const keep = makeKeep(selection, workspaceRoot);
  return candidateSpecs(workspaceRoot, sourceRootOf(project), include, exclude)
    .filter((f) => keep(path.join(workspaceRoot, f)))
    .map((f) => path.join(workspaceRoot, f));
}

async function runAngular({ workspaceRoot, context, targetName, selection, log = () => {}, runExecutor }) {
  const project = context.projectsConfigurations.projects[context.projectName];
  const target = project.targets?.[targetName];
  if (!target) {
    log(`scopetest: ${context.projectName} has no "${targetName}" target to run`);
    return false;
  }
  const configuration =
    context.configurationName && target.configurations?.[context.configurationName]
      ? context.configurationName
      : undefined;
  const targetOptions = { ...target.options, ...(configuration ? target.configurations[configuration] : {}) };
  const overrides = { watch: false };
  const include = includeFor({ workspaceRoot, project, targetOptions, selection, log });
  if (include) {
    if (include.length === 0) {
      log(`scopetest: no selected spec files in ${context.projectName}`);
      return true;
    }
    overrides.include = include;
  }
  const run =
    runExecutor || require(require.resolve('@nx/devkit', { paths: [workspaceRoot] })).runExecutor;
  let success = true;
  for await (const result of await run(
    { project: context.projectName, target: targetName, configuration },
    overrides,
    context,
  )) {
    success = success && Boolean(result?.success);
  }
  return success;
}

module.exports = { runAngular, _internal: { candidateSpecs, includeFor, toWorkspaceGlob, sourceRootOf } };
