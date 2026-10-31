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

// ---------------------------------------------------------------- project state
let activeProjectId = null;    // set from bootstrap island
let projectsList = [];         // [{id, label}, …] from bootstrap island
const PROJECT_KEY = "forgectl-project";


/* ------------------------------------------------------------------ pieces */

const riskCell = (r) =>
  `<div class="riskcell"><span class="riskn">${r}</span>
   <span class="riskbar${r >= 7 ? " hi" : ""}"><i style="width:${r * 10}%"></i></span></div>`;

const shortName = (g) => g.name.split(":")[0].slice(0, 20);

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
      let total = 4;
      let satisfied = 0;
      if (f.criteria && f.criteria.length > 0) satisfied++;
      if (f.ci.branchSha && !f.ci.draft) satisfied++;
      if (!f.ci.behind && f.ci.mergeable) satisfied++;
      if (f.ci.green && !f.ci.stale && f.ci.ran) satisfied++;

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
/* The copy control sits beside the row, not inside it: a button cannot nest in
   a button, and a click on it must not open the detail view. */
const COPY_ICON = `<svg viewBox="0 0 16 16" width="14" height="14" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="1.4"><rect x="5" y="5" width="8" height="8" rx="1.5"></rect><path d="M3 11V3.5A1.5 1.5 0 0 1 4.5 2H11"></path></svg>`;

function taskRow(f, label, right) {
  const claim = getClaimState(f);
  const st = stateOf(f);
  const statusLabel = claim.held ? "in progress" : LABEL[f.status] ?? f.status.toLowerCase();
  return `<div class="actwrap">
    <button class="actrow" data-open="${esc(f.id)}">
      <span class="lbl">${esc(label)}</span>
      <span class="who">${esc(f.id)}</span>
      <span class="pill st-${st}${f.status === "Wontfix" ? " wontfix" : ""}">${statusLabel}</span>
      <span class="why">${esc(right)}</span>
    </button>
    <button class="copybtn" data-copy="${esc(f.id)}" aria-label="copy ${esc(f.id)}" title="copy name">${COPY_ICON}</button>
  </div>`;
}

/* Clipboard API first; a hidden textarea covers pages served without a secure
   context, such as the dashboard reached over a LAN address. */
async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    const ok = document.execCommand("copy");
    ta.remove();
    return ok;
  }
}

document.addEventListener("click", async (e) => {
  const btn = e.target.closest("[data-copy]");
  if (!btn) return;
  const ok = await copyText(btn.dataset.copy);
  btn.classList.toggle("copied", ok);
  btn.title = ok ? "copied" : "copy failed";
  setTimeout(() => {
    btn.classList.remove("copied");
    btn.title = "copy name";
  }, 1200);
});

/* ---------- up next ---------- */
const UP_NEXT_COUNT = 10;

/* The first ten ready features in `forgectl show` pick order, then the unblocked-but-claimed ones. Always rendered, even
   when nothing is ready, so the section never disappears under the reader. */
function renderUpNext(d) {
  const order = d.readyOrder ?? [];
  const picks = order.slice(0, UP_NEXT_COUNT).map((id) => d.features[id]).filter(Boolean);
  // Unblocked work that somebody already holds. Shown apart from the picks:
  // "up next" is never empty while unblocked work exists, and a held feature
  // is not a pick.
  const held = (d.claimedUnblockedOrder ?? []).map((id) => d.features[id]).filter(Boolean);
  const heldNote = held.length
    ? `${held.length} more unblocked but claimed`
    : "";
  setText($("upnext-note"), order.length
    ? `${picks.length} of ${order.length} ready, in pick order${heldNote ? ` · ${heldNote}` : ""}`
    : held.length
      ? `nothing unclaimed is ready · ${heldNote}`
      : "nothing is ready to pick");
  const pickRows = picks.map((f) => {
    const claim = getClaimState(f);
    const right = claim.held
      ? `claimed by ${shortAgentId(claim.holder || f.claimed || "claimed")} · risk ${f.risk} — open detail`
      : `risk ${f.risk} — open detail`;
    return taskRow(f, `pick #${f.rank + 1}`, right);
  });
  const heldRows = held.map((f) => {
    const claim = getClaimState(f);
    const who = shortAgentId(claim.holder || f.claimed || "claimed");
    return taskRow(f, "claimed", `unblocked, held by ${who} · risk ${f.risk} — open detail`);
  });
  setHTML($("upnext-list"), pickRows.concat(heldRows).join(""));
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
      ? `forgectl next returns ${esc(next.id)}, which is already claimed`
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

function groupDagArrow() {
  return `<marker id="ar" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
      <path d="M 0 1 L 9 5 L 0 9 z" fill="currentColor" opacity=".55"></path>
    </marker>`;
}


/* A group whose children are themselves groups — a "phase of groups", like
   phase-flowd — is not a node in nested mode: it renders as a light bounding
   box around its child groups, labelled with the parent's full name and a
   completion line derived from the children's states. Nested mode is a
   two-pass (compound-node) layout, not a static overlay: the box is laid out
   as one node of the main graph, so toggling visibly re-arranges the whole
   view. With the toggle off, this renders byte-identically to the flat node
   view. */
const BOX_PAD = 16;
const BOX_LABEL_BAND = 30;

/** Translate an SVG path with absolute coordinates (the only shape
 *  computeDagLayout emits) by (dx, dy) — how a cluster's sub-layout edge
 *  paths are lifted onto the main canvas once the cluster's box is placed. */
function translatePath(d, dx, dy) {
  if (dx === 0 && dy === 0) return d;
  const toks = d.trim().split(/\s+/);
  const out = [];
  let i = 0;
  while (i < toks.length) {
    const t = toks[i++];
    if (t === "M") {
      out.push(`M ${Number(toks[i++]) + dx} ${Number(toks[i++]) + dy}`);
    } else if (t === "H") {
      out.push(`H ${Number(toks[i++]) + dx}`);
    } else if (t === "V") {
      out.push(`V ${Number(toks[i++]) + dy}`);
    } else {
      out.push(t);
    }
  }
  return out.join(" ");
}

function renderGroupDag(d) {
  const nested = document.getElementById("nested-btn")?.getAttribute("aria-pressed") === "true";
  const nodeIds = d.groups.map((g) => g.id);
  const known = new Set(nodeIds);
  const edges = [];
  const missing = [];
  for (const g of d.groups) {
    for (const dep of g.deps) {
      if (known.has(dep)) edges.push({ from: dep, to: g.id });
      else missing.push(`${dep}->${g.id}`);
    }
  }

  const byId = new Map(d.groups.map((g) => [g.id, g]));
  const boxKidsOf = (g) => (g.groupKids ?? []).map((k) => byId.get(k)).filter(Boolean);
  // A group whose groupKids resolve to real groups is a cluster: a compound
  // node in the main layout, drawn as a box around its children.
  const isCluster = (g) => nested && boxKidsOf(g).length > 0;

  // A box parent's state derives from its child groups with the same state
  // code the nodes use: all children done → done, any in progress (or any
  // done) → prog, any unspecced → block, any ready → wait, else queued.
  const stateMemo = new Map();
  const stateComputing = new Set();
  const boxStateOf = (g) => {
    if (stateMemo.has(g.id)) return stateMemo.get(g.id);
    if (stateComputing.has(g.id)) return "queue";
    stateComputing.add(g.id);
    const sts = boxKidsOf(g).map((k) => (isCluster(k) ? boxStateOf(k) : groupStateOf(d, k)));
    const st = sts.length && sts.every((s) => s === "done") ? "done"
      : sts.some((s) => s === "done" || s === "prog") ? "prog"
      : sts.some((s) => s === "block") ? "block"
      : sts.some((s) => s === "wait") ? "wait"
      : "queue";
    stateComputing.delete(g.id);
    stateMemo.set(g.id, st);
    return st;
  };
  // The two existing verdicts stay authoritative where they already rule:
  // the keystone candidates use the server's `g.state`, the node colours and
  // the caption use groupStateOf. Box parents are the only groups whose
  // verdict is re-derived, and only while nested mode is on — a phase whose
  // children are all done should read as done, not as a 0/0 leftover.
  const keystoneStateOf = (g) => (isCluster(g) ? boxStateOf(g) : g.state);
  const viewStateOf = (g) => (isCluster(g) ? boxStateOf(g) : groupStateOf(d, g));

  // The caption is shared by both modes; it reads the toggle state and the
  // box list that the chosen mode produced.
  const caption = (boxes) => {
    const candidates = d.groups
      .filter((g) => keystoneStateOf(g) !== "done")
      .map((g) => {
        const ds = downstream(d, g.id).filter((x) => keystoneStateOf(x) !== "done");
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
       ${d.groups.filter((g) => viewStateOf(g) === "block").length} holding unspecced work, which no
       amount of upstream progress will clear. Positions and routes are computed from the dependency
       graph, not hand-placed, so a new group needs no layout edits to stay legible.` +
      (nested && boxes.length
        ? ` <b>Nested:</b> a group whose children are groups is drawn as a box around them, labelled with its full name.`
        : "") +
      (missing.length ? ` <b>Note:</b> ${missing.length} dependency edge(s) reference a group not in this plan: ${esc(missing.join(", "))}.` : "");
  };

  // ---- flat mode: one node per group, byte-identical to the pre-cluster view
  if (!nested) {
    const layout = computeDagLayout(nodeIds, edges, {
      nodeWidth: NODE_W, nodeHeight: NODE_H, colGap: 46, rowGap: 14, originX: 20, originY: 40,
    });
    const node = (g) => {
      const { x, y } = layout.positions.get(g.id);
      const lbl = shortName(g);
      const st = groupStateOf(d, g);
      const t = TONE[st];
      const word = { done: "complete", prog: "in progress", wait: "ready", queue: "queued", block: "needs specs" }[st];
      return `<rect x="${x}" y="${y}" width="${NODE_W}" height="${NODE_H}" rx="3"
          fill="${t.fill}" stroke="${t.line}" stroke-width="${st === "wait" ? 1.1 : 1.4}"></rect>
        <text x="${x + 11}" y="${y + 20}" font-size="11" font-weight="${st === "done" ? 500 : 600}" fill="${t.ink}">${esc(lbl)}</text>
        <text x="${x + 11}" y="${y + 35}" font-size="9.5" fill="${t.ink}" opacity=".8">${g.done}/${g.n} · ${word}</text>`;
    };
    const edgePaths = edges.map((e) => layout.edgePath(e.from, e.to)).filter(Boolean);
    $("dag").setAttribute("viewBox", `0 0 ${layout.width} ${layout.height}`);
    setHTML($("dag"), `
      <defs>${groupDagArrow()}</defs>
      <text x="20" y="20" font-family="IBM Plex Mono, monospace" font-size="10.5" letter-spacing="1.4" fill="currentColor" opacity=".65">GROUP DEPENDENCY GRAPH — ${d.groups.length} GROUPS</text>
      <g stroke="currentColor" stroke-width="1.3" opacity=".55" marker-end="url(#ar)" fill="none">
        ${edgePaths.map((p) => `<path d="${p}"></path>`).join("")}
      </g>
      <g font-family="IBM Plex Mono, monospace">
        ${d.groups.map(node).join("")}
      </g>`);
    caption([]);
    return;
  }

  // ---- nested mode: two-pass compound layout ----
  //
  // Pass 1 (per cluster, children-first): every cluster parent sub-lays-out
  // its own children with the same engine, using per-node sizes so a child
  // that is itself a cluster contributes its own box as a compound node. The
  // cluster's box is the union of its children's laid-out rects plus padding
  // and a label band, and its size feeds the main layout as one node.
  //
  // Pass 2 (main): nodes = every group that is not inside a cluster (clusters
  // included — their children live entirely inside the box) + one pseudo-node
  // per cluster carrying the parent's id and the box's size. Every group dep
  // edge is hoisted to the outermost cluster of each endpoint: child-of-A →
  // child-of-B becomes A→B, child-of-A → flat F becomes A→F, flat F →
  // child-of-A becomes F→A, and edges between children of the same cluster
  // stay in that cluster's sub-layout. The main layout then treats each box
  // as an ordinary node, so the engine's no-edge-through-node-box guarantee
  // extends to the boxes, and toggling the view re-arranges the graph to
  // leave room for them.
  //
  // Composing: a cluster's children are drawn at their sub-layout positions
  // shifted so the sub-layout's box lands exactly on the main layout's
  // pseudo-node position — children sit inside the box by construction.

  // The outermost cluster that contains id, or id itself when none does.
  const containerMemo = new Map();
  const containerOf = (id) => {
    if (containerMemo.has(id)) return containerMemo.get(id);
    let cur = id;
    const seen = new Set();
    while (true) {
      if (seen.has(cur)) break; // malformed parent cycle
      seen.add(cur);
      const p = byId.get(cur)?.parent ?? null;
      const pg = p ? byId.get(p) : null;
      if (!pg || !isCluster(pg)) break;
      cur = pg.id;
    }
    containerMemo.set(id, cur);
    return cur;
  };

  // The direct child of cluster `clusterId` that is an ancestor-or-self of
  // id — the endpoint an edge touching id hoists to at that cluster's level.
  const directChildOf = (id, clusterId) => {
    let cur = id;
    const seen = new Set();
    while (true) {
      if (seen.has(cur)) return null; // cycle: not a well-formed descendant
      seen.add(cur);
      const p = byId.get(cur)?.parent ?? null;
      if (p === clusterId) return cur;
      if (!p) return null;
      cur = p;
    }
  };

  // clusterInfo(g): the cluster's box (sub-layout coordinates), size, sub-
  // layout, its sub-edges and per-child rects. Memoised and cycle-guarded — a
  // malformed plan where a group contains itself degrades to a flat node.
  const clusterMemo = new Map();
  const clusterStack = new Set();
  const clusterOf = (g) => {
    if (clusterMemo.has(g.id)) return clusterMemo.get(g.id);
    if (clusterStack.has(g.id)) return null;
    clusterStack.add(g.id);
    const children = boxKidsOf(g);
    // Sizes for the sub-layout: flat children are NODE_W×NODE_H; cluster
    // children contribute their own box size (children-first recursion).
    const childSizes = new Map();
    const childInfos = new Map();
    for (const k of children) {
      if (isCluster(k)) {
        const inner = clusterOf(k);
        if (inner) {
          childInfos.set(k.id, inner);
          childSizes.set(k.id, inner.size);
        } else {
          childSizes.set(k.id, { w: NODE_W, h: NODE_H });
        }
      } else {
        childSizes.set(k.id, { w: NODE_W, h: NODE_H });
      }
    }
    // Edges that belong in this cluster's sub-layout: both endpoints live
    // inside this cluster but in different direct children of it — anything
    // sharing a deeper child belongs to that deeper cluster's sub-layout,
    // and an endpoint that is the cluster itself (or outside it) never
    // qualifies. Descendant checks rather than containerOf, so the rule
    // holds for clusters nested inside other clusters too.
    const subEdges = [];
    for (const g2 of d.groups) {
      for (const dep of g2.deps) {
        const cu = directChildOf(g2.id, g.id);
        const cv = directChildOf(dep, g.id);
        if (cu === null || cv === null || cu === cv) continue;
        subEdges.push({ from: cv, to: cu });
      }
    }
    const sub = computeDagLayout(children.map((k) => k.id), subEdges, {
      nodeWidth: NODE_W, nodeHeight: NODE_H, colGap: 46, rowGap: 14, originX: 20, originY: 40,
      nodeSizes: childSizes,
    });
    // Children's rects in sub-layout coordinates: a flat child is its node
    // rect, a cluster child is its box (pseudo-node position + size).
    const childRects = new Map();
    for (const k of children) {
      const p = sub.positions.get(k.id);
      if (!p) continue;
      const inner = childInfos.get(k.id);
      childRects.set(k.id, inner
        ? { x1: p.x, y1: p.y, x2: p.x + inner.size.w, y2: p.y + inner.size.h }
        : { x1: p.x, y1: p.y, x2: p.x + NODE_W, y2: p.y + NODE_H });
    }
    let x1 = Infinity, y1 = Infinity, x2 = -Infinity, y2 = -Infinity;
    for (const r of childRects.values()) {
      x1 = Math.min(x1, r.x1); y1 = Math.min(y1, r.y1);
      x2 = Math.max(x2, r.x2); y2 = Math.max(y2, r.y2);
    }
    // 16px padding on every side; the label band is extra headroom at the
    // top holding the parent's full name and its completion line.
    const box = { x1: x1 - BOX_PAD - BOX_LABEL_BAND, y1: y1 - BOX_PAD - BOX_LABEL_BAND, x2: x2 + BOX_PAD, y2: y2 + BOX_PAD };
    const info = { size: { w: box.x2 - box.x1, h: box.y2 - box.y1 }, box, sub, subEdges, childRects, children };
    clusterMemo.set(g.id, info);
    clusterStack.delete(g.id);
    return info;
  };
  for (const g of d.groups) if (isCluster(g)) clusterOf(g);

  // Main layout: every group that is not inside a cluster. Clusters keep
  // their own ids as pseudo-nodes sized to their boxes; a group inside a
  // cluster is drawn at its sub-layout position, so it must not occupy a
  // second, phantom node here.
  const clusterIds = new Set();
  const childIds = new Set();
  for (const g of d.groups) {
    if (isCluster(g)) {
      clusterIds.add(g.id);
      for (const k of boxKidsOf(g)) childIds.add(k.id);
    }
  }
  const mainIds = d.groups.filter((g) => !childIds.has(g.id)).map((g) => g.id);
  const mainSizes = new Map();
  for (const g of d.groups) {
    if (isCluster(g)) mainSizes.set(g.id, clusterOf(g).size);
    else if (!childIds.has(g.id)) mainSizes.set(g.id, { w: NODE_W, h: NODE_H });
  }

  // Hoist every edge to the outermost cluster of each endpoint; edges whose
  // endpoints share a container are that container's sub-layout business.
  const mainEdges = [];
  for (const g of d.groups) {
    for (const dep of g.deps) {
      const cu = containerOf(g.id), cv = containerOf(dep);
      if (cu === cv) continue;
      mainEdges.push({ from: cv, to: cu });
    }
  }
  const mainLayout = computeDagLayout(mainIds, mainEdges, {
    nodeWidth: NODE_W, nodeHeight: NODE_H, colGap: 46, rowGap: 14, originX: 20, originY: 40,
    nodeSizes: mainSizes,
  });

  // Compose: a cluster's offset maps its sub-layout coordinates onto the
  // canvas; children translate by (pseudo-node position − box top-left), so
  // the box drawn at the pseudo-node's position encloses them.
  const absPos = new Map(); // flat group id → absolute {x, y}
  const absBoxes = new Map(); // cluster id → absolute box rect
  const absSubPaths = []; // sub-layout edge paths, translated to the canvas
  const place = (g, containerLayout, off) => {
    const info = clusterOf(g);
    const P = containerLayout.positions.get(g.id);
    const dx = P.x + off.x - info.box.x1;
    const dy = P.y + off.y - info.box.y1;
    absBoxes.set(g.id, { x1: info.box.x1 + dx, y1: info.box.y1 + dy, x2: info.box.x2 + dx, y2: info.box.y2 + dy });
    for (const k of info.children) {
      const p = info.sub.positions.get(k.id);
      if (!p) continue;
      if (isCluster(k)) {
        place(k, info.sub, { x: dx, y: dy });
      } else {
        absPos.set(k.id, { x: p.x + dx, y: p.y + dy });
      }
    }
    for (const e of info.subEdges) {
      const path = info.sub.edgePath(e.from, e.to);
      if (path) absSubPaths.push(translatePath(path, dx, dy));
    }
  };
  for (const g of d.groups) {
    if (!isCluster(g)) continue;
    if (containerOf(g.id) !== g.id) continue; // nested inside another cluster — placed by its parent
    place(g, mainLayout, { x: 0, y: 0 });
  }
  for (const g of d.groups) {
    if (isCluster(g) || childIds.has(g.id)) continue;
    absPos.set(g.id, mainLayout.positions.get(g.id));
  }
  const boxList = [...absBoxes.entries()].map(([id, box]) => ({ g: byId.get(id), box }));

  const node = (g) => {
    const p = absPos.get(g.id);
    if (!p) return ""; // box parents are drawn as boxes, not nodes
    const { x, y } = p;
    const lbl = shortName(g);
    const st = groupStateOf(d, g);
    const t = TONE[st];
    const word = { done: "complete", prog: "in progress", wait: "ready", queue: "queued", block: "needs specs" }[st];
    return `<rect x="${x}" y="${y}" width="${NODE_W}" height="${NODE_H}" rx="3"
        fill="${t.fill}" stroke="${t.line}" stroke-width="${st === "wait" ? 1.1 : 1.4}"></rect>
      <text x="${x + 11}" y="${y + 20}" font-size="11" font-weight="${st === "done" ? 500 : 600}" fill="${t.ink}">${esc(lbl)}</text>
      <text x="${x + 11}" y="${y + 35}" font-size="9.5" fill="${t.ink}" opacity=".8">${g.done}/${g.n} · ${word}</text>`;
  };

  const boxMarkup = ({ g, box }) => {
    const st = boxStateOf(g);
    const t = TONE[st];
    const kids = boxKidsOf(g);
    const doneKids = kids.filter((k) => (isCluster(k) ? boxStateOf(k) : groupStateOf(d, k)) === "done").length;
    const word = { done: "complete", prog: "in progress", wait: "ready", queue: "queued", block: "needs specs" }[st];
    return `<rect class="dag-box" data-nest="${esc(g.id)}" x="${box.x1}" y="${box.y1}" width="${box.x2 - box.x1}" height="${box.y2 - box.y1}" rx="8"
        fill="${t.fill}" fill-opacity=".3" stroke="${t.line}" stroke-opacity=".5" stroke-width="1"></rect>
      <text x="${box.x1 + 12}" y="${box.y1 + 15}" font-size="10.5" font-weight="600" fill="${t.ink}">${esc(g.name)}</text>
      <text x="${box.x1 + 12}" y="${box.y1 + 28}" font-size="9.5" fill="${t.ink}" opacity=".8">${doneKids}/${kids.length} · ${word}</text>`;
  };

  const edgePaths = mainEdges.map((e) => mainLayout.edgePath(e.from, e.to)).filter(Boolean).concat(absSubPaths);

  // Boxes are main-layout nodes, so the layout's extent already covers them
  // — the extension guard below is defensive, for boxes whose padding or
  // label band reaches past the computed width/height.
  let vx = 0, vy = 0, vw = mainLayout.width, vh = mainLayout.height;
  for (const { box } of boxList) {
    if (box.x1 < vx) vx = box.x1;
    if (box.y1 < vy) vy = box.y1;
    if (box.x2 > vw) vw = box.x2;
    if (box.y2 > vh) vh = box.y2;
  }
  $("dag").setAttribute("viewBox", `${vx} ${vy} ${vw - vx} ${vh - vy}`);
  setHTML($("dag"), `
    <defs>${groupDagArrow()}</defs>
    <text x="20" y="20" font-family="IBM Plex Mono, monospace" font-size="10.5" letter-spacing="1.4" fill="currentColor" opacity=".65">GROUP DEPENDENCY GRAPH — ${d.groups.length} GROUPS · NESTED</text>
    ${boxList.length ? `<g font-family="IBM Plex Mono, monospace">${boxList.map(boxMarkup).join("")}</g>` : ""}
    <g stroke="currentColor" stroke-width="1.3" opacity=".55" marker-end="url(#ar)" fill="none">
      ${edgePaths.map((p) => `<path d="${p}"></path>`).join("")}
    </g>
    <g font-family="IBM Plex Mono, monospace">
      ${d.groups.map(node).join("")}
    </g>`);
  caption(boxList);
}

/* ---------- feature-level DAG ---------- */
const F_W = 250, F_H = 26, F_COL = 290, F_ROW = 34, F_TOP = 56;

function renderDag(d) {
  if (dagView === "features") renderFeatureDag(d);
  else renderGroupDag(d);
}

function renderFeatureDag(d) {
  // Read the nested toggle fresh on every call — it is not a dagView, so the
  // only thing that re-renders on toggle is renderDag, which must see the
  // current state rather than a value captured at view-switch time.
  const nested = document.getElementById("nested-btn")?.getAttribute("aria-pressed") === "true";
  const targets = new Set();
  for (const f of Object.values(d.features)) f.deps.forEach((x) => targets.add(x));
  const nodeIds = Object.keys(d.features).filter((id) => d.features[id].deps.length || targets.has(id));
  const isolated = Object.keys(d.features).length - nodeIds.length;

  const edges = [];
  for (const id of nodeIds) for (const dep of d.features[id].deps) edges.push({ from: dep, to: id });

  const layout = computeDagLayout(nodeIds, edges, {
    nodeWidth: F_W, nodeHeight: F_H, colGap: F_COL - F_W, rowGap: F_ROW - F_H, originX: 20, originY: F_TOP,
    // Cluster the root layer by group first, same tie-break the hand-rolled
    // version used, so unrelated roots don't interleave arbitrarily.
    initialCompare: (a, b) => (d.features[a]?.group ?? "").localeCompare(d.features[b]?.group ?? "") || a.localeCompare(b),
  });

  const node = (id) => {
    const f = d.features[id], { x, y } = layout.positions.get(id), st = stateOf(f), t = TONE[st];
    return `<rect x="${x}" y="${y}" width="${F_W}" height="${F_H}" rx="3"
        fill="${t.fill}" stroke="${t.line}" stroke-width="${st === "wait" ? 1 : 1.3}"></rect>
      <text x="${x + 10}" y="${y + 17}" font-size="10" fill="${t.ink}">${GLYPH[st]}</text>
      <text x="${x + 24}" y="${y + 17}" font-size="10" font-weight="${st === "done" ? 400 : 600}" fill="${t.ink}">${esc(id)}</text>
      <text x="${x + F_W - 10}" y="${y + 17}" font-size="9" text-anchor="end" fill="${t.ink}" opacity=".65">r${f.risk}</text>`;
  };

  // Nested mode gathers the drawn features of a group under a light box —
  // the same .dag-box style the groups view uses, labelled with the group's
  // full name, drawn before the nodes. A group with fewer than two drawn
  // features gets no box; features with no group stay unboxed. The box is a
  // container, not a node: it never takes part in the layout (the graph is
  // not re-arranged), and feature edges may cross its boundary — the
  // no-edge-through-*node* guarantee is what the tests enforce.
  const F_BOX_PAD = 12;
  const boxes = [];
  if (nested) {
    const byGroup = new Map();
    for (const id of nodeIds) {
      const g = d.features[id].group;
      if (!g) continue;
      if (!byGroup.has(g)) byGroup.set(g, []);
      byGroup.get(g).push(id);
    }
    for (const [gid, ids] of byGroup) {
      if (ids.length < 2) continue;
      let x1 = Infinity, y1 = Infinity, x2 = -Infinity, y2 = -Infinity;
      for (const id of ids) {
        const p = layout.positions.get(id);
        x1 = Math.min(x1, p.x); y1 = Math.min(y1, p.y);
        x2 = Math.max(x2, p.x + F_W); y2 = Math.max(y2, p.y + F_H);
      }
      const group = d.groups.find((g) => g.id === gid);
      const st = group ? groupStateOf(d, group) : "queue";
      // 12px padding on every side; the label band is extra headroom at the
      // top holding the group's full name.
      boxes.push({
        gid,
        name: group?.name ?? gid,
        st,
        x1: x1 - F_BOX_PAD,
        y1: y1 - F_BOX_PAD - BOX_LABEL_BAND,
        x2: x2 + F_BOX_PAD,
        y2: y2 + F_BOX_PAD,
      });
    }
  }

  const boxMarkup = (b) => {
    const t = TONE[b.st];
    return `<rect class="dag-box" data-nest="${esc(b.gid)}" x="${b.x1}" y="${b.y1}" width="${b.x2 - b.x1}" height="${b.y2 - b.y1}" rx="8"
        fill="${t.fill}" fill-opacity=".3" stroke="${t.line}" stroke-opacity=".5" stroke-width="1"></rect>
      <text x="${b.x1 + 12}" y="${b.y1 + 15}" font-size="10.5" font-weight="600" fill="${t.ink}">${esc(b.name)}</text>`;
  };

  const edgePaths = edges.map((e) => layout.edgePath(e.from, e.to)).filter(Boolean);

  // Boxes sit within the layout's extent (they are unions of drawn feature
  // rects), but the viewBox grows defensively in case padding or the label
  // band reaches past it.
  let vx = 0, vy = 0, vw = layout.width, vh = layout.height;
  for (const b of boxes) {
    if (b.x1 < vx) vx = b.x1;
    if (b.y1 < vy) vy = b.y1;
    if (b.x2 > vw) vw = b.x2;
    if (b.y2 > vh) vh = b.y2;
  }
  $("dag").setAttribute("viewBox", `${vx} ${vy} ${vw - vx} ${vh - vy}`);
  setHTML($("dag"), `
    <defs>${groupDagArrow()}</defs>
    ${layout.layers
      .map((c, i) => `<text x="${20 + i * F_COL}" y="34" font-family="IBM Plex Mono, monospace" font-size="10" letter-spacing="1.2" fill="currentColor" opacity=".6">${
        i === 0 ? "NO DEPENDENCIES" : `DEPTH ${i}`
      } · ${c.length}</text>`)
      .join("")}
    ${boxes.length ? `<g font-family="IBM Plex Mono, monospace">${boxes.map(boxMarkup).join("")}</g>` : ""}
    <g stroke="currentColor" stroke-width="1.1" opacity=".45" marker-end="url(#ar)" fill="none">${edgePaths.map((p) => `<path d="${p}"></path>`).join("")}</g>
    <g font-family="IBM Plex Mono, monospace">${nodeIds.map(node).join("")}</g>`);

  const needsHuman = nodeIds.filter((id) => stateOf(d.features[id]) === "block").length;
  const queued = nodeIds.filter((id) => stateOf(d.features[id]) === "queue").length;

  $("dag-caption").innerHTML =
    `<b>${nodeIds.length} of ${d.meta.featuresTotal} features carry a dependency edge</b> — the other ${isolated} are
     independent and not drawn, which is why so much of the plan can run in parallel once a group opens.
     Columns are longest-path depth. Of the drawn features ${queued} are simply queued behind upstream
     work — no colour, nothing to do — and ${needsHuman} need a person to write a spec before any agent
     can touch them. Arrows point from a dependency to the feature that needs it.` +
    (nested && boxes.length
      ? ` <b>Nested:</b> the drawn features of a group are gathered under a light box labelled with the group's full name.`
      : "");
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
        <td><span class="pill st-${ci.mergeable ? "done" : "queue"}">${ci.mergeable ? "yes" : "no"}</span></td>
      </tr>`;
      }).join("")
    : `<tr><td colspan="6" style="color:var(--ink-2)">No branch has a recorded CI run yet.</td></tr>`);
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
  renderUpNext(data);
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
wireOpeners($("upnext-list"));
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
  // The nested-groups toggle is not a dagView: it switches only how the
  // groups view draws (flat nodes vs boxes around phase-of-groups parents),
  // so it must not take part in the exclusive view switching below.
  if (b.id === "nested-btn") {
    b.setAttribute("aria-pressed", String(b.getAttribute("aria-pressed") !== "true"));
    if (data) renderDag(data);
    return;
  }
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
      const qs = activeProjectId ? `?project=${encodeURIComponent(activeProjectId)}` : "";
      const res = await fetch(`/api/plan${qs}`, { cache: "no-store" });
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

    // Read projects metadata from the island.
    if (Array.isArray(snap.projects) && snap.projects.length > 0) {
      projectsList = snap.projects;
      // Restore from localStorage if the saved project still exists.
      const saved = localStorage.getItem(PROJECT_KEY);
      const validSaved = saved && projectsList.some((p) => p.id === saved);
      activeProjectId = validSaved ? saved : (snap.activeProject ?? projectsList[0].id);
    } else {
      // Single-project / legacy server: no projects metadata in the island.
      activeProjectId = snap.activeProject ?? null;
    }

    // Populate and show/hide the project dropdown.
    const sel = $("project-select");
    if (sel) {
      if (projectsList.length > 1) {
        sel.innerHTML = projectsList
          .map((p) => `<option value="${p.id}"${p.id === activeProjectId ? " selected" : ""}>${p.label}</option>`)
          .join("");
        sel.style.display = "";
      } else {
        sel.style.display = "none";
      }
    }

    bootstrapAt = snap.generatedAt;
    lastPush = Date.now();
    render(snap);
    setLive("up", "live · just now");
    if (activeProjectId) document.title = `forgectl/plan — ${activeProjectId}`;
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

// ---------------------------------------------------------------- SSE stream

function eventsUrl(projectId, since) {
  const params = new URLSearchParams();
  if (projectId) params.set("project", projectId);
  if (since) params.set("since", String(since));
  const qs = params.toString();
  return `/events${qs ? `?${qs}` : ""}`;
}

function openStream(projectId, since) {
  const url = eventsUrl(projectId, since);
  const source = new EventSource(url);
  source.addEventListener("plan", (e) => {
    gotFrame = true;
    const snap = JSON.parse(e.data);
    $("errbar").classList.remove("on");
    setLive("up", "live · just now");
    if (snap.generatedAt === data?.generatedAt) return;
    lastPush = Date.now();
    render(snap);
  });
  source.addEventListener("patch", (e) => {
    gotFrame = true;
    const p = JSON.parse(e.data);
    $("errbar").classList.remove("on");
    setLive("up", "live · just now");
    if (!data) return; // nothing to merge onto; the stream will resend in full
    lastPush = Date.now();
    render(applyPatch(p));
  });
  // Already current — the island was up to date, so there was nothing to send.
  source.addEventListener("synced", () => {
    gotFrame = true;
    setLive("up", "live · just now");
  });
  source.addEventListener("planerror", (e) => {
    try {
      const { message } = JSON.parse(e.data);
      setText($("errbar"), `forgectl poll failed — showing the last good snapshot. ${message}`);
      $("errbar").classList.add("on");
    } catch {}
  });
  source.addEventListener("planok", () => $("errbar").classList.remove("on"));
  source.onerror = () => {
    if (mode === "sse") setLive("down", "reconnecting…");
  };
  source.onopen = () => {
    if (mode === "sse") setLive("up", "live · just now");
  };
  return source;
}

// Tell the server which version the island gave us, so it can open with a
// patch — or nothing at all — instead of resending the whole plan.
let es = openStream(activeProjectId, bootstrapAt);

setTimeout(() => {
  if (!gotFrame) startPolling("no frame within " + SSE_DEADLINE_MS / 1000 + "s");
}, SSE_DEADLINE_MS);

// ---------------------------------------------------------------- project switch

function switchProject(newId) {
  if (newId === activeProjectId) return;
  activeProjectId = newId;
  localStorage.setItem(PROJECT_KEY, newId);

  // Close the current stream and reset streaming state.
  es.close();
  mode = "sse";
  gotFrame = false;
  if (pollTimer !== null) { clearInterval(pollTimer); pollTimer = null; }

  // Update URL without reload.
  history.replaceState(null, "", `?project=${encodeURIComponent(newId)}`);

  // Update title.
  const label = projectsList.find((p) => p.id === newId)?.label ?? newId;
  document.title = `forgectl/plan — ${label}`;

  // Reset filter state so the new project gets a fresh default.
  filterExplicit = false;
  recentExplicit = false;

  // Open a new stream — no `since` on a project switch (always full plan).
  es = openStream(newId, 0);

  setTimeout(() => {
    if (!gotFrame) startPolling("no frame within " + SSE_DEADLINE_MS / 1000 + "s");
  }, SSE_DEADLINE_MS);
}

$("project-select")?.addEventListener("change", (e) => {
  switchProject(e.target.value);
});

