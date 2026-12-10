// ---------------------------------------------------------------------------
// One prefix, one path. A file link under /absolute_filepath/ resolves to one
// absolute path, one card and one plan badge. Retired /files/ aliases are
// recognized and marked without a request. A link whose target the server has nothing at is
// marked where it appears, in each of the three carriers the render already walks. The
// marking costs the render no request it was not already going to make. The
// fake DOM and the vm harness live in file_link_dom_stub.js, shared with
// chat_url_ascii_boundary.test.js.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const test = require('node:test');

const {
  PAGE_URL,
  ARTIFACT_ABS,
  TEXT_NODE,
  MARKER_CLASS,
  FakeText,
  anchor,
  inlineCode,
  makeMessage,
  loadArtifactsScript,
  render,
  markersIn,
  insertedCards,
  statusResponder,
} = require('./file_link_dom_stub');

const { SESSION_ID, SESSION_DIR } = require('./lib/sandbox_globals');

const PREFIXES = ['/absolute_filepath'];

// ---------------------------------------------------------------------------
// Parse equivalence
// ---------------------------------------------------------------------------

test('the canonical prefix resolves to the absolute path', () => {
  const {context} = loadArtifactsScript();
  const resolved = PREFIXES.map((prefix) => context.Chat.resolveHtmlArtifactLink(prefix + ARTIFACT_ABS));

  resolved.forEach((link, index) => assert.ok(link, PREFIXES[index] + ' resolves'));
  assert.deepEqual(new Set(resolved.map((link) => link.absPath)), new Set([ARTIFACT_ABS]));
  // The fetch URL keeps the prefix it arrived under — the one the server answers on.
  resolved.forEach((link, index) => assert.equal(link.fetchUrl, PREFIXES[index] + ARTIFACT_ABS));
});

test('an encoded path and a full URL resolve alike under the new prefix', () => {
  const {context} = loadArtifactsScript();
  const encoded = '/absolute_filepath/%2Ftmp%2Freport/artifacts/plot.html';
  const full = PAGE_URL.replace(/\/$/, '') + encoded;

  assert.equal(context.Chat.resolveHtmlArtifactLink(encoded).absPath, '//tmp/report/artifacts/plot.html');
  assert.equal(context.Chat.resolveHtmlArtifactLink(full).absPath, '//tmp/report/artifacts/plot.html');
});

test('the carriers of one artifact link dedupe to a single card inside one message', async () => {
  const {context, requests} = loadArtifactsScript();
  const {root, prose} = makeMessage([
    anchor('/absolute_filepath' + ARTIFACT_ABS, 'as the UI builds it'),
    new FakeText(' and '),
    inlineCode('/absolute_filepath' + ARTIFACT_ABS),
  ]);

  await render(context, root);

  const cards = insertedCards(prose.parentNode);
  assert.equal(cards.length, 1, 'one card for one file');
  assert.equal(cards[0].dataset.artifactPath, ARTIFACT_ABS);
  assert.deepEqual(requests, [], 'a card costs no request until it is expanded');
});

test('a plan version link carries the plan badge', async () => {
  const snapshot = {
    plans: [{
      id: 3,
      title: 'A plan',
      state: 'approved',
      takeoff: {v: 2},
      versions: [{v: 1, file: 'artifacts/plan_01.html'}, {v: 2, file: 'artifacts/plan_02.html'}],
    }],
  };
  const planPanel = {ready: () => Promise.resolve(), getRegistrySnapshot: () => snapshot};
  const {context} = loadArtifactsScript({planPanel});
  const {root, prose} = makeMessage([anchor(PREFIXES[0] + SESSION_DIR + '/artifacts/plan_02.html')]);
  await render(context, root);
  const cards = insertedCards(prose.parentNode);
  assert.equal(cards.length, 1);
  assert.match(cards[0].innerHTML, /plan-compact-card/);
  assert.match(cards[0].innerHTML, /plan-compact-version">v2</);
});

// ---------------------------------------------------------------------------
// Failure shapes: one real shape per class the link scanner distinguishes
// ---------------------------------------------------------------------------

test('a missing-prefix path in an anchor is marked and stays clickable', async () => {
  // The absolute prefix was dropped: /sessions/... instead of /home/user/.charliebot/sessions/...
  const href = '/absolute_filepath/sessions/' + SESSION_ID + '/data/trace.json';
  const {context, requests} = loadArtifactsScript({respond: statusResponder({})});
  const link = anchor(href);
  const {root, prose} = makeMessage([link]);

  await render(context, root);

  assert.deepEqual(requests, [{url: 'https://charliebot.example' + href, method: 'HEAD'}]);
  const markers = markersIn(prose);
  assert.equal(markers.length, 1);
  assert.equal(link.nextSibling, markers[0], 'the marker sits at the occurrence');
  assert.equal(link.getAttribute('href'), href, 'the anchor is left clickable');
});

test('a foreign-root path in inline code is marked', async () => {
  const {context, requests} = loadArtifactsScript({respond: statusResponder({})});
  const code = inlineCode('see /absolute_filepath/lustre/fsw/runs/step100/trace.json for the capture');
  const {root, prose} = makeMessage([code]);

  await render(context, root);

  assert.equal(requests.length, 1);
  assert.equal(requests[0].method, 'HEAD');
  assert.equal(markersIn(prose).length, 1);
  assert.equal(code.nextSibling, markersIn(prose)[0]);
});

test('a missing path in prose text is marked at the occurrence, splitting the text node', async () => {
  const {context} = loadArtifactsScript({respond: statusResponder({})});
  const missing = '/absolute_filepath/tmp/run-17/loss.csv';
  const {root, prose} = makeMessage([new FakeText('the numbers are at ' + missing + ' if you want them.')]);

  await render(context, root);

  const markers = markersIn(prose);
  assert.equal(markers.length, 1);
  const before = markers[0].parentNode.childNodes[markers[0].parentNode.childNodes.indexOf(markers[0]) - 1];
  assert.equal(before.nodeType, TEXT_NODE);
  assert.ok(before.nodeValue.endsWith(missing), 'the split lands just past the link');
  assert.equal(prose.textContent.indexOf('if you want them.') !== -1, true, 'the rest of the sentence survives');
});

test('a wrong artifact filename is marked on its card, by the fetch the expand already makes', async () => {
  const wrong = SESSION_DIR + '/artifacts/plan_absolute-filepath-prefix_v9.html';
  const {context, requests} = loadArtifactsScript({respond: statusResponder({})});
  const {root, prose} = makeMessage([anchor('/absolute_filepath' + wrong)]);

  await render(context, root);
  assert.deepEqual(requests, [], 'no probe is spent on an artifact link at render');

  const card = insertedCards(prose.parentNode)[0];
  await context.Chat.expandArtifactCard(card);

  assert.equal(requests.length, 1, 'the card fetch is the only request');
  assert.match(card.querySelector('.html-artifact-toolbar').innerHTML, new RegExp(MARKER_CLASS));
});

test('a target the server has adds no marking', async () => {
  const href = '/absolute_filepath/tmp/run-17/loss.csv';
  const {context, requests} = loadArtifactsScript({
    respond: statusResponder({[href]: 200}),
  });
  const {root, prose} = makeMessage([anchor(href)]);

  await render(context, root);

  assert.equal(requests.length, 1);
  assert.equal(markersIn(prose).length, 0);
});

test('a status other than 404 adds no marking', async () => {
  const {context} = loadArtifactsScript({
    respond: async () => ({ok: false, status: 403, text: async () => ''}),
  });
  const {root, prose} = makeMessage([anchor('/absolute_filepath/root/secret/notes.txt')]);

  await render(context, root);

  assert.equal(markersIn(prose).length, 0);
});

test('a network error adds no marking', async () => {
  const {context} = loadArtifactsScript({
    respond: async () => {
      throw new TypeError('Failed to fetch');
    },
  });
  const {root, prose} = makeMessage([anchor('/absolute_filepath/tmp/run-17/loss.csv')]);

  await render(context, root);

  assert.equal(markersIn(prose).length, 0);
});

// ---------------------------------------------------------------------------
// Glued-CJK boundary: a file link immediately followed by CJK prose scans to
// the same printable-ASCII boundary the markdown renderer cuts bare URLs at.
// The probe asks for the real path, and no mistaken missing marker lands in
// the middle of the sentence. See chat_url_ascii_boundary.test.js for the
// renderer side of the same boundary.
// ---------------------------------------------------------------------------

test('a text-carried link followed by CJK prose probes the plain path and marks nothing', async () => {
  const abs = '/tmp/run-17/debug_x_v1.html';
  const {context, requests} = loadArtifactsScript({
    respond: statusResponder({['/absolute_filepath' + abs]: 200}),
  });
  const {root, prose} = makeMessage([
    new FakeText('渲染产物在 /absolute_filepath' + abs + '（第 4 节新增）。更多说明。'),
  ]);

  await render(context, root);

  assert.equal(requests.length, 1);
  assert.equal(requests[0].method, 'HEAD');
  assert.match(requests[0].url, /^[\x21-\x7E]*$/, 'the probe URL carries no glued prose');
  assert.equal(new URL(requests[0].url).pathname, '/absolute_filepath' + abs);
  assert.equal(markersIn(prose).length, 0);
  assert.equal(prose.textContent, '渲染产物在 /absolute_filepath' + abs + '（第 4 节新增）。更多说明。',
    'the sentence survives whole, no mid-word marker split');
});

test('a code-carried link followed by CJK prose probes the plain path and marks nothing', async () => {
  const abs = '/tmp/run-17/debug_x_v1.html';
  const {context, requests} = loadArtifactsScript({
    respond: statusResponder({['/absolute_filepath' + abs]: 200}),
  });
  const {root, prose} = makeMessage([
    inlineCode('/absolute_filepath' + abs + '（第 4 节新增）。'),
  ]);

  await render(context, root);

  assert.equal(requests.length, 1);
  assert.equal(requests[0].method, 'HEAD');
  assert.match(requests[0].url, /^[\x21-\x7E]*$/, 'the probe URL carries no glued prose');
  assert.equal(new URL(requests[0].url).pathname, '/absolute_filepath' + abs);
  assert.equal(markersIn(prose).length, 0);
});

// ---------------------------------------------------------------------------
// Cross-origin fidelity
// ---------------------------------------------------------------------------

test('a cross-origin link to this host stays as written and unprobed', async () => {
  const wrongScheme = 'http://charliebot.example/absolute_filepath/tmp/a.txt';
  const wrongPort = 'https://charliebot.example:8080/absolute_filepath/tmp/b.txt';
  const {context, requests} = loadArtifactsScript({respond: statusResponder({})});
  const links = [anchor(wrongScheme), anchor(wrongPort)];
  const {root} = makeMessage(links);

  await render(context, root);

  assert.equal(links[0].getAttribute('href'), wrongScheme);
  assert.equal(links[1].getAttribute('href'), wrongPort);
  assert.deepEqual(requests, []);
});

test('a link to another hostname is left as written and unprobed', async () => {
  const foreign = 'https://other.example/absolute_filepath/tmp/a.txt';
  const {context, requests} = loadArtifactsScript({respond: statusResponder({})});
  const link = anchor(foreign);
  const {root} = makeMessage([link]);

  await render(context, root);

  assert.equal(link.getAttribute('href'), foreign);
  assert.deepEqual(requests, []);
});

// ---------------------------------------------------------------------------
// Probe budget
// ---------------------------------------------------------------------------

test('rendering an HTML artifact link issues no request at all', async () => {
  const {context, requests} = loadArtifactsScript({respond: statusResponder({})});
  const {root, prose} = makeMessage([
    anchor('/absolute_filepath' + ARTIFACT_ABS),
    new FakeText(' and the same file at https://charliebot.example/absolute_filepath' + ARTIFACT_ABS + ' '),
  ]);

  await render(context, root);

  assert.deepEqual(requests, []);
  assert.equal(insertedCards(prose.parentNode).length, 1);
  assert.equal(markersIn(prose).length, 0);
});

test('one HEAD per unique path across every carrier an occurrence used', async () => {
  const abs = '/tmp/run-17/loss.csv';
  const {context, requests} = loadArtifactsScript({respond: statusResponder({})});
  const {root, prose} = makeMessage([
    anchor('/absolute_filepath' + abs),
    new FakeText(' also written as /absolute_filepath' + abs + ' and as '),
    inlineCode('https://charliebot.example/absolute_filepath' + abs),
  ]);

  await render(context, root);

  assert.equal(requests.length, 1, 'three occurrences, one probe');
  assert.equal(requests[0].method, 'HEAD');
  assert.equal(markersIn(prose).length, 3, 'every occurrence carries its own marker');
});

// ---------------------------------------------------------------------------
// Unrecognized-prefix artifact links: the second recognition channel. A
// same-host link the known prefix does not resolve still enters the probe when
// its path carries an /artifacts/ segment, because a mis-composed prefix keeps
// that tail. A 404 marks it like any other missing file. Unshemed local anchors
// are also probed at their literal same-origin URL. Other hosts and ports are
// left as written and unprobed.
// ---------------------------------------------------------------------------

test('an unrecognized-prefix artifact link on this host is probed at its literal URL and marked', async () => {
  // The incident shape: the prefix was composed from memory and the server answers on neither
  // known prefix, but the /artifacts/ tail survives. Same host, so the probe runs, and a 404
  // marks the link where it appears instead of letting it pass as a plain link.
  const href = 'https://charliebot.example/file-server' + SESSION_DIR + '/artifacts/x.html';
  const {context, requests} = loadArtifactsScript({respond: statusResponder({})});
  const link = anchor(href);
  const {root, prose} = makeMessage([link]);

  await render(context, root);

  assert.deepEqual(requests, [{url: href, method: 'HEAD'}]);
  const markers = markersIn(prose);
  assert.equal(markers.length, 1);
  assert.equal(link.nextSibling, markers[0], 'the marker sits at the occurrence');
  assert.equal(link.getAttribute('href'), href, 'the anchor is left clickable');
});

test('unschemed anchors are probed at their literal same-origin URL', async () => {
  const {context, requests} = loadArtifactsScript({respond: statusResponder({
    '/diff': 405,
    '/perfetto': 405,
  })});
  const links = [
    anchor('/diff?repo=charlie-bot'),
    anchor('/perfetto'),
    anchor('/file-server/tmp/notes.md'),
  ];
  const {root, prose} = makeMessage(links);

  await render(context, root);

  assert.deepEqual(requests, [
    {url: 'https://charliebot.example/diff?repo=charlie-bot', method: 'HEAD'},
    {url: 'https://charliebot.example/perfetto', method: 'HEAD'},
    {url: 'https://charliebot.example/file-server/tmp/notes.md', method: 'HEAD'},
  ], 'unschemed anchors receive one same-origin HEAD');
  assert.equal(markersIn(prose).length, 1, 'the missing local path is marked; 405 routes are left unmarked');
});

test('an artifact-shaped link to another hostname is left alone', async () => {
  const foreign = 'https://other.example/file-server' + SESSION_DIR + '/artifacts/x.html';
  const {context, requests} = loadArtifactsScript({respond: statusResponder({})});
  const link = anchor(foreign);
  const {root, prose} = makeMessage([link]);

  await render(context, root);

  assert.deepEqual(requests, [], 'another hostname is another server; no probe');
  assert.equal(markersIn(prose).length, 0);
  assert.equal(link.getAttribute('href'), foreign, 'the link is left exactly as written');
});

test('a bare retired-prefix URL in prose is marked without a request', async () => {
  const {context, requests} = loadArtifactsScript({respond: statusResponder({})});
  const {root, prose} = makeMessage([new FakeText('Retired route: https://charliebot.example/files/')]);

  await render(context, root);

  assert.deepEqual(requests, []);
  assert.equal(markersIn(prose).length, 1);
});

test('a known-prefix link is resolved and probed once, with no second probe from the artifact channel', async () => {
  const href = '/absolute_filepath/tmp/run-18/artifacts/notes.txt';
  const {context, requests} = loadArtifactsScript({respond: statusResponder({})});
  const {root, prose} = makeMessage([anchor(href)]);

  await render(context, root);

  assert.deepEqual(requests, [{url: 'https://charliebot.example' + href, method: 'HEAD'}],
    'channel 1 resolves the prefix; the artifact channel adds no second probe');
  assert.equal(markersIn(prose).length, 1);
});

test('two spellings of one unrecognized-prefix artifact URL share one probe', async () => {
  const path = '/file-server' + SESSION_DIR + '/artifacts/x.html';
  const {context, requests} = loadArtifactsScript({respond: statusResponder({})});
  const links = [anchor('https://charliebot.example' + path), anchor(path)];
  const {root, prose} = makeMessage(links);

  await render(context, root);

  assert.equal(requests.length, 1, 'the channel-2 budget dedupes on the literal URL');
  assert.equal(requests[0].method, 'HEAD');
  assert.equal(markersIn(prose).length, 2, 'each occurrence carries its own marker');
});

test('an unrecognized-prefix artifact URL in prose text is probed and marked at the occurrence', async () => {
  const href = 'https://charliebot.example/file-server' + SESSION_DIR + '/artifacts/x.html';
  const {context, requests} = loadArtifactsScript({respond: statusResponder({})});
  const {root, prose} = makeMessage([new FakeText('the page is at ' + href + ' if you need it.')]);

  await render(context, root);

  assert.deepEqual(requests, [{url: href, method: 'HEAD'}]);
  const markers = markersIn(prose);
  assert.equal(markers.length, 1);
  const before = markers[0].parentNode.childNodes[markers[0].parentNode.childNodes.indexOf(markers[0]) - 1];
  assert.equal(before.nodeType, TEXT_NODE);
  assert.ok(before.nodeValue.endsWith(href), 'the split lands just past the link');
  assert.equal(prose.textContent.indexOf('if you need it.') !== -1, true, 'the rest of the sentence survives');
});

test('an unrecognized-prefix artifact URL in inline code is probed and marked', async () => {
  const href = 'https://charliebot.example/file-server' + SESSION_DIR + '/artifacts/x.html';
  const {context, requests} = loadArtifactsScript({respond: statusResponder({})});
  const code = inlineCode('see ' + href + ' for the page');
  const {root, prose} = makeMessage([code]);

  await render(context, root);

  assert.deepEqual(requests, [{url: href, method: 'HEAD'}]);
  const markers = markersIn(prose);
  assert.equal(markers.length, 1);
  assert.equal(code.nextSibling, markers[0], 'the code carrier takes the marker as a sibling');
});

test('a scheme-full known-prefix run carrying /artifacts/ is collected once and probed once', async () => {
  const href = 'https://charliebot.example/absolute_filepath/tmp/run-18/artifacts/z.csv';
  const {context, requests} = loadArtifactsScript({respond: statusResponder({})});
  const {root, prose} = makeMessage([new FakeText('the numbers are at ' + href + ' if you want them.')]);

  await render(context, root);

  assert.equal(requests.length, 1, 'both patterns claim the run; the span key keeps one occurrence');
  assert.equal(requests[0].method, 'HEAD');
  assert.equal(markersIn(prose).length, 1);
});
