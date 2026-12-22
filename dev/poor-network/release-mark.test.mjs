// Tests of the release mark: the served file it writes and the comment form it takes. The mark must land in a file
// the chat page carries and no build-time hash guards, or every release row fails at the next page render.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import { RELEASE_MARK_PATH, appendReleaseMark } from './release-mark.mjs';

test('the release mark is a CSS comment in the served stylesheet the chat page inlines', () => {
  assert.equal(RELEASE_MARK_PATH, 'web/static/css/styles.css');
  const page = fs.readFileSync(new URL('../../web/templates/index.html', import.meta.url), 'utf8');
  assert.ok(page.includes('css/styles.css'), 'the chat page must serve the marked stylesheet');
});

test('a release mark appends a CSS comment to the trial tree\'s stylesheet', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'pn-release-mark-'));
  try {
    const file = path.join(root, RELEASE_MARK_PATH);
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, 'body { color: red; }\n');
    appendReleaseMark(root, 'bench release 1');
    appendReleaseMark(root, 'bench restart release restart-visible 1700000000000');
    const text = fs.readFileSync(file, 'utf8');
    assert.ok(text.startsWith('body { color: red; }\n'));
    assert.ok(text.includes('/* bench release 1 */'));
    assert.ok(text.includes('/* bench restart release restart-visible 1700000000000 */'));
    assert.ok(!text.includes('// bench'), 'a JS comment is not a CSS comment');
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});
