// ---------------------------------------------------------------------------
// The sidebar's "Move under…" picker (sidebar/session-move.js). A manager row's
// Settings menu opens it (session-menus.js). The picker lists the manager
// sessions the moved session can go under. A pick sends one PATCH that sets the
// moved session's task parent; "Top level" sends null.
//
// Neither request holds the dialog. It opens with the rows the page already has:
// the painted sidebar rows, over the last answer of GET /api/sessions/?compact=move.
// Each open sends that request again, and its answer corrects the list in place. A
// pick marks its row "Moving…" at once. A 200 closes the dialog and moves the
// sidebar row. A refusal or a lost connection is listed in the dialog, or in a
// notice on the page when the dialog was closed during the move.
// ---------------------------------------------------------------------------
(function() {
  const Sidebar = globalThis.Sidebar;

// The dialog's footer: what the move does to the moved session. It shows before any pick.
const AFTER_MOVE_TEXT = 'After the move, this session follows the rules set by its new parent and the sessions above it, ' +
  'and its prompt names the new parent\'s goal. When this changes its prompt, a live conversation starts over ' +
  'on its next turn.';

const OVERLAY_ID = 'session-move-overlay';
const NOTICE_ID = 'session-move-notice';
const MOVING_LABEL = 'Moving…';
const LOST_CONNECTION_TEXT = 'The connection was lost, so the move is not confirmed. ' +
  'Check the sidebar before you move the session again.';
const TOP_LEVEL_LABEL = 'Top level';
const NO_MATCH_TEXT = 'No matching sessions';
// The search box takes the Set Group dialog's boundary and focus tones; session-actions.js gives their contrast.
const SEARCH_BORDER = '#94a3b8';
const SEARCH_FOCUS_BORDER = '#c084fc';
const SEARCH_CLASS = 'dialog-text-field w-full bg-slate-700 border rounded-lg px-3 py-1.5 text-sm text-slate-200 focus:outline-none mb-3';
// styles.css gives the list the height the dialog has left.
const LIST_CLASS = 'session-move-list flex flex-col gap-1.5 mb-3 overflow-y-auto';
// A choice is a flex item of the scrolling list. truncate sets overflow to hidden, which gives the item a zero
// automatic minimum height, so without shrink-0 the list squeezes each row to a share of its height. shrink-0 keeps
// each row at its line height plus padding, and the list scrolls the rest. The dialog-choice-row
// class gives the row its 44 px box on a touch screen (sidebar-interactions.css).
const CHOICE_CLASS = 'session-move-choice dialog-choice-row w-full text-left px-3 py-2 rounded-lg text-sm bg-slate-700 ' +
  'hover:bg-slate-600 text-slate-300 transition-colors flex items-center justify-between gap-3 shrink-0';
const NO_MATCH_CLASS = 'session-move-empty px-3 py-2 text-sm text-slate-400';
const ERROR_CLASS = 'flex flex-col gap-1 text-xs text-red-300';
const FOOTER_CLASS = 'mt-2 text-xs text-slate-400';
// The Set Group dialog's close control. The modal-close-btn class is styled by the page's close_button.html.
const CLOSE_BUTTON_CLASS = 'text-slate-500 hover:text-slate-300 p-1 modal-close-btn';

// The open picker: its overlay, the Escape listener that its close path removes, and the calls a move's answer makes
// into it. One picker is open at a time.
let openPicker = null;
// The rows of the last `compact=move` answer. The page's sidebar paints only a preview of each group, so this answer
// is what lists the other sessions before the next one arrives.
let lastMoveRows = [];
// The moves the server has not answered, by moved session: {parentId, label}. Closing the dialog leaves them here.
const pendingMoves = new Map();

function closeSessionMovePicker() {
  if (openPicker === null) return;
  openPicker.overlay.remove();
  document.removeEventListener('keydown', openPicker.onKeyDown);
  openPicker = null;
}

async function fetchSessionRows(url) {
  const res = await fetch(url);
  if (!res.ok) throw new Error(`Fetch ${url} failed: ${res.status}`);
  return res.json();
}

// The picker uses the Workspace list, including any waiting paths from Threads. It travels in
// `compact=move`'s column form, which carries the fields this picker reads and no other. The column form is about
// a fifth of the row array's bytes for the same rows.
async function fetchMoveRows() {
  const columns = await fetchSessionRows('/api/sessions/?compact=move');
  return Sidebar.expandSessionColumns(columns);
}

// The rows the page holds before an answer: the last answer's, each replaced by the sidebar's row of the same session,
// which the tree's row refresh keeps current.
function knownRows() {
  const rows = new Map(lastMoveRows.map((row) => [row.id, row]));
  for (const row of Sidebar.paintedRows()) rows.set(row.id, row);
  return Array.from(rows.values());
}

// A session the tree dropped leaves the last answer too, so the next open does not offer it.
function forgetMoveRows(goneIds) {
  lastMoveRows = lastMoveRows.filter((row) => !goneIds.includes(row.id));
}

// The manager rows the moved session can go under. The moved session, its descendants and its current parent are out.
// A descendant is found by walking the task parents of the merged rows, so a row from either list counts.
function moveCandidates(rows, moved) {
  const childrenOf = new Map();
  for (const row of rows) {
    if (!row.task_parent_id) continue;
    if (!childrenOf.has(row.task_parent_id)) childrenOf.set(row.task_parent_id, []);
    childrenOf.get(row.task_parent_id).push(row.id);
  }
  const excluded = new Set([moved.id]);
  if (moved.task_parent_id) excluded.add(moved.task_parent_id);
  const toWalk = [moved.id];
  while (toWalk.length > 0) {
    for (const childId of childrenOf.get(toWalk.pop()) || []) {
      if (!excluded.has(childId)) {
        excluded.add(childId);
        toWalk.push(childId);
      }
    }
  }
  return rows.filter((row) => row.profile === 'manager' && !excluded.has(row.id));
}

// The picker's dialog in the Set Group chrome. Its footer is set here, so it is on screen before any pick.
function buildMovePickerDialog() {
  const chrome = Sidebar.modalChrome;
  const overlay = document.createElement('div');
  overlay.id = OVERLAY_ID;
  overlay.className = chrome.overlay;
  const dialog = document.createElement('div');
  dialog.className = chrome.dialog;

  // The header names the operation and, under it, the session that moves. The session's name sets no bound, so it
  // is the line that elides: the operation's words stay whole, the way the menu item that opened the dialog reads.
  const header = document.createElement('div');
  header.className = 'flex items-start justify-between gap-2 mb-3';
  const title = document.createElement('div');
  title.className = 'min-w-0';
  const heading = document.createElement('p');
  heading.className = 'session-move-heading text-sm text-slate-300 font-semibold';
  heading.textContent = 'Move under…';
  const subject = document.createElement('p');
  subject.className = 'session-move-subject text-xs text-slate-400 truncate';
  title.appendChild(heading);
  title.appendChild(subject);
  const closeButton = document.createElement('button');
  closeButton.type = 'button';
  closeButton.title = 'Close';
  closeButton.className = CLOSE_BUTTON_CLASS;
  closeButton.innerHTML = cbIcon('close', 16, 'block');
  closeButton.addEventListener('click', closeSessionMovePicker);
  header.appendChild(title);
  header.appendChild(closeButton);

  const search = document.createElement('input');
  search.type = 'text';
  search.placeholder = 'Search sessions';
  search.className = SEARCH_CLASS;
  search.style.borderColor = SEARCH_BORDER;
  search.addEventListener('focus', () => { search.style.borderColor = SEARCH_FOCUS_BORDER; });
  search.addEventListener('blur', () => { search.style.borderColor = SEARCH_BORDER; });

  const list = document.createElement('div');
  list.className = LIST_CLASS;
  const errors = document.createElement('div');
  errors.className = ERROR_CLASS;
  errors.setAttribute('role', 'alert');
  // A screen reader hears the pick here: a button's changed text is not announced.
  const status = document.createElement('p');
  status.className = 'session-move-status';
  status.setAttribute('role', 'status');
  const footer = document.createElement('p');
  footer.className = FOOTER_CLASS;
  footer.textContent = AFTER_MOVE_TEXT;

  dialog.appendChild(header);
  dialog.appendChild(search);
  dialog.appendChild(list);
  dialog.appendChild(errors);
  dialog.appendChild(footer);
  overlay.appendChild(dialog);
  overlay.appendChild(status);
  overlay.addEventListener('click', (event) => {
    if (event.target === overlay) closeSessionMovePicker();
  });

  const showErrors = (lines) => {
    errors.innerHTML = '';
    for (const line of lines) {
      const message = document.createElement('div');
      message.textContent = line;
      errors.appendChild(message);
    }
  };
  return {overlay, heading, subject, search, list, errors, status, showErrors};
}

// A choice's button. Its label elides on its own span, so the "Moving…" beside it stays whole.
function choiceButton(choice, onPick) {
  const button = document.createElement('button');
  button.type = 'button';
  button.className = CHOICE_CLASS;
  button.dataset.parent = choice.parentId || '';
  const label = document.createElement('span');
  label.className = 'min-w-0 truncate';
  button.appendChild(label);
  button.addEventListener('click', () => onPick(choice.parentId, label.textContent));
  return button;
}

// Writes the choice's name and its state under `move`, the pending move of this session or undefined.
function paintChoice(button, choice, move) {
  const label = button.children[0];
  label.textContent = choice.label;
  // A session choice may elide its name, so its full name is also the hover text.
  if (choice.parentId !== null) button.title = choice.label;
  const picked = move !== undefined && move.parentId === choice.parentId;
  // The picked button is not `disabled`: a disabled button drops the keyboard focus.
  button.disabled = move !== undefined && !picked;
  button.setAttribute('aria-disabled', move !== undefined ? 'true' : 'false');
  button.setAttribute('aria-busy', picked ? 'true' : 'false');
  if (button.children.length > 1) button.children[1].remove();
  if (picked) {
    const mark = document.createElement('span');
    mark.className = 'shrink-0 text-blue-300';
    mark.textContent = MOVING_LABEL;
    button.appendChild(mark);
  }
}

// Brings the list to `choices` without moving a button that stays: the focused button keeps its focus, and the first
// row in the reader's view keeps its place when rows above it come or go.
function reconcileChoices(dialog, choices, onPick) {
  const {list, search} = dialog;
  const top = list.scrollTop > 0 ? list.getBoundingClientRect().top : null;
  const anchor = top === null ? null
    : Array.from(list.children).find((el) => el.getBoundingClientRect().bottom > top);
  const anchorOffset = anchor ? anchor.getBoundingClientRect().top - top : 0;
  const wanted = new Set(choices.map((choice) => choice.parentId || ''));
  const kept = new Map();
  for (const button of Array.from(list.children)) {
    if (wanted.has(button.dataset.parent)) {
      kept.set(button.dataset.parent, button);
    } else {
      if (button === document.activeElement) search.focus();
      button.remove();
    }
  }
  const move = dialog.pendingMove();
  let next = null;
  for (let i = choices.length - 1; i >= 0; i -= 1) {
    let button = kept.get(choices[i].parentId || '');
    if (!button) {
      button = choiceButton(choices[i], onPick);
      list.insertBefore(button, next);
    }
    paintChoice(button, choices[i], move);
    next = button;
  }
  if (anchor && wanted.has(anchor.dataset.parent)) {
    list.scrollTop += anchor.getBoundingClientRect().top - top - anchorOffset;
  }
}

// What the page shows of a move that did not happen, when no dialog of that session is open. It stays until closed.
function showMoveNotice(movedName, lines) {
  document.getElementById(NOTICE_ID)?.remove();
  const notice = document.createElement('div');
  notice.id = NOTICE_ID;
  notice.setAttribute('role', 'alert');
  notice.className = 'bg-slate-800 border border-slate-600 rounded-lg shadow-lg p-3 flex items-start gap-2';
  const text = document.createElement('div');
  text.className = 'min-w-0 flex flex-col gap-1 text-xs text-red-300';
  const heading = document.createElement('p');
  heading.className = 'text-sm text-slate-200 font-semibold truncate';
  heading.textContent = `“${movedName}” was not moved`;
  text.appendChild(heading);
  for (const line of lines) {
    const message = document.createElement('p');
    message.textContent = line;
    text.appendChild(message);
  }
  const close = document.createElement('button');
  close.type = 'button';
  close.title = 'Close';
  close.className = CLOSE_BUTTON_CLASS;
  close.innerHTML = cbIcon('close', 16, 'block');
  close.addEventListener('click', () => notice.remove());
  notice.appendChild(text);
  notice.appendChild(close);
  document.body.appendChild(notice);
}

// Puts the moved row in its new place ahead of the tree's push. The row refresh brings the rows of the new parent and
// the sessions above it, which the sidebar may not have painted.
function showMoved(sessionId, parentId) {
  lastMoveRows = lastMoveRows.map((row) => (row.id === sessionId ? {...row, task_parent_id: parentId} : row));
  Sidebar.moveRowInList(sessionId, parentId);
  const parentOf = new Map(knownRows().map((row) => [row.id, row.task_parent_id]));
  const above = new Set();
  for (let id = parentId; id && !above.has(id); id = parentOf.get(id)) above.add(id);
  for (const id of above) Sidebar.expandTreeNode(id);
  for (const id of [sessionId, ...above]) Sidebar.queueRowRefresh?.(id);
}

// Sends one move and tells its outcome to the dialog of that session, open now or opened again since the pick.
async function sendMove(sessionId, movedName, parentId) {
  let blockers = null;
  try {
    const res = await fetch('/api/sessions/' + sessionId, {
      method: 'PATCH',
      headers: JSON_HEADERS,
      body: JSON.stringify({task_parent_id: parentId}),
    }).catch((error) => {
      console.error('Move under lost its connection:', error);
      throw new Error(LOST_CONNECTION_TEXT);
    });
    if (res.status === 409) blockers = (await res.json()).detail.blockers;
    else if (!res.ok) throw new Error(`Move failed: ${res.status}`);
  } catch (error) {
    console.error('Move under failed:', error);
    blockers = [error.message];
  }
  pendingMoves.delete(sessionId);
  const dialog = openPicker !== null && openPicker.sessionId === sessionId ? openPicker : null;
  if (blockers === null) {
    if (dialog) closeSessionMovePicker();
    showMoved(sessionId, parentId);
  } else if (dialog) {
    dialog.refused(blockers);
  } else {
    showMoveNotice(movedName, blockers);
  }
}

async function openSessionMovePicker(sessionId) {
  closeSessionMovePicker();
  const dialog = buildMovePickerDialog();
  dialog.pendingMove = () => pendingMoves.get(sessionId);
  const onKeyDown = (event) => {
    if (event.key === 'Escape') closeSessionMovePicker();
  };

  let rows = knownRows();
  let movedName = '';
  // The known rows can be a preview or an out-of-date answer, so only this open's answer can say no session matches.
  let answered = false;
  // One pick sends one PATCH: a move in flight holds the next pick until its answer lands.
  const pick = (parentId, label) => {
    if (pendingMoves.has(sessionId)) return;
    pendingMoves.set(sessionId, {parentId, label});
    dialog.showErrors([]);
    render();
    sendMove(sessionId, movedName, parentId);
  };
  // Top level sits first and stays while the search narrows the sessions: it names no session. The picked row stays
  // while its move is pending, whatever the search or a later answer says.
  const render = () => {
    const move = pendingMoves.get(sessionId);
    dialog.status.textContent = move ? `Moving under ${move.label}…` : '';
    const moved = rows.find((row) => row.id === sessionId);
    if (!moved) return;
    movedName = moved.name;
    dialog.subject.textContent = `“${moved.name}”`;
    dialog.subject.title = moved.name;
    const query = dialog.search.value.trim().toLowerCase();
    const choices = moveCandidates(rows, moved)
        .filter((row) => row.name.toLowerCase().includes(query))
        .map((row) => ({parentId: row.id, label: row.name}));
    const noMatch = answered && query !== '' && choices.length === 0;
    if (moved.task_parent_id) choices.unshift({parentId: null, label: TOP_LEVEL_LABEL});
    if (move && !choices.some((choice) => choice.parentId === move.parentId)) choices.push(move);
    reconcileChoices(dialog, choices, pick);
    if (noMatch) {
      const note = document.createElement('p');
      note.className = NO_MATCH_CLASS;
      note.textContent = NO_MATCH_TEXT;
      dialog.list.appendChild(note);
    }
  };
  const refused = (blockers) => {
    dialog.showErrors(blockers);
    render();
  };
  openPicker = {overlay: dialog.overlay, onKeyDown, sessionId, refused};
  document.addEventListener('keydown', onKeyDown);
  document.body.appendChild(dialog.overlay);
  dialog.search.focus();
  // A new search is the reader's own change, so the list is built again in the rows' order.
  dialog.search.addEventListener('input', () => {
    dialog.list.innerHTML = '';
    render();
  });
  render();

  try {
    const answer = await fetchMoveRows();
    lastMoveRows = answer;
    rows = answer;
    answered = true;
    if (!answer.some((row) => row.id === sessionId)) {
      throw new Error(`Session ${sessionId} is not in the Workspace list`);
    }
    render();
  } catch (error) {
    console.error('Move under failed:', error);
    // A move's blockers are not replaced by the list's failure.
    if (dialog.errors.children.length === 0) dialog.showErrors([error.message]);
  }
}

Sidebar.wire({openSessionMovePicker}, {forgetMoveRows});

})();
