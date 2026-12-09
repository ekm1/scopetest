'use strict';

// Nx inferred-task plugin: adds a `test-affected` target to every project that
// has a Jest or Vitest config. The target runs only the test files scopetest
// selects for the current change.
//
// Shape follows Nx 23+ (`createNodes` with the v2 signature; `createNodesV2`
// kept as an alias, as @nx/jest does).

const fs = require('node:fs');
const path = require('node:path');

const CONFIG_NAMES = ['jest', 'vitest', 'vite'].flatMap((tool) =>
  ['js', 'cjs', 'mjs', 'ts', 'cts', 'mts'].map((ext) => `${tool}.config.${ext}`),
);
// Flat alternation: Nx's glob matcher does not take nested braces everywhere.
const CONFIG_GLOB = `**/{${['project.json', 'package.json', ...CONFIG_NAMES].join(',')}}`;

const JEST_EXECUTORS = new Set(['@nx/jest:jest', '@nrwl/jest:jest']);
const VITEST_EXECUTORS = new Set(['@nx/vite:test', '@nrwl/vite:test', '@nx/vitest:test']);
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

/**
 * Package-manager workspace globs (package.json `workspaces`, pnpm-workspace.yaml),
 * or null when the repository declares none.
 */
function workspacePackages(workspaceRoot) {
  const patterns = [];
  try {
    const pkg = JSON.parse(fs.readFileSync(path.join(workspaceRoot, 'package.json'), 'utf8'));
    const ws = Array.isArray(pkg.workspaces) ? pkg.workspaces : pkg.workspaces?.packages;
    if (Array.isArray(ws)) patterns.push(...ws);
  } catch {
    // no package.json
  }
  try {
    const yaml = fs.readFileSync(path.join(workspaceRoot, 'pnpm-workspace.yaml'), 'utf8');
    let inPackages = false;
    for (const line of yaml.split(/\r?\n/)) {
      if (/^packages\s*:/.test(line)) inPackages = true;
      else if (/^\S/.test(line)) inPackages = false;
      else if (inPackages) {
        const m = line.match(/^\s*-\s*['"]?([^'"#]+?)['"]?\s*(#.*)?$/);
        if (m) patterns.push(m[1]);
      }
    }
  } catch {
    // not pnpm
  }
  if (!patterns.length) return null;
  const { globToRegExp } = require('./select')._internal;
  const clean = (p) => p.replace(/^\.\//, '').replace(/\/(package\.json)?$/, '');
  const include = patterns.filter((p) => !p.startsWith('!')).map((p) => globToRegExp(clean(p)));
  const exclude = patterns.filter((p) => p.startsWith('!')).map((p) => globToRegExp(clean(p.slice(1))));
  return (dir) => include.some((re) => re.test(dir)) && !exclude.some((re) => re.test(dir));
}

/**
 * A directory is a project when it has a project.json, or a package.json that
 * Nx reads as a project: one inside the package-manager workspaces, when the
 * repository declares any. Otherwise the plugin would add projects of its own.
 */
function isProjectRoot(workspaceRoot, projectRoot, isWorkspacePackage) {
  try {
    const siblings = fs.readdirSync(path.join(workspaceRoot, projectRoot));
    if (siblings.includes('project.json')) return true;
    if (!siblings.includes('package.json')) return false;
    return !isWorkspacePackage || isWorkspacePackage(projectRoot);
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

/**
 * The test config an existing Jest or Vitest target of a project.json uses,
 * for projects whose config is not a file in their own directory: for
 * example `"jestConfig": "package.json"` shared by every project, with a
 * per-project `testMatch`. Options from nx.json targetDefaults apply.
 */
function configFromTargets(workspaceRoot, projectJsonFile, nxJson) {
  let project;
  try {
    project = JSON.parse(fs.readFileSync(path.join(workspaceRoot, projectJsonFile), 'utf8'));
  } catch {
    return null;
  }
  const projectRoot = path.posix.dirname(projectJsonFile.split(path.sep).join('/'));
  const defaults = nxJson?.targetDefaults || {};
  const names = Object.keys(project.targets || {}).sort((a, b) => (b === 'test') - (a === 'test'));
  for (const name of names) {
    const target = project.targets[name] || {};
    const executor = target.executor || defaults[name]?.executor;
    const jest = JEST_EXECUTORS.has(executor);
    if (!jest && !VITEST_EXECUTORS.has(executor)) continue;
    const options = { ...defaults[executor]?.options, ...defaults[name]?.options, ...target.options };
    const raw = jest ? options.jestConfig : options.configFile;
    if (typeof raw !== 'string' || !raw) continue;
    const configFile = path.posix.normalize(
      raw
        .replace(/\{projectRoot\}/g, projectRoot)
        .replace(/^\{workspaceRoot\}\//, '')
        .replace(/^\.\//, ''),
    );
    if (!fs.existsSync(path.join(workspaceRoot, configFile))) continue;
    return { runner: jest ? 'jest' : 'vitest', configFile, projectRoot };
  }
  return null;
}

// Flags of `vitest`/`jest` that take no value and do not change which files
// are test files. A script with any other flag is left alone.
const NEUTRAL_FLAGS = new Set([
  '--run', '--passWithNoTests', '--coverage', '--silent', '--ci', '--globals', '--no-watch',
  '--watch=false', '--reporter=verbose', '--reporter=default', '--reporter=dot', '--verbose',
  '--detectOpenHandles', '--forceExit', '--runInBand', '-i', '--no-cache', '--typecheck=false',
  '--allowOnly',
]);
const RUNNER_PREFIXES = [['yarn', 'exec'], ['pnpm', 'exec'], ['npm', 'exec'], ['yarn'], ['pnpm'], ['npx'], ['bunx']];

/**
 * Read a package.json `test` script that is a single plain `vitest` or `jest`
 * command: optional `--config`, neutral flags and path filters. Anything else
 * (env prefixes, chained commands, other flags or subcommands) returns null, so
 * the target never runs a different set of tests than the script would.
 */
function parseTestScript(script) {
  if (typeof script !== 'string' || /[;&|`$<>()'"\\=]/.test(script.replace(/--[\w-]+=[\w./-]+/g, ''))) return null;
  let tokens = script.trim().split(/\s+/);
  for (const prefix of RUNNER_PREFIXES) {
    if (prefix.every((word, i) => tokens[i] === word)) {
      tokens = tokens.slice(prefix.length);
      break;
    }
  }
  const tool = tokens.shift();
  if (tool !== 'vitest' && tool !== 'jest') return null;
  if (tool === 'vitest' && tokens[0] === 'run') tokens.shift();
  let config;
  const filters = [];
  for (let i = 0; i < tokens.length; i++) {
    const token = tokens[i];
    if (token === '--config' || token === '-c') {
      config = tokens[++i];
      if (!config) return null;
    } else if (token.startsWith('--config=')) {
      config = token.slice('--config='.length);
    } else if (token.startsWith('-')) {
      if (!NEUTRAL_FLAGS.has(token)) return null;
    } else if (tool === 'vitest' && filters.length === 0 && /^(watch|dev|bench|related|list|init)$/.test(token)) {
      return null;
    } else {
      filters.push(token);
    }
  }
  return { runner: tool, config, filters };
}

function buildTarget(runner, configFile, projectRoot, options, context, deps, filters = []) {
  const namedInputs = context.nxJsonConfiguration?.namedInputs || {};
  const inputs = 'production' in namedInputs ? ['default', '^production'] : ['default', '^default'];
  if (configFile) {
    const configRoot = path.dirname(configFile).split(path.sep).join('/');
    // A config shared from a parent directory is not among this project's files.
    if (configRoot !== projectRoot) inputs.push(`{workspaceRoot}/${configFile}`);
  }
  if (deps[runner]) inputs.push({ externalDependencies: [runner] });
  inputs.push(
    // What this project would run: different selections never share a cache entry.
    { runtime: `node ${RUNTIME_SCRIPT} hash ${projectRoot}` },
    { env: 'SCOPETEST_BASE' },
    { env: 'SCOPETEST_RUN_ALL' },
  );
  const target = {
    executor: '@scopetest/nx:test',
    options: configFile
      ? { runner, config: path.relative(projectRoot, configFile).split(path.sep).join('/') }
      : { runner },
    cache: true,
    inputs,
    outputs: [],
    metadata: {
      technologies: [runner],
      description: `Run only the ${runner} tests this change reaches (scopetest)`,
    },
  };
  if (filters.length) target.options.filters = filters;
  if (options.dependsOn) target.dependsOn = options.dependsOn;
  return target;
}

async function createNodesInternal(configFiles, options = {}, context) {
  const targetName = options.targetName || 'test-affected';
  const deps = rootDependencies(context.workspaceRoot);
  const byRoot = new Map();
  const isWorkspacePackage = workspacePackages(context.workspaceRoot);
  const projectJsons = configFiles.filter((f) => path.basename(f) === 'project.json');
  const packageJsons = configFiles.filter((f) => path.basename(f) === 'package.json');
  for (const file of configFiles) {
    if (path.basename(file) === 'project.json' || path.basename(file) === 'package.json') continue;
    const projectRoot = path.dirname(file).split(path.sep).join('/');
    if (projectRoot === '.' && !options.includeWorkspaceRoot) continue;
    if (!isProjectRoot(context.workspaceRoot, projectRoot, isWorkspacePackage)) continue;
    if (!configuresTests(context.workspaceRoot, file)) continue;
    const existing = byRoot.get(projectRoot);
    if (!existing || priority(file) > priority(existing)) byRoot.set(projectRoot, file);
  }

  // Projects without a config file of their own that name one in an existing
  // Jest or Vitest target.
  const fromTargets = new Map();
  if (options.fromTargets !== false) {
    for (const file of projectJsons) {
      const found = configFromTargets(context.workspaceRoot, file, context.nxJsonConfiguration);
      if (!found || byRoot.has(found.projectRoot)) continue;
      if (found.projectRoot === '.' && !options.includeWorkspaceRoot) continue;
      fromTargets.set(found.projectRoot, { ...found, file });
    }
  }

  // Workspace packages whose `test` script runs vitest or jest directly,
  // without a config file next to them.
  const fromScripts = new Map();
  if (options.fromScripts !== false) {
    for (const file of packageJsons) {
      const root = path.posix.dirname(file.split(path.sep).join('/'));
      if (root === '.' || byRoot.has(root) || fromTargets.has(root)) continue;
      if (!isProjectRoot(context.workspaceRoot, root, isWorkspacePackage)) continue;
      let pkg;
      try {
        pkg = JSON.parse(fs.readFileSync(path.join(context.workspaceRoot, file), 'utf8'));
      } catch {
        continue;
      }
      const parsed = parseTestScript(pkg.scripts?.test);
      if (!parsed) continue;
      const configFile = parsed.config ? path.posix.normalize(`${root}/${parsed.config}`) : null;
      if (configFile && !fs.existsSync(path.join(context.workspaceRoot, configFile))) continue;
      fromScripts.set(root, { ...parsed, configFile, file });
    }
  }

  const ownRoots = new Set(byRoot.keys());
  const results = [];
  const entry = (root, runner, configFile, filters) => ({
    root,
    targets: { [targetName]: buildTarget(runner, configFile, root, options, context, deps, filters) },
  });
  for (const [projectRoot, file] of byRoot) {
    const runner = runnerFor(file);
    const roots = [projectRoot];
    if (options.nestedProjects !== false && projectRoot !== '.') {
      roots.push(
        ...nestedProjects(context.workspaceRoot, projectRoot, ownRoots).filter((r) => !fromTargets.has(r) && !fromScripts.has(r)),
      );
    }
    const projects = {};
    for (const root of roots) projects[root] = entry(root, runner, file);
    results.push([file, { projects }]);
  }
  for (const [root, found] of fromTargets) {
    results.push([found.file, { projects: { [root]: entry(root, found.runner, found.configFile) } }]);
  }
  for (const [root, found] of fromScripts) {
    results.push([found.file, { projects: { [root]: entry(root, found.runner, found.configFile, found.filters) } }]);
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
  _internal: { buildTarget, configFromTargets, parseTestScript, workspacePackages, nestedProjects, runnerFor, dependenciesFromGraph, ownerLookup, CONFIG_GLOB },
};
