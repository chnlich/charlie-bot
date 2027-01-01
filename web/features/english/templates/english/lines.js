(() => {
  const messages = document.getElementById('messages');
  const rows = new Map();
  const expanded = new Set();
  let session = SESSION_ID;

  function preservePosition(change) {
    const bottom = shouldAutoScroll(messages, 2);
    const anchor = bottom ? null : captureReadingPosition(messages);
    change();
    if (bottom) messages.scrollTop = messages.scrollHeight;
    else restoreReadingPosition(messages, anchor);
  }

  function buttonFor({event_id, en, why}) {
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'english-line max-w-[75%]';
    button.setAttribute('aria-expanded', String(expanded.has(event_id)));
    const parts = en.split('**');
    parts.forEach((part, index) => {
      if (index % 2 && index < parts.length - 1) {
        const strong = document.createElement('strong');
        strong.textContent = part;
        button.append(strong);
      } else {
        button.append(part);
      }
    });
    const reason = document.createElement('span');
    reason.textContent = why;
    button.append(reason);
    button.addEventListener('click', () => preservePosition(() => {
      if (!expanded.delete(event_id)) expanded.add(event_id);
      button.setAttribute('aria-expanded', String(expanded.has(event_id)));
    }));
    return button;
  }

  const selector = '[data-message-role="user"]';
  function paint(nodes = messages.querySelectorAll(selector)) {
    if (session !== SESSION_ID || !rows.size) return;
    const pending = [];
    for (const node of nodes) {
      const row = rows.get(node.dataset.messageId);
      if (row && !node.querySelector(':scope > .english-line')) pending.push([node, row]);
    }
    if (pending.length) preservePosition(() => {
      for (const [node, row] of pending) node.append(buttonFor(row));
    });
  }

  function selectSession() {
    if (session === SESSION_ID) return;
    session = SESSION_ID;
    rows.clear();
    expanded.clear();
  }

  async function reload() {
    selectSession();
    const id = session;
    if (!id) return;
    try {
      const response = await fetch('/api/sessions/' + encodeURIComponent(id) + '/english-lines', {cache: 'no-store'});
      if (!response.ok) throw new Error(String(response.status));
      const lines = await response.json();
      if (id !== SESSION_ID || id !== session) return;
      for (const row of lines) rows.set(row.event_id, row);
      paint();
    } catch {
      console.warn('Could not load English suggestions');
    }
  }

  new MutationObserver(changes => {
    if (!rows.size) return;
    const added = new Set();
    for (const change of changes) {
      if (change.type === 'attributes' && change.target.matches(selector)) added.add(change.target);
      for (const node of change.addedNodes) {
        if (node.nodeType !== Node.ELEMENT_NODE) continue;
        if (node.matches(selector)) added.add(node);
        else for (const child of node.querySelectorAll(selector)) added.add(child);
      }
    }
    if (added.size) paint(added);
  }).observe(messages, {
    subtree: true, childList: true, attributeFilter: ['data-message-id'],
  });
  registerWsMessageHandler('english_line', (row) => {
    selectSession();
    rows.set(row.event_id, row);
    paint();
  }, {advancesCursor: false});
  registerWsConnectHandler(reload);
  document.addEventListener('charliebot:session-switched', reload);
  reload();
})();
