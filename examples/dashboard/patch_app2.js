const fs = require('fs');
let code = fs.readFileSync('public/app.js', 'utf8');

const target = 'styleAttr = \` style="background: linear-gradient(to top, \${fillCol} \${p}%, transparent \${p}%); border-color: \${fillCol}"\`;';
const replacement = 'styleAttr = \` style="background: linear-gradient(to top, \${fillCol} \${p}%, color-mix(in srgb, \${fillCol} 15%, transparent) \${p}%); border-color: \${fillCol}"\`;';

code = code.replace(target, replacement);
fs.writeFileSync('public/app.js', code);
