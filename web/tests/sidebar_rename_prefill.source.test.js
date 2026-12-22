// The rename input prefills the session's current name, read live at open time: a rename handler string that carries
// session state makes a second rename prefill the stale render-time name. This checks the header template's handler.
const assert = require('node:assert/strict');
const test = require('node:test');

test('header handler in the template reads the live global, no server-side interpolation', () => {
  const fs = require('node:fs');
  const path = require('node:path');
  const html = fs.readFileSync(path.join(__dirname, '..', 'templates', 'index.html'), 'utf8');
  const attr = html.match(/onclick="(startRename\([^"]*)"/);
  assert.ok(attr, 'index.html header is missing a startRename onclick handler');
  assert.equal(attr[1], 'startRename(event, SESSION_ID)',
    'header handler must be the static global-reading form with no interpolated session state');
});
