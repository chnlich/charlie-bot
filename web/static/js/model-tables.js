// The config tables the page holds (index.html declares them), replaced when a status answer names a newer config.
// The server builds both forms from one function (rust/crates/runtime/session-api/src/shell_config.rs). Every reader
// reads the tables when it paints, so replacing them and repainting the painted readers is the whole update.

// Rewrites a picker's options to the current entries. A picked value the entries still list stays picked; otherwise
// `fallback` is picked when they list it, and the first entry when they do not.
function fillBackendPicker(select, fallback) {
  const listed = (id) => BACKEND_PICKER_ENTRIES.some((entry) => entry.id === id);
  const picked = [select.value, fallback].find(listed) ?? BACKEND_PICKER_ENTRIES[0]?.id;
  select.innerHTML = '';
  for (const entry of BACKEND_PICKER_ENTRIES) {
    const option = document.createElement('option');
    option.value = entry.id;
    option.textContent = entry.label;
    select.appendChild(option);
  }
  if (picked !== undefined) select.value = picked;
}

function repaintBackendPickers() {
  const newSession = document.getElementById('new-session-backend');
  if (newSession) {
    repaintWhenBlurred(newSession, () => {
      fillBackendPicker(newSession, globalThis.ACTIVE_BACKEND_ID);
      newSession.classList.toggle('hidden', BACKEND_PICKER_ENTRIES.length === 0);
    });
  }
  // The session-action dialog's picker holds options only once a dialog has opened it.
  const action = document.getElementById('session-action-backend');
  if (action) repaintWhenBlurred(action, () => fillBackendPicker(action, getActiveBackendId()));
}

// Takes the `config` field of a status answer.
function applyShellConfig({fingerprint, tables}) {
  globalThis.SHELL_CONFIG = fingerprint;
  BACKEND_OPTIONS = Object.fromEntries(tables.backend_options.map((option) => [option.id, option.label]));
  BACKEND_TYPES = Object.fromEntries(tables.backend_options.map((option) => [option.id, option.type]));
  BACKEND_COMPACT = tables.backend_compact;
  BACKEND_POOLS = tables.backend_pools;
  BACKEND_LABELS = tables.labels;
  BACKEND_PICKER_ENTRIES = tables.picker_entries;
  DEFAULT_BACKEND_ID = tables.default_backend_id;

  updateActiveBackendBadges();
  globalThis.updateBackendHeaderControls?.(BACKEND_TYPES[getActiveBackendId()] || '');
  repaintBackendPickers();
  if (globalThis.currentFilter === 'archived') globalThis.Sidebar?.repaintArchivedTree?.();
  else globalThis.repaintRenderedRows?.();
  globalThis.Chat?.relabelDelegateCards?.();
  globalThis.rewarmOfflineShell?.();
}

// The status poll announces a config newer than the one the page holds (sidebar/status.js).
document.addEventListener('charliebot:shell-config', (event) => applyShellConfig(event.detail));
