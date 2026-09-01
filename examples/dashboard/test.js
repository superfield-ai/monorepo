const fs = require('fs');
// Let's run a quick simulation of groupStateOf for e7-dsl-surface
const payload = JSON.parse(fs.readFileSync('export.json'));
console.log("actions-shim-table status:", payload.db.features["actions-shim-table"].status);
