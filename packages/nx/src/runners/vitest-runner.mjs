// Child process that runs Vitest for one project with scopetest's selection.
//
// It uses Vitest's programmatic API rather than CLI file arguments, because
// Vitest matches CLI filters by substring (`a.test.ts` also matches
// `a.test.tsx`). Checked against Vitest 4.1.8 and 5.0.5:
//   createVitest -> standalone() -> getRelevantTestSpecifications()
//   -> runTestSpecifications(kept)
//
// argv: <projectRoot> <configFile or ""> <filterFile or ""> <json extra options> <json path filters>

import { createRequire } from 'node:module';
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const require = createRequire(import.meta.url);
const { readFilterFile } = require('../select.js');

const [projectRoot, configFile, filterFile, extraJson, filtersJson] = process.argv.slice(2);

function vitestNodeEntry(fromDir) {
  const req = createRequire(path.join(fromDir, 'noop.js'));
  const pkgJson = req.resolve('vitest/package.json');
  const pkg = JSON.parse(fs.readFileSync(pkgJson, 'utf8'));
  let entry = pkg.exports?.['./node'];
  while (entry && typeof entry === 'object') {
    entry = entry.import ?? entry.default ?? entry.node;
  }
  return path.join(path.dirname(pkgJson), entry || 'dist/node.js');
}

function failedModules(result, vitest) {
  if (result?.unhandledErrors?.length) return true;
  for (const mod of result?.testModules ?? []) {
    if (typeof mod.ok === 'function' ? !mod.ok() : mod.state?.() === 'failed') return true;
  }
  return Boolean(vitest.state?.getCountOfFailedTests?.());
}

async function main() {
  process.env.TEST = 'true';
  process.env.VITEST = 'true';
  const { createVitest } = await import(pathToFileURL(vitestNodeEntry(projectRoot)).href);
  const extra = extraJson ? JSON.parse(extraJson) : {};

  const vitest = await createVitest(
    'test',
    {
      root: projectRoot,
      ...(configFile ? { config: configFile } : {}),
      watch: false,
      run: true,
      passWithNoTests: true,
      ...extra,
    },
    { test: { watch: false } },
  );

  let failed = false;
  try {
    await vitest.standalone();
    // Path filters from the project's test script, as `vitest run <filter>` takes them.
    const specs = await vitest.getRelevantTestSpecifications(filtersJson ? JSON.parse(filtersJson) : []);
    const keep = filterFile ? readFilterFile(filterFile).keep : () => true;
    const kept = specs.filter((spec) => keep(spec.moduleId));
    const files = (list) => new Set(list.map((s) => s.moduleId)).size;
    process.stderr.write(`scopetest: running ${files(kept)} of ${files(specs)} test files\n`);
    if (kept.length > 0) {
      const result = await vitest.runTestSpecifications(kept, kept.length === specs.length);
      failed = failedModules(result, vitest);
    }
  } finally {
    await vitest.close();
  }
  // Vitest sets process.exitCode itself for coverage thresholds.
  process.exit(failed || (process.exitCode && process.exitCode !== 0) ? 1 : 0);
}

main().catch((err) => {
  process.stderr.write(`scopetest: vitest run failed: ${err?.stack || err}\n`);
  process.exit(1);
});
