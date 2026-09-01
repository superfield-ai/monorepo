const fs = require('fs');
let code = fs.readFileSync('public/app.js', 'utf8');

const target1 = `function renderRail(d) {
  setHTML($("rail"), d.groups
    .filter((g) => !g.archived)
    .map(`;
const replacement1 = `function renderRail(d) {
  const showCompleted = document.getElementById("show-completed-groups")?.checked || false;
  const topoSort = document.getElementById("topo-sort-groups")?.checked || false;
  let groups = d.groups;
  if (!showCompleted) {
    groups = groups.filter((g) => !g.archived);
  }
  if (topoSort) {
    groups = topoSortGroups(groups);
  }
  
  setHTML($("rail"), groups
    .map(`;
code = code.replace(target1, replacement1);

// I should make sure that the event listeners re-render BOTH renderGroups and renderRail!
const target2 = `document.getElementById("show-completed-groups")?.addEventListener("change", () => {
  if (data) renderGroups(data);
  applyFilter();
});
document.getElementById("topo-sort-groups")?.addEventListener("change", () => {
  if (data) renderGroups(data);
  applyFilter();
});`;
const replacement2 = `document.getElementById("show-completed-groups")?.addEventListener("change", () => {
  if (data) { renderGroups(data); renderRail(data); }
  applyFilter();
});
document.getElementById("topo-sort-groups")?.addEventListener("change", () => {
  if (data) { renderGroups(data); renderRail(data); }
  applyFilter();
});`;
code = code.replace(target2, replacement2);

fs.writeFileSync('public/app.js', code);
