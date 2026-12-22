// A *.source.test.{js,mjs} suite reads repository source files only: no server, no browser, no subprocess, and no VM or
// DOM execution. CI runs these suites on every pull request outside the unit-time gate, so this check holds each of
// them, and every local module it loads, to that property.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');

// A server, a subprocess, a VM, a thread or a browser or DOM package. The browser drivers and VM harnesses under
// web/tests load one of these, so the walk over local modules rejects them too.
const FORBIDDEN =
  /^(?:(?:node:)?(?:child_process|cluster|dgram|http|http2|https|net|tls|vm|worker_threads)|(?:playwright|puppeteer|jsdom|happy-dom)(?:[-/].*)?|@playwright\/.*)$/;
const LOAD = /(?:\brequire\s*\(|\bimport\s*\(|\bimport\b|\bfrom\b)\s*(['"])([^'"\n]+)\1/g;
// A load whose specifier is not a literal cannot be followed.
const COMPUTED_LOAD = /\b(?:require|import)\s*\(\s*(?!['"\s])/;

function violations(entry) {
  const found = [];
  const seen = new Set();
  const visit = (file) => {
    if (seen.has(file)) return;
    seen.add(file);
    const source = fs.readFileSync(file, 'utf8');
    const name = path.relative(__dirname, file);
    if (COMPUTED_LOAD.test(source)) found.push(`${name} loads a module by a computed name`);
    for (const [, , specifier] of source.matchAll(LOAD)) {
      if (FORBIDDEN.test(specifier)) found.push(`${name} loads ${specifier}`);
      else if (specifier.startsWith('.')) visit(require.resolve(path.resolve(path.dirname(file), specifier)));
    }
  };
  visit(entry);
  return found;
}

test('every source-scan suite reads source files only', () => {
  const suites = fs.readdirSync(__dirname).filter((name) => /\.source\.test\.m?js$/.test(name));
  assert.ok(suites.length > 0, 'web/tests holds source-scan suites');
  const found = suites.flatMap((name) => violations(path.join(__dirname, name)));
  assert.deepEqual(found, [],
    'a suite that needs a server, a browser, a subprocess or a VM is named *.integration.test.*');
});
