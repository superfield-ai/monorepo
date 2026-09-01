const fs = require('fs');
let code = fs.readFileSync('public/app.js', 'utf8');

const target = 'if (kids.some((f) => stateOf(f, nowSecs) === "prog")) return "prog";';
const replacement = 'if (g.done > 0 || kids.some((f) => stateOf(f, nowSecs) === "prog")) return "prog";';

code = code.replace(target, replacement);
fs.writeFileSync('public/app.js', code);
