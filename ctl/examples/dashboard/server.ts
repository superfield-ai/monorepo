#!/usr/bin/env bun
/**
 * forgectl plan dashboard — a live view of the plan DAG.
 *
 * Polls the compact dashboard overview, readiness and dev queue, then streams
 * only changed rows. History, recorded CI, and full specs load on demand.
 *
 * Multi-repo: pass repo paths as positional CLI args, or set DASHBOARD_REPOS
 * (colon-separated). Falls back to a single repo at REPO_ROOT (the old default).
 */

import { resolve, join, basename } from "node:path";
import { existsSync, statSync } from "node:fs";
import { parseShowJson, parseShowPlan, parseQueueJson, applyQueue, type PlanRead, type QueueRead } from "./show";
import {
  parseTestTotals,
  dedupeCiFailures,
  claimFromExport,
  completionFromExport,
  completionAtForRecent,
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
  currentIsland: string;
  currentHash: string;
  lastError: string | null;
  history: any[];
  sections: Map<string, { expires: number; result: Promise<any> }>;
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
    currentIsland: "",
    currentHash: "",
    lastError: null,
    history: [],
    sections: new Map(),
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
  WORKCTL_BIN    the workctl binary whose queue --json orders "up next"
  DASHBOARD_REPOS  colon-separated repo paths, used when none are given

Endpoints: / (dashboard), /events (SSE), /api/plan, /api/section, /api/feature, /healthz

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

// ---------------------------------------------------------------- show

// ------------------------------------------------------------------ payload

const DONE = new Set(["Merged", "Wontfix"]);

/**
 * `forgectl show --json` is the authority on what is ready and what is
 * unblocked but claimed. A forgectl older than `show` refuses the subcommand
 * (exit 2), and the dashboard reads `show-plan` text from it instead, which
 * cannot name claimed work.
 */
async function readPlan(project: Project): Promise<PlanRead> {
  try {
    const r = await forgectlFor(project, "show", "--json");
    return parseShowJson(r.out, r.err);
  } catch (e) {
    if (!/exited 2\b/.test(String((e as Error).message))) throw e;
    const r = await forgectlFor(project, "show-plan");
    return parseShowPlan(`${r.err}\n${r.out}`);
  }
}

/** Resolve the workctl binary: `$WORKCTL_BIN`, else the installed one on PATH, else none. */
function resolveWorkctl(): string | null {
  return Bun.env.WORKCTL_BIN || Bun.which("workctl");
}

/**
 * `workctl queue --json`, the dev queue, or null when there is no workctl or
 * it predates `queue` (it refuses an unknown subcommand). Read-only: it starts
 * no loop, no agent and no flowd.
 */
async function readQueue(project: Project): Promise<QueueRead | null> {
  const bin = resolveWorkctl();
  if (!bin) return null;
  try {
    const proc = Bun.spawn([bin, "queue", "--json"], { cwd: project.root, stdout: "pipe", stderr: "pipe" });
    const [out, code] = await Promise.all([new Response(proc.stdout).text(), proc.exited]);
    return code === 0 ? parseQueueJson(out) : null;
  } catch {
    return null;
  }
}

async function readGitRefs(project: Project) {
  const proc = Bun.spawn(["git", "for-each-ref", "--format=%(refname:short) %(committerdate:unix)", "refs/heads/"], {
    cwd: project.root, stdout: "pipe", stderr: "ignore",
  });
  const [out, code] = await Promise.all([new Response(proc.stdout).text(), proc.exited]);
  return new Map((code === 0 ? out : "").split("\n").filter(Boolean).map((line) => {
    const [name, time] = line.split(" ");
    return [name, Number(time)] as const;
  }));
}

function ciFor(f: any, totals = { suites: 0, passed: 0, failed: 0, ignored: 0 }) {
  const headSha = f.ci_head_sha ?? null;
  const branchSha = f.branch_sha ?? null;
  return {
    ran: Boolean(headSha), green: f.ci_checks_green ?? false, headSha, branchSha,
    stale: Boolean(headSha && branchSha && headSha !== branchSha),
    behind: f.branch_behind ?? false, mergeable: f.mergeable ?? false, draft: f.draft ?? false,
    ...totals,
  };
}

async function snapshot(project: Project, month?: string) {
  const [result, listed, queue, gitRefs] = await Promise.all([
    month ? forgectlFor(project, "dashboard-view", "history", month) : forgectlFor(project, "dashboard-view", "overview"),
    month ? null : readPlan(project),
    month ? null : readQueue(project),
    month ? new Map<string, number>() : readGitRefs(project),
  ]);
  const db = JSON.parse(result.out);
  const plan = listed && applyQueue(listed, queue);

  const readyRank = new Map((plan?.ready ?? []).map((r, i) => [r.id, i]));
  // Unblocked and barrier-complete, but another caller holds the claim.
  const claimedUnblocked = new Map((plan?.claimedUnblocked ?? []).map((r) => [r.id, r]));
  const bumped = new Set((plan?.ready ?? []).filter((r) => r.bumped).map((r) => r.id));


  const groupOf: Record<string, string> = Object.create(null);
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
    const done = g.completed_children;
    return {
      id,
      name: g.name,
      goal: g.goal,
      deps: g.depends_on ?? g.dependsOn ?? [],
      kids,
      done,
      n: g.feature_count,
      archived: g.active === false,
    };
  });

  const byId = new Map(groups.map((g) => [g.id, g]));
  for (const g of groups as any[]) {
    g.blockedBy = g.deps.filter((d: string) => {
      const dep = byId.get(d);
      return dep && dep.done < dep.n;
    });
  }

  const features: Record<string, any> = Object.create(null);
  for (const [id, f] of Object.entries(db.features) as [string, any][]) {
    const ci = ciFor(f);
    const branchName = f.branch_name ?? id;
    const branchTime = gitRefs.get(branchName) ?? null;
    const claim = {
      ...claimFromExport(f),
      startedAt: f.claimed_at,
      expiresAt: f.claimed_at == null ? null : f.claimed_at + db.lease_length,
    };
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
      claim,
      completion,
      archived: f.active === false,
      archivedAt: f.archived_at ?? f.completed_at ?? null,
      doneAt: completionAtForRecent(completion),
      mergeCommit: f.merge_commit ?? f.mergeCommit ?? null,
      hasCriteria: f.has_criteria,
      specced: f.specced,
      detailRevision: f.detail_revision,
      ready: readyRank.has(id),
      // Distinct from `ready`: nothing blocks it, somebody already has it.
      unblockedClaimed: claimedUnblocked.has(id),
      rank: readyRank.get(id) ?? null,
      // `bumped` is reported via show's `bumped` field, but the
      // feature's own `bumped_now` is the direct source — honour either.
      bumped: bumped.has(id) || Boolean(f.bumped_now ?? f.bumpedNow),
    };
  }

  if (!plan) return { groups, features };
  const guessedDone = Object.values(features).filter((f) => f.doneAt && f.completion?.source === "guessed").length;

  const all = Object.values(features);
  const activeFeatures = all.filter((f: any) => !f.archived);
  const activeDoneCount = activeFeatures.filter((f: any) => DONE.has(f.status)).length;
  const activeGroups = groups.filter((g: any) => !g.archived);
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
      featuresArchived: db.archived_features,
      allFeaturesTotal: activeFeatures.length + db.archived_features,
      totalDone: activeDoneCount + db.archived_features,
      merged: activeFeatures.filter((f: any) => f.status === "Merged").length,
      wontfix: activeFeatures.filter((f: any) => f.status === "Wontfix").length,
      groupsTotal: activeGroups.length,
    },
    groups,
    features,
    readyOrder: (plan?.ready ?? []).map((r) => r.id),
    orderSource: plan.orderSource,
    claimedUnblockedOrder: (plan?.claimedUnblocked ?? []).map((r) => r.id),
    next: plan.next,
    doneGuessedTime: guessedDone,
  };
}

async function ciSection(project: Project) {
  const [result, gitRefs] = await Promise.all([
    forgectlFor(project, "dashboard-view", "ci"),
    readGitRefs(project),
  ]);
  const db = JSON.parse(result.out);
  const features = Object.entries(db.features).map(([id, f]: [string, any]) => ({
    id, branchTime: gitRefs.get(f.branch_name) ?? null,
    ci: ciFor(f, parseTestTotals(f.ci_output ?? "")),
  }));
  const ran = features.filter((f) => f.ci.ran);
  ran.sort((a, b) => (b.branchTime ?? 0) - (a.branchTime ?? 0) || a.id.localeCompare(b.id));
  const ciFailures = dedupeCiFailures(Object.entries(db.features)
    .map(([id, f]: [string, any]) => ({ id, output: f.ci_output ?? "" })));
  return {
    runs: ran, ciFailures,
    ciSummary: {
      command: db.ci_command,
      branches: db.branches,
      runs: ran.length,
      green: ran.filter((f) => f.ci.green).length,
      red: ran.filter((f) => !f.ci.green).length,
      neverRun: db.branches - ran.length,
      stale: ran.filter((f) => f.ci.stale).length,
      suites: ran.reduce((n, f) => n + f.ci.suites, 0),
      passed: ran.reduce((n, f) => n + f.ci.passed, 0),
      failed: ran.reduce((n, f) => n + f.ci.failed, 0),
    },
  };
}

async function featureDetail(project: Project, id: string) {
  const result = await forgectlFor(project, "dashboard-view", "feature", "--", id);
  const f = JSON.parse(result.out);
  return {
    status: f.status, risk: f.risk, kind: f.kind, deps: f.dependencies, branch: f.branch_name,
    claim: claimFromExport(f), archived: f.active === false, archivedAt: f.archived_at,
    completion: completionFromExport(f), specced: f.specced,
    problem: f.problem, criteria: f.acceptance_criteria, testPlan: f.test_plan,
    handoff: f.agent_handoff, touch: f.expected_touchpoints,
    ci: ciFor(f, parseTestTotals(f.ci_output ?? "")),
  };
}

async function sectionFor(project: Project, section: string, month: string | null) {
  const key = month ? "history:" + month : section;
  const cached = project.sections.get(key);
  if (cached && cached.expires > Date.now()) return cached.result;
  const result = section === "ci" ? ciSection(project) : month
    ? snapshot(project, month)
    : forgectlFor(project, "dashboard-view", "history").then(({ out }) => JSON.parse(out));
  // Keep one month per project, plus the archive index and CI report.
  if (month) {
    for (const previous of project.sections.keys()) {
      if (previous.startsWith("history:")) project.sections.delete(previous);
    }
  }
  const entry = { expires: Infinity, result };
  project.sections.set(key, entry);
  try {
    const payload = await result;
    entry.expires = Date.now() + 30_000;
    return payload;
  } catch (error) {
    if (project.sections.get(key)?.result === result) project.sections.delete(key);
    throw error;
  }
}

// ---------------------------------------------------------------- broadcast helpers

const encoder = new TextEncoder();
const HISTORY_MAX = 10;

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
    orderSource: to.orderSource,
    claimedUnblockedOrder: to.claimedUnblockedOrder,
    next: to.next,
    doneGuessedTime: to.doneGuessedTime,
    features,
  };
  if (!same(from.groups, to.groups)) patch.groups = to.groups;
  if (removed.length) patch.removedFeatures = removed;
  return patch;
}

function pushToProject(project: Project, event: string, data: string, id?: number) {
  const head = id === undefined ? "" : `id: ${id}\n`;
  const frame = encoder.encode(`${head}event: ${event}\ndata: ${data}\n\n`);
  for (const c of project.clients) {
    try {
      if ((c.desiredSize ?? 0) <= 0) {
        c.close();
        project.clients.delete(c);
        continue;
      }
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
    project.currentIsland = makeIsland(project, snap);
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

const projectChoices = projects.map((p) => ({ id: p.id, label: p.label }));
function makeIsland(project: Project, payload: object) {
  return JSON.stringify({ ...payload, projects: projectChoices, activeProject: project.id }).replaceAll("<", "\\u003c");
}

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
  const tick = async () => {
    await pollProject(project);
    setTimeout(tick, POLL_MS);
  };
  setTimeout(tick, POLL_MS);
}

// Shared heartbeat: ping all clients across all projects.
setInterval(() => {
  const ping = encoder.encode(`: ping\n\n`);
  for (const project of projects) {
    for (const c of project.clients) {
      try {
        if ((c.desiredSize ?? 0) > 0) c.enqueue(ping);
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
      const since = Number(req.headers.get("last-event-id") ?? url.searchParams.get("since") ?? 0);
      const base = since ? project.history.find((h) => h.generatedAt === since) : null;

      let opening: string;
      if (base && project.current && base.generatedAt === project.current.generatedAt) {
        opening = `id: ${project.current.generatedAt}\nevent: synced\ndata: ${JSON.stringify({ generatedAt: project.current.generatedAt })}\n\n`;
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
      }, { highWaterMark: 4 });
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

    if (pathname === "/api/section" || pathname === "/api/feature") {
      const project = getProject(projectId);
      if (!project) return new Response("Unknown project", { status: 404 });
      const section = url.searchParams.get("view");
      const id = url.searchParams.get("id");
      const month = section === "history" ? url.searchParams.get("month") : null;
      if (pathname === "/api/section" && section !== "ci" && section !== "history") {
        return new Response("Unknown section", { status: 404 });
      }
      if (month && !/^\d{4}-(0[1-9]|1[0-2])$/.test(month)) return new Response("Invalid archive month", { status: 400 });
      if (pathname === "/api/feature" && !id) return new Response("Missing feature id", { status: 400 });
      try {
        let payload = pathname === "/api/section"
          ? await sectionFor(project, section!, month)
          : await featureDetail(project, id!);
        if (section === "ci" && pathname === "/api/section") {
          const pageSize = 10;
          const pages = Math.max(1, Math.ceil(payload.runs.length / pageSize));
          const requested = Number(url.searchParams.get("page"));
          const page = Number.isSafeInteger(requested) ? Math.min(Math.max(0, requested), pages - 1) : 0;
          payload = { ...payload, page, pages, pageSize, runs: payload.runs.slice(page * pageSize, (page + 1) * pageSize) };
        }
        return Response.json(payload, { headers: { "cache-control": "no-store" } });
      } catch (error) {
        const message = String((error as Error).message);
        return Response.json({ error: message }, { status: message.includes("unknown feature:") || message.includes("unknown archive month:") ? 404 : 503 });
      }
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
      const etag = `"${project.currentHash}"`;
      const headers = { "content-type": "application/json", "cache-control": "no-cache", etag };
      if (req.headers.get("if-none-match") === etag) return new Response(null, { status: 304, headers });
      return new Response(project.currentJson, { headers });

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
      const island = activeProject.currentIsland || makeIsland(activeProject, { error: activeProject.lastError ?? "poll failed" });
      return new Response(shell.replace("__PLAN_BOOTSTRAP__", () => island), {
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
