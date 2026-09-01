const fs = require('fs');
let code = fs.readFileSync('public/index.html', 'utf8');

const target = `<div class="shead">
    <h2>Features</h2>
    <div class="filters" id="filters"></div>
  </div>`;
const replacement = `<div class="shead">
    <h2>Features</h2>
    <div style="display:flex; flex-direction:column; align-items:flex-end; gap:8px;">
      <div class="filters" id="filters"></div>
      <div style="display:flex; gap:16px; font-size:12px; color:var(--ink-2);">
        <label style="cursor:pointer;"><input type="checkbox" id="show-completed-groups"> Show completed groups</label>
        <label style="cursor:pointer;"><input type="checkbox" id="topo-sort-groups"> Sort topologically</label>
      </div>
    </div>
  </div>`;

code = code.replace(target, replacement);
fs.writeFileSync('public/index.html', code);
