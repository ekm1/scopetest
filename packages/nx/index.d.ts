import type { CreateNodesV2 } from '@nx/devkit';

export interface ScopetestNxPluginOptions {
  /** Name of the inferred target. Default: "test-affected". */
  targetName?: string;
  /** Also infer a target for a config file at the workspace root. Default: false. */
  includeWorkspaceRoot?: boolean;
  /** dependsOn for the inferred target, e.g. ["build"]. */
  dependsOn?: Array<string | Record<string, unknown>>;
}

export declare const createNodes: CreateNodesV2<ScopetestNxPluginOptions>;
/** @deprecated Use createNodes. */
export declare const createNodesV2: CreateNodesV2<ScopetestNxPluginOptions>;
