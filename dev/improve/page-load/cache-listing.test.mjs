// Tests of cache-listing.mjs and sqlite-table.mjs. The HTTP cache is a SQLite database that each test writes with
// node:sqlite (SQLite itself), in the layout of the bench's Chrome 156: the `resources` and `meta` tables, the 20-byte
// marker in `index`, and a 512-byte page size with incremental auto-vacuum, so the rows span interior and overflow
// pages. The Cache Storage and script cache come from fixtures/cache-listing, which holds simple-cache files. Each
// failure case breaks one thing in its own scratch copy, so each check is the one that refuses the listing. No case may
// return an empty listing.
//   node --test dev/improve/page-load/cache-listing.test.mjs
// node:sqlite needs Node 22.13 or later; CI runs Node 24.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { listProfileCache, shellEntriesOf } from './cache-listing.mjs';
import { readSqliteTable } from './sqlite-table.mjs';

const FIXTURE = path.join(path.dirname(fileURLToPath(import.meta.url)), 'fixtures', 'cache-listing');
const HTTP_ROOT = path.join('Default', 'Cache', 'Cache_Data');
const DB = path.join(HTTP_ROOT, 'sqldb0');
const CACHE_STORAGE_ENTRY = path.join('Default', 'Service Worker', 'CacheStorage',
  '41bc18744d4627d75b8e47cf5154d57e74d6ff05', '96840a92-307c-4ef0-87b4-890f1e3aade5', 'b6a0c466fcc096f5_0');
const SCRIPT_ENTRY = path.join('Default', 'Service Worker', 'ScriptCache', '2cc80dabc69f58b6_0');
const MARKER = 'SQLCacheTruncate3Sql';
const PAGE_SIZE = 512;

// The live rows of the test database: 60 rows whose keys and heads vary in size, so the table spans interior pages,
// and one row whose record overflows its page into several overflow pages.
function sampleRows() {
  const rows = [];
  for (let i = 0; i < 60; i += 1) {
    rows.push({
      key: `1/0/_dk_http://127.0.0.1 http://127.0.0.1 http://127.0.0.1:8765/static/item-${i}.js`,
      bytes: 300 + i * 17,
      head: Buffer.alloc(40 + ((i * 7) % 90), 0x41),
    });
  }
  rows.push({ key: `1/0/_dk_https://a.example https://a.example https://a.example/${'x'.repeat(1500)}`, bytes: 9000,
    head: Buffer.alloc(1200, 0x42) });
  return rows;
}

// Writes the HTTP cache database. meta overrides the totals, so a test can make them disagree with the rows.
function writeHttpDatabase(file, rows, meta) {
  const db = new DatabaseSync(file);
  try {
    db.exec(`PRAGMA page_size = ${PAGE_SIZE}; PRAGMA auto_vacuum = INCREMENTAL;`);
    db.exec('CREATE TABLE resources(res_id INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,last_used INTEGER NOT NULL,'
      + 'hints INTEGER NOT NULL,body_end INTEGER NOT NULL,bytes_usage INTEGER NOT NULL,doomed INTEGER NOT NULL,'
      + 'check_sum INTEGER NOT NULL,cache_key_hash INTEGER NOT NULL,cache_key TEXT NOT NULL,head BLOB)');
    db.exec('CREATE TABLE meta(key LONGVARCHAR NOT NULL UNIQUE PRIMARY KEY, value LONGVARCHAR)');
    const insert = db.prepare('INSERT INTO resources (last_used, hints, body_end, bytes_usage, doomed, check_sum, '
      + 'cache_key_hash, cache_key, head) VALUES (?, 0, 0, ?, 0, 0, 0, ?, ?)');
    for (const row of rows) insert.run(13440191889796678n, row.bytes, row.key, row.head);
    const bytes = rows.reduce((sum, row) => sum + row.bytes, 0);
    const totals = [
      ['mmap_status', '-1'],
      ['version', meta.version ?? '8'],
      ['last_compatible_version', '8'],
      ['EntryCount', String(meta.entryCount ?? rows.length)],
      ['TotalSize', String(meta.totalSize ?? bytes)],
    ];
    const insertMeta = db.prepare('INSERT INTO meta (key, value) VALUES (?, ?)');
    for (const [key, value] of totals) insertMeta.run(key, value);
  } finally {
    db.close();
  }
}

// A profile in scratch: the fixture's Cache Storage and script cache, and an HTTP cache written by writeHttpDatabase.
function makeProfile(scratch, { rows = sampleRows(), meta = {} } = {}) {
  fs.cpSync(path.join(FIXTURE, 'Default', 'Service Worker'), path.join(scratch, 'Default', 'Service Worker'),
    { recursive: true });
  fs.mkdirSync(path.join(scratch, HTTP_ROOT), { recursive: true });
  fs.writeFileSync(path.join(scratch, HTTP_ROOT, 'index'), MARKER, 'latin1');
  writeHttpDatabase(path.join(scratch, DB), rows, meta);
  return scratch;
}

// Runs one case on a fresh profile, which the case may break. The profile is removed after the case.
function withProfile(options, run) {
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'cache-listing-'));
  try {
    return run(makeProfile(scratch, options));
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true });
  }
}

// Asserts that the listing throws, and that the message names the file and gives the reason.
function assertRefused(profile, file, reason) {
  assert.throws(() => listProfileCache(profile), (error) => error instanceof Error
    && error.message.startsWith(`cache listing failed: ${file}: `)
    && error.message.includes(reason));
}

test('the listing reads each HTTP cache row, then the Cache Storage and script cache entries of the fixture', () => {
  withProfile({}, (profile) => {
    const listing = listProfileCache(profile);
    const http = listing.entries.filter((entry) => entry.root === 'http-cache');
    const rows = sampleRows();
    assert.deepEqual(http.map((entry) => entry.key), rows.map((row) => row.key));
    assert.deepEqual(http.map((entry) => entry.bytes), rows.map((row) => row.bytes));
    assert.deepEqual([...new Set(http.map((entry) => entry.file))], [DB]);
    assert.equal(listing.entries.filter((entry) => entry.root === 'cache-storage').length, 1);
    assert.equal(listing.entries.filter((entry) => entry.root === 'script-cache').length, 1);
    assert.equal(listing.indexFiles, 3);
    assert.deepEqual(shellEntriesOf(listing).map((entry) => entry.key), ['http://127.0.0.1:8765/shell']);
  });
});

test('the SQLite reader returns the rows that the sqlite library returns, across interior and overflow pages', () => {
  withProfile({}, (profile) => {
    const file = path.join(profile, DB);
    assert.ok(fs.statSync(file).size / PAGE_SIZE > 20, 'the table should span more than 20 pages');
    const db = new DatabaseSync(file, { readOnly: true });
    const expected = db.prepare('SELECT cache_key, bytes_usage, doomed FROM resources ORDER BY res_id').all()
      .map((row) => ({
        cache_key: row.cache_key, bytes_usage: Number(row.bytes_usage), doomed: Number(row.doomed),
      }));
    db.close();
    const actual = readSqliteTable(file, 'resources', ['cache_key', 'bytes_usage', 'doomed']);
    assert.deepEqual(actual, expected);
  });
});

test('a database cut short of a whole page fails the listing, and the message names the database', () => {
  withProfile({}, (profile) => {
    const file = path.join(profile, DB);
    fs.truncateSync(file, fs.statSync(file).size - 100);
    assertRefused(profile, DB, 'is not a whole number of 512-byte pages');
  });
});

test('a database whose first bytes are not the SQLite magic fails the listing', () => {
  withProfile({}, (profile) => {
    const fd = fs.openSync(path.join(profile, DB), 'r+');
    fs.writeSync(fd, Buffer.from([0x00]), 0, 1, 0);
    fs.closeSync(fd);
    assertRefused(profile, DB, 'does not start with the SQLite 3 magic');
  });
});

test('a database with bytes in its hot journal fails the listing: the database is not at rest', () => {
  withProfile({}, (profile) => {
    fs.writeFileSync(path.join(profile, `${DB}-journal`), Buffer.alloc(512, 0x01));
    assertRefused(profile, DB, 'sqldb0-journal holds 512 bytes, so the database is not at rest');
  });
});

test('an empty journal beside a database does not fail the listing', () => {
  withProfile({}, (profile) => {
    fs.writeFileSync(path.join(profile, `${DB}-journal`), Buffer.alloc(0));
    assert.equal(listProfileCache(profile).entries.filter((entry) => entry.root === 'http-cache').length, 61);
  });
});

test('a journal with no database beside it fails the listing', () => {
  withProfile({}, (profile) => {
    const orphan = path.join(HTTP_ROOT, 'sqldb7-journal');
    fs.writeFileSync(path.join(profile, orphan), Buffer.alloc(0));
    assertRefused(profile, orphan, 'a journal or WAL with no database beside it');
  });
});

test('a database whose EntryCount disagrees with its rows fails the listing', () => {
  withProfile({ meta: { entryCount: 59 } }, (profile) => {
    assertRefused(profile, DB, 'EntryCount 59 disagrees with 61 rows');
  });
});

test('a database whose TotalSize disagrees with the rows fails the listing', () => {
  withProfile({ meta: { totalSize: 1 } }, (profile) => {
    assertRefused(profile, DB, 'TotalSize 1 disagrees with the rows');
  });
});

test('a database of another cache format version fails the listing', () => {
  withProfile({ meta: { version: '7' } }, (profile) => {
    assertRefused(profile, DB, 'SQLite cache format version 7, not 8');
  });
});

test('a text value that is not UTF-8 fails the listing', () => {
  withProfile({}, (profile) => {
    const file = path.join(profile, DB);
    const bytes = fs.readFileSync(file);
    const at = bytes.indexOf('item-5.js');
    assert.ok(at > 0, 'the key should be in the file');
    bytes[at] = 0xff;
    fs.writeFileSync(file, bytes);
    assertRefused(profile, DB, 'a text value is not UTF-8');
  });
});

test('a database whose text encoding is not UTF-8 fails the listing', () => {
  withProfile({}, (profile) => {
    const file = path.join(profile, DB);
    const fd = fs.openSync(file, 'r+');
    fs.writeSync(fd, Buffer.from([0, 0, 0, 2]), 0, 4, 56);
    fs.closeSync(fd);
    assertRefused(profile, DB, 'text encoding 2 is not UTF-8');
  });
});

test('a database that cannot be opened fails the listing and is not read as an empty cache', {
  skip: process.getuid?.() === 0 ? 'root reads a file whatever its mode' : false,
}, () => {
  withProfile({}, (profile) => {
    const file = path.join(profile, DB);
    fs.chmodSync(file, 0o000);
    try {
      assertRefused(profile, DB, 'cannot read the file');
    } finally {
      fs.chmodSync(file, 0o644);
    }
  });
});

test('an HTTP cache whose marker is not the SQLite marker fails the listing', () => {
  withProfile({}, (profile) => {
    fs.writeFileSync(path.join(profile, HTTP_ROOT, 'index'), 'SQLCacheTruncate3Sq', 'latin1');
    assertRefused(profile, path.join(HTTP_ROOT, 'index'), 'the marker is not the SQLite HTTP cache marker');
  });
});

test('an HTTP cache holding a file of another layout fails the listing', () => {
  withProfile({}, (profile) => {
    fs.writeFileSync(path.join(profile, HTTP_ROOT, '155ec6bad76442e4_0'), 'entry');
    assertRefused(profile, path.join(HTTP_ROOT, '155ec6bad76442e4_0'), 'not a file of the SQLite cache layout');
  });
});

test('an HTTP cache with no database fails the listing, and is not read as an empty cache', () => {
  withProfile({}, (profile) => {
    fs.rmSync(path.join(profile, DB));
    assertRefused(profile, HTTP_ROOT, 'no sqldb database in the SQLite cache root');
  });
});

test('a profile whose HTTP cache root is missing fails the listing, and is not read as an empty cache', () => {
  withProfile({}, (profile) => {
    fs.rmSync(path.join(profile, 'Default', 'Cache'), { recursive: true });
    assertRefused(profile, HTTP_ROOT, 'the cache root is missing from the profile');
  });
});

test('a simple-cache entry whose initial magic is wrong fails the listing, and the message names the file', () => {
  withProfile({}, (profile) => {
    const fd = fs.openSync(path.join(profile, CACHE_STORAGE_ENTRY), 'r+');
    fs.writeSync(fd, Buffer.from([0x00]), 0, 1, 0);
    fs.closeSync(fd);
    assertRefused(profile, CACHE_STORAGE_ENTRY, 'initial magic');
  });
});

test('a simple-cache entry that cannot be opened fails the listing and is not read as an empty cache', {
  skip: process.getuid?.() === 0 ? 'root reads a file whatever its mode' : false,
}, () => {
  withProfile({}, (profile) => {
    const file = path.join(profile, SCRIPT_ENTRY);
    fs.chmodSync(file, 0o000);
    try {
      assertRefused(profile, SCRIPT_ENTRY, 'cannot open the file');
    } finally {
      fs.chmodSync(file, 0o644);
    }
  });
});

test('a simple-cache entry shorter than its header fails the listing', () => {
  withProfile({}, (profile) => {
    fs.truncateSync(path.join(profile, CACHE_STORAGE_ENTRY), 10);
    assertRefused(profile, CACHE_STORAGE_ENTRY, '10 bytes, fewer than the 24-byte header');
  });
});

test('a simple-cache entry of another format version fails the listing', () => {
  withProfile({}, (profile) => {
    const fd = fs.openSync(path.join(profile, CACHE_STORAGE_ENTRY), 'r+');
    fs.writeSync(fd, Buffer.from([4, 0, 0, 0]), 0, 4, 8);
    fs.closeSync(fd);
    assertRefused(profile, CACHE_STORAGE_ENTRY, 'format version 4, not 5');
  });
});

test('a profile whose simple-cache root is missing fails the listing, and is not read as an empty cache', () => {
  withProfile({}, (profile) => {
    fs.rmSync(path.join(profile, 'Default', 'Service Worker', 'ScriptCache'), { recursive: true });
    assertRefused(profile, path.join('Default', 'Service Worker', 'ScriptCache'),
      'the cache root is missing from the profile');
  });
});
