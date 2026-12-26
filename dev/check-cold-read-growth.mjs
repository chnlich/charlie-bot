#!/usr/bin/env node
// The cold-read growth guard: fail when a diff nets new LLM checks into prompts/cold_read.md — a `<!-- section:`
// block or a `(N) ` question line — without a `Cross-family-review: <model family>` trailer on a commit of
// <base>..HEAD, unless it removes at least as many sections and questions as it adds. Each check is another
// model call on every cold read. dev/check-pre-land.sh and CI run it as `dev/check-static.sh
// check-cold-read-growth <base-ref>`; --self-test proves the guard on a synthetic repository.
import process from 'node:process';

import { diffSelfTest, git } from './check-diff-selftest.mjs';

const FILE = 'prompts/cold_read.md';
const SECTION = '<!-- section:';
const QUESTION = /^\([0-9]+\) /;

// The added and removed lines of FILE in the diff from <base> to HEAD.
function changedLines(root, base) {
  const diff = git(root, ['diff', '--unified=0', '--no-color', '--no-renames', `${base}...HEAD`, '--', FILE]);
  const added = [];
  const removed = [];
  let hunks = false;
  for (const row of diff.split('\n')) {
    if (row.startsWith('diff --git ')) hunks = false;
    else if (!hunks && row.startsWith('@@')) hunks = true;
    else if (hunks && row.startsWith('+')) added.push(row.slice(1));
    else if (hunks && row.startsWith('-')) removed.push(row.slice(1));
  }
  return { added, removed };
}

const isSection = (line) => line.includes(SECTION);
const isQuestion = (line) => QUESTION.test(line);
const isCheck = (line) => isSection(line) || isQuestion(line);

// The violations of the diff from <base> to HEAD in the checkout at <root>: the file nets new sections or
// questions without a review trailer and without removing at least as many checks as it adds.
function violations(root, base) {
  const { added, removed } = changedLines(root, base);
  const count = (lines, test) => lines.filter(test).length;
  const sections = count(added, isSection) - count(removed, isSection);
  const questions = count(added, isQuestion) - count(removed, isQuestion);
  if (sections <= 0 && questions <= 0) return [];
  const addedChecks = count(added, isCheck);
  const removedChecks = count(removed, isCheck);
  if (removedChecks >= addedChecks) return [];
  const trailers =
    git(root, ['log', '--format=%(trailers:key=Cross-family-review,valueonly)', `${base}..HEAD`]);
  if (trailers.trim() !== '') return [];
  const grew = [sections > 0 && `+${sections} section`, questions > 0 && `+${questions} question`]
    .filter(Boolean)
    .join(' and ');
  return [`${FILE} nets ${grew} without cross-family review (added ${addedChecks}, removed ${removedChecks})`];
}

// Prove the guard on a synthetic repository; each case resets to the base commit before its edit.
function selfTest() {
  const baseText = '<!-- section: one_system_prompt -->\n(1) first question\n(2) second question\n';
  const section = '<!-- section: two_system_prompt -->\n';
  const question = '(3) third question\n';
  diffSelfTest('cold-read-growth-', { [FILE]: baseText }, [
    ['a new section fails', { [FILE]: baseText + section }, 'change', true],
    ['a new question fails', { [FILE]: baseText + question }, 'change', true],
    ['growth with a review trailer passes', { [FILE]: baseText + section },
      'change\n\nCross-family-review: example-family', false],
    ['a review trailer with no family fails', { [FILE]: baseText + section },
      'change\n\nCross-family-review:', true],
    ['a trailer-looking body line fails', { [FILE]: baseText + section },
      'change\n\nCross-family-review: example-family\n\nmore body text', true],
    ['a removal that offsets the addition passes',
      { [FILE]: '<!-- section: one_system_prompt -->\n' + section + '(1) first question\n' }, 'change', false],
    ['a clean edit passes', { [FILE]: baseText.replace('first', 'the first') }, 'change', false],
  ], violations);
}

const base = process.argv[2];
if (base === '--self-test') {
  selfTest();
} else if (base === undefined || base === '') {
  console.error('usage: dev/check-cold-read-growth.mjs <base-ref> | --self-test');
  process.exit(2);
} else {
  const found = violations(process.cwd(), base);
  for (const line of found) console.error(line);
  if (found.length > 0) {
    console.error(
      `Rule: ${FILE} growth is a new model check on every cold read; land it with a ` +
        '`Cross-family-review: <model family>` commit trailer, or remove at least as many existing ' +
        'sections and questions as the diff adds.'
    );
    process.exit(1);
  }
}
