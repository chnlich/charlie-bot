// Prints the Claude usage row of one /api/ext-usage answer, as the read check records it: each window's reading as the
// panel rounds it, and the row's error text when it carries one. An answer without a Claude row prints the whole
// answer.
//
//   node dev/improve/usage-read-check-row.mjs <ext-usage.json>

import fs from 'node:fs';

const answer = JSON.parse(fs.readFileSync(process.argv[2], 'utf8'));
const row = answer.providers?.['claude:main'];
if (!row) {
  console.log(`no claude:main row; answer: ${JSON.stringify(answer)}`);
} else {
  const lines = [`provider ${row.provider} account ${row.account}`];
  for (const window of row.windows ?? []) {
    const reading = window.utilization === null ? '?' : `${Math.round(window.utilization)}%`;
    lines.push(`window ${window.window_minutes} min: ${reading}`);
  }
  if (row.error !== undefined) {
    lines.push(`error: ${row.error}`);
  }
  console.log(lines.join('\n'));
}
