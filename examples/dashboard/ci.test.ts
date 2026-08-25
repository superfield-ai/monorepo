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
  getClaimState,
  formatDuration,
  CLAIM_LEASE_SECS,
} from "./ci.ts";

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

describe("getClaimState", () => {
  const now = 1_700_000_000;

  test("unclaimed feature when claimed_by is absent", () => {
    const res = getClaimState({ status: "Specced" }, now);
    expect(res).toEqual({
      kind: "unclaimed",
      holder: null,
      held: false,
      expired: false,
      reclaimable: true,
    });
  });

  test("unclaimed feature when claimed_by is null or empty", () => {
    const res = getClaimState({ claimed_by: null, claimed_at: now - 100 }, now);
    expect(res.kind).toBe("unclaimed");
    expect(res.held).toBe(false);
    expect(res.reclaimable).toBe(true);
  });

  test("active claim within 4h lease (14400s)", () => {
    const claimedAt = now - 1800; // 30 minutes ago
    const res = getClaimState({ claimed_by: "agent-1", claimed_at: claimedAt }, now);
    expect(res).toEqual({
      kind: "held",
      holder: "agent-1",
      held: true,
      expired: false,
      reclaimable: false,
      secsHeld: 1800,
      secsRemaining: 12600,
    });
  });

  test("active claim at boundary just before 4h lease expires", () => {
    const claimedAt = now - (CLAIM_LEASE_SECS - 1);
    const res = getClaimState({ claimed: "agent-2", claimedAt }, now);
    expect(res.kind).toBe("held");
    expect(res.held).toBe(true);
    expect(res.expired).toBe(false);
    expect(res.reclaimable).toBe(false);
    expect(res.secsHeld).toBe(14399);
    expect(res.secsRemaining).toBe(1);
  });

  test("expired claim exactly at 4h lease (14400s)", () => {
    const claimedAt = now - CLAIM_LEASE_SECS;
    const res = getClaimState({ claimed_by: "agent-1", claimed_at: claimedAt }, now);
    expect(res).toEqual({
      kind: "expired",
      holder: "agent-1",
      held: false,
      expired: true,
      reclaimable: true,
      secsHeld: 14400,
      secsAgo: 0,
    });
  });

  test("expired claim well past 4h lease is reclaimable", () => {
    const claimedAt = now - 18000; // 5 hours ago (1 hour expired)
    const res = getClaimState({ claimed_by: "worker-3", claimed_at: claimedAt }, now);
    expect(res).toEqual({
      kind: "expired",
      holder: "worker-3",
      held: false,
      expired: true,
      reclaimable: true,
      secsHeld: 18000,
      secsAgo: 3600,
    });
  });

  test("missing claimed_at defaults to 0 and counts as expired", () => {
    const res = getClaimState({ claimed_by: "legacy-worker" }, now);
    expect(res.kind).toBe("expired");
    expect(res.held).toBe(false);
    expect(res.expired).toBe(true);
    expect(res.reclaimable).toBe(true);
    expect(res.secsHeld).toBe(now);
  });

  test("completed feature (Merged) treats claim as released", () => {
    const res = getClaimState(
      { status: "Merged", claimed_by: "agent-1", claimed_at: now - 500 },
      now,
    );
    expect(res).toEqual({
      kind: "released",
      holder: "agent-1",
      held: false,
      expired: false,
      reclaimable: true,
    });
  });

  test("completed feature (Wontfix) treats claim as released", () => {
    const res = getClaimState(
      { status: "Wontfix", claimed_by: "agent-2", claimed_at: now - 200 },
      now,
    );
    expect(res.kind).toBe("released");
    expect(res.held).toBe(false);
    expect(res.reclaimable).toBe(true);
  });

  test("archived feature treats claim as released", () => {
    const res = getClaimState(
      { status: "Proposed", archived_at: now - 1000, claimed_by: "agent-3", claimed_at: now - 200 },
      now,
    );
    expect(res.kind).toBe("released");
    expect(res.held).toBe(false);
    expect(res.reclaimable).toBe(true);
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
