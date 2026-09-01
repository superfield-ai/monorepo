const fs = require('fs');
let code = fs.readFileSync('public/index.html', 'utf8');

code = code.replace(
  '<button id="topo-sort-btn" aria-pressed="false">topological sort</button>',
  '<button id="waterfall-btn" aria-pressed="false">waterfall view</button>'
);

fs.writeFileSync('public/index.html', code);
