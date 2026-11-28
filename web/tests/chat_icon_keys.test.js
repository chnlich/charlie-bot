// ---------------------------------------------------------------------------
// The chat page's icon list must name every icon meaning that the page's scripts draw. The list is the
// icon_script([...]) call in web/templates/partials/chat_scripts.html, and the page inlines only the meanings it
// names. cbIcon throws on a key the list lacks, so a missing key breaks the paint of the row or panel that draws it.
// The scan reads every script under web/static/js and web/features/*/static. Per script it takes the literal key of
// each cbIcon call, the literal key at the key argument of each helper in ICON_HELPERS, each literal iconKey field and
// each CB_ICON_TABLE property read. A key that a map supplies is checked by the map's values, from ICON_MAPS.
// ---------------------------------------------------------------------------
'use strict';

const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const ROOT = path.join(__dirname, '..', '..');
const CHAT_SCRIPTS = path.join(ROOT, 'web', 'templates', 'partials', 'chat_scripts.html');

// A helper that passes one argument on to cbIcon, and that argument's 0-based position. A literal key that a call
// passes there is drawn by the script that makes the call.
const ICON_HELPERS = [
  { name: 'setIcon', argument: 1 }, // artifact-comments.js: setIcon(slot, meaning, size)
  { name: 'stripButton', argument: 3 }, // diff_page.js: stripButton(gap, label, direction, icon)
  { name: 'renderRowActionButton', argument: 3 }, // groups.js: the iconKey of the row's action button
];

// A map whose values reach cbIcon, with the file that declares it as one literal object on one line.
const ICON_MAPS = [
  { file: 'web/static/js/chat/rendering.js', name: 'HANDLER_MARK_ICONS' },
];

const CLOSER = { '(': ')', '[': ']', '{': '}' };

function opens(ch) {
  return ch === '\'' || ch === '"' || ch === '`' || Object.hasOwn(CLOSER, ch);
}

// The index of the character that closes the string, template literal or bracket group opened at `index`. A
// template's ${...} and a bracket group hold code, so the strings and groups inside them are skipped whole.
function closeOf(text, index) {
  const open = text[index];
  for (let i = index + 1; i < text.length; i++) {
    const ch = text[i];
    if (open === '\'' || open === '"') {
      if (ch === '\\') i++;
      else if (ch === open) return i;
    } else if (open === '`') {
      if (ch === '\\') i++;
      else if (ch === '`') return i;
      else if (ch === '$' && text[i + 1] === '{') i = closeOf(text, i + 1);
    } else if (ch === CLOSER[open]) {
      return i;
    } else if (opens(ch)) {
      i = closeOf(text, i);
    }
  }
  throw new Error(`no closing character for '${open}' at offset ${index}`);
}

// The arguments of the call whose '(' is at `open`, each as the [start, end) offsets of its text.
function callArguments(text, open) {
  const args = [];
  let start = open + 1;
  for (let i = open + 1; i < text.length; i++) {
    const ch = text[i];
    if (ch === ')' || ch === ',') {
      args.push({ start, end: i });
      if (ch === ')') return args;
      start = i + 1;
    } else if (opens(ch)) {
      i = closeOf(text, i);
    }
  }
  throw new Error(`no closing parenthesis for the call at offset ${open}`);
}

// The keys that an argument's own code names: its quoted strings outside any nested group or template, so both
// branches of a ternary count and a template's text does not.
function argumentKeys(text, { start, end }) {
  const keys = [];
  for (let i = start; i < end; i++) {
    const ch = text[i];
    if (ch === '\'' || ch === '"') {
      const close = closeOf(text, i);
      const key = text.slice(i + 1, close);
      if (/^[a-z][a-z-]*$/.test(key)) keys.push({ key, index: i });
      i = close;
    } else if (opens(ch)) {
      i = closeOf(text, i);
    }
  }
  return keys;
}

function lineOf(text, index) {
  return text.slice(0, index).split('\n').length;
}

// Each literal key one script draws, with its file and line.
function drawnKeys(file, text) {
  const found = [];
  const add = (index, key) => found.push({ file, line: lineOf(text, index), key });
  for (const { name, argument } of [{ name: 'cbIcon', argument: 0 }, ...ICON_HELPERS]) {
    for (const call of text.matchAll(new RegExp(`\\b${name}\\(`, 'g'))) {
      const args = callArguments(text, call.index + call[0].length - 1);
      if (args.length > argument) {
        for (const { key, index } of argumentKeys(text, args[argument])) add(index, key);
      }
    }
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

function scriptFiles(directory) {
  return fs.readdirSync(directory, { withFileTypes: true }).flatMap((entry) => {
    const full = path.join(directory, entry.name);
    if (entry.isDirectory()) return scriptFiles(full);
    return entry.name.endsWith('.js') ? [full] : [];
  });
}

// Every script the scan reads: web/static/js, and the static directory of each feature under web/features.
function scannedFiles() {
  const features = path.join(ROOT, 'web', 'features');
  const featureStatic = fs.readdirSync(features, { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .map((entry) => path.join(features, entry.name, 'static'))
    .filter((directory) => fs.existsSync(directory));
  return [path.join(ROOT, 'web', 'static', 'js'), ...featureStatic].flatMap(scriptFiles);
}

test('the chat icon list names every literal key the scripts draw', () => {
  const listed = chatListKeys();
  const drawn = scannedFiles().flatMap((file) =>
    drawnKeys(path.relative(ROOT, file), fs.readFileSync(file, 'utf8')));
  assert.ok(drawn.length > 0, 'the scan found no literal icon key in the scanned scripts');
  const missing = drawn.filter((site) => !listed.has(site.key))
    .map((site) => `  ${site.file}:${site.line}  '${site.key}'`);
  assert.equal(missing.length, 0, `${missing.length} icon keys the scripts draw are absent from the chat list:\n` +
    `${missing.join('\n')}\nAdd each key to the icon_script list in web/templates/partials/chat_scripts.html.`);
});

test('the chat icon list names every value of the maps that cbIcon reads', () => {
  const listed = chatListKeys();
  const values = ICON_MAPS.flatMap(({ file, name }) =>
    literalMapValues(file, name).map((key) => ({ site: `${file} (${name})`, key })));
  const missing = values.filter((value) => !listed.has(value.key))
    .map((value) => `  ${value.site}  '${value.key}'`);
  assert.equal(missing.length, 0, `${missing.length} map values are absent from the chat list:\n` +
    `${missing.join('\n')}\nAdd each key to the icon_script list in web/templates/partials/chat_scripts.html.`);
});
