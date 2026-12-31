(function() {
  const Chat = globalThis.Chat;
  const formatBubbleTime = Chat.formatBubbleTime;

  // ---------------------------------------------------------------------------
  // The model switch line: one line in the view row that names the last model switch in force, and the panel under it.
  // The server decides which switch that is (the `model_switch` field of the bootstrap and usage answers).
  // ---------------------------------------------------------------------------

  // A cut name narrower than this shows no readable text, so it leaves the line.
  const MIN_NAME_PX = 24;

  let shown = null;  // the JSON of the notice the line shows, or null
  let listening = false;

  function detailOf(msg) {
    if (msg.subagent !== false) return msg.content;
    return 'Until this turn ends. ' + (msg.reason
      ? 'The safety check refused the request: ' + msg.reason + '.'
      : 'Reason: not reported.');
  }

  function element(id) {
    return document.getElementById(id);
  }

  // Drops the parts the line has no room for, in order: the time, the words, the old name, then the arrow with the new
  // name, which leaves the warning icon as the panel's button. CSS shortens the old name before the new one.
  function fit() {
    const line = element('model-switch-line');
    const oldName = element('model-switch-old');
    const newName = element('model-switch-new');
    const cut = () => [line, oldName, newName].some((node) => node.scrollWidth > node.clientWidth);
    line.classList.remove('no-time', 'no-lead', 'no-old', 'no-new');
    if (cut()) line.classList.add('no-time');
    if (cut()) line.classList.add('no-lead');
    if (cut() && oldName.clientWidth < MIN_NAME_PX) line.classList.add('no-old');
    if (newName.scrollWidth > newName.clientWidth && newName.clientWidth < MIN_NAME_PX) line.classList.add('no-new');
  }

  function setOpen(open) {
    element('model-switch-panel').classList.toggle('hidden', !open);
    element('model-switch-line').setAttribute('aria-expanded', String(open));
  }

  function isOpen() {
    return !element('model-switch-panel').classList.contains('hidden');
  }

  function listen() {
    if (listening) return;
    listening = true;
    element('model-switch-line').addEventListener('click', () => setOpen(!isOpen()));
    document.addEventListener('click', (event) => {
      if (isOpen() && !element('model-switch').contains(event.target)) setOpen(false);
    });
    document.addEventListener('keydown', (event) => {
      if (event.key === 'Escape' && isOpen()) setOpen(false);
    });
    new ResizeObserver(() => { if (shown !== null) fit(); }).observe(element('model-switch'));
  }

  // Shows the switch `msg` (the server's notice), or removes the line when there is none. The same notice again leaves
  // the line and an open panel as they are.
  function setModelSwitch(msg) {
    const next = msg ? JSON.stringify(msg) : null;
    if (next === shown) return;
    shown = next;
    const slot = element('model-switch');
    slot.classList.toggle('hidden', !msg);
    if (!msg) {
      setOpen(false);
      return;
    }
    listen();
    const from = String(msg.configured_model);
    const to = msg.served_models.join(', ');
    const when = msg.timestamp ? formatBubbleTime(msg.timestamp) : '';
    const detail = detailOf(msg);
    const full = 'Model switched: ' + from + ' → ' + to + (when ? ' · ' + when : '') + '. ' + detail;
    element('model-switch-icon').innerHTML = cbIcon('warning', 13);
    element('model-switch-old').textContent = from;
    element('model-switch-new').textContent = to;
    element('model-switch-time').textContent = when ? '· ' + when : '';
    element('model-switch-line').setAttribute('title', full);
    element('model-switch-panel-old').textContent = from;
    element('model-switch-panel-new').textContent = to;
    element('model-switch-panel-time').textContent = when ? ' · ' + when : '';
    element('model-switch-panel-detail').textContent = detail;
    fit();
  }

  Chat.wire({}, {setModelSwitch});
})();
