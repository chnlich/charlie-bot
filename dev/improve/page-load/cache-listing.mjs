// Lists the cache entries of one browser profile: the HTTP cache, the Cache Storage of the service worker, and its
// script cache. The bench's Chrome (156.0.8078.4) keeps the HTTP cache in SQLite: `index` holds the 20-byte marker
// "SQLCacheTruncate3Sql", and each `sqldb<N>` database has a `resources` table with one row per entry and a `meta`
// table with the totals (sqlite-table.mjs reads both). Cache Storage and the script cache are simple-cache directories.
// A simple-cache entry file starts with a 24-byte header: the initial magic 0xfcfb6d1ba7725c30 (little-endian),
// the format version (5 in this build), the key length, the key hash and a zero pad. The key follows the header: the
// request URL that the entry answers. Each simple-cache directory also holds an `index` file with the same magic and
// its own format version (9 in this build).
//
// The listing of a profile is { entries: [{ root, file, key, bytes }], indexFiles }, with each file relative to the
// profile. An HTTP cache entry is a live row (doomed = 0): its file is the database, its key is cache_key and its bytes
// are bytes_usage. A simple-cache entry's bytes are its file size.
//
// listProfileCache(profileDir) throws on any file it cannot read or parse, on a cache root that is missing, and on a
// database whose meta totals disagree with its rows. It names the file and the reason. It never returns an empty
// listing for a failed read, so a caller that takes the listing as an empty cache has a real empty cache.
import fs from 'node:fs';
import path from 'node:path';

import { SqliteReadError, readSqliteTable } from './sqlite-table.mjs';

const SIMPLE_CACHE_MAGIC = Buffer.from('305c72a71b6dfbfc', 'hex');
const ENTRY_VERSION = 5;
const INDEX_VERSION = 9;
const HEADER_BYTES = 24;
const ENTRY_NAME = /^[0-9a-f]{16}_\d+$/;
const INDEX_NAME = 'index';
const PRINTABLE_KEY = /^[\x20-\x7e]+$/;
const SQL_MARKER = Buffer.from('SQLCacheTruncate3Sql', 'latin1');
const SQL_DATABASE = /^sqldb\d+$/;
// A database's rollback journal and write-ahead log. readSqliteTable refuses one that holds bytes.
const SQL_COMPANION = /^sqldb\d+-(journal|wal)$/;
const SQL_FORMAT_VERSION = '8';

// The roots of a profile. A missing root fails the listing.
export const CACHE_ROOTS = Object.freeze([
  { name: 'http-cache', dir: ['Default', 'Cache', 'Cache_Data'], format: 'sqlite' },
  { name: 'cache-storage', dir: ['Default', 'Service Worker', 'CacheStorage'], format: 'simple' },
  { name: 'script-cache', dir: ['Default', 'Service Worker', 'ScriptCache'], format: 'simple' },
]);

function fail(file, reason) {
  throw new Error(`cache listing failed: ${file}: ${reason}`);
}

function direntsOf(rootDir, relativeRoot) {
  try {
    return fs.readdirSync(rootDir, { withFileTypes: true });
  } catch (error) {
    fail(relativeRoot, `cannot read the directory: ${error.message}`);
  }
}

function readFileOrFail(file, relative) {
  try {
    return fs.readFileSync(file);
  } catch (error) {
    fail(relative, `cannot read the file: ${error.message}`);
  }
}

// Reads a simple-cache file's header and, for an entry, its key. Throws with the file's name on a read or parse
// failure.
function headerOf(file, relative, isEntry) {
  const expectedVersion = isEntry ? ENTRY_VERSION : INDEX_VERSION;
  let fd;
  try {
    fd = fs.openSync(file, 'r');
  } catch (error) {
    fail(relative, `cannot open the file: ${error.message}`);
  }
  try {
    const size = fs.fstatSync(fd).size;
    const head = Buffer.alloc(HEADER_BYTES);
    const read = fs.readSync(fd, head, 0, HEADER_BYTES, 0);
    if (read < HEADER_BYTES) fail(relative, `${read} bytes, fewer than the ${HEADER_BYTES}-byte header`);
    if (!head.subarray(0, 8).equals(SIMPLE_CACHE_MAGIC)) {
      fail(relative, 'the initial magic is not a simple-cache magic');
    }
    const version = head.readUInt32LE(8);
    if (version !== expectedVersion) fail(relative, `format version ${version}, not ${expectedVersion}`);
    if (!isEntry) return { size, key: null };
    const keyLength = head.readUInt32LE(12);
    if (keyLength === 0 || HEADER_BYTES + keyLength > size) {
      fail(relative, `key length ${keyLength} does not fit in ${size} bytes`);
    }
    const keyBytes = Buffer.alloc(keyLength);
    fs.readSync(fd, keyBytes, 0, keyLength, HEADER_BYTES);
    const key = keyBytes.toString('latin1');
    if (!PRINTABLE_KEY.test(key)) fail(relative, 'the key holds bytes that are not printable ASCII');
    return { size, key };
  } finally {
    fs.closeSync(fd);
  }
}

// Walks a simple-cache root. Every entry file and every `index` file is read. Other names in a cache directory are not
// cache files in this layout, so the walk skips them.
function walk(rootDir, relativeRoot, rootName, found) {
  for (const dirent of direntsOf(rootDir, relativeRoot)) {
    const file = path.join(rootDir, dirent.name);
    const relative = path.join(relativeRoot, dirent.name);
    if (dirent.isDirectory()) {
      walk(file, relative, rootName, found);
    } else if (ENTRY_NAME.test(dirent.name)) {
      const { size, key } = headerOf(file, relative, true);
      found.entries.push({ root: rootName, file: relative, key, bytes: size });
    } else if (dirent.name === INDEX_NAME) {
      headerOf(file, relative, false);
      found.indexFiles += 1;
    }
  }
}

// Lists one SQLite database: its meta totals must match its rows, and its live rows are the entries.
function listDatabase(file, relative, rootName, found) {
  try {
    const meta = Object.fromEntries(readSqliteTable(file, 'meta', ['key', 'value']).map((row) => [row.key, row.value]));
    if (String(meta.version) !== SQL_FORMAT_VERSION) {
      fail(relative, `SQLite cache format version ${meta.version}, not ${SQL_FORMAT_VERSION}`);
    }
    const rows = readSqliteTable(file, 'resources', ['cache_key', 'bytes_usage', 'doomed']);
    const bytes = rows.reduce((sum, row) => sum + row.bytes_usage, 0);
    if (String(meta.EntryCount) !== String(rows.length)) {
      fail(relative, `EntryCount ${meta.EntryCount} disagrees with ${rows.length} rows`);
    }
    if (String(meta.TotalSize) !== String(bytes)) {
      fail(relative, `TotalSize ${meta.TotalSize} disagrees with the rows' bytes_usage sum ${bytes}`);
    }
    for (const row of rows) {
      if (row.doomed !== 0 && row.doomed !== 1) fail(relative, `doomed flag ${row.doomed}, not 0 or 1`);
      if (row.doomed === 0) {
        found.entries.push({ root: rootName, file: relative, key: row.cache_key, bytes: row.bytes_usage });
      }
    }
  } catch (error) {
    if (error instanceof SqliteReadError) fail(relative, error.message);
    throw error;
  }
}

// Lists the SQLite HTTP cache root: its marker, then each database in it. A journal or WAL is checked by the reader of
// its database, and a journal with no database beside it fails. A root with no database fails.
function listSqlCache(rootDir, relativeRoot, rootName, found) {
  const marker = path.join(relativeRoot, INDEX_NAME);
  if (!readFileOrFail(path.join(rootDir, INDEX_NAME), marker).equals(SQL_MARKER)) {
    fail(marker, 'the marker is not the SQLite HTTP cache marker of this build');
  }
  found.indexFiles += 1;
  const databases = [];
  const companions = [];
  for (const dirent of direntsOf(rootDir, relativeRoot)) {
    if (dirent.name === INDEX_NAME) continue;
    if (dirent.isFile() && SQL_DATABASE.test(dirent.name)) {
      databases.push(dirent.name);
    } else if (dirent.isFile() && SQL_COMPANION.test(dirent.name)) {
      companions.push(dirent.name);
    } else {
      fail(path.join(relativeRoot, dirent.name), 'not a file of the SQLite cache layout');
    }
  }
  if (databases.length === 0) fail(relativeRoot, 'no sqldb database in the SQLite cache root');
  for (const name of companions) {
    if (!databases.includes(name.replace(/-(journal|wal)$/, ''))) {
      fail(path.join(relativeRoot, name), 'a journal or WAL with no database beside it');
    }
  }
  for (const name of databases) {
    listDatabase(path.join(rootDir, name), path.join(relativeRoot, name), rootName, found);
  }
}

// The listing of a profile: { entries: [{ root, file, key, bytes }], indexFiles }. Throws when any root is missing or
// any cache file fails its check.
export function listProfileCache(profileDir) {
  const found = { entries: [], indexFiles: 0 };
  for (const root of CACHE_ROOTS) {
    const rootDir = path.join(profileDir, ...root.dir);
    const relativeRoot = path.join(...root.dir);
    if (!fs.existsSync(rootDir)) fail(relativeRoot, 'the cache root is missing from the profile');
    if (root.format === 'sqlite') {
      listSqlCache(rootDir, relativeRoot, root.name, found);
    } else {
      walk(rootDir, relativeRoot, root.name, found);
    }
  }
  return found;
}

// The Cache Storage entries whose key is an origin's shell: the service worker's shell, which the repeat visit answers.
export function shellEntriesOf(listing) {
  return listing.entries.filter((entry) => entry.root === 'cache-storage' && entry.key.endsWith('/shell'));
}
