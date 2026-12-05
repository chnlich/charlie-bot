// The first-screen check of an improve-ux side. It opens a session page from a warm profile, the way a returning user
// opens a session, and records what the first screen does from its first paint until the bound that ux.md sets.
//
//   IMPROVE_BROWSER=<pinned Chrome> CHARLIEBOT_ACCESS_KEY=<key> \
//     node dev/improve/ux-first-screen.mjs <base url> <view path> <sender session id> <out file>
//
// The view names the session as `?session=<id>`. The sender session is the one the relayed message comes from.
//
// For each window size of ux-input-profile.mjs, on a fresh profile of its own:
//   1. open the view, so the page's service worker stores a copy of the first screen in the profile;
//   2. relay one message from the sender session into the viewed session through the server's own relay route, and wait
//      for the runs it starts to finish, so the server holds events newer than the copy;
//   3. open the view again on the same profile at the same size, and record the first screen until the bound.
// judge() applies the rule in ux.md's First screen section to each record.
//
// The recorder runs in the page before its first script. It records each change of the chat list (`#messages`), of its
// scroll position and of what it shows, and each change of the completion mark (`#freshness-mark`). It keeps recording
// to the bound, so a change after a quiet window still lands in the timeline.
//
// The output is one JSON file with a record per size. Exit 0: every size settles with no change after its first paint.
// Exit 1: a size is a finding. Exit 2: the check could not run (usage, a page that is not the app, a copy that was not
// stored, a warm open that did not answer from the copy, or a relay that added no event).

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { applyInputProfile, checkInputProfile, WINDOW_SIZES } from './ux-input-profile.mjs';
import { checkAppPage, evaluate, launchChromeOnProfile, pinnedBrowser } from './ux-shot.mjs';

// The settle rule and the bound of ux.md's First screen section. judge() reads them; the recorder runs to BOUND_MS.
const QUIET_MS = 3000;
const BOUND_MS = 30000;

// Waits beyond the bound for the recorder to finish, for a page that paints late.
const RECORD_GRACE_MS = 60000;
const COPY_WAIT_MS = 30000;
const RUN_WAIT_MS = 600000;
const POLL_MS = 250;
const SESSION_MESSAGE_PATH = '/api/internal/session-message';
const RELAY_TEXT = 'ux first-screen check: one newer event for the stored copy';
// The run states that a run in flight holds; a run in any other state has ended.
const IN_FLIGHT = new Set(['queued', 'running']);

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function sizeName({ width, height }) {
  return `${width}x${height}`;
}

function bootstrapPath(sessionId) {
  return `/api/sessions/${encodeURIComponent(sessionId)}/bootstrap`;
}

// Resolves when CHECK() is true. A check that stays false past TIMEOUT_MS fails with MESSAGE.
async function pollUntil(check, timeoutMs, message) {
  const deadline = Date.now() + timeoutMs;
  while (!(await check())) {
    if (Date.now() > deadline) throw new Error(message);
    await sleep(POLL_MS);
  }
}

// The recorder as the page runs it. It names no module binding, since the page evaluates its source alone.
// globalThis.__firstScreen holds the record: `paintMs` (the first contentful paint's time), `events` and `done`, which
// turns true once BOUND_MS has passed since the paint. Times are the page's performance.now() in milliseconds.
function recorder(boundMs) {
  const record = { events: [], paintMs: null, done: false };
  globalThis.__firstScreen = record;
  const at = () => Math.round(performance.now() * 10) / 10;
  const list = () => document.getElementById('messages');
  const mark = () => document.getElementById('freshness-mark');
  let markShown = null;
  let screen = null;

  const noteMark = () => {
    const el = mark();
    const shown = el !== null && !el.classList.contains('hidden')
      && el.getAttribute('data-freshness') === 'not-current';
    if (shown === markShown) return;
    // The page starts with the mark hidden, so a hidden mark that has not shown yet is no change.
    if (markShown === null && !shown) {
      markShown = false;
      return;
    }
    markShown = shown;
    record.events.push({ t: at(), kind: 'mark', shown });
  };

  // The rows that the chat list shows in its viewport, with each row's offset and height in the viewport.
  const noteScreen = () => {
    const el = list();
    if (el === null) return;
    const box = el.getBoundingClientRect();
    const rows = [];
    for (const row of el.children) {
      const rect = row.getBoundingClientRect();
      if (rect.bottom <= box.top || rect.top >= box.bottom) continue;
      const name = row.dataset.eventIndex ?? row.id ?? row.tagName;
      rows.push(`${name}@${Math.round(rect.top - box.top)}+${Math.round(rect.height)}`);
    }
    const signature = `${el.scrollTop}|${el.scrollHeight}|${rows.join(',')}`;
    if (signature === screen) return;
    const initial = screen === null;
    screen = signature;
    record.events.push({
      t: at(),
      kind: 'screen',
      initial,
      scrollTop: el.scrollTop,
      scrollHeight: el.scrollHeight,
      visible: rows.length,
      head: rows.slice(0, 3),
      tail: rows.slice(-3),
    });
  };

  new MutationObserver((batch) => {
    const el = list();
    let added = 0;
    let removed = 0;
    let attributes = 0;
    let text = 0;
    let markTouched = false;
    for (const change of batch) {
      if (el !== null && el.contains(change.target)) {
        added += change.addedNodes.length;
        removed += change.removedNodes.length;
        if (change.type === 'attributes') attributes += 1;
        if (change.type === 'characterData') text += 1;
      }
      const m = mark();
      if (m !== null && m.contains(change.target)) markTouched = true;
    }
    if (added + removed + attributes + text > 0) {
      record.events.push({ t: at(), kind: 'list', added, removed, attributes, text });
    }
    if (markTouched) noteMark();
  }).observe(document, { subtree: true, childList: true, attributes: true, characterData: true });

  new PerformanceObserver((entries) => {
    for (const entry of entries.getEntries()) {
      if (entry.name === 'first-contentful-paint' && record.paintMs === null) {
        record.paintMs = entry.startTime;
        record.events.push({ t: entry.startTime, kind: 'paint' });
      }
    }
  }).observe({ type: 'paint', buffered: true });

  // A timer, not a frame callback, so the sampling runs even when the page draws no frame.
  const tick = () => {
    noteMark();
    noteScreen();
    if (record.paintMs !== null && performance.now() >= record.paintMs + boundMs) {
      record.done = true;
      clearInterval(timer);
    }
  };
  const timer = setInterval(tick, 25);
  tick();
}

// Installs the recorder on the page of `send`, to run before the page's first navigation.
export function installRecorder(send, boundMs) {
  return send('Page.addScriptToEvaluateOnNewDocument', { source: `(${recorder})(${boundMs});` });
}

// Resolves to the record once the recorder reports it done. A page that paints nothing fails after TIMEOUT_MS.
export async function readRecord(send, timeoutMs) {
  await pollUntil(
    () => evaluate(send, 'globalThis.__firstScreen?.done === true'),
    timeoutMs,
    `the page painted no first screen, or its bound did not pass, within ${timeoutMs} ms`,
  );
  return evaluate(send, 'globalThis.__firstScreen');
}

// Whether the page's caches hold an entry for PATHNAME, which is the page's stored copy of that answer.
export function cacheHoldsPath(send, pathname) {
  return evaluate(send, `(async () => {
    for (const name of await caches.keys()) {
      const cache = await caches.open(name);
      for (const request of await cache.keys()) {
        if (new URL(request.url).pathname === ${JSON.stringify(pathname)}) return true;
      }
    }
    return false;
  })()`, true);
}

// Applies the rule of ux.md's First screen section to a record from readRecord. Times in the result are milliseconds
// from the first paint. A change is a list or screen event after the paint; the initial snapshot is no change.
export function judge(record, { quietMs, boundMs }) {
  const paint = record.paintMs;
  if (paint === null) throw new Error('the page painted no first screen');
  const rel = (t) => Math.round((t - paint) * 10) / 10;
  const changes = record.events.filter(
    (event) => !event.initial && (event.kind === 'list' || event.kind === 'screen') && event.t > paint,
  );
  const lastChange = changes.length > 0 ? rel(changes.at(-1).t) : 0;

  let seen = false;
  let shownNow = false;
  let clearedAt = null;
  for (const event of record.events) {
    if (event.kind !== 'mark') continue;
    if (event.shown) seen = true;
    else if (shownNow) clearedAt = rel(event.t);
    shownNow = event.shown;
  }

  // Settled is the first moment both hold: the quiet window has passed and the mark has cleared.
  const settleFrom = Math.max(lastChange + quietMs, clearedAt ?? 0);
  const settledAt = !shownNow && settleFrom <= boundMs ? settleFrom : null;
  const reasons = [];
  if (changes.length > 0) {
    reasons.push(`the first screen changed ${changes.length} times after its first paint, last at ${lastChange} ms`);
  }
  if (changes.length > 0 && !seen) {
    reasons.push('no completion signal shows: the page never marks the screen as not current');
  }
  if (changes.length > 0 && clearedAt !== null && clearedAt < lastChange) {
    reasons.push(`the completion mark cleared at ${clearedAt} ms, before the last change at ${lastChange} ms`);
  }
  if (shownNow) reasons.push('the completion mark still shows at the bound');
  if (settledAt === null && !shownNow) {
    reasons.push(`the screen did not settle: its last change at ${lastChange} ms leaves no ${quietMs} ms quiet window`);
  }
  return {
    paint_ms: paint,
    settled_at_ms: settledAt,
    changes_after_paint: changes.length,
    completion_mark: { seen, shown_at_end: shownNow, cleared_at_ms: clearedAt },
    verdict: reasons.length === 0 ? 'settled' : 'finding',
    reasons,
  };
}

async function getJson(ctx, pathname) {
  const response = await fetch(new URL(pathname, ctx.baseUrl), { headers: { authorization: `Bearer ${ctx.key}` } });
  if (!response.ok) throw new Error(`GET ${pathname} answered ${response.status}`);
  return response.json();
}

async function eventCount(ctx) {
  const boot = await getJson(ctx, bootstrapPath(ctx.sessionId));
  if (!Number.isInteger(boot.event_count)) throw new Error('the session bootstrap names no event_count');
  return boot.event_count;
}

async function runsOf(ctx) {
  const page = await getJson(ctx, `/api/sessions/${encodeURIComponent(ctx.sessionId)}/runs?order=desc&limit=5`);
  return page.items;
}

// Relays one message from the sender session into the viewed session, then waits for the runs the relay starts.
async function relayNewerEvent(ctx) {
  const knownRuns = new Set((await runsOf(ctx)).map((run) => run.id));
  const response = await fetch(new URL(SESSION_MESSAGE_PATH, ctx.baseUrl), {
    method: 'POST',
    headers: {
      authorization: `Bearer ${ctx.key}`,
      'content-type': 'application/json',
      'x-charliebot-caller-session': ctx.senderSession,
    },
    body: JSON.stringify({
      target_session_id: ctx.sessionId,
      content: RELAY_TEXT,
    }),
  });
  if (!response.ok) throw new Error(`the relay answered ${response.status}: ${await response.text()}`);
  await pollUntil(
    async () => (await runsOf(ctx)).every((run) => knownRuns.has(run.id) || !IN_FLIGHT.has(run.state)),
    RUN_WAIT_MS,
    `the run that the relay started did not finish within ${RUN_WAIT_MS} ms`,
  );
}

// Opens the view on a fresh profile at SIZE, so the page's service worker stores its copy of the first screen.
async function storeCopy(ctx, size, profile) {
  const browser = await launchChromeOnProfile(ctx.binary, profile);
  try {
    const page = await browser.openPage({ origin: ctx.origin, key: ctx.key });
    try {
      await applyInputProfile(page.send, size);
      const status = await page.navigate(ctx.url);
      await checkInputProfile(page.send, size);
      await checkAppPage(page.send, ctx.url, status);
      await pollUntil(
        () => cacheHoldsPath(page.send, bootstrapPath(ctx.sessionId)),
        COPY_WAIT_MS,
        'the page stored no copy of its first screen in the profile',
      );
    } finally {
      await page.close();
    }
  } finally {
    await browser.close();
  }
}

// Opens the view on the profile that storeCopy filled, at SIZE, and returns the record of the first screen.
async function openWarm(ctx, size, profile) {
  const browser = await launchChromeOnProfile(ctx.binary, profile);
  try {
    const page = await browser.openPage({ origin: ctx.origin, key: ctx.key });
    try {
      await applyInputProfile(page.send, size);
      await installRecorder(page.send, BOUND_MS);
      const status = await page.navigate(ctx.url);
      await checkInputProfile(page.send, size);
      await checkAppPage(page.send, ctx.url, status);
      return await readRecord(page.send, BOUND_MS + RECORD_GRACE_MS);
    } finally {
      await page.close();
    }
  } finally {
    await browser.close();
  }
}

// Runs the three steps for one size. The profile is a fresh path of this run, removed when the size ends.
async function checkSize(ctx, size) {
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'ux-first-screen-'));
  try {
    await storeCopy(ctx, size, profile);
    const before = await eventCount(ctx);
    await relayNewerEvent(ctx);
    const after = await eventCount(ctx);
    if (after <= before) {
      throw new Error(`the relay left the server at ${after} events, not above the copy's ${before}`);
    }
    const record = await openWarm(ctx, size, profile);
    if (!record.events.some((event) => event.kind === 'mark' && event.shown)) {
      throw new Error('the warm open did not answer from the stored copy: the completion mark never showed');
    }
    return {
      size: sizeName(size),
      events_before_relay: before,
      events_after_relay: after,
      ...judge(record, { quietMs: QUIET_MS, boundMs: BOUND_MS }),
      events: record.events,
    };
  } finally {
    fs.rmSync(profile, { recursive: true, force: true });
  }
}

// The command: runs the check at each window size and writes the timeline file. Returns the exit status.
export async function main(argv) {
  const [baseUrl, view, senderSession, outFile, ...rest] = argv;
  if (!baseUrl || !view || !senderSession || !outFile || rest.length > 0) {
    console.error('usage: ux-first-screen.mjs <base url> <view path> <sender session id> <out file>');
    return 2;
  }
  try {
    const key = process.env.CHARLIEBOT_ACCESS_KEY;
    if (!key) throw new Error('CHARLIEBOT_ACCESS_KEY is not set');
    const sessionId = new URL(view, baseUrl).searchParams.get('session');
    if (!sessionId) throw new Error('the view path names no session; it needs ?session=<id>');
    const ctx = {
      binary: pinnedBrowser(),
      baseUrl,
      origin: new URL(baseUrl).origin,
      key,
      url: `${baseUrl}${view}`,
      sessionId,
      senderSession,
    };
    const sizes = [];
    for (const size of WINDOW_SIZES) sizes.push(await checkSize(ctx, size));
    fs.mkdirSync(path.dirname(outFile), { recursive: true });
    fs.writeFileSync(outFile, `${JSON.stringify({ view, quiet_ms: QUIET_MS, bound_ms: BOUND_MS, sizes }, null, 2)}\n`);
    for (const result of sizes) {
      const detail = result.reasons.length > 0 ? `: ${result.reasons.join('; ')}` : '';
      console.log(`ux-first-screen: ${view} at ${result.size} is ${result.verdict}${detail}`);
    }
    console.log(`ux-first-screen: wrote ${outFile}`);
    return sizes.some((result) => result.verdict === 'finding') ? 1 : 0;
  } catch (error) {
    console.error(`ux-first-screen: ${view}: ${error.message}`);
    return 2;
  }
}

if (process.argv[1] && fileURLToPath(import.meta.url) === path.resolve(process.argv[1])) {
  process.exitCode = await main(process.argv.slice(2));
}
