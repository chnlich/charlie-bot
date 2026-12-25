// The repeat-visit regression of the page-load driver. It runs pageloads.mjs's main() in its order, cold, warm and
// repeat-visit, on the chat page of one serve trial, and fails when a class does not settle. A load whose page does not
// send a request that the capture names stops with the settle timeout, which names the request it waits for. The status
// request is matched by path, so a load whose status poll names other sessions than the capture's still settles.
//
// Where it runs: host-only, on the build host, through dev/remote-run/run.sh from the worktree, under a serve trial on
// the shared mock home 17. CI does not run it: it needs Chromium, a serve trial and the bench lock. The trial's
// environment and command, run in the synced tree on the build host:
//
//   PATH=<server binary directory>:$PATH IMPROVE_DIRECTION=<direction name> \
//     IMPROVE_KIT_REVISION=<kit commit> IMPROVE_MOCK_HOME=~/improve/mock-home/17 \
//     CHARLIEBOT_HOME=<home with config.yaml> CHARLIEBOT_TRIAL_PROBE_ANSWER=<probe option file> \
//     POOR_NETWORK_CHROME=<chromium binary> POOR_NETWORK_CHROME_TMPDIR=/tmp CHARLIEBOT_RELEASE_RUN_DIR=<evidence dir> \
//     dev/improve/trial-side.sh --serve --seed-home ~/improve/mock-home/17 \
//     <tree commit> <server binary> -- bash -c 'mock-home check "$IMPROVE_MOCK_HOME" "$CHARLIEBOT_SERVE_URL" && \
//     node --test dev/improve/page-load/repeat-visit.test.mjs'
//
// <kit commit> is the 40-hex commit id the rows carry. <tree commit> is the full sha of the synced tree's HEAD, and
// <server binary> is a charliebot-server built from that tree, with its <binary>.source-commit record beside it. The
// trial's side output (IMPROVE_SIDE_OUTPUT) keeps the capture, the netlog of each load and the Chrome log.
//
// The samples are one per class, not pageloads.mjs's counts: one cold load; one warm load after the five warm-up loads
// that main() takes; one repeat-visit load after one unmeasured load. The class order and the interval are main()'s.

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { main } from './pageloads.mjs';

const KIT_DIR = fileURLToPath(new URL('../../../', import.meta.url));
const CAPTURE = fileURLToPath(new URL('./capture-requests.mjs', import.meta.url));
// The chat page of the largest session of mock home 17, as perf-side.sh names it.
const CHAT_VIEW = '/?session=e91a5f74-1023-40cf-97a1-f40f876b9402';
const LABEL = 'repeat-visit';
const SAMPLES = { cold: 1, warmUp: 5, warm: 1, repeat: 1 };

function requiredEnv(name) {
  const value = process.env[name];
  if (value === undefined || value === '') throw new Error(`${name} must be set`);
  return value;
}

test('the chat page settles in the cold, warm and repeat-visit classes, in the main() order', async () => {
  const outDir = requiredEnv('IMPROVE_SIDE_OUTPUT');
  const capture = spawnSync(process.execPath, [
    CAPTURE, requiredEnv('CHARLIEBOT_SERVE_URL'), CHAT_VIEW, path.join(outDir, `requests-${LABEL}-chat.json`),
  ], {
    env: { ...process.env, IMPROVE_KIT_DIR: KIT_DIR, IMPROVE_BROWSER: requiredEnv('POOR_NETWORK_CHROME') },
    encoding: 'utf8',
  });
  assert.equal(capture.status, 0, `capture of ${CHAT_VIEW} failed: ${capture.stderr}`);

  const code = await main([LABEL, outDir], { pages: ['chat'], samples: SAMPLES });
  assert.equal(code, 0);

  const { pages } = JSON.parse(fs.readFileSync(path.join(outDir, `pageloads-${LABEL}.json`), 'utf8'));
  const chat = pages.chat;
  const paints = JSON.parse(fs.readFileSync(path.join(outDir, `newest-message-${LABEL}.json`), 'utf8'));
  const classes = [['cold', SAMPLES.cold], ['warm', SAMPLES.warm], ['repeat', SAMPLES.repeat]];
  for (const [kind, count] of classes) {
    const { reps } = chat[kind];
    assert.equal(paints[kind].samples.length, count);
    assert.ok(paints[kind].samples.every((ms) => Number.isFinite(ms) && ms > 0));
    assert.equal(reps.length, count, `the ${kind} class has ${reps.length} samples, not ${count}`);
    for (const rep of reps) {
      assert.ok(Number.isFinite(rep.interval_ms) && rep.interval_ms > 0, `the ${kind} interval is ${rep.interval_ms}`);
    }
  }
});
