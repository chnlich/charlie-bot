(() => {
  const PREFIX = 'cbdc';
  const FILE_BODY_SELECTOR = '[data-cbdc-file-path]';
  const QUOTE_LIMIT = 400;
  // The gap in px between an open editor's bottom edge and the tray's top edge.
  const TRAY_CLEARANCE = 12;
  const outputEl = document.getElementById('diff-output');
  const trayBar = window.__cbdcTrayBar;

  const commentsState = {
    currentComparison: window.__cbdiffPage.getComparison(),
    batchContext: null,
    pending: [],
    editorRow: null,
    editorSpacerRow: null,
    editorResizeObserver: null,
    editorPaneObserver: null,
    editorBody: null,
    drag: null,
    sending: false,
    querySessionId: new URLSearchParams(window.location.search).get('session'),
    querySessionStatus: undefined,
    querySession: null,
    dropdownSessionId: null,
    sessions: [],
    sessionLoadError: '',
    sessionNotice: '',
    pickerError: '',
    targetLoad: null,
    sessionListLoad: null,
    sessionsLoaded: false,
    pickerLoading: false,
    tray: undefined,
    trayHeader: undefined,
    trayList: undefined,
    targetSelect: undefined,
    noticeEl: undefined,
    overallInput: undefined,
    reasonEl: undefined,
    clearButton: undefined,
    sendButton: undefined,
  };
  const showToast = createCommentToast(PREFIX, (node) => document.body.appendChild(node), 2400);
  commentsState.querySessionId = commentsState.querySessionId ? commentsState.querySessionId.trim() : null;
  commentsState.querySessionStatus = commentsState.querySessionId ? 'loading' : 'none';

  // Pending comments live only in this page's memory (release-update.js asks before it switches pages).
  window.__cbdcHasPending = () => commentsState.pending.length > 0;
  window.__cbdcBuildBatchMessage = buildBatchMessage;
  window.__cbdcResolveTargetSession = resolveTargetSession;
  window.__cbdcMostRecentSessionId = mostRecentSessionId;
  installStyles();
  function resolveTargetSession(queryId, selectedId, queryStatus) {
    if (queryId && queryStatus === 'found') return queryId;
    if (queryId && queryStatus !== 'missing') return null;
    return selectedId || null;
  }

  function mostRecentSessionId(items) {
    if (items.length === 0) return null;
    // The list's rows carry updated_at as the column form's epoch minutes, and a query session's detail row as an
    // ISO string; sessionUpdatedMs (utils.js) reads both.
    return items.slice().sort((a, b) => sessionUpdatedMs(b) - sessionUpdatedMs(a))[0].id;
  }

  // The line range an entry names: one line, or its first and last.
  function lineRange(startLine, endLine) {
    return endLine === startLine ? `${startLine}` : `${startLine}-${endLine}`;
  }

  // What an entry keeps of the typed comment: a suggestion keeps it verbatim, a note trims it.
  function storedComment(isSuggestion, value) {
    return isSuggestion ? value : value.trim();
  }

  function appendQuote(lines, quote) {
    const parts = String(quote).slice(0, QUOTE_LIMIT).split('\n');
    if (parts.length === 1) {
      lines.push(`   ▸ "${parts[0]}"`);
      return;
    }
    lines.push(`   ▸ "${parts[0]}`);
    for (let i = 1; i < parts.length - 1; i++) lines.push(`      ${parts[i]}`);
    lines.push(`      ${parts[parts.length - 1]}"`);
  }

  function buildBatchMessage(context, entries, overall) {
    const ordered = entries.slice().sort((a, b) => {
      const pathOrder = a.filePath.localeCompare(b.filePath);
      if (pathOrder !== 0) return pathOrder;
      return a.startLine - b.startLine;
    });
    const lines = [
      `[Diff comments · ${context.repo} · ${context.base}..${context.head} @ ${context.headSha.slice(0, 7)}] ` +
        `(${ordered.length})`,
    ];
    const overallText = overall.trim();
    if (overallText) lines.push(`overall: ${overallText}`);
    lines.push('');

    for (let i = 0; i < ordered.length; i++) {
      const entry = ordered[i];
      const range = lineRange(entry.startLine, entry.endLine);
      const suggestion = entry.isSuggestion ? ' [suggestion]' : '';
      lines.push(`${i + 1}. ${entry.filePath}:${range} (${entry.side})${suggestion}`);
      appendQuote(lines, entry.quote);
      const commentLines = entry.comment.split('\n');
      if (entry.isSuggestion) {
        lines.push('   ↳ suggested replacement:');
        for (const line of commentLines) lines.push(`      ${line}`);
      } else {
        lines.push(`   ↳ ${commentLines[0]}`);
        for (let j = 1; j < commentLines.length; j++) lines.push(`      ${commentLines[j]}`);
      }
      if (i < ordered.length - 1) lines.push('');
    }
    return lines.join('\n');
  }

  function installStyles() {
    const style = document.createElement('style');
    style.textContent = `
    ` +
      /* A diff line's only control is the line comment button in its number cell, and a touch
         screen reveals it by a tap. The 24 px pointer floor sets the button's box, and the number
         cell takes the line's height so that box fills one row. The buttons of two neighbouring
         lines meet at their edges, so a press belongs to the line it covers. A 21 px line box draws
         the 24 px row. The number column widens by the box's own width, so a four-digit number keeps
         its whole text beside it. Side by side the width runs 4em to 5.4em; line by line it runs
         7.5em to 8.85em with 1.5em of left padding: the two 3.5em numbers must fit beside the padding,
         the borders and the cell's 1 px default padding, or the new number wraps under the next row.
         The code's left padding follows the width in both.
         Diff2html gives each side of a side-by-side view its own table, so these widths reach every
         diff table and both sides stay level line by line. */
      `
      .d2h-diff-table .d2h-code-line,
      .d2h-diff-table .d2h-code-side-line { line-height: 21px; }
      .d2h-diff-table .d2h-code-side-line { padding-left: 5.9em; padding-right: 4.5em;
        width: calc(100% - 10.4em); }
      .d2h-diff-table .d2h-code-side-linenumber { width: 5.4em; }
      .d2h-diff-table .d2h-code-line { padding-left: 9.35em; padding-right: 8em;
        width: calc(100% - 17.35em); }
      .d2h-diff-table .d2h-code-linenumber { width: 8.85em; padding-left: 1.5em; }
      .${PREFIX}-line > .d2h-code-linenumber,
      .${PREFIX}-line > .d2h-code-side-linenumber { height: 24px; }
      .${PREFIX}-add {
        display: inline-flex; align-items: center; justify-content: center;
        position: absolute; left: 2px; top: 50%; transform: translateY(-50%); z-index: 2;
        width: 24px; height: 24px; border: 0; border-radius: 5px; padding: 0;
        background: #2563eb; color: white; font: bold 14px/24px system-ui, sans-serif;
        cursor: pointer; opacity: 0; transition: opacity .1s;
      }
    ` +
      /* The box fills its cell's height and the cell clips its overflow, so the focus ring draws
         inside the box: white on the blue fill reads 4.83:1. */
      `
      .${PREFIX}-add:focus-visible { outline: 2px solid #fff; outline-offset: -3px; }
      .${PREFIX}-line:hover .${PREFIX}-add, .${PREFIX}-add:focus { opacity: 1; }
      .${PREFIX}-marked > td { box-shadow: inset 3px 0 #2563eb; }
      .${PREFIX}-selected > td { background: #dbeafe !important; }
      .${PREFIX}-editor-row > td { padding: 0 !important; background: #f8fafc !important; }
      .${PREFIX}-editor-spacer > td { padding: 0 !important; }
      .${PREFIX}-editor {
        box-sizing: border-box; position: sticky; left: 0;
        display: flex; flex-direction: column; gap: 8px; padding: 10px;
        border-top: 1px solid #93c5fd; border-bottom: 1px solid #93c5fd;
      }
    ` +
      /* A field's border is the only mark of its box. slate-300 draws 1.48:1 on the tray's
         white panel and 1.42:1 on the editor row's #f8fafc. Both fall under the 3:1 floor
         WCAG 1.4.11 sets for a UI component boundary. slate-500 draws 4.76:1, the tone the
         diff form's fields keep. The focus rule below paints blue over it. */
      `
      .${PREFIX}-editor textarea, .${PREFIX}-tray textarea {
        box-sizing: border-box; width: 100%; resize: vertical; border: 1px solid #64748b;
        border-radius: 6px; padding: 7px 8px; color: #0f172a; background: white;
        font: 12px/1.45 system-ui, sans-serif; outline: none;
      }
      .${PREFIX}-editor textarea { min-height: 86px; font-family: ui-monospace, SFMono-Regular, Menlo, monospace; }
      .${PREFIX}-editor textarea:focus, .${PREFIX}-tray textarea:focus {
        border-color: #2563eb; box-shadow: 0 0 0 2px rgba(37, 99, 235, .15);
      }
    ` +
      /* In the side-by-side format a phone's half pane is 157 px wide. The suggestion toggle and the
         two buttons cannot share one row there: without the wrap the row overflows past the screen's
         left edge and the table clips the toggle. */
      `
      .${PREFIX}-editor-footer, .${PREFIX}-tray-actions {
        display: flex; align-items: center; justify-content: flex-end; gap: 7px; flex-wrap: wrap;
      }
    ` +
      /* The suggestion toggle's label is its target. Its 13 px box and 12 px text draw 18 px tall on
         their own, under the 24 px pointer floor the editor's other controls keep. */
      `
      .${PREFIX}-suggestion { display: flex; align-items: center; gap: 5px; margin-right: auto; font-size: 12px; min-height: 24px; }
    ` +
      /* A secondary button fills white, so its border is the only mark of its box. slate-300 draws
         1.42:1 on the editor row and 1.48:1 on the tray's white panel. Both fall under the 3:1
         floor WCAG 1.4.11 sets for a UI component boundary. slate-500 draws 4.55:1 and 4.76:1,
         the tone the fields in both surfaces keep. The primary and send rules below paint blue
         over it. */
      `
      .${PREFIX}-editor button, .${PREFIX}-tray button {
        border: 1px solid #64748b; border-radius: 6px; padding: 5px 9px;
        background: white; color: #334155; font: 12px system-ui, sans-serif; cursor: pointer;
      }
      .${PREFIX}-editor .${PREFIX}-primary, .${PREFIX}-tray .${PREFIX}-send {
        border-color: #2563eb; background: #2563eb; color: white;
      }
      .${PREFIX}-tray button:disabled { cursor: not-allowed; opacity: .55; }
    ` +
      /* The header names the target session, which the select below also names. A long name
         stays on this one clamped line: wrapped, it takes more height than the tray has and
         pushes the list and actions past the tray's overflow clip. The open tray's half-viewport cap gives the
         header no minimum height in its flex column, so flex: none keeps the line; the list, which scrolls, takes
         the shrink. The tray's box and its folded line are diff_tray_bar.js's. */
      `
      .${PREFIX}-tray-header {
        flex: none; font-weight: 650; color: #334155;
        overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
      }
      .${PREFIX}-target { display: flex; flex-direction: column; gap: 4px; }
      .${PREFIX}-target select {
        width: 100%; border: 1px solid #64748b; border-radius: 6px; padding: 5px 7px;
        background: white; color: #0f172a; font: 12px system-ui, sans-serif;
      }
      .${PREFIX}-notice { display: none; padding: 6px 7px; border-radius: 6px; background: #fff7ed; color: #9a3412; }
      .${PREFIX}-overall { display: flex; flex-direction: column; gap: 4px; color: #475569; }
      .${PREFIX}-overall textarea { min-height: 54px; }
      .${PREFIX}-list { display: flex; flex-direction: column; gap: 6px; overflow: auto; }
      .${PREFIX}-item {
        display: flex; align-items: flex-start; gap: 7px; border: 1px solid #e2e8f0;
        border-radius: 6px; padding: 7px;
      }
      .${PREFIX}-item-body { flex: 1; min-width: 0; }
      .${PREFIX}-quote {
        overflow: hidden; text-overflow: ellipsis; white-space: nowrap; color: #64748b; font-style: italic;
      }
      .${PREFIX}-preview {
        display: -webkit-box; overflow: hidden; margin-top: 3px; overflow-wrap: anywhere;
        color: #0f172a; white-space: pre-line; -webkit-box-orient: vertical; -webkit-line-clamp: 3;
      }
      .${PREFIX}-item-controls { display: flex; flex-direction: column; gap: 4px; }
    ` +
      /* The tray's per-comment Edit and Remove controls take the 24 px pointer floor. At 10 px text
         and 3 px padding they draw 19 px tall on their own, under the floor WCAG 2.5.8 sets. */
      `
      .${PREFIX}-item-controls button { padding: 3px 6px; font-size: 10px; min-height: 24px; }
      .${PREFIX}-edit { min-height: 58px; font-family: ui-monospace, SFMono-Regular, Menlo, monospace !important; }
      .${PREFIX}-reason { display: none; padding: 6px 7px; border-radius: 6px; background: #fef2f2; color: #b91c1c; }
      .${PREFIX}-reason-loading { background: none; color: #64748b; }
      .${PREFIX}-toast {
        position: fixed; left: 50%; bottom: calc(18px + var(--cbdc-tray-h, 0px)); z-index: 30;
        transform: translateX(-50%);
        max-width: min(400px, calc(100vw - 24px)); border-radius: 999px; padding: 8px 12px;
        background: #166534; color: white; box-shadow: 0 10px 30px rgba(15, 23, 42, .25);
        font: 12px system-ui, sans-serif;
      }
      .${PREFIX}-toast-error { border-radius: 7px; background: #b91c1c; }
    `;
    document.head.appendChild(style);
  }
  function hunkHeadersByRow(table) {
    const headers = [];
    let current = '';
    const rows = table.querySelectorAll('tbody > tr');
    rows.forEach((row, index) => {
      const info = row.querySelector('.d2h-info .d2h-code-side-line');
      const text = info ? info.textContent.trim() : '';
      if (text.startsWith('@@')) current = text;
      headers[index] = current;
    });
    return headers;
  }
  function anchorForRow(row, body) {
    const side = row.dataset.cbdcSide || (row.dataset.cbdcNewLine ? 'new' : 'old');
    const line = Number(rawLineForSide(row, side));
    const file = body.__cbdcFile;
    const anchor = {
      filePath: file.path,
      side,
      startLine: line,
      endLine: line,
      hunkHeader: row.dataset.cbdcHunk,
      quote: '',
      comment: '',
      isSuggestion: false,
    };
    if (file.old_path) anchor.oldPath = file.old_path;
    return anchor;
  }

  // The row's line number on one side of the diff: that side's own cell, else the unified cell.
  function rawLineForSide(row, side) {
    return side === 'old' ? row.dataset.cbdcOldLine || row.dataset.cbdcLine
      : row.dataset.cbdcNewLine || row.dataset.cbdcLine;
  }

  function lineForSide(row, side) {
    const value = rawLineForSide(row, side);
    return value ? Number(value) : null;
  }

  function rowMatchesAnchor(row, anchor) {
    if (row.dataset.cbdcHunk !== anchor.hunkHeader) return false;
    if (row.dataset.cbdcSide && row.dataset.cbdcSide !== anchor.side) return false;
    const line = lineForSide(row, anchor.side);
    return line !== null && line >= anchor.startLine && line <= anchor.endLine;
  }

  function quoteForAnchor(body, anchor) {
    return Array.from(body.querySelectorAll(`.${PREFIX}-line`))
      .filter((row) => rowMatchesAnchor(row, anchor))
      .sort((a, b) => lineForSide(a, anchor.side) - lineForSide(b, anchor.side))
      .map((row) => row.dataset.cbdcCode)
      .join('\n')
      .slice(0, QUOTE_LIMIT);
  }

  function findAnchorRow(body, anchor, line) {
    return Array.from(body.querySelectorAll(`.${PREFIX}-line`)).find((row) => (
      row.dataset.cbdcHunk === anchor.hunkHeader &&
      (!row.dataset.cbdcSide || row.dataset.cbdcSide === anchor.side) &&
      lineForSide(row, anchor.side) === line
    ));
  }

  window.__cbdcParts = {
    commentsState, hunkHeadersByRow, PREFIX, FILE_BODY_SELECTOR, anchorForRow, findAnchorRow, quoteForAnchor,
    storedComment, TRAY_CLEARANCE, rowMatchesAnchor, outputEl, trayBar, mostRecentSessionId,
    resolveTargetSession, lineRange, QUOTE_LIMIT, buildBatchMessage, showToast
  };
})();
