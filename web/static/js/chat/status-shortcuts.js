// ---------------------------------------------------------------------------
// Status shortcut buttons: the one-click requests of the Status view
// ---------------------------------------------------------------------------
// Each own Waiting on you item carries Explain and Rewrite, the list carries Consolidate, and the Now line carries
// Update. Every label and request sentence comes from the shortcut table (reply_shortcuts.js), read per target, so this
// file writes no sentence. A click waits the five-second undo window, then posts one click message to the session: the
// header, a reference line that names the target (one item, the whole list or the status), and two answer lines, the
// button's label and its request. The server marks an item sent when its latest click carries another label. The
// Done click of the ✓ box uses this file's undo window and post too, so every Status click takes one path.
//
// The status panel (chat/status-panel.js) draws these controls through the calls below and redraws through the hooks
// it wires. A Consolidate or Update sent mark lives in the open page only, so a reload brings back plain buttons.
(function() {
  const CLICK_HEADER = '[Status · Waiting on you]';
  const UNDO_MS = 5000;
  const BUTTON_CLASS = 'inline-flex h-5 shrink-0 items-center whitespace-nowrap rounded border border-slate-600 ' +
    'px-1.5 text-xs text-slate-200 hover:bg-slate-800 disabled:cursor-not-allowed disabled:opacity-40';
  // The order an item's buttons sit in, by label, as the approved look draws them. A row the list does not name sorts
  // first, so a take off button would lead.
  const ITEM_ORDER = ['Explain', 'Rewrite'];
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
  // The status panel's redraw and the status read that follows a send, set by wire().
  let hooks = null;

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
    if (response.status !== 202) throw new Error('HTTP ' + response.status);
  }

  // The one delayed send: the message waits UNDO_MS for Undo, then post runs once. Leaving the page or tearing down
  // the session view flushes the open window at once instead of cancelling it, so a reader who leaves does not lose
  // the send. post receives `{keepalive}`, true only on a leave flush. The handle's sent promise settles with post's
  // result, or with null when cancel() wins the window; cancel() returns false once post has begun.
  function startUndoableSend(post) {
    let state = 'undo';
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
    window.addEventListener('pagehide', flushOnLeave);
    document.addEventListener('charliebot:session-view-teardown', flushOnLeave);
    const timer = setTimeout(() => run(false), UNDO_MS);
    return {
      sent,
      cancel,
      get sending() { return state === 'sending'; },
    };
  }

  // The strip a click shows while its undo window is open: its text names the click, and Undo cancels it.
  function undoStrip(text, onUndo) {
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
    return undoStrip('Sending ' + entry.label + ': ' + subject, () => cancelClick(entry.key));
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

  // The Explain and Rewrite buttons of one own item: one per table row that names an item. The item's latest other
  // click shows as its sent mark in place of that row's button. The box is the item's actions box: styles.css places
  // it at the line's end or under the text, by the column's width, and the status panel adds the Open link to it.
  function itemButtons(sessionId, item) {
    const box = document.createElement('div');
    box.className = 'status-item-actions';
    box.dataset.shortcutTarget = 'item';
    // Each item slot holds a button or the sent mark of its label, in one width (styles.css, status-item-slot), so the
    // sent mark does not move the slots after it.
    for (const row of itemRows()) {
      if (item.sent && item.sent.label === row.label) {
        const mark = sentMark(row.label, item.sent.at);
        mark.classList.add('status-item-slot');
        box.appendChild(mark);
        continue;
      }
      const key = buttonKey(sessionId, 'item', item.item_id, row.label);
      const button = shortcutButton(row.label, row.label, pending.has(key),
        () => startClick(clickEntry('item', row, sessionId, item)));
      button.classList.add('status-item-slot');
      box.appendChild(button);
    }
    return box;
  }

  // The table rows that name an item, in the order the buttons sit in.
  function itemRows() {
    const rank = (row) => ITEM_ORDER.indexOf(row.label);
    return replyShortcutsFor('item').sort((a, b) => rank(a) - rank(b));
  }

  // What an item draws under its line: the undo strip of its open click, then the notice its failed click left.
  function itemAfterLine(sessionId, item) {
    const nodes = openStrips((entry) => entry.kind === 'item' && entry.sessionId === sessionId
      && entry.itemId === item.item_id);
    for (const row of itemRows()) {
      const text = notices.get(buttonKey(sessionId, 'item', item.item_id, row.label));
      if (text) nodes.push(noticeNode(text));
    }
    return nodes;
  }

  // The undo strips of one whole-list or whole-status target's open clicks.
  function targetStrips(kind, sessionId) {
    return openStrips((entry) => entry.kind === kind && entry.sessionId === sessionId);
  }

  // The status panel's wiring: its redraw, and its status read, which resolves once the read has applied.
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
    targetStrips,
    undoStrip,
    startUndoableSend,
    postClick,
    referenceFor,
  };
})();
