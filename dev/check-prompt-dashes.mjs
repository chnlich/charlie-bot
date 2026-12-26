#!/usr/bin/env node
// The prompt-dash guard: fail when a diff adds a prose line that holds an em-dash under prompts/ or skills/. A line
// inside a fenced code block, an HTML comment or a markdown table row is skipped. dev/check-pre-land.sh and CI run
// it as `dev/check-static.sh check-prompt-dashes <base-ref>`; --self-test proves the guard on a synthetic repository.
import process from 'node:process';

import { diffSelfTest, git } from './check-diff-selftest.mjs';

const EM_DASH = '—';
const SCOPES = ['prompts/', 'skills/'];

// Each line the diff from <base> to HEAD adds under the scopes, as {file, line, text}, `line` its number in the
// HEAD file. Only hunk bodies count: a `+` or `-` row outside one is a header, not an added line.
function addedLines(root, base) {
  const diff =
    git(root, ['diff', '--unified=0', '--no-color', '--no-renames', `${base}...HEAD`, '--', ...SCOPES]);
  const added = [];
  let file = null, line = 0, hunks = false;
  for (const row of diff.split('\n')) {
    if (row.startsWith('diff --git ')) {
      file = null;
      hunks = false;
    } else if (!hunks && row.startsWith('+++ b/')) file = row.slice(6);
    else if (row.startsWith('@@')) {
      hunks = true;
      line = Number(/^@@ -\d+(?:,\d+)? \+(\d+)/.exec(row)[1]);
    } else if (hunks && row.startsWith('+')) {
      added.push({ file, line, text: row.slice(1) });
      line += 1;
    } else if (hunks && row.startsWith(' ')) line += 1;
  }
  return added;
}

// Each line of <content> as comment-blanked prose text, or null where the line is not prose: inside a code fence
// or a table row. An HTML comment blanks to spaces, so line numbers stay aligned with the file's own lines.
function proseLines(content) {
  const blanked = content.replace(/<!--[\s\S]*?(-->|$)/g, (m) => m.replace(/[^\n]/g, ' '));
  const lines = [];
  let fence = null;
  for (const raw of blanked.split('\n')) {
    const text = raw.trim();
    const open = /^(`{3,}|~{3,})/.exec(text);
    const close = /^(`+|~+)\s*$/.exec(text);
    const prose = fence === null ? open === null && !text.startsWith('|') : false;
    if (fence === null && open !== null) fence = { char: open[1][0], len: open[1].length };
    else if (fence !== null && close !== null && close[1][0] === fence.char && close[1].length >= fence.len) {
      fence = null;
    }
    lines.push(prose ? text : null);
  }
  return lines;
}

// `path:line` for each added prose line that holds an em-dash, in the diff from <base> to HEAD.
function violations(root, base) {
  const files = new Map();
  const found = [];
  for (const { file, line, text } of addedLines(root, base)) {
    if (!text.includes(EM_DASH)) continue;
    if (!files.has(file)) files.set(file, proseLines(git(root, ['show', `HEAD:${file}`])));
    if (files.get(file)[line - 1]?.includes(EM_DASH)) {
      found.push(`${file}:${line}: em-dash in added prose`);
    }
  }
  return found;
}

// Prove the guard on a synthetic repository; each case resets to the base commit before its edit.
function selfTest() {
  const a = 'prompts/a.md', b = 'skills/b.md';
  diffSelfTest('prompt-dashes-', { [a]: 'base prose\n', [b]: 'base prose\n' }, [
    ['an em-dash in added prose fails', { [a]: 'new line — with a dash\n' }, 'change', true],
    ['an em-dash in skills prose fails', { [b]: 'new line —— with dashes\n' }, 'change', true],
    ['an em-dash in a fenced block passes', { [a]: 'text\n```\ndash — inside\n```\n' }, 'change', false],
    ['an em-dash in an HTML comment passes', { [a]: 'a <!-- dash — inside --> b\n' }, 'change', false],
    ['an em-dash over a comment line break passes', { [a]: 'x\n<!-- open —\nstill comment — -->\ny\n' }, 'change', false],
    ['an em-dash in a table row passes', { [a]: '| a | b — c |\n|---|---|\n' }, 'change', false],
    ['a clean addition passes', { [a]: 'new line, no dash\n' }, 'change', false],
  ], violations);
}

const base = process.argv[2];
if (base === '--self-test') selfTest();
else if (base === undefined || base === '') {
  console.error('usage: dev/check-prompt-dashes.mjs <base-ref> | --self-test');
  process.exit(2);
} else {
  const found = violations(process.cwd(), base);
  for (const line of found) console.error(line);
  if (found.length > 0) {
    console.error('Rule: prompts and skills prose uses no em-dash; write a comma, a colon or a new sentence instead.');
    process.exit(1);
  }
}
