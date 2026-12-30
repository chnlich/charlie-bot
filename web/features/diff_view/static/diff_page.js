(() => {
  const repoInput = document.getElementById('repo-input');
  const repoList = document.getElementById('repo-list');
  const baseInput = document.getElementById('base-input');
  const headInput = document.getElementById('head-input');
  const branchesList = document.getElementById('branches-list');
  const modeSelect = document.getElementById('mode-select');
  const formatSelect = document.getElementById('format-select');
  const form = document.getElementById('diff-form');
  const startEl = document.getElementById('start');
  const startReposEl = document.getElementById('start-repos');
  const startRepoListEl = document.getElementById('start-repo-list');
  const summaryEl = document.getElementById('summary');
  const loadingEl = document.getElementById('loading');
  const errorEl = document.getElementById('error');
  const emptyEl = document.getElementById('empty');
  const outputEl = document.getElementById('diff-output');

  // Bumped on every Compare so stale per-file fetches don't render into a newer view.
    const pageState = {
    comparisonToken: 0,
    comparison: null,
  };

  const STATUS_LABELS = { A: 'added', M: 'modified', D: 'deleted', R: 'renamed', C: 'copied', T: 'type changed' };
  const STATUS_CLASSES = {
    A: 'bg-green-100 text-green-700',
    M: 'bg-amber-100 text-amber-700',
    D: 'bg-red-100 text-red-700',
    R: 'bg-blue-100 text-blue-700',
    C: 'bg-blue-100 text-blue-700',
    T: 'bg-purple-100 text-purple-700',
  };

  // The added-line figures are body text on the row's slate-50 and the summary's white. green-700 holds 4.9:1 and
  // 5.0:1 there. green-600 held 3.2:1 and 3.3:1, under the 4.5:1 floor for text this size.
  const ADDED_COUNT_CLASS = 'text-green-700';

  // The lines one expand click reveals. A gap this size or smaller expands in one click.
  const EXPAND_STEP = 20;

  function show(el) { el.classList.remove('hidden'); el.classList.add('flex'); }
  function hide(el) { el.classList.add('hidden'); el.classList.remove('flex'); }
  function setError(msg, title) {
    errorEl.textContent = msg;
    errorEl.title = title || '';
    errorEl.classList.remove('hidden');
  }
  function clearError() { errorEl.classList.add('hidden'); errorEl.textContent = ''; errorEl.title = ''; }
  function clearOutput() {
    outputEl.innerHTML = '';
    emptyEl.classList.add('hidden');
    summaryEl.innerHTML = '';
    summaryEl.classList.add('hidden');
  }
  function responseDetail(data, status) {
    const detail = (data && (data.detail?.message || data.detail)) || `HTTP ${status}`;
    return typeof detail === 'string' ? detail : JSON.stringify(detail);
  }

  // git answers an unresolvable ref with `fatal: ambiguous argument '<ref>^{commit}': unknown revision or path not
  // in the working tree.` and then the shell syntax that separates paths from revisions. This form has a Base and a
  // Head field and no shell, so the box names the field the ref came from. git's line stays as the box's title.
  const UNRESOLVED_REF =
    /fatal: ambiguous argument '(.+?)\^\{commit\}': unknown revision or path not in the working tree\./;

  function refField(ref, params) {
    if (params && ref === params.base) return 'Base';
    if (params && ref === params.head) return 'Head';
    return 'Ref';
  }

  function detailMessage(detail, params) {
    const match = UNRESOLVED_REF.exec(detail);
    if (!match) return detail;
    return `${refField(match[1], params)} '${match[1]}' is not a commit in this repository.`;
  }

  // The expand strips render inside diff2html's tables, so their look comes from a style block here.
  // Each cbdx- class exists only in that block, so a rename has to move its rule with the name.
  installStyles();

  function installStyles() {
    const style = document.createElement('style');
    style.textContent = `
      .cbdx-gap-row > td { padding: 0; background: #f8fafc; border-top: 1px solid #e2e8f0; border-bottom: 1px solid #e2e8f0; }
      .cbdx-gap-cell { display: flex; align-items: center; gap: 6px; padding: 2px 8px; white-space: nowrap; }
    ` +
      /* A side-by-side pane scrolls its own table sideways when a line is wider than the pane, so the table
         can stand wider than the window. The gap strip belongs to the visible pane, not to the table. The
         controls stick to the pane's left edge and the count to its right, or a wide line would push them
         past the edge and hide them. Both stick at the strip's 8 px side padding, not on the pane's border.
         A line-by-line strip's count follows its buttons, so that strip sticks as one piece: buttons that stuck
         alone would slide over the count. */
      `
      .cbdx-gap-controls { display: flex; align-items: center; gap: 6px; }
      .d2h-file-side-diff .cbdx-gap-controls { position: sticky; left: 8px; }
      .d2h-file-diff .cbdx-gap-cell { position: sticky; left: 0; width: fit-content; }
      .cbdx-expand { display: inline-flex; align-items: center; min-height: 24px; border: 1px solid #cbd5e1;
        border-radius: 6px; padding: 2px 8px; background: white; color: #334155; font: 12px system-ui, sans-serif;
        cursor: pointer; }
      .cbdx-expand:hover { border-color: #2563eb; color: #2563eb; }
      .cbdx-expand:disabled { cursor: not-allowed; opacity: .55; }
      .cbdx-gap-count { color: #64748b; font-size: 11px; }
    ` +
      /* A side-by-side gap's last strip carries the count alone. Its 24 px minimum height matches the control
         strip's buttons, so both panes' strip rows keep one height and the lines under them stay level. */
      `
      .cbdx-gap-count-end { display: inline-flex; align-items: center; min-height: 24px; margin-left: auto;
        position: sticky; right: 8px; }
      .cbdx-gap-error { color: #b91c1c; font-size: 12px; }
    ` +
      /* A side-by-side pane is half the window, and on a phone it is narrower than these controls: 190 px for
         two buttons, 298 px for three. The pane measures its strip here, so a strip that would not fit stacks
         its buttons in one column. Both panes' cells then take the stacked height, keeping the code lines under
         them level. */
      `
      .d2h-file-side-diff { container-type: inline-size; }
      @container (max-width: 210px) {
        .cbdx-gap-stack { min-height: 58px; }
        .cbdx-gap-stack .cbdx-gap-controls { flex-direction: column; }
      }
      @container (max-width: 320px) {
        .cbdx-gap-stack-three { min-height: 88px; }
        .cbdx-gap-stack-three .cbdx-gap-controls { flex-direction: column; }
      }
    ` +
      /* A phone's line-by-line table can stand wider than the screen too. The strip keeps its controls and
         count together at the left there, and a strip too wide for the screen wraps rather than hide one. */
      `
      @media (max-width: 768px) {
        .cbdx-gap-cell { flex-wrap: wrap; }
      }
    `;
    document.head.appendChild(style);
  }

  // The one error shape for the page-level fetches: a network failure or a
  // non-JSON body reports through setError after reset() restores the page's
  // idle chrome. The ok-check stays at the call site.
  async function fetchJson(url, reset) {
    let resp;
    try {
      resp = await fetch(url);
    } catch (e) {
      reset();
      setError(`Network error: ${e.message}`);
      return null;
    }

    let data = null;
    try {
      data = await resp.json();
    } catch (e) {
      reset();
      setError(`Server returned non-JSON response (HTTP ${resp.status})`);
      return null;
    }
    return { resp, data };
  }

  // A phone shows one code column: side-by-side halves the width and cuts the changed
  // line, while line-by-line keeps the whole line on the width the phone has. A wider
  // window starts side-by-side, the Format select still offers either, and a URL's
  // outputFormat wins over this default.
  function defaultOutputFormat() {
    return window.matchMedia('(max-width: 768px)').matches ? 'line-by-line' : 'side-by-side';
  }

  // The refs the form starts with. They are the fields' values rather than
  // their hints, so Compare acts on the refs the reader sees.
  const DEFAULT_BASE = 'main';
  const DEFAULT_HEAD = 'HEAD';

  function readQuery() {
    const p = new URLSearchParams(location.search);
    return {
      repo: p.get('repo') || '',
      base: p.get('base') || DEFAULT_BASE,
      head: p.get('head') || DEFAULT_HEAD,
      // Only a URL that names all three refs asks for its own comparison. The
      // defaults fill the form without starting one.
      named: Boolean(p.get('repo') && p.get('base') && p.get('head')),
      mode: p.get('mode') || 'three-dot',
      outputFormat: p.get('outputFormat') || defaultOutputFormat(),
      session: p.get('session') || '',
    };
  }

  function writeQuery({ repo, base, head, mode, outputFormat }) {
    const p = new URLSearchParams(location.search);
    for (const key of ['repo', 'base', 'head', 'mode', 'outputFormat']) p.delete(key);
    if (repo) p.set('repo', repo);
    if (base) p.set('base', base);
    if (head) p.set('head', head);
    if (mode) p.set('mode', mode);
    if (outputFormat) p.set('outputFormat', outputFormat);
    const qs = p.toString();
    history.replaceState(null, '', qs ? `?${qs}` : location.pathname);
  }

  async function loadRepos() {
    try {
      const r = await fetch('/api/git/repos');
      if (!r.ok) return;
      const repos = await r.json();
      repoList.innerHTML = '';
      startRepoListEl.innerHTML = '';
      for (const repo of repos) {
        const opt = document.createElement('option');
        opt.value = repo.path;
        opt.label = repo.label;
        repoList.appendChild(opt);
        startRepoListEl.appendChild(startRepoButton(repo));
      }
      if (repos.length > 0) startReposEl.classList.remove('hidden');
    } catch (e) {
      // Free-text fallback — datalist is just a hint.
    }
  }

  // One start-guide button per repository: a click fills Repo and moves the cursor to Base.
  function startRepoButton(repo) {
    const button = document.createElement('button');
    button.type = 'button';
    button.className =
      'font-mono text-xs px-2 py-1 max-w-full truncate rounded border border-slate-300 bg-white text-slate-800 ' +
      'hover:border-blue-500 hover:text-blue-700';
    button.textContent = repo.label;
    button.title = repo.path;
    button.addEventListener('click', () => {
      repoInput.value = repoInput.defaultValue = repo.path;
      loadBranches(repo.path);
      baseInput.focus();
    });
    return button;
  }

  async function loadBranches(repo) {
    branchesList.innerHTML = '';
    if (!repo) return;
    try {
      const r = await fetch(`/api/git/branches?repo=${encodeURIComponent(repo)}`);
      if (!r.ok) return;
      const branches = await r.json();
      for (const name of branches) {
        const opt = document.createElement('option');
        opt.value = name;
        branchesList.appendChild(opt);
      }
    } catch (e) {
      // Free-text fallback.
    }
  }

  function statusBadge(status) {
    const span = document.createElement('span');
    span.textContent = status;
    span.title = STATUS_LABELS[status] || status;
    span.className =
      `inline-flex items-center justify-center w-5 h-5 rounded text-xs font-bold shrink-0 ${
        STATUS_CLASSES[status] || 'bg-slate-100 text-slate-700'}`;
    return span;
  }

  // The vendored diff2html build carries no highlighter of its own: it takes the page's highlight.js.
  function renderFileDiff(container, diffText) {
    const ui = new Diff2HtmlUI(container, diffText, {
      drawFileList: false,
      matching: 'lines',
      outputFormat: formatSelect.value,
    }, window.hljs);
    ui.draw();
    ui.highlightCode();
    return ui;
  }

  // The "@@ -a,b +c,d @@" headers of the diff text, in order. git omits a count of one.
  function parseHunks(diffText) {
    const hunks = [];
    for (const line of String(diffText).split('\n')) {
      const match = line.match(/^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/);
      if (match) {
        hunks.push({
          a: Number(match[1]),
          b: match[2] === undefined ? 1 : Number(match[2]),
          c: Number(match[3]),
          d: match[4] === undefined ? 1 : Number(match[4]),
        });
      }
    }
    return hunks;
  }

  // The hidden unchanged runs around the hunks: before the first hunk, between hunks, and after the last one.
  // Each gap carries both sides' inclusive line ranges and the index of the hunk that follows it.
  // The bottom gap carries hunks.length. Both sides' ranges hold the same lines, so both have the same length.
  function hiddenGaps(hunks, baseTotal, headTotal) {
    const gaps = [];
    let oldEnd = 0;
    let newEnd = 0;
    hunks.forEach((hunk, index) => {
      const oldLast = hunk.b > 0 ? hunk.a - 1 : hunk.a;
      const newLast = hunk.d > 0 ? hunk.c - 1 : hunk.c;
      if (oldLast >= oldEnd + 1) {
        gaps.push({oldLo: oldEnd + 1, oldHi: oldLast, newLo: newEnd + 1, newHi: newLast, hunkIndex: index});
      }
      oldEnd = hunk.b > 0 ? hunk.a + hunk.b - 1 : hunk.a;
      newEnd = hunk.d > 0 ? hunk.c + hunk.d - 1 : hunk.c;
    });
    if (hunks.length > 0 && headTotal >= newEnd + 1) {
      gaps.push({oldLo: oldEnd + 1, oldHi: baseTotal, newLo: newEnd + 1, newHi: headTotal, hunkIndex: hunks.length});
    }
    return gaps;
  }

  // The new-side range one control reveals: `up` the 20 lines above the gap's bottom edge, `down` the 20 below
  // its top edge, `whole` the gap itself. A gap of EXPAND_STEP lines or fewer reveals whole in one click.
  function revealRange(gap, direction) {
    const size = gap.newHi - gap.newLo + 1;
    if (direction === 'whole' || size <= EXPAND_STEP) return [gap.newLo, gap.newHi];
    if (direction === 'up') return [gap.newHi - EXPAND_STEP + 1, gap.newHi];
    return [gap.newLo, gap.newLo + EXPAND_STEP - 1];
  }

  // Both diff endpoints take the same four comparison selectors. Single-file
  // requests add path/old_path/force on top via qs.set.
  function diffQuery(params) {
    return new URLSearchParams({
      repo: params.repo,
      base: params.base,
      head: params.head,
      mode: params.mode,
    });
  }

  async function fetchFileDiff(params, path, force, oldPath) {
    const qs = diffQuery(params);
    qs.set('path', path);
    if (oldPath) qs.set('old_path', oldPath);
    if (force) qs.set('force', 'true');
    const resp = await fetch(`/api/git/diff/file?${qs.toString()}`);
    const data = await resp.json();
    if (!resp.ok) {
      throw new Error(detailMessage(responseDetail(data, resp.status), params));
    }
    return data;
  }

  // One side's line span of the file at its resolved revision.
  async function fetchLines(params, path, side, start, end) {
    const qs = diffQuery(params);
    qs.set('path', path);
    qs.set('side', side);
    qs.set('start', String(start));
    qs.set('end', String(end));
    const resp = await fetch(`/api/git/diff/lines?${qs.toString()}`);
    const data = await resp.json();
    if (!resp.ok) {
      throw new Error(detailMessage(responseDetail(data, resp.status), params));
    }
    return data;
  }

  // A context row in the unified format: one row carrying both sides' numbers. The markup classes are the ones
  // diff2html renders, so the diff stylesheet and the comment decoration treat a revealed row like any other
  // context row.
  function buildUnifiedRow(oldLine, newLine, text, lang) {
    const row = document.createElement('tr');
    const numberCell = document.createElement('td');
    numberCell.className = 'd2h-code-linenumber d2h-cntx';
    const oldNumber = document.createElement('div');
    oldNumber.className = 'line-num1';
    oldNumber.textContent = oldLine;
    const newNumber = document.createElement('div');
    newNumber.className = 'line-num2';
    newNumber.textContent = newLine;
    numberCell.append(oldNumber, newNumber);
    const codeCell = document.createElement('td');
    codeCell.className = 'd2h-cntx';
    codeCell.appendChild(codeLineDiv('d2h-code-line', text, lang));
    row.append(numberCell, codeCell);
    return row;
  }

  // A context row in one side-by-side table: one row carrying its own side's number and text.
  function buildSideRow(line, text, lang) {
    const row = document.createElement('tr');
    const numberCell = document.createElement('td');
    numberCell.className = 'd2h-code-side-linenumber d2h-cntx';
    numberCell.textContent = line;
    const codeCell = document.createElement('td');
    codeCell.className = 'd2h-cntx';
    codeCell.appendChild(codeLineDiv('d2h-code-side-line', text, lang));
    row.append(numberCell, codeCell);
    return row;
  }

  function codeLineDiv(className, text, lang) {
    const div = document.createElement('div');
    div.className = className;
    const prefix = document.createElement('span');
    prefix.className = 'd2h-code-line-prefix';
    prefix.textContent = ' ';
    const code = document.createElement('span');
    code.className = lang ? `d2h-code-line-ctn hljs ${lang}` : 'd2h-code-line-ctn';
    if (text === '') {
      code.appendChild(document.createElement('br'));
    } else {
      code.textContent = text;
    }
    div.append(prefix, code);
    return div;
  }

  window.__cbdiffPageParts = {
    parseHunks, hiddenGaps, EXPAND_STEP, fetchLines, buildUnifiedRow, buildSideRow, revealRange, pageState,
    fetchFileDiff, renderFileDiff, statusBadge, ADDED_COUNT_CLASS, summaryEl, clearError, clearOutput, startEl,
    show, loadingEl, diffQuery, fetchJson, hide, responseDetail, setError, detailMessage, emptyEl, outputEl,
    repoInput, baseInput, headInput, modeSelect, formatSelect, form, writeQuery, loadBranches, readQuery,
    loadRepos
  };
})();
