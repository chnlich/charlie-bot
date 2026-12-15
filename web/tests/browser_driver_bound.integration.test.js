// ---------------------------------------------------------------------------
// The browser driver's bound on a call that never answers. A test file whose test browser never answers must end within
// RUN_LIMIT_MS, with a failure that names the call, and its process must exit. Two cases:
//   - the launch call never answers: fixtures/browser_stall_probe.js, with the browser
//     fixtures/never_answers_browser.sh;
//   - the launch answers and a page load never does: fixtures/browser_navigate_stall_probe.js, with the browser
//     fixtures/answers_launch_browser.sh.
// The first is red on a base whose failed launch leaves its browser running. The second is not a failing case: the base
// already ends a page load by name at its bound, and fails the second case only for the evidence the driver adds to
// that failure. It guards the page-load bound and its evidence.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const {spawn} = require('node:child_process');

const FIXTURES = path.join(__dirname, 'fixtures');
const LAUNCH_PROBE = path.join(FIXTURES, 'browser_stall_probe.js');
const LAUNCH_STUB = path.join(FIXTURES, 'never_answers_browser.sh');
const NAVIGATE_PROBE = path.join(FIXTURES, 'browser_navigate_stall_probe.js');
const NAVIGATE_STUB = path.join(FIXTURES, 'answers_launch_browser.sh');
// The time the probe's run has to end in, with its failure printed.
const RUN_LIMIT_MS = 60000;

// Runs the probe under node --test in a process group of its own, so a run that does not end is killed with its
// children at RUN_LIMIT_MS. Resolves with the exit code, the output and whether the limit ended the run.
function runProbe(probe, env) {
  // node --test marks its children with NODE_TEST_CONTEXT, and a nested run under that mark skips its files.
  const childEnv = {...env};
  delete childEnv.NODE_TEST_CONTEXT;
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, ['--test', '--test-reporter=spec', probe],
      {detached: true, env: childEnv, stdio: ['ignore', 'pipe', 'pipe']});
    let output = '';
    let timedOut = false;
    child.stdout.on('data', (chunk) => { output += chunk; });
    child.stderr.on('data', (chunk) => { output += chunk; });
    const limit = setTimeout(() => {
      timedOut = true;
      process.kill(-child.pid, 'SIGKILL');
    }, RUN_LIMIT_MS);
    child.on('error', reject);
    child.on('close', (code) => {
      clearTimeout(limit);
      resolve({code, output, timedOut});
    });
  });
}

// Kills the stub browser that the probe's run left behind, when it started. A run that ended cleanly has none left.
function killStub(pidFile) {
  if (!fs.existsSync(pidFile)) return;
  try {
    process.kill(Number(fs.readFileSync(pidFile, 'utf8')), 'SIGKILL');
  } catch (err) {
    if (err.code !== 'ESRCH') throw err;
  }
}

// Runs a probe against a stub browser, and kills the stub the run left behind.
async function runStalledProbe(probe, stub) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'browser-stall-'));
  const pidFile = path.join(dir, 'stub.pid');
  try {
    return await runProbe(probe, {...process.env, CHARLIEBOT_TEST_CHROME_BIN: stub, STALL_PID_FILE: pidFile});
  } finally {
    killStub(pidFile);
    fs.rmSync(dir, {recursive: true, force: true});
  }
}

// Asserts that the run ended within RUN_LIMIT_MS and failed, and that its output names the call that never answered,
// carries the stub's stderr line, and lists the one pending call.
function assertNamedFailure(run, call, stderrLine) {
  assert.equal(run.timedOut, false,
    `the probe's run did not end within ${RUN_LIMIT_MS} ms; its output:\n${run.output}`);
  assert.notEqual(run.code, 0, `the probe's test should fail; its output:\n${run.output}`);
  assert.ok(run.output.includes(`${call} did not answer within 15000 ms`),
    `the failure should name ${call}; its output:\n${run.output}`);
  assert.ok(run.output.includes(stderrLine),
    `the failure should carry the browser stderr tail; its output:\n${run.output}`);
  assert.ok(run.output.includes('Calls the browser has not answered (1):'),
    `the failure should list the pending call; its output:\n${run.output}`);
}

test('a browser that never answers its launch call ends its test file within 60 s, and the failure names the call',
  async () => {
    const run = await runStalledProbe(LAUNCH_PROBE, LAUNCH_STUB);
    assertNamedFailure(run, 'Browser.getVersion', 'never-answers browser: started, no DevTools reply');
  });

test('a page load that never answers ends its test file within 60 s, and the failure names the call',
  async () => {
    const run = await runStalledProbe(NAVIGATE_PROBE, NAVIGATE_STUB);
    assertNamedFailure(run, 'Page.navigate (http://127.0.0.1/)',
      'launch-only browser: started, answers Browser.getVersion');
  });
