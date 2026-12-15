/* Live overview with on-demand history, CI and feature details. */

const $ = (id) => document.getElementById(id);
const setHTML = (el, html) => { if (el.innerHTML !== html) el.innerHTML = html; };
const setText = (el, text) => { if (el.textContent !== text) el.textContent = text; };

const esc = (t) => String(t).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));
const DONE = (s) => s === "Merged" || s === "Wontfix";
const LABEL = { MergedPendingCriteria: "merged, criteria open", Merged: "merged", Wontfix: "won't fix", InProgress: "in progress", Specced: "specced", Proposed: "proposed" };

function getClaimState(f) {
  if (!f) return { kind: "unclaimed", holder: null, held: false, expired: false, reclaimable: true };
  const claim = f.claim ?? { kind: "unclaimed", holder: null, held: false, expired: false, reclaimable: true };
  if (claim.startedAt == null || claim.expiresAt == null) return claim;
  const now = Date.now() / 1000;
  return { ...claim, secsHeld: now - claim.startedAt, secsRemaining: claim.expiresAt - now, secsAgo: now - claim.expiresAt };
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
const SPECCED = (f) => f.specced ?? ((f.criteria?.length ?? 0) > 0 && (f.testPlan?.length ?? 0) > 0);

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

/* Status pills drawn inside SVG nodes. Words match the state pills in the
   tables below: done, in progress, ready (unblocked and specced), specced
   (specced, waiting on dependencies), needs spec. */
const PILL_WORD = { done: "done", prog: "in progress", wait: "ready", queue: "specced", block: "needs spec" };
function svgPill(st, x, y, anchor = "start") {
  const word = PILL_WORD[st], t = TONE[st];
  const w = Math.round(word.length * 5.6 + 12), h = 14;
  const x0 = anchor === "end" ? x - w : x;
  return `<rect class="dag-pill" x="${x0}" y="${y}" width="${w}" height="${h}" rx="7"
      fill="${t.fill}" stroke="${t.line}" stroke-width="1"></rect>
    <text x="${x0 + w / 2}" y="${y + 10}" font-size="9" text-anchor="middle" fill="${t.ink}">${word}</text>`;
}


let data = null, prev = null;
let filter = "all";
let filterExplicit = false;
let ciPage = 0;        // zero-based page of the recorded runs table
let activeTab = "overview";
let sectionRequest = null;
let historyRequest = null;
let historyData = null;
let loadedHistoryMonth = null;
let cachedCiPage = null;
let planEtag = null;
let groupFocus = "";   // group id picked in the dependency graph dropdown; "" is none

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

function apiUrl(path, params = {}) {
  const query = new URLSearchParams(params);
  if (activeProjectId) query.set("project", activeProjectId);
  return path + "?" + query;
}

async function readJson(url, signal) {
  const response = await fetch(url, { signal });
  if (!response.ok) throw new Error("Request failed (" + response.status + ")");
  return response.json();
}

function showTab(tab) {
  activeTab = tab;
  for (const button of $("dashboard-tabs").querySelectorAll("button")) {
    button.setAttribute("aria-pressed", String(button.dataset.tab === tab));
  }
  for (const panel of document.querySelectorAll("[data-dashboard-panel]")) {
    panel.hidden = panel.dataset.dashboardPanel !== tab;
  }
  if (tab === "ci") {
    loadCi();
  } else {
    sectionRequest?.abort();
    sectionRequest = null;
    if (data && tab === "features") renderFeatureSection();
    if (data && tab === "overview") renderOverview(data);
  }
}

async function loadCi() {
  sectionRequest?.abort();
  sectionRequest = null;
  if (cachedCiPage && cachedCiPage.result.page === ciPage && cachedCiPage.expires > Date.now()) {
    renderCi(cachedCiPage.result);
    return;
  }
  const request = new AbortController();
  sectionRequest = request;
  setText($("ci-note"), "Loading recorded CI runs…");
  try {
    const result = await readJson(apiUrl("/api/section", { view: "ci", page: ciPage }), request.signal);
    if (sectionRequest !== request) return;
    ciPage = result.page;
    cachedCiPage = { result, expires: Date.now() + 30_000 };
    renderCi(result);
  } catch {
    if (sectionRequest !== request) return;
    setText($("ci-note"), "Could not load CI runs.");
    $("ci-retry").hidden = false;
  } finally {
    if (sectionRequest === request) sectionRequest = null;
  }
}

function withHistory(current) {
  if ($("show-completed-btn").getAttribute("aria-pressed") !== "true" || !historyData) return current;
  const archived = Object.fromEntries(Object.entries(historyData.features).filter(([, feature]) => feature.archived));
  const groups = new Map(current.groups.map((g) => [g.id, g]));
  for (const old of historyData.groups) {
    const live = groups.get(old.id);
    if (!live) groups.set(old.id, old);
    else groups.set(old.id, { ...live, kids: [...new Set([...live.kids, ...old.kids.filter((id) => Object.hasOwn(archived, id))])] });
  }
  return { ...current, features: { ...archived, ...current.features }, groups: [...groups.values()] };
}

async function loadHistory(month) {
  historyRequest?.abort();
  historyRequest = null;
  if (historyData && month === loadedHistoryMonth) {
    $("history-month-label").hidden = false;
    setText($("history-status"), "");
    if (data && activeTab === "features") renderFeatureSection();
    return;
  }
  const request = new AbortController();
  historyRequest = request;
  setText($("history-status"), "Loading completed groups…");
  try {
    const months = $("history-month");
    if (!month) {
      const index = await readJson(apiUrl("/api/section", { view: "history" }), request.signal);
      if (historyRequest !== request) return;
      months.replaceChildren(...index.months.map((value) => new Option(value, value)));
      month = months.value;
    }
    if (!month) {
      setText($("history-status"), "No completed groups.");
      return;
    }
    const result = await readJson(apiUrl("/api/section", { view: "history", month }), request.signal);
    if (historyRequest !== request) return;
    historyData = result;
    loadedHistoryMonth = month;
    $("history-month-label").hidden = false;
    setText($("history-status"), "");
    if (data && activeTab === "features") renderFeatureSection();
  } catch {
    if (historyRequest === request) setText($("history-status"), "Could not load completed groups. Toggle them to retry.");
  } finally {
    if (historyRequest === request) historyRequest = null;
  }
}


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
  const completedNote = m.featuresArchived
    ? m.featuresArchived + " archived"
    : m.merged + " merged · " + m.wontfix + " won't fix";
  const cards = [
    ["done", `${totalDone}<small>/${totalAll}</small>`, "complete", completedNote],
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
  let groups = d.groups.filter((g) => !g.archived);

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
      if (f.hasCriteria ?? Boolean(f.criteria?.length)) satisfied++;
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
let detailRequest = null;
let detailData = null;
let detailRevision = null;
const dlg = () => $("detail");

function detailSummary() {
  return data?.features[detailId] ?? historyData?.features[detailId];
}

function openDetail(id) {
  closeDetail();
  detailId = id;
  if (!dlg().open) dlg().showModal();
  paintDetail();
}

function closeDetail() {
  detailRequest?.abort();
  detailRequest = null;
  detailId = null;
  detailData = null;
  detailRevision = null;
  if (dlg().open) dlg().close();
}

async function loadDetail(revision) {
  detailRequest?.abort();
  const request = new AbortController();
  detailRequest = request;
  detailRevision = revision;
  try {
    const result = await readJson(apiUrl("/api/feature", { id: detailId }), request.signal);
    if (detailRequest !== request) return;
    detailData = result;
    paintDetail();
  } catch {
    if (detailRequest === request) setText($("detail-body"), "Could not load feature details. Close and reopen to retry.");
  } finally {
    if (detailRequest === request) detailRequest = null;
  }
}

function paintDetail() {
  const summary = detailSummary();
  const revision = summary?.detailRevision ?? null;
  setText($("detail-title"), detailId);
  if (!detailData && !detailRequest) {
    setText($("detail-body"), "Loading feature details…");
    setText($("detail-pills"), "");
  }
  if (!detailRequest && (!detailData || detailRevision !== revision)) loadDetail(revision);
  if (!detailData) return;
  const { ci, ...spec } = detailData;
  const f = { ...spec, ...summary, id: detailId, problem: spec.problem, ci: { ...ci, ...summary?.ci, suites: ci.suites, passed: ci.passed, failed: ci.failed } };
  const claim = getClaimState(f);
  const st = stateOf(f);
  const g = data?.groups.find((x) => x.id === f.group) ?? historyData?.groups.find((x) => x.id === f.group);
  const isNext = data.next?.id === f.id && st !== "prog";
  const verdict = f.ci;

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
    f.unblockedClaimed ? '<span class="pill st-wait">unblocked, claimed</span>' : "",
    f.bumped ? '<span class="pill bump">bumped</span>' : "",
    f.kind !== "Feature" ? `<span class="pill">${esc(f.kind.toLowerCase())}</span>` : "",
  ].filter(Boolean).join(" "));

  const cell = (k, v) => `<div><div class="k">${k}</div><div class="v">${v}</div></div>`;
  const codes = (xs) => (xs.length ? xs.map((x) => `<code>${esc(x)}</code>`).join("") : "—");
  const list = (xs) => (xs.length ? `<ul>${xs.map((x) => `<li>${esc(x)}</li>`).join("")}</ul>` : null);

  const ciCell = !verdict.ran
    ? '<span style="color:var(--s-queue-ink)">never run</span>'
    : `<span style="color:var(--s-${ciState(verdict) === "done" ? "done" : "block"})">${
        ciState(verdict) === "done" ? "passed" : verdict.stale ? "stale" : "failed"
      }</span> · ${verdict.passed} passed${verdict.failed ? ` / ${verdict.failed} failed` : ""} · ${esc((verdict.headSha ?? "").slice(0, 7))}`;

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
      ${cell("Mergeable", verdict.mergeable ? "yes" : "no")}
      ${cell("Claim", claimCell)}
      ${f.completion ? cell("Completed", completionAge(f)) : ""}
      ${f.archivedAt ? cell("Archived", sinceText(f.archivedAt)) : ""}
      ${f.rank !== null && f.rank !== undefined ? cell("Pick order", `#${f.rank + 1}`) : ""}
      ${isNext && data.next.pos ? cell("Position", `${data.next.pos} of ${data.next.posOf} in group`) : ""}
    </div>
    ${st === "block"
      ? `<div class="dsec"><h4>Needs a human</h4><div class="note-body">No acceptance criteria and no
           test plan, so there is nothing for an agent to build against or verify. Writing them is a spec
           act, and a person makes that call.</div></div>`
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

/* The first ten ready features in dev queue order (`workctl queue`), then the unblocked-but-claimed ones. Without the
   queue, forgectl's own order, labelled a listing, not a recommendation. Always rendered, even when nothing is ready, so
   the section never disappears under the reader. */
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
    ? `${picks.length} of ${order.length} ready, in ${d.orderSource ?? "forgectl listing, not a recommendation"} order${heldNote ? ` · ${heldNote}` : ""}`
    : held.length
      ? `nothing unclaimed is ready · ${heldNote}`
      : "nothing is ready to pick");
  const pickRows = picks.map((f) => {
    const claim = getClaimState(f);
    const right = claim.held
      ? `claimed by ${shortAgentId(claim.holder || "claimed")} · risk ${f.risk} — open detail`
      : `risk ${f.risk} — open detail`;
    return taskRow(f, `pick #${f.rank + 1}`, right);
  });
  const heldRows = held.map((f) => {
    const claim = getClaimState(f);
    const who = shortAgentId(claim.holder || "claimed");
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
      ? `the next pick, ${esc(next.id)}, is already claimed`
      : next
        ? `next unclaimed pick is ${esc(next.id)}`
        : "");
    setHTML($("act-list"), running.map((f) => {
      const claim = getClaimState(f);
      const worker = shortAgentId(claim.holder || "claimed");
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
  const label = f.completion?.source === "guessed" ? `about ${age} (guessed)` : age;
  return f.completion?.outcome?.startsWith("force-") ? label + " · unattested" : label;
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

  const guesses = d.doneGuessedTime
    ? ` ${d.doneGuessedTime} completion time${d.doneGuessedTime === 1 ? " is" : "s are"} explicitly marked guessed.`
    : "";
  setHTML(
    $("recent-note"),
    rows.length
      ? `${rows.length} completed in the last ${win.label}.${guesses}`
      : `Nothing completed in the last ${win.label}.${guesses}`,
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

/* ---------- dependency graph ---------- */
function groupDagArrow() {
  return `<marker id="ar" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
      <path d="M 0 1 L 9 5 L 0 9 z" fill="currentColor" opacity=".55"></path>
    </marker>`;
}


/* ---------- feature-level DAG ---------- */
const F_W = 330, F_H = 26, F_COL = 370, F_ROW = 34, F_TOP = 56;

/* Every incomplete feature is drawn, with or without a dependency edge, so the
   graph holds exactly the work the In progress and Up next panels list. The dropdown picks one group: its features
   take the highlight colour and everything else dims, so the group's place in
   the graph is visible without hiding the rest. */
function renderDag(d) {
  const shown = (id) => d.features[id] && stateOf(d.features[id]) !== "done";
  // Finished features are left out, together with every edge that touches them.
  const open = Object.keys(d.features).filter(shown);
  const groupsWithOpen = d.groups
    .map((g) => ({ g, n: open.filter((id) => d.features[id].group === g.id).length }))
    .filter((x) => x.n > 0);
  if (groupFocus && !groupsWithOpen.some((x) => x.g.id === groupFocus)) groupFocus = "";
  const sel = $("dag-group");
  setHTML(sel, `<option value="">all groups</option>` + groupsWithOpen
    .map(({ g, n }) => `<option value="${esc(g.id)}">${esc(g.name)} · ${n} open</option>`).join(""));
  sel.value = groupFocus;
  const depsOf = (id) => d.features[id].deps.filter(shown);
  const inFocus = (id) => groupFocus && d.features[id].group === groupFocus;
  const nodeIds = open;

  const edges = [];
  for (const id of nodeIds) for (const dep of depsOf(id)) edges.push({ from: dep, to: id });

  const svg = $("dag");
  // No open work: empty the SVG and hide it. A layout of zero nodes is 40
  // units wide, and its lone column header stretched to full width read as a
  // giant "NO".
  if (!nodeIds.length) {
    setHTML(svg, "");
    svg.setAttribute("hidden", "");
    $("dag-caption").textContent = "No open features. Every feature in the plan is done.";
    return;
  }
  svg.removeAttribute("hidden");

  const layout = computeDagLayout(nodeIds, edges, {
    nodeWidth: F_W, nodeHeight: F_H, colGap: F_COL - F_W, rowGap: F_ROW - F_H, originX: 20, originY: F_TOP,
    // Cluster the root layer by group first, same tie-break the hand-rolled
    // version used, so unrelated roots don't interleave arbitrarily.
    initialCompare: (a, b) => (d.features[a]?.group ?? "").localeCompare(d.features[b]?.group ?? "") || a.localeCompare(b),
  });

  const node = (id) => {
    const f = d.features[id], { x, y } = layout.positions.get(id), st = stateOf(f), t = TONE[st];
    const hl = groupFocus && f.group === groupFocus;
    const dim = groupFocus && !hl;
    return `<g class="${hl ? "dag-hl" : dim ? "dag-dim" : ""}"${dim ? ' opacity=".35"' : ""}><rect x="${x}" y="${y}" width="${F_W}" height="${F_H}" rx="3"
        fill="${hl ? "var(--s-hl-soft)" : t.fill}" stroke="${hl ? "var(--s-hl)" : t.line}" stroke-width="${hl ? 2.4 : st === "wait" ? 1 : 1.3}"></rect>
      <text x="${x + 10}" y="${y + 17}" font-size="10" fill="${t.ink}">${GLYPH[st]}</text>
      <text x="${x + 24}" y="${y + 17}" font-size="10" font-weight="${st === "done" ? 400 : 600}" fill="${t.ink}"><title>${esc(id)} · risk ${f.risk}</title>${esc(id.length > 38 ? id.slice(0, 37) + "…" : id)}</text>
      ${svgPill(st, x + F_W - 6, y + 6, "end")}</g>`;
  };

  const edgePaths = edges.map((e) => layout.edgePath(e.from, e.to)).filter(Boolean);

  svg.setAttribute("viewBox", `0 0 ${layout.width} ${layout.height}`);
  // Draw at natural size at most: max-width still shrinks a wide graph to fit,
  // a small graph is never blown up to fill the figure.
  svg.style.width = `${layout.width}px`;
  setHTML(svg, `
    <defs>${groupDagArrow()}</defs>
    ${layout.layers
      .map((c, i) => `<text x="${20 + i * F_COL}" y="34" font-family="IBM Plex Mono, monospace" font-size="10" letter-spacing="1.2" fill="currentColor" opacity=".6">${
        i === 0 ? "NO OPEN DEPENDENCIES" : `DEPTH ${i}`
      } · ${c.length}</text>`)
      .join("")}
    <g stroke="currentColor" stroke-width="1.1" opacity=".45" marker-end="url(#ar)" fill="none">${edgePaths.map((p) => `<path d="${p}"></path>`).join("")}</g>
    <g font-family="IBM Plex Mono, monospace">${nodeIds.map(node).join("")}</g>`);

  const linked = new Set(edges.flatMap((e) => [e.from, e.to]));
  const isolated = nodeIds.length - linked.size;
  const needsHuman = nodeIds.filter((id) => stateOf(d.features[id]) === "block").length;
  const queued = nodeIds.filter((id) => stateOf(d.features[id]) === "queue").length;

  $("dag-caption").innerHTML =
    (groupFocus
      ? `<b>${open.filter(inFocus).length} open features in this group</b> are drawn in the highlight colour. `
      : "") +
    `<b>${nodeIds.length} open features</b>, ${linked.size} linked by a dependency edge and ${isolated}
     independent. Independent features sit in the first column with nothing waiting on them, which is
     why so much of the plan can run in parallel. Columns are longest-path depth over open work only:
     a dependency that is already done is not drawn. Of the drawn features ${queued} are simply queued behind upstream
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
  setText($("ci-note"), `last recorded run per branch · forgectl keeps no run history · ten per page`);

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

  const jobs = d.runs;
  const pages = d.pages;
  const first = jobs.length ? ciPage * d.pageSize + 1 : 0;
  setText($("ci-page-info"), jobs.length ? first + "–" + (first + jobs.length - 1) + " of " + c.runs + " · newest first" : "");
  $("ci-retry").hidden = true;
  $("ci-prev").disabled = ciPage === 0;
  $("ci-next").disabled = ciPage >= pages - 1;
  $("ci-pager").hidden = pages === 1;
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
        ${f.rank !== null && f.rank !== undefined ? `<span class="rank-badge" title="position in the dev queue (workctl queue), or forgectl's listing without it">#${f.rank + 1}</span>` : ""}
        <span class="pill st-${st}${f.status === "Wontfix" ? " wontfix" : ""}">${statusLabel}</span>
        ${claimPill}
        ${f.unblockedClaimed ? '<span class="pill st-wait" title="nothing blocks it, but another caller holds the claim">unblocked, claimed</span>' : ""}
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
    .filter((f) => !f.group && (!f.archived || showCompleted))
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
  const visible = Object.values(d.features).filter((f) => !f.archived || $("show-completed-btn").getAttribute("aria-pressed") === "true");
  const n = (st) => visible.filter((f) => stateOf(f) === st).length;
  const counts = {
    all: visible.length,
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
function renderOverview(current) {
  renderStats(current);
  renderRail(current);
  renderUpNext(current);
  renderActivity(current);
  renderRecent(current);
  renderDag(current);
}

function renderFeatureSection() {
  const current = withHistory(data);
  if (!filterExplicit) filter = defaultFilter(current);
  renderFilters(current);
  renderGroups(current);
  applyFilter();
}

function render(next) {
  prev = data;
  data = next;
  renderBanner(data.meta);
  if (activeTab === "overview") renderOverview(data);
  if (activeTab === "features") renderFeatureSection();
  if (detailId) paintDetail();
  const archivedFoot = data.meta.featuresArchived ? ` (${data.meta.featuresArchived} archived)` : "";
  setText($("foot-left"), `${data.meta.featuresTotal} features${archivedFoot} · ${data.meta.groupsTotal} groups`);
  setText($("foot-right"), `live from forgectl · forgectl ${data.meta.version} (${data.meta.commit})`);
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
$("ci-pager").addEventListener("click", (e) => {
  const b = e.target.closest("button");
  if (!b || b.disabled) return;
  ciPage += b.id === "ci-next" ? 1 : -1;
  loadCi();
});
wireOpeners($("act-list"));
wireOpeners($("upnext-list"));
wireOpeners($("recent-list"));

$("detail-close").addEventListener("click", closeDetail);
dlg().addEventListener("close", () => { if (!dlg().open) closeDetail(); });
dlg().addEventListener("click", (e) => { if (e.target === dlg()) closeDetail(); });

$("recent-toggle").addEventListener("click", (e) => {
  const b = e.target.closest("button");
  if (!b) return;
  recentWindow = Number(b.dataset.w);
  recentExplicit = true;
  renderRecent(data);
});
$("dag-group").addEventListener("change", (e) => {
  groupFocus = e.target.value;
  if (data) renderDag(data);
});
document.getElementById("ledger-toggles")?.addEventListener("click", (e) => {
  const b = e.target.closest("button");
  if (!b) return;
  const current = b.getAttribute("aria-pressed") === "true";
  b.setAttribute("aria-pressed", String(!current));
  if (b.id === "show-completed-btn") {
    if (current) {
      historyRequest?.abort();
      historyRequest = null;
      $("history-month-label").hidden = true;
      setText($("history-status"), "");
      filterExplicit = false;
    } else {
      filter = "done";
      filterExplicit = true;
      loadHistory($("history-month").value);
    }
  }
  if (data) renderFeatureSection();
});

$("dashboard-tabs").addEventListener("click", (event) => {
  const tab = event.target.closest("button")?.dataset.tab;
  if (tab && tab !== activeTab) showTab(tab);
});
$("ci-retry").addEventListener("click", loadCi);
$("history-month").addEventListener("change", (event) => loadHistory(event.target.value));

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
  if (data && activeTab === "overview") renderRecent(data);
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
      const project = activeProjectId;
      const res = await fetch(apiUrl("/api/plan"), {
        headers: planEtag ? { "if-none-match": planEtag } : {},
      });
      if (project !== activeProjectId || mode !== "poll") return;
      if (res.status !== 304) {
        if (!res.ok) throw new Error("Plan fetch failed");
        const snap = await res.json();
        if (project !== activeProjectId || mode !== "poll") return;
        planEtag = res.headers.get("etag");
        if (snap.generatedAt !== data?.generatedAt) render(snap);
      }
      lastPush = Date.now();
      setLive("up", "polling · just now");
      $("errbar").classList.remove("on");
    } catch {
      setLive("down", "reconnecting…");
    }
  };
  const project = activeProjectId;
  const schedule = async () => {
    await tick();
    if (mode === "poll" && project === activeProjectId) {
      pollTimer = setTimeout(schedule, data?.meta?.pollMs ?? 5000);
    }
  };
  schedule();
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

    if (snap.activeProject === activeProjectId && snap.features) {
      bootstrapAt = snap.generatedAt;
      lastPush = Date.now();
      render(snap);
      setLive("up", "live · just now");
    }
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
    orderSource: p.orderSource ?? data.orderSource,
    claimedUnblockedOrder: p.claimedUnblockedOrder ?? data.claimedUnblockedOrder,
    next: p.next,
    groups: p.groups ?? data.groups,
    doneGuessedTime: p.doneGuessedTime,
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
    if (snap.generatedAt === data?.generatedAt || !snap.features) return;
    lastPush = Date.now();
    render(snap);
  });
  source.addEventListener("patch", (e) => {
    gotFrame = true;
    const p = JSON.parse(e.data);
    $("errbar").classList.remove("on");
    setLive("up", "live · just now");
    if (p.from !== data?.generatedAt) {
      source.close();
      es = openStream(projectId, 0);
      return;
    }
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
  data = null;
  prev = null;
  mode = "sse";
  gotFrame = false;
  if (pollTimer !== null) { clearTimeout(pollTimer); pollTimer = null; }
  sectionRequest?.abort();
  sectionRequest = null;
  historyRequest?.abort();
  historyRequest = null;
  historyData = null;
  loadedHistoryMonth = null;
  cachedCiPage = null;
  ciPage = 0;
  planEtag = null;
  closeDetail();
  $("show-completed-btn").setAttribute("aria-pressed", "false");
  $("history-month-label").hidden = true;
  $("history-month").replaceChildren();
  setText($("history-status"), "");
  setHTML($("ci-jobs"), "");
  setHTML($("ci-stats"), "");
  setHTML($("ci-failures"), "");
  if (activeTab === "ci") loadCi();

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

