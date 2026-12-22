// The scenarios of the README. Each repetition starts from a fresh browser profile behind a fresh proxy, so
// the page's own cache and state never carry from one repetition to the next. A repetition returns the raw numbers of
// its scenario; report.mjs turns them into the medians, the targets and the verdicts.
//
// Scenarios 1 to 3 share one repetition: the background load runs, the proxy counts its bytes for one window, and then
// one switch and one send happen in that same background. Scenarios 4, 5 and 6 each have their own repetition.

import crypto from 'node:crypto';
import fs from 'node:fs';

import { launchBrowser, chromeBinary } from './chrome.mjs';
import { startTaskTreeDriver, startTriggerChurn, startTurnChurn } from './api.mjs';
import { backgroundRows } from './background-rows.mjs';
import { assertNoCredentialTexts, frameRouteSummaryOf, frameTextRecords, windowBytes } from './byte-records.mjs';
import { ShapingProxy } from './proxy.mjs';
import { LINK, OTHER_VIEWS, TASK_TREE_LOAD } from './profile.mjs';
import { percentile } from './report.mjs';
import { PAGE_REPORT_BINDING, Tabs, pollFor, sleep, waitFor } from './tabs.mjs';
import { displayedNoticeBytes } from './turn-end-notice.mjs';
import { withoutServerManager } from './view-home.mjs';
import { workerRecordFields, workerWarmInit } from './worker-records.mjs';

// Bytes per millisecond of the link: 12.5 KB/s.
const BYTES_PER_MS = LINK.bytesPerSecond / 1000;
// The one-way share of the round trip that a request's first byte always pays, plus the server's answer time.
const ROUND_TRIP_MS = LINK.roundTripMs;
const SETTLE_TIMEOUT_MS = 300000;
const WARM_UP_MS = 10000;
const SHOW_TIMEOUT_MS = 180000;
// The window after the first screen renders in which the switch's own requests still start: the
// idle-callback loads (usage, explain status) fire within ~1.5 s of it, and the status poll it
// triggers starts with it.
const SWITCH_SETTLE_MS = 5000;
// The wait for the next task_tree_changed frame and for the list refresh it starts; a frame comes every
// windowMs / changesPerWindow while the background runs.
const REFRESH_WAIT_TIMEOUT_MS = 60000;
const BOOTSTRAP_START_TIMEOUT_MS = 10000;
// The wait for the fresh marker turn a background repetition sends to its switch target.
const MARKER_TURN_TIMEOUT_MS = 120000;
// How long the click to echo can take on a clear link. A link hold inside that window would be measured in place of the
// page's own time, so the click waits it out first.
const SEND_LINK_WINDOW_MS = 1000;

export function floorMs(bytes) {
  return ROUND_TRIP_MS + bytes / BYTES_PER_MS;
}

function randomTag() {
  return crypto.randomBytes(6).toString('hex');
}

// A run of the newest reply the trimmed bootstrap serves, for a switch to wait for. The trim is the switch's first
// screen, so a run of the served text is inside that screen on every repetition however much the session has grown. The
// stub prints a different reply piece each turn, so the run names this repetition's turn; a run already on the page
// cannot time the switch, so the first run absent from the chat's text wins. The run holds plain characters only, which
// markdown renders as they stand.
async function firstScreenMarker(tab, messages) {
  const onScreen = await tab.evaluate("document.getElementById('messages')?.textContent || ''");
  for (const message of [...messages].reverse()) {
    if (message.role !== 'assistant') {
      continue;
    }
    for (const line of String(message.content ?? '').split('\n')) {
      for (const match of line.matchAll(/[A-Za-z][A-Za-z0-9 ,.'()-]{59,}/g)) {
        const run = match[0].slice(0, 80).trimEnd();
        if (!onScreen.includes(run)) {
          return run;
        }
      }
    }
  }
  throw new Error(`the switch target's trimmed bootstrap (${messages.length} messages) carries no unseen reply text`);
}

// Runs `body`, then `cleanup`, on every path. When the body fails and the cleanup fails too, the body's error is the one
// thrown, with the cleanup's error named in its message, so the first failure is the one reported.
async function withCleanup(body, cleanup) {
  let value;
  try {
    value = await body();
  } catch (caught) {
    try {
      await cleanup();
    } catch (cleanupError) {
      caught.message = `${caught.message}; the cleanup failed too: ${cleanupError.message}`;
    }
    throw caught;
  }
  await cleanup();
  return value;
}

// Opens a link's tabs on `browser`, the step withLink runs once Chrome is up. The first tab is the one the scenario
// shows: it takes `initScript`, which runs in each of its documents before the page's own scripts, and, when
// `reportBinding` is true, the page report binding. The others open in the background, so showing the first needs no
// visibility change to reach them. `enableWorkerTransferRecord` turns the worker switch on for these tabs: `Tabs.open`
// then sends `ServiceWorker.enable` once, on the first tab's page session. Only scenario 1's link turns it on.
export async function openLinkTabs(
  browser, ctx, tabNames, initScript, { reportBinding = false, enableWorkerTransferRecord = false } = {},
) {
  const tabs = new Tabs({
    browser,
    assets: ctx.assets,
    accessKey: ctx.api.accessKey,
    origin: ctx.origin,
    cdn: 'local',
    enableWorkerTransferRecord,
  });
  const opened = [];
  for (const [index, name] of tabNames.entries()) {
    opened.push(await tabs.open(name, index === 0 ? initScript : null, { background: index > 0 }));
  }
  if (reportBinding) {
    await opened[0].page.send('Runtime.addBinding', { name: PAGE_REPORT_BINDING });
  }
  return { tabs, opened };
}

// The Chrome that withLink starts unless its caller passes another launcher through `launch`.
function launchChrome(options) {
  return launchBrowser({ binary: chromeBinary(), ...options });
}

// One repetition's browser, proxy and tabs, torn down on every path. `initScript`, when given, runs in each document of
// the first tab before the page's own scripts. One fresh browser profile behind one fresh proxy, with the tabs
// `tabNames` names. `netLogPath`, when given, is the file Chrome writes its network log to. `reportBinding`, when true,
// adds the page report binding to the first tab, so its init script can report through it. `launch` starts the browser
// (the tests pass a fake). `enableWorkerTransferRecord` is openLinkTabs' switch. Exported for the For-you scenario's
// first-open cells, which need a fresh profile that has opened no page yet.
export async function withLink(
  ctx, label, tabNames, body, initScript = null,
  { netLogPath = null, reportBinding = false, enableWorkerTransferRecord = false, launch = launchChrome } = {},
) {
  const proxy = new ShapingProxy({ target: { host: '127.0.0.1', port: ctx.frontPort } });
  const proxyPort = await proxy.start();
  const profile = `${ctx.runDir}/profile-${label}-${randomTag()}`;
  // The proxy's listening socket keeps the process alive, so the proxy stops on every path, a failed launch included.
  return withCleanup(async () => {
    const browser = await launch({
      proxyPort,
      userDataDir: profile,
      logPath: `${ctx.runDir}/chrome.log`,
      trustedSpki: ctx.trustedSpki,
      netLogPath,
    });
    ctx.chromeVersion = browser.version;
    try {
      const { tabs, opened } = await openLinkTabs(browser, ctx, tabNames, initScript, {
        reportBinding, enableWorkerTransferRecord,
      });
      return await body({ proxy, tabs, tab: opened[0], hidden: opened.slice(1) });
    } finally {
      // Chrome closes its network log on a shutdown it runs itself. The SIGTERM that close() sends left the log cut
      // short (the network log test in scenarios.test.mjs parses it back), so a browser that keeps a log shuts down
      // through the DevTools Browser.close.
      if (netLogPath === null) {
        await browser.close();
      } else {
        await browser.shutdown();
      }
      fs.rmSync(profile, { recursive: true, force: true });
    }
  }, () => proxy.stop());
}

// The probe answers: the server's time for one message, measured on the direct path, not through the link. The floor
// of scenario 3 adds it, so the floor names the server's own work.
async function serverProcessingMs(ctx, probes) {
  const times = [];
  for (const session of probes) {
    times.push(await ctx.api.sendMessage(session.id, `pn-probe ${randomTag()}`));
  }
  times.sort((left, right) => left - right);
  return times[Math.floor(times.length / 2)];
}

// The endpoints of the page's background traffic, by URL. The status poll, the full list and the row refresh repeat
// while the sidebar is open. The row refresh names its rows by `ids`. The full list is the shown view's whole list: the
// Workspace's names no `ids`, and the starred and Threads views have their own.
const ENDPOINTS = Object.freeze({
  status: /\/api\/sessions\/status\?/,
  rows: /\/api\/sessions\/\?[^#]*\bids=/,
  fullList: /\/api\/sessions\/((starred|chat-threads)(\?|$)|\?(?![^#]*\bids=)|$)/,
});

// The sidebar list refreshes in flight in [from, to]: a refresh the window overlaps is requested at
// or before `to` and finishes at or after `from`. With fix A the Workspace refreshes changed rows by
// id and still refetch the whole list for the starred and Threads views, so both count as a list
// refresh. A switch's hold inside a refresh burst is the during-refresh hold the bench records beside the scored
// switch's, so the records tell those switches apart.
function overlappingListRefreshes(tab, from, to) {
  const overlapping = [];
  for (const request of tab.requests.values()) {
    if (!ENDPOINTS.fullList.test(request.url) && !ENDPOINTS.rows.test(request.url)) {
      continue;
    }
    const endsAt = request.finishAt === null ? Infinity : request.finishAt;
    if (request.startAt <= to && endsAt >= from) {
      overlapping.push({ startAt: request.startAt, finishAt: request.finishAt, bytes: request.bytes });
    }
  }
  return overlapping;
}

// The fields that differ between two row states, the field's name for each, and the ids of the rows that differ. A row
// only one state holds counts as `row added` or `row removed`.
function changedStatusFields(before, after) {
  const fields = new Set();
  const ids = new Set();
  for (const id of new Set([...before.keys(), ...after.keys()])) {
    if (!before.has(id)) {
      fields.add('row added');
      ids.add(id);
    } else if (!after.has(id)) {
      fields.add('row removed');
      ids.add(id);
    } else {
      const left = before.get(id);
      const right = after.get(id);
      for (const field of new Set([...Object.keys(left), ...Object.keys(right)])) {
        if (JSON.stringify(left[field]) !== JSON.stringify(right[field])) {
          fields.add(field);
          ids.add(id);
        }
      }
    }
  }
  return { fields, ids };
}

// The row state an answer leaves the page with. The change's server answers `{token, rows, gone}`: the rows that moved
// since the token the page sent, and the ids that left the filter's set. The baseline server answers the whole map. An
// answer with `rows` extends the state the page held; a whole map replaces it, its own rows included.
function statusStateAfter(state, text) {
  const body = JSON.parse(text);
  if (body && typeof body === 'object' && body.rows && typeof body.rows === 'object') {
    const next = new Map(state);
    for (const [id, row] of Object.entries(body.rows)) {
      next.set(id, row);
    }
    for (const id of body.gone ?? []) {
      next.delete(id);
    }
    return next;
  }
  return new Map(Object.entries(body));
}

// The tab's status polls that finished in [from, to]: how many, what the server answered by wire status, and what each
// 200 moved. A 304 carried no body: the page read the cached one. A 200 is applied to the state the tab held for its
// row set — the URL without its `since` token — and compared with it: `changedBodies` moved a row or the set,
// `unchangedBodies` repeated it, and `firstBodies` answered a row set the tab held no state for. `changedFields`
// counts, per field, the polls in which it changed for any row, and `changedRows` does the same by the role `roles`
// gives an id. `bytes200` and `bytes304` are the median bytes the tab received per answer of that status, headers
// included. `unchangedBodyTexts` holds the body text of each unchanged 200.
export function statusPollCounts(tab, from, to, minutes, roles = new Map()) {
  const counts = {
    perMinute: 0,
    answered200: 0,
    answered304: 0,
    otherStatuses: 0,
    noWireStatus: 0,
    changedBodies: 0,
    unchangedBodies: 0,
    unchangedBodyTexts: [],
    firstBodies: 0,
    changedFields: {},
    changedRows: {},
    bytes200: [],
    bytes304: [],
  };
  const stateByRowSet = new Map();
  for (const request of tab.requests.values()) {
    if (!ENDPOINTS.status.test(request.url) || request.finishAt === null) {
      continue;
    }
    // A poll that finished after the window is not counted, and its body may still be read when the window's bodies are
    // checked below: the check must not fail on a poll the window does not hold.
    if (request.finishAt > to) {
      continue;
    }
    const inWindow = request.finishAt >= from;
    if (inWindow) {
      counts.perMinute += 1 / minutes;
      if (request.wireStatus === 200) {
        counts.answered200 += 1;
        counts.bytes200.push(request.bytes);
      } else if (request.wireStatus === 304) {
        counts.answered304 += 1;
        counts.bytes304.push(request.bytes);
      } else if (request.wireStatus === null) {
        counts.noWireStatus += 1;
      } else {
        counts.otherStatuses += 1;
      }
    }
    // The page's body of the poll: the server's for a 200, the cached one for a 304. A poll that finished before the
    // tab kept bodies carries none, and the comparison starts after it.
    if (request.status !== 200 || request.body === undefined) {
      continue;
    }
    if (request.body === null) {
      throw new Error(`no body read for status poll ${request.url}: ${request.bodyError ?? 'the read never finished'}`);
    }
    const rowSet = request.url.replace(/([?&])since=[^&]*&?/, '$1').replace(/[?&]$/, '');
    const previous = stateByRowSet.get(rowSet);
    const next = statusStateAfter(previous ?? new Map(), request.body);
    stateByRowSet.set(rowSet, next);
    if (!inWindow || request.wireStatus !== 200) {
      continue;
    }
    if (previous === undefined) {
      counts.firstBodies += 1;
      continue;
    }
    const { fields, ids } = changedStatusFields(previous, next);
    if (fields.size === 0) {
      counts.unchangedBodies += 1;
      counts.unchangedBodyTexts.push(request.body);
      continue;
    }
    counts.changedBodies += 1;
    for (const field of fields) {
      counts.changedFields[field] = (counts.changedFields[field] ?? 0) + 1;
    }
    for (const id of ids) {
      const role = roles.get(id) ?? 'other';
      counts.changedRows[role] = (counts.changedRows[role] ?? 0) + 1;
    }
  }
  counts.bytes200 = counts.bytes200.length > 0 ? percentile(counts.bytes200, 0.5) : null;
  counts.bytes304 = counts.bytes304.length > 0 ? percentile(counts.bytes304, 0.5) : null;
  assertNoCredentialTexts('statusPoll.unchangedBodyTexts', counts.unchangedBodyTexts);
  return counts;
}

// The during-refresh switch: clicked while the list refresh that a task_tree_changed frame has just triggered is in
// flight. The bench reads the frame and the refresh from its own records, clicks at once, and then proves the
// condition: a refresh of that frame's batch was still in flight when the switch's bootstrap request started. A click
// that misses the refresh is an error, not a hold to score.
async function clickDuringListRefresh(tab, sessionId) {
  const framesSeen = tab.frames.filter((frame) => frame.type === 'task_tree_changed').length;
  const frame = await waitFor(
    () => tab.frames.filter((candidate) => candidate.type === 'task_tree_changed')[framesSeen] ?? null,
    REFRESH_WAIT_TIMEOUT_MS,
    'a task_tree_changed frame to trigger a list refresh',
  );
  const refresh = await waitFor(
    () =>
      [...tab.requests.values()].find(
        (request) =>
          (ENDPOINTS.fullList.test(request.url) || ENDPOINTS.rows.test(request.url)) && request.startAt > frame.at,
      ) ?? null,
    REFRESH_WAIT_TIMEOUT_MS,
    'the list refresh the frame started',
  );
  const clickedAt = await tab.clickSession(sessionId);
  const bootstrap = await waitFor(
    () =>
      [...tab.requests.values()].find(
        (request) => request.url.includes(`/api/sessions/${sessionId}/bootstrap`) && request.startAt >= clickedAt,
      ) ?? null,
    BOOTSTRAP_START_TIMEOUT_MS,
    "the switch's bootstrap request",
  );
  const stillInFlight = refresh.failed === null && (refresh.finishAt === null || refresh.finishAt >= bootstrap.startAt);
  if (!stillInFlight) {
    throw new Error(
      `the click at ${clickedAt} landed after the frame's list refresh had finished, so the hold is not a during-refresh hold`,
    );
  }
  return clickedAt;
}

// The background load: one visible and two hidden tabs on the open session, the background session running a held turn,
// the task-tree driver renaming `renamed` at the live rate, and `churn` carrying the status churn — the turn churn it
// broadcasts and the trigger churn it does not. The visible tab shows the sidebar view `filter` (null: the Workspace);
// the hidden tabs show the Workspace. `body` runs inside the load, which ends on every path. Exported for the
// For-you scenario's switch cells, which measure under the same load the diagnostic run they replace used.
// `workerRecord` adds the warm capture to the visible tab and turns the worker switch on for this link, for scenario
// 1's worker record. Other callers keep it off. `launch` is withLink's launcher, passed through.
export async function withBackground(
  ctx, { label, filter, renamed, churn, workerRecord = false, launch = launchChrome }, body,
) {
  const { api, sessions } = ctx;
  const warmInit = workerRecord ? workerWarmInit(PAGE_REPORT_BINDING) : null;
  return withLink(ctx, label, ['visible', 'hidden-1', 'hidden-2'], async ({ proxy, tabs, tab, hidden }) => {
    const open = sessions.open;
    tab.keepBodies(ENDPOINTS.status);
    // The page load starts with the visible tab's first navigation. The background rows measure the install's span in
    // ms from it, on the page-load clock.
    const loadStartAt = Date.now();
    await tabs.navigate(tab, `/?session=${open.id}${filter ? `&filter=${filter}` : ''}`);
    for (const other of hidden) {
      await tabs.navigate(other, `/?session=${open.id}`);
    }
    for (const page of [tab, ...hidden]) {
      await page.ready();
    }
    await tabs.show(tab);
    await tabs.waitIdle(SETTLE_TIMEOUT_MS);

    const running = sessions.background.id;
    const churnId = churn ?? sessions.churn.id;
    await api.sendMessage(running, `bench-hold background ${randomTag()}`);
    const driver = startTaskTreeDriver(api, renamed ?? running);
    const turnChurn = startTurnChurn(api, churnId);
    const triggerChurn = startTriggerChurn(api, churnId);
    return withCleanup(async () => {
      await sleep(WARM_UP_MS);
      return body({ proxy, tab, hidden, loadStartAt });
    }, async () => {
      await triggerChurn.stop();
      await turnChurn.stop();
      await driver.stop();
      await api.cancelRuns(running);
    });
  }, warmInit, { reportBinding: workerRecord, enableWorkerTransferRecord: workerRecord, launch });
}

// The roles the report names a changed row by: the churned row, the session the held turn runs in, and the open chat.
function churnRoles(sessions, churnId) {
  return new Map([
    [churnId, 'churn'],
    [sessions.churn.id, 'churn'],
    [sessions.background.id, 'background'],
    [sessions.open.id, 'open'],
  ]);
}

// Scenario 1: one task-tree window. The browser's bytes split into the background rows (background-rows.mjs), with the
// tunnel records, the visible tab's status polls and its sidebar spinner counts. `loadStartAt` is the page load's start
// (withBackground). `workerRecord` adds the worker's two lists, read at the window's end.
export async function measureWindow(proxy, tab, roles, workerRecord, loadStartAt) {
  // The sidebar spinner counters run over the same window as the byte counts: the visible tab's full sidebar
  // repaints and spinner restarts while the turn runs.
  await tab.installSidebarProbe();
  const tunnelsBefore = proxy.tunnels();
  const windowStart = Date.now();
  await sleep(TASK_TREE_LOAD.windowMs);
  const tunnelsAfter = proxy.tunnels();
  const windowEnd = Date.now();
  const minutes = (windowEnd - windowStart) / 60000;
  const context = tab.recordContext();
  const bytes = windowBytes({ context, tunnelsBefore, tunnelsAfter, startAt: windowStart, endAt: windowEnd });
  const rows = backgroundRows({
    context,
    sentBetween: (fromMs, toMs) => proxy.bytesBetween('sent', fromMs, toMs),
    loadStartAt,
    startAt: windowStart,
    endAt: windowEnd,
  });
  // The worker lists are read here, before the first await, so they and the byte counts read the same instant.
  const workerFields = workerRecord ? workerRecordFields(context, windowStart) : {};
  await tab.bodiesRead();
  const probe = await tab.sidebarProbeCounts();
  return {
    ...bytes,
    backgroundRows: rows,
    statusPoll: statusPollCounts(tab, windowStart, windowEnd, minutes, roles),
    sidebarSpin: probe && {
      repaints: probe.repaints,
      restarts: probe.restarts,
      repaintsPerMin: probe.repaints / minutes,
      restartsPerMin: probe.restarts / minutes,
    },
    ...workerFields,
  };
}

// Scenarios 1 to 3: one visible and two hidden tabs, a session running in the background.
export async function backgroundRep(ctx, repetition) {
  const { api, sessions } = ctx;
  const processing = await serverProcessingMs(ctx, sessions.probes);
  const workerRecord = ctx.enableWorkerTransferRecord;
  const options = { label: 'background', filter: null, renamed: null, workerRecord };
  return withBackground(ctx, options, async ({ proxy, tab, loadStartAt }) => {
    const window = await measureWindow(proxy, tab, churnRoles(sessions, sessions.churn.id), workerRecord, loadStartAt);

    // Scenario 2: click to rendered, for a session that this page has not loaded. Every repetition's send adds messages
    // to this session; this repetition's turn is the newest one, so its reply is the newest text the switch's first
    // screen carries. The marker is a run of that reply as the trimmed bootstrap serves it, which puts the marker
    // inside the first screen however the trim falls.
    const target = sessions.switchTarget;
    await api.sendMessage(target.id, `pn-marker ${repetition} ${randomTag()}`);
    await api.waitForIdle(target.id, MARKER_TURN_TIMEOUT_MS);
    const bootstrap = await api.json('GET', `/api/sessions/${target.id}/bootstrap`);
    const marker = await firstScreenMarker(tab, bootstrap.messages);
    // A person first brings the target's row on screen through its group's Show all when the group keeps it back; the
    // time starts at the row's click.
    await tab.showRow(target);
    await tab.watchChat('switch', marker);
    await tab.watchSwitchPhase('switch', target.id);
    const clickedAt = await tab.clickSession(target.id);
    const shown = await tab.shownBy('switch', clickedAt, SHOW_TIMEOUT_MS);
    // The page's own bootstrap bytes when its request finished; otherwise the size the same body has on the wire.
    const pageBytes = tab.bytesOf(new RegExp(`/api/sessions/${target.id}/bootstrap$`), clickedAt, Infinity);
    const bootstrapBytes = pageBytes > 0 ? pageBytes : (await api.bootstrapWireBytes(target.id)).wireBytes;
    // The target session's real-time connection is ready when its catchup_complete arrives: today's page opens a socket
    // for the target and this frame ends that socket's replay; fix F keeps the page's socket and this frame names the
    // target. The same wait reads both pages.
    const catchup = await pollFor(() => catchupFrameFor(tab, target.id, clickedAt), SHOW_TIMEOUT_MS);
    const switchCatchup =
      catchup === null ? { at: clickedAt + SHOW_TIMEOUT_MS, capped: true } : { at: catchup.at, capped: false };
    // The switch's own requests, from the click until 5 s after the first screen rendered: the
    // request paths naming the target session, with how often each went out. A path seen twice
    // within one switch is a repeated download.
    await sleep(SWITCH_SETTLE_MS);
    const switchRequests = tab.requestPathCounts(
      new RegExp(`/api/sessions/${target.id}/|session_id=${target.id}`), clickedAt, shown.at + SWITCH_SETTLE_MS);
    const switchState = shown.capped ? await tab.diagnose(clickedAt) : null;

    // Scenario 3: click to echo, in the session the page now shows. The send waits for the target's catchup_complete,
    // as a person's typing does: the floor (one round trip plus server processing) assumes an open socket. The echo is
    // the server's push of the message, which arrives as a socket frame carrying its text: the page shows the user's
    // message locally before the server answers, so the chat's text cannot time this step.
    //
    // The catch-up fixes the send's phase in the repetition, and a link hold would then land on the same phase every
    // repetition: a 1 s delay spike inside the step is the link's time, not the page's, so the click waits one out.
    const echo = `pn-echo ${repetition} ${randomTag()}`;
    const holdEnd = proxy.holdEndWithin(performance.now(), SEND_LINK_WINDOW_MS);
    if (holdEnd > 0) {
      await sleep(holdEnd - performance.now());
    }
    const sentAt = await tab.sendText(echo);
    const echoAt = await pollFor(
      () => tab.frames.find((frame) => frame.at >= sentAt && frame.text.includes(echo))?.at ?? null,
      SHOW_TIMEOUT_MS,
    );
    const echoed = echoAt === null ? { at: sentAt + SHOW_TIMEOUT_MS, capped: true } : { at: echoAt, capped: false };
    const sendState = echoed.capped ? await tab.diagnose(sentAt) : null;

    // The during-refresh switch: a second switch in the same background, whose click the bench times to land while the
    // list refresh a task_tree_changed frame has just triggered is in flight. The scored switch above keeps its random
    // phase, so its numbers stay comparable with the baseline. The target is a held session, which the page has not
    // loaded and whose bootstrap has the live view's wire size.
    const duringTarget = sessions.held[0];
    await tab.showRow(duringTarget);
    await tab.watchChat('switch-during-refresh', duringTarget.marker);
    const duringClickedAt = await clickDuringListRefresh(tab, duringTarget.id);
    const duringShown = await tab.shownBy('switch-during-refresh', duringClickedAt, SHOW_TIMEOUT_MS);
    const duringPageBytes = tab.bytesOf(
      new RegExp(`/api/sessions/${duringTarget.id}/bootstrap$`),
      duringClickedAt,
      Infinity,
    );
    const duringBootstrapBytes =
      duringPageBytes > 0 ? duringPageBytes : (await api.bootstrapWireBytes(duringTarget.id)).wireBytes;
    const duringState = duringShown.capped ? await tab.diagnose(duringClickedAt) : null;

    return {
      ...window,
      switchMs: shown.at - clickedAt,
      switchCapped: shown.capped,
      // Click to the target session's catchup_complete: the switch's first screen plus the setup of the target's
      // real-time connection. It has no target of its own; it is the before value of fix F's one-socket-per-tab change.
      switchCatchupMs: switchCatchup.at - clickedAt,
      switchCatchupCapped: switchCatchup.capped,
      switchFloorMs: floorMs(bootstrapBytes),
      switchBootstrapBytes: bootstrapBytes,
      switchListRefreshes: overlappingListRefreshes(tab, clickedAt, shown.at),
      switchRequests,
      switchRequestTotal: Object.values(switchRequests).reduce((total, count) => total + count, 0),
      switchState,
      switchDuringRefreshMs: duringShown.at - duringClickedAt,
      switchDuringRefreshCapped: duringShown.capped,
      switchDuringRefreshBootstrapBytes: duringBootstrapBytes,
      switchDuringRefreshState: duringState,
      sendMs: echoed.at - sentAt,
      sendCapped: echoed.capped,
      sendFloorMs: ROUND_TRIP_MS + processing,
      sendState,
      serverProcessingMs: processing,
      showAllClicks: tab.clickRecords(),
    };
  });
}

// The list route of each other sidebar view, and the Slack origin that makes a created session a Threads-view root.
const VIEW_ROUTES = Object.freeze({ starred: '/api/sessions/starred', threads: '/api/sessions/chat-threads' });

function slackOrigin(index) {
  return { team_id: 'TBENCH', channel_id: 'CBENCH', thread_ts: `1700000000.${String(index).padStart(6, '0')}` };
}

// Fills a sidebar view to its live size (OTHER_VIEWS) and names the row the driver renames and the row whose status
// churns. The starred view holds the background session, the churn session and the first mock rows of the Workspace,
// starred. The Threads view holds sessions the bench creates with a Slack origin, which makes each one a thread root.
// Returns the view's rows as its route lists them, and the median raw row.
async function populateView(ctx, filter) {
  const { api, sessions } = ctx;
  const rows = OTHER_VIEWS[filter].rows;
  let renamed;
  let churn;
  if (filter === 'starred') {
    const benchIds = new Set(Object.values(sessions).flat().map((session) => session.id));
    const workspace = await api.json('GET', '/api/sessions/');
    const mockRows = withoutServerManager(workspace, ctx.mockHome).filter((row) => !benchIds.has(row.id));
    const others = mockRows.map((row) => row.id).slice(0, rows - 2);
    for (const id of [sessions.background.id, sessions.churn.id, ...others]) {
      await api.json('POST', `/api/sessions/${id}/star`);
    }
    renamed = sessions.background.id;
    churn = sessions.churn.id;
  } else {
    const tag = randomTag();
    const created = [];
    for (let index = 1; index <= rows; index++) {
      const slots = { slack_origin: slackOrigin(index) };
      created.push((await api.createSession(`pn-thread-${tag}-${index}`, ctx.backendId, slots)).id);
    }
    renamed = created[0];
    churn = created[1];
  }
  const listed = await api.json('GET', VIEW_ROUTES[filter]);
  const named = [renamed, churn];
  if (!Array.isArray(listed) || listed.length !== rows || !named.every((id) => listed.some((row) => row.id === id))) {
    const count = Array.isArray(listed) ? listed.length : 'no';
    throw new Error(`${VIEW_ROUTES[filter]} lists ${count} rows, not the ${rows} the bench gave the view`);
  }
  const sizes = listed.map((row) => Buffer.byteLength(JSON.stringify(row)));
  return { renamed, churn, rows: listed.length, rawRowMedianBytes: percentile(sizes, 0.5) };
}

// The background of scenario 1 with the visible tab on another sidebar view, which refetches its whole list on every
// task-tree frame. The view holds the rows populateView gave it, the driver renames one of them and another one's
// status churns, so the view's rows change at the rate the Workspace's do in scenario 1. Returns scenario 1's window
// numbers and the rows the tab painted.
export function viewBackgroundRep(filter) {
  return async (ctx) => {
    ctx.otherViews[filter] ??= await populateView(ctx, filter);
    const view = ctx.otherViews[filter];
    return withBackground(ctx, { label: filter, filter, renamed: view.renamed, churn: view.churn },
      async ({ proxy, tab, loadStartAt }) => {
        const rows = `document.querySelectorAll('#session-list a[id^="session-"]').length`;
        const painted = await tab.evaluate(`currentFilter === ${JSON.stringify(filter)} ? ${rows} : -1`);
        if (painted < 0) {
          throw new Error(`the visible tab does not show the ${filter} view`);
        }
        return {
          ...(await measureWindow(proxy, tab, churnRoles(ctx.sessions, view.churn), false, loadStartAt)),
          viewRowsPainted: painted,
        };
      });
  };
}

// The trace of one window that ends `toMs` after its origin: every request in flight in [0, toMs] on the page and on
// its service worker, and every socket frame received in it. A request that started in the blackout and finished in
// the window is in flight there, so it is kept. The landed bytes count a request whose body arrived by the window's
// end; the browser reports a response's size only when it ends.
export function traceInWindow(pageTrace, workerRequests, toMs) {
  const inFlight = (request) => (request.startMs ?? -Infinity) <= toMs
    && (request.finishMs === null || request.finishMs >= 0);
  const landed = (requests) => requests.filter((request) => request.finishMs !== null && request.finishMs <= toMs);
  const sum = (items) => items.reduce((total, item) => total + (item.bytes ?? 0), 0);
  const requests = pageTrace.requests.filter(inFlight);
  const workers = workerRequests.filter(inFlight);
  const frames = pageTrace.frames.filter((frame) => frame.at >= 0 && frame.at <= toMs);
  return {
    windowMs: toMs,
    requests,
    workers,
    frames,
    bytes: {
      requestsLanded: sum(landed(requests)),
      workersLanded: sum(landed(workers)),
      frames: sum(frames),
    },
  };
}

// Scenario 4: a 30 s held blackout with five switch clicks inside it. The repetition's Chrome network log goes to the
// run's evidence directory, whether or not the repetition is timed.
export async function heldBlackoutRep(ctx, repetition) {
  return withLink(ctx, 'held', ['visible'], (link) => heldBlackoutBody(ctx, link), null, {
    netLogPath: heldNetLogPath(ctx, repetition),
  });
}

// The Chrome network log of one held repetition. Each side and repetition names its own file.
export function heldNetLogPath(ctx, repetition) {
  return `${ctx.runDir}/held-netlog-${ctx.side}-${repetition}.json`;
}

// The failed requests of a held repetition so far, each with its UTC time, its source, its URL, its error and whether
// it invalidates, and whether one of them does. The blackout has not started when these are read, so the page had not
// settled when the link would drop: a request that invalidates makes the repetition invalid, and an aborted one does
// not.
function heldFailures(tabs) {
  const failedRequests = tabs.failures().map((failure) => ({
    at: new Date(failure.at).toISOString(),
    source: failure.source,
    url: failure.url,
    error: failure.error,
    invalidates: failure.invalidates,
  }));
  return { failedRequests, invalid: failedRequests.some((failure) => failure.invalidates) };
}

// The steps of a held repetition inside its link. A failure that invalidates before the blackout ends the repetition
// there: no blackout starts and no click is made. A repetition that goes on lists the failures it had before the
// blackout, the aborted ones included, in its record.
export async function heldBlackoutBody(ctx, { proxy, tabs, tab }) {
  const { api, sessions } = ctx;
  await tabs.navigate(tab, `/?session=${sessions.open.id}`);
  await tab.ready();
  await tabs.show(tab);
  await tabs.waitIdle(SETTLE_TIMEOUT_MS, { failFast: true });

  // The rows the blackout's clicks need are on screen before the link drops: a Show all inside the blackout would
  // wait for the link. An invalidating failure stops the repetition before the next row is shown, and before the
  // blackout.
  const clicks = sessions.held;
  let beforeBlackout = heldFailures(tabs);
  for (const target of clicks) {
    if (beforeBlackout.invalid) {
      return { invalid: true, failedRequests: beforeBlackout.failedRequests, showAllClicks: tab.clickRecords() };
    }
    await tab.showRow(target);
    beforeBlackout = heldFailures(tabs);
  }
  if (beforeBlackout.invalid) {
    return { invalid: true, failedRequests: beforeBlackout.failedRequests, showAllClicks: tab.clickRecords() };
  }
  const restoreAt = Date.now() + LINK.blackoutSeconds * 1000;
  proxy.blackout({ seconds: LINK.blackoutSeconds, mode: 'hold' });
  for (const [index, target] of clicks.entries()) {
    await tab.watchSwitchPhase(`held-${index}`, target.id);
    await sleep(index === 0 ? 2000 : 3000);
    await tab.clickSession(target.id);
  }
  const last = clicks[clicks.length - 1];
  const shownAt = await tab.whenShown(`held-${clicks.length - 1}`, SHOW_TIMEOUT_MS);
  // The last switch's catch-up, on the socket today's page opens for the target or on the kept socket fix F
  // subscribes; the frame names its session once the server keeps one socket per tab.
  const catchup = await waitFor(
    () => catchupFrameFor(tab, last.id, restoreAt),
    SHOW_TIMEOUT_MS,
    `catchup_complete for ${last.id}`,
  );
  const catchupAt = catchup.at;
  // A socket the page opened for the target after the restore. Today's page opens one; fix F's kept socket names the
  // session in its catch-up instead, so none is expected and the recovery is timed from the render.
  const socket = tab.sockets.filter((entry) => entry.at >= restoreAt && entry.url.includes(last.id)).pop() ?? null;
  const lastBytes = tab.bytesOf(new RegExp(`/api/sessions/${last.id}/bootstrap$`), 0, Infinity);
  if (lastBytes === 0) {
    throw new Error(`no bootstrap bytes recorded for the last switch to ${last.id}`);
  }
  // An abort reaches the server only when the link returns, so each superseded bootstrap's
  // response was written in full during the blackout: its size on the wire, read from the
  // server. The browser never counts those bytes — an aborted request fails instead of
  // finishing — so the proxy's counters cannot attribute them either.
  let supersededServerBytes = 0;
  for (const target of clicks.slice(0, -1)) {
    supersededServerBytes += (await api.bootstrapWireBytes(target.id)).wireBytes;
  }
  return {
    restoreToRenderedMs: Math.max(shownAt, catchupAt) - restoreAt,
    // The two parts of the restore: the last switch's render, and the socket's catch-up.
    shownMs: shownAt - restoreAt,
    catchupMs: catchupAt - restoreAt,
    socketMs: socket === null ? null : socket.at - restoreAt,
    lastFloorMs: floorMs(lastBytes),
    lastBootstrapBytes: lastBytes,
    supersededServerBytes,
    blackoutProxyBytes: proxy.counters(),
    // Every request and socket frame of the restore-to-shown window, on the page and on its service worker.
    trace: traceInWindow(tab.traceFrom(restoreAt), tabs.workerTrace(restoreAt), shownAt - restoreAt),
    // The failed requests before the blackout, none of which invalidates: an aborted one is listed, not counted.
    failedRequests: beforeBlackout.failedRequests,
    showAllClicks: tab.clickRecords(),
  };
}

// Scenario 5: a 30 s blackout that resets every connection when it starts.
export async function resetBlackoutRep(ctx) {
  const { sessions } = ctx;
  return withLink(ctx, 'reset', ['visible'], async ({ proxy, tabs, tab }) => {
    await tabs.navigate(tab, `/?session=${sessions.open.id}`);
    await tab.ready();
    await tabs.show(tab);
    await tabs.waitIdle(SETTLE_TIMEOUT_MS);

    const restoreAt = Date.now() + LINK.blackoutSeconds * 1000;
    proxy.blackout({ seconds: LINK.blackoutSeconds, mode: 'reset' });
    const handshake = await waitFor(
      () => tab.handshakes.find((entry) => entry.at >= restoreAt && entry.status === 101) ?? null,
      SHOW_TIMEOUT_MS,
      'the socket to reconnect',
    );
    const catchupAt = await catchupAfter(tab, { requestId: handshake.requestId, at: handshake.at }, restoreAt);
    const socket = tab.sockets.filter((entry) => entry.requestId === handshake.requestId).pop() ?? null;
    const catchupBytes = tab
      .framesBetween(handshake.at, catchupAt)
      .filter((frame) => frame.requestId === handshake.requestId)
      .reduce((sum, frame) => sum + frame.bytes, 0);
    return {
      reconnectMs: handshake.at - restoreAt,
      // The page's socket creation and the browser's first byte of its opening handshake, both after the restore. The
      // page owns the first; the browser's connection setup owns the second.
      socketMs: socket === null ? null : socket.at - restoreAt,
      // Every socket the page created, every handshake the browser started sending, every close it saw, and every
      // status poll the page sent, relative to the restore: which attempt won, and what was in flight beside it.
      socketAttemptsMs: tab.sockets.map((entry) => entry.at - restoreAt),
      handshakeSendsMs: tab.handshakeSends.map((entry) => entry.at - restoreAt),
      socketClosesMs: tab.socketCloses.map((entry) => ({ ms: entry.at - restoreAt, error: entry.error })),
      statusPollStartsMs: [...tab.requests.values()]
        .filter((request) => ENDPOINTS.status.test(request.url))
        .map((request) => request.startAt - restoreAt),
      restoreToCatchupMs: catchupAt - restoreAt,
      catchupBytes,
      // What the catch-up bytes are made of: the frames the reconnect socket received between its handshake and
      // its `catchup_complete`, counted and sized by type.
      catchupFrames: tab.frameBreakdown(handshake.at, catchupAt),
    };
  });
}

// The worker lists of the stream load, read at its end. A load whose record holds no transfer row fails the run: the
// per-URL bytes are the record's whole content, so an empty record would read as zero bytes.
function streamWorkerFields(tab, loadStartAt) {
  const fields = workerRecordFields(tab.recordContext(), loadStartAt);
  if (fields.workerTransfers.length === 0) {
    throw new Error('the stream load wrote no worker transfer rows; its per-URL bytes are absent');
  }
  return fields;
}

// Scenario 6: the socket bytes of one reply of about 8 KB. The reply's text bytes are the reply's own text and the
// displayed turn-end notice text that arrived in the same window (turn-end-notice.mjs). With the worker record on
// (ctx.enableWorkerTransferRecord), the load runs with the warm capture and the worker switch that scenario 1 uses, and
// the rep holds the worker lists of the whole load, from its navigation to the reply's end. `launch` is withLink's
// launcher, passed through.
export async function longStreamRep(ctx, repetition, { launch = launchChrome } = {}) {
  const { sessions } = ctx;
  const workerRecord = ctx.enableWorkerTransferRecord;
  const initScript = workerRecord ? workerWarmInit(PAGE_REPORT_BINDING) : null;
  const workerOptions = workerRecord ? { reportBinding: true, enableWorkerTransferRecord: true } : {};
  return withLink(ctx, 'stream', ['visible'], async ({ tabs, tab }) => {
    // The load's start, on the window clock that the worker lists are relative to (withBackground's loadStartAt).
    const loadStartAt = Date.now();
    await tabs.navigate(tab, `/?session=${sessions.open.id}`);
    await tab.ready();
    await tabs.show(tab);
    await tabs.waitIdle(SETTLE_TIMEOUT_MS);
    await caughtUpSocket(tab, sessions.open.id);

    const sentAt = await tab.sendText(`pn-long ${randomTag()} answer with the reply`);
    const finished = await waitFor(
      () => tab.frames.find((frame) => frame.at >= sentAt && frame.type === 'master_done') ?? null,
      SHOW_TIMEOUT_MS,
      'the reply to finish',
    ).catch(async (caught) => {
      throw new Error(`${caught.message}; seen since the send: ${await tab.diagnose(sentAt)}`);
    });
    const frames = tab.framesBetween(sentAt, finished.at);
    const socketBytes = frames.reduce((sum, frame) => sum + frame.bytes, 0);
    const noticeBytes = displayedNoticeBytes(frames, repetition);
    // The last await is above, so the worker lists and the frames above are read at the same instant.
    const workerFields = workerRecord ? streamWorkerFields(tab, loadStartAt) : {};
    return {
      socketBytes,
      replyTextBytes: ctx.replyBytes + noticeBytes,
      frameBreakdown: tab.frameBreakdown(sentAt, finished.at),
      frameTexts: frameTextRecords(frames),
      frameRouteSummary: frameRouteSummaryOf(tab, frames, tab.recordContext()),
      ...workerFields,
    };
  }, initScript, { ...workerOptions, launch });
}

// Scenario 7: one tool-heavy turn. Twenty Bash call and result pairs, one call every 5 s, stream the draft's tool
// rows as suffix frames; a short reply closes the turn. The scenario reports the tool-row bytes the stream frames
// moved, per the final rows' bytes, and the turn's socket bytes per minute.
export async function toolStreamRep(ctx) {
  const { sessions } = ctx;
  return withLink(ctx, 'tools', ['visible'], async ({ tabs, tab }) => {
    await tabs.navigate(tab, `/?session=${sessions.open.id}`);
    await tab.ready();
    await tabs.show(tab);
    await tabs.waitIdle(SETTLE_TIMEOUT_MS);
    await caughtUpSocket(tab, sessions.open.id);

    const sentAt = await tab.sendText(`pn-tools ${randomTag()} bench-tools turn of twenty tool calls`);
    const finished = await waitFor(
      () => tab.frames.find((frame) => frame.at >= sentAt && frame.type === 'master_done') ?? null,
      SHOW_TIMEOUT_MS,
      'the tool-heavy turn to finish',
    ).catch(async (caught) => {
      throw new Error(`${caught.message}; seen since the send: ${await tab.diagnose(sentAt)}`);
    });
    // The rows the page held after each frame: suffix frames build the same list whole-list frames did. A reset
    // frame carries no tools_from and replaces the list from row 0.
    let held = [];
    let toolRowBytes = 0;
    for (const frame of tab.framesBetween(sentAt, finished.at)) {
      if (frame.type !== 'stream') continue;
      let payload;
      try {
        payload = JSON.parse(frame.text);
      } catch {
        continue;
      }
      if (!Array.isArray(payload.tools)) continue;
      const from = typeof payload.tools_from === 'number' ? payload.tools_from : 0;
      if (from > held.length) {
        throw new Error(`stream frame tools_from ${from} is past the ${held.length} held tool rows`);
      }
      held = held.slice(0, from).concat(payload.tools);
      toolRowBytes += Buffer.byteLength(JSON.stringify(payload.tools));
    }
    if (held.length === 0) {
      throw new Error('no stream frame carried tool rows; seen since the send: ' + await tab.diagnose(sentAt));
    }
    const socketBytes = tab.framesBetween(sentAt, finished.at).reduce((sum, frame) => sum + frame.bytes, 0);
    const turnMs = finished.at - sentAt;
    return {
      toolRowBytes,
      finalRowBytes: Buffer.byteLength(JSON.stringify(held)),
      finalRows: held.length,
      socketBytes,
      turnMs,
      frameBreakdown: tab.frameBreakdown(sentAt, finished.at),
    };
  });
}

// The page's socket for `sessionId`, open and past its catch-up. A reply sent before that arrives inside the replay
// instead of as stream frames, so the scenario would measure a catch-up rather than a stream.
async function caughtUpSocket(tab, sessionId) {
  const socket = await waitFor(
    () => tab.sockets.filter((entry) => entry.url.includes(`/ws/sessions/${sessionId}`)).pop() ?? null,
    SHOW_TIMEOUT_MS,
    `the page's socket for ${sessionId} to open`,
  );
  await waitFor(
    () => tab.frames.find((frame) => frame.type === 'catchup_complete' && frame.requestId === socket.requestId) ?? null,
    SHOW_TIMEOUT_MS,
    `the page's socket for ${sessionId} to finish its catch-up`,
  );
}

// The session a socket frame belongs to. Fix F's catchup_complete names its session itself, on the page's one kept
// socket; today's catchup_complete names none, so the frame belongs to the session in the URL of the socket it arrived
// on. Reading both this way lets one number serve both pages.
function frameSessionId(tab, frame) {
  let payload = null;
  try {
    payload = JSON.parse(frame.text);
  } catch {
    payload = null;
  }
  if (payload && typeof payload.session_id === 'string') {
    return payload.session_id;
  }
  const socket = tab.sockets.find((entry) => entry.requestId === frame.requestId && entry.at <= frame.at) ?? null;
  if (socket === null) {
    return null;
  }
  const match = /\/ws\/sessions\/([^/?]+)/.exec(socket.url);
  return match === null ? null : decodeURIComponent(match[1]);
}

// The first catchup_complete frame for `sessionId` at or after `after`, or null before one arrives.
function catchupFrameFor(tab, sessionId, after) {
  return (
    tab.frames.find(
      (frame) => frame.type === 'catchup_complete' && frame.at >= after && frameSessionId(tab, frame) === sessionId,
    ) ?? null
  );
}

// The time of the catch-up frame on `socket`, the first one at or after `after`.
async function catchupAfter(tab, socket, after) {
  const frame = await waitFor(
    () =>
      tab.frames.find(
        (entry) =>
          entry.type === 'catchup_complete' && entry.at >= after && (socket.requestId === undefined || entry.requestId === socket.requestId),
      ) ?? null,
    SHOW_TIMEOUT_MS,
    'catchup_complete',
  );
  return frame.at;
}
