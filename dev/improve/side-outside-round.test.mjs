// Tests of the one kit entry that runs a trial side outside a round (dev/improve/side-outside-round.sh): each required
// input refuses by name with exit 2 before anything starts, and a run on a host other than the round host refuses, and so
// does a live kit without its trial script. Also
// tests of the side environment's owner (dev/improve/side-env.sh): it exports the values its callers pass, composes the
// PATH in order, and refuses an incomplete set by name. The round's own environment is pinned by the improve_remote
// golden, which a round run produces, not by this file.
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const IMPROVE_DIR = path.dirname(fileURLToPath(import.meta.url));
const ENTRY = path.join(IMPROVE_DIR, 'side-outside-round.sh');
const SIDE_ENV = path.join(IMPROVE_DIR, 'side-env.sh');

// The commands that start a lock, a build or a trial. Each stub records its call and fails; a refused run records none.
const STARTERS = ['flock', 'setsid', 'systemd-run', 'nice', 'install', 'git', 'cargo'];

const TREE_COMMIT = '7a13ca1072243a5c21759a4ca8259a576f5f9783';
const PROBE_ANSWER =
  '{"option":{"id":"synthetic-probe","label":"Synthetic probe","type":"charlie-code",'
  + '"model":"synthetic-probe-model","api_base":"https://probe.example/v1"}}\n';

// A temp HOME whose round host directories are absent, so the entry's host check refuses there. Each case makes its
// own fixture paths under it; no case touches the real home or the round host's state.
function fixture() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'side-outside-round-'));
  const seed = path.join(root, 'seed');
  fs.mkdirSync(seed, { recursive: true });
  fs.writeFileSync(path.join(seed, 'manifest.json'), '{}\n');
  const probe = path.join(root, 'probe-answer.json');
  fs.writeFileSync(probe, PROBE_ANSWER);
  const stubs = path.join(root, 'stubs');
  fs.mkdirSync(stubs);
  for (const name of STARTERS) {
    const stub = path.join(stubs, name);
    fs.writeFileSync(stub, `#!/bin/sh\nprintf '%s %s\\n' ${name} "$*" >>"$SIDE_STUB_LOG"\nexit 99\n`);
    fs.chmodSync(stub, 0o755);
  }
  return {
    root,
    home: path.join(root, 'home'),
    seed,
    probe,
    stubs,
    log: path.join(root, 'stub-calls.log'),
    origin: 'https://github.com/synthetic-owner/synthetic-repo.git',
    out: path.join(root, 'timeline.json'),
    evidence: path.join(root, 'evidence'),
  };
}

function cleanup(f) {
  fs.rmSync(f.root, { recursive: true, force: true });
}

// Runs the entry with a clean environment: HOME, the starter stubs and the system PATH, as a plain non-interactive shell
// gives it, plus any variables the case names.
function runEntry(f, args, env = {}) {
  return spawnSync('bash', [ENTRY, ...args], {
    env: {
      HOME: f.home,
      PATH: `${f.stubs}:/usr/local/bin:/usr/bin:/bin`,
      SIDE_STUB_LOG: f.log,
      ...env,
    },
    encoding: 'utf8',
  });
}

// Runs a body of shell after sourcing the owner, with the given positional arguments and a clean environment.
function runOwner(f, body, args = [], env = {}) {
  return spawnSync('bash', ['-c', `source "$1" || exit 1\n${body}`, 'owner', SIDE_ENV, ...args], {
    env: { HOME: f.home, PATH: '/usr/local/bin:/usr/bin:/bin', ...env },
    encoding: 'utf8',
  });
}

function baseArgs(f, side, extra = []) {
  return [
    '--side', side,
    '--tree-commit', TREE_COMMIT,
    '--seed-home', f.seed,
    '--probe-answer', f.probe,
    '--origin', f.origin,
    ...extra,
  ];
}

// A refused run starts nothing: no starter command ran, and no directory, lock or output file was made.
function assertNothingStarted(f) {
  const calls = fs.existsSync(f.log) ? fs.readFileSync(f.log, 'utf8') : '';
  assert.equal(calls, '', `a command started on a refused run:\n${calls}`);
  assert.equal(fs.existsSync(f.home), false, 'a refused run made the round home or the outside-round root');
  assert.equal(fs.existsSync(f.evidence), false, 'a refused run made the evidence directory');
  assert.equal(fs.existsSync(f.out), false, 'a refused run wrote the timeline file');
}

function assertRefused(f, args, named, env = {}) {
  const run = runEntry(f, args, env);
  assert.equal(run.status, 2, `want exit 2, got ${run.status}: ${run.stderr}`);
  assert.ok(run.stderr.includes(named), `the refusal does not name ${named}: ${run.stderr}`);
  assertNothingStarted(f);
}

function withoutOption(args, option) {
  const index = args.indexOf(option);
  return [...args.slice(0, index), ...args.slice(index + 2)];
}

const firstScreen = () => ['--sender', 'sender-session', '--view', '/?session=view-session'];

test('the entry refuses a missing or wrong required input by name with exit 2, and starts nothing', () => {
  const f = fixture();
  try {
    assertRefused(f, [], '--side');

    // A side name outside the closed set refuses, with the side's own name in the message.
    assertRefused(f, ['--side', 'not-a-side'], 'not-a-side');

    // The tree commit must be given and must be a full lowercase sha.
    assertRefused(f, withoutOption(baseArgs(f, 'page-load', ['--label', 'after']), '--tree-commit'), '--tree-commit');
    let args = baseArgs(f, 'page-load', ['--label', 'after']);
    args[args.indexOf(TREE_COMMIT)] = '7a13ca1';
    assertRefused(f, args, '--tree-commit');
    args[args.indexOf('7a13ca1')] = 'A'.repeat(40);
    assertRefused(f, args, '--tree-commit');

    // The seed home must be an absolute existing mock home.
    args = baseArgs(f, 'page-load', ['--label', 'after']);
    args[args.indexOf(f.seed)] = 'seed-relative';
    assertRefused(f, args, '--seed-home');
    args[args.indexOf('seed-relative')] = path.join(f.root, 'missing-seed');
    assertRefused(f, args, 'seed home is missing');
    const noManifest = path.join(f.root, 'no-manifest');
    fs.mkdirSync(noManifest);
    args[args.indexOf(path.join(f.root, 'missing-seed'))] = noManifest;
    assertRefused(f, args, 'manifest.json');

    // The probe answer must be a readable absolute file.
    assertRefused(f, withoutOption(baseArgs(f, 'page-load', ['--label', 'after']), '--probe-answer'), '--probe-answer');
    args = baseArgs(f, 'page-load', ['--label', 'after']);
    args[args.indexOf(f.probe)] = path.join(f.root, 'nope');
    assertRefused(f, args, 'not readable');

    // The origin must be named; a default origin would hide a wrong tree source.
    assertRefused(f, withoutOption(baseArgs(f, 'page-load', ['--label', 'after']), '--origin'), '--origin');

    // The scratch root, when the caller names one, must be an absolute path to a writable directory: the default is
    // /tmp, and an empty value is not a default.
    assertRefused(f, baseArgs(f, 'page-load', ['--label', 'after']), 'IMPROVE_SCRATCH_ROOT is not an absolute path',
      { IMPROVE_SCRATCH_ROOT: 'scratch-relative' });
    assertRefused(f, baseArgs(f, 'page-load', ['--label', 'after']), 'names a missing or unwritable directory',
      { IMPROVE_SCRATCH_ROOT: path.join(f.root, 'missing-scratch') });

    // Each side's own inputs are required.
    assertRefused(f, baseArgs(f, 'screenshot', ['--view', '/?session=x', '--evidence-dir', f.evidence]), '--label');
    assertRefused(f, baseArgs(f, 'screenshot', ['--label', 'before', '--evidence-dir', f.evidence]), '--view');
    assertRefused(f, baseArgs(f, 'screenshot', ['--label', 'before', '--view', '/?session=x']), '--evidence-dir');
    assertRefused(f, baseArgs(f, 'first-screen', ['--view', '/?session=x']), '--sender');
    assertRefused(f, baseArgs(f, 'first-screen', ['--sender', 's']), '--view');
    // The timeline has no caller-chosen file: the side writes it into its output, so --out is an unknown option.
    assertRefused(f, baseArgs(f, 'first-screen', [...firstScreen(), '--out', f.out]), 'unknown option: --out');
    assertRefused(f, baseArgs(f, 'page-load'), '--label');
    assertRefused(f, baseArgs(f, 'click'), '--side click');

    // An option with no value and an unknown option refuse by name too.
    assertRefused(f, baseArgs(f, 'page-load', ['--label']), '--label');
    assertRefused(f, [...baseArgs(f, 'page-load', ['--label', 'after']), '--not-an-option'], '--not-an-option');
  } finally {
    cleanup(f);
  }
});

test('the entry refuses to run on a host other than the round host, and starts nothing', () => {
  const f = fixture();
  try {
    // Every input is valid; only the host is wrong, because this temp HOME holds no round profile home.
    const run = runEntry(f, baseArgs(f, 'first-screen', firstScreen()));
    assert.equal(run.status, 2, `want exit 2, got ${run.status}: ${run.stderr}`);
    assert.match(run.stderr, /improve round host/, run.stderr);
    assertNothingStarted(f);
  } finally {
    cleanup(f);
  }
});

const LIVE_REVISION = '0123456789abcdef0123456789abcdef01234567';

// The round host under the fixture's HOME: the round profile home with its leak patterns file, and the live revision's
// charliebot link and kit. The kit holds the files the entry checks before its kit check, and not scripts/release/trial.sh.
function roundHost(f) {
  const runner = path.join(f.home, 'improve', 'runner');
  const bin = path.join(runner, 'bin');
  const liveDir = path.join(bin, LIVE_REVISION);
  fs.mkdirSync(path.join(f.home, 'improve', 'home'), { recursive: true });
  fs.writeFileSync(path.join(f.home, 'improve', 'home', 'skills_leak_patterns.local.txt'), '');
  fs.mkdirSync(bin, { recursive: true });
  fs.writeFileSync(path.join(bin, `charliebot-${LIVE_REVISION}`), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  fs.symlinkSync(`charliebot-${LIVE_REVISION}`, path.join(bin, 'charliebot'));
  fs.mkdirSync(liveDir);
  fs.symlinkSync(`../charliebot-${LIVE_REVISION}`, path.join(liveDir, 'charliebot'));
  fs.mkdirSync(path.join(liveDir, 'kit', 'dev', 'improve'), { recursive: true });
  fs.writeFileSync(path.join(liveDir, 'kit', 'dev', 'improve', 'github-post.sh'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  fs.writeFileSync(path.join(liveDir, 'kit', 'dev', 'improve', 'trial-side.sh'), '');
  return path.join(liveDir, 'kit', 'scripts', 'release', 'trial.sh');
}

test('the entry refuses a live kit without scripts/release/trial.sh by name with exit 2, and starts nothing', () => {
  const f = fixture();
  try {
    const trial = roundHost(f);
    const run = runEntry(f, baseArgs(f, 'first-screen', firstScreen()));
    assert.equal(run.status, 2, `want exit 2, got ${run.status}: ${run.stderr}`);
    assert.ok(run.stderr.includes(`has no trial.sh: ${trial}`), `the refusal does not name ${trial}: ${run.stderr}`);
    const calls = fs.existsSync(f.log) ? fs.readFileSync(f.log, 'utf8') : '';
    assert.equal(calls, '', `a command started on a refused run:\n${calls}`);
    assert.equal(fs.existsSync(f.out), false, 'a refused run wrote the timeline file');
  } finally {
    cleanup(f);
  }
});

const FLOOR_KB = 25000 * 1024;

// A round host on which a side passes every check: the pinned tree is prebuilt, so nothing is cloned or built, and a
// stub trial-side.sh stands for the trial. The side composes its own PATH, so the later steps' stubs sit under HOME.
function readyHost(f, { availableKb = FLOOR_KB, trialSide = 'exit 0', scopeResult = 'success' } = {}) {
  roundHost(f);
  const put = (file, body) => {
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, `#!/usr/bin/env bash\n${body}\n`, { mode: 0o755 });
  };
  const liveDir = path.join(f.home, 'improve', 'runner', 'bin', LIVE_REVISION);
  const kit = path.join(liveDir, 'kit');
  put(path.join(kit, 'scripts', 'release', 'trial.sh'), '');
  put(path.join(kit, 'scripts', 'home-paths.sh'), '');
  put(path.join(kit, 'dev', 'improve', 'trial-side.sh'), `printf '%s\\n' "$*" >"\${HOME}/trial-args"\n${trialSide}`);
  fs.mkdirSync(path.join(liveDir, 'skills'));
  put(path.join(f.home, '.cache', 'ms-playwright', 'chromium-1248', 'chrome-linux-x64', 'chrome'), '');
  const root = path.join(f.home, 'improve', 'outside-round');
  fs.mkdirSync(path.join(root, 'repo.git'), { recursive: true });
  fs.mkdirSync(path.join(root, 'trees', TREE_COMMIT), { recursive: true });
  const build = path.join(root, 'build', TREE_COMMIT);
  for (const name of ['charliebot-server', 'charliebot', 'mock-home']) put(path.join(build, name), '');
  fs.writeFileSync(path.join(build, 'charliebot-server.source-commit'), `${TREE_COMMIT}\n`);

  const bin = path.join(f.home, '.local', 'bin');
  for (const name of ['charlie-code', 'mock-home', 'node', 'ss', 'pgrep', 'cargo', 'flock']) put(path.join(bin, name), '');
  put(path.join(bin, 'git'), `[[ " $* " != *" rev-parse "* ]] || echo ${TREE_COMMIT}`);
  put(path.join(bin, 'systemd-run'),
    'printf \'%s\\n\' "$@" >"${HOME}/scope-args"\nwhile [[ $1 != -- ]]; do shift; done\nshift\nexec "$@"');
  put(path.join(bin, 'systemctl'), `printf 'LoadState=loaded\\nActiveState=inactive\\nResult=${scopeResult}\\n'`);
  const meminfo = availableKb === null ? 'exit 1' : `echo 'MemAvailable:   ${availableKb} kB'; exit 0`;
  put(path.join(bin, 'cat'), `[[ $* != '-- /proc/meminfo' ]] || { ${meminfo}; }\nexec /bin/cat "$@"`);
}

const pageLoad = (f) => baseArgs(f, 'page-load', ['--label', 'after']);
const recorded = (f, name) => path.join(f.home, name);

test('below the memory floor exits 10, an unreadable reading exits 3, and neither starts anything', () => {
  for (const [availableKb, status, said] of [
    [FLOOR_KB - 1, 10, /^capacity-skip: .* MemAvailable 24999 MiB, below the fixed floor of 25000 MiB/],
    [null, 3, /cannot read \/proc\/meminfo/],
    ['unknown', 3, /cannot parse MemAvailable/],
  ]) {
    const f = fixture();
    try {
      readyHost(f, { availableKb });
      const run = runEntry(f, pageLoad(f));
      assert.equal(run.status, status, run.stderr);
      assert.match(run.stderr, said);
      assert.equal(run.stderr.includes('capacity-skip'), status === 10, run.stderr);
      assert.equal(fs.existsSync(f.log), false, 'a skipped side started a command');
      for (const made of ['scope-args', 'trial-args', 'improve/outside-round/runs', 'improve/outside-round/setup.lock']) {
        assert.equal(fs.existsSync(recorded(f, made)), false, `a skipped side made ${made}`);
      }
    } finally {
      cleanup(f);
    }
  }
});

test('at the floor the trial runs in the capped scope with its own server scope, and its status passes through', () => {
  const f = fixture();
  try {
    readyHost(f, { trialSide: 'exit 7' });
    const run = runEntry(f, pageLoad(f));
    assert.equal(run.status, 7, run.stderr);
    const scope = fs.readFileSync(recorded(f, 'scope-args'), 'utf8').split('\n');
    for (const arg of ['--scope', 'MemoryMax=16G', 'MemorySwapMax=0']) assert.ok(scope.includes(arg), `${arg}: ${scope}`);
    const trial = fs.readFileSync(recorded(f, 'trial-args'), 'utf8');
    assert.match(trial, /^--serve --seed-home /);
    assert.equal(trial.includes('--in-caller-scope'), false, trial);
    assert.equal(run.stderr.includes('oom-kill'), false, run.stderr);
  } finally {
    cleanup(f);
  }
});

test('a scope that an OOM kill ended fails the entry and is named with its cap', () => {
  const f = fixture();
  try {
    readyHost(f, { scopeResult: 'oom-kill' });
    const run = runEntry(f, pageLoad(f));
    assert.equal(run.status, 1, run.stderr);
    assert.match(run.stderr, /side-outside-round-\S+\.scope ended with result oom-kill under MemoryMax=16G/);
  } finally {
    cleanup(f);
  }
});

test('SIGTERM to the entry reaches the trial side, and the entry exits with its status', async () => {
  const f = fixture();
  try {
    readyHost(f, { trialSide: "trap 'exit 43' TERM\necho ready\nfor _ in {1..100}; do sleep 0.02; done" });
    const child = spawn('bash', [ENTRY, ...pageLoad(f)], {
      env: { HOME: f.home, PATH: `${f.stubs}:/usr/local/bin:/usr/bin:/bin`, SIDE_STUB_LOG: f.log },
      stdio: ['ignore', 'pipe', 'ignore'],
    });
    child.stdout.once('data', () => child.kill('SIGTERM'));
    const status = await new Promise((resolve) => child.on('close', resolve));
    assert.equal(status, 43);
  } finally {
    cleanup(f);
  }
});

test('the owner exports the launch values and then the side values, and composes the PATH in the round\'s order', () => {
  const f = fixture();
  try {
    const body = [
      'side_env_export_launch home=/h repo_root=/r claude_config_dir=/c direction=ux probe_answer=/p'
        + ' runner_bin=/runner/bin launch_dir=/l repository=owner/repo || { printf "%s\\n" "$side_env_error"; exit 1; }',
      'side_env_export kit_revision=abc kit_dir=/k skills_dir=/s browser=/b path_prefix=/members:/tree'
        + ' || { printf "%s\\n" "$side_env_error"; exit 1; }',
      'printf "%s\\n" "$CHARLIEBOT_HOME" "$CHARLIEBOT_REPO_ROOT" "$CLAUDE_CONFIG_DIR" "$IMPROVE_DIRECTION"'
        + ' "$CHARLIEBOT_TRIAL_PROBE_ANSWER" "$IMPROVE_LAUNCH_DIR" "$IMPROVE_REPOSITORY" "$IMPROVE_KIT_REVISION"'
        + ' "$IMPROVE_KIT_DIR" "$IMPROVE_SKILLS_DIR" "$IMPROVE_BROWSER" "$CHROME_BIN" "$PATH"',
    ].join('\n');
    const run = runOwner(f, body);
    assert.equal(run.status, 0, run.stderr);
    assert.deepEqual(run.stdout.trimEnd().split('\n'), [
      '/h', '/r', '/c', 'ux', '/p', '/l', 'owner/repo', 'abc', '/k', '/s', '/b', '/b',
      `/members:/tree:/runner/bin:${f.home}/.local/bin:${f.home}/.cargo/bin:/usr/local/bin:/usr/bin:/bin`,
    ]);
  } finally {
    cleanup(f);
  }
});

test('the owner refuses an incomplete or unknown side environment by the missing name', () => {
  const f = fixture();
  try {
    const launch = runOwner(f, 'side_env_export_launch home=/h repo_root=/r claude_config_dir=/c direction=ux'
      + ' probe_answer= runner_bin=/b || { printf "%s\\n" "$side_env_error"; exit 1; }');
    assert.equal(launch.status, 1, launch.stderr);
    assert.match(launch.stdout, /probe_answer is empty/, launch.stdout);

    const side = runOwner(f, 'side_env_export kit_revision= kit_dir=/k skills_dir=/s browser=/b'
      + ' || { printf "%s\\n" "$side_env_error"; exit 1; }');
    assert.equal(side.status, 1, side.stderr);
    assert.match(side.stdout, /kit_revision is empty/, side.stdout);

    const unknown = runOwner(f, 'side_env_export_launch home=/h not_a_key=1 || { printf "%s\\n" "$side_env_error"; exit 1; }');
    assert.equal(unknown.status, 1, unknown.stderr);
    assert.match(unknown.stdout, /not a launch side environment key: not_a_key/, unknown.stdout);
  } finally {
    cleanup(f);
  }
});

test('the owner names the round home, the runner root and the scratch root under one home', () => {
  const f = fixture();
  try {
    const paths = runOwner(f, 'side_env_round_home /synthetic/home; side_env_runner_root /synthetic/home');
    assert.equal(paths.status, 0, paths.stderr);
    assert.deepEqual(paths.stdout.trimEnd().split('\n'), [
      '/synthetic/home/improve/home',
      '/synthetic/home/improve/runner',
    ]);

    const scratch = 'side_env_resolve_scratch_root && printf "%s\\n" "$side_env_scratch_root"'
      + ' || printf "%s\\n" "$side_env_error"';
    const unset = runOwner(f, scratch);
    assert.equal(unset.stdout.trim(), '/tmp', unset.stderr);
    const named = runOwner(f, scratch, [], { IMPROVE_SCRATCH_ROOT: f.root });
    assert.equal(named.stdout.trim(), f.root, named.stderr);
    const empty = runOwner(f, scratch, [], { IMPROVE_SCRATCH_ROOT: '' });
    assert.match(empty.stdout, /IMPROVE_SCRATCH_ROOT is not an absolute path: /, empty.stdout);
  } finally {
    cleanup(f);
  }
});

test('the owner finds one pinned browser, refuses none, and refuses two', () => {
  const f = fixture();
  try {
    const cache = path.join(f.home, '.cache', 'ms-playwright', 'chromium-1248');
    const script = 'source "$1" || exit 1; if side_env_resolve_browser "$2"; then printf "%s\\n" "$side_env_browser_path";'
      + ' else printf "error: %s\\n" "$side_env_browser_error"; exit 1; fi';
    const resolve = () => spawnSync('bash', ['-c', script, 'browser', SIDE_ENV, f.home], {
      env: { HOME: f.home, PATH: '/usr/local/bin:/usr/bin:/bin' },
      encoding: 'utf8',
    });

    const empty = resolve();
    assert.equal(empty.status, 1, empty.stdout);
    assert.match(empty.stdout, /browser is missing/, empty.stdout);

    const only = path.join(cache, 'chrome-linux-arm64', 'chrome');
    fs.mkdirSync(path.dirname(only), { recursive: true });
    fs.writeFileSync(only, '#!/bin/sh\n');
    fs.chmodSync(only, 0o755);
    const one = resolve();
    assert.equal(one.status, 0, one.stdout);
    assert.equal(one.stdout.trim(), only);

    const second = path.join(cache, 'chrome-linux-x64', 'chrome');
    fs.mkdirSync(path.dirname(second), { recursive: true });
    fs.writeFileSync(second, '#!/bin/sh\n');
    fs.chmodSync(second, 0o755);
    const two = resolve();
    assert.equal(two.status, 1, two.stdout);
    assert.match(two.stdout, /browser is ambiguous/, two.stdout);
  } finally {
    cleanup(f);
  }
});

test('the owner exports TMPDIR as the side scratch root', () => {
  const f = fixture();
  try {
    const run = runOwner(f, 'side_env_tmpdir "$2"; printf "%s\\n" "$TMPDIR"', ['/synthetic/tmp/side']);
    assert.equal(run.status, 0, run.stderr);
    assert.equal(run.stdout.trim(), '/synthetic/tmp/side');
  } finally {
    cleanup(f);
  }
});

test('the owner names the Claude config directory under the given home', () => {
  const f = fixture();
  try {
    const run = runOwner(f, 'side_env_claude_config_dir "$2"', ['/synthetic/home']);
    assert.equal(run.status, 0, run.stderr);
    assert.equal(run.stdout.trim(), '/synthetic/home/.claude-improve');
  } finally {
    cleanup(f);
  }
});
