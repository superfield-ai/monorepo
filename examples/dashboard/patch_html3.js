const fs = require('fs');
let code = fs.readFileSync('public/index.html', 'utf8');

const target = `<div style="display:flex; gap:16px; font-size:12px; color:var(--ink-2); align-items:center; font-family:'IBM Plex Mono',monospace;">
      <label style="cursor:pointer;"><input type="checkbox" id="show-completed-groups"> Show completed groups</label>
      <label style="cursor:pointer;"><input type="checkbox" id="topo-sort-groups"> Sort topologically</label>
    </div>`;

const replacement = `<div class="filters" id="ledger-toggles" style="margin-left:auto;">
      <button id="show-completed-btn" aria-pressed="false">completed groups</button>
      <button id="topo-sort-btn" aria-pressed="false">topological sort</button>
    </div>`;

code = code.replace(target, replacement);
fs.writeFileSync('public/index.html', code);
