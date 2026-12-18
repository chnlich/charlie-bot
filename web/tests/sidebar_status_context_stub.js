// ---------------------------------------------------------------------------
// vm-context loader for web/static/js/sidebar/status.js, shared by the node
// --test harnesses that drive status.js standalone. It holds one base context
// (SESSION_ID 'session-a', silent console, an ok-empty-json fetch), and the
// harness's own globals spread over that base (document, fetch, backend
// fixtures). Then comes one load sequence: createContext, sidebar/namespace.js,
// sidebar/status.js. The load order every suite depends on lives in one place.
// ---------------------------------------------------------------------------
const vm = require('node:vm');

const { runIconModule, loadScripts } = require('./lib/static_sources');

function loadSidebarStatusContext(extraContext) {
  const context = {
    SESSION_ID: 'session-a',
    console: { error: () => {} },
    fetch: () => Promise.resolve({ ok: true, json: async () => ({}) }),
    ...extraContext,
  };
  vm.createContext(context);
  runIconModule(context);
  loadScripts(context, ['sidebar/namespace.js', 'sidebar/owed-read.js', 'sidebar/status.js']);
  return context;
}

module.exports = { loadSidebarStatusContext };
