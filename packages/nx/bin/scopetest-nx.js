#!/usr/bin/env node
'use strict';

// scopetest-nx hash <projectRoot>   print the selection hash (Nx runtime input)
// scopetest-nx list <projectRoot>   print the selected test files of a project

const { computeSelection, forProject, selectionHash } = require('../src/select');

// Exit quietly when the reader closes the pipe early (e.g. `| head`).
process.stdout.on('error', (err) => {
  if (err.code === 'EPIPE') process.exit(0);
  throw err;
});

const [command, projectRoot = '.'] = process.argv.slice(2);
const workspaceRoot = process.cwd();
const selection = forProject(computeSelection(workspaceRoot), projectRoot);

if (command === 'hash') {
  process.stdout.write(`${selectionHash(selection)}\n`);
} else if (command === 'list') {
  if (selection.mode === 'all') {
    process.stdout.write(`all (${selection.reason})\n`);
  } else {
    for (const file of selection.selected) process.stdout.write(`${file}\n`);
  }
} else {
  process.stderr.write('usage: scopetest-nx <hash|list> <projectRoot>\n');
  process.exit(2);
}
