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

// The source of the vendored `name` script that index.html loads, read from web/static/vendor. index.html owns the
// version in the file name, so an update of the vendored file needs no change here.
function readVendorScript(name) {
  const html = fs.readFileSync(INDEX_HTML, 'utf8');
  const tags = new RegExp(`src="/static/vendor/(${name}-[\\d.]+\\.min\\.js)"`, 'g');
  const files = [...html.matchAll(tags)].map((m) => m[1]);
  if (files.length !== 1) {
    throw new Error(`index.html must load exactly one /static/vendor/${name}-<version>.min.js, found ${files.length}: `
        + `${files.join(', ') || 'none'}`);
  }
  return fs.readFileSync(path.join(WEB_ROOT, 'static', 'vendor', files[0]), 'utf8');
}

// Server-artifact mode: CHARLIEBOT_INLINE_JS_TABLE names the JSON object that `inline-js-table` (charliebot-server)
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

// The voice input script's parts in load order. voice-events.js loads them one after another as plain scripts, so a
// suite that runs the voice input in one vm context runs their concatenation.
const VOICE_INPUT_PARTS = ['voice-input.js', 'voice-transport.js', 'voice-overlay.js'];
function readVoiceInputStatic() {
  return VOICE_INPUT_PARTS.map((part) => readPackageStatic('features', 'voice', part)).join('\n');
}

// The artifact comment tray's parts in load order. artifact_view.rs loads them one after another as plain scripts; a
// suite runs each part into its vm context under the part's own name, as the page does.
const ARTIFACT_COMMENTS_PARTS = [
  'artifact-comments.js', 'artifact-comments-objects.js', 'artifact-comments-blocks.js', 'artifact-linked-section.js',
  'artifact-comments-tray.js', 'artifact-comments-notice.js', 'artifact-comments-ask.js', 'artifact-comments-marks.js',
  'artifact-comments-changed.js', 'artifact-comments-selection.js', 'artifact-comments-install.js',
];
function readArtifactCommentsParts() {
  return ARTIFACT_COMMENTS_PARTS.map((name) => ({name, source: readPackageStatic('features', 'artifacts', name)}));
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
  const files = indexScriptPaths().filter((p) => p.startsWith(prefix) && !LATER_PARTS.has(p));
  if (files.length === 0) {
    throw new Error(`index.html loads no /static/js/${prefix} scripts — the harness module list is empty`);
  }
  return files;
}

// The page's FOR_YOU_RULE: the store's for_you::page_rule(), which the Rust test the_page_rule_is_the_fixture_the_js_harness_loads
// checks against this file.
const FOR_YOU_RULE = JSON.parse(fs.readFileSync(path.join(__dirname, '..', 'for_you_rule.json'), 'utf8'));

// A module the page splits into parts. The page loads each part as its own script, in the order listed here, and the
// suites that name the module by its old file name load every part in that order, as the single file did.
const SPLIT_SCRIPTS = {
  'chat/turn-engine.js': ['chat/turn-engine.js', 'chat/turn-engine-window.js', 'chat/turn-engine-api.js'],
  // markdown-renderer.js calls cjkEmphasisToken at marked's emStrong, so the CJK emphasis rule runs ahead of it.
  'markdown-renderer.js': ['cjk-emphasis.js', 'markdown-renderer.js', 'markdown-render.js'],
  'chat/rendering.js': ['chat/rendering.js', 'chat/rendering-messages.js'],
  'sidebar/groups.js': ['sidebar/groups.js', 'sidebar/search-rows.js', 'sidebar/groups-render.js'],
  'sidebar/session-view.js': [
    'sidebar/session-view.js', 'sidebar/session-older.js', 'sidebar/render-failure.js', 'sidebar/session-open.js',
    'sidebar/session-create.js',
  ],
};

// The scripts a module needs ahead of it, in the page's order: the page loads them first, or its loader downloads them
// ahead of a module it loads on demand (templates/js/chat/status-panel.js). A harness that runs the module runs these
// first, since the module reads them when it loads. The derived module list reads the page's include tags, so it
// names these scripts where the page includes them and needs no entry here.
const LOADER_PREREQUISITES = {
  'chat/status-panel.js': ['reply_shortcuts.js', 'chat/status-shortcuts.js'],
  'markdown-renderer.js': ['highlight-lazy.js'],
  'utils.js': ['artifact-link.js'],
};

// The script names a loader runs for one name: its prerequisites, then the name's parts when it is split, else the name.
function scriptParts(name) {
  return [...(LOADER_PREREQUISITES[name] || []), ...(SPLIT_SCRIPTS[name] || [name])];
}

// The later parts of each split script. The page lists every part, and a list that named a part also runs the part
// its head expands to, so the derived list names each split script once, by its head.
const LATER_PARTS = new Set(Object.values(SPLIT_SCRIPTS).flatMap((parts) => parts.slice(1)));

// Runs each named source into the context in list order, labelling stack traces with the name as its filename.
// A name is relative to web/static/js, as readStatic takes it.
function loadScripts(context, names) {
  for (const name of names) {
    for (const part of scriptParts(name)) vm.runInContext(readStatic(part), context, {filename: part});
  }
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
    loadScripts(context, ['utils.js']);
    for (const [name, value] of stubs) context[name] = value;
  }
  runIconModule(context);
  loadScripts(context, files);
}

// The meaning table the page carries: each meaning's Lucide file, its fill flag when set, and the children of the
// file's <svg> root. The children are read as the server reads them (svg_children in
// rust/crates/runtime/services/src/icons.rs), so a test's markup matches the server's. The table is built from the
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
  readVendorScript,
  readPackageStatic,
  readVoiceInputStatic,
  ARTIFACT_COMMENTS_PARTS,
  readArtifactCommentsParts,
  indexScriptPaths,
  chatModules: () => scopedModules('chat/'),
  // The sidebar modules call the header's painters (session-header.js), which the page loads ahead of them.
  sidebarModules: () => ['session-header.js', ...scopedModules('sidebar/')],
  loadScripts,
  scriptParts,
  createVmContext,
  runStaticModules,
  runIconModule,
  iconTable,
  FOR_YOU_RULE,
  iconTableScript,
  LOADER_PREREQUISITES,
};
