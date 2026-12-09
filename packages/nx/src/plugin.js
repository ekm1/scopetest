'use strict';

// Nx inferred-task plugin: adds a `test-affected` target to every project that
// has a Jest or Vitest config. The target runs only the test files scopetest
// selects for the current change.
//
// Shape follows Nx 23+ (`createNodes` with the v2 signature; `createNodesV2`
// kept as an alias, as @nx/jest does).

const fs = require('node:fs');
const path = require('node:path');

const CONFIG_GLOB = '**/{jest,vitest,vite}.config.{js,cjs,mjs,ts,cts,mts}';
const RUNTIME_SCRIPT = 'node_modules/@scopetest/nx/bin/scopetest-nx.js';

function runnerFor(configFile) {
  return path.basename(configFile).startsWith('jest.') ? 'jest' : 'vitest';
}

// When one directory has several configs, Vitest reads vitest.config before
// vite.config; Vitest is preferred over Jest.
const PRIORITY = { vitest: 3, vite: 2, jest: 1 };
function priority(configFile) {
  return PRIORITY[path.basename(configFile).split('.')[0]] || 0;
}

/** A vite.config only counts when it configures Vitest (a `test` block). */
function configuresTests(workspaceRoot, configFile) {
  if (!path.basename(configFile).startsWith('vite.')) return true;
  try {
    return /\btest\s*:/.test(fs.readFileSync(path.join(workspaceRoot, configFile), 'utf8'));
  } catch {
    return false;
  }
}

function isProjectRoot(workspaceRoot, projectRoot) {
  try {
    const siblings = fs.readdirSync(path.join(workspaceRoot, projectRoot));
    return siblings.includes('project.json') || siblings.includes('package.json');
  } catch {
    return false;
  }
}

function rootDependencies(workspaceRoot) {
  try {
    const pkg = JSON.parse(fs.readFileSync(path.join(workspaceRoot, 'package.json'), 'utf8'));
    return { ...pkg.dependencies, ...pkg.devDependencies };
  } catch {
    return {};
  }
}

const SKIP_DIRS = new Set(['node_modules', 'dist', 'build', 'coverage', 'out', 'tmp']);
const MAX_NESTED_DEPTH = 8;

/**
 * Projects (directories with a project.json) nested under `root` that have no
 * test config of their own. They run their tests through the parent's config,
 * as `@nx/jest:jest` targets with a shared `jestConfig` do. Stops at nested
 * roots that have their own config: those get their own target.
 */
function nestedProjects(workspaceRoot, root, ownRoots) {
  const found = [];
  const walk = (dir, depth) => {
    if (depth > MAX_NESTED_DEPTH) return;
    let entries;
    try {
      entries = fs.readdirSync(path.join(workspaceRoot, dir), { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries) {
      if (!entry.isDirectory() || entry.name.startsWith('.') || SKIP_DIRS.has(entry.name)) continue;
      const child = `${dir}/${entry.name}`;
      if (ownRoots.has(child)) continue;
      if (fs.existsSync(path.join(workspaceRoot, child, 'project.json'))) found.push(child);
      walk(child, depth + 1);
    }
  };
  walk(root, 1);
  return found;
}

function buildTarget(runner, configFile, projectRoot, options, context, deps) {
  const namedInputs = context.nxJsonConfiguration?.namedInputs || {};
  const inputs = 'production' in namedInputs ? ['default', '^production'] : ['default', '^default'];
  const configRoot = path.dirname(configFile).split(path.sep).join('/');
  // A config shared from a parent directory is not among this project's files.
  if (configRoot !== projectRoot) inputs.push(`{workspaceRoot}/${configFile}`);
  if (deps[runner]) inputs.push({ externalDependencies: [runner] });
  inputs.push(
    // What this project would run: different selections never share a cache entry.
    { runtime: `node ${RUNTIME_SCRIPT} hash ${projectRoot}` },
    { env: 'SCOPETEST_BASE' },
    { env: 'SCOPETEST_RUN_ALL' },
  );
  const target = {
    executor: '@scopetest/nx:test',
    options: { runner, config: path.relative(projectRoot, configFile).split(path.sep).join('/') },
    cache: true,
    inputs,
    outputs: [],
    metadata: {
      technologies: [runner],
      description: `Run only the ${runner} tests this change reaches (scopetest)`,
    },
  };
  if (options.dependsOn) target.dependsOn = options.dependsOn;
  return target;
}

async function createNodesInternal(configFiles, options = {}, context) {
  const targetName = options.targetName || 'test-affected';
  const deps = rootDependencies(context.workspaceRoot);
  const byRoot = new Map();
  for (const file of configFiles) {
    const projectRoot = path.dirname(file).split(path.sep).join('/');
    if (projectRoot === '.' && !options.includeWorkspaceRoot) continue;
    if (!isProjectRoot(context.workspaceRoot, projectRoot)) continue;
    if (!configuresTests(context.workspaceRoot, file)) continue;
    const existing = byRoot.get(projectRoot);
    if (!existing || priority(file) > priority(existing)) byRoot.set(projectRoot, file);
  }

  const ownRoots = new Set(byRoot.keys());
  const results = [];
  for (const [projectRoot, file] of byRoot) {
    const runner = runnerFor(file);
    const roots = [projectRoot];
    if (options.nestedProjects !== false && projectRoot !== '.') {
      roots.push(...nestedProjects(context.workspaceRoot, projectRoot, ownRoots));
    }
    const projects = {};
    for (const root of roots) {
      projects[root] = {
        root,
        targets: { [targetName]: buildTarget(runner, file, root, options, context, deps) },
      };
    }
    results.push([file, { projects }]);
  }
  return results;
}

const createNodes = [CONFIG_GLOB, createNodesInternal];

/** Map a workspace-relative file to the project with the deepest matching root. */
function ownerLookup(projects) {
  const roots = Object.entries(projects)
    .map(([name, p]) => [name, (p.root || '').replace(/\/+$/, '')])
    .filter(([, root]) => root !== '' && root !== '.')
    .sort((a, b) => b[1].length - a[1].length);
  return (file) => {
    for (const [name, root] of roots) {
      if (file === root || file.startsWith(`${root}/`)) return name;
    }
    return null;
  };
}

/**
 * Turn scopetest's file graph into Nx project dependencies. Nx plugins can only
 * add edges, so this makes `nx affected` more careful, never less. It covers
 * imports Nx's own analysis misses (for example spec files outside `src`,
 * mocks, `import.meta.glob`, workers and assets).
 */
function dependenciesFromGraph(graph, context) {
  const owner = ownerLookup(context.projects);
  const projectFiles = context.fileMap?.projectFileMap || {};
  const known = new Map(
    Object.entries(projectFiles).map(([name, files]) => [name, new Set(files.map((f) => f.file))]),
  );
  // One dependency per project pair. Prefer a static edge with a sourceFile;
  // when Nx does not track the importing file (for example `.nxignore`
  // excludes spec files), Nx rejects a sourceFile, so add an implicit edge.
  const byPair = new Map();
  for (const edge of graph.edges || []) {
    const source = owner(edge.from);
    const target = owner(edge.to);
    if (!source || !target || source === target) continue;
    const key = `${source}\0${target}`;
    const existing = byPair.get(key);
    if (known.get(source)?.has(edge.from)) {
      if (!existing || existing.type !== 'static') {
        byPair.set(key, { source, target, sourceFile: edge.from, type: 'static' });
      }
    } else if (!existing) {
      byPair.set(key, { source, target, type: 'implicit' });
    }
  }
  return [...byPair.values()];
}

async function createDependencies(options = {}, context) {
  if (options.dependencies === false) return [];
  const { resolveScopetestBin } = require('./select');
  const { execFileSync } = require('node:child_process');
  try {
    const out = execFileSync(resolveScopetestBin(context.workspaceRoot), ['graph', '-f', 'json'], {
      cwd: context.workspaceRoot,
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'pipe'],
      maxBuffer: 512 * 1024 * 1024,
    });
    return dependenciesFromGraph(JSON.parse(out), context);
  } catch (err) {
    // Never break the project graph: without scopetest, Nx keeps its own edges.
    process.stderr.write(`@scopetest/nx: skipped extra dependencies (${String(err.message).split('\n')[0]})\n`);
    return [];
  }
}

module.exports = {
  createNodes,
  createNodesV2: createNodes,
  createDependencies,
  _internal: { buildTarget, nestedProjects, runnerFor, dependenciesFromGraph, ownerLookup, CONFIG_GLOB },
};
