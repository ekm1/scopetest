/* TypeScript definitions for @scopetest/core NAPI bindings */

export interface JsBuildResult {
  fileCount: number;
  edgeCount: number;
  testCount: number;
  sourceCount: number;
}

export interface JsFindAffectedOptions {
  root: string;
  base?: string;
  since?: string;
  staged?: boolean;
  files?: string[];
  noCache?: boolean;
  noBarrelExpand?: boolean;
  ignoreTypeImports?: boolean;
  symbolLevel?: boolean;
  coverageMap?: string;
  shard?: string;
  order?: 'alpha' | 'distance';
  timingReport?: string;
}

export interface JsAffectedResult {
  tests: string[];
  sources: string[];
  packages: string[];
  totalTests: number;
  totalSources: number;
  triggerReason?: string;
}

export interface JsWhyOptions {
  root: string;
  test: string;
  base?: string;
  since?: string;
  staged?: boolean;
  all?: boolean;
  noCache?: boolean;
  noBarrelExpand?: boolean;
  ignoreTypeImports?: boolean;
  coverageMap?: string;
}

export interface JsWhyResult {
  inGraph: boolean;
  affected: boolean;
  paths: string[][];
}

export interface UnresolvedGroup {
  specifier: string;
  count: number;
  sample_importers: string[];
}

export interface DoctorReport {
  workspace_kind: string;
  workspace_packages: Array<[string, string]>;
  discovered_tsconfigs: string[];
  total_files: number;
  test_files: number;
  source_files: number;
  asset_files: number;
  total_edges: number;
  barrel_count: number;
  unresolved_count: number;
  top_unresolved: UnresolvedGroup[];
  cache_exists: boolean;
  cache_valid: boolean;
  cache_size_bytes: number | null;
  cache_status: string;
}

export interface BlastRadiusEntry {
  path: string;
  reachable_tests: number;
  reachable_files: number;
}

export interface BarrelImpactEntry {
  path: string;
  importer_count: number;
  direct_dependent_count: number;
}

export interface GraphStats {
  total_files: number;
  total_tests: number;
  total_sources: number;
  total_assets: number;
  total_edges: number;
  top_blast_radius: BlastRadiusEntry[];
  top_barrels: BarrelImpactEntry[];
  circular_dependencies: string[][];
  orphan_sources: string[];
}

/**
 * Builds the full dependency graph for `root`, saves the cache, and returns summary counts.
 */
export function buildGraph(
  root: string,
  noBarrelExpand?: boolean | undefined | null,
): JsBuildResult;

/**
 * Finds tests, source files, and workspace packages affected by git or explicit file changes.
 */
export function findAffected(options: JsFindAffectedOptions): JsAffectedResult;

/**
 * Explains why a specific test file is (or is not) affected by current git changes.
 */
export function why(options: JsWhyOptions): JsWhyResult;

/**
 * Runs workspace, tsconfig, dependency graph, and cache diagnostics and returns a JSON report.
 */
export function doctor(
  root: string,
  noCache?: boolean | undefined | null,
): DoctorReport;

/**
 * Computes structural dependency graph statistics (blast radius, barrels, cycles, orphans).
 */
export function stats(
  root: string,
  top?: number | undefined | null,
  noCache?: boolean | undefined | null,
): GraphStats;
