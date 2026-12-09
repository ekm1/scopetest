'use strict';

const fs = require('fs');
const path = require('path');

const SUPPORTED_TRIPLETS = [
  'linux-x64-gnu',
  'linux-x64-musl',
  'linux-arm64-gnu',
  'linux-arm64-musl',
  'darwin-x64',
  'darwin-arm64',
  'win32-x64-msvc',
  'win32-arm64-msvc',
];

function isMusl() {
  try {
    const glibc = process.report?.getReport?.()?.header?.glibcVersionRuntime;
    if (glibc) {
      return false;
    }
  } catch {
    // Ignore report errors and fall back to filesystem detection.
  }

  if (fs.existsSync('/etc/alpine-release')) {
    return true;
  }

  try {
    return fs.readdirSync('/lib').some((entry) => entry.startsWith('ld-musl-'));
  } catch {
    return false;
  }
}

function getPlatformTriplet() {
  const { platform, arch } = process;

  if (platform === 'linux') {
    const libc = isMusl() ? 'musl' : 'gnu';
    if (arch === 'x64') {
      return `linux-x64-${libc}`;
    }
    if (arch === 'arm64') {
      return `linux-arm64-${libc}`;
    }
  } else if (platform === 'darwin') {
    if (arch === 'x64') {
      return 'darwin-x64';
    }
    if (arch === 'arm64') {
      return 'darwin-arm64';
    }
  } else if (platform === 'win32') {
    if (arch === 'x64') {
      return 'win32-x64-msvc';
    }
    if (arch === 'arm64') {
      return 'win32-arm64-msvc';
    }
  }

  throw new Error(
    `Unsupported platform for @scopetest/core: ${platform}-${arch}. ` +
      `Supported targets: ${SUPPORTED_TRIPLETS.join(', ')}.`,
  );
}

function loadNativeBinding() {
  const triplet = getPlatformTriplet();
  const localTripletFile = `./scopetest-core.${triplet}.node`;
  const localGenericFile = './scopetest-core.node';
  const optionalPackage = `@scopetest/core-${triplet}`;

  const localCandidates = [localTripletFile, localGenericFile];
  const loadErrors = [];

  for (const relFile of localCandidates) {
    const fullPath = path.join(__dirname, relFile);
    if (!fs.existsSync(fullPath)) {
      continue;
    }
    try {
      return require(fullPath);
    } catch (err) {
      loadErrors.push(`${relFile}: ${err instanceof Error ? err.message : String(err)}`);
    }
  }

  try {
    return require(optionalPackage);
  } catch (err) {
    loadErrors.push(`${optionalPackage}: ${err instanceof Error ? err.message : String(err)}`);
  }

  const details = loadErrors.length > 0 ? `\nLoad attempts:\n  - ${loadErrors.join('\n  - ')}` : '';
  throw new Error(
    `Failed to load native binding for @scopetest/core (${triplet}).\n` +
      `Expected one of:\n` +
      `  1. Local build: ${localTripletFile}\n` +
      `  2. Local build: ${localGenericFile}\n` +
      `  3. Optional package: ${optionalPackage}\n` +
      `To build the native addon locally, run "npm run build" (or "napi build --release") inside the napi directory, ` +
      `or reinstall "@scopetest/core" with optional dependencies enabled.${details}`,
  );
}

const nativeBinding = loadNativeBinding();
const { buildGraph, findAffected, why, doctor, stats } = nativeBinding;

module.exports = {
  buildGraph,
  findAffected,
  why,
  doctor,
  stats,
};
