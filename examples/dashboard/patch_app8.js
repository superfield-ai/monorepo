const fs = require('fs');
let code = fs.readFileSync('public/app.js', 'utf8');

code = code.replace(/topo-sort-btn/g, 'waterfall-btn');

const renderGroupsTarget = `function renderGroups(d) {
  const showCompleted = document.getElementById("show-completed-btn")?.getAttribute("aria-pressed") === "true";
  const topoSort = document.getElementById("waterfall-btn")?.getAttribute("aria-pressed") === "true";
  
  let groups = d.groups;
  if (!showCompleted) {
    groups = groups.filter((g) => !g.archived);
  }
  if (topoSort) {
    groups = topoSortGroups(groups);
  }
  
  setHTML($("groups"), groups
    .map((g) => {
      const pct = g.n ? Math.round((g.done / g.n) * 100) : 0;`;

const renderGroupsReplacement = `function renderGroups(d) {
  const showCompleted = document.getElementById("show-completed-btn")?.getAttribute("aria-pressed") === "true";
  const waterfallView = document.getElementById("waterfall-btn")?.getAttribute("aria-pressed") === "true";
  
  let groups = d.groups;
  if (!showCompleted) {
    groups = groups.filter((g) => !g.archived);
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
  
  setHTML($("groups"), groups
    .map((g) => {
      const pct = g.n ? Math.round((g.done / g.n) * 100) : 0;
      const depthStyle = waterfallView ? \` style="margin-left: \${depths.get(g.id) * 32}px; border-left-width: 4px; border-left-color: var(--s-prog);"\` : "";`;

code = code.replace(renderGroupsTarget, renderGroupsReplacement);

const returnGrpTarget = `return \`<div class="grp">`;
const returnGrpReplacement = `return \`<div class="grp"\${depthStyle}>`;
code = code.replace(returnGrpTarget, returnGrpReplacement);

const renderRailTarget = `const topoSort = document.getElementById("waterfall-btn")?.getAttribute("aria-pressed") === "true";
  let groups = d.groups;
  if (!showCompleted) {
    groups = groups.filter((g) => !g.archived);
  }
  if (topoSort) {
    groups = topoSortGroups(groups);
  }`;
const renderRailReplacement = `const waterfallView = document.getElementById("waterfall-btn")?.getAttribute("aria-pressed") === "true";
  let groups = d.groups;
  if (!showCompleted) {
    groups = groups.filter((g) => !g.archived);
  }
  if (waterfallView) {
    groups = topoSortGroups(groups);
  }`;
code = code.replace(renderRailTarget, renderRailReplacement);

fs.writeFileSync('public/app.js', code);
