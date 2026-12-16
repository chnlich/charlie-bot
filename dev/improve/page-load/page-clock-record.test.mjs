// Tests of the page-clock record (page-clock-record.mjs): the record of a load is on disk before the load's check runs,
// so a refused check leaves the values of the load, and a trace without the record fails before anything is written.
//   node --test dev/improve/page-load/page-clock-record.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import { keepPageClockThenCheck, pageClockFileOf } from './page-clock-record.mjs';

const RECORD = {
  timed_out: false,
  block_count: 1,
  blocks: [{ insert_ms: 120.5, token_ms: 260.25, delta_ms: 139.75 }],
  first_paint_ms: 110.125,
  dcl_ms: 300.5,
  first_paint_to_highlight_ms: 150.125,
  error: null,
};

function outDirOf(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'page-clock-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  return dir;
}

test('the record of a load is written before its check runs, so a refused check keeps the values', (t) => {
  const outDir = outDirOf(t);
  const netlogFile = path.join(outDir, 'netlog-chat-cold-0.json');
  const refused = new Error('the blocks are not shown');
  let writtenWhenChecked = null;
  assert.throws(() => keepPageClockThenCheck({
    outDir, netlogFile, navigation: 0, trace: { code_block_transient: RECORD },
    check: () => {
      writtenWhenChecked = JSON.parse(fs.readFileSync(pageClockFileOf(outDir, netlogFile, 0), 'utf8'));
      throw refused;
    },
  }), refused);
  assert.deepEqual(writtenWhenChecked, RECORD);
  assert.deepEqual(JSON.parse(fs.readFileSync(pageClockFileOf(outDir, netlogFile, 0), 'utf8')), RECORD);
});

test('each navigation of a session has its own record file, named by the netlog file and the navigation', (t) => {
  const outDir = outDirOf(t);
  const netlogFile = path.join(outDir, 'netlog-chat-warm-0.json');
  keepPageClockThenCheck({
    outDir, netlogFile, navigation: 3, trace: { code_block_transient: RECORD }, check: () => {},
  });
  assert.equal(path.basename(pageClockFileOf(outDir, netlogFile, 3)), 'page-clock-netlog-chat-warm-0-nav3.json');
  assert.ok(fs.existsSync(pageClockFileOf(outDir, netlogFile, 3)));
  assert.equal(fs.existsSync(pageClockFileOf(outDir, netlogFile, 0)), false);
});

test('a trace without the code-block record fails before any file is written', (t) => {
  const outDir = outDirOf(t);
  const netlogFile = path.join(outDir, 'netlog-chat-cold-0.json');
  let checked = false;
  assert.throws(() => keepPageClockThenCheck({
    outDir, netlogFile, navigation: 0, trace: {}, check: () => { checked = true; },
  }), /has no page clock/);
  assert.equal(checked, false);
  assert.deepEqual(fs.readdirSync(outDir), []);
});
