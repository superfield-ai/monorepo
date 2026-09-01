const fs = require('fs');
let code = fs.readFileSync('public/app.js', 'utf8');

const targetBlockRegex = /let styleAttr = "";[\s\S]*?if \(st === "prog"\) \{[\s\S]*?styleAttr = [^;]+;/;
const replacement = `let styleAttr = "";
          let extraClasses = "";
          if (st === "prog") {
             let total = 5;
             let satisfied = 0;
             if (f.criteria && f.criteria.length > 0) satisfied++;
             if (f.ci.branchSha && !f.ci.draft) satisfied++;
             if (!f.ci.behind && f.ci.mergeable) satisfied++;
             if (f.ci.green && !f.ci.stale && f.ci.ran) satisfied++;
             if (f.ci.review === "Pass" && f.ci.reviewSha === f.ci.branchSha) satisfied++;
             
             let p = (satisfied / total) * 100;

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
