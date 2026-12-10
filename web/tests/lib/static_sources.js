// ---------------------------------------------------------------------------
// Loader for the committed web/static/js sources, shared by the node --test
// vm-harness tests. Callers pass the path relative to web/static/js
// (e.g. 'chat/namespace.js').
// ---------------------------------------------------------------------------
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

// web/, the root the page's templates, static files and feature packages live under.
const WEB_ROOT = path.join(__dirname, '..', '..');
const INDEX_HTML = path.join(WEB_ROOT, 'templates', 'index.html');
// The page's scripts stand in the tail partial index.html names, so the harness reads both files in page order.
const CHAT_SCRIPTS = path.join(WEB_ROOT, 'templates', 'partials', 'chat_scripts.html');

// Server-artifact mode: CHARLIEBOT_INLINE_JS_TABLE names the JSON object that `inline-js-table` (charliebot-inline-js)
// prints, the minified text the server serves for each inline module body. A module the object names reads as that
// text, so a suite checks what the page carries. Any other file reads from its source, and a named file that is
// missing fails the read.
const INLINE_JS_TABLE = process.env.CHARLIEBOT_INLINE_JS_TABLE;
const servedScripts = INLINE_JS_TABLE ? JSON.parse(fs.readFileSync(INLINE_JS_TABLE, 'utf8')) : null;

function readStatic(...parts) {
  const name = `js/${parts.join('/')}`;
  if (servedScripts && Object.hasOwn(servedScripts, name)) return servedScripts[name];
  return fs.readFileSync(path.join(WEB_ROOT, 'static', 'js', ...parts), 'utf8');
}

// A package's source: web/<kind>/<name>/templates/<name>/<parts> for a script or style a page part includes in the
// document. Else web/<kind>/<name>/static/<parts> for a file the server serves at /static/<kind>/<name>/.
function readPackageStatic(kind, name, ...parts) {
  const packageRoot = path.join(WEB_ROOT, kind, name);
  const included = path.join(packageRoot, 'templates', name, ...parts);
  return fs.readFileSync(fs.existsSync(included) ? included : path.join(packageRoot, 'static', ...parts), 'utf8');
}

// Script paths the chat page carries in document order, relative to web/static/js. The page includes each core
// script into the document, so the vm harnesses derive their module lists from the include tags and a script
// added to or reordered on the page cannot drift from what the harnesses load. The page's scripts are the tail
// partial it names after its markup, so the partial's tags follow index.html's. A script the page loads by a
// versioned src tag counts with the included ones.
function indexScriptPaths() {
  const html = fs.readFileSync(INDEX_HTML, 'utf8') + fs.readFileSync(CHAT_SCRIPTS, 'utf8');
  return [...html.matchAll(/<script>\{% include 'js\/([^']+)' %\}<\/script>|<script src="\/static\/js\/([^"?]+)\?v=/g)]
    .map((m) => m[1] || m[2]);
}

function scopedModules(prefix) {
  const files = indexScriptPaths().filter((p) => p.startsWith(prefix));
  if (files.length === 0) {
    throw new Error(`index.html loads no /static/js/${prefix} scripts — the harness module list is empty`);
  }
  return files;
}

const UTILS_JS = readStatic('utils.js');

// The page's FOR_YOU_RULE: the store's for_you::page_rule(), which the Rust test the_page_rule_is_the_fixture_the_js_harness_loads
// checks against this file.
const FOR_YOU_RULE = JSON.parse(fs.readFileSync(path.join(__dirname, '..', 'for_you_rule.json'), 'utf8'));

// Runs each named source into the context in list order, labelling stack traces with the name as its filename.
// A name is relative to web/static/js, as readStatic takes it.
function loadScripts(context, names) {
  for (const name of names) vm.runInContext(readStatic(name), context, {filename: name});
  return context;
}

// A vm context over `globals`, the object the sources read as their global scope, with the named sources run into
// it. Returns `globals`, now the context.
function createVmContext(globals = {}, names = []) {
  vm.createContext(globals);
  return loadScripts(globals, names);
}

// Run each file into the vm context in list order, labelling stack traces with
// the real file name. The page loads utils.js ahead of every chat and sidebar
// module, and a module that reads its column-form or time helpers fails to load
// without them, so a harness that has not run utils.js yet runs it first. The
// harness's own globals keep their values: its time forms and feature loaders
// stand in for the ones utils.js defines.
function runStaticModules(context, files) {
  // The page's FOR_YOU_RULE, which index.html renders from the store's for_you rule.
  if (context.FOR_YOU_RULE === undefined) context.FOR_YOU_RULE = FOR_YOU_RULE;
  if (typeof context.expandSessionColumns !== 'function') {
    const stubs = Object.entries(context);
    vm.runInContext(UTILS_JS, context, {filename: 'utils.js'});
    for (const [name, value] of stubs) context[name] = value;
  }
  runIconModule(context);
  loadScripts(context, files);
}

// The meaning table the page carries: each meaning's Lucide file, its fill flag when set, and the children of the
// file's <svg> root. The children are read as the server reads them (svg_children in
// rust/crates/runtime/registry/src/icons.rs), so a test's markup matches the server's. The table is built from the
// committed icons.json and the Lucide files.
function iconTable() {
  const iconsDir = path.join(WEB_ROOT, 'static', 'icons');
  const meanings = JSON.parse(fs.readFileSync(path.join(iconsDir, 'icons.json'), 'utf8'));
  const table = {};
  for (const [key, meaning] of Object.entries(meanings)) {
    const source = fs.readFileSync(path.join(iconsDir, 'lucide', `${meaning.lucide}.svg`), 'utf8');
    const start = source.indexOf('>', source.indexOf('<svg')) + 1;
    const end = source.lastIndexOf('</svg>');
    const shapes = source.slice(start, end);
    table[key] = meaning.fill === true
      ? {lucide: meaning.lucide, fill: true, shapes}
      : {lucide: meaning.lucide, shapes};
  }
  return table;
}

// The icon module the page inlines ahead of every script: the table icon_script() emits, then icons.js.
// The page's include list skips it, because its tag sits behind icon_script().
function iconTableScript() {
  return `window.CB_ICON_TABLE = ${JSON.stringify(iconTable())};`;
}

// Runs the icon module into a vm context once: cbIcon and the table it reads. A context without a window
// object gets its global as window, the page's own arrangement. A harness's window stub keeps its own copy,
// so the table and cbIcon are also set on the global, where the chat modules read them as bare names.
function runIconModule(context) {
  if (typeof context.cbIcon === 'function') return;
  vm.runInContext('if (typeof window === \'undefined\') { globalThis.window = globalThis; }', context);
  vm.runInContext(iconTableScript(), context, {filename: 'icons.table.js'});
  loadScripts(context, ['icons.js']);
  vm.runInContext('globalThis.CB_ICON_TABLE = window.CB_ICON_TABLE; globalThis.cbIcon = window.cbIcon;', context);
}

module.exports = {
  readStatic,
  readPackageStatic,
  indexScriptPaths,
  chatModules: () => scopedModules('chat/'),
  sidebarModules: () => scopedModules('sidebar/'),
  loadScripts,
  createVmContext,
  runStaticModules,
  runIconModule,
  iconTable,
  FOR_YOU_RULE,
  iconTableScript,
};
