// ---------------------------------------------------------------------------
// Session status panel (the Status view)
// ---------------------------------------------------------------------------
// A manager session's status shows in the Status view (#status-panel). That panel
// takes the message list's place in the Chat column while Status is selected in
// the view toggle. The selection and the panel's visibility belong to
// chat/for-you.js's applyChatView. This file renders the panel's content and
// the waiting count (or the first read's sign) on the toggle option's badge; the shown session's sidebar
// mark follows those done boxes through Sidebar.reportWaitingCheckState. A worker
// session shows neither the option nor the badge. A manager session is one that
// Chat.ForYou.isManagerSession (for-you.js) accepts, bound to a chat thread or not.
//
// The session's own status, item ids and answered marks come from GET /api/internal/web/status. The descendant and
// child rows use the same read, fetched at open and after status notifications. Until the first answer the view says
// that the status loads and states no fact about the status. A failed read says so, keeps what an earlier read showed,
// and is repeated after RETRY_MS and when the page's socket connects.
//
// The shortcut buttons (Reply, Explain and Rewrite on each own item, Consolidate on the list, Update on the Now line),
// the Status click's undo window and post, and each item's reply box live in chat/status-shortcuts.js. This file draws
// them through short calls and hands that module its redraw, its status read and its release of a held redraw through
// StatusShortcuts.wire. A redraw waits while a press on the panel or a reply box's typing holds it (isPanelHeld).
// An accepted Reply closes its item on the page at once (markRepliedItem), before the status read that follows it.
(function() {
  const Chat = globalThis.Chat;

  const VIEW_ID = 'status-panel';
  const BADGE_ID = 'status-waiting-count';
  const DONE_LABEL = 'Marked done';
  const DONE_TITLE = 'Mark done';
  const DONE_ANSWER = 'Done';
  // A read answered within this wait draws no loading text, so a quick read does not flicker.
  const LOADING_NOTE_MS = 400;
  const RETRY_MS = 3000;
  const LOADING_TEXT = 'Loading the status...';
  const READ_FAILED_TEXT = 'Could not read the status.';
  const pendingDone = new Map();
  const itemNotices = new Map();
  const headerNotices = new Map();
  // An item's link is text the agent wrote. Only web and host-absolute URLs become
  // anchors: any other scheme, javascript: above all, would run in this page.
  const SAFE_LINK = /^(https?:\/\/|\/)/;

  // The session the page shows the status for, and what it draws from. A null
  // panelSessionId means the page shows none of the surfaces.
  let panelSessionId = null;
  let panelStatus = null;
  let panelDescendants = [];
  let panelChildren = [];
  let panelDerived = [];
  let panelLogins = [];
  let panelFetchGen = 0;
  let panelHeaderNotice = '';
  // Whether the server has answered a read since the session opened, and whether the latest read failed.
  let panelAnswered = false;
  let panelReadFailed = false;
  let panelLoadingDue = false;
  let loadingTimer = null;
  let retryTimer = null;

  // A done box, a pending click and its notice are keyed by the item's id, which the server derives from the item's
  // own text, context and link.
  function doneKey(sessionId, itemId) {
    return JSON.stringify([sessionId, itemId]);
  }

  function setHeaderNotice(sessionId, notice) {
    if (notice) headerNotices.set(sessionId, notice);
    else headerNotices.delete(sessionId);
    if (sessionId === panelSessionId) panelHeaderNotice = notice;
  }

  function pendingForSession(sessionId) {
    return [...pendingDone.values()].filter((entry) => entry.sessionId === sessionId);
  }

  function textSpan(className, text) {
    const span = document.createElement('span');
    span.className = className;
    span.textContent = text;
    return span;
  }

  function clearChildren(el) {
    while (el.firstChild) el.removeChild(el.firstChild);
  }

  // A fold's mark: the disclosure icon for its state, the one every fold in the panel shows.
  function foldGlyph(open) {
    return Chat.disclosureIcon(open, 12);
  }

  function foldGlyphSpan(open) {
    const span = document.createElement('span');
    span.className = 'w-3 text-center';
    span.innerHTML = foldGlyph(open);
    return span;
  }

  // A fold toggle: the button, its glyph span and its label span are the same
  // in every fold. A caller names the style, the state, the label and the click.
  function foldToggle(className, open, label, onToggle) {
    const toggle = document.createElement('button');
    toggle.type = 'button';
    toggle.className = className;
    toggle.setAttribute('aria-expanded', String(open));
    toggle.appendChild(foldGlyphSpan(open));
    toggle.appendChild(textSpan('', label));
    toggle.onclick = onToggle;
    return toggle;
  }

  // A fold's state as its toggle shows it: aria-expanded for assistive tech, the glyph
  // for the eye.
  function setFoldOpen(toggle, open) {
    toggle.setAttribute('aria-expanded', String(open));
    toggle.children[0].innerHTML = foldGlyph(open);
  }

  function safeLink(link) {
    return link && SAFE_LINK.test(link) ? link : null;
  }

  function openLink(href) {
    const a = document.createElement('a');
    a.className = 'shrink-0 whitespace-nowrap text-blue-400 hover:text-blue-300';
    a.href = href;
    a.dataset.openLink = 'true';
    a.innerHTML = 'Open ' + cbIcon('open', 12);
    return a;
  }

  // A link run inside an item's context: a web URL or a host path that starts a word (so
  // "and/or" is prose) and does not end in punctuation. safeLink still decides whether it
  // becomes an anchor, so the context cannot introduce a scheme the item's link could not.
  const CONTEXT_LINK = /(?:https?:\/\/|(?<=^|[\s(])\/)[^\s<>"']*[^\s<>"'.,;:!?)\]]/g;

  // The context text, with each link run rendered through safeLink.
  function appendContextText(parent, text, sessionId) {
    let cursor = 0;
    for (const match of text.matchAll(CONTEXT_LINK)) {
      if (match.index > cursor) parent.appendChild(textSpan('', text.slice(cursor, match.index)));
      const anchor = document.createElement('a');
      anchor.className = 'break-all text-blue-400 hover:text-blue-300';
      const href = safeLink(match[0]);
      anchor.href = waitingPageLink(href, sessionId) || href;
      anchor.target = '_blank';
      anchor.rel = 'noopener noreferrer';
      anchor.textContent = match[0];
      parent.appendChild(anchor);
      cursor = match.index + match[0].length;
    }
    if (cursor < text.length) parent.appendChild(textSpan('', text.slice(cursor)));
  }

  // An item's context: one fold under the item's line. Own items open with their
  // context shown. Descendant items keep it folded until the operator clicks.
  function contextFold(context, open, sessionId) {
    const block = document.createElement('div');
    block.className = 'mt-1';
    block.dataset.context = 'true';
    const body = document.createElement('div');
    body.className = (open ? '' : 'hidden ') + 'mt-1 whitespace-pre-wrap text-xs text-slate-300';
    body.dataset.contextBody = 'true';
    appendContextText(body, context, sessionId);
    const toggle = foldToggle(
      'flex items-center gap-1 text-xs text-slate-400 hover:text-slate-200 transition-colors',
      open,
      'Context',
      () => {
        const nextOpen = body.classList.contains('hidden');
        body.classList.toggle('hidden', !nextOpen);
        setFoldOpen(toggle, nextOpen);
      });
    toggle.dataset.contextToggle = 'true';
    block.appendChild(toggle);
    block.appendChild(body);
    return block;
  }

  // A phone stacks each label above its value at full width. The desktop keeps a label column.
  function statusRow(kind) {
    const row = document.createElement('div');
    row.className = platform.isMobile ? 'flex flex-col gap-1' : 'flex gap-3';
    row.dataset.statusRow = kind;
    return row;
  }

  // The panel sits on bg-slate-900 (#0f172a), where text-slate-500 holds 3.75:1, under the 4.5:1 floor for
  // 12 px text. text-slate-400 holds 6.96:1 while staying dimmer than the text-slate-200 values.
  function labelSpan(text) {
    return textSpan(platform.isMobile ? 'text-slate-400' : 'shrink-0 w-28 text-slate-400', text);
  }

  function goalRow(goal) {
    const row = statusRow('goal');
    row.appendChild(labelSpan('Goal'));
    row.appendChild(textSpan('min-w-0 break-words text-slate-200', goal));
    return row;
  }

  // The Goal row of a manager that stores no Goal: the muted not-written label in the reader's language, also while
  // the session stores no status at all.
  function goalNotWrittenRow() {
    const row = statusRow('goal');
    row.appendChild(labelSpan('Goal'));
    const value = textSpan('min-w-0 break-words text-slate-400', goalNotWrittenLabel());
    value.dataset.goalNotWritten = 'true';
    row.appendChild(value);
    return row;
  }

  // The Remaining row: the open milestones in the order the work reaches them, under their count. The caller draws
  // no row for an empty list.
  function remainingRow(items) {
    const row = statusRow('remaining');
    row.appendChild(labelSpan('Remaining'));
    const column = document.createElement('div');
    column.className = 'min-w-0 break-words text-slate-200';
    const count = textSpan('block text-slate-400', items.length + ' left');
    count.dataset.remainingCount = String(items.length);
    column.appendChild(count);
    items.forEach((text, index) => {
      const line = textSpan('block', (index + 1) + '. ' + text);
      line.dataset.remainingItem = String(index + 1);
      column.appendChild(line);
    });
    row.appendChild(column);
    return row;
  }

  function nowRow(status) {
    const row = statusRow('now');
    // The Update button makes the value's first line taller than the label's, so the desktop row aligns them by baseline.
    if (!platform.isMobile) row.classList.add('items-baseline');
    row.appendChild(labelSpan('Now'));
    const value = document.createElement('div');
    value.className = 'min-w-0 break-words text-slate-200';
    const nowText = status.now || '';
    value.appendChild(textSpan('', nowText));
    const updatedClass = (nowText.trim() ? 'ml-2 ' : '') + 'whitespace-nowrap text-slate-400';
    const updated = textSpan(updatedClass, 'updated ' + relativeTime(status.updated_at));
    updated.dataset.statusUpdated = status.updated_at;
    value.appendChild(updated);
    value.appendChild(StatusShortcuts.nowControls(panelSessionId));
    for (const node of StatusShortcuts.targetStrips('status', panelSessionId)) value.appendChild(node);
    row.appendChild(value);
    return row;
  }

  // How long an item has waited, in hours or days, counted from its shown time: its start, or the status's last
  // confirmation when that is later. An item whose start time is a lower bound (since_exact false) reads with the
  // bound mark in front. Under an hour an exact age reads "<1h", and a lower bound shows no age.
  const HOUR_MS = 60 * 60 * 1000;
  function waitedAge(item) {
    if (!item.shown_since) return null;
    const hours = Math.floor(Math.max(0, Date.now() - Date.parse(item.shown_since)) / HOUR_MS);
    if (hours === 0) return item.since_exact === false ? null : '<1h';
    const value = hours >= 24 ? Math.floor(hours / 24) + 'd' : hours + 'h';
    return (item.since_exact === false ? 'at least ' : '') + value;
  }

  function waitedAgeSpan(item) {
    const age = waitedAge(item);
    if (!age) return null;
    const span = textSpan('shrink-0 whitespace-nowrap text-slate-400', age);
    span.dataset.waitingAge = 'true';
    return span;
  }

  function cancelDone(key) {
    const entry = pendingDone.get(key);
    if (!entry) return;
    entry.undo.cancel();
    pendingDone.delete(key);
    renderPanel();
  }

  // Whether one own stored item's done box reads checked: the server answered it, or this page's click for it is in
  // flight. The box and the session's sidebar mark read this one rule, so both show the same state.
  function itemChecked(sessionId, itemId, answered) {
    return answered === true || pendingDone.has(doneKey(sessionId, itemId));
  }

  // The done checkbox of one stored item. Checking it starts the Status click; unchecking inside the undo window
  // cancels it. The box is checked and disabled once the server reports the item answered and while the post is under
  // way. A status read that failed leaves it unchecked and disabled, since the item's state is then unknown.
  function doneCheckbox(click, answered) {
    const key = doneKey(click.sessionId, click.itemId);
    const pending = pendingDone.get(key);
    const notice = itemNotices.get(key);
    const unknown = Boolean(notice) && notice.startsWith('Status unknown:');
    const box = document.createElement('input');
    box.type = 'checkbox';
    box.className = 'h-4 w-4 shrink-0 accent-blue-500';
    box.title = DONE_TITLE;
    box.setAttribute('aria-label', DONE_TITLE);
    box.dataset.doneCheck = 'true';
    box.checked = itemChecked(click.sessionId, click.itemId, answered);
    box.disabled = answered || unknown || Boolean(pending && pending.undo.sending);
    box.onchange = () => {
      if (box.checked) scheduleClick(click);
      else cancelDone(key);
    };
    return box;
  }

  // The strip under the Waiting on you item of each done click still inside its window. It names the item being sent
  // and carries the Undo control, which cancels the click; a press on that Undo holds the click's send.
  function undoStrip(entry) {
    const key = doneKey(entry.sessionId, entry.itemId);
    return StatusShortcuts.undoStrip('Sending: ' + entry.text, () => cancelDone(key), entry.undo);
  }

  // The one click path of the Status view: a checked done checkbox. The click waits its undo window, then posts one
  // click message to the owning session. Leaving the page or switching sessions flushes the window at once
  // (startUndoableSend), so the post runs then with keepalive. A new click replaces the item's earlier
  // notice.
  function scheduleClick(click) {
    const key = doneKey(click.sessionId, click.itemId);
    if (pendingDone.has(key)) return;
    itemNotices.delete(key);
    const entry = {...click, clickMs: Date.now(), undo: null};
    entry.undo = StatusShortcuts.startUndoableSend((options) => postClick(entry, options));
    pendingDone.set(key, entry);
    entry.undo.sent.then(
      (posted) => {
        // A cancelled click has already left pendingDone, in cancelDone.
        if (posted !== null) finishClick(key, entry, null);
      },
      (err) => finishClick(key, entry, err),
    );
    renderPanel();
  }

  async function readStatus(sessionId, includeViewSignal = true) {
    const options = includeViewSignal ? {signal: viewRequestSignal()} : {};
    const response = await fetch('/api/internal/web/status?session_id=' + encodeURIComponent(sessionId), options);
    if (!response.ok) throw new Error('HTTP ' + response.status);
    return response.json();
  }

  // One read of a session's status, thrown on failure. The shown session's read also drives the view: the newest one
  // applies its answer or marks the failure and books the retry. A read a later one overtook changes nothing.
  async function fetchStatusForAction(sessionId) {
    if (sessionId !== panelSessionId) return readStatus(sessionId, false);
    const gen = ++panelFetchGen;
    clearTimeout(retryTimer);
    const isLatest = () => gen === panelFetchGen && sessionId === panelSessionId;
    let body;
    try {
      body = await readStatus(sessionId);
    } catch (err) {
      if (isLatest()) readFailed(err);
      throw err;
    }
    if (isLatest()) applyStatus(body);
    return body;
  }

  // An aborted read (a view switch cancels requests in flight) is repeated without saying that it failed.
  function readFailed(err) {
    retryTimer = setTimeout(refreshSessionStatusPanel, RETRY_MS);
    if (err.name === 'AbortError') return;
    panelReadFailed = true;
    renderPanel();
  }

  // Whether the status this page shows still holds the clicked item. A session the page does not show has no status
  // here to check, so its click goes out and the server's fold decides.
  function itemStillListed(entry) {
    if (entry.sessionId !== panelSessionId || !panelStatus) return true;
    return panelStatus.waiting.some((item) => item.item_id === entry.itemId);
  }

  // The Status click's post, the delayed send's one attempt: an answer other than 202 is an error.
  // A failed click reports "Not sent" and the user clicks again; the post itself never retries.
  // keepalive is startUndoableSend's flag: true only when a leave flushed the send.
  async function postClick(entry, {keepalive}) {
    if (!itemStillListed(entry)) throw new Error('the item changed before the send');
    renderPanel();
    const requestId = 'status-done-' + entry.sessionId + '-' + entry.clickMs;
    const item = {item_id: entry.itemId, since: entry.since};
    await StatusShortcuts.postClick(entry.sessionId, 'item', item, entry.answers, requestId, keepalive);
  }

  // The stored item a click named, in its owner's status: the item whose id the click carries. Null once the item
  // left the list or its text, context or link changed.
  function clickedItem(owner, entry) {
    const status = owner.web_status;
    if (!status) return null;
    return status.waiting.find((item) => item.item_id === entry.itemId) || null;
  }

  // The post settled (postError null when it was accepted): read the owner's status back and say what the server holds.
  // A child's answered flag is the child's own, so the owner's read answers for both. The Status view in front of the
  // user then re-reads, since a child's mark shows in its parent's view.
  async function finishClick(key, entry, postError) {
    pendingDone.delete(key);
    try {
      const owner = await fetchStatusForAction(entry.sessionId);
      const item = clickedItem(owner, entry);
      if (item && item.answered === true) {
        itemNotices.delete(key);
        setHeaderNotice(entry.sessionId, '');
      } else if (postError && item) {
        itemNotices.set(key, 'Not sent: ' + postError.message);
      } else if (postError) {
        setHeaderNotice(entry.sessionId, 'Not sent: ' + postError.message);
      } else {
        setHeaderNotice(entry.sessionId, 'Sent: the item changed');
      }
    } catch (err) {
      if (postError) itemNotices.set(key, 'Status unknown: ' + err.message);
      else setHeaderNotice(entry.sessionId, 'Status unknown: ' + err.message);
    }
    if (entry.sessionId !== panelSessionId) refreshSessionStatusPanel();
    renderPanel();
  }

  // An accepted Reply closes its item on this page at once: the item reads answered and carries the Reply sent mark, so
  // its box is checked and the session's sidebar mark drops before the status read that follows the post. That read
  // replaces this view with the server's status.
  function markRepliedItem(sessionId, itemId) {
    if (sessionId !== panelSessionId || !panelStatus) return;
    const item = panelStatus.waiting.find((candidate) => candidate.item_id === itemId);
    if (!item) return;
    item.answered = true;
    item.sent = {label: 'Reply', at: new Date().toISOString()};
    renderPanel();
  }

  // The notice a click left on one own stored item, or null.
  function itemNotice(sessionId, itemId) {
    const notice = itemNotices.get(doneKey(sessionId, itemId));
    if (!notice) return null;
    const noticeClass = notice.startsWith('Status unknown:') ? 'block text-amber-200' : 'block text-slate-400';
    const noticeSpan = textSpan(noticeClass, notice);
    noticeSpan.dataset.itemNotice = 'true';
    return noticeSpan;
  }

  // A box for an item's actions when no shortcut buttons make one: its Open link alone.
  function newActionsBox() {
    const box = document.createElement('div');
    box.className = 'status-item-actions';
    return box;
  }

  // The line of a Waiting on you item or a merged login row: the done checkbox when a click owns it, the text, the age,
  // then the actions box, which holds the shortcut buttons (an own item's) and the Open link. styles.css places the
  // actions beside the text or under it. `timing` carries the item's shown_since and since_exact.
  function itemLine(text, timing, link, click, answered, shortcuts) {
    const line = document.createElement('div');
    line.className = click ? 'status-item-line status-item-checked' : 'status-item-line';
    if (click) line.appendChild(doneCheckbox(click, answered));
    line.appendChild(textSpan('min-w-0 status-item-text', text));
    const age = waitedAgeSpan(timing);
    if (age) line.appendChild(age);
    const actions = shortcuts || newActionsBox();
    const href = safeLink(link);
    if (href) actions.appendChild(openLink(href));
    if (actions.childElementCount) line.appendChild(actions);
    return line;
  }

  // A Waiting on you item: its line holds the done checkbox (own stored items only), the text, the age, the shortcut
  // buttons and the Open link. Its shortcut strips and its notice sit under the line; its Context fold follows. A
  // derived item has no checkbox and no buttons.
  function waitingItem(item, sessionId, own) {
    const el = document.createElement('div');
    el.className = 'break-words text-amber-200';
    el.dataset.waitingItem = 'true';
    const click = own
      ? {sessionId, itemId: item.item_id, since: item.since, answers: [DONE_ANSWER], text: item.text}
      : null;
    const shortcuts = own ? StatusShortcuts.itemButtons(sessionId, item, true) : null;
    const href = waitingPageLink(item.link, sessionId) || item.link;
    el.appendChild(itemLine(item.text, item, href, click, item.answered === true, shortcuts));
    if (own) for (const node of StatusShortcuts.itemAfterLine(sessionId, item)) el.appendChild(node);
    const notice = own ? itemNotice(sessionId, item.item_id) : null;
    if (notice) el.appendChild(notice);
    if (item.context) el.appendChild(contextFold(item.context, true, sessionId));
    return el;
  }

  // The sources of a merged login row, each named once: a cron task by its task name, a session by its name or its
  // short id.
  function sourcesLine(sources) {
    const names = sources.map((source) => (
      source.kind === 'cron' ? 'cron task ' + source.task : source.name || source.session_id.slice(0, 8)));
    const line = textSpan('block text-slate-400', 'Affects ' + sources.length + ' items: ' + names.join(', '));
    line.dataset.loginSources = String(sources.length);
    return line;
  }

  // A merged login row: one row per login across the tree. Its checkbox marks the session's own item and only that;
  // its Open link goes to the login's row on /host-auth. The sources line shows only when more than one source shares
  // the login, and the Context fold opens as an own item's does.
  function loginItem(row) {
    const own = row.own_item;
    const el = document.createElement('div');
    el.className = 'break-words text-amber-200';
    el.dataset.loginItem = row.login;
    const click = own
      ? {sessionId: panelSessionId, itemId: own.item_id, since: own.since, answers: [DONE_ANSWER], text: own.text}
      : null;
    const shortcuts = own ? StatusShortcuts.itemButtons(panelSessionId, own, false) : null;
    el.appendChild(itemLine(row.text, row, row.link, click, Boolean(own) && own.answered === true, shortcuts));
    if (own) for (const node of StatusShortcuts.itemAfterLine(panelSessionId, own)) el.appendChild(node);
    const notice = own ? itemNotice(panelSessionId, own.item_id) : null;
    if (notice) el.appendChild(notice);
    if (row.sources.length > 1) el.appendChild(sourcesLine(row.sources));
    if (row.context) {
      el.appendChild(contextFold(row.context, true, own ? panelSessionId : row.sources[0].session_id));
    }
    return el;
  }

  // The items that stay in their own rows. A login item is a merged login row instead, so it is left out here.
  function plainItems(items) {
    return items.filter((item) => !item.login_target);
  }

  // A child's item, in the parent's Status view: no done checkbox, since the owner marks its own items. An answered
  // item reads Marked done. Its line opens the child session.
  function childItem(item, sessionId) {
    const el = document.createElement('div');
    el.className = 'break-words text-amber-200';
    el.dataset.childItem = 'true';
    const line = document.createElement('div');
    line.className = 'flex gap-2';
    line.appendChild(textSpan('min-w-0', item.text));
    const age = waitedAgeSpan(item);
    if (age) line.appendChild(age);
    const href = waitingPageLink(safeLink(item.link), sessionId);
    line.appendChild(openLink(href || '/?session=' + encodeURIComponent(sessionId)));
    el.appendChild(line);
    if (item.answered === true) {
      const marked = textSpan('block text-slate-400', DONE_LABEL);
      marked.dataset.childAnswered = 'true';
      el.appendChild(marked);
    }
    if (item.context) el.appendChild(contextFold(item.context, false, sessionId));
    return el;
  }

  // The derived Waiting on you items the server holds for one session of the tree, such as a host login it awaits.
  function derivedFor(sessionId) {
    return plainItems(panelDerived.filter((item) => item.session_id === sessionId));
  }

  // ---- Status panel --------------------------------------------------------

  // A child's "name · short id" line, with the server's compact pool label after it when the child runs on a pool.
  function childHead(child) {
    const head = child.name + ' · ' + child.session_id.slice(0, 8);
    return child.backend_label ? head + ' · ' + child.backend_label : head;
  }

  // The descendants' items, grouped by session: one header per session, its
  // items under it with their contexts folded. A session with no items shows no group.
  function childrenRow() {
    const row = statusRow('children');
    row.appendChild(labelSpan('In child sessions'));
    const column = document.createElement('div');
    column.className = 'min-w-0 flex-1 space-y-2';
    for (const child of panelDescendants) {
      const group = document.createElement('div');
      group.className = 'space-y-1';
      const header = textSpan('text-slate-400', childHead(child));
      header.dataset.childGroup = child.session_id;
      group.appendChild(header);
      const notice = headerNotices.get(child.session_id);
      if (notice) group.appendChild(textSpan('text-amber-200', notice));
      const open = plainItems(child.waiting);
      for (const item of open) group.appendChild(childItem(item, child.session_id));
      for (const item of derivedFor(child.session_id)) group.appendChild(childItem(item, child.session_id));
      if (open.length || derivedFor(child.session_id).length) column.appendChild(group);
    }
    row.appendChild(column);
    return row;
  }

  function childNowItem(row) {
    const el = document.createElement('div');
    el.className = 'flex gap-2 break-words text-slate-200';
    el.dataset.childNowItem = 'true';
    el.appendChild(textSpan('min-w-0', childHead(row) + ': ' + row.now));
    const updated = textSpan('whitespace-nowrap text-slate-400', 'updated ' + relativeTime(row.updated_at));
    updated.dataset.statusUpdated = row.updated_at;
    el.appendChild(updated);
    el.appendChild(openLink('/?session=' + encodeURIComponent(row.session_id)));
    return el;
  }

  // The open direct children's Now, one row each.
  function childrenNowRow() {
    const row = statusRow('children-now');
    row.appendChild(labelSpan(`Child sessions' Now`));
    const column = document.createElement('div');
    column.className = 'min-w-0 flex-1 space-y-1';
    for (const child of panelChildren) column.appendChild(childNowItem(child));
    row.appendChild(column);
    return row;
  }

  // The Waiting on you row: the session's items, each with its context open, then the merged login rows.
  // storedItems holds every stored item, login items included, so a pending click still finds its item.
  function waitingRow(storedItems, derivedItems, loginRows) {
    const waiting = statusRow('waiting');
    const heading = document.createElement('div');
    // At desktop width the heading is a child of the flex row, which would stretch it to the row's height and centre
    // the label on the middle item. self-start keeps it at its own height, so the label sits level with the first item.
    // Its column stacks the Consolidate control under the label; a phone draws that control on the label's line.
    heading.className = platform.isMobile ? 'flex items-center gap-2' : 'flex flex-col items-start self-start';
    heading.appendChild(labelSpan('Waiting on you'));
    const hasItems = storedItems.length > 0 || derivedItems.length > 0 || loginRows.length > 0
      || panelDescendants.some((child) => child.waiting.length > 0);
    const consolidate = StatusShortcuts.listControls(panelSessionId, hasItems);
    if (consolidate) heading.appendChild(consolidate);
    const controls = document.createElement('div');
    controls.className = 'flex items-center gap-2 text-xs';
    controls.dataset.waitingHeaderControls = 'true';
    const currentIds = storedItems.map((item) => item.item_id);
    // A click whose item has left the list has no row now, so its checkbox stays here until its window closes.
    for (const entry of pendingForSession(panelSessionId)) {
      if (currentIds.includes(entry.itemId) || entry.undo.sending) continue;
      controls.appendChild(doneCheckbox(entry, false));
      controls.appendChild(textSpan('text-slate-400', DONE_LABEL));
    }
    if (panelHeaderNotice) controls.appendChild(textSpan('text-amber-200', panelHeaderNotice));
    heading.appendChild(controls);
    waiting.appendChild(heading);
    const column = document.createElement('div');
    column.className = 'min-w-0 flex-1 space-y-1 status-waiting-column';
    for (const node of StatusShortcuts.targetStrips('list', panelSessionId)) column.appendChild(node);
    const plain = plainItems(storedItems);
    const orphans = StatusShortcuts.orphanReplies(panelSessionId);
    // "Nothing" is a fact about the status, so an unread status draws none.
    if (panelAnswered && !plain.length && !derivedItems.length && !loginRows.length && !orphans.length) {
      const nothing = textSpan('text-slate-400', 'Nothing');
      nothing.dataset.waitingEmpty = 'true';
      column.appendChild(nothing);
    }
    for (const item of plain) column.appendChild(waitingItem(item, panelSessionId, true));
    for (const node of orphans) column.appendChild(node);
    for (const item of derivedItems) column.appendChild(waitingItem(item, panelSessionId, false));
    for (const row of loginRows) column.appendChild(loginItem(row));
    for (const entry of pendingForSession(panelSessionId)) {
      if (!entry.undo.sending) column.appendChild(undoStrip(entry));
    }
    waiting.appendChild(column);
    return waiting;
  }

  // The row an empty Status view shows. The toggle's one word names no subject, and the pane is
  // otherwise blank at both widths, so the row names what the view reports and what fills it. The
  // Waiting on you row also carries a host wait the server derives, so the note claims no report
  // for that row.
  function noStatusRow() {
    const row = noteRow('none', 'No status yet.',
      ` The session's Goal and Now appear here once it reports them, and Waiting on you lists the items waiting on you.`);
    row.children[0].dataset.statusNoneNote = 'true';
    return row;
  }

  // A muted line that leads with what happened to the read or to the status.
  function noteRow(kind, lead, rest) {
    const row = statusRow(kind);
    const line = document.createElement('p');
    line.className = 'min-w-0 break-words text-slate-400';
    const bold = document.createElement('b');
    bold.textContent = lead;
    line.appendChild(bold);
    line.appendChild(textSpan('', rest));
    row.appendChild(line);
    return row;
  }

  function statusPanelBody(el) {
    StatusShortcuts.observe(panelSessionId, panelStatus, panelDescendants);
    if (panelReadFailed) {
      el.appendChild(noteRow('read-failed', READ_FAILED_TEXT, ' Trying again in a few seconds.'));
    } else if (!panelAnswered && panelLoadingDue) {
      el.appendChild(noteRow('loading', LOADING_TEXT, ''));
    }
    if (!panelStatus) {
      if (panelAnswered) {
        el.appendChild(goalNotWrittenRow());
        el.appendChild(noStatusRow());
      }
      const held = derivedFor(panelSessionId);
      const hasItemRows = held.length || panelLogins.length || pendingForSession(panelSessionId).length
        || panelHeaderNotice || StatusShortcuts.hasOpenReply(panelSessionId);
      if (hasItemRows) {
        el.appendChild(waitingRow([], held, panelLogins));
      }
    } else {
      // The Goal row always leads: the stored Goal, or the muted not-written label while none is stored.
      if (panelStatus.goal) el.appendChild(goalRow(panelStatus.goal));
      else el.appendChild(goalNotWrittenRow());
      if (panelStatus.remaining.length) el.appendChild(remainingRow(panelStatus.remaining));
      el.appendChild(nowRow(panelStatus));
      el.appendChild(waitingRow(panelStatus.waiting, derivedFor(panelSessionId), panelLogins));
    }
    if (panelDescendants.some((child) => plainItems(child.waiting).length
      || derivedFor(child.session_id).length)) el.appendChild(childrenRow());
    if (panelChildren.length) el.appendChild(childrenNowRow());
  }

  // The panel redraws on every status update, and the badge and the sidebar mark follow the same state. The panel
  // may be hidden while Status is not selected. Its content stays current, so selecting it shows the newest state.
  // A redraw replaces every control of the panel, so a control replaced between a pointer's press and its release gets
  // no click, and a reply box's typing would be replaced with it. A redraw that arrives while a reason holds it waits
  // for the reason to end (see scheduleHeldRedraw, and StatusShortcuts.typingInReply for the reply box).
  let panelPresses = 0;
  let redrawWaiting = false;

  // The reasons that hold the redraw: a primary press on the panel that has not ended, and the reader typing in a reply
  // box. A page that becomes hidden ends the typing reason, since its focus leaves the page.
  function isPanelHeld() {
    return panelPresses > 0 || StatusShortcuts.typingInReply();
  }

  function renderPanel() {
    if (isPanelHeld()) {
      redrawWaiting = true;
      return;
    }
    redrawWaiting = false;
    const view = document.getElementById(VIEW_ID);
    if (view) {
      clearChildren(view);
      if (pageIsOffline()) view.innerHTML = offlinePanelMark();
      else if (panelSessionId) statusPanelBody(view);
    }
    renderWaitingBadge();
    syncSidebarWaitingFact();
  }

  // The login asks the shown session holds: the merged login rows with a derived source of its own, and its derived
  // host waits that no login row carries (they link the /host-auth page itself). A session below holds its own.
  function heldLoginRows() {
    return panelLogins.filter((row) => row.sources.some(
      (source) => source.kind !== 'session' && source.session_id === panelSessionId));
  }

  function heldHostWaits() {
    return derivedFor(panelSessionId).filter((item) => item.link === '/host-auth');
  }

  // The session's own stored items whose done box does not read checked.
  function uncheckedStored() {
    if (!panelStatus) return [];
    return panelStatus.waiting.filter((item) => !itemChecked(panelSessionId, item.item_id, item.answered));
  }

  // Whether the session's sidebar mark shows: an unchecked stored item that is no login row, or a login ask it holds.
  function hasUncheckedWaiting() {
    return plainItems(uncheckedStored()).length > 0 || heldLoginRows().length > 0 || heldHostWaits().length > 0;
  }

  // The shown session's sidebar mark follows its done boxes: checking the last item clears the mark where it was
  // checked, unless a login ask still waits, and unchecking one inside the undo window brings it back. Every other row
  // follows the status poll. Before the first good read the page knows nothing to report.
  function syncSidebarWaitingFact() {
    if (!panelSessionId || !panelAnswered) return;
    globalThis.Sidebar.reportWaitingCheckState(panelSessionId, hasUncheckedWaiting());
  }

  // The toggle option's waiting count holds this session's own stored Waiting on you items whose done box does not read
  // checked (itemChecked, the rule the box and the sidebar mark follow), and each login ask it holds, once: a login an
  // unchecked stored item names is already counted. A child session's waiting items show in the Status view's child
  // rows. Hidden at 0 and when the page shows no manager session. Until the first good read the
  // count is unknown, so its place shows that read's sign instead (firstReadSign).
  function renderWaitingBadge() {
    const badge = document.getElementById(BADGE_ID);
    if (!badge) return;
    let count = 0;
    if (panelSessionId) {
      const stored = uncheckedStored();
      const counted = new Set(stored.map((item) => item.login_target));
      count = stored.length + heldHostWaits().length
        + heldLoginRows().filter((row) => !counted.has(row.login)).length;
    }
    const sign = firstReadSign();
    badge.textContent = sign ? sign.mark : count ? String(count) : '';
    badge.classList.toggle('hidden', !sign && !count);
    // The mark says nothing aloud by itself. As an image it takes a name, which the button's own name includes.
    for (const [name, value] of [['role', 'img'], ['aria-label', sign?.text], ['title', sign?.text]]) {
      if (sign) badge.setAttribute(name, value);
      else badge.removeAttribute(name);
    }
  }

  // The sign of a first read that failed, or that still runs after LOADING_NOTE_MS. Null once a read succeeded, on the
  // offline page and when the page shows no manager session.
  function firstReadSign() {
    if (!panelSessionId || panelAnswered || pageIsOffline()) return null;
    if (panelReadFailed) return {mark: '!', text: READ_FAILED_TEXT};
    return panelLoadingDue ? {mark: '\u2026', text: LOADING_TEXT} : null;
  }

  // A response for a session the page no longer shows, or one overtaken by a
  // later GET, is dropped. Only this endpoint supplies item_id/answered.
  function applyStatus(body) {
    panelAnswered = true;
    panelReadFailed = false;
    panelStatus = body.web_status;
    panelDescendants = body.descendants;
    panelChildren = body.children;
    panelDerived = body.derived_waiting;
    panelLogins = body.login_waiting;
    renderPanel();
  }

  async function fetchStatus(sessionId) {
    if (pageIsOffline()) return;
    try {
      await fetchStatusForAction(sessionId);
    } catch (err) {
      console.error('web status fetch failed:', err);
    }
  }

  // Points the panel at a session, or at none, with nothing read yet: the earlier session's answer, timers and
  // failure end here.
  function resetPanel(sessionId) {
    panelSessionId = sessionId;
    panelStatus = null;
    panelDescendants = [];
    panelChildren = [];
    panelDerived = [];
    panelLogins = [];
    panelHeaderNotice = headerNotices.get(sessionId) || '';
    panelAnswered = false;
    panelReadFailed = false;
    panelLoadingDue = false;
    clearTimeout(loadingTimer);
    clearTimeout(retryTimer);
  }

  // Session open loads the status tree from the server. Whether the panel shows
  // comes from the session's remembered view choice (chat/for-you.js applyChatView).
  function openSessionStatusPanel(session) {
    if (!Chat.ForYou.isManagerSession(session)) {
      clearSessionStatusPanel();
      return;
    }
    resetPanel(session.id);
    loadingTimer = setTimeout(() => {
      panelLoadingDue = true;
      if (!panelAnswered) renderPanel();
    }, LOADING_NOTE_MS);
    renderPanel();
    fetchStatus(session.id);
  }

  function clearSessionStatusPanel() {
    resetPanel(null);
    renderPanel();
  }

  // The push announces a change; the endpoint supplies the authoritative list and
  // its item ids and answered marks.
  function observeWebStatusMessages(messages) {
    if (!panelSessionId) return;
    if (messages.some((msg) => msg.role === 'web_status')) fetchStatus(panelSessionId);
  }

  // Either session's status change refreshes all status data for this tree. The read it starts is returned, so a
  // click that waits for the status to show its sent mark can wait for the read.
  function refreshSessionStatusPanel() {
    return panelSessionId ? fetchStatus(panelSessionId) : null;
  }

  // A primary-button pointer pressed on the panel holds the redraw until that press ends (StatusShortcuts.followPress:
  // a mouse or pen release, a touch tap's click or its fallback wait, a pointer cancel, a window blur, a hidden
  // page). A press that starts elsewhere holds nothing, and so does a press of another button, which sends no click
  // and whose release a context menu may take.
  function scheduleHeldRedraw() {
    if (!redrawWaiting || isPanelHeld()) return;
    setTimeout(() => {
      if (redrawWaiting && !isPanelHeld()) renderPanel();
    }, 0);
  }

  document.addEventListener('pointerdown', (event) => {
    if (event.button !== 0) return;
    const view = document.getElementById(VIEW_ID);
    if (!view || !view.contains(event.target)) return;
    panelPresses += 1;
    StatusShortcuts.followPress(event.pointerId, event.pointerType, () => {
      panelPresses -= 1;
      scheduleHeldRedraw();
    });
  }, true);

  // A hidden page ends a reply box's typing hold (StatusShortcuts.typingInReply) while the box keeps the focus, so no
  // blur releases the redraw it held: run it here.
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) scheduleHeldRedraw();
  });

  // A socket that connects again says the server answers: a failed read is repeated at once.
  document.addEventListener('charliebot:client-socket-open', () => {
    if (panelReadFailed) refreshSessionStatusPanel();
  });

  // A fold-out or rotation changes the platform layout, so redraw the panel.
  platform.onChange(renderPanel);

  // The Status view shows the offline label while the page is offline and loads once it is back.
  window.addEventListener('offline', renderPanel);
  window.addEventListener('online', () => {
    renderPanel();
    refreshSessionStatusPanel();
  });

  StatusShortcuts.wire({
    render: renderPanel,
    refresh: refreshSessionStatusPanel,
    release: scheduleHeldRedraw,
    markReplied: markRepliedItem,
    read: fetchStatusForAction,
  });

  Chat.wire({
    openSessionStatusPanel,
    clearSessionStatusPanel,
    observeWebStatusMessages,
    refreshSessionStatusPanel,
    statusItemChecked: itemChecked,
  });

})();
