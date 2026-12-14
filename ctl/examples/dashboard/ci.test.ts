/**
 * The live plan currently has no failing CI run, so the dedup path would ship
 * unexercised. These fixtures are realistic cargo output from two different
 * machines: same two problems, different absolute paths and line numbers.
 * Collapsing those into one row is the whole job.
 *
 *   bun test examples/dashboard
 */
import { expect, test, describe } from "bun:test";
import {
  dedupeCiFailures,
  normalizeCiLine,
  parseTestTotals,
  classify,
  claimFromExport,
  formatDuration,
  shortAgentId,
  completionFromExport,
  completionAtForRecent,
  checklistFromExport,
  LEGACY_CHECKLIST_GROUP_ID,
} from "./ci.ts";
import completionFixture from "./fixtures/completion-export.json";

const runA = `   Compiling forge-core v0.1.0 (/drive2/home/lucas/superfield/ctl/crates/core)
warning: unused variable: \`ctx\`
  --> /drive2/home/lucas/superfield/ctl/crates/core/src/db.rs:812:9
error[E0382]: borrow of moved value: \`plan\`
  --> /drive2/home/lucas/superfield/ctl/crates/core/src/db.rs:401:17
error: could not compile \`forge-core\` (lib test) due to 2 previous errors
running 41 tests
test dag::tests::ready_list_honours_bump ... FAILED
test dag::tests::merge_gate_requires_ci ... ok
thread 'dag::tests::ready_list_honours_bump' panicked at crates/core/src/dag.rs:1180:9:
test result: FAILED. 40 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.27s`;

const runB = `   Compiling forge-core v0.1.0 (/home/ci/work/ctl/crates/core)
warning: unused variable: \`ctx\`
  --> /home/ci/work/ctl/crates/core/src/db.rs:998:9
error[E0382]: borrow of moved value: \`plan\`
  --> /home/ci/work/ctl/crates/core/src/db.rs:455:17
error: could not compile \`forge-core\` (lib test) due to 3 previous errors
running 38 tests
test dag::tests::ready_list_honours_bump ... FAILED
thread 'dag::tests::ready_list_honours_bump' panicked at crates/core/src/dag.rs:1206:9:
test result: FAILED. 37 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.22s`;

const runC = `running 8 tests
test store::tests::write_lock_is_exclusive ... FAILED
test result: FAILED. 7 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.31s`;

const rows = dedupeCiFailures([
  { id: "plan-write-lock", output: runA },
  { id: "store-format-jsonl", output: runB },
  { id: "gate-sha-binding", output: runC },
]);
const find = (needle: string) => rows.find((r) => r.sig.includes(needle))!;

describe("normalizeCiLine", () => {
  test("collapses absolute paths and line:col", () => {
    expect(normalizeCiLine("  --> /a/b/c/src/db.rs:812:9")).toBe(normalizeCiLine("  --> /x/y/src/db.rs:998:9"));
  });
  test("collapses durations, shas and error counts", () => {
    expect(normalizeCiLine("finished in 1.27s")).toBe(normalizeCiLine("finished in 0.31s"));
    expect(normalizeCiLine("due to 2 previous errors")).toBe(normalizeCiLine("due to 3 previous errors"));
    expect(normalizeCiLine("head 10c4de02c0286a")).toBe(normalizeCiLine("head a0ee7f8676b418"));
  });
  test("keeps genuinely different messages apart", () => {
    expect(normalizeCiLine("error[E0382]: borrow of moved value: `plan`"))
      .not.toBe(normalizeCiLine("error[E0308]: mismatched types"));
  });
});

describe("classify", () => {
  test("a typed compile error is not a generic error", () => {
    expect(classify("error[E0382]: borrow of moved value")).toBe("compile");
    expect(classify("error: could not compile `forge-core`")).toBe("error");
    expect(classify("test a::b ... FAILED")).toBe("test");
    expect(classify("thread 'x' panicked at src/y.rs:1:1:")).toBe("panic");
    expect(classify("warning: unused variable")).toBe("warning");
  });
  test("ordinary output is not a problem", () => {
    expect(classify("test a::b ... ok")).toBeNull();
    expect(classify("   Compiling forge-core v0.1.0")).toBeNull();
  });
});

describe("dedupeCiFailures", () => {
  test("one row per distinct problem, not one per occurrence", () => {
    expect(rows).toHaveLength(6);
  });
  test("the same compile error on two machines is one row naming both features", () => {
    const moved = find("borrow of moved value");
    expect(moved.kind).toBe("compile");
    expect(moved.features.sort()).toEqual(["plan-write-lock", "store-format-jsonl"]);
    expect(moved.count).toBe(2);
  });
  test("a panic collapses despite differing line numbers", () => {
    const panic = rows.find((r) => r.kind === "panic")!;
    expect(panic.features).toHaveLength(2);
  });
  test("distinct failing tests stay distinct", () => {
    const tests = rows.filter((r) => r.kind === "test");
    expect(tests).toHaveLength(2);
    expect(tests[0].features).toHaveLength(2);
    expect(tests[1].features).toEqual(["gate-sha-binding"]);
  });
  test("ordered by blast radius, widest first", () => {
    const spread = rows.map((r) => r.features.length);
    expect(spread).toEqual([...spread].sort((a, b) => b - a));
  });
  test("a feature appears once per problem even if the line repeats", () => {
    const dup = dedupeCiFailures([{ id: "x", output: "error: boom\nerror: boom\nerror: boom" }]);
    expect(dup[0].count).toBe(3);
    expect(dup[0].features).toEqual(["x"]);
  });
  test("green output produces nothing", () => {
    expect(dedupeCiFailures([{ id: "x", output: "running 2 tests\ntest a ... ok\ntest result: ok. 2 passed; 0 failed; 0 ignored;" }])).toEqual([]);
  });
});

describe("parseTestTotals", () => {
  test("sums every suite in one log", () => {
    expect(parseTestTotals(runA)).toEqual({ suites: 1, passed: 40, failed: 1, ignored: 0 });
  });
  test("no test output is all zeroes", () => {
    expect(parseTestTotals("Compiling only")).toEqual({ suites: 0, passed: 0, failed: 0, ignored: 0 });
  });
});

describe("claimFromExport", () => {
  test("reads an unclaimed verdict without deriving it", () => {
    const res = claimFromExport({
      claim_state: "unclaimed",
      claim_reclaimable: true,
    });
    expect(res).toEqual({
      kind: "unclaimed",
      holder: null,
      held: false,
      expired: false,
      reclaimable: true,
      secsHeld: undefined,
      secsRemaining: undefined,
      secsAgo: undefined,
    });
  });

  test("reads a held claim and forgectl's own timings", () => {
    const res = claimFromExport({
      claim_state: "held",
      claim_reclaimable: false,
      claimed_by: "agent-1",
      lease_elapsed: 1800,
      lease_remaining: 12600,
    });
    expect(res).toEqual({
      kind: "held",
      holder: "agent-1",
      held: true,
      expired: false,
      reclaimable: false,
      secsHeld: 1800,
      secsRemaining: 12600,
      secsAgo: undefined,
    });
  });

  test("reads an expired claim and forgectl's elapsed verdict", () => {
    const res = claimFromExport({
      claim_state: "expired",
      claim_reclaimable: true,
      claimed_by: "worker-3",
      lease_expired_ago: 3600,
    });
    expect(res).toEqual({
      kind: "expired",
      holder: "worker-3",
      held: false,
      expired: true,
      reclaimable: true,
      secsHeld: undefined,
      secsRemaining: undefined,
      secsAgo: 3600,
    });
  });

  test("refuses an older export instead of silently recreating lease rules", () => {
    expect(() => claimFromExport({ claimed_by: "legacy-worker" })).toThrow(
      "missing a valid claim_state",
    );
  });
});

describe("checklistFromExport", () => {
  test("normalizes a real checklist, computing progress and next-required", () => {
    const groups = checklistFromExport({
      checklist: [
        {
          id: "ship",
          title: "Ship checklist",
          ordering: "Ordered",
          items: [
            {
              id: "write-tests",
              text: "write the tests",
              state: "Completed",
              completed_by: "agent-a",
              completed_at: 100,
              evidence: "PR #7",
            },
            { id: "update-docs", text: "update the docs", state: "Pending" },
          ],
        },
      ],
    });
    expect(groups).toEqual([
      {
        id: "ship",
        title: "Ship checklist",
        ordering: "Ordered",
        items: [
          {
            id: "write-tests",
            text: "write the tests",
            state: "Completed",
            completed_by: "agent-a",
            completed_at: 100,
            evidence: "PR #7",
          },
          { id: "update-docs", text: "update the docs", state: "Pending" },
        ],
        done: 1,
        total: 2,
        complete: false,
        nextRequired: "update-docs",
      },
    ]);
  });

  test("an unordered group never reports a next-required item", () => {
    const groups = checklistFromExport({
      checklist: [
        {
          id: "misc",
          title: "Misc",
          ordering: "Unordered",
          items: [{ id: "a", text: "do a", state: "Pending" }],
        },
      ],
    });
    expect(groups[0].nextRequired).toBeNull();
  });

  test("a fully complete group reports no next-required item and complete: true", () => {
    const groups = checklistFromExport({
      checklist: [
        {
          id: "ship",
          title: "Ship",
          ordering: "Ordered",
          items: [
            { id: "a", text: "a", state: "Completed", completed_by: "x", completed_at: 1 },
          ],
        },
      ],
    });
    expect(groups[0]).toMatchObject({ complete: true, nextRequired: null });
  });

  test("a feature with no checklist reads its legacy acceptance_criteria as one pending group", () => {
    const groups = checklistFromExport({
      checklist: [],
      acceptance_criteria: ["first criterion", "second criterion"],
    });
    expect(groups).toEqual([
      {
        id: LEGACY_CHECKLIST_GROUP_ID,
        title: "Acceptance Criteria (legacy)",
        ordering: "Unordered",
        items: [
          { id: "legacy-1", text: "first criterion", state: "Pending" },
          { id: "legacy-2", text: "second criterion", state: "Pending" },
        ],
        done: 0,
        total: 2,
        complete: false,
        nextRequired: null,
      },
    ]);
  });

  test("a real checklist is never overridden by legacy criteria", () => {
    const groups = checklistFromExport({
      checklist: [{ id: "real", title: "Real", ordering: "Unordered", items: [] }],
      acceptance_criteria: ["ignored"],
    });
    expect(groups.map((g) => g.id)).toEqual(["real"]);
  });

  test("a feature with neither a checklist nor criteria has no groups", () => {
    expect(checklistFromExport({})).toEqual([]);
  });
});

describe("completionFromExport", () => {
  test("builds completion facts from an export fixture alone", () => {
    const features = completionFixture.db.features;
    expect(completionFromExport(features.merged)).toEqual({
      at: 1788048001,
      outcome: "merged",
      source: "established",
      resolution: "exact",
    });
    expect(completionFromExport(features.wontfix)).toEqual({
      at: 1788048060,
      outcome: "wontfix",
      source: "guessed",
      resolution: "exact",
    });
    expect(completionFromExport(features.todo)).toBeNull();
  });

  test("keeps archive month resolution explicit", () => {
    const completion = completionFromExport(completionFixture.db.features.month);
    expect(completion).toEqual({
      at: 1785542400,
      outcome: "merged",
      source: "unknown",
      resolution: "month",
    });
    expect(completionAtForRecent(completion)).toBeNull();
  });

  test("builds a Recently done window from the export fixture alone", () => {
    const now = 1788048100;
    const recent = Object.entries(completionFixture.db.features)
      .map(([id, feature]) => [id, completionAtForRecent(completionFromExport(feature))] as const)
      .filter(([, at]) => at !== null && now - at <= 900)
      .map(([id]) => id);
    expect(recent).toEqual(["merged", "wontfix"]);
  });

  test("keeps force-closed completions distinct", () => {
    const fact = completionFromExport({
      completed_at: 1788048001,
      completion_outcome: "force-wontfix",
      completion_source: "established",
      completion_resolution: "exact",
    });
    expect(fact?.outcome).toBe("force-wontfix");
  });

  test("refuses a partial completion fact instead of inventing missing metadata", () => {
    expect(() => completionFromExport({ completed_at: 1788048001 })).toThrow(
      "missing a valid completion_outcome",
    );
  });

  test("server has no git completion process or plan-repo configuration", async () => {
    const server = await Bun.file(new URL("./server.ts", import.meta.url)).text();
    expect(server).not.toContain("PLAN_REPO");
    expect(server).not.toContain("refreshCompletionTimes");
    expect(server).not.toContain('Bun.spawn(["git", "log"');
    expect(server).toContain('completionFromExport(f)');
  });
});

describe("formatDuration", () => {
  test("formats seconds", () => {
    expect(formatDuration(45)).toBe("45s");
    expect(formatDuration(0)).toBe("0s");
  });

  test("formats minutes and seconds", () => {
    expect(formatDuration(120)).toBe("2m");
    expect(formatDuration(150)).toBe("2m 30s");
  });

  test("formats hours and minutes", () => {
    expect(formatDuration(3600)).toBe("1h");
    expect(formatDuration(5400)).toBe("1h 30m");
    expect(formatDuration(14400)).toBe("4h");
  });

  test("handles empty or invalid inputs", () => {
    expect(formatDuration(undefined)).toBe("");
    expect(formatDuration(null)).toBe("");
  });
});

describe("shortAgentId", () => {
  test("shortens a node fingerprint but keeps the agent name", () => {
    expect(shortAgentId("e69133331ca94ca8b58149c924ea24c80c68c36aba64bcc9c008302c31c50ac3/actions-agent"))
      .toBe("e691333/actions-agent");
  });

  test("leaves agent IDs without a full node fingerprint unchanged", () => {
    expect(shortAgentId("actions-agent")).toBe("actions-agent");
    expect(shortAgentId("e691333/actions-agent")).toBe("e691333/actions-agent");
  });
});
