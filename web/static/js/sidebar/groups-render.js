(function() {
  const Sidebar = globalThis.Sidebar;
  const {
    isGroupLimitExpanded, SESSION_GROUP_LIMIT_STORAGE_KEY, setGroupLimitExpanded, groupsState,
    updateGroupLimitDom, groupPreviewLimit, renderEmptyNote, groupSessionsBySortedKeys, loadGroupCollapsedState,
    SESSION_GROUP_COLLAPSED_STORAGE_KEY, loadGroupLimitState, groupPreviewLimitExemptions,
    GROUP_SESSION_PREVIEW_MIN, groupLimitItemOptions, expandChevron,
    SESSION_GROUP_CHEVRON_CLASS, sessionBackendLabel, renderBackendLabel, sessionRowActiveClass, renderStarButton,
    renderRowActionButton, renderSettingsButton, renderArchiveButton, renderNewChildButton, sessionRowBadges,
    sessionRowLines, sessionRowNotes, renderSessionRowShell, sessionRowTitleBadges, SEARCH_MATCH_LIMIT,
    registerGroupPreviewLimitExemption, registerSessionRowBadge, registerSessionRowTitleBadge,
    registerSessionRowLine, registerSessionRowNote, registerSessionMenuItems, registerGroupMenuItem,
    resetGroupLimitState, toggleSessionGroup, rowsChangeMembership, sessionMenuItemSources,
    groupMenuItems, filterPillClass, starButtonOnclick, expandSessionGroup
  } = Sidebar.groupsParts;
function renderGroupLimitToggle(key, expanded) {
  const safeKey = escapeHtmlAttr(key);
  const label = expanded ? 'Show less' : 'Show all';
  return `<button type="button"
          class="session-group-limit-toggle w-full text-left px-3 py-1.5 text-xs text-blue-400 hover:text-blue-300 hover:bg-slate-700/30 rounded-lg transition-colors"
          data-sgroup-limit-toggle-key="${safeKey}"
          aria-expanded="${expanded ? 'true' : 'false'}"
          onclick="event.stopPropagation(); toggleSessionGroupLimit(this.dataset.sgroupLimitToggleKey)">${label}</button>`;
}

function toggleSessionGroupLimit(key) {
  const expanded = !isGroupLimitExpanded(SESSION_GROUP_LIMIT_STORAGE_KEY, key);
  setGroupLimitExpanded(SESSION_GROUP_LIMIT_STORAGE_KEY, key, expanded);
  if (expanded && groupsState.lastGroupedRenderArgs && groupsState.lastGroupedRenderArgs.listing?.partial) {
    loadFullListing(key);
    return;
  }
  updateGroupLimitDom(key, expanded);
}

// The page carries only the rows the first screen paints, so a group's hidden rows arrive with the full listing. The
// reader's "Show all" fetches it and repaints the list with the group expanded.
function loadFullListing(key) {
  const button = Array.from(document.querySelectorAll('.session-group-limit-toggle'))
    .find(btn => btn.dataset.sgroupLimitToggleKey === key);
  if (button) {
    button.textContent = 'Loading…';
    button.disabled = true;
  }
  const requestSeq = factSeqAtRequest();
  fetch('/api/sessions/?compact=1')
    .then(res => {
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      return res.json();
    })
    .then(payload => {
      // A view the reader left while the fetch was in flight takes no rows: its own load paints it.
      if (currentFilter !== 'all' || groupsState.searchListPainted) return;
      const sessions = Sidebar.expandSessionColumns(payload);
      applyListingFacts(sessions, requestSeq);
      Sidebar.noteQuietListingRefresh?.();
      renderSessionList(sessions, 'all',
        {workspaceBadges: groupsState.lastGroupedRenderArgs ? groupsState.lastGroupedRenderArgs.workspaceBadges : ''});
    })
    .catch(err => {
      console.error('Listing fetch failed:', err);
      showToast(`Show all failed: ${err.message}`, true, {aboveComposer: true});
      if (button && button.isConnected) {
        button.textContent = 'Show all';
        button.disabled = false;
      }
    });
}
// The Workspace badges' async repaint: the first paint never waits for the
// badge loaders (filters.js registerWorkspaceBadge). This repaint sources the
// first paint's own args, with no list refetch. It discards itself when the
// view has already moved on (another filter, or the search overlay on screen).
function paintWorkspaceBadges(workspaceBadges) {
  if (currentFilter !== 'all' || groupsState.searchListPainted) return;
  if (!groupsState.lastGroupedRenderArgs || groupsState.lastGroupedRenderArgs.filter !== 'all') return;
  renderSessionList(groupsState.lastGroupedRenderArgs.sessions, 'all', {workspaceBadges, listing: groupsState.lastGroupedRenderArgs.listing});
}

// The quiet fold loads first and takes its inputs here (quiet-fold.js).
Sidebar.bindQuietFold?.({
  ownUnread: (sid) => Sidebar.ownUnread(sid),
  ownWaiting: (sid) => Sidebar.ownWaiting(sid),
  buildSessionTree: (sessions) => buildSessionTree(sessions),
  paintedList: () => {
    const args = groupsState.lastGroupedRenderArgs;
    const onScreen = args && args.filter === 'all' && currentFilter === 'all' && !groupsState.searchListPainted;
    return onScreen ? args : null;
  },
  repaint: () => {
    const args = groupsState.lastGroupedRenderArgs;
    renderSessionList(args.sessions, 'all', {workspaceBadges: args.workspaceBadges, listing: args.listing});
  },
});

// The repaint draws the last paint only where the search box agrees with it: a search paint into a non-empty box, any
// other paint into an empty one. The search note paints over a Workspace paint, so a repaint during the note draws
// nothing, and a search paint left on screen after its box is cleared draws nothing either.
function repaintRenderedRows() {
  if (!groupsState.lastListPaint) return;
  const {sessions, filter, options} = groupsState.lastListPaint;
  if ((filter === 'search') !== searchBoxHasText()) return;
  renderSessionList(sessions, filter, options);
}

function sidebarLoadErrorHtml(text) {
  const cls = 'mx-3 my-2 px-3 py-2 rounded-lg bg-red-900/40 border border-red-700/50 text-red-300 text-xs';
  return `<div class="${cls}">${escapeHtml(text)}</div>`;
}

function listingFailureText(label, err) {
  return `Could not load ${label}: ${err.message}. Click ${label} to try again.`;
}

// A load failure takes the list's place, so no repaint or row patch draws an earlier view's rows over it.
function forgetListPaint() {
  cancelSearchRowsPaint();
  groupsState.lastListPaint = null;
  groupsState.lastGroupedRenderArgs = null;
  groupsState.listedView = null;
}

function listedView() {
  return groupsState.listedView;
}

// The clear's paint of the Workspace: the rows its last paint drew, from memory and with no fetch. renderSessionList
// records them as lastListPaint and clears searchListPainted, so a resize repaint after the clear draws the Workspace,
// and the badge repaint resumes. Returns false when memory holds no Workspace paint.
function restoreWorkspaceFromMemory() {
  const memory = groupsState.lastGroupedRenderArgs;
  if (!memory || memory.filter !== 'all') return false;
  renderSessionList(memory.sessions, 'all', {workspaceBadges: memory.workspaceBadges, listing: memory.listing});
  return true;
}
// The unarchived rows the sidebar holds: the last grouped list's, then the current paint's over them.
function paintedRows() {
  const rows = new Map();
  for (const paint of [groupsState.lastGroupedRenderArgs, groupsState.lastListPaint]) {
    for (const row of paint ? paint.sessions : []) {
      if (row.status !== 'archived') rows.set(row.id, row);
    }
  }
  return Array.from(rows.values());
}

// Sets one held row's task parent and repaints: a move the server accepted shows before the tree's push.
function moveRowInList(sessionId, parentId) {
  for (const paint of [groupsState.lastGroupedRenderArgs, groupsState.lastListPaint]) {
    if (!paint) continue;
    paint.sessions = paint.sessions.map(row => (row.id === sessionId ? {...row, task_parent_id: parentId} : row));
  }
  repaintRenderedRows();
}

// The sidebar's list holds a fixed height, and the rows its preview paints follow that height. The phone's
// drawer opening gives the list its first height, and a window resize changes it. A height that keeps the same
// row count repaints nothing.
function watchSessionListHeight() {
  const nav = document.getElementById('session-list');
  if (!nav || typeof ResizeObserver !== 'function') return;
  new ResizeObserver(() => {
    if (groupPreviewLimit(nav, groupsState.paintedPreviewGroups) === groupsState.paintedPreviewLimit) return;
    repaintRenderedRows();
  }).observe(nav);
}

// ---------------------------------------------------------------------------
// Grouped session list rendering (by session.group)
// ---------------------------------------------------------------------------
function renderGroupedSessionList(sessions, filter, options = {}) {
  const nav = options.container || document.getElementById('session-list');
  const listing = options.listing || null;
  groupsState.lastGroupedRenderArgs = {sessions, filter, workspaceBadges: options.workspaceBadges || '', listing};
  if (!sessions.length) {
    nav.innerHTML = (options.workspaceBadges || '') + renderEmptyNote('No sessions yet');
    return;
  }
  // Grouping follows the root rows. A child row nests under its parent
  // whatever its own group field says.
  const {roots, childrenOf, parentOf} = buildSessionTree(sessions);
  recordTreeShape(childrenOf, parentOf, isTreeNodeExpanded);
  revealActiveSessionOnce(parentOf);
  // The Workspace's quiet fold: managers untouched for a day hide behind a
  // Show N quiet line. Other views paint every row.
  const quietIds = filter === 'all' && typeof Sidebar.quietFoldIds === 'function'
    ? Sidebar.quietFoldIds(sessions, childrenOf, parentOf)
    : null;
  // The active session's root controls visibility for its whole subtree.
  let activeRootId = SESSION_ID;
  while (activeRootId && parentOf.has(activeRootId)) activeRootId = parentOf.get(activeRootId);
  const {groups, sortedKeys} = groupSessionsBySortedKeys(roots, s => s.group);
  const collapsedState = loadGroupCollapsedState(SESSION_GROUP_COLLAPSED_STORAGE_KEY);
  const limitState = loadGroupLimitState(SESSION_GROUP_LIMIT_STORAGE_KEY);
  const previewLimit = groupPreviewLimit(nav, sortedKeys.length);
  if (nav === document.getElementById('session-list')) {
    groupsState.paintedPreviewLimit = previewLimit;
    groupsState.paintedPreviewGroups = sortedKeys.length;
  }

  let html = '';
  for (const key of sortedKeys) {
    const label = key || '(No group)';
    const groupSessions = groups[key];
    const isCollapsed = collapsedState[key] === true; // expanded by default
    const isLimitExpanded = limitState[key] === true;
    const safeKey = escapeHtmlAttr(key);
    // The open session's row joins the preview from past the limit, so the group paints one row more
    // than groupPreviewLimit budgets for the list's height. The preview gives up its last row for it:
    // the header, the open row and the Show all line then stay inside the panel's height. At the
    // preview's floor the height fits fewer rows than the floor paints (a closed phone drawer reports
    // no height at all). The floor keeps its rows, and the open row joins them still.
    const previewRoots =
      groupSessions.filter((root) => !groupPreviewLimitExemptions.some((predicate) => predicate(root))
        && !(quietIds && quietIds.has(root.id)));
    const openRootRank = previewRoots.findIndex((root) => root.id === activeRootId);
    const previewRows = openRootRank >= previewLimit && previewLimit > GROUP_SESSION_PREVIEW_MIN
      ? previewLimit - 1
      : previewLimit;
    let previewRank = 0;
    const groupRows = [];
    const quietRows = [];
    for (const s of groupSessions) {
      // A quiet root takes no rank in the preview: it folds behind the quiet
      // line, or behind Show all when the group already shows one.
      if (quietIds && quietIds.has(s.id)) {
        quietRows.push(s);
        continue;
      }
      // An exempt root always shows and takes no rank, so the limit counts
      // only the other roots. Those past it are the extra rows.
      const exempt = groupPreviewLimitExemptions.some((predicate) => predicate(s));
      const inPreview = !exempt && previewRank < previewRows;
      if (!exempt) previewRank += 1;
      // The open session's root never hides, since a hidden root hides its subtree.
      const isHideable = !exempt && !inPreview && s.id !== activeRootId;
      groupRows.push({
        session: s,
        options: groupLimitItemOptions(key, isHideable, isLimitExpanded),
      });
    }

    // The open session's row is never hidden by the limit. A row past the
    // preview would otherwise render after the toggle, so the control that
    // reveals the rest would stand above the row the reader is on. The open
    // row joins the preview rows instead, and the toggle follows it, still
    // leading the rows it hides.
    const firstHidden = groupRows.findIndex((row) => row.options.extraClass);
    const openRow = groupRows.findIndex((row) => row.session.id === activeRootId);
    if (firstHidden !== -1 && openRow > firstHidden) {
      groupRows.splice(firstHidden, 0, groupRows.splice(openRow, 1)[0]);
    }

    // The Threads view hides the New-session-in-group button: a session
    // created there has no platform origin and would fall back to Workspace.
    // The gate derives from the filter, not the call options, so the in-place
    // repaints (removeSessionFromRenderedList, paintWorkspaceBadges) keep it
    // hidden too. The Settings gear stays.
    const createInGroupButton = filter !== 'threads' ? `
      <button data-group-name="${safeKey}"
              onclick="event.stopPropagation(); sidebarControl('createSessionInGroup', this.dataset.groupName)"
              class="opacity-0 group-hover:opacity-100 p-0.5 text-slate-500 hover:text-green-400 transition-opacity" title="New session in group">
        ${cbIcon('add', 12, 'block')}
      </button>` : '';
    const groupActions = key && options.groupActions !== false ? `${createInGroupButton}
      <button data-group-name="${safeKey}"
              onclick="event.stopPropagation(); sidebarControl('openGroupHeaderMenu', this)"
              class="opacity-0 group-hover:opacity-100 p-0.5 text-slate-500 hover:text-slate-300 transition-opacity" title="Settings">
        ${cbIcon('settings', 12, 'block')}
      </button>` : '';

    // A partial listing whose rows all fit the preview has no hidden row to stand the toggle at. The toggle
    // stands after the rows it fetches, and the click loads the full listing. A page that carries rows past the
    // preview already placed it in front of them. The counts keep every row, quiet ones included.
    const groupRowCount = countTreeRows(groupSessions, childrenOf);
    const groupCount = listing && listing.counts && Object.prototype.hasOwnProperty.call(listing.counts, key)
      ? listing.counts[key]
      : groupRowCount;
    const fetchesMore = groupCount > groupRowCount;
    // A group that shows a Show all line takes its quiet roots behind that
    // line, with no second one; the rest fold behind Show N quiet. A group the
    // reader expanded keeps that line when the full listing has no row past the
    // preview, so the click that fetched the listing shows the quiet roots.
    const showAllLine = isLimitExpanded || groupRows.some((row) => row.options.extraClass)
      || !!(listing && listing.partial && fetchesMore);

    // The limit toggle sits in front of the first row it hides. Expanding then
    // leaves Show less where the reader clicked it, not below every extra row.
    let limitTogglePlaced = false;
    const groupItemsHtml = groupRows.map(({session, options: rowOptions}) => {
      let limitToggle = '';
      if (rowOptions.extraClass && !limitTogglePlaced) {
        limitToggle = renderGroupLimitToggle(key, isLimitExpanded);
        limitTogglePlaced = true;
      }
      return limitToggle + renderSessionTree(
        session,
        filter,
        {...rowOptions, staticTime: !!options.staticTime, groupHeader: key},
        childrenOf,
        quietIds
      );
    }).join('');
    // Show less leads the quiet rows of an expanded group that placed it in front of no preview row.
    let quietToggle = '';
    if (isLimitExpanded && quietRows.length && !limitTogglePlaced && !(listing && listing.partial && fetchesMore)) {
      quietToggle = renderGroupLimitToggle(key, true);
      limitTogglePlaced = true;
    }
    const quietHtml = quietSectionHtml(key, quietRows, filter, options, childrenOf, quietIds, showAllLine, isLimitExpanded);

    // The header row sits on slate-850. The count is 12 px text there, so it takes slate-400 (6.3:1).
    // slate-500 holds 3.4:1, under the 4.5:1 floor. The chevron and the hover actions are icons, which
    // the 3:1 non-text floor admits at slate-500.
    // The count carries thousands separators, as the app's other counts do, so a five-figure group
    // does not read as one more session number beside the "#104" rows.
    html += `<div class="session-group group" data-sgroup-key="${safeKey}">
      <div class="flex items-center gap-2 px-3 py-1.5 cursor-pointer hover:bg-slate-700/30 rounded-lg select-none"
           data-sgroup-toggle-key="${safeKey}"
           onclick="toggleSessionGroup(this.dataset.sgroupToggleKey)">
        ${expandChevron(!isCollapsed, SESSION_GROUP_CHEVRON_CLASS)}
        <span class="min-w-0 break-words text-xs font-semibold text-slate-400 uppercase tracking-wider">${escapeHtml(label)}</span>
        ${groupActions}
        <span class="text-xs text-slate-400 ml-auto">${groupCount.toLocaleString('en-US')}</span>
      </div>
      <div class="session-group-items ${isCollapsed ? 'hidden' : ''}" data-sgroup-items="${safeKey}">
        ${groupItemsHtml}${quietToggle}${quietHtml}
        ${listing && listing.partial && fetchesMore && !limitTogglePlaced ? renderGroupLimitToggle(key, isLimitExpanded) : ''}
      </div>
    </div>`;
  }
  nav.innerHTML = (options.workspaceBadges || '') + html;
  // Parent rows take their collapsed-subtree stand-ins now that the rows exist.
  if (typeof Sidebar.refreshTreeIndicators === 'function') Sidebar.refreshTreeIndicators();
  updateRelativeTimes();
}
// A group's quiet roots after its visible rows: behind the Show all line when
// the group shows one — they take its hide and reveal with its extras — else
// behind their own Show N quiet line.
function quietSectionHtml(key, quietRows, filter, options, childrenOf, quietIds, showAllLine, isLimitExpanded) {
  if (!quietRows.length) return '';
  const paint = (extra) => quietRows.map(s => renderSessionTree(s, filter,
    {...extra, staticTime: !!options.staticTime, groupHeader: key}, childrenOf, quietIds)).join('');
  if (showAllLine) return paint(groupLimitItemOptions(key, true, isLimitExpanded));
  const scope = 'g:' + key;
  const expanded = Sidebar.isQuietFoldExpanded(scope);
  return Sidebar.renderQuietFoldToggle(scope, quietRows.length, expanded)
    + paint(Sidebar.quietFoldItemOptions(scope));
}

// The row's one line: the date, the model label, then the row's notes (the listener's note). styles.css states the
// order in which they give way on a short line. The time item's title is the full date and clock. The line sits on
// slate-850, where slate-500 holds about 3.4:1; slate-400 is still quieter than the name and holds about 6.3:1. The
// label is renderBackendLabel's.
function renderSessionTimeLine(s, timeIso, timeLabel, staticTime = false, notes = '') {
  const label = sessionBackendLabel(s);
  // A static row formats its time once at build. Without data-time it stays
  // outside updateRelativeTimes's [data-time] sweep, so a long archived list
  // never joins the periodic full-table refresh.
  const timeAttr = staticTime ? '' : ` data-time="${timeIso}"`;
  const model = label ? renderBackendLabel(label) : '';
  return `<span class="session-line flex items-center text-xs text-slate-400">`
    + `<span class="session-time"${timeAttr} title="${timeLabel}">${timeLabelHtml(timeLabel)}</span>`
    + model
    + notes
    + `</span>`;
}

// The row's updated_at as an ISO string. A column row carries epoch minutes and a listing route's row an ISO string;
// both reach the row renderer. sessionUpdatedMs (utils.js) reads the same two shapes for ordering.
function sessionUpdatedIso(session) {
  const value = session && session.updated_at;
  if (typeof value === 'number') return new Date(value * 60000).toISOString();
  return value || '';
}

// ---------------------------------------------------------------------------
// Task-tree nesting: a child task node renders under its parent row.
// ---------------------------------------------------------------------------
// The expanded set is held in memory only, so a reload starts every parent
// collapsed. A persisted set would mask a preview-cap regression.
const treeExpandedNodes = new Set();
// The session whose ancestors the last paint opened (one reveal per switch).
let lastRevealedSessionId = null;

// Roots are the rows without a parent in this list (a null parent, or a parent
// that is archived or filtered out). Every other row nests under its parent.
// Roots keep the list order. Children put logical sessions before worker
// leaves, each newest first. The server rejects cycles, so the walk ends.
function buildSessionTree(sessions) {
  const ids = new Set(sessions.map(s => s.id));
  const childrenOf = new Map();
  const parentOf = new Map();
  const roots = [];
  sessions.forEach(s => {
    const parent = s.task_parent_id;
    if (parent && ids.has(parent)) {
      if (!childrenOf.has(parent)) childrenOf.set(parent, []);
      childrenOf.get(parent).push(s);
      parentOf.set(s.id, parent);
    } else {
      roots.push(s);
    }
  });
  const newestFirst = (a, b) => sessionUpdatedMs(b) - sessionUpdatedMs(a);
  childrenOf.forEach(list => list.sort((a, b) => {
    const workerOrder = (a.profile === 'worker' ? 1 : 0) - (b.profile === 'worker' ? 1 : 0);
    return workerOrder || newestFirst(a, b);
  }));
  return {roots, childrenOf, parentOf};
}

function countTreeRows(rows, childrenOf) {
  return rows.reduce((n, s) => n + 1 + countTreeRows(childrenOf.get(s.id) || [], childrenOf), 0);
}

function isTreeNodeExpanded(sessionId) {
  return treeExpandedNodes.has(sessionId);
}

// The active session's ancestors open once per switch, so a node reached by
// a deep link or a fresh create is visible. A later manual collapse holds
// until the next switch.
function revealActiveSessionOnce(parentOf) {
  if (!SESSION_ID || SESSION_ID === lastRevealedSessionId) return;
  lastRevealedSessionId = SESSION_ID;
  for (let parent = parentOf.get(SESSION_ID); parent; parent = parentOf.get(parent)) {
    treeExpandedNodes.add(parent);
  }
}

function renderTreeChevron(sessionId, childCount) {
  const title = `${childCount} child task${childCount === 1 ? '' : 's'}`;
  return treeChevron(sessionId, treeExpandedNodes.has(sessionId), title);
}

// One tree row's expand chevron. applyTreeNodeExpansion turns this element in
// place, so the rotation animates.
function treeChevron(sessionId, expanded, title) {
  return expandChevron(expanded,
      'text-slate-500 transition-transform cursor-pointer flex-shrink-0 tree-chevron',
      `data-tree-toggle="${sessionId}" role="button" aria-expanded="${expanded ? 'true' : 'false'}" title="${title}"`
      + ' onclick="event.preventDefault(); event.stopPropagation(); toggleTreeNode(this.dataset.treeToggle)"');
}

// The count includes direct children whose profile is not 'worker'. Worker
// leaves stay nested but do not add to it. All and Threads hold every
// unarchived child, so the count reflects active non-worker child sessions.
// A click on the count toggles the children as the chevron beside it does.
function renderTreeChildCount(sessionId, nonWorkerChildCount) {
  const title = `${nonWorkerChildCount} active child session${nonWorkerChildCount === 1 ? '' : 's'}`;
  return `<span data-tree-child-count="${sessionId}"
         class="text-[10px] leading-none text-slate-400 tabular-nums flex-shrink-0 cursor-pointer"
         onclick="event.preventDefault(); event.stopPropagation(); toggleTreeNode(this.dataset.treeChildCount)"
         title="${title}">${nonWorkerChildCount}</span>`;
}

// The worker glyph leads its row — the chevron's slot at the chevron's
// size, in every paint tree or flat — and a worker row never draws a chevron.
function renderWorkerLeafIcon() {
  return cbIcon('worker', 12, 'text-slate-500 flex-shrink-0', 'title="Worker (implementation leaf)"');
}

// An archived worker leads with its outcome in place of the leaf glyph: a ban
// sign when its task was cancelled, else a check. The server sends task_state
// on cancelled workers only. The title sits on a span, because a browser shows
// no tooltip for a title attribute on an <svg>.
function renderWorkerClosedIcon(s) {
  const [key, color, title] = s.task_state === 'cancelled'
      ? ['cancelled', 'text-slate-400', 'Worker (cancelled)']
      : ['done', 'text-green-500', 'Worker (delivered)'];
  return `<span class="flex flex-shrink-0" title="${title}">${cbIcon(key, 12, color)}</span>`;
}

// One row followed by its subtree. The outer wrapper carries the row's
// group-limit class and attributes, so a root hidden by the preview limit
// hides its subtree with it and Show all reveals both. The inner container
// carries the expand state. Each level indents 22px behind a guide line.
// Every row rendered here receives treeChildCount, 0 for a leaf. Its presence
// is the one marker that tells a row renderer a tree row from a flat one.
// The flat paints (search results) pass none.
function renderSessionTree(s, filter, options, childrenOf, quietIds = null) {
  const children = childrenOf.get(s.id) || [];
  const treeNonWorkerChildCount = children.filter(child => child.profile !== 'worker').length;
  const row = renderSessionItem(s, filter, {
    ...options,
    treeChildCount: children.length,
    treeNonWorkerChildCount,
  });
  if (!children.length) return row;
  const wrapClass = ['tree-subtree', options.extraClass || ''].filter(Boolean).join(' ');
  const wrapAttrs = options.extraAttrs ? ' ' + options.extraAttrs : '';
  const hiddenClass = treeExpandedNodes.has(s.id) ? '' : ' hidden';
  // Quiet children fold behind their own Show N quiet line after the visible
  // ones; the counts above already hold every child.
  const visibleChildren = quietIds ? children.filter(c => !quietIds.has(c.id)) : children;
  const quietChildren = quietIds ? children.filter(c => quietIds.has(c.id)) : [];
  const childItems = visibleChildren.map(c => renderSessionTree(
    c, filter, {groupHeader: options.groupHeader}, childrenOf, quietIds)).join('');
  let quietItems = '';
  if (quietChildren.length) {
    const scope = 'n:' + s.id;
    const expanded = Sidebar.isQuietFoldExpanded(scope);
    quietItems = Sidebar.renderQuietFoldToggle(scope, quietChildren.length, expanded)
      + quietChildren.map(c => renderSessionTree(c, filter,
        {...Sidebar.quietFoldItemOptions(scope), groupHeader: options.groupHeader}, childrenOf, quietIds)).join('');
  }
  return `${row}<div class="${wrapClass}"${wrapAttrs}>
    <div class="tree-children ml-4 pl-1.5 mt-0.5 border-l border-slate-600${hiddenClass}" data-tree-children="${s.id}">
      ${childItems}${quietItems}
    </div>
  </div>`;
}

// Expansion is display only: child rows show or hide and the chevron changes glyph.
// The subtree waiting mark is the one icon that reads the expansion, so the
// toggle repaints the row's indicators. The other icons read facts only.
function applyTreeNodeExpansion(sessionId, expanded) {
  if (expanded) treeExpandedNodes.add(sessionId); else treeExpandedNodes.delete(sessionId);
  const selectorId = CSS.escape(sessionId);
  document.querySelectorAll(`[data-tree-children="${selectorId}"]`).forEach(el => {
    el.classList.toggle('hidden', !expanded);
  });
  document.querySelectorAll(`[data-tree-toggle="${selectorId}"]`).forEach(el => {
    el.classList.toggle('rotate-90', expanded);
    el.setAttribute('aria-expanded', expanded ? 'true' : 'false');
  });
  Sidebar.refreshSessionIndicator(sessionId);
}

function toggleTreeNode(sessionId) {
  applyTreeNodeExpansion(sessionId, !treeExpandedNodes.has(sessionId));
}

function expandTreeNode(sessionId) {
  if (!treeExpandedNodes.has(sessionId)) applyTreeNodeExpansion(sessionId, true);
}

function renderSessionItem(s, filter, options = {}) {
  recordRenderedSessionStatus(s);
  const isActive = SESSION_ID === s.id;
  // An archived session keeps the archived row form in every view (archived
  // tab, search results): unarchive/delete actions, and none of the live-state
  // indicators, which archived sessions cannot carry.
  const isArchivedRow = filter === 'archived' || s.status === 'archived';
  // A context row (the archived tree's unarchived ancestor) renders dimmed
  // with an active tag. It is not a row the user archived, so it takes none
  // of the archived row's unarchive/delete actions and none of the live row's
  // mutating ones.
  const isContextRow = filter === 'archived' && s.context_only === true;
  // A worker leaf is identified by its icon and carries the archive action alone.
  const isWorker = s.profile === 'worker';
  const isWorkerRow = isWorker && !isArchivedRow;
  const activeClass = sessionRowActiveClass(isActive);
  const timeIso = sessionUpdatedIso(s);
  const timeLabel = timeIso ? relativeTime(timeIso) : '';
  let actions = '';
  if (isContextRow) {
    actions = renderStarButton(s);
  } else if (isArchivedRow) {
    // The archived row: three direct buttons. The group move and the delete
    // are in the archived Settings menu (openArchivedRowMenu in
    // session-menus.js).
    actions = `
      ${renderStarButton(s)}
      ${renderRowActionButton(
          `event.preventDefault(); event.stopPropagation(); sidebarControl('unarchiveSession', '${s.id}')`,
          'hover:text-green-400',
          'Unarchive',
          'unarchive')}
      ${renderSettingsButton(s, 'archived')}`;
  } else if (isWorkerRow) {
    // A worker row's Settings menu holds only the items the packages register (session-menus.js).
    actions = `
      ${renderArchiveButton(s)}
      ${renderSettingsButton(s)}`;
  } else {
    // A normal row (manager or legacy): four direct buttons. Rename, group
    // move, Task & context and the registered items are in the Settings
    // menu (openSessionRowMenu in session-menus.js).
    actions = `
      ${renderStarButton(s)}
      ${renderNewChildButton(s)}
      ${renderArchiveButton(s)}
      ${renderSettingsButton(s)}`;
  }
  const marks = [
      ...(isArchivedRow ? [] : [
        renderSessionIndicators(s),
        renderPendingTriggerIndicator(s),
        renderPendingPlanApprovalIndicator(s),
        ...sessionRowBadges.map(render => render(s)),
      ]),
      ...(s.status === 'archived' ? [] : [renderWaitingMarks(s)]),
  ].join('\n    ');
  // A tree row with child tasks leads with the chevron that expands them. A
  // worker row draws the worker glyph instead, never a chevron. Any other row,
  // and a flat row (the search results) that is no worker, leaves the lead
  // empty; styles.css keeps the slot's width for it all the same. The Archived
  // tab paints through this tree, so its rows lead the same way. The status
  // marks are not in the lead: they sit right before the name.
  // The count beside the chevron uses direct children whose profile is not
  // 'worker'. Worker leaves still nest, and the chevron title still counts
  // every child task. Only the all and threads paints draw the count.
  const showChildCount = 'treeChildCount' in options
      && options.treeNonWorkerChildCount > 0
      && (filter === 'all' || filter === 'threads');
  const treeRow = 'treeChildCount' in options;
  const lead = [
      isWorker
          ? (isArchivedRow ? renderWorkerClosedIcon(s) : renderWorkerLeafIcon())
          : (treeRow && options.treeChildCount > 0 ? renderTreeChevron(s.id, options.treeChildCount) : ''),
      showChildCount ? renderTreeChildCount(s.id, options.treeNonWorkerChildCount) : '',
  ].join('\n    ');
  // The row's notes sit on its line, after the date and the label. The first registered row line that answers replaces
  // the time line and draws the notes itself.
  const notes = sessionRowNotes.map(render => render(s, filter)).join('');
  const line = sessionRowLines.reduce((found, render) => found ?? render(s, notes), null)
      ?? renderSessionTimeLine(s, timeIso, timeLabel, !!options.staticTime, notes);
  // A context row dims and carries the active tag on its name line. The tag
  // stays beside the name span, not inside it, so a long name truncates before
  // the tag does, and the time line keeps the column's full width.
  return renderSessionRowShell(s, {
    filter,
    title: sessionRowTitle(s, filter, options.groupHeader),
    activeClass: activeClass + (isContextRow ? ' opacity-60' : ''),
    options,
    lead,
    marks,
    titleBadges: isArchivedRow ? '' : sessionRowTitleBadges.map((render) => render(s)).join(''),
    line,
    nameTag: isContextRow
      ? '<span class="ml-auto px-1.5 py-0.5 rounded bg-slate-700 text-[10px] leading-none font-medium text-slate-400 flex-shrink-0">active</span>'
      : '',
    actions,
  });
}

// The search overlay's pending and failure notes. They are search paints too,
// so they set the same marker a result paint does, and the Workspace badge
// repaint keeps its rows off this view. The note replaces the list, so the rows
// an earlier search still has to append are dropped (search-rows.js).
function renderSearchNote(text) {
  groupsState.searchListPainted = true;
  groupsState.listedView = 'search';
  cancelSearchRowsPaint();
  const nav = document.getElementById('session-list');
  if (nav) {
    nav.replaceChildren();
    nav.insertAdjacentHTML('beforeend', renderEmptyNote(text));
  }
}

function renderSessionList(sessions, filter, options = {}) {
  globalThis.sidebarSearchCounters.render += 1;
  if ((filter === 'search') !== searchBoxHasText()) globalThis.sidebarSearchCounters.stale_paints += 1;
  groupsState.lastListPaint = {sessions, filter, options};
  groupsState.listedView = filter;
  groupsState.searchListPainted = (filter === 'search');
  // Any paint of the list replaces its rows, so rows an earlier search still has to append are dropped.
  cancelSearchRowsPaint();
  // The grouped paints (Workspace and Later) nest rows and record their tree
  // shape themselves. A flat paint shows each row's own facts.
  recordTreeShape(new Map(), new Map(), isTreeNodeExpanded);
  const nav = document.getElementById('session-list');
  if (!sessions.length) {
    if (filter !== 'search') {
      groupsState.lastGroupedRenderArgs = {
        sessions,
        filter,
        workspaceBadges: options.workspaceBadges || '',
        listing: options.listing || null,
      };
    }
    const labels = {
      all: 'No sessions yet',
      threads: 'No chat threads',
      starred: 'No sessions saved for later',
      archived: 'No archived sessions',
      search: 'No matching sessions',
    };
    // The Workspace badges appear on the empty paint too: with zero sessions a badge
    // is still the one thing paging the maintainer. A search with no title matches
    // yet shows its loading line instead of "no matches", because the message text
    // may still hold them.
    const emptyText = filter === 'search' && options.searchNote ? options.searchNote : labels[filter];
    nav.innerHTML = (filter === 'all' ? (options.workspaceBadges || '') : '')
      + renderEmptyNote(emptyText);
    return;
  }
  // Always use grouped rendering for non-search tabs
  if (filter !== 'search') {
    renderGroupedSessionList(sessions, filter, options);
    return;
  }
  // A full search answer is the newest matches only, and the notice saying so stands above the first row.
  // A reader who scans the rows first has already concluded that the match they want is not there.
  // Below them, the notice followed every row of the list.
  const capNotice = sessions.length >= SEARCH_MATCH_LIMIT
    ? renderEmptyNote('Showing the newest ' + SEARCH_MATCH_LIMIT + ' matches — narrow the search.')
    : '';
  // The loading line stands under the title matches while the message-text matches load.
  const loadingNote = options.searchNote ? renderEmptyNote(options.searchNote) : '';
  // Each row carries its time label from renderSessionItem, so the rows need no time sweep after the paint.
  paintSearchRows(nav, capNotice, sessions, s => renderSessionItem(s, filter), loadingNote);
}

// The rows an inline delete takes with it: the session plus every row whose
// task_parent_id chain within this list reaches it. That is worker leaves and
// task-node descendants at any depth.
// Dropping only the clicked row would let buildSessionTree promote those
// children to top-level roots until the next list fetch. So the repaint walks
// buildSessionTree's own parent relation rather than a second definition. A
// relation cycle in client data ends the walk (the visited set).
function subtreeIdsToRemove(sessions, sessionId) {
  const {childrenOf} = buildSessionTree(sessions);
  const doomed = new Set([sessionId]);
  const pending = [sessionId];
  while (pending.length) {
    for (const child of childrenOf.get(pending.pop()) || []) {
      if (doomed.has(child.id)) continue;
      doomed.add(child.id);
      pending.push(child.id);
    }
  }
  return doomed;
}

// Inline-delete repaint for the grouped views: filter the removed session's
// whole subtree out of the last-rendered list and repaint in place. That list
// is the one the grouped renderer stored at paint time. The preview window
// then backfills and counts and toggles resync, with no refetch. The archived
// view builds its own paginated tree and the search overlay is keyed by the
// marker above, so both keep the caller's node-only row removal (false).
function removeSessionFromRenderedList(sessionId) {
  if (currentFilter === 'archived' || groupsState.searchListPainted) return false;
  if (!groupsState.lastGroupedRenderArgs) return false;
  const doomed = subtreeIdsToRemove(groupsState.lastGroupedRenderArgs.sessions, sessionId);
  renderSessionList(
      groupsState.lastGroupedRenderArgs.sessions.filter(s => !doomed.has(s.id)),
      groupsState.lastGroupedRenderArgs.filter,
      {workspaceBadges: groupsState.lastGroupedRenderArgs.workspaceBadges, listing: groupsState.lastGroupedRenderArgs.listing});
  return true;
}

// The Workspace's row refresh: each refreshed row replaces its older copy or joins the list, and each gone id leaves
// it. The list repaints in last-update order. The sort is stable, so rows that did not move keep the order of the last
// full list. Returns false when no grouped list is painted.
function mergeRowsIntoRenderedList(rows, goneIds) {
  if (!groupsState.lastGroupedRenderArgs) return false;
  const merged = new Map(groupsState.lastGroupedRenderArgs.sessions.map(s => [s.id, s]));
  rows.forEach(row => merged.set(row.id, row));
  goneIds.forEach(id => merged.delete(id));
  const sessions = Array.from(merged.values()).sort((a, b) => sessionUpdatedMs(b) - sessionUpdatedMs(a));
  renderSessionList(sessions, groupsState.lastGroupedRenderArgs.filter,
      {workspaceBadges: groupsState.lastGroupedRenderArgs.workspaceBadges, listing: groupsState.lastGroupedRenderArgs.listing});
  return true;
}

const GLOBALS = {
  registerGroupPreviewLimitExemption,
  registerSessionRowBadge,
  registerSessionRowTitleBadge,
  registerSessionRowLine,
  registerSessionRowNote,
  registerSessionMenuItems,
  registerGroupMenuItem,
  renderEmptyNote,
  renderSearchNote,
  paintWorkspaceBadges,
  repaintRenderedRows,
  forgetListPaint,
  listedView,
  sidebarLoadErrorHtml,
  listingFailureText,
  resetGroupLimitState,
  toggleSessionGroupLimit,
  toggleSessionGroup,
  renderSessionItem,
  renderSessionList,
  mergeRowsIntoRenderedList,
  restoreWorkspaceFromMemory,
  rowsChangeMembership,
  toggleTreeNode,
  installSidebarLabelTap,
};
const SIDEBAR_ONLY = {
  sessionMenuItemSources,
  sessionBackendLabel,
  renderBackendLabel,
  groupMenuItems,
  filterPillClass,
  starButtonOnclick,
  removeSessionFromRenderedList,
  buildSessionTree,
  renderSessionTree,
  isTreeNodeExpanded,
  expandTreeNode,
  expandSessionGroup,
  renderGroupedSessionList,
  expandSessionColumns,
  paintedRows,
  moveRowInList,
};
// The phone drawer's full model label: a tap on a row's truncated `.session-backend` expands it in place, and a
// second tap collapses it. The capture listener runs before the row's own onclick, so the tap neither switches
// sessions nor opens a scheduled row; the rest of the row still does. Desktop keeps the hover title.
function installSidebarLabelTap() {
  const sidebar = document.getElementById('sidebar');
  if (!sidebar) return;
  sidebar.addEventListener('click', function(event) {
    if (!window.matchMedia('(max-width: 768px)').matches) return;
    const label = event.target && event.target.closest ? event.target.closest('.session-backend') : null;
    if (!label || !sidebar.contains(label)) return;
    event.preventDefault();
    event.stopPropagation();
    label.classList.toggle('session-backend--full');
  }, true);
}

watchSessionListHeight();
installSidebarLabelTap();
Sidebar.wire(GLOBALS, SIDEBAR_ONLY);
})();
