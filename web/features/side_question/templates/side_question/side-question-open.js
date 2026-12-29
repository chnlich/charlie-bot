// ---------------------------------------------------------------------------
// Side question, the part every chat page carries: the "Ask aside" button of the view row, the same button beside a
// selection inside one message, and the load of the pane (side-question.js) at the first use.
// ---------------------------------------------------------------------------
(function() {
  // The welcome view has no view row. Selecting a session from it loads a new page, so nothing needs hooking here.
  const viewRow = document.getElementById('chat-view-toggle');
  if (!viewRow) return;

  const ICON = cbIcon('side-question', 14);
  const MESSAGE = '#messages .prose-msg';

  function make(id) {
    const button = document.createElement('button');
    button.type = 'button';
    button.id = id;
    button.className = 'hidden';
    button.innerHTML = ICON + '<span>Ask aside</span>';
    return button;
  }

  const rowButton = make('ask-aside');
  const selectionButton = make('ask-aside-selection');
  let selectedQuote = '';

  // A manager session shows the Status view's button (for-you.js).
  function offered() {
    const status = document.querySelector('[data-chat-view-option="status"]');
    return Boolean(SESSION_ID) && Boolean(status) && !status.classList.contains('hidden');
  }

  // The current option is one whose backend forks.
  function forks() {
    const backend = getActiveSessionBackend() || globalThis.ACTIVE_BACKEND_ID;
    const option = isPoolBackend(backend) ? globalThis.ACTIVE_POOL_MEMBER : globalThis.ACTIVE_BACKEND_ID;
    return SIDE_QUESTION_OPTIONS.includes(option);
  }

  function sync() {
    const shown = offered();
    const usable = shown && forks();
    const was = !rowButton.classList.contains('hidden') && !rowButton.disabled;
    rowButton.classList.toggle('hidden', !shown);
    rowButton.disabled = shown && !usable;
    // The name has its own span so that a phone row can leave it out; the accessible name keeps it.
    rowButton.querySelector('span').innerHTML = rowButton.disabled
      ? '<span class="ask-aside-name">Ask aside · </span>not on this model'
      : 'Ask aside';
    if (rowButton.disabled) rowButton.setAttribute('aria-label', 'Ask aside · not on this model');
    else rowButton.removeAttribute('aria-label');
    if (!usable) selectionButton.classList.add('hidden');
    else if (!was) placeSelectionButton();
  }

  function open(quote) {
    const sessionId = SESSION_ID;
    Promise.all([
      loadPageStyles('side-question', ['/static/features/side_question/side-question.css']),
      loadPageScripts('side-question', ['/static/features/side_question/side-question.js']),
    ]).then(() => {
      if (SESSION_ID === sessionId) globalThis.showSideQuestion(sessionId, quote);
    }).catch((error) => {
      console.error('side question:', error);
      showToast('The side question pane did not load.', true);
    });
  }

  // The selection's text when it starts and ends inside one message, else ''.
  function quoteOf(selection) {
    if (!selection || selection.isCollapsed || selection.rangeCount === 0) return '';
    const range = selection.getRangeAt(0);
    const message = (node) => (node.nodeType === 1 ? node : node.parentElement).closest(MESSAGE);
    const start = message(range.startContainer);
    return start && start === message(range.endContainer) ? selection.toString().trim() : '';
  }

  function placeSelectionButton() {
    const selection = window.getSelection();
    selectedQuote = offered() && forks() ? quoteOf(selection) : '';
    selectionButton.classList.toggle('hidden', !selectedQuote);
    if (!selectedQuote) return;
    const rects = selection.getRangeAt(0).getClientRects();
    const last = rects[rects.length - 1];
    const width = selectionButton.offsetWidth;
    const height = selectionButton.offsetHeight;
    selectionButton.style.left = Math.max(8, Math.min(last.right - 20, window.innerWidth - width - 8)) + 'px';
    const below = last.bottom + 8;
    selectionButton.style.top = (below + height > window.innerHeight ? last.top - height - 8 : below) + 'px';
  }

  rowButton.addEventListener('click', () => open(''));
  // Keeps the selection while the button is pressed.
  selectionButton.addEventListener('pointerdown', (event) => event.preventDefault());
  selectionButton.addEventListener('click', () => {
    const quote = selectedQuote;
    selectionButton.classList.add('hidden');
    window.getSelection().removeAllRanges();
    open(quote);
  });
  document.addEventListener('selectionchange', placeSelectionButton);
  document.addEventListener('scroll', () => selectionButton.classList.add('hidden'), true);
  document.addEventListener('charliebot:active-session-changed', sync);

  viewRow.appendChild(rowButton);
  document.body.appendChild(selectionButton);
  globalThis.syncAskAside = sync;
  sync();
})();
