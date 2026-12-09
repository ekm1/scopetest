'use strict';

// Test selection shared by the Nx executor, the runtime hash input and the
// runner adapters. It asks the scopetest CLI which tests the current change
// reaches and narrows that to one Nx project.
//
// Safety rules:
// - Fail open: any error means "run every test".
// - On the default branch with no explicit base, run every test.
// - A test file scopetest does not know about is always kept.

const { execFileSync } = require('node:child_process');
const crypto = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');

const CACHE_SUBDIR = path.join('.scopetest', 'nx');

function toPosix(p) {
  return p.split(path.sep).join('/');
}

function git(workspaceRoot, args) {
  return execFileSync('git', args, {
    cwd: workspaceRoot,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'ignore'],
    maxBuffer: 256 * 1024 * 1024,
  }).trim();
}

function tryGit(workspaceRoot, args) {
  try {
    return git(workspaceRoot, args);
  } catch {
    return null;
  }
}

function readNxJson(workspaceRoot) {
  try {
    return JSON.parse(fs.readFileSync(path.join(workspaceRoot, 'nx.json'), 'utf8'));
  } catch {
    return {};
  }
}

/** Options of the @scopetest/nx entry in nx.json `plugins`, if any. */
function readPluginOptions(workspaceRoot) {
  for (const entry of readNxJson(workspaceRoot).plugins || []) {
    if (entry && typeof entry === 'object' && String(entry.plugin).startsWith('@scopetest/nx')) {
      return entry.options || {};
    }
  }
  return {};
}

/** Minimal glob matcher: `**`, `*`, `?` and `{a,b}` on POSIX paths. */
function globToRegExp(glob) {
  let re = '';
  for (let i = 0; i < glob.length; i++) {
    const c = glob[i];
    if (c === '*') {
      if (glob[i + 1] === '*') {
        const slash = glob[i + 2] === '/';
        re += slash ? '(?:.*/)?' : '.*';
        i += slash ? 2 : 1;
      } else {
        re += '[^/]*';
      }
    } else if (c === '?') re += '[^/]';
    else if (c === '{') {
      const end = glob.indexOf('}', i);
      if (end === -1) re += '\\{';
      else {
        re += `(?:${glob.slice(i + 1, end).split(',').map(escapeRe).join('|')})`;
        i = end;
      }
    } else re += escapeRe(c);
  }
  return new RegExp(`^${re}$`);
}

function escapeRe(text) {
  return text.replace(/[.+^$()|[\]\\]/g, '\\$&');
}

function readDefaultBase(workspaceRoot) {
  const nxJson = readNxJson(workspaceRoot);
  return nxJson.defaultBase || nxJson.affected?.defaultBase || 'main';
}

/**
 * Decide what to compare against, the same way `nx affected` would.
 * Returns `{ base }` or `{ runAll: reason }`.
 */
function detectBase(workspaceRoot, env = process.env) {
  if (['true', '1'].includes(env.SCOPETEST_RUN_ALL) || env.SCOPETEST === 'off') {
    return { runAll: 'disabled by SCOPETEST_RUN_ALL or SCOPETEST=off' };
  }
  if (env.SCOPETEST_BASE) return { base: env.SCOPETEST_BASE };
  if (env.NX_BASE) return { base: env.NX_BASE };
  if (env.GITHUB_BASE_REF) return { base: `origin/${env.GITHUB_BASE_REF}` };

  const defaultBase = readDefaultBase(workspaceRoot);
  const branch = tryGit(workspaceRoot, ['rev-parse', '--abbrev-ref', 'HEAD']);
  if (branch === defaultBase) {
    return { runAll: `on the default branch (${defaultBase})` };
  }
  for (const candidate of [defaultBase, `origin/${defaultBase}`]) {
    if (tryGit(workspaceRoot, ['rev-parse', '--verify', '--quiet', `${candidate}^{commit}`])) {
      return { base: candidate };
    }
  }
  return { runAll: `base branch ${defaultBase} not found` };
}

function resolveScopetestBin(workspaceRoot, env = process.env) {
  if (env.SCOPETEST_BIN) return env.SCOPETEST_BIN;
  const local = path.join(
    workspaceRoot,
    'node_modules',
    '.bin',
    process.platform === 'win32' ? 'scopetest.cmd' : 'scopetest',
  );
  return fs.existsSync(local) ? local : 'scopetest';
}

function runScopetest(bin, workspaceRoot, args) {
  return execFileSync(bin, args, {
    cwd: workspaceRoot,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe'],
    maxBuffer: 512 * 1024 * 1024,
    shell: process.platform === 'win32' && bin.endsWith('.cmd'),
  });
}

/**
 * Key for reusing a selection across the processes one `nx` command starts
 * (one runtime-input hash per project plus one executor per task). It changes
 * whenever HEAD, the base, or any uncommitted file changes.
 */
function selectionKey(workspaceRoot, base, bin, env, alwaysRun = []) {
  const h = crypto.createHash('sha256');
  h.update(JSON.stringify({ base, bin, cli: env.SCOPETEST_ARGS || '', alwaysRun }));
  h.update(tryGit(workspaceRoot, ['rev-parse', 'HEAD']) || 'no-head');
  h.update(tryGit(workspaceRoot, ['rev-parse', `${base}^{commit}`]) || 'no-base');
  const status = tryGit(workspaceRoot, [
    'status',
    '--porcelain=v1',
    '-z',
    '--untracked-files=all',
    '--',
    '.',
    ':(exclude).scopetest',
  ]);
  h.update(status || '');
  // Same status text can hide different edits: include size and mtime.
  for (const entry of (status || '').split('\0')) {
    const file = entry.slice(3);
    if (!file) continue;
    try {
      const st = fs.statSync(path.join(workspaceRoot, file));
      h.update(`${file}:${st.size}:${st.mtimeMs}`);
    } catch {
      h.update(`${file}:gone`);
    }
  }
  return h.digest('hex').slice(0, 32);
}

function ensureCacheDir(workspaceRoot) {
  const dir = path.join(workspaceRoot, CACHE_SUBDIR);
  fs.mkdirSync(dir, { recursive: true });
  const gitignore = path.join(workspaceRoot, '.scopetest', '.gitignore');
  if (!fs.existsSync(gitignore)) {
    fs.writeFileSync(gitignore, '# Created by scopetest: the cache is local state.\n*\n');
  }
  return dir;
}

function writeAtomic(file, content) {
  const tmp = `${file}.${process.pid}.tmp`;
  fs.writeFileSync(tmp, content);
  fs.renameSync(tmp, file);
}

/**
 * Workspace-wide selection.
 * Returns `{ mode: 'all', reason }` or
 * `{ mode: 'some', base, selected: string[], known: string[] }` with
 * workspace-relative POSIX paths.
 */
function computeSelection(workspaceRoot, options = {}) {
  const env = options.env || process.env;
  const log = options.log || (() => {});
  const decided = options.base ? { base: options.base } : detectBase(workspaceRoot, env);
  if (decided.runAll) return { mode: 'all', reason: decided.runAll };

  const base = decided.base;
  const bin = resolveScopetestBin(workspaceRoot, env);
  const alwaysRun = options.alwaysRun || readPluginOptions(workspaceRoot).alwaysRun || [];
  let cacheFile = null;
  try {
    const dir = ensureCacheDir(workspaceRoot);
    const key = selectionKey(workspaceRoot, base, bin, env, alwaysRun);
    cacheFile = path.join(dir, `selection-${key}.json`);
    if (fs.existsSync(cacheFile)) {
      return JSON.parse(fs.readFileSync(cacheFile, 'utf8'));
    }
  } catch {
    cacheFile = null;
  }

  let selection;
  try {
    const extra = env.SCOPETEST_ARGS ? env.SCOPETEST_ARGS.split(/\s+/).filter(Boolean) : [];
    const affected = JSON.parse(
      runScopetest(bin, workspaceRoot, ['affected', '--base', base, '-f', 'json', ...extra]),
    );
    const graph = JSON.parse(runScopetest(bin, workspaceRoot, ['graph', '-f', 'json']));
    const known = graph.nodes.filter((n) => n.is_test).map((n) => toPosix(n.path)).sort();
    // Tests the graph cannot see into (for example type tests compiled from
    // strings) always run when configured with `alwaysRun`.
    const patterns = alwaysRun.map(globToRegExp);
    const forced = known.filter((f) => patterns.some((re) => re.test(f)));
    selection = {
      mode: 'some',
      base,
      selected: [...new Set([...(affected.tests || []).map(toPosix), ...forced])].sort(),
      known,
    };
  } catch (err) {
    const message = String(err.stderr || err.message || err).trim().split('\n').pop();
    log(`scopetest: selection failed, running all tests (${message})`);
    return { mode: 'all', reason: `scopetest failed: ${message}` };
  }

  if (cacheFile) {
    try {
      writeAtomic(cacheFile, JSON.stringify(selection));
    } catch {
      // Memoization is an optimization only.
    }
  }
  return selection;
}

function underRoot(file, projectRoot) {
  const root = toPosix(projectRoot).replace(/\/+$/, '');
  if (root === '' || root === '.') return true;
  return file === root || file.startsWith(`${root}/`);
}

/**
 * Narrow a workspace selection to one project.
 *
 * With `scope`, the runner may find test files that belong to other projects:
 * a config shared from a parent directory, or nested projects that run their
 * own tests. The runner then keeps only files under `scope.root` and outside
 * every `scope.exclude` root, even when every test runs.
 */
function forProject(selection, projectRoot, scope) {
  const inScope = scope
    ? (f) => underRoot(f, scope.root) && !(scope.exclude || []).some((r) => underRoot(f, r))
    : (f) => underRoot(f, projectRoot);
  const extra = scope ? { scope: { root: scope.root, exclude: scope.exclude || [] } } : {};
  if (selection.mode === 'all') return { ...selection, ...extra };
  return {
    mode: 'some',
    base: selection.base,
    selected: selection.selected.filter(inScope),
    known: selection.known.filter(inScope),
    ...extra,
  };
}

/** Whether a runner must filter its test files at all. */
function needsFilter(projectSelection) {
  return projectSelection.mode !== 'all' || Boolean(projectSelection.scope);
}

/** Stable value for Nx's runtime input: what this project would run. */
function selectionHash(projectSelection) {
  if (projectSelection.mode === 'all') return 'scopetest:all';
  const h = crypto.createHash('sha256');
  h.update(projectSelection.selected.join('\n'));
  return `scopetest:${h.digest('hex')}`;
}

/**
 * Build the keep-predicate runners use on absolute test paths: keep a file if
 * every test runs, if scopetest selected it, or if scopetest does not know it.
 */
function makeKeep(projectSelection, workspaceRoot) {
  const { scope } = projectSelection;
  const absRoot = (r) => path.resolve(workspaceRoot, r);
  const inside = (file, root) => file === root || file.startsWith(`${root}${path.sep}`);
  const inScope = scope
    ? (file) => inside(file, absRoot(scope.root)) && !scope.exclude.some((r) => inside(file, absRoot(r)))
    : () => true;
  if (projectSelection.mode === 'all') return (file) => inScope(path.resolve(file));
  const abs = (f) => path.resolve(workspaceRoot, f);
  const selected = new Set(projectSelection.selected.map(abs));
  const known = new Set(projectSelection.known.map(abs));
  return (file) => {
    const resolved = path.resolve(file);
    return inScope(resolved) && (selected.has(resolved) || !known.has(resolved));
  };
}

/** Serialize a project selection for a runner child process. */
function writeFilterFile(workspaceRoot, projectSelection) {
  const dir = ensureCacheDir(workspaceRoot);
  const file = path.join(dir, `filter-${process.pid}-${Date.now()}.json`);
  fs.writeFileSync(file, JSON.stringify({ workspaceRoot, selection: projectSelection }));
  return file;
}

function readFilterFile(file) {
  const { workspaceRoot, selection } = JSON.parse(fs.readFileSync(file, 'utf8'));
  return { selection, keep: makeKeep(selection, workspaceRoot) };
}

module.exports = {
  computeSelection,
  detectBase,
  forProject,
  makeKeep,
  needsFilter,
  readFilterFile,
  resolveScopetestBin,
  selectionHash,
  writeFilterFile,
  _internal: { underRoot, selectionKey, readDefaultBase, readPluginOptions, globToRegExp },
};
