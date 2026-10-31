/**
 * The dashboard's reading of `forgectl show --json`: the ready picks in order,
 * and the unblocked features somebody else holds, kept apart.
 *
 *   bun test examples/dashboard
 */
import { expect, test, describe } from "bun:test";
import { parseShowJson, parseShowPlan } from "./show";

const row = (id: string, state: string, extra: Record<string, unknown> = {}) => ({
  id,
  state,
  risk: 3,
  bumped: false,
  claimed_by: null,
  ...extra,
});

describe("parseShowJson", () => {
  const json = JSON.stringify({
    trunk: { name: "main", dirty_paths: [] },
    next: {
      id: "b",
      risk: 4,
      position: "group g 'G' (#1/2), pos 2/5, deps_closed=true, blocked=[]",
    },
    ready: ["b", "a"],
    features: [
      row("a", "ready", { risk: 2 }),
      row("b", "ready", { risk: 4, bumped: true }),
      row("c", "claimed", { claimed_by: "node/cheap-loop-c" }),
      row("d", "blocked"),
      row("e", "claimed", { claimed_by: "node/cheap-loop-e" }),
    ],
  });
  const plan = parseShowJson(json, "forgectl 0.17.0 (abc123) · by superfield.co\n");

  test("ready keeps pick order and carries risk and bump", () => {
    expect(plan.ready).toEqual([
      { id: "b", risk: 4, bumped: true },
      { id: "a", risk: 2, bumped: false },
    ]);
  });

  test("unblocked but claimed features are listed apart from ready", () => {
    expect(plan.claimedUnblocked.map((r) => r.id)).toEqual(["c", "e"]);
    expect(plan.claimedUnblocked[0].claimedBy).toBe("node/cheap-loop-c");
    expect(plan.ready.map((r) => r.id)).not.toContain("c");
  });

  test("three claimed and nothing ready still names the work", () => {
    const only = parseShowJson(
      JSON.stringify({
        trunk: { name: "main", dirty_paths: [] },
        next: null,
        ready: [],
        features: ["x", "y", "z"].map((id) => row(id, "claimed")),
      }),
    );
    expect(only.ready).toEqual([]);
    expect(only.claimedUnblocked.length).toBe(3);
  });

  test("version, trunk and next come through", () => {
    expect(plan.version).toBe("0.17.0");
    expect(plan.commit).toBe("abc123");
    expect(plan.trunk).toBe("main");
    expect(plan.trunkClean).toBe(true);
    expect(plan.next.id).toBe("b");
    expect(plan.next.pos).toBe(2);
    expect(plan.next.posOf).toBe(5);
  });

  test("a dirty trunk is reported dirty", () => {
    const dirty = parseShowJson(
      JSON.stringify({ trunk: { name: "main", dirty_paths: ["a.rs"] }, ready: [], features: [] }),
    );
    expect(dirty.trunkClean).toBe(false);
    expect(dirty.next).toBeNull();
  });
});

describe("parseShowPlan (a forgectl older than `show`)", () => {
  test("reads the ready block and has no claimed list", () => {
    const text = [
      "forgectl 0.16.0 (fe4497d6) · by superfield.co",
      "  trunk: main (clean)",
      "",
      "READY NOW (1 ready, wave of 1), in pick order",
      "  a [proposed] rank=0 risk=2",
      "",
    ].join("\n");
    const plan = parseShowPlan(text);
    expect(plan.ready).toEqual([{ id: "a", risk: 2, bumped: false }]);
    expect(plan.claimedUnblocked).toEqual([]);
    expect(plan.trunkClean).toBe(true);
  });
});
