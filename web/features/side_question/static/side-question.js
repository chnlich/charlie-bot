// ---------------------------------------------------------------------------
// Side question pane: questions about the session's work, asked beside the chat while the task goes on. The server
// keeps nothing; the questions and answers live in the tab's sessionStorage, per session.
// ---------------------------------------------------------------------------
(function() {
  const WIDTH = 440;
  // The room the chat keeps beside the pane; with less, the pane covers the window.
  const MIN_CHAT = 560;

  // The open pane: {aside, list, quote, input, send, sessionId}, or null. `running` is its question in flight.
  let pane = null;
  let running = null;
  let pendingQuote = '';
  // The last question's refusal, {sessionId, error, quote, question}: the server took no question, so none is stored.
  let refusal = null;

  const storageKey = (sessionId) => 'side-question:' + sessionId;
  const load = (sessionId) => JSON.parse(sessionStorage.getItem(storageKey(sessionId)) || '[]');

  function save(sessionId, entry) {
    sessionStorage.setItem(storageKey(sessionId), JSON.stringify(load(sessionId).concat(entry)));
  }

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined) node.textContent = text;
    return node;
  }

  function button(text, onClick) {
    const node = el('button', 'sq-button', text);
    node.type = 'button';
    node.addEventListener('click', onClick);
    return node;
  }

  const quoted = (text) => text.split('\n').map((line) => '> ' + line).join('\n');

  // Adds the quote, question and answer after the draft text of the message box. Nothing is sent.
  function putInMessageBox(entry) {
    const input = document.getElementById('msg-input');
    const block = [entry.quote && quoted(entry.quote), entry.question && 'Q: ' + entry.question,
      entry.answer && 'A: ' + entry.answer].filter(Boolean).join('\n\n');
    input.value = input.value ? input.value.replace(/\n*$/, '') + '\n\n' + block : block;
    // A pane over the whole window covers the message box. It is hidden, not closed: a question in flight goes on and
    // the typed text stays for the next "Ask aside".
    if (pane && pane.aside.classList.contains('full')) pane.aside.hidden = true;
    autoResize(input);
    saveDraft();
    input.focus();
    input.setSelectionRange(input.value.length, input.value.length);
  }

  function questionNode(entry) {
    const node = el('div', 'sq-question');
    if (entry.quote) node.appendChild(el('div', 'sq-quote', entry.quote));
    node.appendChild(document.createTextNode(entry.question));
    return node;
  }

  function usageLine(entry) {
    if (entry.usage === null) return 'The tokens could not be separated from the main task\u2019s.';
    const count = (value) => value.toLocaleString('en-US');
    const parts = [count(entry.usage.cache_read) + ' from cache',
      count(entry.usage.cache_write + entry.usage.input) + ' new'];
    if (entry.cost_usd !== null) parts.push('$' + entry.cost_usd.toFixed(2));
    parts.push(Math.round(entry.seconds) + ' s');
    if (!entry.cache_hit) parts.push('cache missed');
    return parts.join(' · ');
  }

  function answerNode(entry) {
    if (entry.error !== undefined) {
      const notice = el('div', 'sq-notice');
      notice.appendChild(el('p', '', entry.error));
      notice.appendChild(button('Put in message box', () => putInMessageBox({quote: entry.quote,
        question: entry.question})));
      return notice;
    }
    const node = el('div', 'sq-answer');
    const body = el('div', 'prose-msg');
    body.innerHTML = renderProseMarkdown(entry.answer);
    postProcessRenderedMessages(body);
    const usage = el('div', 'sq-usage');
    usage.appendChild(el('span', entry.cache_hit === false ? 'sq-miss' : '', usageLine(entry)));
    usage.appendChild(button('Put in message box', () => putInMessageBox(entry)));
    node.appendChild(body);
    node.appendChild(usage);
    return node;
  }

  function paint() {
    const {list, sessionId, send, quote} = pane;
    list.replaceChildren();
    const entries = load(sessionId);
    for (const entry of entries) list.append(questionNode(entry), answerNode(entry));
    if (refusal && refusal.sessionId === sessionId) list.append(answerNode(refusal));
    const busy = running && running.sessionId === sessionId;
    if (busy) {
      const working = el('div', 'sq-answer sq-working');
      working.append(el('span', '', 'Working…'), button('Stop', () => running.controller.abort()));
      list.append(questionNode(running.asked), working);
    }
    send.disabled = Boolean(busy);
    quote.textContent = pendingQuote;
    quote.classList.toggle('hidden', !pendingQuote);
    list.scrollTop = list.scrollHeight;
  }

  async function ask(sessionId, asked) {
    const controller = new AbortController();
    const own = {sessionId, asked, controller};
    running = own;
    refusal = null;
    paint();
    const earlier = load(sessionId).filter((entry) => entry.answer !== undefined)
      .map(({question, answer}) => ({question, answer}));
    const started = Date.now();
    let entry = null;
    try {
      const response = await fetch('/api/sessions/' + encodeURIComponent(sessionId) + '/side-question', {
        method: 'POST',
        headers: {'Content-Type': 'application/json'},
        body: JSON.stringify({question: asked.question, quote: asked.quote || null, earlier}),
        signal: controller.signal,
      });
      const data = await response.json();
      if (response.status === 409) refusal = {...asked, sessionId, error: String(data.detail)};
      else {
        entry = response.ok
          ? {...asked, answer: data.answer, usage: data.usage, cost_usd: data.cost_usd, cache_hit: data.cache_hit,
            seconds: (Date.now() - started) / 1000}
          : {...asked, error: String(data.detail)};
      }
    } catch (error) {
      if (!controller.signal.aborted) entry = {...asked, error: 'The question did not reach the server.'};
    }
    if (running === own) running = null;
    if (entry) save(sessionId, entry);
    // A stopped or refused question goes back to the box with its quote, so it can be asked again.
    else if (pane && pane.sessionId === sessionId && !pane.input.value) {
      pane.input.value = asked.question;
      pendingQuote = pendingQuote || asked.quote;
    }
    if (pane) paint();
  }

  function fit() {
    if (!pane) return;
    const main = document.querySelector('main');
    const beside = pane.aside.classList.contains('full') ? 0 : pane.aside.offsetWidth;
    pane.aside.classList.toggle('full', main.clientWidth + beside - WIDTH < MIN_CHAT);
  }

  function close() {
    if (!pane) return;
    // Closing the pane ends the question's request, and with it the server's process.
    if (running) running.controller.abort();
    pane.aside.remove();
    pane = null;
    pendingQuote = '';
    window.removeEventListener('resize', fit);
  }

  function build(sessionId) {
    const aside = el('aside');
    aside.id = 'side-question';
    aside.setAttribute('aria-label', 'Ask aside');
    const bar = el('div', 'sq-bar');
    bar.append(el('h2', '', 'Ask aside'), button('Close', close));
    const list = el('div', 'sq-list');
    const quote = el('div', 'sq-pending-quote hidden');
    const form = el('form', 'sq-form');
    const input = el('textarea');
    input.rows = 2;
    input.placeholder = 'Ask a side question. Reads files, changes nothing.';
    const send = el('button');
    send.innerHTML = cbIcon('send', 20);
    send.type = 'submit';
    send.title = 'Ask';
    form.append(input, send);
    form.addEventListener('submit', (event) => {
      event.preventDefault();
      const question = input.value.trim();
      if (!question || send.disabled) return;
      const asked = {question, quote: pendingQuote};
      input.value = '';
      pendingQuote = '';
      ask(pane.sessionId, asked);
    });
    input.addEventListener('keydown', (event) => {
      if (event.key === 'Enter' && !event.shiftKey && !event.isComposing) {
        event.preventDefault();
        form.requestSubmit();
      }
    });
    aside.append(bar, list, quote, form);
    document.querySelector('main').after(aside);
    window.addEventListener('resize', fit);
    pane = {aside, list, quote, input, send, sessionId};
  }

  // Opens the pane for the session, with `quote` as the next question's quote. It takes the page pane's place.
  globalThis.showSideQuestion = function(sessionId, quote) {
    globalThis.closeSidePane?.();
    if (!pane) build(sessionId);
    pane.aside.hidden = false;
    if (quote) pendingQuote = quote;
    paint();
    fit();
    pane.input.focus();
  };

  globalThis.closeSideQuestion = close;
  // The question in flight is saved only with its answer (release-update.js asks before it switches pages).
  globalThis.sideQuestionWaiting = () => running !== null;

  // A switch to another session leaves the pane; its questions stay in the tab for the return.
  document.addEventListener('charliebot:active-session-changed', () => {
    if (pane && pane.sessionId !== SESSION_ID) close();
  });
})();
