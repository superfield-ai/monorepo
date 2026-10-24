#!/usr/bin/env bun
/**
 * forgectl plan dashboard — a live view of the plan DAG.
 *
 * Polls `forgectl export` and `forgectl show-plan` on an interval, and pushes a new
 * snapshot to every connected browser over SSE whenever the plan actually
 * changed. `export` carries the structured plan; `show-plan` carries the
 * readiness verdict and pick order, which are the tool's own judgement rather
 * than something this server should re-derive.
 *
 * Multi-repo: pass repo paths as positional CLI args, or set DASHBOARD_REPOS
 * (colon-separated). Falls back to a single repo at REPO_ROOT (the old default).
 */

import { resolve, join, basename } from "node:path";
import { existsSync, statSync } from "node:fs";
import {
  parseTestTotals,
  dedupeCiFailures,
  claimFromExport,
  completionFromExport,
  completionAtForRecent,
  checklistFromExport,
} from "./ci.ts";

const REPO_ROOT = resolve(import.meta.dir, "..", "..");
const PUBLIC_DIR = join(import.meta.dir, "public");
const PORT = Number(Bun.env.PORT ?? 8787);
const HOST = Bun.env.HOST ?? "0.0.0.0";
const POLL_MS = Number(Bun.env.POLL_MS ?? 5000);
const HEARTBEAT_MS = 15_000;

// ---------------------------------------------------------------- project setup

/** Resolve the forgectl binary: `$FORGECTL_BIN`, else the installed one on PATH. */
function resolveBinaryFor(_root: string): string {
  return Bun.env.FORGECTL_BIN || (Bun.which("forgectl") ?? "forgectl");
}

interface Project {
  id: string;
  label: string;
  root: string;
  binary: string;
  // Per-project SSE state
  clients: Set<ReadableStreamDefaultController>;
  current: any;
  currentJson: string;
  currentHash: string;
  lastError: string | null;
  history: any[];
}

function makeProject(root: string): Project {
  const id = basename(root);
  return {
    id,
    label: id,
    root,
    binary: resolveBinaryFor(root),
    clients: new Set(),
    current: null,
    currentJson: "{}",
    currentHash: "",
    lastError: null,
    history: [],
  };
}

/** Resolve the list of projects from CLI args → env → fallback. */
function resolveProjects(): Project[] {
  // Positional args: filter out flags (starting with -) and the script name
  const args = Bun.argv.slice(2).filter((a) => !a.startsWith("-") && a !== "");
  if (args.length > 0) {
    return args.map((p) => makeProject(resolve(p)));
  }
  const envRepos = Bun.env.DASHBOARD_REPOS;
  if (envRepos) {
    return envRepos
      .split(":")
      .map((p) => p.trim())
      .filter(Boolean)
      .map((p) => makeProject(resolve(p)));
  }
  return [makeProject(REPO_ROOT)];
}

const USAGE = `Usage: bun examples/dashboard/server.ts [options] [repo-path...]

Serve a live dashboard of one or more forgectl plans.

Arguments:
  repo-path    a repository with a forgectl plan; repeat for several.
               Default: $DASHBOARD_REPOS (colon-separated), else this repo.
               The server exits 1 before listening if any path is missing
               or has no plan (forgectl tree-status reports why).

Options:
  -h, --help   print this help and exit

Environment:
  PORT           listen port (default 8787)
  HOST           listen address (default 0.0.0.0; 127.0.0.1 keeps it local)
  POLL_MS        how often to re-read the plan (default 5000)
  FORGECTL_BIN   the forgectl binary to run
  DASHBOARD_REPOS  colon-separated repo paths, used when none are given

Endpoints: / (dashboard), /events (SSE), /api/plan, /healthz

Examples:
  bun examples/dashboard/server.ts                     # this repo
  bun examples/dashboard/server.ts ~/src/a ~/src/b     # two projects, one page
  DASHBOARD_REPOS=~/src/a:~/src/b bun examples/dashboard/server.ts
`;

if (Bun.argv.slice(2).some((a) => a === "--help" || a === "-h")) {
  console.log(USAGE);
  process.exit(0);
}

/**
 * Why `root` cannot be served, or null when it can. Asks forgectl itself:
 * `tree-status --porcelain` prints `applicable 1` only where it finds a plan,
 * and otherwise a `reason` line such as `no-database`.
 */
function projectProblem(project: Project): string | null {
  if (!existsSync(project.root) || !statSync(project.root).isDirectory()) {
    return "no such directory";
  }
  let proc;
  try {
    proc = Bun.spawnSync([project.binary, "tree-status", "--porcelain"], {
      cwd: project.root,
      stdout: "pipe",
      stderr: "pipe",
    });
  } catch (err: any) {
    return `cannot run ${project.binary}: ${err?.message ?? err}`;
  }
  const out = proc.stdout.toString();
  if (/^applicable 1$/m.test(out)) return null;
  const reason = out.match(/^reason (.+)$/m)?.[1];
  if (reason) return `no forgectl plan here (${reason})`;
  const err = proc.stderr.toString().trim().split("\n").pop();
  return `forgectl tree-status failed (exit ${proc.exitCode})${err ? `: ${err}` : ""}`;
}

const projects = resolveProjects();

const unservable = projects
  .map((p) => [p, projectProblem(p)] as const)
  .filter(([, problem]) => problem !== null);
if (unservable.length > 0) {
  for (const [p, problem] of unservable) {
    console.error(`error: ${p.root}: ${problem}`);
  }
  console.error("Run with --help for usage.");
  process.exit(1);
}
const projectMap = new Map(projects.map((p) => [p.id, p]));

function getProject(id?: string | null): Project | undefined {
  if (!id) return projects[0];
  return projectMap.get(id);
}

// ---------------------------------------------------------------- forgectl invocation

async function forgectlFor(project: Project, ...args: string[]): Promise<{ out: string; err: string }> {
  const proc = Bun.spawn([project.binary, ...args], {
    cwd: project.root,
    stdout: "pipe",
    stderr: "pipe",
  });
  const [out, err, code] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);
  if (code !== 0) throw new Error(`${project.binary} ${args.join(" ")} exited ${code}: ${err.trim()}`);
  return { out, err };
}

// ---------------------------------------------------------------- show-plan

type Ready = { id: string; risk: number; bumped: boolean };

/** show-plan is the authority on what is ready and in which order. */
function parseShowPlan(text: string) {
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
      // A note such as "most (20) are not parallel-safe" sits under the header.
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
    version: version?.[1] ?? null,
    commit: version?.[2] ?? null,
    trunk: trunk?.[1] ?? null,
    trunkState,
    trunkClean: trunkState === "clean",
    ready,
    next,
  };
}

// ------------------------------------------------------------------ payload

const DONE = new Set(["Merged", "Wontfix"]);

async function snapshot(project: Project) {
  const [exported, shown, gitRefsText] = await Promise.all([
    forgectlFor(project, "export"),
    forgectlFor(project, "show-plan"),
    (async () => {
      const proc = Bun.spawn(["git", "for-each-ref", "--format=%(refname:short) %(committerdate:unix)", "refs/heads/"], { cwd: project.root, stdout: "pipe" });
      const [out, code] = await Promise.all([new Response(proc.stdout).text(), proc.exited]);
      return code === 0 ? out : "";
    })(),
  ]);
  const gitRefs = new Map(gitRefsText.split("\n").filter(Boolean).map(l => {
    const parts = l.trim().split(" ");
    return [parts[0], Number(parts[1])];
  }));
  const parsed = JSON.parse(exported.out);
  // Envelope is {schema_version, db}; older exports were just {db:…}.
  const db = parsed.db ?? parsed;
  // The version banner goes to stderr; the plan body to stdout.
  const plan = parseShowPlan(`${shown.err}\n${shown.out}`);

  const readyRank = new Map(plan.ready.map((r, i) => [r.id, i]));
  const bumped = new Set(plan.ready.filter((r) => r.bumped).map((r) => r.id));
  const takenAt = parsed.taken_at ?? null;
  const leaseLength = parsed.lease_length ?? null;

  const groupOf: Record<string, string> = {};
  const parentOf: Record<string, string> = {};
  const groups = Object.entries(db.groups).map(([id, g]: [string, any]) => {
    // Export today: [{Feature: "id"}]. File shape: [{kind:"feature",id:"…"}].
    // Accept both so a future export switch doesn't silently empty every group.
    const kids: string[] = g.children
      .map((c: any) => {
        if (c && typeof c === "object") {
          if ("Feature" in c) return c.Feature;
          if ("Group" in c) return null; // groups don't belong in feature kids
          if (c.kind === "feature" && typeof c.id === "string") return c.id;
          if (typeof c.id === "string" && !c.kind) return c.id;
        }
        return null;
      })
      .filter((x: any): x is string => Boolean(x));
    kids.forEach((k) => (groupOf[k] = id));
    // A group's children can themselves be groups — a "phase" group whose
    // kids are whole groups (phase-flowd today). Expose that nesting, in the
    // same three shapes the feature mapping accepts, so the dashboard can
    // draw a phase as a box around its children instead of a 0/0 node.
    // Group progress above stays feature-only; this list is parentage, not
    // progress.
    const groupKids: string[] = g.children
      .map((c: any) => {
        if (c && typeof c === "object") {
          if ("Group" in c) return c.Group;
          if (c.kind === "group" && typeof c.id === "string") return c.id;
          if (typeof c.id === "string" && !c.kind) return c.id;
        }
        return null;
      })
      .filter((x: any): x is string => Boolean(x));
    groupKids.forEach((k) => (parentOf[k] = id));
    const done = kids.filter((k) => DONE.has(db.features[k]?.status)).length;
    return {
      id,
      name: g.name,
      goal: g.goal,
      deps: g.depends_on ?? g.dependsOn ?? [],
      kids,
      groupKids,
      done,
      n: kids.length,
      archived: g.active === false,
      archivedAt: g.archived_at ?? g.completed_at ?? null,
    };
  });

  const byId = new Map(groups.map((g) => [g.id, g]));
  for (const g of groups as any[]) {
    g.parent = parentOf[g.id] ?? null;
    g.blockedBy = g.deps.filter((d: string) => {
      const dep = byId.get(d);
      return dep && dep.done < dep.n;
    });
    g.state = g.done === g.n ? "done" : g.blockedBy.length ? "blocked" : "open";
  }

  const ciRuns: Array<{ id: string; output: string }> = [];
  const features: Record<string, any> = {};
  for (const [id, f] of Object.entries(db.features) as [string, any][]) {
    const out: string = f.ci_output ?? f.ciOutput ?? "";
    if (out) ciRuns.push({ id, output: out });
    const totals = out ? parseTestTotals(out) : { suites: 0, passed: 0, failed: 0, ignored: 0 };
    const ciHead = f.ci_head_sha ?? f.ciHeadSha ?? null;
    const branchName = f.branch_name ?? f.branchName ?? id;
    const branchTime = gitRefs.get(branchName) ?? null;
    const branchSha = f.branch_sha ?? f.branchSha ?? null;
    const ci = {
      ran: Boolean(ciHead),
      green: f.ci_checks_green ?? f.ciChecksGreen ?? false,
      headSha: ciHead,
      branchSha,
      // A verdict recorded against a commit that is no longer the branch head
      // is not evidence about the branch — see the gate-sha-binding feature.
      stale: Boolean(ciHead && branchSha && ciHead !== branchSha),
      behind: f.branch_behind ?? f.branchBehind ?? false,
      review: f.review_verdict ?? f.reviewVerdict ?? "None",
      mergeable: f.mergeable ?? false,
      draft: f.draft ?? false,
      reviewSha: f.review_head_sha ?? f.reviewHeadSha ?? null,
      // What forgectl recorded, versus what the stored log actually shows.
      collected: f.ci_tests_collected ?? f.ciTestsCollected ?? 0,
      executed: f.ci_tests_executed ?? f.ciTestsExecuted ?? 0,
      ...totals,
    };
    // forgectl owns claim interpretation. A missing claim_state is an
    // incompatible export, not permission for this client to invent a second
    // lease implementation and silently disagree again.
    const claim = claimFromExport(f);
    const completion = completionFromExport(f);
    features[id] = {
      ci,
      id,
      group: groupOf[id] ?? null,
      status: f.status,
      risk: f.risk,
      kind: f.kind,
      deps: f.dependencies ?? f.depends_on ?? [],
      problem: f.problem,
      branch: branchName,
      branchTime,
      claimed: f.claimed_by ?? f.claimedBy ?? null,
      claimedAt: f.claimed_at ?? f.claimedAt ?? null,
      claim,
      completion,
      archived: f.active === false,
      archivedAt: f.archived_at ?? f.completed_at ?? null,
      doneAt: completionAtForRecent(completion),
      mergeCommit: f.merge_commit ?? f.mergeCommit ?? null,
      criteria: f.acceptance_criteria ?? f.criteria ?? [],
      checklist: checklistFromExport(f),
      testPlan: f.test_plan ?? f.testPlan ?? [],
      handoff: f.agent_handoff ?? f.handoff ?? null,
      spec: f.spec_quality ?? f.specQuality ?? null,
      parallelSafe: f.parallel_safe ?? f.parallelSafe ?? false,
      touch: f.expected_touchpoints ?? f.touchpoints ?? f.touch ?? [],
      ready: readyRank.has(id),
      rank: readyRank.get(id) ?? null,
      // `bumped` is reported via show-plan's "(bumped)" suffix, but the
      // feature's own `bumped_now` is the direct source — honour either.
      bumped: bumped.has(id) || Boolean(f.bumped_now ?? f.bumpedNow),
    };
  }

  let unknownDone = 0;
  let guessedDone = 0;
  for (const f of Object.values(features) as any[]) {
    if (!DONE.has(f.status)) continue;
    if (f.doneAt === null) unknownDone++;
    if (f.completion?.source === "guessed") guessedDone++;
  }

  const all = Object.values(features);
  const activeFeatures = all.filter((f: any) => !f.archived);
  const archivedFeatures = all.filter((f: any) => f.archived);
  const activeDoneCount = activeFeatures.filter((f: any) => DONE.has(f.status)).length;
  const totalDone = all.filter((f: any) => DONE.has(f.status)).length;
  const totalMerged = all.filter((f: any) => f.status === "Merged").length;
  const totalWontfix = all.filter((f: any) => f.status === "Wontfix").length;
  const activeGroups = groups.filter((g: any) => !g.archived);
  const totalGroups = groups.length;

  const ran = all.filter((f: any) => f.ci.ran);
  const ciFailures = dedupeCiFailures(ciRuns);
  const ciSummary = {
    command: db.ci_command,
    branches: all.length,
    runs: ran.length,
    green: ran.filter((f: any) => f.ci.green).length,
    red: ran.filter((f: any) => !f.ci.green).length,
    neverRun: all.length - ran.length,
    stale: ran.filter((f: any) => f.ci.stale).length,
    suites: ran.reduce((a: number, f: any) => a + f.ci.suites, 0),
    passed: ran.reduce((a: number, f: any) => a + f.ci.passed, 0),
    failed: ran.reduce((a: number, f: any) => a + f.ci.failed, 0),
    ignored: ran.reduce((a: number, f: any) => a + f.ci.ignored, 0),
    distinctFailures: ciFailures.length,
  };

  return {
    generatedAt: Date.now(),
    meta: {
      version: plan.version,
      commit: plan.commit,
      trunk: plan.trunk,
      trunkState: plan.trunkState,
      trunkClean: plan.trunkClean,
      ci: db.ci_command,
      pollMs: POLL_MS,
      featuresTotal: activeFeatures.length,
      featuresDone: activeDoneCount,
      featuresArchived: archivedFeatures.length,
      allFeaturesTotal: all.length,
      totalDone,
      totalMerged,
      totalWontfix,
      totalGroups,
      groupsArchived: groups.filter((g: any) => g.archived).length,
      merged: activeFeatures.filter((f: any) => f.status === "Merged").length,
      wontfix: activeFeatures.filter((f: any) => f.status === "Wontfix").length,
      groupsTotal: activeGroups.length,
      groupsComplete: activeGroups.filter((g: any) => g.state === "done").length,
      groupsOpen: activeGroups.filter((g: any) => g.state === "open").length,
      groupsBlocked: activeGroups.filter((g: any) => g.state === "blocked").length,
    },
    groups,
    features,
    readyOrder: plan.ready.map((r) => r.id),
    next: plan.next,
    ciSummary,
    ciFailures,
    doneUnknownTime: unknownDone,
    doneGuessedTime: guessedDone,
    takenAt,
    leaseLength,
  };
}

// ---------------------------------------------------------------- broadcast helpers

const encoder = new TextEncoder();
const HISTORY_MAX = 20;

const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);

/** Only what changed between two snapshots. Features are diffed per entry:
 *  one edited feature is a couple of KB, where the whole plan is ~117 KB. */
function makePatch(from: any, to: any) {
  const features: Record<string, any> = {};
  for (const [id, f] of Object.entries(to.features)) {
    if (!same(from.features[id], f)) features[id] = f;
  }
  const removed = Object.keys(from.features).filter((id) => !(id in to.features));
  const patch: any = {
    from: from.generatedAt,
    generatedAt: to.generatedAt,
    meta: to.meta,          // ~15 scalars
    readyOrder: to.readyOrder,
    next: to.next,
    ciSummary: to.ciSummary,
    doneUnknownTime: to.doneUnknownTime,
    doneGuessedTime: to.doneGuessedTime,
    features,
  };
  if (!same(from.ciFailures, to.ciFailures)) patch.ciFailures = to.ciFailures;
  if (!same(from.groups, to.groups)) patch.groups = to.groups;
  if (removed.length) patch.removedFeatures = removed;
  return patch;
}

function pushToProject(project: Project, event: string, data: string, id?: number) {
  const head = id === undefined ? "" : `id: ${id}\n`;
  const frame = encoder.encode(`${head}event: ${event}\ndata: ${data}\n\n`);
  for (const c of project.clients) {
    try {
      c.enqueue(frame);
    } catch {
      project.clients.delete(c);
    }
  }
}

/** Hash the plan without the timestamp, so an unchanged plan pushes nothing. */
function planHash(snap: any): string {
  const { generatedAt, ...rest } = snap;
  return Bun.hash(JSON.stringify(rest)).toString(16);
}

async function pollProject(project: Project) {
  try {
    const snap = await snapshot(project);
    const hash = planHash(snap);
    if (project.lastError) {
      project.lastError = null;
      pushToProject(project, "planok", "{}");
    }
    if (hash === project.currentHash) return;
    const previous = project.current;
    project.current = snap;
    project.currentJson = JSON.stringify(snap);
    project.currentHash = hash;
    project.history.push(snap);
    if (project.history.length > HISTORY_MAX) project.history.shift();

    // Every connected client was brought to `previous` on connect and has had
    // every patch since, so one patch off `previous` is correct for all of them.
    let wire = project.currentJson;
    if (previous) {
      const patch = makePatch(previous, snap);
      wire = JSON.stringify(patch);
      pushToProject(project, "patch", wire, snap.generatedAt);
    } else {
      pushToProject(project, "plan", project.currentJson, snap.generatedAt);
    }
    console.log(
      `[${new Date().toISOString()}] [${project.id}] plan changed → ${snap.meta.featuresDone}/${snap.meta.featuresTotal} done, ` +
        `${snap.readyOrder.length} ready · sent ${(wire.length / 1024).toFixed(1)} KB ` +
        `(full is ${(project.currentJson.length / 1024).toFixed(1)} KB) to ${project.clients.size} client(s)`,
    );
  } catch (err: any) {
    const msg = String(err?.message ?? err);
    if (msg !== project.lastError) {
      project.lastError = msg;
      console.error(`[${new Date().toISOString()}] [${project.id}] poll failed: ${msg}`);
      pushToProject(project, "planerror", JSON.stringify({ message: msg }));
    }
  }
}

// ---------------------------------------------------------------- startup

// Initial poll per project; warn on failure but continue if at least one succeeds.
for (const project of projects) {
  await pollProject(project).catch((err) => {
    console.warn(`[startup] project ${project.id} initial poll failed: ${err?.message ?? err}`);
  });
}

const allFailed = projects.every((p) => p.current === null);
if (allFailed) {
  console.error(`Could not read the plan for any project. Is the release binary built?`);
  process.exit(1);
}

// One poll interval per project.
for (const project of projects) {
  setInterval(() => pollProject(project), POLL_MS);
}

// Shared heartbeat: ping all clients across all projects.
setInterval(() => {
  const ping = encoder.encode(`: ping\n\n`);
  for (const project of projects) {
    for (const c of project.clients) {
      try {
        c.enqueue(ping);
      } catch {
        project.clients.delete(c);
      }
    }
  }
}, HEARTBEAT_MS);

// ------------------------------------------------------------------- server

const projectsListJson = JSON.stringify(
  projects.map((p) => ({ id: p.id, label: p.label, root: p.root }))
);

const server = Bun.serve({
  port: PORT,
  hostname: HOST,
  idleTimeout: 0,
  async fetch(req) {
    const url = new URL(req.url);
    const { pathname } = url;
    const projectId = url.searchParams.get("project");

    if (pathname === "/api/projects") {
      return new Response(projectsListJson, {
        headers: { "content-type": "application/json", "cache-control": "no-store" },
      });
    }

    if (pathname === "/events") {
      const project = getProject(projectId);
      if (!project) return new Response("Unknown project", { status: 404 });

      // A page served hydrated already holds a version; a reconnecting
      // EventSource names its last one in Last-Event-ID. Either way, send the
      // smallest thing that makes the client current.
      const since = Number(url.searchParams.get("since") ?? req.headers.get("last-event-id") ?? 0);
      const base = since ? project.history.find((h) => h.generatedAt === since) : null;

      let opening: string;
      if (base && project.current && base.generatedAt === project.current.generatedAt) {
        opening = `event: synced\ndata: ${JSON.stringify({ generatedAt: project.current.generatedAt })}\n\n`;
      } else if (base && project.current) {
        opening = `id: ${project.current.generatedAt}\nevent: patch\ndata: ${JSON.stringify(makePatch(base, project.current))}\n\n`;
      } else {
        opening = `id: ${project.current?.generatedAt ?? 0}\nevent: plan\ndata: ${project.currentJson}\n\n`;
      }

      let self: ReadableStreamDefaultController;
      const stream = new ReadableStream({
        start(controller) {
          self = controller;
          project.clients.add(controller);
          controller.enqueue(encoder.encode(`retry: 3000\n\n`));
          controller.enqueue(encoder.encode(opening));
        },
        cancel() {
          project.clients.delete(self);
        },
      });
      return new Response(stream, {
        headers: {
          "content-type": "text/event-stream; charset=utf-8",
          "cache-control": "no-cache, no-transform",
          connection: "keep-alive",
          // Tell any reverse proxy in front of us not to buffer the stream.
          "x-accel-buffering": "no",
        },
      });
    }

    if (pathname === "/api/plan") {
      const project = getProject(projectId);
      if (!project) return new Response("Unknown project", { status: 404 });
      if (!project.current) {
        return Response.json(
          { error: project.lastError ?? "no snapshot yet" },
          { status: 503, headers: { "cache-control": "no-store" } }
        );
      }
      return new Response(project.currentJson, {
        headers: { "content-type": "application/json", "cache-control": "no-store" },
      });
    }

    if (pathname === "/healthz") {
      const health = projects.map((p) => ({
        id: p.id,
        ok: !p.lastError,
        clients: p.clients.size,
        error: p.lastError,
      }));
      const allOk = health.every((h) => h.ok);
      return Response.json({ ok: allOk, projects: health });
    }

    // The shell goes out already hydrated: the first paint renders the real
    // plan, with no loading state and no fetch waterfall behind it.
    if (pathname === "/" || pathname === "/index.html") {
      // Determine the active project: prefer ?project= param, then localStorage
      // is client-side, so we just default to the first project here.
      const activeProject = getProject(projectId) ?? projects[0];
      const shell = await Bun.file(join(PUBLIC_DIR, "index.html")).text();
      // `</script>` inside a JSON island would close the tag early.
      const island = (activeProject.current
        ? JSON.stringify({
            ...JSON.parse(activeProject.currentJson),
            projects: projects.map((p) => ({ id: p.id, label: p.label })),
            activeProject: activeProject.id,
          })
        : JSON.stringify({
            error: activeProject.lastError ?? "poll failed",
            projects: projects.map((p) => ({ id: p.id, label: p.label })),
            activeProject: activeProject.id,
          })
      ).replace(/</g, "\\u003c");
      return new Response(shell.replace("__PLAN_BOOTSTRAP__", island), {
        headers: { "content-type": "text/html; charset=utf-8", "cache-control": "no-store" },
      });
    }

    // Other static files out of public/, with a traversal guard. no-store so
    // a browser can never keep serving a stale app.js/dag-layout.js after a
    // deploy — the JS drives the whole DAG view, so a cached copy would pin
    // the page to an old layout while the server runs new code.
    const target = resolve(PUBLIC_DIR, pathname.slice(1));
    if (target.startsWith(PUBLIC_DIR)) {
      const file = Bun.file(target);
      if (await file.exists()) {
        return new Response(file, { headers: { "cache-control": "no-store" } });
      }
    }

    return new Response("Not found", { status: 404 });
  },
});

console.log(`forgectl dashboard`);
for (const p of projects) {
  console.log(`  project  ${p.id.padEnd(10)} ${p.root.padEnd(40)}  (binary: ${p.binary})`);
}
console.log(`  polling  every ${POLL_MS}ms`);
console.log(`  serving  http://${HOST}:${server.port}/`);
