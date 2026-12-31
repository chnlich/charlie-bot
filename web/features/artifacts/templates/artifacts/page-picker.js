// The composer's page picker: search the delivered pages, and add a picked page's title and link to the draft.
// Nothing here sends a message.
(function() {
  const button = document.getElementById('page-picker-btn');
  const panel = document.getElementById('page-picker');
  const query = document.getElementById('page-picker-query');
  const list = document.getElementById('page-picker-list');
  const composer = () => document.getElementById('msg-input');
  // Typing pauses this long before a search leaves the browser.
  const SEARCH_DELAY_MS = 120;
  const picked = new Set();
  let rows = [];
  let selected = 0;
  // The query the listed rows answer, or null while none does. A row is picked only when it answers the typed text.
  let answered = null;
  let search = null;
  let timer = null;

  const pageLink = (path) => location.origin + '/absolute_filepath'
    + path.split('/').map((part) => encodeURIComponent(part)
      .replace(/[!'()*]/g, (c) => '%' + c.charCodeAt(0).toString(16).toUpperCase())).join('/');

  function note(text) {
    const item = document.createElement('li');
    item.className = 'page-picker-note';
    item.textContent = text;
    list.replaceChildren(item);
  }

  function rowHtml(row, index) {
    const version = /_v(\d+)(?=[_.])[^/]*$/.exec(row.path);
    const marks = [
      row.older ? '<span class="page-picker-mark page-picker-older">older version</span>' : '',
      version ? `<span class="page-picker-mark">v${version[1]}</span>` : '',
      `<span class="page-picker-mark">${/[\u4e00-\u9fff]/.test(row.title) ? '中文' : 'EN'}</span>`,
      `<span>${escapeHtml(row.date)}</span>`,
    ].join('');
    return `<li role="option" data-index="${index}" aria-selected="${index === selected}">`
      + `<span class="page-picker-check">${picked.has(row.path) ? cbIcon('done', 16) : ''}</span>`
      + `<span><span class="page-picker-title">${escapeHtml(row.title)}</span>`
      + `<span class="page-picker-session">${escapeHtml(row.session_name)}</span></span>`
      + `<span class="page-picker-marks">${marks}</span></li>`;
  }

  function draw() {
    if (!rows.length) {
      note(answered.trim() ? 'No page matches' : 'No pages yet');
      return;
    }
    list.innerHTML = rows.map(rowHtml).join('');
    list.children[selected].scrollIntoView({block: 'nearest'});
  }

  async function load(text) {
    search?.abort();
    search = new AbortController();
    const signal = search.signal;
    try {
      const response = await fetch('/api/artifacts/pages?q=' + encodeURIComponent(text), {signal});
      if (!response.ok) throw new Error('HTTP ' + response.status);
      const found = await response.json();
      if (signal.aborted) return;
      rows = found;
      selected = 0;
      answered = text;
      list.scrollTop = 0;
      draw();
    } catch (error) {
      if (signal.aborted) return;
      console.error('page search failed:', error);
      rows = [];
      note('Search failed: ' + error.message);
    }
  }

  function searchSoon(delay) {
    clearTimeout(timer);
    search?.abort();
    answered = null;
    timer = setTimeout(() => load(query.value), delay);
  }

  function pick(index) {
    const row = rows[index];
    if (!row || answered !== query.value) return;
    query.focus();
    if (picked.has(row.path)) return;
    picked.add(row.path);
    const input = composer();
    const draft = input.value;
    input.value = draft + (draft && !draft.endsWith('\n') ? '\n' : '')
      + row.title.replace(/\s+/g, ' ') + '\n' + pageLink(row.path) + '\n';
    // The event typing raises, so the box resizes and the draft saves the same way.
    input.dispatchEvent(new Event('input'));
    input.scrollTop = input.scrollHeight;
    if (query.value) {
      query.value = '';
      searchSoon(0);
    } else {
      draw();
    }
  }

  function open() {
    document.getElementById('overflow-menu').classList.remove('show');
    picked.clear();
    query.value = '';
    rows = [];
    note('Searching');
    panel.hidden = false;
    query.focus();
    searchSoon(0);
  }

  // Hides the panel and drops its search; the caller decides where the focus goes.
  function hide() {
    panel.hidden = true;
    clearTimeout(timer);
    search?.abort();
  }

  function close() {
    hide();
    composer().focus();
  }

  globalThis.pagePicker = {toggle: () => (panel.hidden ? open() : close())};

  query.addEventListener('input', () => searchSoon(SEARCH_DELAY_MS));
  panel.addEventListener('keydown', (event) => {
    // An input method's own Enter and Escape belong to the composition.
    if (event.isComposing || event.keyCode === 229) return;
    if (event.key === 'Escape') {
      close();
    } else if (event.target !== query) {
      return;
    } else if (event.key === 'Enter') {
      pick(selected);
    } else if ((event.key === 'ArrowDown' || event.key === 'ArrowUp') && rows.length) {
      const step = event.key === 'ArrowDown' ? 1 : -1;
      selected = Math.max(0, Math.min(selected + step, rows.length - 1));
      draw();
    } else {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
  });
  list.addEventListener('click', (event) => {
    const item = event.target.closest('li[data-index]');
    if (!item) return;
    // The redraw detaches the clicked element, which the ⋯ menu's outside-click rule must not see.
    event.stopPropagation();
    pick(Number(item.dataset.index));
  });
  document.getElementById('page-picker-close').addEventListener('click', close);
  document.addEventListener('charliebot:session-view-teardown', hide);

  // After the package scripts have added their own ⋯ entries, so the menu keeps Attach files first.
  document.addEventListener('DOMContentLoaded', () => {
    document.getElementById('overflow-menu').append(button);
    const row = button.closest('#input-area').querySelector('.input-row');
    row.classList.add('relative');
    row.append(panel);
  });
})();
