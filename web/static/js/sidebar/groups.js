(function() {
  const Sidebar = globalThis.Sidebar;
// The rows a group's preview paints: the rows that fit the sidebar's list, shared by the groups it holds, so the
// panel's free space goes to session rows. A row's height (44 px: the title line and the one date-and-label line,
// with 4 px above and below, session-row in groups.js), each group's header and its "Show all" line set the
// arithmetic. The page carries at most SIDEBAR_SCREEN_CAPACITY roots per group
// (rust/crates/runtime/session-api/src/listing.rs), the most this limit asks for.
const GROUP_SESSION_PREVIEW_MIN = 5;
const GROUP_SESSION_PREVIEW_MAX = 20;
const GROUP_SESSION_ROW_PX = 44;
const SESSION_GROUP_HEADER_PX = 28;
const SESSION_GROUP_LIMIT_TOGGLE_PX = 28;

// The rows one group's preview paints come from the height its list holds and the groups that share it.
// Each group's header and "Show all" line come out first, and the groups split the rest, never below the
// minimum. The phone's drawer has no height until it opens, and the archived panel's container grows with
// its rows, so both keep the minimum.
function groupPreviewLimit(nav, groupCount) {
  const height = nav && nav === document.getElementById('session-list') ? nav.clientHeight : 0;
  if (!height) return GROUP_SESSION_PREVIEW_MIN;
  const groups = Math.max(1, groupCount || 1);
  const fixed = groups * (SESSION_GROUP_HEADER_PX + SESSION_GROUP_LIMIT_TOGGLE_PX);
  const rows = Math.floor((height - fixed) / GROUP_SESSION_ROW_PX);
  return Math.max(GROUP_SESSION_PREVIEW_MIN,
    Math.min(GROUP_SESSION_PREVIEW_MAX, Math.floor(rows / groups)));
}
// The matches one search answer carries: the route keeps the newest `SEARCH_RESULT_LIMIT` of them
// (rust/crates/runtime/session-api/src/search.rs). The search list states that cap from this number, so a drift
// shows the notice late or not at all, never a row.
const SEARCH_MATCH_LIMIT = 200;
const SESSION_GROUP_LIMIT_STORAGE_KEY = 'session-group-list-expanded';
const SESSION_GROUP_COLLAPSED_STORAGE_KEY = 'session-group-collapsed';
const groupLimitState = {
  [SESSION_GROUP_LIMIT_STORAGE_KEY]: {},
};

function loadGroupLimitState(storageKey) {
  return groupLimitState[storageKey];
}

function isGroupLimitExpanded(storageKey, key) {
  return loadGroupLimitState(storageKey)[key] === true;
}

function setGroupLimitExpanded(storageKey, key, expanded) {
  const state = loadGroupLimitState(storageKey);
  state[key] = expanded;
}

function resetGroupLimitState() {
  groupLimitState[SESSION_GROUP_LIMIT_STORAGE_KEY] = {};
}

// A corrupt stored blob degrades to no saved state rather than breaking the
// render/toggle path, so the catch stays.
function loadGroupCollapsedState(storageKey) {
  try { return JSON.parse(localStorage.getItem(storageKey) || '{}'); } catch (e) { return {}; }
}

// The one key order both grouped renderers use: named groups alphabetically,
// '' (the keyless bucket) last.
function groupSessionsBySortedKeys(sessions, keyFn) {
  const groups = {};
  sessions.forEach(s => {
    const key = keyFn(s) || '';
    if (!groups[key]) groups[key] = [];
    groups[key].push(s);
  });
  const sortedKeys = Object.keys(groups).sort((a, b) => {
    if (a === '') return 1;
    if (b === '') return -1;
    return a.localeCompare(b);
  });
  return {groups, sortedKeys};
}

function groupLimitItemOptions(key, isHideable, expanded) {
  if (!isHideable) return {};
  const safeKey = escapeHtmlAttr(key);
  const hiddenClass = expanded ? '' : ' hidden';
  return {
    extraClass: `session-group-limit-extra${hiddenClass}`,
    extraAttrs: `data-session-group-limit-extra="${safeKey}"`,
  };
}

function updateGroupLimitDom(key, expanded) {
  document.querySelectorAll('.session-group-limit-extra').forEach(el => {
    if (el.dataset.sessionGroupLimitExtra === key) {
      el.classList.toggle('hidden', !expanded);
    }
  });
  document.querySelectorAll('.session-group-limit-toggle').forEach(btn => {
    if (btn.dataset.sgroupLimitToggleKey === key) {
      btn.textContent = expanded ? 'Show less' : 'Show all';
      btn.setAttribute('aria-expanded', expanded ? 'true' : 'false');
    }
  });
}
// ---------------------------------------------------------------------------
// Session-row and group-menu registrations
// ---------------------------------------------------------------------------
// A package adds to the session rows and to the group header menu through
// these entries when its script loads. Each entry checks its argument and
// rejects a duplicate.
const sessionRowBadges = [];
const sessionRowTitleBadges = [];
const sessionRowLines = [];
const sessionRowNotes = [];
const sessionMenuItemSources = [];
const groupMenuItems = [];
const groupPreviewLimitExemptions = [];

// A preview limit exemption: predicate(s) answers true for a root row that
// stays outside the preview limit. That row always shows and takes no rank, so
// feature packages own row facts without adding them to the core.
function registerGroupPreviewLimitExemption(predicate) {
  if (typeof predicate !== 'function') throw new Error('Invalid group preview limit exemption registration');
  if (groupPreviewLimitExemptions.includes(predicate)) throw new Error('Duplicate group preview limit exemption');
  groupPreviewLimitExemptions.push(predicate);
}

// A row badge: render(s) returns the badge HTML for the row, or ''. The
// badges follow the row's own indicators, in registration order.
function registerSessionRowBadge(render) {
  if (typeof render !== 'function') throw new Error('Invalid session row badge registration');
  if (sessionRowBadges.includes(render)) throw new Error('Duplicate session row badge');
  sessionRowBadges.push(render);
}

// A title badge: render(s) returns the badge HTML that sits on the row's title line after the name, or ''. The badge
// takes no width from the line under the title, which keeps the full width of the name block.
function registerSessionRowTitleBadge(render) {
  if (typeof render !== 'function') throw new Error('Invalid session row title badge registration');
  if (sessionRowTitleBadges.includes(render)) throw new Error('Duplicate session row title badge');
  sessionRowTitleBadges.push(render);
}

// A row line: render(s, notes) returns the HTML of the row's line, or null to keep
// the time line. notes is the row's note HTML, which the line draws inside itself, after its own text. The first
// registered line that is not null wins.
function registerSessionRowLine(render) {
  if (typeof render !== 'function') throw new Error('Invalid session row line registration');
  if (sessionRowLines.includes(render)) throw new Error('Duplicate session row line');
  sessionRowLines.push(render);
}

// A row note: render(s, filter) returns the HTML of one note on the row's line, or ''. The notes follow the date and the
// model label on that line, in registration order, so a row keeps one height. A row keeps every note that answers.
// The filter is the sidebar view the row paints in.
function registerSessionRowNote(render) {
  if (typeof render !== 'function') throw new Error('Invalid session row note registration');
  if (sessionRowNotes.includes(render)) throw new Error('Duplicate session row note');
  sessionRowNotes.push(render);
}

// Settings menu items of a normal row: rowAttrs(s) names the row facts the
// items read, as {camelCaseKey: value}, and the Settings button carries each
// as a data attribute. items(attrs, sessionId) builds the items from the
// button's dataset at click time. They follow the core items, and a source with last: true follows every other
// source's items. archivedItems(attrs, sessionId), when given, builds the items of an archived row's menu, which lists
// them before its delete.
function registerSessionMenuItems(source) {
  if (!source || typeof source.items !== 'function'
      || (source.rowAttrs !== undefined && typeof source.rowAttrs !== 'function')
      || (source.archivedItems !== undefined && typeof source.archivedItems !== 'function')
      || (source.last !== undefined && typeof source.last !== 'boolean')) {
    throw new Error('Invalid session menu items registration');
  }
  if (sessionMenuItemSources.some(known => known.items === source.items)) {
    throw new Error('Duplicate session menu items');
  }
  sessionMenuItemSources.push(source);
}

// The registered row facts as the Settings button's data attributes: a
// camelCase dataset key is its kebab-case data- attribute.
function renderSessionMenuAttrs(s) {
  return sessionMenuItemSources
    .flatMap(source => Object.entries(source.rowAttrs ? source.rowAttrs(s) : {}))
    .map(([key, value]) => `\n          data-${key.replace(/[A-Z]/g, c => '-' + c.toLowerCase())}="${escapeHtmlAttr(value)}"`)
    .join('');
}

// A group header menu item: onSelect(groupName). The registered items lead
// the menu, in registration order.
function registerGroupMenuItem(item) {
  if (!item || !item.label || typeof item.onSelect !== 'function') {
    throw new Error('Invalid group menu item registration');
  }
  if (groupMenuItems.some(known => known.label === item.label)) {
    throw new Error('Duplicate group menu item: ' + item.label);
  }
  groupMenuItems.push(item);
}

// The expand chevron draws the collapsed disclosure icon; an expanded one
// turns a quarter with the rotate-90 class. A toggle flips that class on the
// chevron in place, so the turn animates (toggleSessionGroup, applyTreeNodeExpansion).
function expandChevron(expanded, cls, attrs = '') {
  return cbIcon('disclosure', 12, expanded ? `${cls} rotate-90` : cls, attrs);
}

const SESSION_GROUP_CHEVRON_CLASS = 'text-slate-500 transition-transform session-group-chevron';

// Single source for both pill strips: through the namespace, the sidebar
// filter strip (filters.js) and the archived view's group strip (archived.js).
function filterPillClass(active) {
  return active
    ? 'filter-pill px-2.5 py-1 text-xs rounded-full font-medium transition-colors bg-blue-600/20 text-blue-300'
    : 'filter-pill px-2.5 py-1 text-xs rounded-full font-medium transition-colors text-slate-400 hover:text-slate-200';
}

// The one construction of the star button's onclick body. It renders below
// for a fresh list render and, through the namespace, filters.js's
// toggleSessionStar re-applies it after a star toggle
// (Sidebar.starButtonOnclick). The starred argument is the state the next
// click should toggle away from.
function starButtonOnclick(id, starred) {
  return `event.preventDefault(); event.stopPropagation(); sidebarControl('toggleSessionStar', '${id}', ${starred})`;
}

function renderStarButton(s) {
  const starClass = s.starred ? 'text-yellow-400 !opacity-100' : 'hover:text-yellow-400';
  return `<button onclick="${starButtonOnclick(s.id, s.starred)}"
          class="opacity-0 group-hover:opacity-100 p-1 transition-opacity flex-shrink-0 star-btn ${starClass}" title="Star" id="star-${s.id}">
    ${cbIcon(s.starred ? 'starred' : 'star', 14)}
  </button>`;
}

// The one hover-revealed icon button frame for the session row's plain
// actions: a markup change is made here once, not in each renderer. The star's
// dynamic key and id and the Settings button's data attributes stay at
// their own renderers.
function renderRowActionButton(onclick, colorClass, title, iconKey) {
  return `<button onclick="${onclick}"
          class="opacity-0 group-hover:opacity-100 p-1 ${colorClass} transition-opacity flex-shrink-0" title="${title}">
    ${cbIcon(iconKey, 14)}
  </button>`;
}

function renderArchiveButton(s) {
  return renderRowActionButton(
      `event.preventDefault(); event.stopPropagation(); sidebarControl('archiveSession', '${s.id}')`,
      'hover:text-red-400',
      'Archive',
      'archive');
}

// Renders '' for a falsy taskName: the caller's show-guard stays visible in
// the argument it passes.
// A logical session row creates a child logical session under itself: the
// same creation body as New Session with this row as the parent.
function renderNewChildButton(s) {
  return renderRowActionButton(
      `event.preventDefault(); event.stopPropagation(); sidebarControl('createChildSession', '${s.id}')`,
      'hover:text-green-400',
      'New child session',
      'add');
}

// The row's Settings hover button: opens the shared row menu (row-menu.js)
// with the facts its items need as data attributes. Those facts are the
// current group, task-tree parent, profile and registered row facts. It
// passes them because openSessionRowMenu (session-menus.js) reads them off
// the anchor at click time. The optional rowMenu argument marks which item list the anchor's row
// builds: the archived row reuses the markup and the data attributes
// (archived.js's [data-current-group] rewrite included). Only the menu
// differs. It writes its own markup the way the star does: the frame renderer
// takes no extra attributes.
// The gear is the row's one always-visible control on a touch screen, and on a
// pointer device it shows over the row's hover cover. Its glyph is then the
// control's only mark, so it takes slate-400. On the open row's blue tint
// rgb(26, 45, 88) slate-500 draws 2.82:1, and on the hovered row's cover
// rgb(37, 49, 68) it draws 2.77:1. Both fall under the 3:1 floor WCAG 1.4.11
// sets for a component. slate-400 draws 5.23:1 and 5.14:1 there and 6.34:1 on
// the plain row, the tone the row's time line keeps.
function renderSettingsButton(s, rowMenu) {
  const menuMarker = rowMenu ? ` data-row-menu="${rowMenu}"` : '';
  return `<button onclick="event.preventDefault(); event.stopPropagation(); sidebarControl('openSessionRowMenu', this, '${s.id}')"
          title="Settings"${menuMarker}
          data-current-group="${s.group ? escapeHtmlAttr(s.group) : ''}"
          data-task-parent="${escapeHtmlAttr(s.task_parent_id || '')}"
          data-profile="${escapeHtmlAttr(s.profile || '')}"${renderSessionMenuAttrs(s)}
          class="opacity-0 group-hover:opacity-100 p-1 text-slate-400 hover:text-slate-300 transition-opacity flex-shrink-0">
    ${cbIcon('settings', 14, 'block')}
  </button>`;
}

// Session-row highlight: a tint change is made here once, not in each renderer.
function sessionRowActiveClass(isActive) {
  return isActive ? 'bg-blue-600/20 text-blue-300' : 'hover:bg-slate-700/50 text-slate-300';
}

// The one session-row frame: the anchor open tag, the name span, and the
// closing tag. The row is 44 px: 4 px of padding, the 20 px title line and the 16 px line under it, and 4 px of
// padding. The line under the title holds the date and the model label on one line (renderSessionTimeLine).
// A markup change to the row frame is made here once, not in each renderer.
// lead is the prebuilt tree marker and child count, in the lead column left of
// the title. marks is the prebuilt status marks, which sit right before the name
// on the title line (styles.css), and line the content after the title line. actions is the
// trailing button column. titleBadges is the prebuilt badge strings that sit on
// the title line after the name. The anchor's session-row class is the plain-CSS
// hook styles.css's hover reveal keys on (positioning context for the row's
// out-of-flow action buttons).
// The name span's title is the full name on every row. A title the row rule
// shortened (sessionRowTitle) reads whole on hover, and the rename field, the
// switch notice and the archive confirmation read the name from the same
// attribute. updateSidebarSessionName keeps it current on rename.
function renderSessionRowShell(s, {
  filter, title, activeClass, options, lead, marks, nameTag, titleBadges, line, actions,
}) {
  const extraClass = options.extraClass ? ' ' + options.extraClass : '';
  const extraAttrs = options.extraAttrs ? ' ' + options.extraAttrs : '';
  return `<a href="/?session=${s.id}&filter=${filter}"
     class="session-row group flex items-center gap-2 px-3 py-1 rounded-lg text-sm transition-colors ${activeClass}${extraClass}" ondblclick="sidebarControl('startRename', event, '${s.id}')"
     onclick="event.preventDefault(); sidebarControl('switchSession', '${s.id}')"
     id="session-${s.id}"${extraAttrs}>
    <span class="session-lead">${lead}</span>
    <span class="session-row-name flex-1 min-w-0">
      <span class="flex items-center gap-1.5 min-w-0">
        <span class="session-marks">${marks}</span>
        <span class="flex items-center gap-1.5 min-w-0 session-title-text">
          <span class="truncate flex-1 min-w-0 session-name" title="${escapeHtmlAttr(s.name)}">${sessionNameHtml(title)}</span>
          ${nameTag}${titleBadges}
        </span>
      </span>
      ${line}
    </span>
    ${actions}
  </a>`;
}

// Empty list note shared by the grouped/search lists here and, through the
// namespace, the archived list in archived.js. A markup change is made here
// once, not in each list's empty branch. The note takes the tone of the group
// label it stands in for. Slate-400 reads 6.34:1 on the sidebar, where
// slate-500 read 3.42:1, under the 4.5:1 floor for this 14px text.
function renderEmptyNote(text) {
  return `<p class="text-slate-400 text-sm px-3 py-2">${text}</p>`;
}

// The search overlay's pending and failure notes. They are search paints too,
// so they set the same marker a result paint does, and the Workspace badge
// repaint keeps its rows off this view.
function renderSearchNote(text) {
  groupsState.searchListPainted = true;
  const nav = document.getElementById('session-list');
  if (nav) nav.innerHTML = renderEmptyNote(text);
}

  const groupsState = {
    lastGroupedRenderArgs: null,
    // The preview limit the last paint of the sidebar's list used, and the group count it shared that limit over. The
    // observer below repaints only when the list's height moves the limit, so a resize inside one row's band costs no
    // paint.
    paintedPreviewLimit: null,
    paintedPreviewGroups: 1,
    // A module the page fetched after its document registers a row decoration (a badge, a line, a menu item) after the
    // list painted. The paint it missed leaves the rows it decorates bare. It asks for this repaint, which paints the
    // last paint's own arguments again. That means no list refetch: an empty or search paint is redrawn as itself,
    // rather than replaced by the rows an earlier paint left behind.
    lastListPaint: null,
    // Whether the last renderSessionList call painted the search overlay. The
    // search flow never assigns currentFilter, so this marker — not the filter
    // state — is what tells the delete path a flat search list is on screen.
    searchListPainted: false,
  };
// Whether a row refresh moves rows into or out of the Workspace the memory holds: a named row the list lacks, or a
// gone id the list holds. Such a change alters the groups' counts, which only a full listing carries.
function rowsChangeMembership(rows, goneIds) {
  const held = new Set(groupsState.lastGroupedRenderArgs.sessions.map(s => s.id));
  return rows.some(row => !held.has(row.id)) || goneIds.some(id => held.has(id));
}
function toggleSessionGroup(key) {
  const collapsedState = loadGroupCollapsedState(SESSION_GROUP_COLLAPSED_STORAGE_KEY);
  const wasCollapsed = collapsedState[key] === true;
  collapsedState[key] = !wasCollapsed;
  localStorage.setItem(SESSION_GROUP_COLLAPSED_STORAGE_KEY, JSON.stringify(collapsedState));

  const items = Array.from(document.querySelectorAll('.session-group-items'))
    .find(el => el.dataset.sgroupItems === key);
  if (items) items.classList.toggle('hidden');
  const group = Array.from(document.querySelectorAll('.session-group'))
    .find(el => el.dataset.sgroupKey === key);
  if (group) {
    const chevron = group.querySelector('.session-group-chevron');
    if (chevron) chevron.classList.toggle('rotate-90', wasCollapsed);
  }
}

// A group-header create (session-view.js) marks its target expanded before the
// create's repaint, so the new row appears visible inside the group it names.
function expandSessionGroup(key) {
  const collapsedState = loadGroupCollapsedState(SESSION_GROUP_COLLAPSED_STORAGE_KEY);
  collapsedState[key] = false;
  localStorage.setItem(SESSION_GROUP_COLLAPSED_STORAGE_KEY, JSON.stringify(collapsedState));
}

// The short form of a pool name for a row's line: its first word, with more words while the stub is under four
// characters or ends in a separator. A name the stub reaches whole stays whole; a shorter stub ends in an ellipsis.
function poolStub(poolName) {
  const minChars = 4;
  const words = poolName.split(' ');
  let stub = words[0];
  for (let i = 1; i < words.length && (stub.length < minChars || stub.endsWith('·')); i += 1) {
    stub += ` ${words[i]}`;
  }
  return stub === poolName ? stub : `${stub}…`;
}

// Model label for a session row, from the one label function. A worker row carries the pool id in `pool` when its
// backend is a pool, since its `backend` then holds the member its run uses. A pool row's label is "pool → member"
// (with the model after the member). On the row's line it shows the member alone when the member already begins with
// the pool name, and otherwise the pool's stub, the arrow and the member (renderBackendLabel). The full label is the
// title. A single-option row shows the option without the backend-family prefix, because beside the date the 320px
// sidebar leaves only ~67px. Returns null when the session carries no backend id.
function sessionBackendLabel(session) {
  const backendId = (session && session.backend) || '';
  if (!backendId) return null;
  const sessionBackend = session.pool || backendId;
  const pool = isPoolBackend(sessionBackend);
  const full = sessionModelLabel(sessionBackend, session.pool_member, session.native_model, 'full');
  if (!pool) return { full, display: sessionModelLabel(sessionBackend, null, null, 'compact'), pool };
  const poolName = sessionModelLabel(sessionBackend, null, null, 'full');
  if (full === poolName) return { full, pool, poolStub: '', memberText: full };
  const prefix = `${poolName} → `;
  if (!full.startsWith(prefix)) throw new Error(`Pool label "${full}" does not begin with "${prefix}"`);
  const memberText = full.slice(prefix.length);
  if (memberText.startsWith(poolName)) return { full, pool, poolStub: '', memberText };
  return { full, pool, poolStub: poolStub(poolName), memberText };
}

// A backend label as a row's line draws it. A pool label is its stub, then a tail of the arrow and the member text, or
// the member text alone when the member already begins with the pool name. The tail yields before the stub, so a
// squeezed line keeps the stub's ellipsis and drops the arrow with the member. A single option draws its one text. The
// title is the full label either way. extraClass adds the caller's colour.
function renderBackendLabel(label, extraClass = '') {
  const title = ` title="${escapeHtmlAttr(label.full)}"`;
  if (!label.pool) {
    return `<span class="session-backend truncate min-w-0 ${extraClass}"${title}>${escapeHtml(label.display)}</span>`;
  }
  const member = `<span class="session-backend-member truncate">${escapeHtml(label.memberText)}</span>`;
  if (!label.poolStub) {
    return `<span class="session-backend session-backend-label min-w-0 ${extraClass}"${title}>${member}</span>`;
  }
  const stub = `<span class="session-backend-pool">${escapeHtml(label.poolStub)}</span>`;
  const tail = `<span class="session-backend-tail"><span class="session-backend-arrow">→</span>${member}</span>`;
  return `<span class="session-backend session-backend-label min-w-0 ${extraClass}"${title}>${stub}${tail}</span>`;
}

  Sidebar.groupsParts = {
    isGroupLimitExpanded, SESSION_GROUP_LIMIT_STORAGE_KEY, setGroupLimitExpanded, groupsState,
    updateGroupLimitDom, groupPreviewLimit, renderEmptyNote, groupSessionsBySortedKeys, loadGroupCollapsedState,
    SESSION_GROUP_COLLAPSED_STORAGE_KEY, loadGroupLimitState, groupPreviewLimitExemptions,
    GROUP_SESSION_PREVIEW_MIN, groupLimitItemOptions, expandChevron,
    SESSION_GROUP_CHEVRON_CLASS, sessionBackendLabel, renderBackendLabel, sessionRowActiveClass, renderStarButton,
    renderRowActionButton, renderSettingsButton, renderArchiveButton, renderNewChildButton, sessionRowBadges,
    sessionRowLines, sessionRowNotes, renderSessionRowShell, sessionRowTitleBadges, SEARCH_MATCH_LIMIT,
    registerGroupPreviewLimitExemption, registerSessionRowBadge, registerSessionRowTitleBadge,
    registerSessionRowLine, registerSessionRowNote, registerSessionMenuItems, registerGroupMenuItem,
    renderSearchNote, resetGroupLimitState, toggleSessionGroup, rowsChangeMembership, sessionMenuItemSources,
    groupMenuItems, filterPillClass, starButtonOnclick, expandSessionGroup
  };
})();
