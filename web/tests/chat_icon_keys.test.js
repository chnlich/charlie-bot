// ---------------------------------------------------------------------------
// The chat page's icon list must name every icon meaning that the page's scripts draw. The list is the
// icon_script([...]) call in web/templates/partials/chat_scripts.html, and the page inlines only the meanings it
// names. cbIcon throws on a key the list lacks, so a missing key breaks the paint of the row or panel that draws it.
// The scan reads web/static/js: the literal keys of each cbIcon call (a ternary's branches too), each literal iconKey
// field and each CB_ICON_TABLE property read. Two dynamic sources are checked by their values: the literal map
// HANDLER_MARK_ICONS, which the test reads, and renderRowActionButton's iconKey argument, which the test enumerates.
// ---------------------------------------------------------------------------
'use strict';

const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const ROOT = path.join(__dirname, '..', '..');
const SCRIPT_DIR = path.join(ROOT, 'web', 'static', 'js');
const CHAT_SCRIPTS = path.join(ROOT, 'web', 'templates', 'partials', 'chat_scripts.html');

// renderRowActionButton(onclick, colorClass, title, iconKey) passes its iconKey to cbIcon, so no literal scan reads
// the key. Its three callers in groups.js pass these values, one per call site.
const ROW_ACTION_KEYS = [
  { site: 'web/static/js/sidebar/groups.js (renderArchiveButton)', key: 'archive' },
  { site: 'web/static/js/sidebar/groups.js (renderNewChildButton)', key: 'add' },
  { site: 'web/static/js/sidebar/groups.js (the archived row)', key: 'unarchive' },
];

function scriptFiles(directory) {
  return fs.readdirSync(directory, { withFileTypes: true }).flatMap((entry) => {
    const full = path.join(directory, entry.name);
    if (entry.isDirectory()) return scriptFiles(full);
    return entry.name.endsWith('.js') ? [full] : [];
  });
}

// Each key a source names literally, with its file and line: the quoted keys (single or double quotes) in a cbIcon
// call's first argument, the value of each iconKey field and each CB_ICON_TABLE property read.
function literalKeys(file, text) {
  const found = [];
  const add = (index, key) => found.push({ file, line: text.slice(0, index).split('\n').length, key });
  for (const call of text.matchAll(/\bcbIcon\(/g)) {
    const start = call.index + call[0].length;
    const argument = /^[^,)]*/.exec(text.slice(start))[0];
    for (const key of argument.matchAll(/['"]([a-z][a-z-]*)['"]/g)) add(start, key[1]);
  }
  for (const field of text.matchAll(/\biconKey:\s*['"]([a-z][a-z-]*)['"]/g)) add(field.index, field[1]);
  for (const read of text.matchAll(/CB_ICON_TABLE\.([a-z]+)\b/g)) add(read.index, read[1]);
  return found;
}

// The values of a map that a file declares as one literal object on one line.
function literalMapValues(file, name) {
  const text = fs.readFileSync(path.join(ROOT, file), 'utf8');
  const declared = new RegExp(`const ${name} = \\{([^}]*)\\}`).exec(text);
  assert.ok(declared, `${file} no longer declares ${name} as a literal object`);
  return [...declared[1].matchAll(/:\s*'([a-z][a-z-]*)'/g)].map((value) => value[1]);
}

function chatListKeys() {
  const list = /icon_script\(\[([^\]]*)\]\)/.exec(fs.readFileSync(CHAT_SCRIPTS, 'utf8'));
  assert.ok(list, 'chat_scripts.html no longer calls icon_script with a literal key list');
  return new Set([...list[1].matchAll(/'([^']+)'/g)].map((key) => key[1]));
}

test('the chat icon list names every literal key the scripts draw', () => {
  const listed = chatListKeys();
  const sites = scriptFiles(SCRIPT_DIR).flatMap((file) =>
    literalKeys(path.relative(ROOT, file), fs.readFileSync(file, 'utf8')));
  assert.ok(sites.length > 0, 'the scan found no literal icon key in web/static/js');
  const missing = sites.filter((site) => !listed.has(site.key))
    .map((site) => `  ${site.file}:${site.line}  '${site.key}'`);
  assert.equal(missing.length, 0, `${missing.length} icon keys the scripts draw are absent from the chat list:\n` +
    `${missing.join('\n')}\nAdd each key to the icon_script list in web/templates/partials/chat_scripts.html.`);
});

test('the chat icon list names every value of the maps and call-site keys that cbIcon reads', () => {
  const listed = chatListKeys();
  const values = [
    ...literalMapValues('web/static/js/chat/rendering.js', 'HANDLER_MARK_ICONS')
      .map((key) => ({ site: 'web/static/js/chat/rendering.js (HANDLER_MARK_ICONS)', key })),
    ...ROW_ACTION_KEYS,
  ];
  const missing = values.filter((value) => !listed.has(value.key))
    .map((value) => `  ${value.site}  '${value.key}'`);
  assert.equal(missing.length, 0, `${missing.length} map or call-site keys are absent from the chat list:\n` +
    `${missing.join('\n')}\nAdd each key to the icon_script list in web/templates/partials/chat_scripts.html.`);
});
