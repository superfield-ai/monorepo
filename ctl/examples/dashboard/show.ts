/**
 * What the dashboard reads of `forgectl show --json` (and, against a build that
 * predates `show`, of `forgectl show-plan` text).
 *
 * `show` is the authority on what is ready, in which order, and what is
 * unblocked but held by someone else (owner decision, 31 October 2026,
 * `forgectl-unified-show-and-next`). The dashboard used to parse `show-plan`
 * text, which listed only unclaimed work: three unblocked features claimed by
 * a worker left "up next" empty. Both lists come through here now.
 */

export type Ready = { id: string; risk: number; bumped: boolean };
export type Held = { id: string; risk: number; claimedBy: string | null };

export type PlanRead = {
  version: string | null;
  commit: string | null;
  trunk: string | null;
  trunkState: string | null;
  trunkClean: boolean;
  /** Unblocked and unclaimed, in pick order. */
  ready: Ready[];
  /** Unblocked, held by someone else. Empty when the binary cannot say. */
  claimedUnblocked: Held[];
  next: any;
};

/** The version banner goes to stderr; JSON goes to stdout. */
function banner(text: string) {
  return /^forgectl (\S+) \(([0-9a-f]+)\)/m.exec(text);
}

/** `group <id> '<name>' (#i/n), pos p/q, deps_closed=<b>, blocked=[..]` */
function nextFromPosition(id: string, risk: number, position: string | null) {
  const g = position
    ? /^\s*group (\S+) '(.*)' \(#(\d+)\/(\d+)\), pos (\d+)\/(\d+), deps_closed=(\w+), blocked=\[([^\]]*)\]/.exec(position)
    : null;
  return {
    id,
    risk,
    groupId: g?.[1] ?? null,
    groupIndex: g ? Number(g[3]) : null,
    groupCount: g ? Number(g[4]) : null,
    pos: g ? Number(g[5]) : null,
    posOf: g ? Number(g[6]) : null,
    depsClosed: g ? g[7] === "true" : null,
    blocked: g && g[8].trim() ? g[8].split(",").map((x) => x.trim()) : [],
  };
}

/** Read `forgectl show --json`. `stderr` carries the version banner. */
export function parseShowJson(stdout: string, stderr = ""): PlanRead {
  const j = JSON.parse(stdout);
  const v = banner(stderr);
  const rows: any[] = j.features ?? [];
  const byState = (state: string) => rows.filter((r) => r.state === state);
  const dirty: string[] = j.trunk?.dirty_paths ?? [];
  const trunkState = j.trunk ? (dirty.length ? `${dirty.length} uncommitted path(s)` : "clean") : null;
  // `ready` lists ids in pick order; the rows carry risk and bumped.
  const rowOf = new Map(rows.map((r) => [r.id, r] as const));
  const ready: Ready[] = (j.ready ?? []).map((id: string) => ({
    id,
    risk: Number(rowOf.get(id)?.risk ?? 0),
    bumped: Boolean(rowOf.get(id)?.bumped),
  }));
  const claimedUnblocked: Held[] = byState("claimed").map((r) => ({
    id: r.id,
    risk: Number(r.risk),
    claimedBy: r.claimed_by ?? null,
  }));
  return {
    version: v?.[1] ?? null,
    commit: v?.[2] ?? null,
    trunk: j.trunk?.name ?? null,
    trunkState,
    trunkClean: trunkState === "clean",
    ready,
    claimedUnblocked,
    next: j.next ? nextFromPosition(j.next.id, Number(j.next.risk), j.next.position ?? null) : null,
  };
}

/**
 * Fallback for a forgectl older than `show`: the `show-plan` text. It cannot
 * name claimed-but-unblocked work, so that list is empty.
 */
export function parseShowPlan(text: string) {
  const version = /^forgectl (\S+) \(([0-9a-f]+)\)/m.exec(text);
  const trunk = /^\s*trunk: (\S+)(?:\s+\((.+?)\)|\s+—\s+(.+?))?\s*$/m.exec(text);
  const trunkState = trunk ? (trunk[2] ?? trunk[3] ?? null) : null;

  // Walk lines rather than regex-slicing blocks: with the `m` flag a `$`
  // alternative would end the capture at the first line break, not the block.
  const lines = text.split("\n");
  const ready: Ready[] = [];
  // forgectl 0.11 prints `READY NOW (21 ready, wave of 1), in pick order` and
  // puts `rank=N` between the state and the risk on each row.
  const readyAt = lines.findIndex((l) => /^READY NOW \(\d+/.test(l));
  if (readyAt >= 0) {
    for (const line of lines.slice(readyAt + 1)) {
      if (!line.trim()) break;
      // A note such as "most (20) are max_speculative already filled" sits under the header.
      // Skip it; the block ends at the first blank line.
      const m = /^\s+(\S+)\s+\[([^\]]+)\](?:\s+rank=-?\d+)?\s+risk=(\d+)(\s+\(bumped\))?/.exec(line);
      if (!m) continue;
      ready.push({ id: m[1], risk: Number(m[3]), bumped: Boolean(m[4]) });
    }
  }

  let next = null;
  const nextAt = lines.findIndex((l) => l.trim() === "NEXT");
  if (nextAt >= 0) {
    const head = /^\s+(\S+) \(risk (\d+)\)/.exec(lines[nextAt + 1] ?? "");
    const groupLine = lines
      .slice(nextAt + 1, nextAt + 8)
      .find((l) => /^\s+group \S+ '/.test(l)) ?? "";
    const g = /^\s+group (\S+) '(.*)' \(#(\d+)\/(\d+)\), pos (\d+)\/(\d+), deps_closed=(\w+), blocked=\[([^\]]*)\]/.exec(groupLine);
    if (head) {
      next = {
        id: head[1],
        risk: Number(head[2]),
        groupId: g?.[1] ?? null,
        groupIndex: g ? Number(g[3]) : null,
        groupCount: g ? Number(g[4]) : null,
        pos: g ? Number(g[5]) : null,
        posOf: g ? Number(g[6]) : null,
        depsClosed: g ? g[7] === "true" : null,
        blocked: g && g[8].trim() ? g[8].split(",").map((x) => x.trim()) : [],
      };
    }
  }

  return {
    claimedUnblocked: [] as Held[],
    version: version?.[1] ?? null,
    commit: version?.[2] ?? null,
    trunk: trunk?.[1] ?? null,
    trunkState,
    trunkClean: trunkState === "clean",
    ready,
    next,
  };
}

