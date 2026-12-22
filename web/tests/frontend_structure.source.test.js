// The checks of the frontend structure that read source files only, so they run on every pull request (the
// "Source scan tests" step of .github/workflows/ci.yml). The checks of the pages' dependency graph run a subprocess and
// a VM, and live in frontend_structure.integration.test.js.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');

const WEB = path.join(__dirname, '..');
const ROOT = path.join(WEB, '..');

test('web/static has no package static directory', () => {
  const failures = [];
  for (const kind of ['features', 'backends']) {
    if (fs.existsSync(path.join(ROOT, 'web', 'static', kind))) {
      failures.push(
        `web/static/${kind}/: this URL prefix belongs to package static files, served from ` +
        `web/${kind}/<name>/static/; remove the directory.`);
    }
  }
  assert.equal(failures.length, 0, failures.join('\n'));
});

// The chat page's own stylesheet scopes every rule under body.chat-page, so the other pages, which
// do not carry that body class, render as before. The page's template sets the class and links the sheet.
test('the chat page stylesheet scopes every rule under body.chat-page', () => {
  const css = fs.readFileSync(path.join(WEB, 'static', 'css', 'chat-page.css'), 'utf8')
    .replace(/\/\*[\s\S]*?\*\//g, '');
  // Every selector list, including the rules nested in an at-rule such as the narrow-width @media block; the at-rule
  // preludes themselves carry no selector.
  const preludes = [...css.matchAll(/[^{}]+(?=\{)/g)].map((match) => match[0].trim())
    .filter((prelude) => !prelude.startsWith('@'));
  assert.ok(preludes.length > 0, 'chat-page.css has rules');
  const unscoped = preludes
    .flatMap((prelude) => prelude.split(',').map((selector) => selector.trim()))
    .filter((selector) => !selector.startsWith('body.chat-page'));
  assert.deepEqual(unscoped, []);
  const index = fs.readFileSync(path.join(WEB, 'templates', 'index.html'), 'utf8');
  assert.match(index, /<body class="chat-page /);
  assert.match(index, /href="\/static\/css\/chat-page\.css/);
});

// The sidebar's top rows: the brand, then New, then the search field, then the view pills.
test('the sidebar stacks the brand, New, search and the view pills in that order', () => {
  const index = fs.readFileSync(path.join(WEB, 'templates', 'index.html'), 'utf8');
  const offsets = ['id="sidebar-brand"', 'id="new-session-btn"', 'id="sidebar-search"', 'id="sidebar-filter-pills"']
    .map((marker) => {
      const offset = index.indexOf(marker);
      assert.ok(offset >= 0, `index.html has ${marker}`);
      return offset;
    });
  assert.deepEqual(offsets, [...offsets].sort((a, b) => a - b));
});
