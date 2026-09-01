const fs = require('fs');
let code = fs.readFileSync('public/app.js', 'utf8');

const target1 = `function renderGroups(d) {
  setHTML($("groups"), d.groups
    .filter((g) => !g.archived)
    .map((g) => {`;
const replacement1 = `function topoSortGroups(groups) {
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
  const showCompleted = document.getElementById("show-completed-groups")?.checked || false;
  const topoSort = document.getElementById("topo-sort-groups")?.checked || false;
  
  let groups = d.groups;
  if (!showCompleted) {
    groups = groups.filter((g) => !g.archived);
  }
  if (topoSort) {
    groups = topoSortGroups(groups);
  }
  
  setHTML($("groups"), groups
    .map((g) => {`;
code = code.replace(target1, replacement1);

const target2 = `$("filters").addEventListener("click", (e) => {`;
const replacement2 = `document.getElementById("show-completed-groups")?.addEventListener("change", () => {
  if (data) renderGroups(data);
  applyFilter();
});
document.getElementById("topo-sort-groups")?.addEventListener("change", () => {
  if (data) renderGroups(data);
  applyFilter();
});

$("filters").addEventListener("click", (e) => {`;
code = code.replace(target2, replacement2);

fs.writeFileSync('public/app.js', code);
