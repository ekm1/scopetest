'use strict';

// Jest `--filter` module. Jest passes every test file it found; we return the
// ones scopetest selected plus any it does not know about.
//
// Return shape differs by Jest version (checked in @jest/core 30.3.0):
// Jest >= 30 expects `{ filtered: string[] }`, older versions expect
// `{ filtered: Array<{ test: string }> }`.

const { readFilterFile } = require('../select');

module.exports = async function scopetestJestFilter(testPaths) {
  const file = process.env.SCOPETEST_NX_FILTER;
  const kept = file ? testPaths.filter(readFilterFile(file).keep) : testPaths;
  process.stderr.write(`scopetest: running ${kept.length} of ${testPaths.length} test files\n`);
  const major = Number(process.env.SCOPETEST_NX_JEST_MAJOR || '30');
  return { filtered: major >= 30 ? kept : kept.map((test) => ({ test })) };
};
