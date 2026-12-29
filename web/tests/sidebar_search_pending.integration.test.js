// ---------------------------------------------------------------------------
// Sidebar search state (filters.js handleSidebarSearch): the list stops
// showing the previous query's rows as soon as the text changes. A response for
// a superseded query never repaints the list. Harness:
// session_context_stub's sidebar context, whose inline timers fire the
// debounce inside the call, so each search's fetch starts synchronously and
// the test controls the response order.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const { buildSidebarIndicatorContext, makeSessionMeta } = require('./session_context_stub');

const flush = () => new Promise((resolve) => setImmediate(resolve));

// A fetch whose responses the test resolves, one per search in call order. Its signal aborts the request as fetch
// does: the request rejects with an AbortError.
function deferredFetches(context) {
  const pending = [];
  context.fetch = (url, options) => new Promise((resolve, reject) => {
    const signal = options?.signal;
    pending.push({url, signal, cache: options?.cache, resolve, reject});
    signal?.addEventListener('abort', () => reject(new DOMException('aborted', 'AbortError')));
  });
  return pending;
}

// The response of a search request: its body, and the title state header a title phase names.
function searchResponse(rows, titleState = null) {
  const headers = {get: (name) => (name === 'x-search-title-state' ? titleState : null)};
  return {ok: true, headers, json: async () => rows};
}

// Answers the request at `index` with `rows`, then lets the request that the answer starts reach the wire. A title
// phase names `titleState` in its header, as the server does.
async function answer(pending, index, rows, titleState = `state-${index}`) {
  const isTitlePhase = /[?&]phase=titles(&|$)/.test(pending[index].url);
  pending[index].resolve(searchResponse(rows, isTitlePhase ? titleState : null));
  await flush();
}

const rowIds = (html) => [...html.matchAll(/id="session-([^"]+)"/g)].map((match) => match[1]);

test('the first keystroke replaces the previous rows before any response', () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  context.renderSessionList([makeSessionMeta('old')], 'all');

  context.handleSidebarSearch('new');

  assert.equal(pending.length, 1, 'the search request starts while the pending note shows');
  assert.ok(nav.innerHTML.length > 0, 'the list carries a note instead of staying blank');
  assert.deepEqual(rowIds(nav.innerHTML), [], 'no row of the previous query stays under the new text');
});

// The search debounce reads Date.now, and the debounce timers. This moves the clock on the context's own Date (the
// sandbox object does not expose it); a timer is recorded with its delay and fires only when the test runs it.
function holdSearchTimers(context) {
  const clock = {now: 1000};
  const timers = [];
  vm.runInContext('Date', context).now = () => clock.now;
  context.setTimeout = (fn, ms) => { timers.push({fn, ms}); return timers.length; };
  return {clock, timers};
}

test('a keystroke after an idle window sends its title request at once', () => {
  const {context} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  const {timers} = holdSearchTimers(context);

  context.handleSidebarSearch('sidebar');

  assert.equal(pending.length, 1, 'the request leaves in the call, before any debounce window');
  assert.equal(timers.filter((timer) => timer.ms === 300).length, 0, 'no debounce timer holds the first keystroke');
});

test('a keystroke inside the debounce window waits for the window to close', () => {
  const {context} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  const {clock, timers} = holdSearchTimers(context);

  context.handleSidebarSearch('sid');
  clock.now = 1100;
  context.handleSidebarSearch('sidebar');

  assert.equal(pending.length, 1, 'the keystroke inside the window sends nothing yet');
  const debounce = timers.filter((timer) => timer.ms === 300);
  assert.equal(debounce.length, 1, 'the keystroke arms one 300 ms debounce');
  debounce[0].fn();
  assert.equal(pending.length, 2, 'the window closing sends the newest text');
  assert.ok(pending[1].url.includes('q=sidebar'), 'the request names the newest text');
});

test('a first keystroke sends its title request before the list tears down', async () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  const {clock} = holdSearchTimers(context);
  context.handleSidebarSearch('old');
  await answer(pending, 0, [makeSessionMeta('old')]);
  await answer(pending, 1, [makeSessionMeta('old')]);
  assert.deepEqual(rowIds(nav.innerHTML), ['old'], 'the previous query shows its rows');

  // The teardown of those rows runs after the request leaves, so the server answer overlaps it.
  const listAtRequest = [];
  const sendRequest = context.fetch;
  context.fetch = (url, options) => {
    listAtRequest.push(rowIds(nav.innerHTML));
    return sendRequest(url, options);
  };
  clock.now += 1000;
  context.handleSidebarSearch('sidebar');
  assert.deepEqual(listAtRequest, [['old']], 'the request leaves while the previous rows are still on screen');
  assert.deepEqual(rowIds(nav.innerHTML), [], 'the note replaces the rows once the request is on its way');
});

test('a superseded query response does not replace the newer query rows', async () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);

  context.handleSidebarSearch('old');
  context.handleSidebarSearch('new');
  assert.equal(pending.length, 2);

  await answer(pending, 1, [makeSessionMeta('new')]);
  assert.deepEqual(rowIds(nav.innerHTML), ['new']);

  await answer(pending, 0, [makeSessionMeta('old')]);
  assert.deepEqual(rowIds(nav.innerHTML), ['new'], 'the older response arrived late and is ignored');
});

test('a newer query aborts the older query requests still in flight', async () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);

  context.handleSidebarSearch('old');
  context.handleSidebarSearch('new');
  assert.equal(pending[0].signal.aborted, true, 'the older title request is aborted');
  assert.equal(pending[1].signal.aborted, false, 'the newer title request stays live');

  await answer(pending, 1, [makeSessionMeta('new')]);
  assert.equal(pending.length, 3, 'the newer query starts its full answer');
  context.handleSidebarSearch('newer');
  assert.equal(pending[2].signal.aborted, true, 'the superseded full answer is aborted');
  assert.equal(pending[3].signal.aborted, false, 'the newest title request stays live');
  assert.deepEqual(rowIds(nav.innerHTML), [], 'the newer text shows its note, not the superseded rows');
});

test('clearing the box ends the old search, and typing again starts a new one', async () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  const searches = () => pending.filter((request) => request.url.startsWith('/api/sessions/search'));

  context.handleSidebarSearch('old');
  context.handleSidebarSearch('');
  assert.equal(searches()[0].signal.aborted, true, 'the clear aborts the search on the wire');
  context.handleSidebarSearch('new');
  assert.equal(searches().length, 2);
  assert.equal(searches()[1].signal.aborted, false, 'the retyped search stays live');

  await answer(pending, pending.indexOf(searches()[1]), [makeSessionMeta('new')]);
  await answer(pending, 0, [makeSessionMeta('old')]);
  assert.deepEqual(rowIds(nav.innerHTML), ['new'], 'the cleared search paints nothing');
});

test('a failed search leaves a note rather than the previous rows', async () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  context.renderSessionList([makeSessionMeta('old')], 'all');

  context.handleSidebarSearch('new');
  pending[0].reject(new Error('unreachable'));
  await flush();

  assert.deepEqual(rowIds(nav.innerHTML), []);
  assert.ok(nav.innerHTML.length > 0, 'the failure shows in place of the list');
});

test('a refresh of the shown query keeps its rows and asks for the full answer alone', async () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);

  context.handleSidebarSearch('same');
  await answer(pending, 0, [makeSessionMeta('same')]);
  await answer(pending, 1, [makeSessionMeta('same')]);
  assert.deepEqual(rowIds(nav.innerHTML), ['same']);

  // The WebSocket handlers refetch the open query; that refresh keeps the rows.
  context.handleSidebarSearch('same');
  assert.deepEqual(rowIds(nav.innerHTML), ['same'], 'a same-query refresh does not blank the list');
  assert.equal(pending.length, 3, 'the refresh sends one request');
  assert.doesNotMatch(pending[2].url, /phase=/, 'the refresh asks for the full answer, not the title phase');
  await answer(pending, 2, [makeSessionMeta('same')]);
  assert.deepEqual(rowIds(nav.innerHTML), ['same']);
});

test('a workspace badge repaint does not replace the pending note', () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  deferredFetches(context);
  context.renderSessionList([makeSessionMeta('old')], 'all');

  context.handleSidebarSearch('new');
  context.paintWorkspaceBadges('<span id="badge"></span>');

  assert.doesNotMatch(nav.innerHTML, /id="badge"/);
  assert.deepEqual(rowIds(nav.innerHTML), [], 'the badge repaint leaves the search note in place');
});

// A full answer holds only the newest matches, so the list says so. The notice stands above the first row: a
// reader who scans the rows first has concluded that the match they want is not there.
test('a full search answer states its cap above the first row', () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const rows = Array.from({length: 200}, (_, index) => makeSessionMeta('s' + index));

  context.renderSessionList(rows, 'search');

  const notice = nav.innerHTML.indexOf('newest 200 matches');
  const firstRow = nav.innerHTML.indexOf('id="session-s0"');
  assert.ok(notice >= 0, 'a full answer carries the cap notice');
  assert.ok(firstRow >= 0, 'the rows follow the notice');
  assert.ok(notice < firstRow, 'the notice stands above the rows, where the reader starts');
});

test('a short search answer carries no cap notice', () => {
  const {context, nav} = buildSidebarIndicatorContext([]);

  context.renderSessionList(Array.from({length: 199}, (_, index) => makeSessionMeta('s' + index)), 'search');

  assert.deepEqual(rowIds(nav.innerHTML).length, 199);
  assert.doesNotMatch(nav.innerHTML, /newest 200 matches/);
});

// ---------------------------------------------------------------------------
// Title matches first. A fresh query asks for its title matches alone, paints them, and then asks for the full answer,
// which carries the title matches again followed by the message-text matches. The loading line stands under the title
// matches until the full answer paints.
// ---------------------------------------------------------------------------

test('a fresh query paints its title matches before the full answer is requested', async () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);

  context.handleSidebarSearch('report');
  assert.equal(pending.length, 1);
  assert.match(pending[0].url, /[?&]q=report(&|$)/);
  assert.match(pending[0].url, /[?&]phase=titles(&|$)/, 'the first request asks for the title phase');

  await answer(pending, 0, [makeSessionMeta('t1'), makeSessionMeta('t2')]);

  assert.equal(pending.length, 2, 'the full answer follows the title matches');
  assert.doesNotMatch(pending[1].url, /phase=/, 'the full answer carries no phase');
  assert.deepEqual(rowIds(nav.innerHTML), ['t1', 't2'], 'the title matches are on screen while the full answer loads');
  assert.match(nav.innerHTML, /Searching message text/, 'the loading line stands under the title matches');
  assert.doesNotMatch(nav.innerHTML, /Searching…/, 'the bare searching note is gone once the title matches arrive');
});

test('the full answer appends its message-text matches below the title matches without repeating them', async () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  context.handleSidebarSearch('report');
  await answer(pending, 0, [makeSessionMeta('t1'), makeSessionMeta('t2')]);

  // The full answer lists the title matches first, then the message-text match.
  await answer(pending, 1, [makeSessionMeta('t1'), makeSessionMeta('t2'), makeSessionMeta('b1')]);

  assert.deepEqual(rowIds(nav.innerHTML), ['t1', 't2', 'b1'], 'the title rows keep their place and the body match appends');
  assert.doesNotMatch(nav.innerHTML, /Searching message text/, 'the loading line clears');
});

test('an equal full answer clears the loading line the title matches left', async () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  context.handleSidebarSearch('debug');
  await answer(pending, 0, [makeSessionMeta('a')]);
  assert.match(nav.innerHTML, /Searching message text/, 'the loading line stands under the title match');

  await answer(pending, 1, [makeSessionMeta('a')]);
  assert.doesNotMatch(nav.innerHTML, /Searching message text/, 'the full answer repeats the title match and clears the line');
  assert.deepEqual(rowIds(nav.innerHTML), ['a']);
});

test('a message-text answer for a superseded query paints nothing', async () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  context.handleSidebarSearch('report');
  await answer(pending, 0, [makeSessionMeta('t1')]);

  context.handleSidebarSearch('invoice');
  await answer(pending, 2, [makeSessionMeta('i1')]);

  // The late full answer for the first query arrives after the newer query's title matches.
  await answer(pending, 1, [makeSessionMeta('t1'), makeSessionMeta('b1')]);

  assert.deepEqual(rowIds(nav.innerHTML), ['i1'], 'the newer query keeps its rows');
  assert.equal(context.sidebarSearchCounters.discard, 1, 'the late answer is counted as discarded');
});

test('a failed message-text search keeps the title matches under its failure line', async () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  context.handleSidebarSearch('report');
  await answer(pending, 0, [makeSessionMeta('t1')]);

  pending[1].reject(new Error('injected failure'));
  await flush();

  assert.deepEqual(rowIds(nav.innerHTML), ['t1'], 'the title matches stay on screen');
  assert.match(nav.innerHTML, /Message search failed; try again\./);
  assert.doesNotMatch(nav.innerHTML, /Searching message text/);
});

// ---------------------------------------------------------------------------
// Broadcast refreshes of an open search (handleSidebarSearch with fromBroadcast). A broadcast while a request is in
// flight only marks the rows due and keeps the generation, so its answer is never discarded. The request's end sends
// one request for the newest text, and a broadcast during that request marks one more. The full answer that follows
// the title matches reads the state at its start, so a broadcast during the title request is served by it.
// window.sidebarSearchCounters counts the requests, the discarded responses and the list paints.
// ---------------------------------------------------------------------------

const counters = (context) => ({...context.sidebarSearchCounters});

test('broadcasts during the full answer discard nothing and send one trailing request', async () => {
  const {context} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  context.handleSidebarSearch('debug');
  await answer(pending, 0, [makeSessionMeta('a')]);
  assert.equal(pending.length, 2, 'the full answer follows the title matches');
  const start = counters(context);

  context.handleSidebarSearch('debug', true);
  context.handleSidebarSearch('debug', true);
  context.handleSidebarSearch('debug', true);
  assert.equal(pending.length, 2, 'no request goes out while the full answer is in flight');

  await answer(pending, 1, [makeSessionMeta('a')]);
  assert.equal(pending.length, 3, 'the end of the in-flight request sends one trailing request');
  assert.equal(context.sidebarSearchCounters.discard, start.discard, 'no broadcast discards a response');
  assert.equal(context.sidebarSearchCounters.fetch - start.fetch, 1, 'three broadcasts cost one request');

  await answer(pending, 2, [makeSessionMeta('a')]);
  assert.equal(pending.length, 3, 'the trailing answer consumes the pending refresh instead of sending another');
});

test('a broadcast during the title request sends a trailing request without the title state', async () => {
  const {context} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  context.handleSidebarSearch('debug');
  context.handleSidebarSearch('debug', true);
  assert.equal(pending.length, 1, 'no request goes out while the title request is in flight');

  await answer(pending, 0, [makeSessionMeta('a')]);
  assert.equal(pending.length, 2, 'the full answer that follows the title matches goes out');
  assert.match(pending[1].url, /[?&]title_state=/, 'the full answer keeps the title rows at the title phase state');

  await answer(pending, 1, [makeSessionMeta('a')]);
  assert.equal(pending.length, 3, 'the broadcast left a refresh due, and it goes out after the full answer');
  assert.doesNotMatch(pending[2].url, /title_state=/, 'the refresh takes the state the broadcast reports');
});

test('a burst of broadcasts across a trailing window adds at most one request each', async () => {
  const {context} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  context.handleSidebarSearch('debug');
  const start = counters(context);

  // Each round, a broadcast lands while the newest request is in flight, and then that request answers.
  const broadcasts = 6;
  for (let round = 0; round < broadcasts; round += 1) {
    context.handleSidebarSearch('debug', true);
    pending[pending.length - 1].resolve(searchResponse([makeSessionMeta('a')]));
    await flush();
  }

  assert.equal(pending.length, broadcasts + 1, 'each broadcast adds one trailing request to the wire');
  assert.ok(context.sidebarSearchCounters.fetch - start.fetch <= broadcasts + 1,
      'the fetch increment stays within the broadcast count plus one');
  assert.equal(context.sidebarSearchCounters.discard, start.discard, 'no burst response is discarded');
});

test('the list converges on the server answer after the last broadcast', async () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  context.handleSidebarSearch('debug');
  await answer(pending, 0, [makeSessionMeta('old')]);

  // A broadcast lands while the full answer is in flight, so that answer predates it.
  context.handleSidebarSearch('debug', true);
  await answer(pending, 1, [makeSessionMeta('old')]);

  // The trailing request reads the state the broadcast reports.
  await answer(pending, 2, [makeSessionMeta('old'), makeSessionMeta('new')]);

  assert.deepEqual(rowIds(nav.innerHTML), ['old', 'new']);
});

test('an identical answer paints nothing', async () => {
  const {context} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  context.handleSidebarSearch('debug');
  await answer(pending, 0, [makeSessionMeta('a')]);
  await answer(pending, 1, [makeSessionMeta('a')]);
  const painted = counters(context).render;

  context.handleSidebarSearch('debug', true);
  await answer(pending, 2, [makeSessionMeta('a')]);

  assert.equal(context.sidebarSearchCounters.render, painted, 'the same rows do not repaint the list');
});

test('a broadcast during the trailing request sends one more request', async () => {
  const {context} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  context.handleSidebarSearch('debug');
  await answer(pending, 0, [makeSessionMeta('a')]);
  context.handleSidebarSearch('debug', true);
  await answer(pending, 1, [makeSessionMeta('a')]);
  assert.equal(pending.length, 3, 'the broadcast during the full answer sends the trailing request');

  context.handleSidebarSearch('debug', true);
  assert.equal(pending.length, 3, 'the broadcast marks the trailing request due');
  await answer(pending, 2, [makeSessionMeta('a'), makeSessionMeta('b')]);

  assert.equal(pending.length, 4, 'the trailing request\'s end sends the one that is due');
});

test('a rejected search releases the in-flight state and sends the pending request', async () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  context.handleSidebarSearch('debug');
  context.handleSidebarSearch('debug', true);

  pending[0].reject(new Error('injected failure'));
  await flush();
  assert.equal(pending.length, 2, 'the failure releases the title request and the due one goes out');

  await answer(pending, 1, [makeSessionMeta('a')]);
  await answer(pending, 2, [makeSessionMeta('a')]);
  assert.deepEqual(rowIds(nav.innerHTML), ['a']);
  assert.equal(context.sidebarSearchCounters.discard, 0, 'the failed request was the current one, not superseded');
});

test('a search row whose session stores a waiting item shows the orange marker', async () => {
  const {context, nav} = buildSidebarIndicatorContext(['w']);
  const pending = deferredFetches(context);
  context.handleSidebarSearch('debug');
  await answer(pending, 0, [makeSessionMeta('w', {has_waiting_items: true})]);

  const markerClass = nav.innerHTML.match(/<[a-z]+ id="waiting-marker-w"[^>]*class="([^"]*)"/);
  assert.ok(markerClass, 'the search row paints its waiting marker');
  assert.equal(/\bhidden\b/.test(markerClass[1]), false, 'the marker is shown on the row that stores a waiting item');
});

// A row's markup from its id to its closing tag, so a repaint that moves a mark or a title shows as a change. A
// spinner's animation-delay is the wall clock's phase at its paint (status.js), so it is not part of the mark.
function rowMarkup(html, id) {
  const start = html.indexOf('id="session-' + id + '"');
  assert.notEqual(start, -1, `row ${id} is on screen`);
  const end = html.indexOf('</a>', start);
  assert.notEqual(end, -1, `row ${id} closes`);
  return html.slice(start, end).replace(/animation-delay:-[\d.]+s/g, 'animation-delay:-0s');
}

test('a title row keeps its marks and title position when the full answer replaces it', async () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  context.handleSidebarSearch('power-savings');
  await answer(pending, 0, [makeSessionMeta('w', {has_waiting_items: true}), makeSessionMeta('p')], 'title-state-a');
  const titleWaiting = rowMarkup(nav.innerHTML, 'w');
  const titlePlain = rowMarkup(nav.innerHTML, 'p');
  assert.equal(pending[0].cache, 'no-store', 'the title request bypasses the HTTP cache, so no 304 keeps its state');

  const full = [makeSessionMeta('w', {has_waiting_items: true}), makeSessionMeta('p'), makeSessionMeta('b')];
  await answer(pending, 1, full);
  assert.match(pending[1].url, /[?&]title_state=title-state-a(&|$)/, 'the full answer names the title state');
  assert.equal(rowMarkup(nav.innerHTML, 'w'), titleWaiting, 'the waiting row paints the same marks and title position');
  assert.equal(rowMarkup(nav.innerHTML, 'p'), titlePlain, 'the plain row paints the same marks and title position');
});

// The server refuses a full answer whose title state it no longer holds with 422. The client then runs the full search
// once without the token, so the rows still paint and the list shows no failure.
function refuseSearch(pending, index, status, detail) {
  pending[index].resolve({ok: false, status, headers: {get: () => null}, json: async () => ({detail})});
}

test('a full answer whose title state the server dropped runs once without the token', async () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const pending = deferredFetches(context);
  context.handleSidebarSearch('power-savings');
  await answer(pending, 0, [makeSessionMeta('w', {has_waiting_items: true})], 'title-state-a');

  refuseSearch(pending, 1, 422, 'unknown title state 7');
  await flush();
  assert.equal(pending.length, 3, 'the refused full answer is followed by one full search');
  assert.match(pending[1].url, /[?&]title_state=title-state-a(&|$)/, 'the refused answer named the title state');
  assert.doesNotMatch(pending[2].url, /title_state=/, 'the retry names no title state');
  assert.match(pending[2].url, /[?&]q=power-savings(&|$)/, 'the retry asks for the same query');

  await answer(pending, 2, [makeSessionMeta('w', {has_waiting_items: true}), makeSessionMeta('b')]);
  assert.doesNotMatch(nav.innerHTML, /Message search failed/, 'the list shows no failure');
  assert.deepEqual(rowIds(nav.innerHTML), ['w', 'b'], 'the retry paints its rows');
});

// ---------------------------------------------------------------------------
// The search box and the list paints that disagree with it. The page's input holds the text the list reads, so the
// harness gives the box a value of its own.
// ---------------------------------------------------------------------------
function withSearchBox(context) {
  const box = {value: ''};
  const lookup = context.document.getElementById;
  context.document.getElementById = (id) => (id === 'sidebar-search' ? box : lookup(id));
  return box;
}

// A Workspace listing whose fetch ignores its signal, so the search start cannot abort it: its answer arrives after
// the search began, and it must paint nothing over the search rows.
test('a late Workspace listing never paints over the search results', async () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const box = withSearchBox(context);
  const pending = deferredFetches(context);

  context.switchSidebarFilter('all');
  box.value = 'needle';
  context.handleSidebarSearch('needle');
  await answer(pending, 1, [makeSessionMeta('needle')]);
  pending[0].resolve({json: async () => [makeSessionMeta('workspace')]});
  await flush();

  assert.deepEqual(rowIds(nav.innerHTML), ['needle'], 'the late Workspace listing leaves the search rows in place');
});

test('a list paint that disagrees with the search box counts as stale', () => {
  const {context} = buildSidebarIndicatorContext([]);
  const box = withSearchBox(context);
  context.renderSessionList([makeSessionMeta('w')], 'all');
  assert.equal(context.sidebarSearchCounters.stale_paints, 0);

  box.value = 'x';
  context.renderSessionList([makeSessionMeta('w')], 'all');
  assert.equal(context.sidebarSearchCounters.stale_paints, 1, 'a Workspace paint into a non-empty box');

  box.value = '';
  context.renderSessionList([makeSessionMeta('s')], 'search');
  assert.equal(context.sidebarSearchCounters.stale_paints, 2, 'a search paint into an empty box');
});

// The timers the search list paints its later rows with wait in this queue, so a test runs them in order.
function queueTimers(context) {
  const queued = [];
  context.setTimeout = (fn) => {
    queued.push(fn);
    return queued.length;
  };
  return queued;
}

function runQueuedTimers(queued) {
  while (queued.length) queued.shift()();
}

test('a newer list paint drops the rows an earlier search has not appended yet', () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const queued = queueTimers(context);
  const older = Array.from({length: 40}, (_, i) => makeSessionMeta(`older-${i}`));

  context.renderSessionList(older, 'search');
  context.renderSessionList([makeSessionMeta('newer')], 'search');
  runQueuedTimers(queued);

  assert.deepEqual(rowIds(nav.innerHTML), ['newer'], 'no row of the superseded list appends under the newer one');
});

test('a search note drops the rows an earlier search has not appended yet', () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  const queued = queueTimers(context);
  const older = Array.from({length: 40}, (_, i) => makeSessionMeta(`older-${i}`));

  context.renderSessionList(older, 'search');
  context.renderSearchNote('Searching…');
  runQueuedTimers(queued);

  assert.deepEqual(rowIds(nav.innerHTML), [], 'no row of the superseded search appends under the new note');
});

test('a search note clears the list with replaceChildren while the previous rows are still listed', () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  context.renderSessionList([makeSessionMeta('old')], 'search');
  assert.deepEqual(rowIds(nav.innerHTML), ['old'], 'the previous query shows its rows');

  const listAtClear = [];
  const clearChildren = nav.replaceChildren;
  nav.replaceChildren = (...nodes) => {
    listAtClear.push(rowIds(nav.innerHTML));
    return clearChildren.apply(nav, nodes);
  };
  context.renderSearchNote('Searching…');

  assert.deepEqual(listAtClear, [['old']], 'the list is cleared once, with the previous rows still listed');
  assert.deepEqual(rowIds(nav.innerHTML), [], 'the note replaces the rows');
  assert.match(nav.innerHTML, /Searching…/, 'the note is the only content of the list');
});

test('an archived view that resets the list drops the rows an earlier search has not appended yet', () => {
  const {context, nav} = buildSidebarIndicatorContext([]);
  deferredFetches(context);
  const queued = queueTimers(context);
  const older = Array.from({length: 40}, (_, i) => makeSessionMeta(`older-${i}`));

  context.renderSessionList(older, 'search');
  context.Sidebar.loadArchivedView();
  runQueuedTimers(queued);

  assert.deepEqual(rowIds(nav.innerHTML), [], 'no row of the superseded search appends under the archived view');
});
