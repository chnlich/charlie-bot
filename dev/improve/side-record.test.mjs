// Tests of the improve trial side record and its check. Each case runs dev/improve/trial-side.sh, the record check
// and dev/improve/github-post.sh for real, with a stub trial, a stub measurement, a stub gh and a stub charliebot, all
// under one scratch directory. The bench lock is a scratch file, so no case takes the host's lock. A lockless serve
// side takes the round's lock in the round's marker root, so its case names a scratch root of its own and no case
// reaches the host's live marker root. A test file's name ends in .test.mjs, so the bench-lock naming check in
// dev/poor-network/lock.integration.test.mjs reads it as a test.

import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { holdsFirstScreenVerdict } from './first-screen-verdict.mjs';

const IMPROVE_DIR = path.dirname(fileURLToPath(import.meta.url));
const TRIAL_SIDE = path.join(IMPROVE_DIR, 'trial-side.sh');
const SIDE_RECORD = path.join(IMPROVE_DIR, 'side-record.sh');
const POSTING = path.join(IMPROVE_DIR, 'github-post.sh');
const COMMIT = '0123456789abcdef0123456789abcdef01234567';
const DIRECTION = `side_record_test_${process.pid}`;
const MARKER_ROOT = `/tmp/improve-${DIRECTION}`;
const ROOT = fs.mkdtempSync(path.join(os.tmpdir(), 'side-record-'));
const LOCK = path.join(ROOT, 'bench', '.bench.lock');
const STUB_TRIAL = path.join(ROOT, 'stub-trial.sh');
const MEASURE = path.join(ROOT, 'measure.sh');
const STUB_BIN = path.join(ROOT, 'stub-bin');
const PATTERNS = path.join(ROOT, 'patterns');
const STUB_BODY = path.join(ROOT, 'stub-body.md');
const GH_LOG = path.join(ROOT, 'gh.log');
const CHECK_LOG = path.join(ROOT, 'check.log');
const LAUNCH = path.join(ROOT, 'launch');
const WORK = path.join(ROOT, 'work');
const ORIGIN = path.join(ROOT, 'origin.git');
// The floor that trial-side.sh passes to trial.sh, read from its owner, so no expected argument names a number.
const FREE_FLOOR_MIB = spawnSync(
  'bash',
  ['-c', 'source "$1"; printf %s "$TARGET_FREE_FLOOR_MIB"', 'floor', path.join(IMPROVE_DIR, 'target-cache.sh')],
  { encoding: 'utf8' },
).stdout;
// The pull request's head, a commit of the scratch clone and of its origin: the main-movement gate refuses a merge
// whose origin/main holds a commit the head lacks, so every pr-merge case reads this head and fetches that origin.
const HEAD_FILE = path.join(ROOT, 'gh-head');
// The round's skills directory, named by IMPROVE_SKILLS_DIR for every post: pr-merge inside a round refuses without it.
const SKILLS = path.join(ROOT, 'skills');

after(() => {
  fs.rmSync(ROOT, { recursive: true, force: true });
  fs.rmSync(MARKER_ROOT, { recursive: true, force: true });
});

// The stub trial stands in for scripts/release/trial.sh: it runs the command after its -- and exits with its status.
fs.writeFileSync(
  STUB_TRIAL,
  '#!/usr/bin/env bash\nwhile [[ $1 != -- ]]; do\n  shift\ndone\n' +
    'printf \'trial output\\n\' >"$CHARLIEBOT_RELEASE_RUN_DIR/trial-raw.txt"\nshift\nexec "$@"\n',
  {
    mode: 0o755,
  },
);
// A serve side runs the trial.sh of its own revision. The kit below is that revision for these cases: its dev/ links to
// this checkout's dev/, so the side's modules are the real ones, and its scripts/release/trial.sh is a stub. Each kit is
// made for one stub, so no case rewrites a stub that a running side still reads.
const CHECKOUT = path.join(ROOT, 'checkout');
const KIT_DIR = path.join(ROOT, 'kit');
let kitCount = 0;
// kitWithTrial <stub>: the trial-side path of a kit whose scripts/release/trial.sh is a copy of <stub>.
function kitWithTrial(stub) {
  kitCount += 1;
  const kit = path.join(ROOT, `kit-${kitCount}`);
  fs.mkdirSync(path.join(kit, 'scripts', 'release'), { recursive: true });
  fs.symlinkSync(path.dirname(IMPROVE_DIR), path.join(kit, 'dev'));
  fs.copyFileSync(stub, path.join(kit, 'scripts', 'release', 'trial.sh'));
  return path.join(kit, 'dev', 'improve', 'trial-side.sh');
}
const STUB_KIT_SIDE = kitWithTrial(STUB_TRIAL);
// The stub measurement writes its label to one raw file in the side's output, then exits with its status.
fs.writeFileSync(MEASURE, '#!/usr/bin/env bash\nprintf \'%s\\n\' "$1" >"$IMPROVE_SIDE_OUTPUT/raw.txt"\nexit "$2"\n', {
  mode: 0o755,
});
// The stub gh logs each call. It answers pr create and pr-merge's REST reads, applying each call's own --jq filter to the
// pull request of STUB_BODY_FILE and HEAD_FILE; the head is the scratch clone's main tip, so a merge reaches the side
// record check. The files read lists no file. It refuses every other call, the GraphQL reads pr view and pr list
// included: a call that no case expects fails the case instead of getting a default answer.
fs.mkdirSync(STUB_BIN);
fs.mkdirSync(SKILLS);
// A round's pr-merge runs its holder job in place: this test host's user has no round cgroup for the job to move into,
// and merge-turn.test.sh covers the holder.
fs.writeFileSync(path.join(STUB_BIN, 'job-in-place'), '#!/usr/bin/env bash\nexec "$@"\n', { mode: 0o755 });
// A holder's state sits in the round's scope TMPDIR, which this test keeps under its own root.
const SCOPE_TMP = path.join(ROOT, 'scope-tmp');
fs.mkdirSync(SCOPE_TMP);
fs.writeFileSync(
  path.join(STUB_BIN, 'gh'),
  [
    '#!/usr/bin/env bash',
    'printf \'%s\\n\' "$*" >>"$GH_LOG"',
    'head=$(<"$HEAD_FILE")',
    'pull=\'api --hostname github.com repos/fixture-owner/fixture-repo\'',
    'filter=${!#}',
    'case "$*" in',
    '  "pr create "*) ;;',
    '  "$pull/pulls/7 --jq "*)',
    'pr=\'{number: 7, state: "open", merged_at: null, draft: false, title: "change", body: $body, \'' +
      '\'head: {sha: $head, ref: "b"}}\'',
    '    jq -n --arg head "$head" --rawfile body "$STUB_BODY_FILE" "$pr" | jq --raw-output "$filter"',
    '    ;;',
    '  "api --hostname github.com --paginate repos/fixture-owner/fixture-repo/pulls/7/files --jq "*)',
    '    jq -n \'[]\' | jq --raw-output "$filter"',
    '    ;;',
    '  "$pull/issues/7/comments?per_page=100 --paginate --jq "*)',
    '    jq -n --arg head "$head" \'[{body: "Review verdict on \\($head)\\n\\nCode review: no issues found."}]\' \\',
    '      | jq --raw-output "$filter"',
    '    ;;',
    '  *)',
    '    printf \'stub gh: unexpected call: %s\\n\' "$*" >&2',
    '    exit 1',
    '    ;;',
    'esac',
    '',
  ].join('\n'),
  { mode: 0o755 },
);
// The stub charliebot answers the screenshot check that pr-create makes. The pr-create cases name a branch with no
// commit past origin/main, so the check reads no changed path and passes. A changed path would need the real check, so
// the stub refuses it, and it refuses every other call too: a call that no case expects fails the case instead of
// passing it.
fs.writeFileSync(
  path.join(STUB_BIN, 'charliebot'),
  [
    '#!/usr/bin/env bash',
    'if [[ "$*" == "screenshots check "* ]]; then',
    '  printf \'CODEX_HOME=%s %s\\n\' "${CODEX_HOME-unset}" "$*" >>"$CHECK_LOG"',
    '  changed=$(cat)',
    '  if [[ -n "$changed" ]]; then',
    "    printf 'stub charliebot: refuses changed paths: %s\\n' \"$changed\" >&2",
    '    exit 2',
    '  fi',
    '  exit 0',
    'fi',
    "printf 'stub charliebot: unexpected call: %s\\n' \"$*\" >&2",
    'exit 2',
    '',
  ].join('\n'),
  { mode: 0o755 },
);
fs.writeFileSync(PATTERNS, '# A host pattern for the test.\nzz-no-host-pattern-matches\n');

// gitAt: one git command in the scratch tree. The pinned identity and config keep the commit independent of the
// operator's git configuration.
function gitAt(cwd, args) {
  const env = {
    ...process.env,
    GIT_AUTHOR_NAME: 'Example',
    GIT_AUTHOR_EMAIL: '123+example@users.noreply.github.com',
    GIT_COMMITTER_NAME: 'Example',
    GIT_COMMITTER_EMAIL: '123+example@users.noreply.github.com',
    GIT_CONFIG_GLOBAL: '/dev/null',
    GIT_CONFIG_NOSYSTEM: '1',
  };
  const result = spawnSync('git', args, { cwd, env, encoding: 'utf8' });
  assert.equal(result.status, 0, `git ${args.join(' ')}: ${result.stderr}`);
  return result.stdout.trim();
}

// The round's launch directory with an empty in-flight list and the round's repository, and the scratch checkout whose
// branch b the pr-create cases name: the posting script's claim check reads the list and diffs the head against
// origin/main, and every gh call names the repository. The checkout's origin is a bare repository that holds main, so
// the main-movement gate of pr-merge can fetch origin/main.
fs.mkdirSync(LAUNCH);
fs.writeFileSync(path.join(LAUNCH, 'inflight-files.txt'), '');
fs.writeFileSync(path.join(LAUNCH, 'repository'), 'github.com/fixture-owner/fixture-repo\n');
// The round's review launch record: the review backend that the screenshot check reads a review record by.
fs.mkdirSync(path.join(LAUNCH, 'review'));
fs.writeFileSync(
  path.join(LAUNCH, 'review', 'option.json'),
  '{"option":{"id":"round-review-backend","type":"codex"}}\n',
);
gitAt(ROOT, ['init', '-q', '--bare', '-b', 'main', ORIGIN]);
gitAt(ROOT, ['init', '-q', '-b', 'main', WORK]);
fs.writeFileSync(path.join(WORK, 'seed.txt'), 'seed\n');
gitAt(WORK, ['add', 'seed.txt']);
gitAt(WORK, ['commit', '-q', '-m', 'seed commit']);
gitAt(WORK, ['remote', 'add', 'origin', ORIGIN]);
gitAt(WORK, ['push', '-q', 'origin', 'main']);
fs.writeFileSync(HEAD_FILE, `${gitAt(WORK, ['rev-parse', 'HEAD'])}\n`);
gitAt(WORK, ['update-ref', 'refs/remotes/origin/main', 'HEAD']);
gitAt(WORK, ['switch', '-q', '-c', 'b']);

function writeFile(name, content) {
  const file = path.join(ROOT, name);
  fs.writeFileSync(file, content);
  return file;
}

// The source record of a server binary, beside it: the commit its build ran from, as side-build.sh writes it.
function recordSource(binary, commit) {
  fs.writeFileSync(`${binary}.source-commit`, `${commit}\n`);
}

function newRound(prefix) {
  return fs.mkdtempSync(path.join(ROOT, `${prefix}-`));
}

function sha256(file) {
  return crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
}

// The scratch environment of a side: the scratch bench lock and the test direction, with the lock switch unset unless
// the case sets it.
function sideEnv(extra) {
  const env = {
    ...process.env,
    IMPROVE_DIRECTION: DIRECTION,
    BENCH_LOCK_FILE: LOCK,
    CHARLIEBOT_REPO_ROOT: CHECKOUT,
    IMPROVE_KIT_DIR: KIT_DIR,
  };
  delete env.IMPROVE_TRIAL_USE_LOCK;
  return { ...env, ...extra };
}

// runSide: one serve trial side, with the stub trial and measurement, under the given round directory.
function runSide({ run, binary, label, status, env = {} }) {
  return spawnSync(
    'bash',
    [STUB_KIT_SIDE, '--serve', COMMIT, binary, '--', MEASURE, label, String(status)],
    { env: sideEnv({ CHARLIEBOT_RELEASE_RUN_DIR: run, ...env }), encoding: 'utf8' },
  );
}

// sideRecords: the side record files of a round directory.
function sideRecords(run) {
  if (!fs.existsSync(run)) {
    return [];
  }
  return fs
    .readdirSync(run)
    .filter((name) => name.startsWith('side-record-'))
    .map((name) => path.join(run, name));
}

// recordFields: the key=value lines of one side record, as an object.
function recordFields(file) {
  const fields = {};
  for (const line of fs.readFileSync(file, 'utf8').split('\n')) {
    const at = line.indexOf('=');
    if (at > 0) {
      fields[line.slice(0, at)] = line.slice(at + 1);
    }
  }
  return fields;
}

// checkBodyText: run the record check on a body with the given text. draft is 1 for a draft pull request.
function checkBodyText(run, text, draft) {
  const body = writeFile(`body-${crypto.randomUUID()}.md`, text);
  return spawnSync(
    'bash',
    ['-c', 'source "$1"; side_record_check_body "$2" "$3" "$4"', 'bash', SIDE_RECORD, run, body, String(draft)],
    { encoding: 'utf8' },
  );
}

// checkBody: run the record check on a body that cites the named records. draft is 1 for a draft pull request.
function checkBody(run, citations, draft) {
  return checkBodyText(run, citations.map((name) => `Side record: ${name}\n`).join(''), draft);
}

// The accepted citation form, which each refusal of a near-miss citation names.
const ACCEPTED_FORM = 'Side record: <record file name>';

// post: run the posting script under the stub gh, in the scratch checkout. It returns the exit status, the stderr,
// the stub's gh calls and the arguments of each screenshot check that the stub charliebot received. `env` overrides the
// default environment: a key whose value is undefined is unset.
function post(args, body = '', env = {}) {
  fs.writeFileSync(STUB_BODY, body);
  fs.rmSync(GH_LOG, { force: true });
  fs.rmSync(CHECK_LOG, { force: true });
  const childEnv = {
    ...process.env,
    IMPROVE_LAUNCH_DIR: LAUNCH,
    IMPROVE_SKILLS_DIR: SKILLS,
    PATH: `${STUB_BIN}:${process.env.PATH}`,
    GH_LOG,
    CHECK_LOG,
    STUB_BODY_FILE: STUB_BODY,
    HEAD_FILE,
    EXTRA_PATTERNS_FILE: PATTERNS,
    MERGE_TURN_JOB_LAUNCHER: path.join(STUB_BIN, 'job-in-place'),
    TMPDIR: SCOPE_TMP,
    ...env,
  };
  for (const [key, value] of Object.entries(env)) {
    if (value === undefined) delete childEnv[key];
  }
  const result = spawnSync(POSTING, args, { cwd: WORK, env: childEnv, encoding: 'utf8' });
  const calls = fs.existsSync(GH_LOG) ? fs.readFileSync(GH_LOG, 'utf8').trim().split('\n') : [];
  const checks = fs.existsSync(CHECK_LOG) ? fs.readFileSync(CHECK_LOG, 'utf8').trim().split('\n') : [];
  return { status: result.status, stderr: result.stderr, calls, checks };
}

async function waitFor(check) {
  for (let attempt = 0; attempt < 200; attempt += 1) {
    if (check()) {
      return;
    }
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  throw new Error('the condition did not become true');
}

// holdLock: take the scratch bench lock in a child process until the returned release is called. Each holder names its
// own marker files, so a release file of an earlier holder never ends a later one.
async function holdLock() {
  const holder = crypto.randomUUID();
  const held = path.join(ROOT, `lock-held-${holder}`);
  const release = path.join(ROOT, `lock-release-${holder}`);
  fs.mkdirSync(path.dirname(LOCK), { recursive: true });
  const child = spawn(
    'bash',
    ['-c', 'exec 9>"$1"; flock -x 9; : >"$2"; while [[ ! -e "$3" ]]; do sleep 0.05; done', 'bash', LOCK, held, release],
    { stdio: 'ignore' },
  );
  await waitFor(() => fs.existsSync(held));
  return async () => {
    fs.writeFileSync(release, '');
    await new Promise((resolve) => child.once('exit', resolve));
  };
}

// A serve binary with the source record that side-build.sh writes beside it, naming the commit the sides serve.
function binaryOf(name, content) {
  const file = writeFile(name, content);
  recordSource(file, COMMIT);
  return file;
}

test('two serve trial sides write two records, each with its own output location', () => {
  const run = newRound('two');
  const binary = binaryOf('server-two', 'server build one\n');
  assert.equal(runSide({ run, binary, label: 'before', status: 0 }).status, 0);
  assert.equal(runSide({ run, binary, label: 'after', status: 0 }).status, 0);
  const fields = sideRecords(run).map(recordFields);
  assert.equal(fields.length, 2);
  for (const record of fields) {
    assert.equal(record.commit, COMMIT);
    assert.equal(record.binary_sha256, sha256(binary));
    assert.equal(record.exit_status, '0');
  }
  const outputs = fields.map((record) => record.output);
  assert.equal(new Set(outputs).size, 2);
  const raw = outputs.map((output) => fs.readFileSync(path.join(output, 'raw.txt'), 'utf8').trim());
  assert.deepEqual(raw.sort(), ['after', 'before']);
  const trialRaw = outputs.map((output) => fs.readFileSync(path.join(output, 'trial-raw.txt'), 'utf8').trim());
  assert.deepEqual(trialRaw, ['trial output', 'trial output']);
});

test('lock-free serve sides stop one trial before the next one starts', async () => {
  const run = newRound('serialized');
  const binary = binaryOf('server-serialized', 'server build\n');
  const firstRelease = path.join(ROOT, 'first-release');
  const secondRelease = path.join(ROOT, 'second-release');
  const blockingMeasure = path.join(ROOT, 'blocking-measure.sh');
  const blockingTrial = path.join(ROOT, 'blocking-trial.sh');
  fs.writeFileSync(
    blockingMeasure,
    '#!/usr/bin/env bash\n: >"$IMPROVE_SIDE_OUTPUT/started"\n' +
      'while [[ ! -e "$2" ]]; do sleep 0.02; done\n',
    { mode: 0o755 },
  );
  fs.writeFileSync(
    blockingTrial,
    '#!/usr/bin/env bash\nwhile [[ $1 != -- ]]; do shift; done\nshift\n' +
      '"$@"\nstatus=$?\n: >"$CHARLIEBOT_RELEASE_RUN_DIR/trial-stopped"\nexit "$status"\n',
    { mode: 0o755 },
  );
  const flockBin = path.join(ROOT, 'serialized-flock-bin');
  const realFlock = spawnSync('bash', ['-c', 'command -v flock'], { encoding: 'utf8' }).stdout.trim();
  // The round's lockless sides take serve-side.lock in the round's marker root, so the case names a scratch root of its
  // own and the lock the stub flock matches is the one the side takes.
  const scratch = path.join(ROOT, 'serialized-scratch');
  const serveLock = path.join(scratch, 'improve-ux', 'serve-side.lock');
  fs.mkdirSync(flockBin);
  fs.writeFileSync(
    path.join(flockBin, 'flock'),
    '#!/usr/bin/env bash\n' +
      'for argument in "$@"; do\n' +
      '  if [[ $argument == "$SERVE_SIDE_LOCK" ]]; then\n' +
      '    : >"$CHARLIEBOT_RELEASE_RUN_DIR/serve-lock-attempted"\n' +
      '    break\n' +
      '  fi\n' +
      'done\n' +
      'exec "$REAL_FLOCK" "$@"\n',
    { mode: 0o755 },
  );
  const env = sideEnv({
    CHARLIEBOT_RELEASE_RUN_DIR: run,
    IMPROVE_DIRECTION: 'ux',
    IMPROVE_TRIAL_USE_LOCK: '0',
    IMPROVE_SCRATCH_ROOT: scratch,
    PATH: `${flockBin}:${process.env.PATH}`,
    REAL_FLOCK: realFlock,
    SERVE_SIDE_LOCK: serveLock,
  });
  const blockingKitSide = kitWithTrial(blockingTrial);
  const sideArgs = (release) => [
    blockingKitSide,
    '--serve',
    COMMIT,
    binary,
    '--',
    blockingMeasure,
    'label',
    release,
  ];
  const first = spawn('bash', sideArgs(firstRelease), { env, stdio: 'ignore' });
  const firstExit = new Promise((resolve) => first.once('exit', resolve));
  let second;
  let secondExit;
  try {
    await waitFor(() => sideRecords(run).length === 1 && Boolean(recordFields(sideRecords(run)[0]).output));
    const [firstRecord] = sideRecords(run).map(recordFields);
    await waitFor(() => fs.existsSync(path.join(firstRecord.output, 'started')));

    second = spawn('bash', sideArgs(secondRelease), { env, stdio: 'ignore' });
    secondExit = new Promise((resolve) => second.once('exit', resolve));
    await waitFor(() => sideRecords(run).length === 2 && sideRecords(run).every((file) => recordFields(file).output));

    const records = sideRecords(run).map(recordFields);
    const secondRecord = records.find((record) => record.output !== firstRecord.output);
    assert.ok(secondRecord, 'the second side record was not written');
    const lockAttempted = path.join(secondRecord.output, 'serve-lock-attempted');
    const secondStarted = path.join(secondRecord.output, 'started');
    await waitFor(() => fs.existsSync(lockAttempted) || fs.existsSync(secondStarted));
    assert.equal(fs.existsSync(lockAttempted), true, 'the second serve side did not attempt the round lock');
    assert.equal(fs.existsSync(secondStarted), false);

    fs.writeFileSync(firstRelease, 'release');
    await waitFor(() => fs.existsSync(path.join(firstRecord.output, 'trial-stopped')));
    await waitFor(() => fs.existsSync(secondStarted));
    assert.equal(fs.existsSync(path.join(firstRecord.output, 'trial-stopped')), true);

    fs.writeFileSync(secondRelease, 'release');
    assert.equal(await firstExit, 0);
    assert.equal(await secondExit, 0);
    assert.equal(fs.existsSync(path.join(secondRecord.output, 'trial-stopped')), true);
  } finally {
    fs.writeFileSync(firstRelease, 'release');
    fs.writeFileSync(secondRelease, 'release');
    await firstExit;
    if (secondExit) {
      await secondExit;
    }
  }
});

test('a binary that changes between two sides gives two different digests', () => {
  const run = newRound('changed');
  const binary = binaryOf('server-changed', 'server build one\n');
  const first = sha256(binary);
  assert.equal(runSide({ run, binary, label: 'one', status: 0 }).status, 0);
  fs.writeFileSync(binary, 'server build two\n');
  const second = sha256(binary);
  assert.equal(runSide({ run, binary, label: 'two', status: 0 }).status, 0);
  const digests = sideRecords(run)
    .map((file) => recordFields(file).binary_sha256)
    .sort();
  assert.deepEqual(digests, [first, second].sort());
});

test('a failing side passes its exit status on and records it', () => {
  const run = newRound('exit');
  const binary = binaryOf('server-exit', 'server build\n');
  const side = runSide({ run, binary, label: 'failing', status: 3 });
  assert.equal(side.status, 3, side.stderr);
  const [record] = sideRecords(run).map(recordFields);
  assert.equal(record.exit_status, '3');
});

test('a side whose trial moved a usage ledger records the week shift before its exit status', () => {
  const run = newRound('ledger-weeks');
  const binary = binaryOf('server-ledger-weeks', 'server build\n');
  const writeWeeks = "printf '%s\\n' -3 >\"$CHARLIEBOT_RELEASE_RUN_DIR/usage-ledger-weeks\"";
  const side = spawnSync(
    'bash',
    [STUB_KIT_SIDE, '--serve', COMMIT, binary, '--', 'sh', '-c', writeWeeks],
    { env: sideEnv({ CHARLIEBOT_RELEASE_RUN_DIR: run }), encoding: 'utf8' },
  );
  assert.equal(side.status, 0, side.stderr);
  const [record] = sideRecords(run);
  assert.deepEqual(fs.readFileSync(record, 'utf8').trim().split('\n').slice(-2), [
    'usage_ledger_weeks=-3',
    'exit_status=0',
  ]);
  const [name] = sideRecords(run).map((file) => path.basename(file));
  assert.equal(checkBody(run, [name], 0).status, 0);
});

test('a lock-off ux side writes its side record beside its bench-lock record', () => {
  const run = newRound('lockless');
  const binary = binaryOf('server-lockless', 'server build\n');
  const side = spawnSync(
    'bash',
    [STUB_KIT_SIDE, '--serve', COMMIT, binary, '--', MEASURE, 'lockless', '0'],
    {
      env: sideEnv({
        IMPROVE_DIRECTION: 'ux',
        IMPROVE_TRIAL_USE_LOCK: '0',
        IMPROVE_SCRATCH_ROOT: path.join(run, 'scratch'),
        CHARLIEBOT_RELEASE_RUN_DIR: run,
      }),
      encoding: 'utf8',
    },
  );
  assert.equal(side.status, 0, side.stderr);
  const records = sideRecords(run);
  assert.equal(records.length, 1);
  const fields = recordFields(records[0]);
  assert.equal(fields.exit_status, '0');
  assert.equal(fs.readFileSync(path.join(fields.output, 'trial-raw.txt'), 'utf8').trim(), 'trial output');
  const benchRecords = fs.readdirSync(run).filter((name) => name.startsWith('bench-lock-'));
  assert.equal(benchRecords.length, 1);
});

test('a lock-off side records a failed binary hash as its exit status', () => {
  const run = newRound('lockless-missing-binary');
  const binary = path.join(run, 'missing-server');
  recordSource(binary, COMMIT);
  const side = spawnSync(
    'bash',
    [STUB_KIT_SIDE, '--serve', COMMIT, binary, '--', MEASURE, 'missing', '0'],
    {
      env: sideEnv({
        IMPROVE_DIRECTION: 'ux',
        IMPROVE_TRIAL_USE_LOCK: '0',
        IMPROVE_SCRATCH_ROOT: path.join(run, 'scratch'),
        CHARLIEBOT_RELEASE_RUN_DIR: run,
      }),
      encoding: 'utf8',
    },
  );
  assert.equal(side.status, 1);
  const records = sideRecords(run);
  assert.equal(records.length, 1);
  const fields = recordFields(records[0]);
  assert.equal(fields.exit_status, '1');
  assert.equal(fields.binary_sha256, undefined);
});

test('a side that runs first-screen-side.sh refuses the lock-off switch before its trial starts', () => {
  const run = newRound('first-screen-lock');
  const binary = binaryOf('server-first-screen', 'server build\n');
  // A stand-in driver named as the first-screen side's: it marks its run, so a run with the lock off shows as a file.
  const driver = path.join(run, 'first-screen-side.sh');
  fs.writeFileSync(driver, '#!/usr/bin/env bash\n: >"$1"\n', { mode: 0o755 });
  const ran = path.join(run, 'ran');
  const evidence = path.join(run, 'evidence');
  const side = spawnSync('bash', [STUB_KIT_SIDE, '--serve', COMMIT, binary, '--', driver, ran], {
    env: sideEnv({ IMPROVE_DIRECTION: 'ux', IMPROVE_TRIAL_USE_LOCK: '0', CHARLIEBOT_RELEASE_RUN_DIR: evidence }),
    encoding: 'utf8',
  });
  assert.equal(side.status, 2, side.stderr);
  assert.match(side.stderr, /first-screen-side\.sh holds the bench lock/);
  assert.equal(fs.existsSync(ran), false, 'the first-screen side ran with the bench lock off');
  assert.equal(fs.existsSync(evidence), false, 'the side created its record before the refusal');
});

// The first-screen side's stand-ins: `mock-home` verifies nothing, and `node` stands in for the check. For
// ux-first-screen.mjs it copies FIRST_SCREEN_TIMELINE to the out file that the side passes and exits with
// FIRST_SCREEN_STATUS. The real side script runs under the real trial-side.sh; only these two commands are stand-ins.
const FIRST_SCREEN_SIDE = path.join(IMPROVE_DIR, 'first-screen-side.sh');
const FIRST_SCREEN_BIN = path.join(ROOT, 'first-screen-bin');
const FIRST_SCREEN_TIMELINE = path.join(ROOT, 'first-screen-stub-timeline.json');
const FIRST_SCREEN_CALLS = path.join(ROOT, 'first-screen-calls.log');
const MOCK_HOME_SEED = path.join(ROOT, 'mock-home-seed');
fs.mkdirSync(FIRST_SCREEN_BIN);
fs.mkdirSync(MOCK_HOME_SEED);
fs.writeFileSync(path.join(FIRST_SCREEN_BIN, 'mock-home'), '#!/usr/bin/env bash\nexit 0\n', { mode: 0o755 });
fs.writeFileSync(
  path.join(FIRST_SCREEN_BIN, 'node'),
  [
    '#!/usr/bin/env bash',
    'printf \'%s\\n\' "$*" >>"$FIRST_SCREEN_CALLS"',
    'if [[ ${1##*/} != ux-first-screen.mjs ]]; then',
    "  printf 'stub node: unexpected call: %s\\n' \"$*\" >&2",
    '  exit 2',
    'fi',
    'cp -- "$FIRST_SCREEN_TIMELINE" "$5"',
    'exit "$FIRST_SCREEN_STATUS"',
    '',
  ].join('\n'),
  { mode: 0o755 },
);
// The timeline the stub check writes: one size settled and one a finding, in the form ux-first-screen.mjs writes.
fs.writeFileSync(
  FIRST_SCREEN_TIMELINE,
  `${JSON.stringify({
    view: '/?session=view-session',
    quiet_ms: 3000,
    bound_ms: 30000,
    sizes: [
      { size: '800x900', verdict: 'settled' },
      { size: '801x900', verdict: 'finding' },
    ],
  }, null, 2)}\n`,
);

// firstScreenEnv: the environment that the serve trial gives the first-screen side, with the stand-ins first on PATH.
// The stub check exits with status.
function firstScreenEnv(status, extra = {}) {
  return sideEnv({
    PATH: `${FIRST_SCREEN_BIN}:${process.env.PATH}`,
    IMPROVE_MOCK_HOME: MOCK_HOME_SEED,
    IMPROVE_BROWSER: path.join(ROOT, 'no-such-chrome'),
    CHARLIEBOT_SERVE_URL: 'http://127.0.0.1:9',
    CHARLIEBOT_SERVE_AUTH_HEADER: 'Authorization: Bearer test-key',
    FIRST_SCREEN_TIMELINE,
    FIRST_SCREEN_CALLS,
    FIRST_SCREEN_STATUS: String(status),
    ...extra,
  });
}

// runFirstScreenSide: one serve trial side that runs the real first-screen side under trial-side.sh.
// trial-side.sh refuses IMPROVE_MOCK_HOME without --seed-home, so the call names the seed home, as the round does.
function runFirstScreenSide({ run, binary, env }) {
  return spawnSync(
    'bash',
    [
      STUB_KIT_SIDE, '--serve', '--seed-home', MOCK_HOME_SEED, COMMIT, binary,
      '--', FIRST_SCREEN_SIDE, 'sender-session', '/?session=view-session',
    ],
    { env: { ...env, CHARLIEBOT_RELEASE_RUN_DIR: run }, encoding: 'utf8' },
  );
}

test('a first-screen side under the trial environment leaves a timeline the gate accepts', () => {
  const run = newRound('first-screen-timeline');
  const binary = binaryOf('server-first-screen-timeline', 'server build\n');
  const side = runFirstScreenSide({ run, binary, env: firstScreenEnv(1) });
  assert.equal(side.status, 1, side.stderr);
  const [record] = sideRecords(run);
  const output = recordFields(record).output;
  assert.equal(
    holdsFirstScreenVerdict(output),
    true,
    `no first-screen verdict in ${output}: ${fs.readdirSync(output).join(', ')}`,
  );
  assert.equal(checkBody(run, [path.basename(record)], 0).status, 0);
});

test('a first-screen side run without IMPROVE_SIDE_OUTPUT stops with an error that names the variable', () => {
  fs.rmSync(FIRST_SCREEN_CALLS, { force: true });
  const env = firstScreenEnv(0);
  delete env.IMPROVE_SIDE_OUTPUT;
  const side = spawnSync('bash', [FIRST_SCREEN_SIDE, 'sender-session', '/?session=view-session'], {
    env,
    encoding: 'utf8',
  });
  assert.notEqual(side.status, 0);
  assert.match(side.stderr, /IMPROVE_SIDE_OUTPUT/);
  assert.equal(fs.existsSync(FIRST_SCREEN_CALLS), false, 'the check ran without a side output');
});

test('a first-screen side takes no output path: a third argument is refused and the check does not run', () => {
  fs.rmSync(FIRST_SCREEN_CALLS, { force: true });
  const output = fs.mkdtempSync(path.join(ROOT, 'first-screen-output-'));
  const elsewhere = path.join(ROOT, 'first-screen-elsewhere.json');
  const side = spawnSync('bash', [FIRST_SCREEN_SIDE, 'sender-session', '/?session=view-session', elsewhere], {
    env: firstScreenEnv(0, { IMPROVE_SIDE_OUTPUT: output }),
    encoding: 'utf8',
  });
  assert.equal(side.status, 2, side.stderr);
  assert.match(side.stderr, /usage: first-screen-side\.sh <sender session id> <view path>/);
  assert.equal(fs.existsSync(FIRST_SCREEN_CALLS), false, 'the check ran with a caller-chosen path');
  assert.equal(fs.existsSync(elsewhere), false, 'the timeline went to a caller-chosen path');
});

test('a serve side runs the trial.sh of its own revision, naming the served checkout and the kit CLI', () => {
  const run = newRound('serve-form');
  const binary = binaryOf('server-serve-form', 'server build\n');
  const argsFile = path.join(ROOT, 'serve-form-args.txt');
  const recorder = path.join(ROOT, 'serve-form-trial.sh');
  fs.writeFileSync(
    recorder,
    `#!/usr/bin/env bash\nprintf '%s\\n' "$0" "$@" >"${argsFile}"\nwhile [[ $1 != -- ]]; do shift; done\nshift\nexec "$@"\n`,
    { mode: 0o755 },
  );
  const kitSide = kitWithTrial(recorder);
  const side = spawnSync('bash', [kitSide, '--serve', COMMIT, binary, '--', MEASURE, 'form', '0'], {
    env: sideEnv({ CHARLIEBOT_RELEASE_RUN_DIR: run }),
    encoding: 'utf8',
  });
  assert.equal(side.status, 0, side.stderr);
  const [script, ...trialArgs] = fs.readFileSync(argsFile, 'utf8').trim().split('\n');
  assert.equal(script, path.join(path.dirname(kitSide), '../../scripts/release/trial.sh'));
  assert.deepEqual(trialArgs, [
    '--serve',
    '--source-repo',
    CHECKOUT,
    '--helper-cli',
    `${KIT_DIR}/../charliebot`,
    '--free-floor-mib',
    FREE_FLOOR_MIB,
    COMMIT,
    binary,
    '--',
    MEASURE,
    'form',
    '0',
  ]);
  assert.equal(sideRecords(run).length, 1);
});

test('a serve side that names a trial.sh before --serve exits 2 and writes no side record', () => {
  const run = newRound('old-form');
  const binary = binaryOf('server-old-form', 'server build\n');
  const side = spawnSync('bash', [TRIAL_SIDE, STUB_TRIAL, '--serve', COMMIT, binary, '--', MEASURE, 'old', '0'], {
    env: sideEnv({ CHARLIEBOT_RELEASE_RUN_DIR: run }),
    encoding: 'utf8',
  });
  assert.equal(side.status, 2, side.stderr);
  assert.match(side.stderr, /--serve must be the first argument/);
  assert.deepEqual(sideRecords(run), []);
});

test('a command without --serve writes no side record', () => {
  const run = newRound('plain');
  const side = spawnSync(TRIAL_SIDE, ['true'], { env: sideEnv({ CHARLIEBOT_RELEASE_RUN_DIR: run }), encoding: 'utf8' });
  assert.equal(side.status, 0, side.stderr);
  assert.deepEqual(sideRecords(run), []);
});

test('a serve trial with a malformed commit exits 2 before it takes the lock', () => {
  const run = newRound('malformed');
  const binary = binaryOf('server-malformed', 'server build\n');
  const side = spawnSync(
    'bash',
    [STUB_KIT_SIDE, '--serve', 'not-a-sha', binary, '--', MEASURE, 'bad', '0'],
    { env: sideEnv({ CHARLIEBOT_RELEASE_RUN_DIR: run }), encoding: 'utf8' },
  );
  assert.equal(side.status, 2);
  assert.deepEqual(sideRecords(run), []);
});

test('a side that waits out the bench lock leaves a record with exit 75 and no binary digest', async () => {
  const release = await holdLock();
  try {
    const run = newRound('timed-out');
    const binary = binaryOf('server-timed-out', 'server build\n');
    const side = runSide({
      run,
      binary,
      label: 'timed-out',
      status: 0,
      env: { IMPROVE_TRIAL_LOCK_WAIT_SECONDS: '1' },
    });
    assert.equal(side.status, 75, side.stderr);
    const [record] = sideRecords(run).map(recordFields);
    assert.equal(record.exit_status, '75');
    assert.equal(record.binary_sha256, undefined);
  } finally {
    await release();
  }
});

test('the record check passes a complete record for a ready and for a draft pull request', () => {
  const run = newRound('complete');
  const binary = binaryOf('server-complete', 'server build\n');
  assert.equal(runSide({ run, binary, label: 'complete', status: 0 }).status, 0);
  const [name] = sideRecords(run).map((file) => path.basename(file));
  assert.equal(checkBody(run, [name], 0).status, 0);
  assert.equal(checkBody(run, [name], 1).status, 0);
});

test('the record check refuses a cited record that is missing', () => {
  const run = newRound('missing');
  const binary = binaryOf('server-missing', 'server build\n');
  assert.equal(runSide({ run, binary, label: 'present', status: 0 }).status, 0);
  const side = checkBody(run, ['side-record-19700101T000000Z-zzzzzz'], 0);
  assert.equal(side.status, 1);
  assert.match(side.stderr, /the cited side record is missing/);
});

test('the record check refuses a cited record whose raw output location is empty', () => {
  const run = newRound('empty-output');
  const binary = binaryOf('server-empty', 'server build\n');
  assert.equal(runSide({ run, binary, label: 'emptied', status: 0 }).status, 0);
  const [record] = sideRecords(run);
  fs.rmSync(recordFields(record).output, { recursive: true });
  fs.mkdirSync(recordFields(record).output);
  const side = checkBody(run, [path.basename(record)], 0);
  assert.equal(side.status, 1);
  assert.match(side.stderr, /the raw output location is empty/);
});

test('the record check refuses a side record that did not end', () => {
  const run = newRound('killed');
  const binary = binaryOf('server-killed', 'server build\n');
  assert.equal(runSide({ run, binary, label: 'killed', status: 0 }).status, 0);
  const [record] = sideRecords(run);
  const kept = fs.readFileSync(record, 'utf8').split('\n').filter((line) => !line.startsWith('exit_status='));
  fs.writeFileSync(record, kept.join('\n'));
  const side = checkBody(run, [path.basename(record)], 0);
  assert.equal(side.status, 1);
  assert.match(side.stderr, /the side did not end/);
});

test('the record check refuses a cited record of a side that exited non-zero', () => {
  const run = newRound('failed');
  const binary = binaryOf('server-failed', 'server build\n');
  assert.equal(runSide({ run, binary, label: 'failed', status: 4 }).status, 4);
  const [record] = sideRecords(run);
  const side = checkBody(run, [path.basename(record)], 0);
  assert.equal(side.status, 1);
  assert.match(side.stderr, /the side exited 4/);
});

// writeFirstScreenVerdict: the judge's timeline in a side's output directory, one size per verdict, as
// ux-first-screen.mjs writes it. A null verdict stands for a size the judge did not finish.
function writeFirstScreenVerdict(record, verdicts) {
  const sizes = verdicts.map((verdict, index) => ({ size: `${800 + index}x900`, verdict }));
  const timeline = { view: '/?session=x', quiet_ms: 3000, bound_ms: 30000, sizes };
  fs.writeFileSync(
    path.join(recordFields(record).output, 'first-screen.json'),
    `${JSON.stringify(timeline, null, 2)}\n`,
  );
}

test('the record check passes a first-screen record that exited 1, once its output holds each size verdict', () => {
  const run = newRound('first-screen-finding');
  const binary = binaryOf('server-first-screen-finding', 'server build\n');
  assert.equal(runSide({ run, binary, label: 'finding', status: 1 }).status, 1);
  const [record] = sideRecords(run);
  writeFirstScreenVerdict(record, ['settled', 'finding']);
  assert.equal(checkBody(run, [path.basename(record)], 0).status, 0);
  assert.equal(checkBody(run, [path.basename(record)], 1).status, 0);
});

test('the record check refuses an exit 1 record whose output holds no complete first-screen verdict', () => {
  const run = newRound('exit-one-refused');
  const binary = binaryOf('server-exit-one-refused', 'server build\n');
  assert.equal(runSide({ run, binary, label: 'other-kind', status: 1 }).status, 1);
  const [record] = sideRecords(run);
  const none = checkBody(run, [path.basename(record)], 0);
  assert.equal(none.status, 1);
  assert.match(none.stderr, /the side exited 1 and its output holds no first-screen verdict/);
  writeFirstScreenVerdict(record, ['settled', null]);
  const partial = checkBody(run, [path.basename(record)], 0);
  assert.equal(partial.status, 1);
  assert.match(partial.stderr, /the side exited 1 and its output holds no first-screen verdict/);
});

test('the record check refuses a first-screen record that exited 2, even with a verdict in its output', () => {
  const run = newRound('first-screen-exit-two');
  const binary = binaryOf('server-first-screen-exit-two', 'server build\n');
  assert.equal(runSide({ run, binary, label: 'not-run', status: 2 }).status, 2);
  const [record] = sideRecords(run);
  writeFirstScreenVerdict(record, ['settled']);
  const side = checkBody(run, [path.basename(record)], 0);
  assert.equal(side.status, 1);
  assert.match(side.stderr, /the side exited 2/);
});

test('the record check refuses a timed-out record, which has no binary digest', async () => {
  const release = await holdLock();
  try {
    const run = newRound('timed-out-check');
    const binary = binaryOf('server-timed-out-check', 'server build\n');
    runSide({ run, binary, label: 'timed-out', status: 0, env: { IMPROVE_TRIAL_LOCK_WAIT_SECONDS: '1' } });
    const [record] = sideRecords(run);
    const side = checkBody(run, [path.basename(record)], 0);
    assert.equal(side.status, 1);
    assert.match(side.stderr, /no binary_sha256/);
  } finally {
    await release();
  }
});

test('a ready body names a record when the round directory holds one, and a draft body may name none', () => {
  const run = newRound('names');
  const binary = binaryOf('server-names', 'server build\n');
  assert.equal(runSide({ run, binary, label: 'named', status: 0 }).status, 0);
  const ready = checkBody(run, [], 0);
  assert.equal(ready.status, 1);
  assert.match(ready.stderr, /names no side record/);
  assert.equal(checkBody(run, [], 1).status, 0);
  assert.equal(checkBody(newRound('no-records'), [], 0).status, 0);
});

test('the record check refuses a cited name that is a path rather than a record file in the round directory', () => {
  const run = newRound('path-name');
  const binary = binaryOf('server-path', 'server build\n');
  assert.equal(runSide({ run, binary, label: 'pathed', status: 0 }).status, 0);
  const [record] = sideRecords(run);
  const side = checkBody(run, [`../${path.basename(record)}`], 0);
  assert.equal(side.status, 1);
  assert.match(side.stderr, /a side-record file name in the evidence directory/);
});

test('the record check refuses each near-miss citation in draft and ready bodies, and names the form', () => {
  const run = newRound('near-miss');
  const binary = binaryOf('server-near-miss', 'server build\n');
  assert.equal(runSide({ run, binary, label: 'near', status: 0 }).status, 0);
  const [name] = sideRecords(run).map((file) => path.basename(file));
  const nearMisses = [`- Side record: ${name}`, `Side record: ${name} (after, touch)`, 'Side record:'];
  for (const line of nearMisses) {
    for (const draft of [0, 1]) {
      const side = checkBodyText(run, `${line}\n`, draft);
      assert.equal(side.status, 1, `${line} with draft ${draft}`);
      assert.ok(side.stderr.includes(`"${line}"`), side.stderr);
      assert.ok(side.stderr.includes(ACCEPTED_FORM), side.stderr);
    }
    const withoutDir = checkBodyText('', `${line}\n`, 0);
    assert.equal(withoutDir.status, 1, `${line} without --evidence-dir`);
    assert.ok(withoutDir.stderr.includes(ACCEPTED_FORM), withoutDir.stderr);
  }
});

test('pr-create refuses a body that cites an incomplete record, and gh is not called', () => {
  const run = newRound('post-refuse');
  const binary = binaryOf('server-post-refuse', 'server build\n');
  assert.equal(runSide({ run, binary, label: 'posted', status: 0 }).status, 0);
  const [record] = sideRecords(run);
  const kept = fs.readFileSync(record, 'utf8').split('\n').filter((line) => !line.startsWith('exit_status='));
  fs.writeFileSync(record, kept.join('\n'));
  const body = writeFile('pr-body-refuse.md', `## Evidence\n\nSide record: ${path.basename(record)}\n`);
  const args = [
    'pr-create', '--title', 'change', '--body-file', body, '--evidence-dir', run, '--base', 'main', '--head', 'b',
  ];
  const result = post(args);
  assert.equal(result.status, 2);
  assert.deepEqual(result.calls, []);
});

test('pr-create sends gh the call without the --evidence-dir argument', () => {
  const run = newRound('post-send');
  const binary = binaryOf('server-post-send', 'server build\n');
  assert.equal(runSide({ run, binary, label: 'sent', status: 0 }).status, 0);
  const [record] = sideRecords(run);
  const body = writeFile('pr-body-send.md', `## Evidence\n\nSide record: ${path.basename(record)}\n`);
  const args = [
    'pr-create', '--title', 'change', '--body-file', body, '--evidence-dir', run, '--base', 'main', '--head', 'b',
  ];
  const result = post(args);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.calls.filter((call) => call.startsWith('pr create --title change ')).length, 1);
  assert.equal(result.calls.filter((call) => call.includes('--evidence-dir')).length, 0);
});

test('pr-create accepts a body that carries generator-attribution lines', () => {
  const run = newRound('post-attribution');
  const binary = binaryOf('server-post-attribution', 'server build\n');
  assert.equal(runSide({ run, binary, label: 'attributed', status: 0 }).status, 0);
  const [record] = sideRecords(run);
  // The forms are incident fixtures, not required ones: a backend's own notices pass the body checks.
  const body = writeFile(
    'pr-body-attribution.md',
    `## Evidence\n\nSide record: ${path.basename(record)}\n\n` +
      'Generated with [Devin](https://devin.ai)\n\n' +
      'Co-Authored-By: Devin <158243242+devin-ai-integration[bot]@users.noreply.github.com>\n' +
      'Co-Authored-By: Claude Haiku 5.5 <noreply@anthropic.com>\n',
  );
  const args = [
    'pr-create', '--title', 'change', '--body-file', body, '--evidence-dir', run, '--base', 'main', '--head', 'b',
  ];
  const result = post(args);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.calls.filter((call) => call.startsWith('pr create --title change ')).length, 1);
});

test('a draft pr-create sends without a cited record', () => {
  const run = newRound('post-draft');
  const binary = binaryOf('server-post-draft', 'server build\n');
  assert.equal(runSide({ run, binary, label: 'pending', status: 0 }).status, 0);
  const body = writeFile('pr-body-draft.md', '## Evidence\n\nPoor-network rows pending.\n');
  const args = ['pr-create', '--title', 'change', '--body-file', body, '--evidence-dir', run, '--draft'];
  const result = post([...args, '--base', 'main', '--head', 'b']);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.calls.filter((call) => call.includes('--draft')).length, 1);
});

test('pr-create refuses a draft body whose citation has a list marker, and gh is not called', () => {
  const run = newRound('post-list-marked');
  const binary = binaryOf('server-post-list-marked', 'server build\n');
  assert.equal(runSide({ run, binary, label: 'listed', status: 0 }).status, 0);
  const [record] = sideRecords(run);
  const body = writeFile('pr-body-list-marked.md', `## Evidence\n\n- Side record: ${path.basename(record)}\n`);
  const args = [
    'pr-create', '--title', 'change', '--body-file', body, '--evidence-dir', run, '--base', 'main', '--head', 'b',
  ];
  const result = post([...args, '--draft']);
  assert.equal(result.status, 2);
  assert.ok(result.stderr.includes(ACCEPTED_FORM), result.stderr);
  assert.deepEqual(result.calls, []);
});

test('pr-merge refuses a ready body that names no record while the round directory holds one', () => {
  const run = newRound('merge-names');
  const binary = binaryOf('server-merge-names', 'server build\n');
  assert.equal(runSide({ run, binary, label: 'merged', status: 0 }).status, 0);
  const result = post(['pr-merge', '--evidence-dir', run, '7'], '## Evidence\n\nNo record named.\n');
  assert.equal(result.status, 2);
  assert.match(result.stderr, /names no side record/);
  assert.equal(result.calls.filter((call) => call.startsWith('pr merge')).length, 0);
});

test('pr-merge refuses a body that cites a missing record', () => {
  const run = newRound('merge-missing');
  const body = '## Evidence\n\nSide record: side-record-19700101T000000Z-zzzzzz\n';
  const result = post(['pr-merge', '--evidence-dir', run, '7'], body);
  assert.equal(result.status, 2);
  assert.match(result.stderr, /the cited side record is missing/);
  assert.equal(result.calls.filter((call) => call.startsWith('pr merge')).length, 0);
});

test('pr-merge without --evidence-dir refuses a body that cites a side record, and merges nothing', () => {
  const body = '## Evidence\n\nSide record: side-record-19700101T000000Z-zzzzzz\n';
  const result = post(['pr-merge', '7'], body);
  assert.equal(result.status, 2);
  assert.match(result.stderr, /needs --evidence-dir/);
  assert.equal(result.calls.filter((call) => call.startsWith('pr merge')).length, 0);
});

// A review record that pr-merge names. It is not a pre-review record, so the merge reads it as the review's record.
const REVIEW_RECORD = writeFile('review-record-round.ndjson', '{"type":"assistant"}\n');

test('pr-merge checks its review record with the review backend type that the round launch names', () => {
  const result = post(['pr-merge', '--review-record', REVIEW_RECORD, '7'], '## Evidence\n\nNo screenshot named.\n');
  assert.equal(result.checks.length, 1, result.stderr);
  assert.ok(
    result.checks[0].includes(`--review-record ${REVIEW_RECORD} --review-backend codex`),
    result.checks[0],
  );
});

test('pr-merge points CODEX_HOME at the kept review-codex directory when one is in the evidence directory', () => {
  const evidence = newRound('evidence-codex');
  fs.mkdirSync(path.join(evidence, 'review-codex', 'sessions'), { recursive: true });
  const result = post(
    ['pr-merge', '--evidence-dir', evidence, '--review-record', REVIEW_RECORD, '7'],
    '## Evidence\n\nNo screenshot named.\n',
  );
  assert.equal(result.checks.length, 1, result.stderr);
  assert.ok(
    result.checks[0].startsWith(`CODEX_HOME=${path.join(evidence, 'review-codex')} `),
    result.checks[0],
  );
});

test('pr-merge refuses a review record when the round launch names no review backend, and checks nothing', () => {
  const launch = newRound('launch-no-review');
  for (const name of ['inflight-files.txt', 'repository']) {
    fs.copyFileSync(path.join(LAUNCH, name), path.join(launch, name));
  }
  const result = post(
    ['pr-merge', '--review-record', REVIEW_RECORD, '7'],
    '## Evidence\n\nNo screenshot named.\n',
    { IMPROVE_LAUNCH_DIR: launch },
  );
  assert.equal(result.status, 2);
  assert.match(result.stderr, /the review launch record .*review\/option\.json is missing/);
  assert.deepEqual(result.checks, []);
  assert.equal(result.calls.filter((call) => call.startsWith('pr merge')).length, 0);
});

test('pr-create without --evidence-dir sends a body that cites no record', () => {
  const body = writeFile('pr-body-nodir.md', '## Evidence\n\nNo timing figure.\n');
  const result = post(['pr-create', '--title', 'change', '--body-file', body, '--base', 'main', '--head', 'b']);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.calls.filter((call) => call.startsWith('pr create --title change ')).length, 1);
});

test('pr-create without --evidence-dir refuses a body that cites a side record, and gh is not called', () => {
  const body = writeFile('pr-body-nodir-cite.md', '## Evidence\n\nSide record: side-record-19700101T000000Z-zzzzzz\n');
  const result = post(['pr-create', '--title', 'change', '--body-file', body, '--base', 'main', '--head', 'b']);
  assert.equal(result.status, 2);
  assert.match(result.stderr, /needs --evidence-dir/);
  assert.deepEqual(result.calls, []);
});

// The poor-network run citations below name a run that dev/poor-network/run.sh writes. The before side records its
// commit in `commit`. The after side records a tree label in `commit` and its commit in `harnessCommit`, which the check
// accepts only when the label's tree matches `harnessTree`. The evidence directory holds the run's files under
// extra/poor-network-rows/<run id>/.
const NETWORK_RUN = '20261203T021711Z';
const AFTER_COMMIT = 'abcdef0123456789abcdef0123456789abcdef01';
const RUN_SIDES = {
  before: { side: 'before', commit: COMMIT, harnessCommit: 'e'.repeat(40) },
  after: {
    side: 'after',
    commit: `tree ${'1'.repeat(40)}`,
    harnessCommit: AFTER_COMMIT,
    harnessTree: '1'.repeat(40),
  },
};
const ACCEPTED_RUN_FORM = 'Poor-network run: <run id> <before or after> <full commit sha>';

// writeNetworkRun: write the JSON of each named side of one poor-network run under the evidence directory.
function writeNetworkRun(evidence, runId, sides, records = RUN_SIDES) {
  const dir = path.join(evidence, 'extra', 'poor-network-rows', runId);
  fs.mkdirSync(dir, { recursive: true });
  for (const side of sides) {
    fs.writeFileSync(path.join(dir, `${side}.json`), `${JSON.stringify(records[side])}\n`);
  }
}

test('the record check passes a poor-network run line whose side file records the cited commit', () => {
  const evidence = newRound('network-complete');
  writeNetworkRun(evidence, NETWORK_RUN, ['before', 'after']);
  const body = [
    `Poor-network run: ${NETWORK_RUN} before ${COMMIT}`,
    `Poor-network run: ${NETWORK_RUN} after ${AFTER_COMMIT}`,
  ].join('\n');
  assert.equal(checkBodyText(evidence, `${body}\n`, 0).status, 0);
  assert.equal(checkBodyText(evidence, `${body}\n`, 1).status, 0);
});

test('the record check refuses a poor-network run line whose run files are absent, and names the line', () => {
  const evidence = newRound('network-absent');
  const line = `Poor-network run: ${NETWORK_RUN} before ${COMMIT}`;
  const noRun = checkBodyText(evidence, `${line}\n`, 0);
  assert.equal(noRun.status, 1);
  assert.ok(noRun.stderr.includes(`"${line}"`), noRun.stderr);
  assert.match(noRun.stderr, /cites run files that are absent/);
  writeNetworkRun(evidence, NETWORK_RUN, ['after']);
  const noSide = checkBodyText(evidence, `${line}\n`, 0);
  assert.equal(noSide.status, 1);
  assert.ok(noSide.stderr.includes(`"${line}"`), noSide.stderr);
  assert.match(noSide.stderr, /cites run files that are absent/);
});

test('the record check refuses a poor-network run line whose commit differs from its side file', () => {
  const evidence = newRound('network-mismatch');
  writeNetworkRun(evidence, NETWORK_RUN, ['before', 'after']);
  const wrong = [
    `Poor-network run: ${NETWORK_RUN} before ${AFTER_COMMIT}`,
    `Poor-network run: ${NETWORK_RUN} after ${COMMIT}`,
  ];
  for (const line of wrong) {
    const result = checkBodyText(evidence, `${line}\n`, 0);
    assert.equal(result.status, 1, line);
    assert.ok(result.stderr.includes(`"${line}"`), result.stderr);
    assert.match(result.stderr, /names commit .* but .* records/);
  }
});

test('the record check refuses a stored-reference after side without a measured commit', () => {
  const evidence = newRound('network-stored-after');
  const records = {
    ...RUN_SIDES,
    after: { ...RUN_SIDES.after, commit: `${COMMIT} + change 123456789abc` },
  };
  writeNetworkRun(evidence, NETWORK_RUN, ['after'], records);
  const line = `Poor-network run: ${NETWORK_RUN} after ${AFTER_COMMIT}`;
  const result = checkBodyText(evidence, `${line}\n`, 0);
  assert.equal(result.status, 1);
  assert.ok(result.stderr.includes(`"${line}"`), result.stderr);
  assert.match(result.stderr, /does not record a full measured commit for the after side/);
});

test('the record check refuses each near-miss poor-network run line, and names the form', () => {
  const evidence = newRound('network-near-miss');
  writeNetworkRun(evidence, NETWORK_RUN, ['before']);
  const nearMisses = [
    `- Poor-network run: ${NETWORK_RUN} before ${COMMIT}`,
    `Poor-network run: ${NETWORK_RUN} before ${COMMIT} (touch)`,
    `Poor-network run: ${NETWORK_RUN} before ${COMMIT.slice(0, 12)}`,
    `Poor-network run: ../${NETWORK_RUN} before ${COMMIT}`,
    `Poor-network run: ${NETWORK_RUN} during ${COMMIT}`,
    'Poor-network run:',
  ];
  for (const line of nearMisses) {
    for (const draft of [0, 1]) {
      const result = checkBodyText(evidence, `${line}\n`, draft);
      assert.equal(result.status, 1, `${line} with draft ${draft}`);
      assert.ok(result.stderr.includes(`"${line}"`), result.stderr);
      assert.ok(result.stderr.includes(ACCEPTED_RUN_FORM), result.stderr);
    }
  }
});

test('the record check refuses a poor-network run line without --evidence-dir', () => {
  const result = checkBodyText('', `Poor-network run: ${NETWORK_RUN} before ${COMMIT}\n`, 0);
  assert.equal(result.status, 1);
  assert.match(result.stderr, /a side record or a poor-network run, which needs --evidence-dir/);
});

test('pr-merge refuses a body whose poor-network run line names a commit its side file does not record', () => {
  const evidence = newRound('merge-network');
  writeNetworkRun(evidence, NETWORK_RUN, ['before', 'after']);
  const line = `Poor-network run: ${NETWORK_RUN} before ${AFTER_COMMIT}`;
  const result = post(['pr-merge', '--evidence-dir', evidence, '7'], `## Evidence\n\n${line}\n`);
  assert.equal(result.status, 2);
  assert.ok(result.stderr.includes(`"${line}"`), result.stderr);
  assert.match(result.stderr, /names commit/);
  assert.equal(result.calls.filter((call) => call.startsWith('pr merge')).length, 0);
});
