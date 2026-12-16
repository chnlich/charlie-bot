// ---------------------------------------------------------------------------
// The voice backend caret menu
// ---------------------------------------------------------------------------
// The choices ride the page as VOICE_BACKENDS (id, label, livePartials,
// unavailableReason) with the server's VOICE_DEFAULT_BACKEND. The user's pick
// lives in localStorage. The relay, the upload's backend field, and the mic's
// tooltip all read the same selection. None of them compares against a backend
// id — the livePartials attribute decides everything. The page's voice-events
// part owns the selection and the tooltip, so both exist before this file loads.

// The caret's dropdown, anchored above the mic group the template renders. voice.css sizes it to its longest row.
const VOICE_MENU_CLASS = 'absolute bottom-full right-0 mb-2 rounded-lg border border-slate-600 bg-slate-800 ' +
  'py-1 shadow-lg z-50';
// The menu sits on slate-800. There, slate-500 holds 3.07:1, under the 4.5:1 floor for the title's
// 12 px and the unavailable rows' 14 px. A slate-400 label holds 5.7:1 and still reads dimmer than
// the enabled rows' slate-200.
const VOICE_MENU_TITLE_CLASS = 'px-3 py-1.5 text-xs text-slate-400';
const VOICE_MENU_ITEM_CLASS = 'flex w-full items-center gap-2 px-3 py-1.5 text-left text-sm';
const VOICE_MENU_ITEM_ENABLED_CLASS = ' text-slate-200 hover:bg-slate-700';
// An unavailable backend stays readable: its label names the config key the host must provide.
const VOICE_MENU_ITEM_DISABLED_CLASS = ' text-slate-400 cursor-not-allowed';
const VOICE_MENU_CHECK_CLASS = 'w-4 shrink-0 text-green-400';

let voiceMenu = null;
let voiceMenuRows = null;
let voiceMenuListenersAttached = false;

function ensureVoiceBackendMenu() {
  if (voiceMenu) return voiceMenu;
  const caret = document.getElementById('voice-backend-btn');
  if (!caret || !caret.parentElement) return null;
  const menu = document.createElement('div');
  menu.id = 'voice-backend-menu';
  menu.className = VOICE_MENU_CLASS;
  menu.classList.add('hidden'); // the caret's first click opens it
  const title = document.createElement('div');
  title.className = VOICE_MENU_TITLE_CLASS;
  title.textContent = 'Voice backend';
  menu.appendChild(title);
  voiceMenuRows = VOICE_BACKENDS.map((entry) => {
    const row = document.createElement('button');
    row.type = 'button';
    const unavailable = !!entry.unavailableReason;
    row.className = VOICE_MENU_ITEM_CLASS +
      (unavailable ? VOICE_MENU_ITEM_DISABLED_CLASS : VOICE_MENU_ITEM_ENABLED_CLASS);
    const check = document.createElement('span');
    check.className = VOICE_MENU_CHECK_CLASS;
    const labelSpan = document.createElement('span');
    labelSpan.className = 'voice-menu-label';
    // A backend whose credential is unset stays visible but unselectable, naming
    // the key it needs (never its value). An empty label leaves the reason by itself.
    labelSpan.textContent = unavailable
      ? (entry.label.trim() ? entry.label + ' · ' + entry.unavailableReason : entry.unavailableReason)
      : entry.label;
    row.appendChild(check);
    row.appendChild(labelSpan);
    if (unavailable) {
      row.disabled = true;
      row.title = entry.unavailableReason;
    } else {
      row.onclick = () => selectVoiceBackend(entry.id);
    }
    menu.appendChild(row);
    return {entry, row, check};
  });
  caret.parentElement.appendChild(menu);
  voiceMenu = menu;
  renderVoiceBackendMenu();
  return menu;
}

function renderVoiceBackendMenu() {
  if (!voiceMenuRows) return;
  const selected = selectedVoiceBackend();
  for (const {entry, check} of voiceMenuRows) {
    check.innerHTML = selected && entry.id === selected.id ? cbIcon('done', 12) : '';
  }
  updateVoiceMicTitle();
}

function selectVoiceBackend(id) {
  localStorage.setItem(VOICE_BACKEND_STORAGE_KEY, id);
  closeVoiceBackendMenu();
  renderVoiceBackendMenu();
}

function toggleVoiceBackendMenu() {
  const menu = ensureVoiceBackendMenu();
  if (!menu) return;
  if (menu.classList.contains('hidden')) openVoiceBackendMenu();
  else closeVoiceBackendMenu();
}

function openVoiceBackendMenu() {
  const menu = ensureVoiceBackendMenu();
  if (!menu) return;
  menu.classList.remove('hidden');
  setVoiceCaretGlyph(true);
  renderVoiceBackendMenu();
  positionVoiceBackendMenu();
  attachVoiceBackendMenuListeners();
}

// The caret's glyph follows the menu: disclosure while it is closed, disclosure-open while it is open.
function setVoiceCaretGlyph(open) {
  const caret = document.getElementById('voice-backend-btn');
  if (caret) caret.innerHTML = cbIcon(open ? 'disclosure-open' : 'disclosure', 12, 'text-slate-400');
}

function positionVoiceBackendMenu() {
  // The menu is right-aligned to the mic group. Where the group's right edge
  // leaves too little room for the menu, a negative right offset moves the
  // menu's right edge past the group. Its left edge then sits at the margin.
  const margin = 8;
  voiceMenu.style.left = '';
  voiceMenu.style.right = '';
  const rect = voiceMenu.getBoundingClientRect();
  if (rect.left < margin) {
    voiceMenu.style.left = 'auto';
    voiceMenu.style.right = (rect.left - margin) + 'px';
  } else if (rect.right > window.innerWidth - margin) {
    voiceMenu.style.left = 'auto';
    voiceMenu.style.right = (rect.right - (window.innerWidth - margin)) + 'px';
  }
}

// A pointerdown inside the menu is a row click, and one inside the caret reaches
// the caret's own click handler, which toggles the open menu closed. Every other
// pointerdown closes the menu before the target's own handler runs.
function onVoiceBackendMenuPointerDown(event) {
  const target = event.target;
  const caret = document.getElementById('voice-backend-btn');
  if ((voiceMenu && voiceMenu.contains(target)) || (caret && caret.contains(target))) return;
  closeVoiceBackendMenu();
}

function onVoiceBackendMenuKeyDown(event) {
  if (event.key === 'Escape') closeVoiceBackendMenu();
}

function detachVoiceBackendMenuListeners() {
  if (!voiceMenuListenersAttached) return;
  document.removeEventListener('pointerdown', onVoiceBackendMenuPointerDown, true);
  document.removeEventListener('keydown', onVoiceBackendMenuKeyDown, true);
  window.removeEventListener('resize', closeVoiceBackendMenu);
  voiceMenuListenersAttached = false;
}

function attachVoiceBackendMenuListeners() {
  detachVoiceBackendMenuListeners();
  document.addEventListener('pointerdown', onVoiceBackendMenuPointerDown, true);
  document.addEventListener('keydown', onVoiceBackendMenuKeyDown, true);
  window.addEventListener('resize', closeVoiceBackendMenu);
  voiceMenuListenersAttached = true;
}

function closeVoiceBackendMenu() {
  detachVoiceBackendMenuListeners();
  if (!voiceMenu) return;
  voiceMenu.classList.add('hidden');
  setVoiceCaretGlyph(false);
}
