'use strict';

const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

function tempDir(prefix = 'scopetest-nx-') {
  return fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), prefix)));
}

function write(root, rel, content) {
  const file = path.join(root, rel);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, content);
  return file;
}

function git(root, ...args) {
  return execFileSync('git', args, {
    cwd: root,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe'],
    env: {
      ...process.env,
      GIT_AUTHOR_NAME: 't',
      GIT_AUTHOR_EMAIL: 't@t',
      GIT_COMMITTER_NAME: 't',
      GIT_COMMITTER_EMAIL: 't@t',
    },
  }).trim();
}

/** A git repo with one commit on `main`. */
function gitRepo(files = {}) {
  const root = tempDir();
  git(root, 'init', '-q', '-b', 'main');
  for (const [rel, content] of Object.entries({ 'README.md': 'x\n', ...files })) {
    write(root, rel, content);
  }
  git(root, 'add', '.');
  git(root, 'commit', '-q', '-m', 'init');
  return root;
}

/**
 * Fake scopetest CLI. `affected` prints the given tests, `graph` prints the
 * given test nodes; each call appends a line to calls.log.
 */
function fakeScopetest(dir, { tests = [], known = [], fail = false } = {}) {
  const bin = path.join(dir, 'fake-scopetest.js');
  const log = path.join(dir, 'calls.log');
  fs.writeFileSync(
    bin,
    `#!/usr/bin/env node
require('node:fs').appendFileSync(${JSON.stringify(log)}, process.argv.slice(2).join(' ') + '\\n');
if (${fail}) { process.stderr.write('boom: base not found'); process.exit(1); }
const cmd = process.argv[2];
if (cmd === 'affected') process.stdout.write(JSON.stringify({ tests: ${JSON.stringify(tests)} }));
else process.stdout.write(JSON.stringify({ nodes: ${JSON.stringify(known)}.map((p) => ({ path: p, kind: 'test', is_test: true })), edges: [] }));
`,
  );
  fs.chmodSync(bin, 0o755);
  return {
    bin,
    calls: () => (fs.existsSync(log) ? fs.readFileSync(log, 'utf8').trim().split('\n') : []),
  };
}

module.exports = { tempDir, write, git, gitRepo, fakeScopetest };
