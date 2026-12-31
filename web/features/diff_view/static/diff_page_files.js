(() => {
  const {
    parseHunks, hiddenGaps, EXPAND_STEP, fetchLines, buildUnifiedRow, buildSideRow, revealRange, pageState,
    fetchFileDiff, renderFileDiff, statusBadge, ADDED_COUNT_CLASS, summaryEl, clearError, clearOutput, startEl,
    show, loadingEl, diffQuery, fetchJson, hide, responseDetail, setError, detailMessage, emptyEl, outputEl,
    repoInput, baseInput, headInput, modeSelect, formatSelect, form, writeQuery, loadBranches, readQuery,
    loadRepos
  } = window.__cbdiffPageParts;
  // The largest change the automatic open renders, in added plus deleted lines (the list carries these) and in diff
  // bytes (the diff answer carries these; one minified line can be megabytes).
  const AUTO_OPEN_MAX_LINES = 1500;
  const AUTO_OPEN_MAX_BYTES = 300000;

  // Asks a row's capped preview to show its whole diff: lines revealed or a comment may sit past the cap.
  function showWhole(body) {
    body.dispatchEvent(new CustomEvent('cbdiff:show-whole'));
  }

  function changedLines(file) {
    return file.additions + file.deletions;
  }

  // The file whose diff opens after load: the largest change within the line limit, the first of equals. A file
  // without line counts (binary, or a move with no edit) has nothing to preview.
  function autoOpenFile(files) {
    let chosen = null;
    for (const file of files) {
      const lines = changedLines(file);
      if (lines === 0 || lines > AUTO_OPEN_MAX_LINES) continue;
      if (!chosen || lines > changedLines(chosen)) chosen = file;
    }
    return chosen;
  }

  // The expand controls of one rendered file: a strip at each hidden gap. A side-by-side file draws one strip row
  // per pane. Its first pane's strip carries the expand up, expand down and whole-file buttons. Its last strip
  // carries the hidden-line count. A single-table file draws both in its one strip. Revealed rows go in place
  // with both sides' line numbers, and the strip stays at the gap's top edge while its blocks of revealed rows
  // keep their line order.
  function installExpandControls(body, container, file, params, data, token) {
    const hunks = parseHunks(data.diff);
    const gaps = hiddenGaps(hunks, data.base_total || 0, data.head_total || 0);
    if (hunks.length === 0 || gaps.length === 0) return;
    const wrapper = container.querySelector('.d2h-file-wrapper');
    if (!wrapper) return;
    const sideDiffs = wrapper.querySelectorAll('.d2h-file-side-diff');
    const unified = sideDiffs.length === 0;
    const tables = unified
      ? [wrapper.querySelector('.d2h-diff-table')]
      : Array.from(sideDiffs, (sideDiff) => sideDiff.querySelector('table'));
    const lang = wrapper.getAttribute('data-lang') || '';
    // The read pins the revisions the served diff was built between.
    // A ref that moves mid-view cannot pair revealed lines with the hunk headers they number against.
    const lineParams = {repo: params.repo, base: data.base_sha, head: data.head_sha, mode: params.mode};

    gaps.forEach((gap) => {
      gap.blocks = [];
      gap.cells = [];
      gap.stripRows = tables.map(() => buildStripRow(gap));
      renderGap(gap);
      renderStripContent(gap);
    });

    // The row the gap's region sits in front of: the hunk that follows it, or the table's end for the bottom gap.
    function anchorFor(gap, table) {
      if (gap.hunkIndex >= hunks.length) return null;
      let seen = -1;
      for (const row of table.querySelectorAll('tr')) {
        if (row.querySelector('td.d2h-info')) {
          seen += 1;
          if (seen === gap.hunkIndex) return row;
        }
      }
      return null;
    }

    // The strip's flex content sits in a div inside the cell. A td that is itself the flex container stops
    // sizing as a table cell, so its colspan no longer reaches across the row.
    function buildStripRow(gap) {
      const row = document.createElement('tr');
      row.className = 'cbdx-gap-row';
      const cell = document.createElement('td');
      cell.colSpan = 2;
      const strip = document.createElement('div');
      strip.className = 'cbdx-gap-cell';
      cell.appendChild(strip);
      row.appendChild(cell);
      gap.cells.push(strip);
      return row;
    }

    function stripButton(gap, label, direction, icon) {
      const button = document.createElement('button');
      button.type = 'button';
      button.className = 'cbdx-expand';
      button.textContent = label;
      if (icon) {
        const mark = document.createElement('span');
        mark.innerHTML = `${cbIcon(icon, 12)} `;
        button.insertBefore(mark, button.firstChild);
      }
      button.addEventListener('click', () => {
        if (direction === 'all') revealAll();
        else revealGap(gap, direction);
      });
      return button;
    }

    // The strip's controls, drawn once for the gap: both directions for a gap that outlives one click, the gap
    // itself otherwise, and the whole file. A side-by-side file carries one strip row per pane to hold the two
    // sides' lines level. The gap is one region with one set of controls, so the first strip draws the buttons
    // and the last carries the count. A single-table file draws both in its one strip.
    function renderStripContent(gap) {
      const size = gap.newHi - gap.newLo + 1;
      const directionButtons = size <= EXPAND_STEP
        ? [stripButton(gap, `Expand ${size} ${size === 1 ? 'line' : 'lines'}`, 'whole')]
        : [stripButton(gap, 'Expand up', 'up', 'expand-up'), stripButton(gap, 'Expand down', 'down', 'expand-down')];
      const fileButton = stripButton(gap, 'Whole file', 'all');
      fileButton.className = 'cbdx-expand cbdx-whole';
      const count = document.createElement('span');
      count.className = 'cbdx-gap-count';
      count.textContent = `${size} hidden ${size === 1 ? 'line' : 'lines'}`;
      const error = document.createElement('span');
      error.className = 'cbdx-gap-error';
      const controls = document.createElement('div');
      controls.className = 'cbdx-gap-controls';
      controls.append(...directionButtons, fileButton);
      const first = gap.cells[0];
      const last = gap.cells[gap.cells.length - 1];
      gap.cells.forEach((cell) => {
        cell.innerHTML = '';
        cell.classList.remove('cbdx-gap-stack', 'cbdx-gap-stack-three');
      });
      first.append(controls);
      if (last === first) {
        first.append(count, error);
      } else {
        // A side-by-side strip's two cells take one height, so the style block can stack a narrow pane's
        // controls without moving the other pane's lines. The three-button strip needs a taller cell.
        const stack = ['cbdx-gap-stack'];
        if (directionButtons.length === 2) stack.push('cbdx-gap-stack-three');
        first.classList.add(...stack);
        last.classList.add(...stack);
        first.append(error);
        count.classList.add('cbdx-gap-count-end');
        last.append(count);
      }
    }

    function setStripDisabled(gap, disabled) {
      gap.cells.forEach((cell) => {
        cell.querySelectorAll('button.cbdx-expand').forEach((button) => {
          button.disabled = disabled;
        });
      });
    }

    function showGapError(gap, message) {
      gap.cells.forEach((cell) => {
        const error = cell.querySelector('.cbdx-gap-error');
        if (error) error.textContent = `Failed to load lines: ${message}`;
      });
    }

    // Moves the strip and every revealed block of the gap into the region in front of its anchor, in line order.
    function renderGap(gap) {
      tables.forEach((table, index) => {
        const tbody = table.querySelector('tbody');
        const anchor = anchorFor(gap, table);
        const stripRow = gap.stripRows[index];
        if (anchor) anchor.parentNode.insertBefore(stripRow, anchor);
        else tbody.appendChild(stripRow);
        let last = stripRow;
        gap.blocks.forEach((block) => {
          block.rows[index].forEach((row) => {
            last.parentNode.insertBefore(row, last.nextSibling);
            last = row;
          });
        });
      });
    }

    async function fetchLinesPair(gap, newLo, newHi) {
      const count = newHi - newLo + 1;
      const oldLo = gap.oldLo + (newLo - gap.newLo);
      const [head, base] = await Promise.all([
        fetchLines(lineParams, file.path, 'head', newLo, newHi),
        fetchLines(lineParams, file.old_path || file.path, 'base', oldLo, oldLo + count - 1),
      ]);
      if (head.lines.length === 0 || head.lines.length !== base.lines.length) {
        throw new Error('the two sides disagree on the revealed range');
      }
      return {head, base};
    }

    function buildBlock(pair) {
      const rows = tables.map((table, index) => {
        const oldSide = !unified && index === 0;
        return pair.head.lines.map((headLine, offset) => {
          const baseLine = pair.base.lines[offset];
          return unified
            ? buildUnifiedRow(baseLine.line, headLine.line, headLine.text, lang)
            : buildSideRow(oldSide ? baseLine.line : headLine.line, oldSide ? baseLine.text : headLine.text, lang);
        });
      });
      return {newLo: pair.head.start, newHi: pair.head.end, rows};
    }

    function updateGapBounds(gap, direction, newLo, newHi) {
      const count = newHi - newLo + 1;
      if (direction === 'up') {
        gap.newHi = newLo - 1;
        gap.oldHi -= count;
      } else if (direction === 'down') {
        gap.newLo = newHi + 1;
        gap.oldLo += count;
      } else {
        gap.newLo = newHi + 1;
        gap.newHi = newLo - 1;
        gap.oldLo += count;
        gap.oldHi -= count;
      }
    }

    function refreshStrip(gap) {
      if (gap.newLo > gap.newHi) {
        gap.stripRows.forEach((row) => row.remove());
        gap.stripRows = null;
        gap.cells = [];
        return;
      }
      renderStripContent(gap);
    }

    async function revealGap(gap, direction) {
      if (gap.inFlight || !gap.stripRows) return;
      const [newLo, newHi] = revealRange(gap, direction);
      gap.inFlight = true;
      setStripDisabled(gap, true);
      let pair;
      try {
        pair = await fetchLinesPair(gap, newLo, newHi);
      } catch (e) {
        showGapError(gap, e.message);
        return;
      } finally {
        gap.inFlight = false;
        setStripDisabled(gap, false);
      }
      if (token !== pageState.comparisonToken) return;
      const block = buildBlock(pair);
      gap.blocks.push(block);
      gap.blocks.sort((first, second) => first.newLo - second.newLo);
      updateGapBounds(gap, direction, newLo, newHi);
      showWhole(body);
      renderGap(gap);
      refreshStrip(gap);
      if (body.__cbdiffUi) body.__cbdiffUi.highlightCode();
      body.dispatchEvent(new CustomEvent('cbdiff:file-rendered', {
        bubbles: true,
        detail: {body, container, file},
      }));
    }

    // The whole file: every gap's remaining hidden lines, each once.
    async function revealAll() {
      for (const gap of gaps) {
        if (gap.stripRows) await revealGap(gap, 'whole');
      }
    }
  }

  // What a diff with no hunk changed, or null for a diff with lines to draw. diff2html draws an empty table with
  // its own scrollbars for such a diff, and calls a changed mode or a new empty file "File without changes".
  function noLineChangeNote(diffText) {
    const lines = diffText.split('\n');
    if (lines.some((line) => line.startsWith('@@'))) return null;
    const header = (prefix) => lines.find((line) => line.startsWith(prefix));
    if (header('Binary files ') || header('GIT binary patch')) return 'Binary file: no line diff.';
    const oldMode = header('old mode ');
    const newMode = header('new mode ');
    if (oldMode && newMode) {
      return `File mode changed from ${oldMode.slice(9)} to ${newMode.slice(9)}. No line changes.`;
    }
    if (header('new file mode ')) return 'Empty file added.';
    if (header('deleted file mode ')) return 'Empty file deleted.';
    return 'No line changes.';
  }

  // Fetch one file's diff into a row body and render it. force=true bypasses the
  // server-side per-file cap (used by the "load anyway" placeholder). preview=true is the automatic open, which holds
  // back a diff over AUTO_OPEN_MAX_BYTES behind the same placeholder.
  async function loadFileInto(body, params, file, token, {force, preview}) {
    body.innerHTML =
      `<div class="px-3 py-2 text-xs text-slate-500 flex items-center gap-2">${cbIcon('loading', 18, 'spinner')}Loading…</div>`;
    let data;
    try {
      data = await fetchFileDiff(params, file.path, force, file.old_path);
    } catch (e) {
      if (token !== pageState.comparisonToken) return;
      body.innerHTML = '';
      const err = document.createElement('div');
      err.className = 'px-3 py-2 text-sm text-red-700 bg-red-50';
      err.textContent = `Failed to load ${file.path}: ${e.message}`;
      body.appendChild(err);
      return;
    }
    if (token !== pageState.comparisonToken) return;
    body.innerHTML = '';

    if (data.too_large || (preview && data.size_bytes > AUTO_OPEN_MAX_BYTES)) {
      const placeholder = document.createElement('button');
      placeholder.type = 'button';
      placeholder.className = 'w-full text-left px-3 py-2 text-sm text-amber-700 bg-amber-50 hover:bg-amber-100';
      placeholder.textContent =
        `${data.size_bytes.toLocaleString('en-US')} bytes — too large to render, click to load anyway`;
      placeholder.addEventListener('click', () => {
        showWhole(body);
        loadFileInto(body, params, file, token, {force: true, preview: false});
      });
      body.appendChild(placeholder);
      return;
    }

    const diffText = data.diff || '';
    const note = diffText.trim() ? noLineChangeNote(diffText) : 'No changes to display.';
    if (note) {
      const none = document.createElement('div');
      none.className = 'px-3 py-2 text-xs text-slate-500 italic';
      none.textContent = note;
      body.appendChild(none);
      return;
    }
    const container = document.createElement('div');
    body.appendChild(container);
    body.__cbdiffUi = renderFileDiff(container, diffText);
    body.dispatchEvent(new CustomEvent('cbdiff:file-rendered', {
      bubbles: true,
      detail: { body, container, file },
    }));
    installExpandControls(body, container, file, params, data, token);
  }

  // Appends text to el with a <wbr> between the parts, the places a long path may wrap. A <wbr> adds no text.
  function appendBreakable(el, parts) {
    parts.forEach((part, i) => {
      if (i > 0) el.append(document.createElement('wbr'));
      el.append(document.createTextNode(part));
    });
  }

  function changeBar(file, largest) {
    const bar = document.createElement('span');
    bar.className = 'diff-file-bar';
    for (const [count, color] of [[file.additions, 'bg-green-600'], [file.deletions, 'bg-red-500']]) {
      if (count === 0) continue;
      const part = document.createElement('span');
      part.className = color;
      part.style.width = `${(count / largest) * 100}%`;
      bar.append(part);
    }
    return bar;
  }

  // One file's row under its directory's header, and the open call of the automatic preview. largest is the
  // comparison's largest changedLines, the change bar's full length.
  function buildFileRow(params, file, token, largest) {
    const row = document.createElement('div');
    row.className = 'border border-slate-200 rounded mb-2 overflow-hidden';

    // Desktop: one line of chevron, status, counts with the change bar, then the file name. A phone lays the row out
    // as the diff page's `.diff-file-row` grid, where a move's source label takes a second line.
    const header = document.createElement('button');
    header.type = 'button';
    header.className =
      'diff-file-row w-full flex items-center gap-3 px-3 py-2 bg-slate-50 hover:bg-slate-100 text-left';

    // The mark turns a quarter when the row opens, so it carries the file's open state. The 9 px chevron keeps
    // the 9.23 px-wide box of the glyph it replaced, so the row's text keeps its column. slate-500 draws 4.55:1
    // on the row's slate-50 and 4.34:1 on its hover tone, over the 3:1 floor a graphical mark keeps.
    const chevron = document.createElement('span');
    chevron.innerHTML = cbIcon('disclosure', 9);
    chevron.className = 'diff-file-chevron text-slate-500 text-xs shrink-0 transition-transform';

    const badge = statusBadge(file.status);
    badge.classList.add('diff-file-badge');

    // The line counts sit in a fixed-width pair, so the + and - figures of every row line up in one column.
    // A count of zero draws no figure. A red "-0" reads as a deletion that did not happen, and the fixed-width
    // slot keeps the other figure in its column without it.
    const counts = document.createElement('span');
    counts.className = 'diff-file-counts flex font-mono text-xs whitespace-nowrap shrink-0';
    const add = document.createElement('span');
    add.className = 'w-10 text-right ' + ADDED_COUNT_CLASS;
    add.textContent = file.additions > 0 ? `+${file.additions}` : '';
    const del = document.createElement('span');
    del.className = 'ml-1.5 w-10 text-left text-red-600';
    del.textContent = file.deletions > 0 ? `-${file.deletions}` : '';
    counts.append(add, del);
    const stat = document.createElement('span');
    stat.className = 'diff-file-stat flex items-center gap-2 shrink-0';
    stat.append(counts, changeBar(file, largest));

    const pathEl = document.createElement('span');
    pathEl.title = file.path;
    pathEl.className = 'diff-file-path flex flex-1 min-w-0 font-mono text-sm whitespace-nowrap max-sm:contents';
    const name = document.createElement('span');
    name.className = 'diff-file-name shrink-0 font-semibold text-slate-900';
    // A phone's wrapped name breaks after a dot, underscore or hyphen rather than inside a word.
    const fileName = file.path.slice(file.path.lastIndexOf('/') + 1);
    appendBreakable(name, fileName.match(/[^._-]*[._-]+|[^._-]+$/g) || []);
    pathEl.append(name);
    // A move's row names the path it came from. The diff's own file header carries that pair, and the page
    // hides that header, so without this line the source path appears nowhere on the page.
    if (file.old_path) {
      const source = document.createElement('span');
      source.className = 'diff-file-rename';
      source.textContent = `${file.status === 'C' ? 'copied' : 'renamed'} from ${file.old_path}`;
      pathEl.append(source);
    }

    header.append(chevron, badge, stat, pathEl);

    const body = document.createElement('div');
    body.className = 'hidden';

    // Shown under a preview that cuts its diff off.
    const more = document.createElement('button');
    more.type = 'button';
    more.className =
      'hidden w-full min-h-[2rem] border-t border-slate-200 bg-slate-50 hover:bg-slate-100 text-sm text-blue-700';
    more.textContent = 'Show whole diff';

    let expanded = false;
    let previewObserver = null;
    function endPreview() {
      if (previewObserver) previewObserver.disconnect();
      previewObserver = null;
      body.classList.remove('diff-preview');
      more.classList.add('hidden');
    }
    more.addEventListener('click', endPreview);
    body.addEventListener('cbdiff:show-whole', endPreview);

    async function open(preview) {
      expanded = true;
      chevron.style.transform = 'rotate(90deg)';
      body.classList.remove('hidden');
      if (preview) body.classList.add('diff-preview');
      await loadFileInto(body, params, file, token, {force: false, preview});
      // Gone when the reader closed the row or a comment asked for the whole diff while it loaded.
      if (!body.classList.contains('diff-preview')) return;
      const content = body.children[0];
      // Watched, since a resized window rewraps the lines and moves the cap.
      previewObserver = new ResizeObserver(() => {
        more.classList.toggle('hidden', content.offsetHeight <= body.clientHeight);
      });
      previewObserver.observe(content);
      previewObserver.observe(body);
    }

    header.addEventListener('click', () => {
      if (!expanded) {
        open(false);
        return;
      }
      // Collapse: drop the rendered diff so only expanded files stay in the DOM.
      expanded = false;
      endPreview();
      body.innerHTML = '';
      body.classList.add('hidden');
      chevron.style.transform = '';
      body.dispatchEvent(new CustomEvent('cbdiff:file-collapsed', {
        bubbles: true,
        detail: { body, file },
      }));
    });

    row.append(header, body, more);
    return {row, openPreview: () => open(true)};
  }

  // The list by directory: one header for each directory path, in the order git first names it, over its files' rows.
  // A moved file sits under its new directory.
  function renderFiles(params, files, token) {
    const groups = new Map();
    const largest = Math.max(...files.map(changedLines));
    const chosen = autoOpenFile(files);
    let openChosen = null;
    for (const file of files) {
      const directory = file.path.slice(0, file.path.lastIndexOf('/') + 1);
      let group = groups.get(directory);
      if (!group) {
        group = document.createElement('div');
        group.className = 'diff-group mb-3';
        const heading = document.createElement('h2');
        heading.className = 'diff-group-dir mb-1 text-xs font-semibold text-slate-600 break-words';
        if (directory) {
          heading.classList.add('font-mono');
          appendBreakable(heading, directory.match(/[^/]*\//g));
        } else {
          heading.textContent = 'Repository root';
        }
        group.append(heading);
        groups.set(directory, group);
        outputEl.appendChild(group);
      }
      const {row, openPreview} = buildFileRow(params, file, token, largest);
      group.appendChild(row);
      if (file === chosen) openChosen = openPreview;
    }
    if (openChosen) openChosen();
  }

  // The comparison's totals and range, above the file list. The form's status line stays free for Open in code-server.
  function renderSummary(data) {
    const sep = data.mode === 'three-dot' ? '...' : '..';
    const count = document.createElement('span');
    count.className = 'text-base font-semibold text-slate-800';
    count.textContent = `${data.total_files} ${data.total_files === 1 ? 'file' : 'files'} changed`;
    const add = document.createElement('span');
    add.className = 'ml-1.5 ' + ADDED_COUNT_CLASS;
    add.textContent = data.total_additions > 0 ? `+${data.total_additions.toLocaleString('en-US')}` : '';
    const del = document.createElement('span');
    del.className = 'ml-1.5 text-red-600';
    del.textContent = data.total_deletions > 0 ? `-${data.total_deletions.toLocaleString('en-US')}` : '';
    count.append(add, del);
    const range = document.createElement('span');
    range.className = 'font-mono text-xs text-slate-500 break-words';
    range.textContent = `${data.base}${sep}${data.head} · ${data.mode}`;
    summaryEl.append(count, range);
    summaryEl.classList.remove('hidden');
  }

  async function compare(params) {
    clearError();
    clearOutput();
    startEl.classList.add('hidden');
    show(loadingEl);
    const token = ++pageState.comparisonToken;
    const qs = diffQuery(params);

    const fetched = await fetchJson(`/api/git/diff/files?${qs.toString()}`, () => hide(loadingEl));
    if (!fetched) return;
    const { resp, data } = fetched;

    hide(loadingEl);
    if (token !== pageState.comparisonToken) return;

    if (!resp.ok) {
      const detail = responseDetail(data, resp.status);
      setError(detailMessage(detail, params), detail);
      return;
    }

    pageState.comparison = {
      repo: params.repo,
      base: data.base,
      head: data.head,
      mode: data.mode,
      headSha: data.head_sha,
    };
    window.dispatchEvent(new CustomEvent('cbdiff:compared', { detail: { comparison: pageState.comparison } }));

    const files = data.files || [];

    // An empty comparison states its outcome in the note alone: a totals line would repeat it with a zero
    // count and echo the two refs the form above already carries.
    if (files.length === 0) {
      emptyEl.classList.remove('hidden');
      return;
    }
    renderSummary(data);
    renderFiles(params, files, token);
  }

  function currentParams() {
    return {
      repo: repoInput.value.trim(),
      base: baseInput.value.trim(),
      head: headInput.value.trim(),
      mode: modeSelect.value,
      outputFormat: formatSelect.value,
    };
  }

  // "repo", "base and head", "repo, base, and head": the fields the form shows
  // empty, so the message never names one it has a value for.
  function joinedFields(fields) {
    if (fields.length < 3) return fields.join(' and ');
    return fields.slice(0, -1).join(', ') + ', and ' + fields[fields.length - 1];
  }

  form.addEventListener('submit', (e) => {
    e.preventDefault();
    const params = currentParams();
    const empty = ['repo', 'base', 'head'].filter((field) => !params[field]);
    if (empty.length) {
      setError(`${joinedFields(empty)} ${empty.length === 1 ? 'is' : 'are'} required`);
      return;
    }
    const event = new CustomEvent('cbdiff:before-compare', { cancelable: true, detail: { params } });
    if (!window.dispatchEvent(event)) return;
    writeQuery(params);
    compare(params);
  });

  repoInput.addEventListener('change', () => {
    loadBranches(repoInput.value.trim());
  });

  window.__cbdiffPage = {
    getComparison: () => pageState.comparison,
    parseHunks,
    hiddenGaps,
    revealRange,
  };

  // Init from URL.
  (async () => {
    const q = readQuery();
    // A text field a script fills takes it as its default too: only what the user types counts as typed
    // (release-update.js typedTextHeld).
    repoInput.value = repoInput.defaultValue = q.repo;
    baseInput.value = baseInput.defaultValue = q.base;
    headInput.value = headInput.defaultValue = q.head;
    modeSelect.value = q.mode;
    formatSelect.value = q.outputFormat;

    const named = q.named;
    if (!named) startEl.classList.remove('hidden');
    await loadRepos();
    if (q.repo) await loadBranches(q.repo);

    if (named) {
      compare(q);
    }
  })();
})();
