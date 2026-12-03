// Types for groups.mjs, which plain Node (scripts/ci-affected.test.mjs) reads too.
export interface Group {
  readonly name: string;
  readonly parallel?: boolean;
  readonly projects: readonly string[];
}
export declare const GROUPS: readonly Group[];
export declare const CHAIN: readonly string[];
export declare function groupPorts(name: string): Record<string, string>;
