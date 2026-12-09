import type { CreateNodesV2 } from '@nx/devkit';

export interface ScopetestNxPluginOptions {
  /** Name of the inferred target. Default: "test-affected". */
  targetName?: string;
  /** Also infer a target for a config file at the workspace root. Default: false. */
  includeWorkspaceRoot?: boolean;
  /**
   * Give projects nested under a config's directory that have a project.json
   * but no config of their own a target that runs their tests through the
   * parent config. Default: true.
   */
  nestedProjects?: boolean;
  /**
   * Give projects without a config file of their own a target when an
   * existing @nx/jest:jest or @nx/vite:test target names a config elsewhere,
   * such as `"jestConfig": "package.json"`. Default: true.
   */
  fromTargets?: boolean;
  /**
   * Give workspace packages without a config file a target when their
   * package.json `test` script is a plain `vitest` or `jest` command. Default: true.
   */
  fromScripts?: boolean;
  /** dependsOn for the inferred target, e.g. ["build"]. */
  dependsOn?: Array<string | Record<string, unknown>>;
}

export declare const createNodes: CreateNodesV2<ScopetestNxPluginOptions>;
/** @deprecated Use createNodes. */
export declare const createNodesV2: CreateNodesV2<ScopetestNxPluginOptions>;
