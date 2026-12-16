// ---------------------------------------------------------------------------
// The rows of a session at its first paint, in a headless Chrome at a phone size (954x730, touch). The page is the chat
// page of chat_page.fixture.js with the artifacts feature's page scripts, and the session is data/row_shift_11row.json:
// eleven rows of filler text with the row count, data ids, roles and settled heights of a live session. The fixture's
// artifact links (rows 3, 4, 7, 10 and 11) are left out of the text, so the page renders no artifact card. Row 5 is a
// user row long enough to fold, and its "Show full text" control appears when the fold is measured.
//
// Check: after the first frame that shows a row, no row whose box meets the viewport moves. The sampler records every
// animation frame's row boxes, and a failure names each step's frame, row and top.
//
// Each open loads the page into one browser, so the second open runs with the first open's caches.
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. The test fails when it is unset or names no file.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {answerChatRequest, createChatStore} = require('./chat_page.fixture');
const {launchChrome, stopChrome} = require('./lib/browser_driver');
const {until} = require('./session_page_fixture');

const WEB_DIR = path.join(__dirname, '..');
const FIXTURE = JSON.parse(fs.readFileSync(path.join(__dirname, 'data', 'row_shift_11row.json'), 'utf8'));
const SESSION_ID = 'row-shift-11row';
const SIZE = FIXTURE.sizeOpen;
const OPENS = 2;
const SAMPLE_MS = 4000;
// The viewport height the harness removes once the first row has painted: a resize that adds no scroll range.
const RESIZE_PX = 40;
const HALF_PX = 0.5;
const SLACK_PX = 1;
const FILLER = 'lorem ipsum dolor sit amet consectetur adipiscing elit sed do eiusmod tempor'.split(' ');
const INDEX_OF_ID = new Map(FIXTURE.rows.map((row) => [row.id, row.index]));

// The session's history: each row's filler text, sized by its word count. No row carries an artifact link.
function storeFor() {
  const store = createChatStore(SESSION_ID);
  store.messages = FIXTURE.rows.map((row, j) => {
    const words = Array.from({length: row.words}, (_, k) => FILLER[k % FILLER.length]);
    return {id: row.id, role: row.role, content: words.join(' '), event_index: j, timestamp: null,
      input_mode: null, uploaded_files: null};
  });
  return store;
}
const STORE = storeFor();

// The artifacts feature's page scripts, as the server renders them: Jinja comments are dropped, and each include
// resolves from web/templates, then from the feature's templates. The chat page fixture carries none of them.
const FEATURE_TEMPLATE_ROOTS = [
  path.join(WEB_DIR, 'templates'),
  path.join(WEB_DIR, 'features', 'artifacts', 'templates'),
];
function includeTemplate(name) {
  const file = FEATURE_TEMPLATE_ROOTS.map((root) => path.join(root, name))
    .find((candidate) => fs.existsSync(candidate));
  if (!file) throw new Error(`template include not found: ${name}`);
  return fs.readFileSync(file, 'utf8');
}
const ARTIFACT_PAGE_SCRIPTS = fs.readFileSync(
    path.join(WEB_DIR, 'features', 'artifacts', 'templates', 'artifacts', 'page_scripts.html'), 'utf8')
    .replace(/\{#[\s\S]*?-#\}/g, '')
    .replace(/\{% include '([^']+)' %\}/g, (_, name) => includeTemplate(name));
// The document carries the file-links loader inline. The module the artifact cards load is served at its own URL.
const FILE_LINKS_LOADER = fs.readFileSync(path.join(WEB_DIR, 'templates', 'js', 'chat', 'file-links.js'), 'utf8');

function withArtifactScripts(html) {
  if (!html.includes('</body>')) throw new Error('the chat page has no </body>');
  return html.replace('</body>', `<script>${FILE_LINKS_LOADER}</script>\n${ARTIFACT_PAGE_SCRIPTS}\n</body>`);
}

// The file a request for a feature's static asset names: /static/features/<feature>/<file> is
// web/features/<feature>/static/<file>. The module the loader fetches for file links is static/js's copy.
function ownStaticFile(pathname) {
  if (pathname === '/static/js/chat/file-links.js') return path.join(WEB_DIR, 'static', 'js', 'chat', 'file-links.js');
  const m = /^\/static\/features\/([^/]+)\/(.+)$/.exec(pathname);
  if (!m) return null;
  const root = path.join(WEB_DIR, 'features', m[1], 'static');
  const file = path.normalize(path.join(root, m[2]));
  return file.startsWith(root + path.sep) && fs.existsSync(file) ? file : null;
}

// The server answers the chat page, its page files and the feature assets. A page answer carries the artifact scripts.
function answer(req, res) {
  const file = ownStaticFile(new URL(req.url, 'http://127.0.0.1').pathname);
  if (file !== null) {
    const type = file.endsWith('.css') ? 'text/css; charset=utf-8' : 'text/javascript; charset=utf-8';
    res.writeHead(200, {'Content-Type': type});
    res.end(fs.readFileSync(file));
    return;
  }
  let status = 200;
  let headers = {};
  const wrapped = {
    writeHead(code, h) {
      status = code;
      headers = h;
    },
    end(body) {
      const isPage = String(headers['Content-Type'] || '').startsWith('text/html');
      res.writeHead(status, headers);
      res.end(isPage ? withArtifactScripts(String(body)) : body);
    },
  };
  if (!answerChatRequest(req, wrapped, STORE)) {
    res.writeHead(404);
    res.end();
  }
}

// Installed before the page's scripts run. From the first frame at which the page has #messages and the composer, for
// sampleMs, each frame records the innerHeight and the #messages geometry, and the top and height of each visible row
// by its data id. A row's "Show full text" control, when it has one, adds its box height and its top margin. The
// function is serialized into the page, so it has no closure.
function recordRowsPerFrame(sampleMs) {
  window.rowSamples = [];
  window.rowSamplingDone = false;
  window.rowSamplingError = null;
  let started = null;
  const frame = (now) => {
    try {
      const messages = document.getElementById('messages');
      if (messages === null || document.getElementById('input-area') === null) {
        requestAnimationFrame(frame);
        return;
      }
      if (started === null) started = now;
      const rows = Array.from(messages.querySelectorAll('[data-message-role]'))
        .filter((el) => el.getClientRects().length > 0)
        .map((el) => {
          const r = el.getBoundingClientRect();
          const more = el.querySelector('.user-msg-more');
          return {id: el.getAttribute('data-message-id'), top: r.top, height: r.height,
            more: more === null ? null : {height: more.getBoundingClientRect().height,
              marginTop: parseFloat(getComputedStyle(more).marginTop)}};
        });
      window.rowSamples.push({innerHeight: window.innerHeight, scrollTop: messages.scrollTop,
        scrollHeight: messages.scrollHeight, clientHeight: messages.clientHeight, rows});
      if (now - started < sampleMs) {
        requestAnimationFrame(frame);
      } else {
        window.rowSamplingDone = true;
      }
    } catch (err) {
      window.rowSamplingError = String(err);
      window.rowSamplingDone = true;
    }
  };
  requestAnimationFrame(frame);
}

async function openPage(chrome, base) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  try {
    const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
    const page = new Page(chrome.cdp, sessionId, targetId);
    await page.send('Page.enable');
    await page.send('Runtime.enable');
    await page.send('Emulation.setDeviceMetricsOverride',
      {width: SIZE.width, height: SIZE.height, deviceScaleFactor: 1, mobile: SIZE.touch});
    await page.send('Emulation.setTouchEmulationEnabled', {enabled: true, maxTouchPoints: 5});
    await page.send('Page.addScriptToEvaluateOnNewDocument',
      {source: `(${recordRowsPerFrame.toString()})(${SAMPLE_MS});`});
    await page.send('Page.navigate', {url: `${base}/?session=${encodeURIComponent(SESSION_ID)}`});
    await until(() => page.evaluate('window.rowSamples.some((s) => s.rows.length > 0)'), 'the first row to paint',
      SAMPLE_MS + 30000);
    await page.send('Emulation.setDeviceMetricsOverride',
      {width: SIZE.width, height: SIZE.height - RESIZE_PX, deviceScaleFactor: 1, mobile: SIZE.touch});
    await until(() => page.evaluate('window.rowSamplingDone === true'), 'the row sampling to finish',
      SAMPLE_MS + 30000);
    assert.equal(await page.evaluate('window.rowSamplingError'), null, 'the row sampler ran');
    return await page.evaluate('window.rowSamples');
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
  }
}

const onScreen = (rec, innerHeight) => rec.top + rec.height > 0 && rec.top < innerHeight;

// The first frame whose viewport height differs from the frame before it, or -1 when the harness did not resize.
function resizeFrame(samples) {
  return samples.findIndex((s, i) => i > 0 && s.innerHeight !== samples[i - 1].innerHeight);
}

// Every row that moves in the viewport after the first frame with a row and before the resize, and whose box meets
// the viewport in the frame before or the frame after the move.
function viewportSteps(samples) {
  const first = samples.findIndex((s) => s.rows.length > 0);
  const resize = resizeFrame(samples);
  const end = resize < 0 ? samples.length : resize;
  const steps = [];
  for (let i = first + 1; i < end; i += 1) {
    const prev = samples[i - 1];
    const cur = samples[i];
    const curById = new Map(cur.rows.map((rec) => [rec.id, rec]));
    for (const p of prev.rows) {
      const c = curById.get(p.id);
      if (c === undefined || Math.abs(c.top - p.top) <= HALF_PX) continue;
      if (onScreen(p, prev.innerHeight) || onScreen(c, cur.innerHeight)) {
        steps.push({frame: i, row: INDEX_OF_ID.get(p.id), before: p.top, after: c.top});
      }
    }
  }
  return {first, steps};
}

// After the viewport shrinks, a bottom-pinned list scrolls to its new bottom, which moves every row in the viewport
// but none in the list's content. So from the resize frame on, a row moves when its content position (top plus
// scrollTop) changes, and the resize must add no scroll range.
function resizeSteps(samples) {
  const frame = resizeFrame(samples);
  const steps = [];
  for (let i = frame; i < samples.length; i += 1) {
    const prev = samples[i - 1];
    const cur = samples[i];
    const curById = new Map(cur.rows.map((rec) => [rec.id, rec]));
    for (const p of prev.rows) {
      const c = curById.get(p.id);
      if (c === undefined) continue;
      const before = p.top + prev.scrollTop;
      const after = c.top + cur.scrollTop;
      if (Math.abs(after - before) > HALF_PX) {
        steps.push({frame: i, row: INDEX_OF_ID.get(p.id), before, after});
      }
    }
  }
  return {frame, steps, growth: samples[frame].scrollHeight - samples[frame - 1].scrollHeight};
}

// The first-row frame's gap to the list's real bottom: the scroll range that the frame's scrollTop leaves unused.
// A pinned open places the list at its bottom, so the gap is at most SLACK_PX.
function firstRowGap(samples) {
  const first = samples.findIndex((s) => s.rows.length > 0);
  const s = samples[first];
  return {first, gap: s.scrollHeight - s.clientHeight - s.scrollTop, scrollTop: s.scrollTop,
    scrollHeight: s.scrollHeight, clientHeight: s.clientHeight};
}

// The rows whose height changes between two frames, with the box of their "Show full text" control when they have one.
function changedRows(prev, cur) {
  const curById = new Map(cur.rows.map((rec) => [rec.id, rec]));
  return prev.rows.flatMap((p) => {
    const c = curById.get(p.id);
    if (c === undefined || Math.abs(c.height - p.height) <= HALF_PX) return [];
    const control = p.more && c.more
      ? `, control box ${p.more.height.toFixed(1)} -> ${c.more.height.toFixed(1)} px, margin-top ${c.more.marginTop} px`
      : '';
    return [`  row ${INDEX_OF_ID.get(p.id)}: height ${p.height.toFixed(1)} -> ${c.height.toFixed(1)}${control}`];
  });
}

// The moved frames, each with its frame before: the scroll position, every row's top, and the rows that changed height.
function describeFrames(samples, steps) {
  const tops = (sample) => sample.rows.map((rec) => `${INDEX_OF_ID.get(rec.id)}:${rec.top.toFixed(1)}`).join(' ');
  return [...new Set(steps.map((s) => s.frame))].map((frame) => {
    const prev = samples[frame - 1];
    const cur = samples[frame];
    const resized = changedRows(prev, cur);
    return `  frame ${frame - 1}: scrollTop ${prev.scrollTop} scrollHeight ${prev.scrollHeight} rows ${tops(prev)}\n`
      + `  frame ${frame}: scrollTop ${cur.scrollTop} scrollHeight ${cur.scrollHeight} rows ${tops(cur)}`
      + (resized.length > 0 ? `\n  heights changed in frame ${frame}:\n${resized.join('\n')}` : '');
  }).join('\n');
}

let server = null;
let base = null;

before(async () => {
  server = http.createServer(answer);
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  base = `http://127.0.0.1:${server.address().port}`;
});

after(() => {
  server.closeAllConnections();
  server.close();
});

test('no row moves after the first row paints, nor on a resize without growth (954x730 touch)', async (t) => {
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'row-shift-'));
  const chrome = await launchChrome(profileDir, '1280,900');
  const failures = [];
  try {
    for (let open = 1; open <= OPENS; open += 1) {
      const samples = await openPage(chrome, base);
      const {first, steps} = viewportSteps(samples);
      assert.ok(first >= 0, `open ${open}: no row was rendered in ${samples.length} frames`);
      const gap = firstRowGap(samples);
      t.diagnostic(`open ${open}: first-row frame ${gap.first} gap ${gap.gap.toFixed(1)} px`
        + ` (scrollTop ${gap.scrollTop}, scrollHeight ${gap.scrollHeight}, clientHeight ${gap.clientHeight})`);
      if (gap.gap > SLACK_PX) {
        failures.push(`open ${open}: the first-row frame ${gap.first} leaves ${gap.gap.toFixed(1)} px of scroll range `
          + `unused (scrollTop ${gap.scrollTop}, scrollHeight ${gap.scrollHeight}, clientHeight ${gap.clientHeight})`);
      }
      if (steps.length > 0) {
        const moves = steps.map((s) =>
          `  frame ${s.frame}, row ${s.row}: top ${s.before.toFixed(1)} -> ${s.after.toFixed(1)}`);
        failures.push(`open ${open}: ${steps.length} on-screen row moves after the first-row frame ${first}\n`
          + `${moves.join('\n')}\n${describeFrames(samples, steps)}`);
      }
      assert.ok(resizeFrame(samples) > 0, `open ${open}: the viewport did not resize in ${samples.length} frames`);
      const resize = resizeSteps(samples);
      const before = samples[resize.frame - 1];
      const after = samples[resize.frame];
      const last = samples[samples.length - 1];
      t.diagnostic(`open ${open}: resize at frame ${resize.frame}, clientHeight ${before.clientHeight} -> `
        + `${after.clientHeight}, scrollTop ${before.scrollTop} -> ${last.scrollTop} at the last frame, `
        + `bottom gap ${(last.scrollHeight - last.clientHeight - last.scrollTop).toFixed(1)} px, `
        + `scroll range change ${resize.growth} px`);
      if (resize.growth > 0) {
        failures.push(`open ${open}: the resize at frame ${resize.frame} added ${resize.growth} px of scroll range`);
      }
      if (resize.steps.length > 0) {
        const moves = resize.steps.map((s) =>
          `  frame ${s.frame}, row ${s.row}: content top ${s.before.toFixed(1)} -> ${s.after.toFixed(1)}`);
        failures.push(`open ${open}: ${resize.steps.length} row moves in the list's content after the resize at `
          + `frame ${resize.frame}\n${moves.join('\n')}`);
      }
    }
  } finally {
    await stopChrome(chrome);
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
  assert.equal(failures.length, 0, failures.join('\n\n'));
});
