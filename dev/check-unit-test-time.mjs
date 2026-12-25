#!/usr/bin/env node
// Reads the parallel JUnit report and reruns each test above the parallel limit alone. If its first alone time is over
// its limit, the check runs it alone twice more and judges by the shortest time. The check passes only on a report
// that backs a verdict: a complete one with at least one testcase, and not written before the run it names. A
// missing, empty, cut-off or stale report fails the check and names its path (see readTestcases).
//
// One slow machine can push an untouched test over the alone limit, so CI measures such a test on a second machine.
// With --handoff the check does not fail an untouched test that is only slow: it writes it to the handoff file. A
// second job then runs the check with --recheck on that file, and fails a test that is over the limit there too. A
// touched test over its limit and a test that fails alone fail the first check at once.
//
//   dev/check-unit-test-time.mjs --runner rust|node --junit <path> [--parallel-limit <seconds>]
//       [--alone-limit <seconds>] [--touched-base <sha>] [--handoff <path>] [--workspace-dir <dir>]
//   dev/check-unit-test-time.mjs --runner rust|node --recheck <path> [--alone-limit <seconds>] [--workspace-dir <dir>]
//
//   --runner            the suite the report came from: rust (nextest) or node (node --test) (required)
//   --junit             the JUnit report of the parallel run (required without --recheck)
//   --handoff           the file for the untouched tests over the alone limit, as JSON with their alone times. It is
//                       written only when there is such a test
//   --recheck           measure exactly the tests of this handoff file alone, by the same best-of-three rule. A
//                       missing, unreadable or empty file fails the check
//   --parallel-limit    rerun tests above this parallel time alone (default: 0.1); the limit of a touched test
//   --alone-limit       fail tests whose shortest alone run exceeds this time (default: 0.15); a test whose shortest
//                       alone run is above the parallel limit and at most this time is listed as a reminder
//   --touched-base      the base commit of a pull request. Each test whose definition the diff from this commit to
//                       HEAD touches is judged at --parallel-limit, and the others at --alone-limit. Absent, every
//                       test is judged at --alone-limit. See unit-test-touched.mjs for what counts as touched.
//   --workspace-dir     the directory the reruns run in (default: rust for rust, web for node)
//
// A rust rerun is one nextest run per chunk of suspects, one test thread each, and the chunks of a rerun share one
// time cap. A node rerun is one `node --test` per suspect, on the suspect's own file, with `--test-name-pattern` set to
// its name, escaped and anchored at both ends.
// Lines go to stdout, and to $GITHUB_STEP_SUMMARY when the environment sets it.
// Each test the check fails is also a failing testcase of unit-test-time.xml beside the --junit report: CI uploads both
// files in the job's JUnit artifact (--recheck writes it beside the handoff file), where the landing gate reads the failures by test name. A failure's message is the
// same at every measured time and limit, so the gate compares a slow test by binary id and name alone. A run that
// cannot measure (no usable report, or a failed rerun) writes no such file.
import { spawnSync } from 'node:child_process';
import { appendFileSync, existsSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import process from 'node:process';
import { changedLines, diffSince, repoRoot, touchedTestKeys } from './unit-test-touched.mjs';

const DEFAULT_PARALLEL_LIMIT_S = 0.1;
const DEFAULT_ALONE_LIMIT_S = 0.15;
// The cap on the chunks of one rust rerun together, and on each node suspect's run.
const RERUN_TIMEOUT_MS = 55 * 60_000;
const RUST_FILTER_CHUNK_BYTES = 64 * 1024;
const RUNNER_DIRECTORY = { rust: 'rust', node: 'web' };
const FAILURES_FILE = 'unit-test-time.xml';
const OVER_LIMIT = 'unit test over its time limit alone';
const FAILED_ALONE = 'unit test failed alone';

// A bad command line throws a UsageError. main prints the usage and sets the exit code, so every exit here goes
// through process.exitCode: a process that exits while its stdout is still queued on a pipe loses the end of it.
class UsageError extends Error {}

main();

// ---------- judging, runner-agnostic ----------

function main() {
  let options;
  try {
    options = parseArgs(process.argv.slice(2));
  } catch (error) {
    if (!(error instanceof UsageError)) throw error;
    console.error(
      'usage: check-unit-test-time.mjs --runner rust|node --junit <path> ' +
        '[--parallel-limit <seconds>] [--alone-limit <seconds>] [--touched-base <sha>] [--handoff <path>] ' +
        '[--workspace-dir <dir>]; or --runner rust|node --recheck <path>'
    );
    console.error(`check-unit-test-time: ${error.message}`);
    process.exitCode = 2;
    return;
  }
  const failuresFile = path.join(path.dirname(options.recheck ?? options.junit), FAILURES_FILE);
  rmSync(failuresFile, { force: true });
  if (options.handoff !== null) rmSync(options.handoff, { force: true });
  let testcases;
  try {
    testcases =
      options.recheck === null ? readTestcases(options.junit, options.runner) : readHandoff(options.recheck);
  } catch (error) {
    console.error(`check-unit-test-time: ${error.message}`);
    process.exitCode = 2;
    return;
  }
  // A test that already failed in the parallel run is judged by the run itself, not by this check. A recheck measures
  // every handed-on test.
  const suspects =
    options.recheck === null
      ? testcases.filter((test) => !test.skipped && !test.failed && test.time > options.parallelLimit)
      : testcases;
  if (options.recheck === null) suspects.sort((a, b) => b.time - a.time);
  // A touched test fails above the parallel limit, and every other test above the alone limit.
  const touched = options.touchedBase === null ? new Set() : touchedKeys(testcases, options);
  const isTouched = (test) => touched.has(`${test.binaryId} ${test.name}`);
  const limitOf = (test) => (isTouched(test) ? options.parallelLimit : options.aloneLimit);

  const lines = [];
  const reminders = [];
  let stillOverAlone = 0;
  let failedAlone = 0;
  let checkFailed = false;
  const failures = [];
  const handedOn = [];
  if (suspects.length > 0) {
    const rerun = rerunAlone(suspects, limitOf, options);
    if (rerun.error !== undefined) {
      checkFailed = true;
      lines.push(`unit test rerun failed: ${rerun.error}`);
    } else {
      for (const suspect of suspects) {
        const rows = rerun.byId.get(`${suspect.binaryId} ${suspect.name}`);
        const times = rows.map((row) => row.time);
        const shortest = Math.min(...times);
        const aloneTimes = times.map((time) => `${formatTime(time)} s`).join(', ');
        const failed = rows.some((row) => row.failed);
        const firstMachine =
          options.recheck === null
            ? ''
            : `; first machine ${suspect.times.map((time) => `${formatTime(time)} s`).join(', ')} alone`;
        const handOn = options.handoff !== null && !failed && !isTouched(suspect) && shortest > limitOf(suspect);
        const messages = [];
        if (shortest > limitOf(suspect)) messages.push(OVER_LIMIT);
        if (failed) messages.push(FAILED_ALONE);
        if (messages.length > 0 && !handOn) failures.push({ ...suspect, messages });
        const measured =
          (options.recheck === null
            ? `${suspect.binaryId} ${suspect.name} ${formatTime(suspect.time)} s parallel, ${aloneTimes} alone`
            : `${suspect.binaryId} ${suspect.name} ${aloneTimes} alone`) +
          ` (shortest ${formatTime(shortest)} s${firstMachine})`;
        if (handOn) {
          handedOn.push({ binaryId: suspect.binaryId, name: suspect.name, times });
          lines.push(
            `unit test over ${limitOf(suspect)} s alone on this machine, handed to a second machine: ` +
              `${suspect.binaryId} ${suspect.name} ${aloneTimes} alone (shortest ${formatTime(shortest)} s)`
          );
        } else if (shortest > limitOf(suspect)) {
          stillOverAlone += 1;
          const suffix = failed ? ', an isolated run FAILED' : '';
          const why = isTouched(suspect) ? ' (touched by this change)' : '';
          lines.push(
            `unit test over ${limitOf(suspect)} s alone${why}: ${suspect.binaryId} ${suspect.name}` +
              ` ${aloneTimes} alone (shortest ${formatTime(shortest)} s${suffix}${firstMachine})`
          );
        } else if (failed) {
          failedAlone += 1;
          lines.push(
            `unit test failed alone: ${suspect.binaryId} ${suspect.name} ${aloneTimes} alone` +
              ` (shortest ${formatTime(shortest)} s${firstMachine})`
          );
        } else if (options.recheck !== null) {
          lines.push(`unit test within ${limitOf(suspect)} s alone on the second machine: ${measured}`);
        } else if (shortest > options.parallelLimit) {
          reminders.push(measured);
        } else {
          lines.push(`unit test within ${options.parallelLimit} s alone: ${measured}`);
        }
      }
    }
  }
  if (reminders.length > 0) {
    lines.push(
      `reminder: tests above ${options.parallelLimit} s and within ${options.aloneLimit} s alone` +
        ` (they do not fail the check):`
    );
    for (const reminder of reminders) lines.push(`  ${reminder}`);
  }
  if (options.recheck !== null) {
    lines.push(
      `${suspects.length} tests measured on a second machine; ${stillOverAlone} over their limit alone; ` +
        `${failedAlone} failed alone`
    );
  } else if (suspects.length === 0) {
    lines.push(
      `unit-test time check: all ${testcases.length} tests ran within ${options.parallelLimit} s in the parallel run`
    );
  } else {
    lines.push(
      `${suspects.length} tests over ${options.parallelLimit} s in the parallel run; ${stillOverAlone} over their` +
        ` limit alone; ${failedAlone} failed alone; ${reminders.length} reminders` +
        (handedOn.length > 0 ? `; ${handedOn.length} handed to a second machine` : '')
    );
  }
  if (handedOn.length > 0) writeFileSync(options.handoff, JSON.stringify(handedOn));
  report(lines);
  if (!checkFailed) writeFailures(failuresFile, failures);
  if (checkFailed || stillOverAlone > 0 || failedAlone > 0) {
    process.exitCode = 1;
  }
}

// The base commit's diff names the touched tests. The check reads the head's files, which the checkout holds.
function touchedKeys(testcases, options) {
  const root = repoRoot();
  const changed = changedLines(diffSince(options.touchedBase));
  const readOrNull = (rel) => {
    try {
      return readFileSync(path.join(root, rel), 'utf8');
    } catch (error) {
      if (error.code === 'ENOENT') return null;
      throw error;
    }
  };
  return touchedTestKeys(testcases, { runner: options.runner, changed, readOrNull, root });
}

function rerunAlone(suspects, limitOf, options) {
  const byId = new Map(suspects.map((suspect) => [`${suspect.binaryId} ${suspect.name}`, []]));
  let pending = suspects;
  for (let runNumber = 1; runNumber <= 3 && pending.length > 0; runNumber += 1) {
    const run = options.runner === 'rust' ? isolateWithRust(pending, options) : isolateWithNode(pending, options);
    if (run.error !== undefined) {
      return { byId, error: `alone run ${runNumber} failed: ${run.error}` };
    }
    for (const suspect of pending) {
      const key = `${suspect.binaryId} ${suspect.name}`;
      const row = run.byId.get(key);
      if (row === undefined) {
        return { byId, error: `alone run ${runNumber} matched nothing: ${key}` };
      }
      byId.get(key).push(row);
    }
    if (runNumber === 1) {
      pending = pending.filter((suspect) => byId.get(`${suspect.binaryId} ${suspect.name}`)[0].time > limitOf(suspect));
    }
  }
  return { byId, error: undefined };
}

function parseArgs(argv) {
  const options = {
    runner: null,
    junit: null,
    parallelLimit: DEFAULT_PARALLEL_LIMIT_S,
    aloneLimit: DEFAULT_ALONE_LIMIT_S,
    touchedBase: null,
    handoff: null,
    recheck: null,
    workspaceDir: null,
  };
  const take = (i) => {
    if (i + 1 >= argv.length) usage(`missing value for ${argv[i]}`);
    return argv[i + 1];
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--runner') {
      options.runner = take(i);
    } else if (arg === '--junit') {
      options.junit = take(i);
    } else if (arg === '--parallel-limit') {
      options.parallelLimit = Number(take(i));
      if (!Number.isFinite(options.parallelLimit) || options.parallelLimit < 0) {
        usage('--parallel-limit must be a non-negative number');
      }
    } else if (arg === '--alone-limit') {
      options.aloneLimit = Number(take(i));
      if (!Number.isFinite(options.aloneLimit) || options.aloneLimit < 0) {
        usage('--alone-limit must be a non-negative number');
      }
    } else if (arg === '--touched-base') {
      options.touchedBase = take(i);
    } else if (arg === '--handoff') {
      options.handoff = take(i);
    } else if (arg === '--recheck') {
      options.recheck = take(i);
    } else if (arg === '--workspace-dir') {
      options.workspaceDir = take(i);
    } else {
      usage(`unknown argument ${arg}`);
    }
    i += 1;
  }
  if (options.runner === null) usage('--runner is required');
  if (!Object.hasOwn(RUNNER_DIRECTORY, options.runner)) usage(`--runner takes rust or node, got ${options.runner}`);
  if (options.recheck === null) {
    if (options.junit === null) usage('--junit is required');
  } else if (options.junit !== null || options.handoff !== null || options.touchedBase !== null) {
    usage('--recheck takes no --junit, --handoff or --touched-base');
  }
  options.workspaceDir ??= RUNNER_DIRECTORY[options.runner];
  return options;
}

function usage(message) {
  throw new UsageError(message);
}

function report(lines) {
  for (const line of lines) console.log(line);
  const summary = process.env.GITHUB_STEP_SUMMARY;
  if (summary) {
    appendFileSync(summary, `## Unit-test time check\n\n\`\`\`\n${lines.join('\n')}\n\`\`\`\n`);
  }
}

function writeFailures(file, failures) {
  const testcases = failures.map(({ binaryId, name, messages }) => {
    const children = messages.map((message) => `      <failure message="${message}"/>\n`).join('');
    return `    <testcase name="${escapeXml(name)}" classname="${escapeXml(binaryId)}">\n${children}    </testcase>\n`;
  });
  writeFileSync(file, `<testsuites>\n  <testsuite name="unit-test-time">\n${testcases.join('')}  </testsuite>\n</testsuites>\n`);
}

// A literal tab or line break in an attribute reads back as a space, so each is written as a reference.
function escapeXml(text) {
  return text.replace(/[&<>"\t\n\r]/g, (char) => `&#${char.codePointAt(0)};`);
}

function formatTime(seconds) {
  return seconds.toFixed(3);
}

// ---------- the handoff to the second machine ----------

// The tests of a --handoff file. A file that names no test cannot back a verdict, so it throws like a bad report.
function readHandoff(file) {
  let tests;
  try {
    tests = JSON.parse(readFileSync(file, 'utf8'));
  } catch (error) {
    throw new Error(`handoff file ${file} cannot be read: ${error.code ?? error.message}`);
  }
  const valid = (test) =>
    typeof test?.binaryId === 'string' && typeof test.name === 'string' && Array.isArray(test.times);
  if (!Array.isArray(tests) || tests.length === 0 || !tests.every(valid)) {
    throw new Error(`handoff file ${file} holds no list of tests`);
  }
  return tests;
}

// ---------- JUnit report parsing ----------

// nextest puts the binary id in `classname`. Node 24's JUnit report has no suite elements: each testcase
// carries the absolute path of its test file in `file`, and that path is the binary id.
//
// A report backs a verdict only when it is a complete <testsuites> document with at least one testcase, and when its
// file was written at or after the run it names: nextest's testsuites `timestamp` is that run's start. Node's report
// names no start, so its freshness is not judged. Every refusal throws with the report's path.
function readTestcases(file, runner) {
  let xml;
  try {
    xml = readFileSync(file, 'utf8');
  } catch (error) {
    throw new Error(`JUnit report ${file} cannot be read: ${error.code}`);
  }
  if (!/<testsuites[\s>][\s\S]*<\/testsuites\s*>\s*$/.test(xml)) {
    throw new Error(`JUnit report ${file} is not a complete <testsuites> document`);
  }
  const testcases = [];
  // Attributes stop before the `/` of a self-closing `/>`, so that testcase is not joined to the next one.
  const re = /<testcase\b((?:"[^"]*"|'[^']*'|[^>"'/]|\/(?!>))*)(\/>|>([\s\S]*?)<\/testcase\s*>)/g;
  let match;
  while ((match = re.exec(xml)) !== null) {
    const attrs = attributes(match[1]);
    const body = match[3] ?? '';
    // A node testcase without a file has no file to rerun. Fail here, with the head of the report, rather
    // than rerun it with an empty path.
    if (runner === 'node' && !attrs.file) {
      throw new Error(`node testcase "${attrs.name ?? ''}" has no file attribute; report starts: ${xml.slice(0, 800)}`);
    }
    testcases.push({
      binaryId: runner === 'node' ? attrs.file : (attrs.classname ?? ''),
      name: attrs.name ?? '',
      time: Number.parseFloat(attrs.time ?? 'NaN'),
      skipped: /<skipped[\s/>]/.test(body),
      failed: /<(?:failure|error)[\s>]/.test(body),
    });
  }
  if (testcases.length === 0) {
    throw new Error(`JUnit report ${file} holds no testcase`);
  }
  // The first timestamp is the run's own: nextest writes it on the testsuites element, before every testcase's.
  const started = /\btimestamp="([^"]+)"/.exec(xml);
  if (started !== null) {
    const startedMs = Date.parse(started[1]);
    const writtenMs = statSync(file).mtimeMs;
    if (!(writtenMs >= startedMs)) {
      throw new Error(
        `JUnit report ${file} is stale: written at ${new Date(writtenMs).toISOString()}, before the run it names ` +
          `(${started[1]})`
      );
    }
  }
  return testcases;
}

function attributes(text) {
  const attrs = {};
  for (const pair of text.matchAll(/([\w:.-]+)="([^"]*)"/g)) {
    attrs[pair[1]] = unescapeXml(pair[2]);
  }
  return attrs;
}

function unescapeXml(text) {
  return text.replace(/&(lt|gt|quot|apos|amp|#x[0-9a-fA-F]+|#\d+);/g, (entity, body) => {
    switch (body) {
      case 'lt': return '<';
      case 'gt': return '>';
      case 'quot': return '"';
      case 'apos': return "'";
      case 'amp': return '&';
      default:
        return String.fromCodePoint(
          body.startsWith('#x') ? Number.parseInt(body.slice(2), 16) : Number.parseInt(body.slice(1), 10)
        );
    }
  });
}

// ---------- isolated runners ----------

// One `cargo nextest run` under profile check runs the selected tests one at a time in separate processes. The
// selection goes in one argument, and Linux refuses an argument of 128 KiB or more (E2BIG), so the suspects run in
// chunks whose filters stay under RUST_FILTER_CHUNK_BYTES. The deadline is set before the first chunk, and each chunk
// runs with the time the earlier chunks left: a chunk that starts after the deadline fails the rerun.
function isolateWithRust(suspects, options) {
  const byId = new Map();
  const deadline = Date.now() + RERUN_TIMEOUT_MS;
  for (const chunk of chunkByFilterBytes(suspects, RUST_FILTER_CHUNK_BYTES)) {
    const remainingMs = deadline - Date.now();
    if (remainingMs <= 0) {
      return { byId, error: `the rerun passed its ${RERUN_TIMEOUT_MS / 60_000} minute limit` };
    }
    const run = runNextestChunk(chunk, options, remainingMs);
    if (run.error !== undefined) {
      return { byId, error: run.error };
    }
    for (const [key, row] of run.byId) {
      byId.set(key, row);
    }
  }
  return { byId, error: undefined };
}

function rustFilterFragment(suspect) {
  return `(test(=${filterLiteral(suspect.name)}) and binary_id(=${filterLiteral(suspect.binaryId)}))`;
}

// Splits the suspects, in order, into groups whose joined filter is at most `limit` bytes. A suspect over the limit
// alone keeps a group of its own.
function chunkByFilterBytes(suspects, limit) {
  const chunks = [];
  let chunk = [];
  let bytes = 0;
  for (const suspect of suspects) {
    const size = Buffer.byteLength(rustFilterFragment(suspect)) + Buffer.byteLength(' or ');
    if (chunk.length > 0 && bytes + size > limit) {
      chunks.push(chunk);
      chunk = [];
      bytes = 0;
    }
    chunk.push(suspect);
    bytes += size;
  }
  if (chunk.length > 0) {
    chunks.push(chunk);
  }
  return chunks;
}

// Runs one chunk of suspects under nextest and reads its report. Remove the previous report so a failed run cannot be
// mistaken for a fresh result. The run is stopped after timeoutMs.
function runNextestChunk(suspects, options, timeoutMs) {
  const filter = suspects.map(rustFilterFragment).join(' or ');
  // nextest 0.9.150 writes the report of profile `check` under the workspace's target/nextest/, even when
  // CARGO_TARGET_DIR points elsewhere (checked on host3 with an absolute value). The build itself still honors
  // CARGO_TARGET_DIR through the inherited environment.
  const junit = path.resolve(options.workspaceDir, 'target/nextest/check/junit.xml');
  rmSync(junit, { force: true });
  const run = spawnSync(
    'cargo',
    ['nextest', 'run', '--locked', '--color', 'never', '--profile', 'check', '-E', filter],
    { cwd: options.workspaceDir, encoding: 'utf8', timeout: timeoutMs, maxBuffer: 64 * 1024 * 1024 }
  );
  if (run.error || run.signal) {
    return { byId: new Map(), error: run.error ? run.error.message : `killed by ${run.signal}` };
  }
  if (!existsSync(junit)) {
    const last = (run.stderr ?? '').trim().split('\n').pop();
    return {
      byId: new Map(),
      error: `cargo nextest run exited ${run.status} and wrote no JUnit report at ${junit}: ${last}`,
    };
  }
  try {
    const byId = new Map();
    for (const testcase of readTestcases(junit, 'rust')) {
      byId.set(`${testcase.binaryId} ${testcase.name}`, { time: testcase.time, failed: testcase.failed });
    }
    return { byId, error: undefined };
  } catch (readError) {
    return { byId: new Map(), error: readError.message };
  }
}

// A filterset `=` matcher escapes `\`, `,`, `)`, and the control characters.
function filterLiteral(value) {
  const escapes = { '\n': 'n', '\r': 'r', '\t': 't' };
  return value.replace(/[\\),\n\r\t]/g, (char) => `\\${escapes[char] ?? char}`);
}

// Each suspect runs alone in its file. The anchored name pattern selects that test only.
function isolateWithNode(suspects, options) {
  const byId = new Map();
  const scratch = mkdtempSync(path.join(os.tmpdir(), 'unit-test-time-'));
  try {
    for (const [index, suspect] of suspects.entries()) {
      const junit = path.join(scratch, `${index}.xml`);
      const pattern = `^${escapeRegExp(suspect.name)}$`;
      const run = spawnSync(
        'node',
        [
          '--test',
          '--test-reporter=junit',
          `--test-reporter-destination=${junit}`,
          `--test-name-pattern=${pattern}`,
          suspect.binaryId,
        ],
        { cwd: options.workspaceDir, encoding: 'utf8', timeout: RERUN_TIMEOUT_MS, maxBuffer: 64 * 1024 * 1024 }
      );
      if (run.error || run.signal) {
        return { byId, error: run.error ? run.error.message : `killed by ${run.signal}` };
      }
      // A failing test exits nonzero and still writes its report, so only a missing report is an error here.
      if (!existsSync(junit)) {
        return {
          byId,
          error: `node --test exited ${run.status} and wrote no JUnit report at ${junit} for ${suspect.name}`,
        };
      }
      for (const testcase of readTestcases(junit, 'node')) {
        byId.set(`${testcase.binaryId} ${testcase.name}`, { time: testcase.time, failed: testcase.failed });
      }
    }
  } catch (readError) {
    return { byId, error: readError.message };
  } finally {
    rmSync(scratch, { recursive: true, force: true });
  }
  return { byId, error: undefined };
}

function escapeRegExp(value) {
  return value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}
