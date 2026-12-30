(function() {
  const Sidebar = globalThis.Sidebar;

  // The most stack code points a render_error report carries: the unit the server's diag route counts.
  const RENDER_STACK_MAX_CHARS = 2000;

  // The stack a render_error report carries: the first RENDER_STACK_MAX_CHARS code points of the error's stack.
  // A thrown value without a string stack carries none.
  function renderErrorStack(err) {
    if (typeof err?.stack !== 'string') return null;
    return Array.from(err.stack).slice(0, RENDER_STACK_MAX_CHARS).join('');
  }

  // Replaces the chat area's content with the failure line, whose button runs retry. A page whose marked script did
  // not load cannot paint by retrying: the script tag runs once and the scripts that register with marked have run
  // without it, so the button reloads the page. The streaming holder survives the wipe, as the switch placeholder's
  // does.
  function showRenderFailure(retry) {
    const container = document.getElementById('messages');
    if (!container) return;
    const streamEl = document.getElementById('streaming-msg');
    container.innerHTML = '';
    if (streamEl) container.appendChild(streamEl);
    const row = document.createElement('div');
    row.id = 'render-failure';
    row.setAttribute('role', 'alert');
    row.className = 'px-4 py-2 flex flex-wrap items-center justify-center gap-2 text-sm text-slate-400';
    const label = document.createElement('span');
    label.textContent = 'This session could not be displayed.';
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'bg-slate-800 border border-slate-600 rounded text-slate-200 text-xs px-2 py-1 cursor-pointer';
    button.textContent = 'Try again';
    button.addEventListener('click', () => (typeof marked === 'undefined' ? location.reload() : retry()));
    row.appendChild(label);
    row.appendChild(button);
    container.appendChild(row);
  }

  Object.assign(Sidebar.sessionViewParts, {renderErrorStack, showRenderFailure});
})();
