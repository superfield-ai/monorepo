const fs = require('fs');
let code = fs.readFileSync('public/app.js', 'utf8');

const t1 = `const showCompleted = document.getElementById("show-completed-groups")?.checked || false;
  const topoSort = document.getElementById("topo-sort-groups")?.checked || false;`;
const r1 = `const showCompleted = document.getElementById("show-completed-btn")?.getAttribute("aria-pressed") === "true";
  const topoSort = document.getElementById("topo-sort-btn")?.getAttribute("aria-pressed") === "true";`;
code = code.replace(t1, r1).replace(t1, r1); // Replace in both renderRail and renderGroups

const t2 = `document.getElementById("show-completed-groups")?.addEventListener("change", () => {
  if (data) { renderGroups(data); renderRail(data); }
  applyFilter();
});
document.getElementById("topo-sort-groups")?.addEventListener("change", () => {
  if (data) { renderGroups(data); renderRail(data); }
  applyFilter();
});`;

const r2 = `document.getElementById("ledger-toggles")?.addEventListener("click", (e) => {
  const b = e.target.closest("button");
  if (!b) return;
  const current = b.getAttribute("aria-pressed") === "true";
  b.setAttribute("aria-pressed", String(!current));
  if (data) { renderGroups(data); renderRail(data); }
  applyFilter();
});`;

code = code.replace(t2, r2);

fs.writeFileSync('public/app.js', code);
