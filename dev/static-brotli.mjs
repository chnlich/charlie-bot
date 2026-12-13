#!/usr/bin/env node
// Writes a brotli copy beside each static file that a page serves compressed to a client that takes brotli: the
// vendored files under web/static/vendor, and the feature and page scripts and stylesheets the chat page loads. The
// static file route (`precompressed()` in rust/crates/infra/compat/src/static_files.rs) serves the copy in place of the
// file for such a client. Run from the repo root after changing one of these files; the copies are committed with
// their originals. The unit test that reads every copy (`every_static_brotli_copy_decodes_to_its_file`) fails on a copy
// that an edit left behind.
//
//   node dev/static-brotli.mjs

import fs from 'node:fs';
import path from 'node:path';
import zlib from 'node:zlib';

const repoRoot = path.join(import.meta.dirname, '..');
const vendorRoot = path.join(repoRoot, 'web', 'static', 'vendor');
// The chat page's own static files: each one is fetched on every chat page load.
const CHAT_STATIC_FILES = [
  'web/features/cron/static/cron.js',
  'web/features/explain/static/explain.js',
  'web/features/usage/static/usage.css',
  'web/features/usage/static/ext_usage.js',
  'web/features/voice/static/voice-overlay.css',
  'web/features/voice/static/voice-backend-menu.js',
  'web/features/voice/static/voice-input.js',
  'web/features/voice/static/voice-transport.js',
  'web/features/voice/static/voice-overlay.js',
  'web/static/js/concurrency-badge.js',
  'web/static/js/concurrency-badge-chart.js',
];
// A copy worth carrying shrinks the file by at least five percent: already-compressed forms (fonts)
// gain nothing and their copies would only rot beside them.
const SHRINKS_BY = 0.95;

function writeCopy(file) {
  const original = fs.readFileSync(file);
  const compressed = zlib.brotliCompressSync(original);
  if (compressed.length > original.length * SHRINKS_BY) {
    console.log(`skip ${file}: brotli saves ${original.length - compressed.length}B of ${original.length}B`);
    return;
  }
  fs.writeFileSync(file + '.br', compressed);
  console.log(`wrote ${file}.br (${original.length}B -> ${compressed.length}B)`);
}

for (const entry of fs.readdirSync(vendorRoot, { withFileTypes: true, recursive: true })) {
  if (!entry.isFile() || entry.name.endsWith('.br')) continue;
  writeCopy(path.join(entry.parentpath ?? entry.parentPath ?? vendorRoot, entry.name));
}
for (const relative of CHAT_STATIC_FILES) {
  writeCopy(path.join(repoRoot, relative));
}
