import type { CreateNodesV2 } from '@nx/devkit';

export interface ScopetestNxPluginOptions {
  /** Name of the inferred target. Default: "test-affected". */
  targetName?: string;
  /** Also infer a target for a config file at the workspace root. Default: false. */
  includeWorkspaceRoot?: boolean;
  /** Globs of test files that always run when their project runs, e.g. type tests compiled from strings. */
  alwaysRun?: string[];
  /** Add project dependencies from scopetest's graph. Default: true. */
  dependencies?: boolean;
  /** dependsOn for the inferred target. Default: that of the project's existing test target. */
  dependsOn?: Array<string | Record<string, unknown>>;
}

export declare const createNodes: CreateNodesV2<ScopetestNxPluginOptions>;
/** @deprecated Use createNodes. */
export declare const createNodesV2: CreateNodesV2<ScopetestNxPluginOptions>;
