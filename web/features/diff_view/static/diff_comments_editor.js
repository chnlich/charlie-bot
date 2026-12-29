(() => {
  const {
    commentsState, hunkHeadersByRow, PREFIX, FILE_BODY_SELECTOR, anchorForRow, findAnchorRow, quoteForAnchor,
    storedComment, TRAY_CLEARANCE, rowMatchesAnchor, outputEl, trayBar, mostRecentSessionId,
    resolveTargetSession, lineRange, QUOTE_LIMIT, buildBatchMessage, showToast
  } = window.__cbdcParts;
  window.__cbdcLoadTarget = loadSessionsOnce;
  installTray();
  installListeners();
  function installListeners() {
    document.addEventListener('cbdiff:file-rendered', (event) => {
      decorateFile(event.detail.body, event.detail.file);
    });
    document.addEventListener('cbdiff:file-collapsed', (event) => {
      if (commentsState.editorBody === event.detail.body) closeEditor();
    });
    window.addEventListener('cbdiff:compared', (event) => {
      commentsState.currentComparison = event.detail.comparison;
    });
    window.addEventListener('cbdiff:before-compare', handleBeforeCompare);
    document.addEventListener('mousedown', startRangeDrag);
    document.addEventListener('mouseover', continueRangeDrag);
    document.addEventListener('mouseup', finishRangeDrag);
  }

  function handleBeforeCompare(event) {
    closeEditor();
    if (commentsState.pending.length === 0) return;
    const params = event.detail.params;
    const changed = ['repo', 'base', 'head', 'mode'].some((key) => params[key] !== commentsState.batchContext[key]);
    if (!changed) return;
    if (!window.confirm(`discard ${commentsState.pending.length} pending comments?`)) {
      event.preventDefault();
      return;
    }
    clearAll();
  }
  function decorateFile(body, file) {
    body.dataset.cbdcFilePath = file.path;
    body.__cbdcFile = file;
    const sideDiffs = body.querySelectorAll('.d2h-file-side-diff');
    if (sideDiffs.length > 0) {
      const oldTable = sideDiffs[0].querySelector('table');
      const headers = hunkHeadersByRow(oldTable);
      sideDiffs.forEach((sideDiff, index) => {
        decorateSideTable(sideDiff.querySelector('table'), index === 0 ? 'old' : 'new', headers);
      });
    } else {
      body.querySelectorAll('.d2h-diff-table').forEach(decorateUnifiedTable);
    }
    refreshMarkers(file.path);
  }

  function decorateSideTable(table, side, headers) {
    let currentHunk = '';
    table.querySelectorAll('tbody > tr').forEach((row, index) => {
      const info = row.querySelector('.d2h-info .d2h-code-side-line');
      const infoText = info ? info.textContent.trim() : '';
      if (infoText.startsWith('@@')) currentHunk = infoText;
      if (headers[index]) currentHunk = headers[index];

      const numberCell = row.querySelector('.d2h-code-side-linenumber');
      if (!numberCell || numberCell.classList.contains('d2h-info') ||
          numberCell.classList.contains('d2h-emptyplaceholder')) return;
      const line = numberCell.textContent.trim();
      if (!line) return;
      decorateLine(row, numberCell, side, line, '', '', currentHunk);
    });
  }

  function decorateUnifiedTable(table) {
    let currentHunk = '';
    table.querySelectorAll('tbody > tr').forEach((row) => {
      const info = row.querySelector('.d2h-info .d2h-code-line');
      const infoText = info ? info.textContent.trim() : '';
      if (infoText.startsWith('@@')) currentHunk = infoText;

      const numberCell = row.querySelector('.d2h-code-linenumber');
      if (!numberCell || numberCell.classList.contains('d2h-info')) return;
      const oldLine = numberCell.querySelector('.line-num1').textContent.trim();
      const newLine = numberCell.querySelector('.line-num2').textContent.trim();
      if (!oldLine && !newLine) return;
      decorateLine(row, numberCell, '', '', oldLine, newLine, currentHunk);
    });
  }

  function decorateLine(row, numberCell, side, line, oldLine, newLine, hunkHeader) {
    // A file re-renders its decoration when line expansion inserts rows. A decorated row keeps its marker.
    if (row.classList.contains(`${PREFIX}-line`)) return;
    row.classList.add(`${PREFIX}-line`);
    row.dataset.cbdcSide = side;
    row.dataset.cbdcLine = line;
    row.dataset.cbdcOldLine = oldLine;
    row.dataset.cbdcNewLine = newLine;
    row.dataset.cbdcHunk = hunkHeader;
    row.dataset.cbdcCode = row.querySelector('.d2h-code-line-ctn').textContent;

    const button = document.createElement('button');
    button.type = 'button';
    button.className = `${PREFIX}-add`;
    button.innerHTML = cbIcon('comment', 12);
    button.title = 'Add a line comment';
    button.setAttribute('aria-label', 'Add a line comment');
    button.addEventListener('mousedown', (event) => {
      event.preventDefault();
      event.stopPropagation();
    });
    button.addEventListener('click', (event) => {
      event.preventDefault();
      event.stopPropagation();
      const body = row.closest(FILE_BODY_SELECTOR);
      openEditor(anchorForRow(row, body), row, body);
    });
    numberCell.appendChild(button);
  }
  function openEditor(anchor, row, body) {
    closeEditor();
    const targetRow = findAnchorRow(body, anchor, anchor.endLine) || row;
    const tr = document.createElement('tr');
    tr.className = `${PREFIX}-editor-row`;
    const td = document.createElement('td');
    td.colSpan = targetRow.children.length;
    const editor = document.createElement('div');
    editor.className = `${PREFIX}-editor`;
    const scrollPane = targetRow.closest('.d2h-file-side-diff, .d2h-file-diff');
    // The pane's width changes under an open editor. A narrowed window or a rotated phone
    // leaves a one-shot width wider than the pane's clip, which puts the footer's right-aligned
    // Cancel and Add past the screen edge. The observer keeps the box on the pane.
    const sizeEditorToPane = () => { editor.style.width = `${scrollPane.clientWidth - 20}px`; };
    sizeEditorToPane();
    commentsState.editorPaneObserver = new ResizeObserver(sizeEditorToPane);
    commentsState.editorPaneObserver.observe(scrollPane);
    const textarea = document.createElement('textarea');
    textarea.placeholder = 'Add a comment (Ctrl+Enter)';
    const footer = document.createElement('div');
    footer.className = `${PREFIX}-editor-footer`;
    const suggestionLabel = document.createElement('label');
    suggestionLabel.className = `${PREFIX}-suggestion`;
    const suggestionInput = document.createElement('input');
    suggestionInput.type = 'checkbox';
    suggestionLabel.append(suggestionInput, document.createTextNode('Suggestion'));
    const cancelButton = document.createElement('button');
    cancelButton.type = 'button';
    cancelButton.textContent = 'Cancel';
    const addButton = document.createElement('button');
    addButton.type = 'button';
    addButton.className = `${PREFIX}-primary`;
    addButton.textContent = 'Add';
    footer.append(suggestionLabel, cancelButton, addButton);
    editor.append(textarea, footer);
    td.appendChild(editor);
    tr.appendChild(td);
    targetRow.parentNode.insertBefore(tr, targetRow.nextSibling);
    commentsState.editorRow = tr;
    commentsState.editorBody = body;
    body.dispatchEvent(new CustomEvent('cbdiff:show-whole'));

    const sideDiff = targetRow.closest('.d2h-file-side-diff');
    if (sideDiff) {
      const sideDiffs = sideDiff.parentNode.querySelectorAll('.d2h-file-side-diff');
      const otherSideDiff = sideDiffs[sideDiff === sideDiffs[0] ? 1 : 0];
      const otherTargetRow = otherSideDiff.querySelector('tbody').children[targetRow.sectionRowIndex];
      const spacer = document.createElement('tr');
      spacer.className = `${PREFIX}-editor-spacer`;
      const spacerCell = document.createElement('td');
      spacerCell.colSpan = otherTargetRow.children.length;
      spacer.appendChild(spacerCell);
      otherTargetRow.parentNode.insertBefore(spacer, otherTargetRow.nextSibling);
      commentsState.editorSpacerRow = spacer;
      commentsState.editorResizeObserver = new ResizeObserver(() => {
        spacer.style.height = `${tr.getBoundingClientRect().height}px`;
      });
      commentsState.editorResizeObserver.observe(editor);
    }

    const submit = () => {
      if (!textarea.value.trim()) {
        textarea.focus();
        return;
      }
      const isSuggestion = suggestionInput.checked;
      commentsState.pending.push({
        ...anchor,
        quote: quoteForAnchor(body, anchor),
        comment: storedComment(isSuggestion, textarea.value),
        isSuggestion,
      });
      if (!commentsState.batchContext) commentsState.batchContext = {...commentsState.currentComparison};
      closeEditor();
      refreshMarkers(anchor.filePath);
      loadSessionsOnce();
      refreshTray();
    };
    bindEditorKeys(textarea, closeEditor, submit);
    cancelButton.addEventListener('click', closeEditor);
    addButton.addEventListener('click', submit);
    textarea.focus();
    keepEditorAboveTray(editor);
  }

  // The tray sits below the page's scroll area, whose bottom edge is the tray's top edge. The focus scroll can leave
  // the textarea at that edge, which puts the editor's footer under the tray. Scroll the page up by the overlap, so
  // the whole editor clears the tray.
  function keepEditorAboveTray(editor) {
    if (commentsState.tray.style.display === 'none') return;
    const overlap = editor.getBoundingClientRect().bottom - (commentsState.tray.getBoundingClientRect().top - TRAY_CLEARANCE);
    if (overlap > 0) document.getElementById('diff-scroll').scrollBy(0, overlap);
  }

  // Folding or opening the list changes the scroll area's height, so an open editor is cleared of the tray again.
  function toggleTray() {
    refreshTray();
    if (commentsState.editorRow) keepEditorAboveTray(commentsState.editorRow.querySelector(`.${PREFIX}-editor`));
  }

  function closeEditor() {
    if (commentsState.editorResizeObserver) commentsState.editorResizeObserver.disconnect();
    if (commentsState.editorPaneObserver) commentsState.editorPaneObserver.disconnect();
    if (commentsState.editorSpacerRow) commentsState.editorSpacerRow.remove();
    if (commentsState.editorRow) commentsState.editorRow.remove();
    commentsState.editorResizeObserver = null;
    commentsState.editorPaneObserver = null;
    commentsState.editorSpacerRow = null;
    commentsState.editorRow = null;
    commentsState.editorBody = null;
  }

  function dragTargetFromEvent(event) {
    const cell = event.target.closest('.d2h-code-linenumber, .d2h-code-side-linenumber');
    if (!cell) return null;
    const row = cell.closest(`.${PREFIX}-line`);
    if (!row) return null;
    const body = row.closest(FILE_BODY_SELECTOR);
    return { body, anchor: anchorForRow(row, body) };
  }

  function startRangeDrag(event) {
    if (event.target.closest(`.${PREFIX}-add`)) return;
    const target = dragTargetFromEvent(event);
    if (!target) return;
    commentsState.drag = { body: target.body, start: target.anchor, current: target.anchor, moved: false, cancelled: false };
    event.preventDefault();
  }

  function continueRangeDrag(event) {
    if (!commentsState.drag) return;
    const target = dragTargetFromEvent(event);
    if (!target) return;
    const { body, anchor } = target;
    if (body !== commentsState.drag.body || anchor.side !== commentsState.drag.start.side || anchor.hunkHeader !== commentsState.drag.start.hunkHeader) {
      commentsState.drag.cancelled = true;
      clearRangeSelection();
      return;
    }
    if (anchor.startLine !== commentsState.drag.start.startLine) commentsState.drag.moved = true;
    commentsState.drag.current = anchor;
    showRangeSelection();
  }

  function showRangeSelection() {
    clearRangeSelection();
    if (commentsState.drag.cancelled) return;
    const startLine = Math.min(commentsState.drag.start.startLine, commentsState.drag.current.startLine);
    const endLine = Math.max(commentsState.drag.start.startLine, commentsState.drag.current.startLine);
    const anchor = {...commentsState.drag.start, startLine, endLine};
    commentsState.drag.body.querySelectorAll(`.${PREFIX}-line`).forEach((row) => {
      if (rowMatchesAnchor(row, anchor)) row.classList.add(`${PREFIX}-selected`);
    });
  }

  function clearRangeSelection() {
    outputEl.querySelectorAll(`.${PREFIX}-selected`).forEach((row) => row.classList.remove(`${PREFIX}-selected`));
  }

  function finishRangeDrag() {
    if (!commentsState.drag) return;
    const completed = commentsState.drag;
    commentsState.drag = null;
    clearRangeSelection();
    if (!completed.moved || completed.cancelled) return;
    const startLine = Math.min(completed.start.startLine, completed.current.startLine);
    const endLine = Math.max(completed.start.startLine, completed.current.startLine);
    const anchor = {...completed.start, startLine, endLine};
    const row = findAnchorRow(completed.body, anchor, endLine);
    openEditor(anchor, row, completed.body);
  }

  function refreshMarkers(filePath) {
    outputEl.querySelectorAll(FILE_BODY_SELECTOR).forEach((body) => {
      if (body.dataset.cbdcFilePath !== filePath) return;
      body.querySelectorAll(`.${PREFIX}-marked`).forEach((row) => row.classList.remove(`${PREFIX}-marked`));
      commentsState.pending.filter((entry) => entry.filePath === filePath).forEach((entry) => {
        body.querySelectorAll(`.${PREFIX}-line`).forEach((row) => {
          if (!rowMatchesAnchor(row, entry)) return;
          row.classList.add(`${PREFIX}-marked`);
          body.dispatchEvent(new CustomEvent('cbdiff:show-whole'));
        });
      });
    });
  }

  function refreshAllMarkers() {
    const paths = new Set(Array.from(outputEl.querySelectorAll(FILE_BODY_SELECTOR))
      .map((body) => body.dataset.cbdcFilePath));
    paths.forEach(refreshMarkers);
  }

  function installTray() {
    commentsState.tray = document.createElement('aside');
    commentsState.tray.className = `${PREFIX}-tray`;
    commentsState.trayHeader = document.createElement('div');
    commentsState.trayHeader.className = `${PREFIX}-tray-header`;

    const target = document.createElement('label');
    target.className = `${PREFIX}-target`;
    target.appendChild(document.createTextNode('Target session'));
    commentsState.targetSelect = document.createElement('select');
    // A focus, a press or a key on the picker opens it. The first open loads the list, and a failed load is retried
    // at the next open, which a select that keeps its focus reaches only through a press or a key.
    for (const type of ['focus', 'pointerdown', 'keydown']) commentsState.targetSelect.addEventListener(type, openPicker);
    commentsState.targetSelect.addEventListener('change', () => {
      commentsState.querySessionId = null;
      commentsState.querySessionStatus = 'none';
      commentsState.dropdownSessionId = commentsState.targetSelect.value || null;
      refreshTray();
    });
    target.appendChild(commentsState.targetSelect);

    commentsState.noticeEl = document.createElement('div');
    commentsState.noticeEl.className = `${PREFIX}-notice`;
    const overall = document.createElement('label');
    overall.className = `${PREFIX}-overall`;
    overall.appendChild(document.createTextNode('Overall comment'));
    commentsState.overallInput = document.createElement('textarea');
    commentsState.overallInput.placeholder = 'Optional batch-level comment';
    overall.appendChild(commentsState.overallInput);

    commentsState.trayList = document.createElement('div');
    commentsState.trayList.className = `${PREFIX}-list`;
    commentsState.reasonEl = document.createElement('div');
    commentsState.reasonEl.className = `${PREFIX}-reason`;

    const actions = document.createElement('div');
    actions.className = `${PREFIX}-tray-actions`;
    commentsState.clearButton = document.createElement('button');
    commentsState.clearButton.type = 'button';
    commentsState.clearButton.className = `${PREFIX}-tray-clear`;
    commentsState.clearButton.textContent = 'Clear';
    commentsState.clearButton.addEventListener('click', clearAll);
    commentsState.sendButton = document.createElement('button');
    commentsState.sendButton.type = 'button';
    commentsState.sendButton.className = `${PREFIX}-send`;
    commentsState.sendButton.addEventListener('click', sendBatch);
    actions.append(commentsState.clearButton, commentsState.sendButton);

    commentsState.tray.append(trayBar.mountHeader(commentsState.trayHeader, toggleTray), target, commentsState.noticeEl, overall, commentsState.trayList, commentsState.reasonEl, actions);
    document.body.appendChild(commentsState.tray);
    refreshTray();
  }

  // The target picker's rows: the sidebar's column form of the same corpus. It carries the id, name and updated_at
  // this tray reads and no other field, at about a fifth of the row array's bytes for the same sessions.
  async function fetchSessions() {
    const response = await fetch('/api/sessions/?compact=1', { credentials: 'same-origin' });
    if (!response.ok) throw new Error(`Session list fetch failed: HTTP ${response.status}`);
    return expandSessionColumns(await response.json());
  }

  async function fetchQuerySession(id) {
    const response = await fetch(`/api/sessions/${encodeURIComponent(id)}`, { credentials: 'same-origin' });
    if (response.status === 404) return { status: 'missing', session: null };
    if (!response.ok) throw new Error(`Session fetch failed: HTTP ${response.status}`);
    return { status: 'found', session: await response.json() };
  }

  // The target loads on the first pending comment: the first moment the tray needs a target. A URL that names a
  // session resolves it by its single-session route, and Send enables when that answers. The full list loads only when
  // the URL names no session, when the named session is missing, or when the picker opens. A failed load clears its
  // promise, so the next pending comment retries it.
  function loadSessionsOnce() {
    if (commentsState.targetLoad) return commentsState.targetLoad;
    commentsState.targetLoad = resolveTarget().catch((error) => {
      console.error('Diff comment session loading failed:', error);
      commentsState.sessionLoadError = error.message;
      // A failed single-session route leaves the URL's session unresolved, so the picker waits for the next pending
      // comment to retry it. A failed list keeps the status it had, so the picker stays open for a retry.
      if (commentsState.querySessionStatus === 'loading') commentsState.querySessionStatus = 'error';
      commentsState.targetLoad = null;
      refreshTray();
    });
    return commentsState.targetLoad;
  }

  async function resolveTarget() {
    if (commentsState.querySessionId) {
      const queryResult = await fetchQuerySession(commentsState.querySessionId);
      if (queryResult.status === 'found') {
        commentsState.querySessionStatus = 'found';
        commentsState.querySession = queryResult.session;
        commentsState.sessions = [commentsState.querySession];
        commentsState.sessionLoadError = '';
        commentsState.sessionsLoaded = true;
        populateSessionSelect();
        refreshTray();
        return;
      }
      commentsState.querySessionStatus = 'missing';
      commentsState.sessionNotice = `Target session ${commentsState.querySessionId} was not found. Choose another session.`;
    }
    await loadSessionList();
    refreshTray();
  }

  // The full list loads for the target or when the picker opens, and a loaded list is kept. The URL's session row stays
  // in it, so the picker names the session that the target resolved. A failed load clears its promise, so the next
  // pending comment or picker open retries it.
  function loadSessionList() {
    if (!commentsState.sessionListLoad) {
      commentsState.sessionListLoad = fetchSessions().then(
        (listed) => {
          commentsState.sessions = listed.slice();
          if (commentsState.querySession && !commentsState.sessions.some((session) => session.id === commentsState.querySession.id)) commentsState.sessions.push(commentsState.querySession);
          if (!commentsState.dropdownSessionId) commentsState.dropdownSessionId = mostRecentSessionId(commentsState.sessions);
          commentsState.sessionsLoaded = true;
          if (commentsState.querySessionStatus !== 'error') commentsState.sessionLoadError = '';
          commentsState.pickerError = '';
          populateSessionSelect();
        },
        (error) => {
          commentsState.sessionListLoad = null;
          throw error;
        },
      );
    }
    return commentsState.sessionListLoad;
  }

  // The picker's list loads when the picker opens. A failed load clears its promise, so the next open retries it.
  function openPicker() {
    if (commentsState.sessionListLoad) return;
    commentsState.pickerLoading = true;
    refreshTray();
    loadSessionList()
      .catch((error) => {
        console.error('Diff comment session list failed:', error);
        commentsState.pickerError = `Unable to load the session list: ${error.message}`;
      })
      .finally(() => {
        commentsState.pickerLoading = false;
        refreshTray();
      });
  }

  function populateSessionSelect() {
    commentsState.targetSelect.innerHTML = '';
    commentsState.sessions.forEach((session) => {
      const option = document.createElement('option');
      option.value = session.id;
      option.textContent = session.name;
      commentsState.targetSelect.appendChild(option);
    });
    const targetId = resolveTargetSession(commentsState.querySessionId, commentsState.dropdownSessionId, commentsState.querySessionStatus);
    if (targetId) commentsState.targetSelect.value = targetId;
  }

  function targetSession() {
    const id = resolveTargetSession(commentsState.querySessionId, commentsState.dropdownSessionId, commentsState.querySessionStatus);
    return id ? commentsState.sessions.find((session) => session.id === id) : null;
  }

  // A loading reason takes the muted style; the red reason style stays with the errors.
  function targetReason(target) {
    if (target) return commentsState.pickerLoading ? { text: 'Loading sessions…', loading: true } : { text: '', loading: false };
    if (commentsState.sessionLoadError) return { text: `Unable to load target sessions: ${commentsState.sessionLoadError}`, loading: false };
    if (commentsState.querySessionStatus === 'loading' || !commentsState.sessionsLoaded) return { text: 'Loading target session…', loading: true };
    return { text: 'No target session is available.', loading: false };
  }

  function buildTrayItem(index, entry) {
    const item = document.createElement('div');
    item.className = `${PREFIX}-item`;
    const body = document.createElement('div');
    body.className = `${PREFIX}-item-body`;
    const quote = document.createElement('div');
    quote.className = `${PREFIX}-quote`;
    const range = lineRange(entry.startLine, entry.endLine);
    quote.textContent = `${entry.filePath}:${range} (${entry.side}) · “${entry.quote.slice(0, QUOTE_LIMIT)}”`;
    const preview = document.createElement('div');
    preview.className = `${PREFIX}-preview`;
    preview.textContent = entry.isSuggestion ? `suggested replacement:\n${entry.comment}` : entry.comment;
    body.append(quote, preview);

    const controls = document.createElement('div');
    controls.className = `${PREFIX}-item-controls`;
    const edit = document.createElement('button');
    edit.type = 'button';
    edit.textContent = 'Edit';
    edit.addEventListener('click', () => editEntry(index, preview));
    const remove = document.createElement('button');
    remove.type = 'button';
    remove.textContent = 'Remove';
    remove.addEventListener('click', () => removeEntry(index));
    controls.append(edit, remove);
    item.append(body, controls);
    return item;
  }

  function editEntry(index, preview) {
    const entry = commentsState.pending[index];
    const textarea = document.createElement('textarea');
    textarea.className = `${PREFIX}-edit`;
    textarea.value = entry.comment;
    swapInInlineEditor(
        textarea, preview,
        (value) => {
          entry.comment = storedComment(entry.isSuggestion, value);
        },
        refreshTray);
  }

  function refreshTray() {
    const target = targetSession();
    const suffix = target ? ` → ${target.name}` : '';
    commentsState.trayHeader.textContent = `Pending comments (${commentsState.pending.length})${suffix}`;
    commentsState.trayList.innerHTML = '';
    commentsState.pending.forEach((entry, index) => commentsState.trayList.appendChild(buildTrayItem(index, entry)));
    commentsState.tray.style.display = commentsState.pending.length > 0 ? 'flex' : 'none';

    const notice = [commentsState.sessionNotice, commentsState.pickerError].filter(Boolean).join(' ');
    commentsState.noticeEl.textContent = notice;
    commentsState.noticeEl.style.display = notice ? 'block' : 'none';
    const reason = targetReason(target);
    commentsState.reasonEl.textContent = reason.text;
    commentsState.reasonEl.className = reason.loading ? `${PREFIX}-reason ${PREFIX}-reason-loading` : `${PREFIX}-reason`;
    commentsState.reasonEl.style.display = reason.text ? 'block' : 'none';
    // The header and the select name the target, so the button carries the action alone: its
    // label stays inside the tray whatever the session name's length.
    commentsState.sendButton.textContent = 'Send';
    commentsState.sendButton.disabled = commentsState.sending || commentsState.pending.length === 0 || !target;
    commentsState.clearButton.disabled = commentsState.sending || commentsState.pending.length === 0;
    // The picker waits while the URL's session is unresolved, because the URL's choice wins; otherwise it stays enabled
    // while the list is absent, so a press retries a failed list load.
    commentsState.targetSelect.disabled = commentsState.sending || commentsState.querySessionStatus === 'loading' || commentsState.querySessionStatus === 'error';
    trayBar.sync(commentsState.tray, commentsState.pending.length);
  }

  function removeEntry(index) {
    const filePath = commentsState.pending[index].filePath;
    commentsState.pending.splice(index, 1);
    if (commentsState.pending.length === 0) {
      commentsState.batchContext = null;
      commentsState.overallInput.value = '';
    }
    refreshMarkers(filePath);
    refreshTray();
  }

  function clearAll() {
    commentsState.pending = [];
    commentsState.batchContext = null;
    commentsState.overallInput.value = '';
    closeEditor();
    refreshAllMarkers();
    refreshTray();
  }

  async function sendBatch() {
    const target = targetSession();
    if (!target || commentsState.pending.length === 0) return;
    commentsState.sending = true;
    refreshTray();
    const count = commentsState.pending.length;
    try {
      const result = await postCommentMessage(target.id, buildBatchMessage(commentsState.batchContext, commentsState.pending, commentsState.overallInput.value));
      commentsState.sending = false;
      clearAll();
      if (result.dispatch_error) showToast(result.dispatch_error, true);
      else showToast(`${count} comments sent to ${target.name}`, false);
    } catch (error) {
      console.error('Diff comment batch send failed:', error);
      commentsState.sending = false;
      refreshTray();
      showToast(error.message, true);
    }
  }
})();
