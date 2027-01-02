// ---------------------------------------------------------------------------
// Status shortcut buttons: the one-click requests of the Status view
// ---------------------------------------------------------------------------
// Each own Waiting on you item carries Reply, Explain and Rewrite, the list carries Consolidate, and the Now line
// carries Update. Every label and request sentence comes from the shortcut table (reply_shortcuts.js), read per target,
// so this file writes no sentence. A click waits the five-second undo window, then posts one click message to the
// session: the header, a reference line that names the target (one item, the whole list or the status), and two answer
// lines, the button's label and its request. The server marks an item answered by its Done or Reply click and
// sent by its click record; a Done or Reply record stays through a click that closes nothing. A Reply also closes its
// item on the page at once (finishReply). The Done click of the ✓ box uses this file's undo window and post too, so
// every Status click takes one path.
// A primary press on a strip's Undo holds that click's send while the press is down, and the send goes out once the
// press ends if the window has closed (followPress, startUndoableSend).
//
// Reply is the one control that takes a typed answer. Its box opens under the item, and Send posts at once through the
// same post: the label Reply, then the typed text as the answer. A reply has no undo window. An accepted reply closes
// its item, and a failed one leaves the item open with its text in the box. After a network error the status is read
// again, since the server may have stored the reply; a next Send of the same text repeats the request id, so the
// server stores it once.
//
// The status panel (chat/status-panel.js) draws these controls through the calls below and redraws through the hooks
// it wires. A Consolidate or Update sent mark lives in the open page only, so a reload brings back plain buttons.
(function() {
  const CLICK_HEADER = '[Status · Waiting on you]';
  const UNDO_MS = 5000;
  // The wait a touch press's click gets after its release, before the press ends without one (see followPress).
  const TOUCH_CLICK_WAIT_MS = 300;
  const BUTTON_CLASS = 'inline-flex h-5 shrink-0 items-center whitespace-nowrap rounded border border-slate-600 ' +
    'px-1.5 text-xs text-slate-200 hover:bg-slate-800 disabled:cursor-not-allowed disabled:opacity-40';
  // The order an item's buttons sit in, by label, as the approved look draws them. A row the list does not name sorts
  // first, so a take off button would lead. Reply is not a table row: it leads every own item's buttons by itself.
  const ITEM_ORDER = ['Explain', 'Rewrite'];
  // The label a reply's click carries: the server records it as the item's latest click, as it does the table's labels.
  const REPLY_LABEL = 'Reply';
  const REPLY_SEND_CLASS = 'inline-flex h-5 shrink-0 items-center whitespace-nowrap rounded border border-blue-500 ' +
    'bg-blue-600 px-1.5 text-xs text-white hover:bg-blue-500 disabled:cursor-not-allowed disabled:opacity-40';
  const REPLY_INPUT_CLASS = 'block w-full bg-slate-800 border border-slate-600 rounded px-2 py-1 text-sm ' +
    'text-slate-200 resize-none focus:outline-none focus:border-blue-500 placeholder-slate-500';
  // What a whole-list or whole-status click's undo strip names. An item's strip names the item's own text.
  const STRIP_SUBJECT = {
    list: 'all Waiting on you items',
    status: 'this session\'s Status',
  };

  // The clicks still in their undo window or their post, by button key.
  const pending = new Map();
  // The notice a failed click left, by button key.
  const notices = new Map();
  // The Consolidate and Update marks of this page, by button key, each with the state its message was sent with.
  const sentMarks = new Map();
  // Per session, the item ids its Status showed at the last read: its own list, and its whole list with the children's.
  const shown = new Map();
  // The status panel's redraw, its status read and its release of a held redraw, set by wire().
  let hooks = null;
  // The open reply boxes, by button key: the session, the item as the reader saw it when the box opened, and the text
  // typed so far. A redraw draws each box from its draft, so the text outlives every redraw.
  const replyDrafts = new Map();
  // The replies whose post is under way, by button key. Their Reply button reads greyed until the post settles.
  const replySending = new Set();
  // The box that the next redraw puts the cursor in, by button key.
  let replyFocusKey = null;

  // A button's key: its session, its target, its item (null for the list and the status) and its label.
  function buttonKey(sessionId, kind, itemId, label) {
    return JSON.stringify([sessionId, kind, itemId, label]);
  }

  // The reference line a click names: one of the session's items, its whole Waiting on you list, or its status.
  function referenceFor(kind, sessionId, item) {
    if (kind === 'item') {
      return 'Waiting on you · session ' + sessionId + ' · item ' + item.item_id + ' · since ' + item.since;
    }
    if (kind === 'list') return 'Waiting on you · session ' + sessionId + ' · whole list';
    return 'Status · session ' + sessionId;
  }

  // One Status click's post: one click message to the session, with the header and the target's reference line. A
  // reply other than 202 is an error, and the post never retries. keepalive is true only when a page leave flushed it.
  async function postClick(sessionId, kind, item, answers, requestId, keepalive) {
    const reference = referenceFor(kind, sessionId, item);
    const content = buildClickMessage(CLICK_HEADER, [{reference, answer: answers}]);
    const response = await fetch('/api/chat/' + encodeURIComponent(sessionId) + '/message', {
      method: 'POST',
      headers: {'Content-Type': 'application/json'},
      credentials: 'same-origin',
      keepalive,
      body: JSON.stringify({content, uploaded_files: [], request_id: requestId}),
    });
    if (response.status !== 202) {
      throw Object.assign(new Error('HTTP ' + response.status), {httpStatus: response.status});
    }
  }

  // The press a pointer makes, from its primary-button pointerdown to its end. It serves the status panel's redraw hold
  // and each Undo control's send hold alike. A mouse or pen press ends one task after its release, so a click that the
  // release dispatches runs first. A touch press ends at its click, or TOUCH_CLICK_WAIT_MS after its release when no
  // click comes, since a touch tap's click follows touchend in a later task. A pointer cancel, a window blur and a
  // hidden page end the press at once, since no release reaches the page for them. onEnd runs once.
  function followPress(pointerId, pointerType, onEnd) {
    let timer = null;
    let released = false;
    function settle(ms) {
      clearTimeout(timer);
      timer = setTimeout(end, ms);
    }
    function end() {
      clearTimeout(timer);
      document.removeEventListener('pointerup', onUp, true);
      document.removeEventListener('pointercancel', onCancel, true);
      document.removeEventListener('click', onClick, true);
      document.removeEventListener('visibilitychange', onVisibility, true);
      window.removeEventListener('blur', end);
      onEnd();
    }
    function onUp(event) {
      if (event.pointerId !== pointerId) return;
      released = true;
      settle(pointerType === 'touch' ? TOUCH_CLICK_WAIT_MS : 0);
    }
    function onCancel(event) {
      if (event.pointerId === pointerId) end();
    }
    function onClick() {
      if (released) settle(0);
    }
    function onVisibility() {
      if (document.hidden) end();
    }
    document.addEventListener('pointerup', onUp, true);
    document.addEventListener('pointercancel', onCancel, true);
    document.addEventListener('click', onClick, true);
    document.addEventListener('visibilitychange', onVisibility, true);
    window.addEventListener('blur', end);
  }

  // The one delayed send: the message waits UNDO_MS for Undo, then post runs once. A primary press on Undo holds the
  // send while the press is down: a window that closes under the press waits for the press to end, and a press that
  // ends after the window closed sends at once. Undo's click cancels the send before its press ends. Leaving the page
  // or tearing down the session view flushes the open window at once, held or not, instead of cancelling it, so a
  // reader who leaves does not lose the send. post receives `{keepalive}`, true only on a leave flush. The handle's
  // sent promise settles with post's result, or with null when cancel() wins the window; cancel() returns false once
  // post has begun.
  function startUndoableSend(post) {
    let state = 'undo';
    let holds = 0;
    let due = false;
    let resolveSent = null;
    let rejectSent = null;
    const sent = new Promise((resolve, reject) => {
      resolveSent = resolve;
      rejectSent = reject;
    });
    function flushOnLeave() {
      if (state !== 'undo') return;
      clearTimeout(timer);
      run(true);
    }
    function removeLeaveListeners() {
      window.removeEventListener('pagehide', flushOnLeave);
      document.removeEventListener('charliebot:session-view-teardown', flushOnLeave);
    }
    function run(keepalive) {
      state = 'sending';
      removeLeaveListeners();
      (async () => post({keepalive}))().then(resolveSent, rejectSent);
    }
    function cancel() {
      if (state !== 'undo') return false;
      state = 'cancelled';
      clearTimeout(timer);
      removeLeaveListeners();
      resolveSent(null);
      return true;
    }
    function windowClosed() {
      if (holds > 0) due = true;
      else run(false);
    }
    function pressEnded() {
      holds -= 1;
      if (holds === 0 && due && state === 'undo') run(false);
    }
    // Only a primary press holds the send, and only while the window is open.
    function holdPress(event) {
      if (event.button !== 0 || state !== 'undo') return;
      holds += 1;
      followPress(event.pointerId, event.pointerType, pressEnded);
    }
    window.addEventListener('pagehide', flushOnLeave);
    document.addEventListener('charliebot:session-view-teardown', flushOnLeave);
    const timer = setTimeout(windowClosed, UNDO_MS);
    return {
      sent,
      cancel,
      holdPress,
      get sending() { return state === 'sending'; },
    };
  }

  // The strip a click shows while its undo window is open: its text names the click, and Undo cancels it. A primary
  // press on Undo holds the click's send through the handle.
  function undoStrip(text, onUndo, send) {
    const strip = document.createElement('div');
    strip.className = 'flex flex-wrap items-center gap-2 rounded border border-amber-700 px-2 py-1 text-xs';
    strip.dataset.undoStrip = 'true';
    const label = document.createElement('span');
    label.className = 'min-w-0 break-words text-amber-200';
    label.textContent = text;
    const undo = document.createElement('button');
    undo.type = 'button';
    undo.className = 'shrink-0 whitespace-nowrap text-blue-400 hover:text-blue-300';
    undo.textContent = 'Undo';
    undo.dataset.undoClick = 'true';
    undo.onclick = onUndo;
    undo.addEventListener('pointerdown', (event) => send.holdPress(event));
    strip.appendChild(label);
    strip.appendChild(undo);
    return strip;
  }

  // A notice a failed click left, under the control or item it belongs to.
  function noticeNode(text) {
    const node = document.createElement('span');
    node.className = 'block text-slate-400';
    node.dataset.shortcutNotice = 'true';
    node.textContent = text;
    return node;
  }

  // The sent mark of an item's latest click: the label and how long ago it went out. It replaces that label's button.
  function sentMark(label, at) {
    const mark = document.createElement('span');
    mark.className = 'inline-flex h-5 shrink-0 items-center whitespace-nowrap rounded border border-blue-500 px-1.5 ' +
      'text-xs text-blue-300';
    mark.dataset.sentMark = label;
    mark.textContent = at ? label + ' sent · ' + sentAgo(at) : label + ' sent';
    return mark;
  }

  // The age of a sent click in the shortest words that name it.
  function sentAgo(at) {
    const minutes = Math.floor(Math.max(0, Date.now() - Date.parse(at)) / 60000);
    if (minutes < 1) return 'just now';
    if (minutes < 60) return minutes + 'm ago';
    const hours = Math.floor(minutes / 60);
    return hours < 24 ? hours + 'h ago' : Math.floor(hours / 24) + 'd ago';
  }

  // A shortcut button. A disabled one is greyed: its click waits in its undo window or its post, or it reads as a mark.
  function shortcutButton(label, text, disabled, onClick) {
    const button = document.createElement('button');
    button.type = 'button';
    button.className = BUTTON_CLASS;
    button.textContent = text;
    button.dataset.shortcutLabel = label;
    button.disabled = disabled;
    button.onclick = onClick;
    return button;
  }

  // The click the button starts: the table row's label and request for the target, and the item it names.
  function clickEntry(kind, row, sessionId, item) {
    return {
      key: buttonKey(sessionId, kind, item ? item.item_id : null, row.label),
      kind,
      sessionId,
      itemId: item ? item.item_id : null,
      since: item ? item.since : null,
      text: item ? item.text : null,
      label: row.label,
      sentence: row[kind],
      clickMs: 0,
      undo: null,
      snapshot: null,
    };
  }

  function requestIdFor(entry) {
    return 'status-shortcut-' + entry.sessionId + '-' + entry.clickMs + '-' + entry.label;
  }

  // The shortcut click's post: an item click the Status no longer lists goes out as no message.
  async function postShortcut(entry, {keepalive}) {
    if (entry.kind === 'item' && !shownFor(entry.sessionId).own.has(entry.itemId)) {
      throw new Error('the item changed before the send');
    }
    entry.snapshot = shownFor(entry.sessionId);
    hooks.render();
    const item = entry.kind === 'item' ? {item_id: entry.itemId, since: entry.since} : null;
    await postClick(entry.sessionId, entry.kind, item, [entry.label, entry.sentence], requestIdFor(entry), keepalive);
  }

  // The post settled. A failure leaves a notice. A sent Consolidate or Update leaves its mark, since the status has no
  // field for it. Then the status is read again, so an item's sent mark shows, and the button is released.
  async function finishClick(entry, postError) {
    if (postError) {
      notices.set(entry.key, 'Not sent: ' + postError.message);
    } else if (entry.kind !== 'item') {
      sentMarks.set(entry.key, {sessionId: entry.sessionId, kind: entry.kind, snapshot: entry.snapshot});
    }
    await hooks.refresh();
    pending.delete(entry.key);
    hooks.render();
  }

  // The one click path of the shortcut buttons: the click waits its undo window, then posts. A click whose button is
  // already pending does nothing.
  function startClick(entry) {
    if (pending.has(entry.key)) return;
    notices.delete(entry.key);
    entry.clickMs = Date.now();
    entry.undo = startUndoableSend((options) => postShortcut(entry, options));
    pending.set(entry.key, entry);
    entry.undo.sent.then(
      (posted) => {
        // A cancelled click has already left pending, in cancelClick.
        if (posted !== null) finishClick(entry, null);
      },
      (err) => finishClick(entry, err),
    );
    hooks.render();
  }

  function cancelClick(key) {
    const entry = pending.get(key);
    if (!entry) return;
    entry.undo.cancel();
    pending.delete(key);
    hooks.render();
  }

  // The undo strip of one open click, named by its label and its subject.
  function stripFor(entry) {
    const subject = entry.kind === 'item' ? entry.text : STRIP_SUBJECT[entry.kind];
    return undoStrip('Sending ' + entry.label + ': ' + subject, () => cancelClick(entry.key), entry.undo);
  }

  // The undo strips of the open clicks that match a test, in the order they were started.
  function openStrips(matches) {
    return [...pending.values()].filter((entry) => matches(entry) && !entry.undo.sending).map(stripFor);
  }

  // The item ids the panel's last status read of a session showed. observe() sets them before any row is drawn.
  function shownFor(sessionId) {
    return shown.get(sessionId);
  }

  // The status the panel read, before it draws the rows. A null status leaves the sent marks alone and shows nothing.
  // A mark clears when an id it was sent with has left the list, and an Update mark also when the Now changed.
  function observe(sessionId, status, descendants) {
    if (!status) {
      shown.set(sessionId, {own: new Set(), listed: new Set(), now: null});
      return;
    }
    const own = new Set(status.waiting.map((item) => item.item_id));
    const listed = new Set([...own, ...descendants.flatMap((child) => child.waiting.map((item) => item.item_id))]);
    shown.set(sessionId, {own, listed, now: status.now});
    // The chat bubbles name a clicked item by this text (chat/attachments.js).
    document.dispatchEvent(new CustomEvent('charliebot:status-items', {detail: status.waiting}));
    for (const [key, mark] of sentMarks) {
      if (mark.sessionId !== sessionId) continue;
      const left = [...mark.snapshot.listed].some((id) => !listed.has(id));
      const nowChanged = mark.kind === 'status' && mark.snapshot.now !== status.now;
      if (left || nowChanged) sentMarks.delete(key);
    }
  }

  // The buttons of a whole-list or whole-status target: one per table row that names it. A row whose click went out
  // shows its sent mark, a greyed button that reads "<label> sent".
  function targetButtons(kind, sessionId) {
    return replyShortcutsFor(kind).map((row) => {
      const key = buttonKey(sessionId, kind, null, row.label);
      const sent = sentMarks.has(key);
      const text = sent ? row.label + ' sent' : row.label;
      const onClick = () => startClick(clickEntry(kind, row, sessionId, null));
      return shortcutButton(row.label, text, sent || pending.has(key), onClick);
    });
  }

  // The notices a target draws. The list also draws an item's notice when the item has left the list, since the
  // notice then has no row of its own.
  function noticeNodes(sessionId, kind) {
    const nodes = [];
    for (const row of replyShortcutsFor(kind)) {
      const text = notices.get(buttonKey(sessionId, kind, null, row.label));
      if (text) nodes.push(noticeNode(text));
    }
    if (kind === 'list') {
      const own = shownFor(sessionId).own;
      for (const [key, text] of notices) {
        const [sid, target, itemId] = JSON.parse(key);
        if (sid === sessionId && target === 'item' && !own.has(itemId)) nodes.push(noticeNode(text));
      }
    }
    return nodes;
  }

  function controlBox(kind, nodes, className) {
    const box = document.createElement('div');
    box.className = className;
    box.dataset.shortcutTarget = kind;
    for (const node of nodes) box.appendChild(node);
    return box;
  }

  // The Consolidate control, drawn beside the Waiting on you label: its button when the list holds an item, and the
  // notices its clicks left. On a desktop it stacks under the label, a phone draws it on the label's line. Null when
  // neither applies.
  function listControls(sessionId, hasItems) {
    const nodes = [...(hasItems ? targetButtons('list', sessionId) : []), ...noticeNodes(sessionId, 'list')];
    if (!nodes.length) return null;
    const layout = platform.isMobile ? 'flex flex-wrap items-center gap-2' : 'mt-1 flex flex-wrap items-center gap-2';
    return controlBox('list', nodes, layout);
  }

  // The Update control, drawn after the Now line's update time.
  function nowControls(sessionId) {
    return controlBox('status', [...targetButtons('status', sessionId), ...noticeNodes(sessionId, 'status')],
      'ml-2 inline-flex flex-wrap items-center gap-2');
  }

  // One own item's buttons: Reply first when withReply is true (a login row has none), then one per table row that names
  // an item, Explain and Rewrite. The item's latest other click shows as its sent mark in place of that row's button.
  // The box is the item's actions box: each button and mark is as wide as its own label, and styles.css places the box
  // at the line's end or under the text, by the column's width. The status panel adds the Open link to the box.
  function itemButtons(sessionId, item, withReply) {
    const box = document.createElement('div');
    box.className = 'status-item-actions';
    box.dataset.shortcutTarget = 'item';
    if (withReply) box.appendChild(replyControl(sessionId, item));
    for (const row of itemRows()) {
      if (item.sent && item.sent.label === row.label) {
        box.appendChild(sentMark(row.label, item.sent.at));
        continue;
      }
      const key = buttonKey(sessionId, 'item', item.item_id, row.label);
      box.appendChild(shortcutButton(row.label, row.label, pending.has(key),
        () => startClick(clickEntry('item', row, sessionId, item))));
    }
    return box;
  }

  // The table rows that name an item, in the order the buttons sit in.
  function itemRows() {
    const rank = (row) => ITEM_ORDER.indexOf(row.label);
    return replyShortcutsFor('item').sort((a, b) => rank(a) - rank(b));
  }

  // What an item draws under its line: its open reply box, the undo strip of its open click, then the notices its
  // failed clicks and its failed reply left.
  function itemAfterLine(sessionId, item) {
    const nodes = openStrips((entry) => entry.kind === 'item' && entry.sessionId === sessionId
      && entry.itemId === item.item_id);
    const replyKey = buttonKey(sessionId, 'item', item.item_id, REPLY_LABEL);
    if (replyDrafts.has(replyKey)) nodes.unshift(replyBox(replyKey));
    for (const label of [REPLY_LABEL, ...itemRows().map((row) => row.label)]) {
      const text = notices.get(buttonKey(sessionId, 'item', item.item_id, label));
      if (text) nodes.push(noticeNode(text));
    }
    return nodes;
  }

  // The Reply control of one own item: its button, greyed while its box is open or its post is under way, or the sent
  // mark of a reply that went out. The mark replaces the button until the item's click record changes.
  function replyControl(sessionId, item) {
    if (item.sent && item.sent.label === REPLY_LABEL) return sentMark(REPLY_LABEL, item.sent.at);
    const key = buttonKey(sessionId, 'item', item.item_id, REPLY_LABEL);
    const busy = replyDrafts.has(key) || replySending.has(key);
    return shortcutButton(REPLY_LABEL, REPLY_LABEL, busy, () => openReply(key, sessionId, item));
  }

  // Opens an item's reply box, empty, with the cursor in it. The draft keeps the item as the reader sees it now, so a
  // send still names it after the item has left the Status.
  function openReply(key, sessionId, item) {
    notices.delete(key);
    replyDrafts.set(key, {sessionId, item: {item_id: item.item_id, since: item.since, text: item.text}, text: ''});
    replyFocusKey = key;
    hooks.render();
  }

  // Closes a reply box and discards its text.
  function closeReply(key) {
    replyDrafts.delete(key);
    hooks.render();
  }

  // Send: the message posts at once, with no undo window, and the post starts before this returns. The box closes and
  // its Reply button greys until the post settles. A failed post reopens the box with its text and leaves a notice. A
  // post that lands closes the item on the page at once, then reads the status again.
  function sendReply(key) {
    const draft = replyDrafts.get(key);
    // A box that Escape or Cancel closed while a held press kept it on screen has no draft: its text is discarded, so
    // its Send and Ctrl+Enter post nothing.
    if (!draft) return;
    const text = draft.text.trim();
    if (!text) return;
    replyDrafts.delete(key);
    notices.delete(key);
    replySending.add(key);
    hooks.render();
    // The draft of a failed send keeps its request: the same text repeats the id, and a changed text takes a new one.
    if (!draft.request || draft.request.text !== text) {
      const id = requestIdFor({sessionId: draft.sessionId, clickMs: Date.now(), label: REPLY_LABEL});
      draft.request = {text, id};
    }
    postClick(draft.sessionId, 'item', draft.item, [REPLY_LABEL, text], draft.request.id, false)
      .then(() => finishReply(key, draft, null), (err) => finishReply(key, draft, err));
  }

  // Whether the server holds a reply that closed this item. A read that fails answers no.
  async function closedByReply(draft) {
    try {
      const owner = await hooks.read(draft.sessionId);
      const waiting = owner.web_status ? owner.web_status.waiting : [];
      const item = waiting.find((candidate) => candidate.item_id === draft.item.item_id);
      return Boolean(item && item.answered && item.sent && item.sent.label === REPLY_LABEL);
    } catch (err) {
      console.error('web status read after a lost reply answer failed:', err);
      return false;
    }
  }

  // The reply's post settled. A failure puts the draft back, so the box reopens with its text, and leaves a notice.
  // A post that landed closes the item at once, then reads the status again; the Reply button stays greyed until that
  // read has applied.
  async function finishReply(key, draft, postError) {
    // A post with no HTTP status lost its answer on the network, so the reply may be stored.
    if (postError && !postError.httpStatus && await closedByReply(draft)) postError = null;
    if (postError) {
      replyDrafts.set(key, draft);
      replyFocusKey = key;
      notices.set(key, 'Not sent: ' + postError.message);
    } else {
      hooks.markReplied(draft.sessionId, draft.item.item_id);
      await hooks.refresh();
    }
    replySending.delete(key);
    hooks.render();
  }

  // The reply box under an item's line: the text field, Send and Cancel, and on a desktop the key hint. The field's text
  // is the draft's, so a redraw draws the same text. Ctrl+Enter or Meta+Enter sends, as the chat box does, and Escape
  // closes the box.
  function replyBox(key) {
    const draft = replyDrafts.get(key);
    const box = document.createElement('div');
    box.className = 'status-item-reply';
    box.dataset.shortcutTarget = 'reply';
    box.dataset.replyBox = draft.item.item_id;
    const input = document.createElement('textarea');
    input.rows = 2;
    input.className = REPLY_INPUT_CLASS;
    input.placeholder = 'Reply to this item...';
    input.setAttribute('aria-label', 'Reply to this item');
    input.dataset.replyInput = key;
    input.value = draft.text;
    const send = shortcutButton('Send', 'Send', !draft.text.trim(), () => sendReply(key));
    send.className = REPLY_SEND_CLASS;
    input.oninput = () => {
      draft.text = input.value;
      send.disabled = !input.value.trim();
    };
    // A key press of an input-method composition neither sends nor closes the box.
    input.onkeydown = (event) => {
      if (event.isComposing || event.keyCode === 229) return;
      if (event.key === 'Enter' && (event.ctrlKey || event.metaKey)) {
        event.preventDefault();
        sendReply(key);
      } else if (event.key === 'Escape') {
        event.preventDefault();
        closeReply(key);
      }
    };
    // The field has lost the focus, so a redraw that waited for it may run.
    input.onblur = () => hooks.release();
    const row = document.createElement('div');
    row.className = 'status-item-reply-row';
    row.appendChild(send);
    row.appendChild(shortcutButton('Cancel', 'Cancel', false, () => closeReply(key)));
    if (!platform.isMobile) {
      const hint = document.createElement('span');
      hint.className = 'text-slate-400';
      hint.textContent = 'Ctrl+Enter to send · Esc to cancel';
      row.appendChild(hint);
    }
    box.appendChild(input);
    box.appendChild(row);
    if (replyFocusKey === key) {
      replyFocusKey = null;
      queueMicrotask(() => {
        input.focus();
        input.setSelectionRange(input.value.length, input.value.length);
      });
    }
    return box;
  }

  // The reply box of each open draft whose item is absent from the Status, under the list. The item's text as the reader
  // saw it names the box, so its send still names the item. A failed send's notice shows under the list too.
  function orphanReplies(sessionId) {
    const own = shownFor(sessionId).own;
    const nodes = [];
    for (const [key, draft] of replyDrafts) {
      if (draft.sessionId !== sessionId || own.has(draft.item.item_id)) continue;
      const wrap = document.createElement('div');
      wrap.className = 'space-y-1';
      const label = document.createElement('span');
      label.className = 'block break-words text-slate-400';
      label.textContent = draft.item.text;
      wrap.appendChild(label);
      wrap.appendChild(replyBox(key));
      nodes.push(wrap);
    }
    return nodes;
  }

  // Whether a session has an open reply box, whether or not its item is still in the Status.
  function hasOpenReply(sessionId) {
    return [...replyDrafts.values()].some((draft) => draft.sessionId === sessionId);
  }

  // Whether the page holds reply text of any session: an open box, or a reply whose post is under way. Both live only
  // in this page, so a navigation loses them.
  function holdsReplyText() {
    return replyDrafts.size > 0 || replySending.size > 0;
  }

  // Whether the reader types in a reply box now: the box has the focus and the page is in view. The status panel holds
  // its redraw while this is true.
  function typingInReply() {
    const active = document.activeElement;
    return !document.hidden && Boolean(active && active.dataset && replyDrafts.has(active.dataset.replyInput));
  }

  // The undo strips of one whole-list or whole-status target's open clicks.
  function targetStrips(kind, sessionId) {
    return openStrips((entry) => entry.kind === kind && entry.sessionId === sessionId);
  }

  // The status panel's wiring: its redraw; its status read, which resolves once the read has applied; the release that
  // runs a redraw held for a reply box once the box loses the focus; the close of a replied item on the page; and the
  // read of one session's status that returns the answer and throws on failure.
  function wire(panelHooks) {
    hooks = panelHooks;
  }

  globalThis.StatusShortcuts = {
    wire,
    observe,
    listControls,
    nowControls,
    itemButtons,
    itemAfterLine,
    orphanReplies,
    hasOpenReply,
    holdsReplyText,
    typingInReply,
    targetStrips,
    undoStrip,
    startUndoableSend,
    followPress,
    postClick,
    referenceFor,
  };
})();
