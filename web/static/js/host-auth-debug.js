// The Debug button under each row of /host-auth. One click creates a manager session on the backend the header's dropdown
// names, adds a line under the row that links to the session, and sends the row's debug message as the session's first
// message. The message comes from the row's own JSON, read at the click, so it holds the row's state at that moment.
// Each click makes a new session and its own line. Nothing is stored, so a page reload drops the lines.
//
// The page's `request` helper answers a JSON request and throws the server's detail on a failed one, or the given
// label on a network error.
function initDebugSessions(request) {
  const backendSelect = document.getElementById('debug-backend');

  function postJson(body) {
    return { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) };
  }

  function addLink(lines, session) {
    const line = document.createElement('div');
    line.className = 'debug-line';
    const link = document.createElement('a');
    link.href = `/?session=${encodeURIComponent(session.id)}`;
    link.target = '_blank';
    link.rel = 'noopener';
    link.textContent = session.name;
    line.append('Debug session opened → ', link);
    lines.append(line);
  }

  // The session exists once its line is added, so a failed first message leaves the session reachable from the row.
  async function openDebugSession(row) {
    const lines = row.querySelector('[data-debug-lines]');
    lines.querySelector('.debug-error')?.remove();
    const failed = 'Debug in new session failed';
    const facts = await request(row.dataset.rowUrl, {}, failed);
    const session = await request('/api/sessions/', postJson({ backend: backendSelect.value }), failed);
    addLink(lines, session);
    await request(
      `/api/chat/${encodeURIComponent(session.id)}/message`,
      postJson({ content: facts.debug_message, uploaded_files: [], request_id: crypto.randomUUID() }),
      failed,
    );
  }

  for (const button of document.querySelectorAll('[data-debug-button]')) {
    button.addEventListener('click', () => {
      const row = button.closest('tr');
      openDebugSession(row).catch((error) => {
        const message = document.createElement('div');
        message.className = 'debug-error';
        message.textContent = error.message;
        row.querySelector('[data-debug-lines]').append(message);
      });
    });
  }
}
