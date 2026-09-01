const fs = require('fs');
let code = fs.readFileSync('public/app.js', 'utf8');

// I need to replace the st === "prog" block
// Let's find the exact block:
const targetBlockRegex = /let styleAttr = "";[\s\S]*?if \(st === "prog"\) \{[\s\S]*?styleAttr = [^;]+;/;
const replacement = `let styleAttr = "";
          let extraClasses = "";
          if (st === "prog") {
             let total = 0;
             let satisfied = 0;
             const check = (list) => {
               if (!list) return;
               for (const item of list) {
                 if (typeof item === 'string') {
                   total++;
                   if (item.includes('[x]') || item.includes('[X]')) satisfied++;
                 }
               }
             };
             check(f.criteria);
             check(f.testPlan);
             let p = total === 0 ? 0 : (satisfied / total) * 100;

             let isStuck = false;
             if (f.branchTime) {
                const age = Date.now() / 1000 - f.branchTime;
                if (age > 15 * 60) isStuck = true;
             }
             if (isStuck) extraClasses += " stuck";
             
             styleAttr = \` style="background: linear-gradient(to top, var(--s-prog) \${p}%, var(--s-prog-soft) \${p}%); border-color: var(--s-prog)"\`;
          }`;

code = code.replace(targetBlockRegex, replacement);

fs.writeFileSync('public/app.js', code);
