const fs = require('fs');
let code = fs.readFileSync('public/index.html', 'utf8');

const targetToRemove = `<div class="shead">
    <h2>Features</h2>
    <div style="display:flex; flex-direction:column; align-items:flex-end; gap:8px;">
      <div class="filters" id="filters"></div>
      <div style="display:flex; gap:16px; font-size:12px; color:var(--ink-2);">
        <label style="cursor:pointer;"><input type="checkbox" id="show-completed-groups"> Show completed groups</label>
        <label style="cursor:pointer;"><input type="checkbox" id="topo-sort-groups"> Sort topologically</label>
      </div>
    </div>
  </div>`;
const replacementToRemove = `<div class="shead">
    <h2>Features</h2>
    <div class="filters" id="filters"></div>
  </div>`;
code = code.replace(targetToRemove, replacementToRemove);

const targetToInsert = `<div class="legend">
    <span><i class="sw" style="background:var(--s-done);border-color:var(--s-done)"></i>complete</span>`;
const replacementToInsert = `<div style="display:flex; justify-content:space-between; align-items:flex-start; margin-top:12px;">
    <div class="legend" style="margin-top:0;">
      <span><i class="sw" style="background:var(--s-done);border-color:var(--s-done)"></i>complete</span>`;
code = code.replace(targetToInsert, replacementToInsert);

const targetEndInsert = `<span><i class="sw" style="background:var(--s-block);border-color:var(--s-block)"></i>needs a human — unspecced</span>
  </div>
</div>`;
const replacementEndInsert = `<span><i class="sw" style="background:var(--s-block);border-color:var(--s-block)"></i>needs a human — unspecced</span>
    </div>
    <div style="display:flex; gap:16px; font-size:12px; color:var(--ink-2); align-items:center; font-family:'IBM Plex Mono',monospace;">
      <label style="cursor:pointer;"><input type="checkbox" id="show-completed-groups"> Show completed groups</label>
      <label style="cursor:pointer;"><input type="checkbox" id="topo-sort-groups"> Sort topologically</label>
    </div>
  </div>
</div>`;
code = code.replace(targetEndInsert, replacementEndInsert);

fs.writeFileSync('public/index.html', code);
