/* forgectl plan dashboard — renders entirely from the SSE payload. */

const $ = (id) => document.getElementById(id);
const setHTML = (el, html) => { if (el.innerHTML !== html) el.innerHTML = html; };
const setText = (el, text) => { if (el.textContent !== text) el.textContent = text; };

const esc = (t) => String(t).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));
const DONE = (s) => s === "Merged" || s === "Wontfix";
const LABEL = { Merged: "merged", Wontfix: "won't fix", InProgress: "in progress", Specced: "specced", Proposed: "proposed" };

function getClaimState(f) {
  if (!f) return { kind: "unclaimed", holder: null, held: false, expired: false, reclaimable: true };
  return f.claim ?? { kind: "unclaimed", holder: null, held: false, expired: false, reclaimable: true };
}

function formatDuration(secs) {
  if (secs === undefined || secs === null || isNaN(secs)) return "";
  const s = Math.max(0, Math.floor(secs));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) {
    const remS = s % 60;
    return remS > 0 ? `${m}m ${remS}s` : `${m}m`;
  }
  const h = Math.floor(m / 60);
  const remM = m % 60;
  return remM > 0 ? `${h}h ${remM}m` : `${h}h`;
}

function shortAgentId(id) {
  const value = String(id ?? "");
  return value.replace(/^([0-9a-f]{64})(\/.+)$/i, (_, hash, agent) => `${hash.slice(0, 7)}${agent}`);
}

/* State code: done green, prog blue, wait filled, queue no colour, block orange */
const SPECCED = (f) => (f.criteria?.length ?? 0) > 0 && (f.testPlan?.length ?? 0) > 0;

function stateOf(f, nowSecs = Date.now() / 1000) {
  if (!f) return "queue";
  if (DONE(f.status) || f.archived || f.archivedAt) return "done";
  const claim = getClaimState(f);
  if (claim.held) return "prog";
  if (!SPECCED(f)) return "block";
  return f.ready ? "wait" : "queue";
}

function groupStateOf(d, g, nowSecs = Date.now() / 1000) {
  if (g.n && g.done === g.n) return "done";
  const kids = g.kids.map((k) => d.features[k]).filter(Boolean);
  if (g.done > 0 || kids.some((f) => stateOf(f, nowSecs) === "prog")) return "prog";
  if (kids.some((f) => !DONE(f.status) && !f.archived && !SPECCED(f))) return "block";
  if (kids.some((f) => f.ready)) return "wait";
  return "queue";
}

const GLYPH = { done: "✓", prog: "▸", wait: "○", queue: "·", block: "!" };
const TONE = {
  done:  { line: "var(--s-done)",      fill: "var(--s-done-soft)",  ink: "var(--s-done)" },
  prog:  { line: "var(--s-prog)",      fill: "var(--s-prog-soft)",  ink: "var(--s-prog)" },
  wait:  { line: "var(--s-wait-line)", fill: "var(--s-wait-fill)",  ink: "var(--s-wait-ink)" },
  queue: { line: "var(--s-queue-line)", fill: "transparent",         ink: "var(--s-queue-ink)" },
  block: { line: "var(--s-block)",     fill: "var(--s-block)", ink: "var(--s-block)" },
};

const NODE_W = 152, NODE_H = 44;
const LAYOUT = {
  "e0-truth":              { x: 20,   y: 70,  label: "E0 Ledger truth" },
  "e2-storage":            { x: 192,  y: 70,  label: "E2 Storage" },
  "e4-identity":           { x: 364,  y: 70,  label: "E4 Identity" },
  "e5-sync":               { x: 536,  y: 70,  label: "E5 Peer sync" },
  "e6-distributed-ci":     { x: 708,  y: 70,  label: "E6 Distributed CI" },
  "e7-dsl-surface":        { x: 880,  y: 70,  label: "E7 DSL surface" },
  "e9-docs":               { x: 1052, y: 70,  label: "E9 Docs" },
  "gh-compat":             { x: 364,  y: 146, label: "gh compat" },
  "e3-dsl-core":           { x: 192,  y: 225, label: "E3 DSL core" },
  "e1-foundations":        { x: 20,   y: 320, label: "E1 Foundations" },
  "external-review-codex": { x: 192,  y: 320, label: "Codex review" },
  "gate-model":            { x: 364,  y: 320, label: "Merge gates" },
  "trunk-hygiene":         { x: 536,  y: 320, label: "Trunk hygiene" },
  "fctl-defects":          { x: 708,  y: 320, label: "fctl defects" },
};

const EDGES = {
  "e0-truth->e2-storage":            "M 172 92 L 188 92",
  "e2-storage->e4-identity":         "M 344 92 L 360 92",
  "e4-identity->e5-sync":            "M 516 92 L 532 92",
  "e5-sync->e6-distributed-ci":      "M 688 92 L 704 92",
  "e6-distributed-ci->e7-dsl-surface":"M 860 92 L 876 92",
  "e7-dsl-surface->e9-docs":         "M 1032 92 L 1048 92",
  "e2-storage->gh-compat":           "M 268 114 L 268 132 L 440 132 L 440 146",
  "e0-truth->e3-dsl-core":           "M 96 114 L 96 247 L 188 247",
  "e3-dsl-core->e6-distributed-ci":  "M 344 247 L 784 247 L 784 118",
  "trunk-hygiene->fctl-defects":     "M 688 342 L 704 342",
};

let data = null, prev = null;
let filter = "all";
let filterExplicit = false;
let dagView = "groups";

/* Default filter: prog if something in progress, wait if ready, all otherwise */
function defaultFilter(d) {
  const active = Object.values(d.features).filter((f) => !f.archived);
  if (active.some((f) => stateOf(f) === "prog")) return "prog";
  if (active.some((f) => stateOf(f) === "wait")) return "wait";
  return "all";
}
let lastPush = 0;

/* ------------------------------------------------------------------ pieces */

const riskCell = (r) =>
  `<div class="riskcell"><span class="riskn">${r}</span>
   <span class="riskbar${r >= 7 ? " hi" : ""}"><i style="width:${r * 10}%"></i></span></div>`;

const shortName = (g) => LAYOUT[g.id]?.label ?? g.name.split(":")[0].slice(0, 20);

/* ---------- banner ---------- */
function renderBanner(m) {
  const clean = m.trunkClean;
  setHTML($("banner"), [
    `forgectl <b>${esc(m.version ?? "?")}</b>`,
    `build <b>${esc(m.commit ?? "?")}</b>`,
    `<span class="dot${clean ? "" : " dirty"}"></span>trunk <b>${esc(m.trunk ?? "?")}</b> ${esc(m.trunkState ?? "unknown")}`,
    `CI <b>${esc(m.ci)}</b>`,
    `poll <b>${m.pollMs / 1000}s</b>`,
  ].map((h) => `<div>${h}</div>`).join(""));
}

/* ---------- stats ---------- */
function renderStats(d) {
  const m = d.meta;
  const active = Object.values(d.features).filter((f) => !f.archived);
  const n = (st) => active.filter((f) => stateOf(f) === st).length;
  const totalDone = m.totalDone ?? (m.featuresDone + (m.featuresArchived ?? 0));
  const totalAll = m.allFeaturesTotal ?? m.featuresTotal;
  const totalMerged = m.totalMerged ?? m.merged;
  const totalWontfix = m.totalWontfix ?? m.wontfix;
  const archivedNote = m.featuresArchived ? ` · ${m.featuresArchived} archived` : "";
  const cards = [
    ["done", `${totalDone}<small>/${totalAll}</small>`, "complete", `${totalMerged} merged · ${totalWontfix} won't fix${archivedNote}`],
    ["prog", `${n("prog")}`, "in progress", "claimed and being worked"],
    ["wait", `${n("wait")}`, "ready for an agent", "unblocked and fully specced"],
    ["queue", `${n("queue")}`, "queued", "waiting their turn in the DAG"],
    ["block", `${n("block")}`, "needs a human", "no criteria, no test plan"],
  ];
  setHTML($("stats"), cards
    .map(([c, v, l, sub]) => `<div class="stat"><div class="n c-${c}">${v}</div><div class="l">${l}</div><div class="s">${esc(sub)}</div></div>`)
    .join(""));
}

/* ---------- rail (groups) ---------- */
function renderRail(d) {
  const showCompleted = document.getElementById("show-completed-btn")?.getAttribute("aria-pressed") === "true";
  const waterfallView = document.getElementById("waterfall-btn")?.getAttribute("aria-pressed") === "true";
  let groups = d.groups;
  if (!showCompleted) {
    groups = groups.filter((g) => !g.archived);
  }

  // Features with no group live nowhere in the placed clusters; give them an
  // overflow cluster of their own so claimed work is visible in the ledger.
  const ungrouped = Object.values(d.features)
    .filter((f) => !f.group && !f.archived)
    .sort((a, b) => a.id.localeCompare(b.id));
  if (ungrouped.length) {
    groups = [...groups, {
      id: "unassigned",
      name: "unassigned",
      goal: "",
      deps: [],
      blockedBy: [],
      kids: ungrouped.map((f) => f.id),
      n: ungrouped.length,
      done: ungrouped.filter((f) => DONE(f.status)).length,
    }];
  }

  const tick = (k) => {
    const f = d.features[k];
    if (!f) return "";
    const claim = getClaimState(f);
    const st = stateOf(f);

    let styleAttr = "";
    let extraClasses = "";
    if (st === "prog") {
      let total = 5;
      let satisfied = 0;
      if (f.criteria && f.criteria.length > 0) satisfied++;
      if (f.ci.branchSha && !f.ci.draft) satisfied++;
      if (!f.ci.behind && f.ci.mergeable) satisfied++;
      if (f.ci.green && !f.ci.stale && f.ci.ran) satisfied++;
      if (f.ci.review === "Pass" && f.ci.reviewSha === f.ci.branchSha) satisfied++;

      let p = (satisfied / total) * 100;
      if (f.branchTime) {
        const age = Date.now() / 1000 - f.branchTime;
        if (age > 15 * 60) extraClasses += " stuck";
      }

      styleAttr = ` style="background: linear-gradient(to top, var(--s-prog) ${p}%, var(--s-prog-soft) ${p}%); border-color: var(--s-prog)"`;
    }
    const claimTitle = claim.held
      ? ` · held by ${shortAgentId(claim.holder)} (${formatDuration(claim.secsRemaining)} left)`
      : claim.expired
        ? ` · claim by ${shortAgentId(claim.holder)} expired (reclaimable)`
        : "";
    return `<button class="tick st-${st}${f.status === "Wontfix" ? " wontfix" : ""}${extraClasses}" data-open="${esc(k)}"${styleAttr}
      title="${esc(k)} — ${LABEL[f.status] || f.status}${claimTitle} — open detail"></button>`;
  };

  const cluster = (g) => `<div class="cluster" title="${esc(g.name)} — ${g.done}/${g.n} done">
      <div class="ticks">${g.kids.map(tick).join("")}</div>
      <div class="cl">${esc(shortName(g))}</div></div>`;

  setHTML($("rail"), groups.map(cluster).join(""));
}

/* ---------- detail view ---------- */
let detailId = null;
const dlg = () => $("detail");

function openDetail(id) {
  if (!data?.features[id]) return;
  detailId = id;
  paintDetail();
  if (!dlg().open) dlg().showModal();
}
function closeDetail() {
  detailId = null;
  if (dlg().open) dlg().close();
}

function paintDetail() {
  const f = data?.features[detailId];
  if (!f) return closeDetail();
  const claim = getClaimState(f);
  const st = stateOf(f);
  const g = data.groups.find((x) => x.id === f.group);
  const isNext = data.next?.id === f.id && st !== "prog";
  const ci = f.ci;

  const statusLabel = claim.held ? "in progress" : LABEL[f.status] ?? f.status.toLowerCase();

  let claimPill = "";
  if (claim.held) {
    claimPill = `<span class="pill st-prog" title="${esc(claim.holder)}">claimed: ${esc(shortAgentId(claim.holder))} (${formatDuration(claim.secsRemaining)} left)</span>`;
  } else if (claim.expired) {
    claimPill = `<span class="pill st-wait" style="border-color:var(--s-block);color:var(--s-block)" title="${esc(claim.holder)}">reclaimable (${esc(shortAgentId(claim.holder))} lease expired)</span>`;
  }

  setText($("detail-title"), f.id);
  setHTML($("detail-pills"), [
    `<span class="pill st-${st}${f.status === "Wontfix" ? " wontfix" : ""}">${statusLabel}</span>`,
    claimPill,
    isNext ? '<span class="pill st-wait">next pick</span>' : "",
    f.bumped ? '<span class="pill bump">bumped</span>' : "",
    f.kind !== "Feature" ? `<span class="pill">${esc(f.kind.toLowerCase())}</span>` : "",
  ].filter(Boolean).join(" "));

  const cell = (k, v) => `<div><div class="k">${k}</div><div class="v">${v}</div></div>`;
  const codes = (xs) => (xs.length ? xs.map((x) => `<code>${esc(x)}</code>`).join("") : "—");
  const list = (xs) => (xs.length ? `<ul>${xs.map((x) => `<li>${esc(x)}</li>`).join("")}</ul>` : null);

  const ciCell = !ci.ran
    ? '<span style="color:var(--s-queue-ink)">never run</span>'
    : `<span style="color:var(--s-${ciState(ci) === "done" ? "done" : "block"})">${
        ciState(ci) === "done" ? "passed" : ci.stale ? "stale" : "failed"
      }</span> · ${ci.passed} passed${ci.failed ? ` / ${ci.failed} failed` : ""} · ${esc((ci.headSha ?? "").slice(0, 7))}`;

  let claimCell = "unclaimed";
  if (claim.held) {
    claimCell = `<span style="color:var(--s-prog);font-weight:600" title="${esc(claim.holder)}">${esc(shortAgentId(claim.holder))}</span> · held ${formatDuration(claim.secsHeld)} · <span style="color:var(--ink-2)">${formatDuration(claim.secsRemaining)} remaining</span>`;
  } else if (claim.expired) {
    claimCell = `<span style="color:var(--s-block);font-weight:600" title="${esc(claim.holder)}">expired (${esc(shortAgentId(claim.holder))})</span> · lease expired ${formatDuration(claim.secsAgo)} ago · <span style="color:var(--s-done)">free to reclaim</span>`;
  } else if (claim.kind === "released") {
    claimCell = `released (${esc(shortAgentId(claim.holder))})`;
  }

  setHTML($("detail-body"), `
    <p class="problem">${esc(f.problem)}</p>
    <div class="dgrid">
      ${cell("Group", g ? esc(shortName(g)) : "—")}
      ${cell("Risk", `${f.risk}/10`)}
      ${cell("Branch", esc(f.branch))}
      ${cell("Depends on", codes(f.deps))}
      ${cell("CI", ciCell)}
      ${cell("Review", esc(String(ci.review).toLowerCase()))}
      ${cell("Mergeable", ci.mergeable ? "yes" : "no")}
      ${cell("Claim", claimCell)}
      ${f.completion ? cell("Completed", completionAge(f)) : ""}
      ${f.archivedAt ? cell("Archived", sinceText(f.archivedAt)) : ""}
      ${f.rank !== null && f.rank !== undefined ? cell("Pick order", `#${f.rank + 1}`) : ""}
      ${isNext && data.next.pos ? cell("Position", `${data.next.pos} of ${data.next.posOf} in group`) : ""}
    </div>
    ${st === "block"
      ? `<div class="dsec"><h4>Needs a human</h4><div class="note-body">No acceptance criteria and no
           test plan, so there is nothing for an agent to build against or verify. Writing them is a spec
           act, which the plan withholds behind <code>FORGECTL_CAPS=replan</code>.</div></div>`
      : ""}
    ${claim.expired
      ? `<div class="dsec"><h4>Reclaimable Work</h4><div class="note-body">This feature was claimed by <code title="${esc(claim.holder)}">${esc(shortAgentId(claim.holder))}</code>, but its lease expired ${formatDuration(claim.secsAgo)} ago. Any worker or agent may reclaim and start this feature immediately.</div></div>`
      : ""}
    <div class="dsec"><h4>Touchpoints</h4><div class="note-body">${codes(f.touch)}</div></div>
    ${list(f.criteria) ? `<div class="dsec"><h4>Acceptance criteria — ${f.criteria.length}</h4><ol>${f.criteria.map((c) => `<li>${esc(c)}</li>`).join("")}</ol></div>` : ""}
    ${list(f.testPlan) ? `<div class="dsec"><h4>Test plan — ${f.testPlan.length}</h4><ol>${f.testPlan.map((c) => `<li>${esc(c)}</li>`).join("")}</ol></div>` : ""}
    ${f.handoff ? `<div class="dsec"><h4>Agent handoff</h4><div class="note-body">${esc(f.handoff)}</div></div>` : ""}`);
}

/* ---------- activity ---------- */
function taskRow(f, label, right) {
  const claim = getClaimState(f);
  const st = stateOf(f);
  const statusLabel = claim.held ? "in progress" : LABEL[f.status] ?? f.status.toLowerCase();
  return `<button class="actrow" data-open="${esc(f.id)}">
      <span class="lbl">${esc(label)}</span>
      <span class="who">${esc(f.id)}</span>
      <span class="pill st-${st}${f.status === "Wontfix" ? " wontfix" : ""}">${statusLabel}</span>
      <span class="why">${esc(right)}</span>
    </button>`;
}

function renderActivity(d) {
  const row = (f, label, right) => taskRow(f, label, right ?? `risk ${f.risk}${f.rank !== null && f.rank !== undefined ? ` · pick #${f.rank + 1}` : ""} — open detail`);

  const running = Object.values(d.features)
    .filter((f) => stateOf(f) === "prog")
    .sort((a, b) => a.id.localeCompare(b.id));
  const next = d.next && d.features[d.next.id] ? d.features[d.next.id] : null;

  if (running.length) {
    setText($("act-title"), `In progress · ${running.length}`);
    const clash = next && stateOf(next) === "prog";
    setHTML($("act-note"), clash
      ? `forgectl select-next returns ${esc(next.id)}, which is already claimed`
      : next
        ? `next unclaimed pick is ${esc(next.id)}`
        : "");
    setHTML($("act-list"), running.map((f) => {
      const claim = getClaimState(f);
      const worker = shortAgentId(claim.holder || f.claimed || "claimed");
      const timeInfo = claim.secsRemaining !== undefined
        ? `${formatDuration(claim.secsHeld)} elapsed · ${formatDuration(claim.secsRemaining)} left`
        : `${formatDuration(claim.secsHeld)} elapsed`;
      const right = `${timeInfo} · risk ${f.risk}${f.rank !== null && f.rank !== undefined ? ` · pick #${f.rank + 1}` : ""} — open detail`;
      return row(f, worker, right);
    }).join(""));
    $("activity").style.display = "";
    return;
  }

  if (next) {
    const nextClaim = getClaimState(next);
    setText($("act-title"), "Next up");
    const expiredNote = nextClaim.expired
      ? `nothing in progress · claim on ${esc(next.id)} expired (${esc(shortAgentId(nextClaim.holder))}) — reclaimable`
      : "nothing is in progress";
    setText($("act-note"), expiredNote);
    const right = nextClaim.expired
      ? `reclaimable (expired ${formatDuration(nextClaim.secsAgo)} ago) · risk ${next.risk} — open detail`
      : `risk ${next.risk} — open detail`;
    setHTML($("act-list"), row(next, "next pick", right));
    $("activity").style.display = "";
    return;
  }
  $("activity").style.display = "none";
}

/* ---------- recently done ---------- */
const WINDOWS = [
  { s: 900, label: "15 min" },
  { s: 3600, label: "1 hour" },
  { s: 86400, label: "24 hours" },
];
let recentWindow = WINDOWS[0].s;
let recentExplicit = false;

const doneWithin = (d, secs) => {
  const now = Date.now() / 1000;
  return Object.values(d.features)
    .filter((f) => f.doneAt && now - f.doneAt <= secs)
    .sort((a, b) => b.doneAt - a.doneAt);
};

function sinceText(t) {
  const m = Math.max(0, Math.round(Date.now() / 1000 - t) / 60);
  if (m < 1) return "just now";
  if (m < 60) return `${Math.round(m)} min ago`;
  const h = m / 60;
  return h < 24 ? `${Math.round(h)}h ago` : `${Math.round(h / 24)}d ago`;
}

function completionAge(f) {
  const at = f.completion?.at ?? f.doneAt;
  if (f.completion?.resolution === "month") {
    return `${new Date(at * 1000).toISOString().slice(0, 7)} (month precision)`;
  }
  const age = sinceText(at);
  return f.completion?.source === "guessed" ? `about ${age} (guessed)` : age;
}

function renderRecent(d) {
  if (!recentExplicit) {
    recentWindow = WINDOWS.find((w) => doneWithin(d, w.s).length)?.s ?? WINDOWS[WINDOWS.length - 1].s;
  }
  const win = WINDOWS.find((w) => w.s === recentWindow) ?? WINDOWS[0];
  const rows = doneWithin(d, win.s);

  [...$("recent-toggle").children].forEach((b) =>
    b.setAttribute("aria-pressed", String(Number(b.dataset.w) === recentWindow)),
  );

  const gap = d.doneUnknownTime
    ? ` ${d.doneUnknownTime} completion${d.doneUnknownTime === 1 ? " has" : "s have"} no exact completion instant.`
    : "";
  const guesses = d.doneGuessedTime
    ? ` ${d.doneGuessedTime} completion time${d.doneGuessedTime === 1 ? " is" : "s are"} explicitly marked guessed.`
    : "";
  setHTML(
    $("recent-note"),
    rows.length
      ? `${rows.length} completed in the last ${win.label}.${gap}${guesses}`
      : `Nothing completed in the last ${win.label}.${gap}${guesses}`,
  );

  setHTML(
    $("recent-list"),
    rows.length
      ? rows
          .map((f) =>
            taskRow(f, completionAge(f), `risk ${f.risk}${f.mergeCommit ? ` · ${f.mergeCommit.slice(0, 7)}` : ""} — open detail`),
          )
          .join("")
      : "",
  );
}

/* ---------- group DAG ---------- */
function topoSortGroups(groups) {
  const byId = new Map(groups.map(g => [g.id, g]));
  const result = [];
  const visited = new Set();
  const temp = new Set();

  function visit(g) {
    if (temp.has(g.id)) return;
    if (visited.has(g.id)) return;
    temp.add(g.id);
    for (const depId of (g.deps || [])) {
      const dep = byId.get(depId);
      if (dep) visit(dep);
    }
    temp.delete(g.id);
    visited.add(g.id);
    result.push(g);
  }

  for (const g of groups) {
    visit(g);
  }
  return result;
}

function downstream(d, id) {
  const out = new Set();
  const queue = [id];
  while (queue.length) {
    const cur = queue.pop();
    for (const g of d.groups) {
      if (g.deps.includes(cur) && !out.has(g.id)) {
        out.add(g.id);
        queue.push(g.id);
      }
    }
  }
  return [...out].map((gid) => d.groups.find((g) => g.id === gid));
}

function renderGroupDag(d) {
  const byId = new Map(d.groups.map((g) => [g.id, g]));
  const placed = d.groups.filter((g) => LAYOUT[g.id]);
  const unplaced = d.groups.filter((g) => !LAYOUT[g.id]);

  const node = (g, x, y) => {
    const lbl = LAYOUT[g.id]?.label ?? shortName(g);
    const st = groupStateOf(d, g);
    const t = TONE[st];
    const word = { done: "complete", prog: "in progress", wait: "ready", queue: "queued", block: "needs specs" }[st];
    return `<rect x="${x}" y="${y}" width="${NODE_W}" height="${NODE_H}" rx="3"
        fill="${t.fill}" stroke="${t.line}" stroke-width="${st === "wait" ? 1.1 : 1.4}"></rect>
      <text x="${x + 11}" y="${y + 20}" font-size="11" font-weight="${st === "done" ? 500 : 600}" fill="${t.ink}">${esc(lbl)}</text>
      <text x="${x + 11}" y="${y + 35}" font-size="9.5" fill="${t.ink}" opacity=".8">${g.done}/${g.n} · ${word}</text>`;
  };

  const wanted = [];
  for (const g of d.groups) for (const dep of g.deps) wanted.push(`${dep}->${g.id}`);
  const drawn = wanted.filter((k) => EDGES[k]);
  const missing = wanted.filter((k) => !EDGES[k]);

  let overflow = "";
  if (unplaced.length) {
    overflow =
      `<line x1="20" y1="388" x2="1204" y2="388" stroke="currentColor" opacity=".18"></line>` +
      `<text x="20" y="409" font-family="IBM Plex Mono, monospace" font-size="10.5" letter-spacing="1.4" fill="currentColor" opacity=".65">NOT PLACED IN LAYOUT</text>` +
      unplaced.map((g, i) => node(g, 20 + i * 172, 420)).join("");
  }
  const height = unplaced.length ? 500 : 400;

  $("dag").setAttribute("viewBox", `0 0 1224 ${height}`);
  setHTML($("dag"), `
    <defs>
      <marker id="ar" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
        <path d="M 0 1 L 9 5 L 0 9 z" fill="currentColor" opacity=".55"></path>
      </marker>
    </defs>
    <text x="20" y="26" font-family="IBM Plex Mono, monospace" font-size="10.5" letter-spacing="1.4" fill="currentColor" opacity=".65">THE CRITICAL PATH — E-SERIES</text>
    <g stroke="currentColor" stroke-width="1.3" opacity=".55" marker-end="url(#ar)" fill="none">
      ${drawn.map((k) => `<path d="${EDGES[k]}"></path>`).join("")}
    </g>
    <line x1="20" y1="288" x2="1204" y2="288" stroke="currentColor" opacity=".18"></line>
    <text x="20" y="309" font-family="IBM Plex Mono, monospace" font-size="10.5" letter-spacing="1.4" fill="currentColor" opacity=".65">NO UPSTREAM DEPENDENCY</text>
    <g font-family="IBM Plex Mono, monospace">
      ${placed.map((g) => node(g, LAYOUT[g.id].x, LAYOUT[g.id].y)).join("")}
      ${overflow}
    </g>`);

  const candidates = d.groups
    .filter((g) => g.state !== "done")
    .map((g) => {
      const ds = downstream(d, g.id).filter((x) => x.state !== "done");
      return { g, groups: ds.length, features: ds.reduce((a, x) => a + x.n, 0) };
    })
    .sort((a, b) => b.features - a.features);
  const top = candidates[0];
  const waiting = d.meta.featuresTotal - d.meta.featuresDone - d.readyOrder.length;
  const openGroups = d.groups.filter((g) => g.state === "open");

  $("dag-caption").innerHTML =
    (top && top.features
      ? `<b>${esc(shortName(top.g))} is the keystone.</b> ${top.groups} group${top.groups === 1 ? "" : "s"} and
         ${top.features} features sit behind it. `
      : "") +
    `Uncoloured groups are queued behind the DAG — correct, and needing nobody. Orange marks the
     ${d.groups.filter((g) => groupStateOf(d, g) === "block").length} holding unspecced work, which no
     amount of upstream progress will clear.` +
    (missing.length ? ` <b>Note:</b> ${missing.length} dependency edge(s) have no route in the layout table: ${esc(missing.join(", "))}.` : "");
}

/* ---------- feature-level DAG ---------- */
const F_W = 250, F_H = 26, F_COL = 290, F_ROW = 34, F_TOP = 56;

function layerFeatures(d, nodes) {
  const depth = new Map();
  const visit = (id, seen) => {
    if (depth.has(id)) return depth.get(id);
    if (seen.has(id)) return 0;
    seen.add(id);
    const ds = d.features[id].deps.filter((x) => nodes.has(x));
    const v = ds.length ? 1 + Math.max(...ds.map((x) => visit(x, seen))) : 0;
    seen.delete(id);
    depth.set(id, v);
    return v;
  };
  for (const id of nodes) visit(id, new Set());
  return depth;
}

function renderDag(d) {
  if (dagView === "features") renderFeatureDag(d);
  else {
    $("dag").style.minWidth = "940px";
    renderGroupDag(d);
  }
}

function renderFeatureDag(d) {
  const targets = new Set();
  for (const f of Object.values(d.features)) f.deps.forEach((x) => targets.add(x));
  const nodes = new Set(Object.keys(d.features).filter((id) => d.features[id].deps.length || targets.has(id)));
  const isolated = Object.keys(d.features).length - nodes.size;

  const depth = layerFeatures(d, nodes);
  const maxLayer = Math.max(0, ...depth.values());
  const cols = [];
  for (let i = 0; i <= maxLayer; i++) cols.push([...nodes].filter((id) => depth.get(id) === i));

  const row = new Map();
  cols[0].sort((a, b) => (d.features[a].group ?? "").localeCompare(d.features[b].group ?? "") || a.localeCompare(b));
  cols[0].forEach((id, i) => row.set(id, i));
  for (let i = 1; i < cols.length; i++) {
    const bary = (id) => {
      const ds = d.features[id].deps.filter((x) => row.has(x));
      return ds.length ? ds.reduce((a, x) => a + row.get(x), 0) / ds.length : 99;
    };
    cols[i].sort((a, b) => bary(a) - bary(b) || a.localeCompare(b));
    cols[i].forEach((id, j) => row.set(id, j));
  }

  const pos = new Map();
  cols.forEach((col, i) => col.forEach((id, j) => pos.set(id, { x: 20 + i * F_COL, y: F_TOP + j * F_ROW })));

  const tallest = Math.max(...cols.map((c) => c.length));
  const W = 20 + maxLayer * F_COL + F_W + 20;
  const H = F_TOP + tallest * F_ROW + 24;

  const node = (id) => {
    const f = d.features[id], { x, y } = pos.get(id), st = stateOf(f), t = TONE[st];
    return `<rect x="${x}" y="${y}" width="${F_W}" height="${F_H}" rx="3"
        fill="${t.fill}" stroke="${t.line}" stroke-width="${st === "wait" ? 1 : 1.3}"></rect>
      <text x="${x + 10}" y="${y + 17}" font-size="10" fill="${t.ink}">${GLYPH[st]}</text>
      <text x="${x + 24}" y="${y + 17}" font-size="10" font-weight="${st === "done" ? 400 : 600}" fill="${t.ink}">${esc(id)}</text>
      <text x="${x + F_W - 10}" y="${y + 17}" font-size="9" text-anchor="end" fill="${t.ink}" opacity=".65">r${f.risk}</text>`;
  };

  const edges = [];
  for (const id of nodes) {
    for (const dep of d.features[id].deps) {
      if (!pos.has(dep)) continue;
      const a = pos.get(dep), b = pos.get(id);
      const x1 = a.x + F_W, y1 = a.y + F_H / 2, x2 = b.x - 3, y2 = b.y + F_H / 2;
      const mid = x1 + (x2 - x1) / 2;
      edges.push(`<path d="M ${x1} ${y1} H ${mid} V ${y2} H ${x2}"></path>`);
    }
  }

  $("dag").setAttribute("viewBox", `0 0 ${W} ${H}`);
  $("dag").style.minWidth = W > 940 ? "940px" : `${W}px`;
  setHTML($("dag"), `
    <defs>
      <marker id="ar" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
        <path d="M 0 1 L 9 5 L 0 9 z" fill="currentColor" opacity=".55"></path>
      </marker>
    </defs>
    ${cols
      .map((c, i) => `<text x="${20 + i * F_COL}" y="34" font-family="IBM Plex Mono, monospace" font-size="10" letter-spacing="1.2" fill="currentColor" opacity=".6">${
        i === 0 ? "NO DEPENDENCIES" : `DEPTH ${i}`
      } · ${c.length}</text>`)
      .join("")}
    <g stroke="currentColor" stroke-width="1.1" opacity=".45" marker-end="url(#ar)" fill="none">${edges.join("")}</g>
    <g font-family="IBM Plex Mono, monospace">${[...nodes].map(node).join("")}</g>`);

  const needsHuman = [...nodes].filter((id) => stateOf(d.features[id]) === "block").length;
  const queued = [...nodes].filter((id) => stateOf(d.features[id]) === "queue").length;

  $("dag-caption").innerHTML =
    `<b>${nodes.size} of ${d.meta.featuresTotal} features carry a dependency edge</b> — the other ${isolated} are
     independent and not drawn, which is why so much of the plan can run in parallel once a group opens.
     Columns are longest-path depth. Of the drawn features ${queued} are simply queued behind upstream
     work — no colour, nothing to do — and ${needsHuman} need a person to write a spec before any agent
     can touch them. Arrows point from a dependency to the feature that needs it.`;
}

/* ---------- CI ---------- */
function ciState(ci) {
  if (!ci.ran) return "queue";
  if (!ci.green || ci.failed > 0) return "block";
  if (ci.stale) return "block";
  return "done";
}

function renderCi(d) {
  const c = d.ciSummary;
  setText($("ci-note"), `last recorded run per branch · forgectl keeps no run history`);

  setHTML($("ci-stats"), [
    `command <b>${esc(c.command)}</b>`,
    `runs <b>${c.runs}</b> of ${c.branches} branches`,
    `<span class="dot"></span>passing <b>${c.green}</b>`,
    `<span class="dot${c.red ? " dirty" : ""}"></span>failing <b>${c.red}</b>`,
    `<span class="dot${c.stale ? " dirty" : ""}"></span>stale <b>${c.stale}</b>`,
    `never run <b>${c.neverRun}</b>`,
    `tests <b>${c.passed}</b> passed${c.failed ? ` · <b>${c.failed}</b> failed` : ""} across ${c.suites} suites`,
  ].map((h) => `<div>${h}</div>`).join(""));

  const f = d.ciFailures ?? [];
  if (!f.length) {
    setHTML($("ci-failures"), `<div class="empty"><b>No failures.</b> ${c.runs} recorded run${c.runs === 1 ? "" : "s"},
      ${c.passed} test${c.passed === 1 ? "" : "s"} passed, ${c.failed} failed, and no error, panic or warning line in any
      stored log. When runs do go red this lists one row per distinct problem — the same compile error on six
      branches is one row with six features, not six rows.</div>`);
  } else {
    setHTML($("ci-failures"), `<div class="qwrap"><table>
      <thead><tr><th>Kind</th><th>Problem</th><th>Branches</th><th>Seen</th></tr></thead>
      <tbody>${f.map((r) => `<tr>
        <td><span class="kind" style="color:var(--s-${r.kind === "warning" ? "queue-ink" : "block"})">${esc(r.kind)}</span></td>
        <td><div class="sig">${esc(r.sig)}</div>
            <div class="affected">${r.features.map((x) => `<code>${esc(x)}</code>`).join("")}</div></td>
        <td class="blast">${r.features.length}</td>
        <td class="blast">${r.count}×</td>
      </tr>`).join("")}</tbody></table></div>`);
  }

  const jobs = Object.values(d.features).filter((x) => x.ci.ran)
    .sort((a, b) => Number(ciState(a.ci) === "done") - Number(ciState(b.ci) === "done") || a.id.localeCompare(b.id));
  setHTML($("ci-jobs"), jobs.length
    ? jobs.map((x) => {
        const ci = x.ci, st = ciState(ci);
        const verdict = st === "done" ? "passed" : ci.stale ? "stale" : "failed";
        return `<tr class="clickable" tabindex="0" data-open="${esc(x.id)}">
        <td class="fid">${esc(x.id)}</td>
        <td class="mono" style="font-size:12px;color:var(--ink-2)">${esc((ci.headSha ?? "").slice(0, 7))}</td>
        <td><span class="pill st-${st}">${verdict}</span>${ci.behind ? ' <span class="pill st-block">behind trunk</span>' : ""}</td>
        <td class="mono" style="font-size:12px">${ci.suites}</td>
        <td class="mono" style="font-size:12px">${ci.passed}${ci.failed ? ` <span style="color:var(--s-block)">/ ${ci.failed} failed</span>` : ""}</td>
        <td><span class="pill st-${ci.review === "Pass" ? "done" : "queue"}">${esc(String(ci.review).toLowerCase())}</span></td>
        <td><span class="pill st-${ci.mergeable ? "done" : "queue"}">${ci.mergeable ? "yes" : "no"}</span></td>
      </tr>`;
      }).join("")
    : `<tr><td colspan="7" style="color:var(--ink-2)">No branch has a recorded CI run yet.</td></tr>`);
}

/* ---------- feature rows ---------- */
function featureRow(d, id) {
  const f = d.features[id];
  if (!f) return "";
  const claim = getClaimState(f);
  const done = DONE(f.status) ? 1 : 0;
  const st = stateOf(f);
  const changed = prev && prev.features[id] && prev.features[id].status !== f.status;

  let claimPill = "";
  if (claim.held) {
    claimPill = `<span class="pill st-prog" title="Held by ${esc(claim.holder)} · ${formatDuration(claim.secsRemaining)} left">${esc(shortAgentId(claim.holder))} · ${formatDuration(claim.secsRemaining)} left</span>`;
  } else if (claim.expired) {
    claimPill = `<span class="pill st-wait" style="border-color:var(--s-block);color:var(--s-block)" title="Claim by ${esc(claim.holder)} expired ${formatDuration(claim.secsAgo)} ago — reclaimable">reclaimable (${esc(shortAgentId(claim.holder))})</span>`;
  }

  const statusLabel = claim.held ? "in progress" : LABEL[f.status] ?? f.status.toLowerCase();

  return `<div class="frow${changed ? " flash" : ""}" role="button" tabindex="0"
     data-id="${esc(id)}" data-state="${st}" data-done="${done}" data-risk="${f.risk}">
    <div class="gly st-${st}">${GLYPH[st]}</div>
    <div class="fmain">
      <div class="ftop">
        <span class="fname">${esc(id)}</span>
        ${f.rank !== null && f.rank !== undefined ? `<span class="rank-badge" title="position in forgectl's pick order">#${f.rank + 1}</span>` : ""}
        <span class="pill st-${st}${f.status === "Wontfix" ? " wontfix" : ""}">${statusLabel}</span>
        ${claimPill}
        ${f.bumped ? '<span class="pill bump">bumped</span>' : ""}
        ${f.kind !== "Feature" ? `<span class="pill">${esc(f.kind.toLowerCase())}</span>` : ""}
      </div>
      <div class="fprob">${esc(f.problem)}</div>
    </div>
    <div class="fside">${riskCell(f.risk)}</div>
  </div>`;
}

function topoSortGroups(groups) {
  const byId = new Map(groups.map(g => [g.id, g]));
  const result = [];
  const visited = new Set();
  const temp = new Set();

  function visit(g) {
    if (temp.has(g.id)) return;
    if (visited.has(g.id)) return;
    temp.add(g.id);
    for (const depId of (g.deps || [])) {
      const dep = byId.get(depId);
      if (dep) visit(dep);
    }
    temp.delete(g.id);
    visited.add(g.id);
    result.push(g);
  }

  for (const g of groups) {
    visit(g);
  }
  return result;
}

function renderGroups(d) {
  const showCompleted = document.getElementById("show-completed-btn")?.getAttribute("aria-pressed") === "true";
  const waterfallView = document.getElementById("waterfall-btn")?.getAttribute("aria-pressed") === "true";

  let groups = d.groups;
  if (!showCompleted) {
    groups = groups.filter((g) => !g.archived);
  }

  // Same overflow card as the rail cluster: features with no group get their
  // own card so they show up in the groups view (and survive applyFilter).
  const ungrouped = Object.values(d.features)
    .filter((f) => !f.group && !f.archived)
    .sort((a, b) => a.id.localeCompare(b.id));
  if (ungrouped.length) {
    groups = [...groups, {
      id: "unassigned",
      name: "unassigned",
      goal: "",
      deps: [],
      blockedBy: [],
      kids: ungrouped.map((f) => f.id),
      n: ungrouped.length,
      done: ungrouped.filter((f) => DONE(f.status)).length,
    }];
  }

  const depths = new Map();
  if (waterfallView) {
    groups = topoSortGroups(groups);
    for (const g of groups) {
      let maxDep = -1;
      for (const depId of (g.deps || [])) {
        if (depths.has(depId)) {
          maxDep = Math.max(maxDep, depths.get(depId));
        }
      }
      depths.set(g.id, maxDep + 1);
    }
  }

  const groupCard = (g) => {
    const pct = g.n ? Math.round((g.done / g.n) * 100) : 0;
    const depthStyle = waterfallView ? ` style="margin-left: ${depths.get(g.id) * 32}px; border-left-width: 4px; border-left-color: var(--s-prog);"` : "";
    const gst = groupStateOf(d, g);
    const gword = { done: "complete", prog: "in progress", wait: "ready", queue: "queued", block: "needs specs" }[gst];
    const names = g.blockedBy.map((b) => shortName(d.groups.find((x) => x.id === b) ?? { id: b, name: b }));
    const blocked = g.blockedBy.length
      ? `<div class="blockline">blocked by ${esc(names.join(", "))} — ${g.n} features unreachable</div>`
      : "";
    return `<div class="grp"${depthStyle}>
      <div class="grp-head">
        <h3>${esc(g.name)}</h3>
        <span class="grp-id">${esc(g.id)}</span>
        <span class="grp-state st-${gst}">${gword}</span>
        <span class="grp-prog"><span class="pbar"><i style="width:${pct}%"></i></span>
        <span class="grp-count">${g.done}/${g.n}</span></span>
      </div>
      <div class="grp-goal">${esc(g.goal)}</div>
      ${blocked}
      <div>${g.kids.map((k) => featureRow(d, k)).join("")}</div>
    </div>`;
  };

  setHTML($("groups"), groups.map(groupCard).join(""));
}

/* ---------- helpers ---------- */
const TESTS = {
  all: () => true,
  done: (r) => r.dataset.state === "done",
  prog: (r) => r.dataset.state === "prog",
  wait: (r) => r.dataset.state === "wait",
  queue: (r) => r.dataset.state === "queue",
  block: (r) => r.dataset.state === "block",
};

function renderFilters(d) {
  const active = Object.values(d.features).filter((f) => !f.archived);
  const n = (st) => active.filter((f) => stateOf(f) === st).length;
  const counts = {
    all: active.length,
    done: n("done"),
    prog: n("prog"),
    wait: n("wait"),
    queue: n("queue"),
    block: n("block"),
  };
  const names = { all: "all", done: "complete", prog: "in progress", wait: "ready", queue: "queued", block: "needs a human" };
  setHTML($("filters"), Object.keys(TESTS)
    .map((k) => `<button data-f="${k}" aria-pressed="${k === filter}">${names[k]} ${counts[k]}</button>`)
    .join(""));
}

function applyFilter() {
  const t = TESTS[filter];
  document.querySelectorAll(".grp").forEach((grp) => {
    let shown = 0;
    grp.querySelectorAll(".frow").forEach((r) => {
      const ok = t(r);
      r.style.display = ok ? "" : "none";
      if (ok) shown++;
    });
    grp.style.display = shown ? "" : "none";
  });
}

/* ---------- rendering ---------- */
function render(next) {
  prev = data;
  data = next;
  renderBanner(data.meta);
  renderStats(data);
  renderRail(data);
  renderActivity(data);
  renderRecent(data);
  if (detailId) paintDetail();
  renderDag(data);
  renderCi(data);
  if (!filterExplicit) filter = defaultFilter(data);
  renderFilters(data);
  renderGroups(data);
  applyFilter();
  const archivedFoot = data.meta.featuresArchived ? ` (${data.meta.featuresArchived} archived)` : "";
  setText($("foot-left"), `${data.meta.featuresTotal} features${archivedFoot} · ${data.meta.groupsTotal} groups`);
  setText($("foot-right"), `live from forgectl export · forgectl ${data.meta.version} (${data.meta.commit})`);
}

/* ---------- interaction ---------- */
function wireOpeners(root) {
  root.addEventListener("click", (e) => {
    const el = e.target.closest("[data-open], .frow");
    if (!el) return;
    openDetail(el.dataset.open ?? el.dataset.id);
  });
  root.addEventListener("keydown", (e) => {
    if (e.key !== "Enter" && e.key !== " ") return;
    const el = e.target.closest("[data-open], .frow");
    if (!el) return;
    e.preventDefault();
    openDetail(el.dataset.open ?? el.dataset.id);
  });
}
wireOpeners($("rail"));
wireOpeners($("groups"));
wireOpeners($("ci-jobs"));
wireOpeners($("act-list"));
wireOpeners($("recent-list"));

$("detail-close").addEventListener("click", closeDetail);
dlg().addEventListener("close", () => { detailId = null; });
dlg().addEventListener("click", (e) => { if (e.target === dlg()) closeDetail(); });

$("recent-toggle").addEventListener("click", (e) => {
  const b = e.target.closest("button");
  if (!b) return;
  recentWindow = Number(b.dataset.w);
  recentExplicit = true;
  renderRecent(data);
});
$("dag-toggle").addEventListener("click", (e) => {
  const b = e.target.closest("button");
  if (!b) return;
  dagView = b.dataset.v;
  [...e.currentTarget.children].forEach((x) => x.setAttribute("aria-pressed", String(x === b)));
  renderDag(data);
});
document.getElementById("ledger-toggles")?.addEventListener("click", (e) => {
  const b = e.target.closest("button");
  if (!b) return;
  const current = b.getAttribute("aria-pressed") === "true";
  b.setAttribute("aria-pressed", String(!current));
  if (data) { renderGroups(data); renderRail(data); }
  applyFilter();
});

$("filters").addEventListener("click", (e) => {
  const b = e.target.closest("button");
  if (!b) return;
  filter = b.dataset.f;
  filterExplicit = true;
  [...e.currentTarget.children].forEach((x) => x.setAttribute("aria-pressed", String(x === b)));
  applyFilter();
});

/* ---------- streaming ---------- */
function setLive(state, text) {
  $("live").dataset.state = state;
  setText($("live-text"), text);
}

function ago() {
  if (!lastPush) return;
  const s = Math.round((Date.now() - lastPush) / 1000);
  if ($("live").dataset.state === "up") {
    const word = mode === "poll" ? "polling" : "live";
    setLive("up", s < 2 ? `${word} · just now` : `${word} · ${s}s ago`);
  }
}
setInterval(() => {
  ago();
  if (data) renderRecent(data);
}, 1000);

const SSE_DEADLINE_MS = 10_000;
let mode = "sse";
let gotFrame = false;
let pollTimer = null;

/* Start polling fallback if SSE goes dead */
function startPolling(why) {
  if (mode === "poll") return;
  mode = "poll";
  es.close();
  console.warn(`SSE delivered nothing (${why}) — falling back to polling /api/plan`);
  const tick = async () => {
    try {
      const res = await fetch("/api/plan", { cache: "no-store" });
      const snap = await res.json();
      if (!data || (snap.generatedAt !== data.generatedAt && snap.generatedAt !== bootstrapAt)) {
        lastPush = Date.now();
        render(snap);
      }
      setLive("up", "polling · just now");
      $("errbar").classList.remove("on");
    } catch {
      setLive("down", "reconnecting…");
    }
  };
  tick();
  pollTimer = setInterval(tick, data?.meta?.pollMs ?? 5000);
}

/* Hydrate from the island the server embedded */
let bootstrapAt = 0;
try {
  const island = $("plan-bootstrap")?.textContent?.trim();
  if (island && island !== "__PLAN_BOOTSTRAP__") {
    const snap = JSON.parse(island);
    bootstrapAt = snap.generatedAt;
    lastPush = Date.now();
    render(snap);
    setLive("up", "live · just now");
  }
} catch (err) {
  console.warn("bootstrap island unusable, waiting for the stream", err);
}

/* Apply a patch immutably so prev stays intact for the status-change diff */
function applyPatch(p) {
  const merged = {
    generatedAt: p.generatedAt,
    meta: p.meta,
    readyOrder: p.readyOrder,
    next: p.next,
    groups: p.groups ?? data.groups,
    ciSummary: p.ciSummary ?? data.ciSummary,
    ciFailures: p.ciFailures ?? data.ciFailures,
    features: { ...data.features, ...p.features },
  };
  for (const id of p.removedFeatures ?? []) delete merged.features[id];
  return merged;
}

// Tell the server which version the island gave us, so it can open with a patch
const es = new EventSource(`/events${bootstrapAt ? `?since=${bootstrapAt}` : ""}`);
es.addEventListener("plan", (e) => {
  gotFrame = true;
  const snap = JSON.parse(e.data);
  $("errbar").classList.remove("on");
  setLive("up", "live · just now");
  if (snap.generatedAt === data?.generatedAt) return;
  lastPush = Date.now();
  render(snap);
});

es.addEventListener("patch", (e) => {
  gotFrame = true;
  const p = JSON.parse(e.data);
  $("errbar").classList.remove("on");
  setLive("up", "live · just now");
  if (!data) return;
  lastPush = Date.now();
  render(applyPatch(p));
});

es.addEventListener("synced", () => {
  gotFrame = true;
  setLive("up", "live · just now");
});
es.addEventListener("planerror", (e) => {
  try {
    const { message } = JSON.parse(e.data);
    setText($("errbar"), `forgectl poll failed — showing the last good snapshot. ${message}`);
    $("errbar").classList.add("on");
  } catch {}
});
es.addEventListener("planok", () => $("errbar").classList.remove("on"));
es.onerror = () => {
  if (mode === "sse") setLive("down", "reconnecting…");
};
es.onopen = () => {
  if (mode === "sse") setLive("up", "live · just now");
};
setTimeout(() => {
  if (!gotFrame) startPolling("no frame within " + SSE_DEADLINE_MS / 1000 + "s");
}, SSE_DEADLINE_MS);