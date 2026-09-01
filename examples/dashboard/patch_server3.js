const fs = require('fs');
let code = fs.readFileSync('server.ts', 'utf8');

code = code.replace(
  'mergeable: f.mergeable ?? false,',
  'mergeable: f.mergeable ?? false,\n      draft: f.draft ?? false,\n      reviewSha: f.review_head_sha ?? f.reviewHeadSha ?? null,'
);

fs.writeFileSync('server.ts', code);
