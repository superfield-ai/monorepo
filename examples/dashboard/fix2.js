const fs = require('fs');
let code = fs.readFileSync('public/app.js', 'utf8');
code = code.replace(/\} border-color: var\(--s-prog\)"\`;\n          \}/g, '}');
fs.writeFileSync('public/app.js', code);
