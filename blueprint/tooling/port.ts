/** Inert migration contract; not imported by any existing tool or CI gate. */
// Plan: blueprint-tooling-to-bun-typescript
// Intent: migrate every CLI while preserving byte output, refusal and exit behavior.
// Approach: one invocation/output boundary keeps parity evidence separate from implementation.
// Status: proposal only; all existing tools remain authoritative and no rule text is copied.
export type Tool =
  | "validate_rules" | "generate_graph" | "export_rule_records" | "generate_changelog"
  | "retired_terms" | "rule_paths" | "evaluate_rules" | "lexical_baseline"
  | "web/serve" | "ci/report";
export interface Invocation {
  readonly tool: Tool;
  readonly argv: readonly string[];
  readonly inputRevision: string;
  readonly stdin: Uint8Array;
}
export interface ObservedOutput {
  readonly stdout: Uint8Array;
  readonly stderr: Uint8Array;
  readonly exitCode: number;
}
export interface Port {
  invoke(request: Invocation): Promise<ObservedOutput>;
}
export interface ParityObligation {
  readonly invocation: Invocation;
  readonly legacy: ObservedOutput;
  readonly proposed: ObservedOutput | { readonly unsupported: string };
  readonly evidenceDigest: string | null;
}
export const unported: Port = {
  async invoke(request) {
    throw new Error(`unsupported Hero Pass tooling proposal: ${request.tool}; no port is registered`);
  },
};
