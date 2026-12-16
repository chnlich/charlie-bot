// Reads the rows of one table from a SQLite 3 database file that is at rest. The round's Node (v20 on host3) has no
// node:sqlite, so the cache listing reads the bench Chrome's SQLite HTTP cache through this module.
//
// The reader follows only the child pointers of the table's b-tree, from the root page that sqlite_schema names. It
// never reads a pointer-map page or a free page, so an incremental auto-vacuum database reads like any other.
//
// readSqliteTable(file, table, columns) returns the rows in rowid order, one object per row with the requested columns:
// text as a string, an integer as a number, NULL as null. It throws SqliteReadError, with the reason only, on a layout
// it does not read: a -journal or -wal file beside the database that holds bytes, a WAL database, a file that is not a
// whole number of pages, a page outside the file, a page that is not a table b-tree page, a page reached twice, a
// record or overflow chain that runs past its end, a serial type SQLite reserves, text that is not UTF-8, a column that
// the schema or the record lacks, and an integer outside the safe range.
import fs from 'node:fs';
import path from 'node:path';

export class SqliteReadError extends Error {}

const MAGIC = Buffer.from('SQLite format 3\0', 'latin1');
const LEAF_TABLE = 0x0d;
const INTERIOR_TABLE = 0x05;
const UTF8_ENCODING = 1;
const MAX_DEPTH = 32;
// The byte counts of the integer serial types 1 to 6; type 7 is an 8-byte real.
const INTEGER_BYTES = [0, 1, 2, 3, 4, 6, 8];
const UTF8 = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true });

function fail(reason) {
  throw new SqliteReadError(reason);
}

// Opens a database file whose bytes are final: refuses a hot journal or WAL beside it, and a file this reader does not
// read. Returns the file's bytes with its page geometry.
function openAtRest(file) {
  for (const sidecar of [`${file}-journal`, `${file}-wal`]) {
    let size;
    try {
      size = fs.statSync(sidecar).size;
    } catch (error) {
      if (error.code === 'ENOENT') continue;
      fail(`cannot stat ${path.basename(sidecar)}: ${error.message}`);
    }
    if (size > 0) fail(`${path.basename(sidecar)} holds ${size} bytes, so the database is not at rest`);
  }
  let buf;
  try {
    buf = fs.readFileSync(file);
  } catch (error) {
    fail(`cannot read the file: ${error.message}`);
  }
  if (buf.length < 100) fail(`${buf.length} bytes, fewer than the 100-byte header`);
  if (!buf.subarray(0, 16).equals(MAGIC)) fail('the file does not start with the SQLite 3 magic');
  const pageSize = buf.readUInt16BE(16) === 1 ? 65536 : buf.readUInt16BE(16);
  if (pageSize < 512 || (pageSize & (pageSize - 1)) !== 0) {
    fail(`page size ${pageSize} is not a power of two from 512 to 65536`);
  }
  if (buf[18] !== 1 || buf[19] !== 1) fail('the database is in WAL mode, which this reader does not read');
  const usable = pageSize - buf[20];
  if (usable < 480) fail(`usable page size ${usable} is under 480 bytes`);
  if (buf[21] !== 64 || buf[22] !== 32 || buf[23] !== 32) fail('the payload fractions are not 64, 32 and 32');
  if (buf.length % pageSize !== 0) fail(`${buf.length} bytes is not a whole number of ${pageSize}-byte pages`);
  const encoding = buf.readUInt32BE(56);
  if (encoding !== UTF8_ENCODING) fail(`text encoding ${encoding} is not UTF-8`);
  return { buf, pageSize, usable, pageCount: buf.length / pageSize };
}

function pageStart(image, pageNo) {
  if (pageNo < 1 || pageNo > image.pageCount) fail(`page ${pageNo} is outside the file's ${image.pageCount} pages`);
  return (pageNo - 1) * image.pageSize;
}

// A varint at pos that must end before limit: up to nine bytes, seven bits each, and the ninth byte takes all eight.
function varintAt(buf, pos, limit) {
  let value = 0n;
  for (let i = 0; ; i += 1) {
    if (pos + i >= limit) fail('a varint runs past the end of its page or record');
    const byte = buf[pos + i];
    if (i === 8) return { value: (value << 8n) | BigInt(byte), next: pos + 9 };
    value = (value << 7n) | BigInt(byte & 0x7f);
    if ((byte & 0x80) === 0) return { value, next: pos + i + 1 };
  }
}

function countOf(value, limit, what) {
  if (value > BigInt(limit)) fail(`${what} ${value} is past the ${limit} bytes it lies in`);
  return Number(value);
}

// The bytes of a table leaf record that stay on its page, for a record of total bytes (SQLite's rule for table leaves).
function localPayloadSize(total, usable) {
  const maxLocal = usable - 35;
  if (total <= maxLocal) return total;
  const minLocal = Math.floor(((usable - 12) * 32) / 255) - 23;
  const local = minLocal + ((total - minLocal) % (usable - 4));
  return local <= maxLocal ? local : minLocal;
}

// The bytes of a record that continue on its overflow pages, joined in chain order.
function overflowOf(image, first, remaining) {
  const parts = [];
  let next = first;
  let left = remaining;
  for (let hops = 0; left > 0; hops += 1) {
    if (next === 0) fail('an overflow chain ends before its record does');
    if (hops >= image.pageCount) fail('an overflow chain loops');
    const start = pageStart(image, next);
    const take = Math.min(left, image.usable - 4);
    parts.push(image.buf.subarray(start + 4, start + 4 + take));
    next = image.buf.readUInt32BE(start);
    left -= take;
  }
  return Buffer.concat(parts);
}

// Calls onRecord with the payload of each record under rootPage, in rowid order.
function scanTree(image, rootPage, onRecord) {
  const { buf, pageSize, usable } = image;
  const reached = new Set();
  const visit = (pageNo, depth) => {
    if (depth > MAX_DEPTH) fail(`the b-tree is deeper than ${MAX_DEPTH} pages`);
    if (reached.has(pageNo)) fail(`page ${pageNo} is reached twice`);
    reached.add(pageNo);
    const start = pageStart(image, pageNo);
    const end = start + pageSize;
    const header = start + (pageNo === 1 ? 100 : 0);
    const type = buf[header];
    if (type !== LEAF_TABLE && type !== INTERIOR_TABLE) fail(`page ${pageNo} is type ${type}, not a table b-tree page`);
    const cells = buf.readUInt16BE(header + 3);
    const pointers = header + (type === LEAF_TABLE ? 8 : 12);
    if (pointers + 2 * cells > end) fail(`page ${pageNo} has ${cells} cells that do not fit in the page`);
    const cellAt = (i) => {
      const at = start + buf.readUInt16BE(pointers + 2 * i);
      if (at < pointers + 2 * cells || at >= end) fail(`page ${pageNo} has a cell outside its content area`);
      return at;
    };
    if (type === INTERIOR_TABLE) {
      for (let i = 0; i < cells; i += 1) {
        const at = cellAt(i);
        if (at + 4 > end) fail(`page ${pageNo} has a cell past its end`);
        visit(buf.readUInt32BE(at), depth + 1);
      }
      visit(buf.readUInt32BE(header + 8), depth + 1);
      return;
    }
    for (let i = 0; i < cells; i += 1) {
      const size = varintAt(buf, cellAt(i), end);
      const rowid = varintAt(buf, size.next, end);
      const total = countOf(size.value, buf.length, 'a record size');
      const local = localPayloadSize(total, usable);
      const pos = rowid.next;
      if (pos + local > end) fail(`page ${pageNo} has a record past its end`);
      let payload = buf.subarray(pos, pos + local);
      if (total > local) {
        if (pos + local + 4 > end) fail(`page ${pageNo} has an overflow pointer past its end`);
        payload = Buffer.concat([payload, overflowOf(image, buf.readUInt32BE(pos + local), total - local)]);
      }
      onRecord(payload);
    }
  };
  visit(rootPage, 0);
}

function need(payload, at, size) {
  if (at + size > payload.length) fail('a record value runs past its record');
}

function integerAt(payload, at, size) {
  need(payload, at, size);
  let value = 0n;
  for (let i = 0; i < size; i += 1) value = (value << 8n) | BigInt(payload[at + i]);
  const sign = 1n << BigInt(8 * size - 1);
  return { value: value >= sign ? value - (sign << 1n) : value, size };
}

function textOf(bytes) {
  try {
    return UTF8.decode(bytes);
  } catch (error) {
    fail(`a text value is not UTF-8: ${error.message}`);
  }
}

// The value at byte offset at of one record, for its serial type: { value, size }.
function valueOf(payload, at, serial) {
  if (serial === 0n) return { value: null, size: 0 };
  if (serial === 8n) return { value: 0n, size: 0 };
  if (serial === 9n) return { value: 1n, size: 0 };
  if (serial === 10n || serial === 11n) fail(`record serial type ${serial} is reserved`);
  if (serial >= 1n && serial <= 6n) return integerAt(payload, at, INTEGER_BYTES[Number(serial)]);
  if (serial === 7n) {
    need(payload, at, 8);
    return { value: payload.readDoubleBE(at), size: 8 };
  }
  if (serial > 12n + 2n * BigInt(payload.length)) fail('a record value runs past its record');
  const size = Number((serial - 12n) / 2n);
  need(payload, at, size);
  const bytes = payload.subarray(at, at + size);
  return { value: serial % 2n === 0n ? bytes : textOf(bytes), size };
}

// The values of one record in column order: a BigInt for an integer, a number for a real, a string for text, a Buffer
// for a blob, and null for NULL.
function decodeRecord(payload) {
  const first = varintAt(payload, 0, payload.length);
  const headerSize = countOf(first.value, payload.length, 'a record header size');
  const serials = [];
  let pos = first.next;
  while (pos < headerSize) {
    const serial = varintAt(payload, pos, headerSize);
    serials.push(serial.value);
    pos = serial.next;
  }
  if (pos !== headerSize) fail('a record header does not end on a varint boundary');
  let at = headerSize;
  return serials.map((serial) => {
    const value = valueOf(payload, at, serial);
    at += value.size;
    return value.value;
  });
}

// The column names of a CREATE TABLE statement, in order. A table constraint is not a column and is skipped.
function columnNamesOf(sql, table) {
  if (typeof sql !== 'string') fail(`the schema of ${table} has no CREATE TABLE text`);
  const open = sql.indexOf('(');
  const close = sql.lastIndexOf(')');
  if (open < 0 || close < open) fail(`the schema of ${table} has no column list`);
  const parts = [];
  let depth = 0;
  let current = '';
  for (const ch of sql.slice(open + 1, close)) {
    if (ch === '(') depth += 1;
    if (ch === ')') depth -= 1;
    if (ch === ',' && depth === 0) {
      parts.push(current);
      current = '';
    } else {
      current += ch;
    }
  }
  parts.push(current);
  const names = [];
  for (const part of parts) {
    const word = /^\s*("[^"]*"|`[^`]*`|\[[^\]]*\]|'[^']*'|\S+)/.exec(part);
    if (word === null) fail(`the schema of ${table} has an empty column definition`);
    if (/^(CONSTRAINT|PRIMARY|UNIQUE|CHECK|FOREIGN)$/i.test(word[1])) continue;
    names.push(word[1].replace(/^["`'[]|["`'\]]$/g, ''));
  }
  return names;
}

// The root page and column names of a table, from sqlite_schema (which lives on page 1).
function schemaEntryOf(image, table) {
  const found = [];
  scanTree(image, 1, (payload) => {
    const [type, name, , rootPage, sql] = decodeRecord(payload);
    if (type === 'table' && name === table) found.push({ rootPage, sql });
  });
  if (found.length !== 1) fail(`${found.length} tables named ${table} in sqlite_schema, not 1`);
  const root = Number(found[0].rootPage);
  if (!Number.isInteger(root) || root < 1) fail(`the root page of ${table} is ${found[0].rootPage}`);
  return { rootPage: root, columns: columnNamesOf(found[0].sql, table) };
}

function plainValue(column, value) {
  if (value === null || typeof value === 'string') return value;
  if (typeof value === 'bigint') {
    const limit = BigInt(Number.MAX_SAFE_INTEGER);
    if (value > limit || value < -limit) fail(`column ${column} holds ${value}, outside the safe integer range`);
    return Number(value);
  }
  fail(`column ${column} holds a ${Buffer.isBuffer(value) ? 'blob' : 'real'}, not an integer or text`);
}

// The rows of table in database file, in rowid order, each with the requested columns.
export function readSqliteTable(file, table, columns) {
  const image = openAtRest(file);
  const schema = schemaEntryOf(image, table);
  const positions = columns.map((column) => {
    const at = schema.columns.indexOf(column);
    if (at < 0) fail(`table ${table} has no column ${column}`);
    return at;
  });
  const rows = [];
  scanTree(image, schema.rootPage, (payload) => {
    const values = decodeRecord(payload);
    const row = {};
    columns.forEach((column, i) => {
      if (positions[i] >= values.length) {
        fail(`a record of ${table} has ${values.length} fields, and column ${column} is field ${positions[i]}`);
      }
      row[column] = plainValue(column, values[positions[i]]);
    });
    rows.push(row);
  });
  return rows;
}
