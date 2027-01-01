#!/usr/bin/env bash
# Capture the README screenshots: four views of the web UI over fabricated demo data.
#
#   cd <repository root>
#   dev/remote-run/run.sh dev/readme-screenshots/capture.sh
#
# The trial reads a small session tree from disk. Two local processes keep the worker runs
# live until the browser finishes.
# Only Claude and Codex quota readings and context usage come from the browser driver.
# The runner supplies Chromium. README_CAPTURE_CHROME selects another executable.
set -euo pipefail

SCRIPT_PATH="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_PATH/../.." && pwd)"
readonly SCRIPT_PATH REPO_ROOT
readonly MAIN=ab10000000000001
readonly QUERY=ab10000000000002
readonly TEST=ab10000000000003
readonly LEAD_TYPE=cc-claude
readonly DESKTOP_WIDTH=1100
readonly DESKTOP_HEIGHT=860
readonly PHONE_WIDTH=375
readonly PHONE_HEIGHT=1190

resolve_chrome() {
  local candidates=()
  if [[ -n ${README_CAPTURE_CHROME:-} ]]; then
    candidates+=("$README_CAPTURE_CHROME")
  else
    [[ -z ${CHARLIEBOT_TEST_CHROME_BIN:-} ]] || candidates+=("$CHARLIEBOT_TEST_CHROME_BIN")
    candidates+=(google-chrome chromium-browser chromium)
  fi
  local candidate resolved
  for candidate in "${candidates[@]}"; do
    resolved="$(command -v -- "$candidate" 2>/dev/null || true)"
    [[ -n $resolved ]] || continue
    # A launcher stub prints an install hint instead of a version, so the version line is the probe.
    if "$resolved" --version >/dev/null 2>&1; then
      printf '%s\n' "$resolved"
      return 0
    fi
  done
  return 1
}

build_binaries() {
  local bin="$REPO_ROOT/rust/target/release"
  local missing=0 name
  for name in charliebot charliebot-server; do
    [[ -x "$bin/$name" ]] || missing=1
  done
  if (( missing )); then
    printf 'build: compiling charliebot-server and charliebot\n'
    (cd "$REPO_ROOT/rust" && cargo build --release --locked \
      -p charliebot-server -p charliebot-cli)
  fi
  for name in charliebot charliebot-server; do
    [[ -x "$bin/$name" ]] || { printf 'capture: the build produced no %s\n' "$name" >&2; return 1; }
  done
}

if [[ ${1:-} == --inner ]]; then
  source /dev/stdin <<'INNER'
set -euo pipefail
SCRATCH=$2
CHROME=$3
URL=${CHARLIEBOT_SERVE_URL:?}
AUTH=${CHARLIEBOT_SERVE_AUTH_HEADER:?}
OUT="$REPO_ROOT/docs/assets/readme"

finish_runs() {
  local record sessions="$CHARLIEBOT_HOME/sessions"
  for record in "$sessions/"{"$TEST/data/runs/$TEST-work","$QUERY/data/runs/$QUERY-review"}/metadata.json; do
    jq '.ended_at = (now | todate) | .exit_code = 0' "$record" > "$record.tmp"
    mv "$record.tmp" "$record"
  done
}
trap finish_runs EXIT

cat > "$SCRATCH/shoot.mjs" <<DRIVER
import fs from 'node:fs';
import path from 'node:path';

import { launchThrowawayChrome } from '$REPO_ROOT/dev/improve/chrome-pipe.mjs';

const [baseUrl, accessKey, outDir, mainSession, chrome] = process.argv.slice(2);
const DESKTOP = { width: $DESKTOP_WIDTH, height: $DESKTOP_HEIGHT, mobile: false };
const PHONE = { width: $PHONE_WIDTH, height: $PHONE_HEIGHT, mobile: true };

async function launchBrowser(binary) {
  // Chrome places its process-singleton socket under TMPDIR, and the trial points TMPDIR into its own
  // tree, which is too long for the socket's 108-byte path. The browser's own tmp comes back in
  // README_CAPTURE_TMPDIR — /tmp, because the snap-confined browser refuses the runner's /dev/shm
  // TMPDIR — so the profile goes there and the browser takes it as its TMPDIR.
  const shortTmp = process.env.README_CAPTURE_TMPDIR || '/tmp';
  const logPath = path.join(process.env.SHOOT_LOG || shortTmp, 'chrome.log');
  const log = fs.openSync(logPath, 'a');
  try {
    return await launchThrowawayChrome(binary, {
      profilePrefix: path.join(shortTmp, 'shoot-profile.'), extraArgs: [], output: log,
      env: { ...process.env, TMPDIR: shortTmp, TMP: shortTmp, TEMP: shortTmp }, track: () => {},
    });
  } catch (error) {
    let tail = '';
    try { tail = fs.readFileSync(logPath, 'utf8').slice(-3000); } catch (readError) { tail = \`(no browser log: \${readError.message})\`; }
    throw new Error(\`\${error.message}\n\${tail}\`);
  }
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function openPage(browser) {
  const { targetId } = await browser.cdp.send('Target.createTarget', { url: 'about:blank' });
  const { sessionId } = await browser.cdp.send('Target.attachToTarget', { targetId, flatten: true });
  const page = { cdp: browser.cdp, sessionId, targetId };
  const send = (method, params = {}) => browser.cdp.send(method, params, sessionId);
  page.send = send;
  await send('Page.enable');
  await send('Network.enable');
  await send('Network.setBypassServiceWorker', {bypass: true});
  await send('Runtime.enable');
  await send('Emulation.setDeviceMetricsOverride', { ...DESKTOP, deviceScaleFactor: 1 });
  return page;
}

async function evaluate(page, expression) {
  const result = await page.send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true });
  const failure = result.exceptionDetails;
  if (failure) throw new Error(failure.exception?.description || failure.text);
  return result.result.value;
}

async function openUrl(page, url) {
  // The page reads the access key from localStorage, and the server answers a request that carries it with the
  // login cookie, which every navigation after the first then carries.
  await page.send('Page.navigate', { url: baseUrl + '/' });
  await sleep(500);
  await evaluate(page, \`localStorage.setItem('charliebot_access_key', \${JSON.stringify(accessKey)});
    fetch('/api/auth/status', {headers: {Authorization: 'Bearer ' + \${JSON.stringify(accessKey)}}}).then(r => r.status)\`);
  const auth = await evaluate(page,
    "fetch('/api/auth/status').then(r => r.text().then(t => r.status + ' ' + t)).catch(e => 'ERR ' + e)");
  console.log(\`auth: \${auth}\`);
  await page.send('Page.navigate', { url });
  await sleep(4800);
  await waitTruthy(page, "typeof renderExtUsage === 'function'", 'quota controls');
}

async function waitTruthy(page, expression, label, timeoutMs = 10000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (await evaluate(page, expression)) return;
    await sleep(250);
  }
  throw new Error(\`the page never reached: \${label}\`);
}

const DEMO_READINGS = \`(() => {
  const reading = (provider, provider_label, utilization) => ({
    provider, provider_label, account: ' ', fetched_at: new Date().toISOString(),
    windows: [{window_minutes: 300, utilization, bar_tone: 'ok',
      resets_at: new Date(Date.now() + 7200000).toISOString()}],
  });
  renderExtUsage({
    quota: {percent: 64, tone: 'ok', next: null, unread: []},
    providers: {Claude: reading('claude', 'Claude', 36), Codex: reading('codex', 'Codex', 58)},
  });
  _setExtUsageCollapsed(false);
  renderUsageFromData({context_tokens: 84000, context_full: 200000, context_compact_at: 160000, total_cost_usd: null});
})()\`;

async function shoot(browser, name, prepare) {
  const page = await openPage(browser);
  try {
    await prepare(page);
    await evaluate(page, \`(() => {
      const groups = document.querySelectorAll('[data-sgroup-toggle-key]');
      Array.from(groups).find(el => el.innerText.includes('CHARLIEBOT') &&
        !el.nextElementSibling.classList.contains('hidden'))?.click();
      document.querySelector('#new-session-backend').value = ACTIVE_SESSION_BACKEND;
      Sidebar.expandTreeNode('$MAIN');
    })()\`);
    await waitTruthy(page, "document.querySelector('#concurrency-badge')?.dataset.running === '2'", 'two runs');
    if (!name.includes('mobile')) {
      await waitTruthy(page, "document.querySelector('[data-tree-children=$MAIN]')?.offsetHeight > 0", 'team tree');
    }
    await evaluate(page, DEMO_READINGS);
    await waitTruthy(page, \`Array.from(document.querySelectorAll(
      "[data-tree-toggle], [data-sgroup-toggle-key] svg"
    )).every(arrow => arrow.getAnimations().length === 0)\`, "sidebar arrows at rest");
    const { data } = await page.send('Page.captureScreenshot', { format: 'png' });
    const file = path.join(outDir, name);
    fs.writeFileSync(file, Buffer.from(data, 'base64'));
    console.log(\`wrote \${file}\`);
  } finally {
    await browser.cdp.send('Target.closeTarget', { targetId: page.targetId });
  }
}

const chatUrl = \`\${baseUrl}/?session=\${mainSession}\`;
const CHAT_READY = "document.querySelector('#messages') && document.querySelectorAll('#messages *').length > 3";
const FOR_YOU = "document.querySelector('[data-chat-view-option=foryou]').click()";

const views = [
  ['team-desktop.png', async (page) => {
    await openUrl(page, chatUrl);
    await waitTruthy(page, CHAT_READY, 'the chat column');
    await evaluate(page, FOR_YOU);
    await sleep(1200);
    await waitTruthy(page, "document.querySelector('[data-chat-view-option=foryou][aria-pressed=true]') != null",
                     'For you');
  }],
  ['status-desktop.png', async (page) => {
    await page.send('Emulation.setDeviceMetricsOverride', { ...DESKTOP, height: 680, deviceScaleFactor: 1 });
    await openUrl(page, chatUrl);
    await waitTruthy(page, CHAT_READY, 'the chat column');
    await evaluate(page, "document.querySelector('[data-chat-view-option=status]').click()");
    await waitTruthy(page, "document.querySelector('#status-panel')?.offsetHeight > 0", 'the status panel');
    await sleep(600);
  }],
  ['plan-desktop.png', async (page) => {
    await openUrl(page, chatUrl);
    await waitTruthy(page, CHAT_READY, 'the chat column');
    await evaluate(page, "document.querySelector('#btn-chat-plans').click()");
    await waitTruthy(page, "document.querySelector('#tab-plans')?.offsetHeight > 0", 'the plans panel');
    await sleep(800);
  }],
  ['chat-mobile.png', async (page) => {
    await page.send('Emulation.setDeviceMetricsOverride', { ...PHONE, deviceScaleFactor: 1 });
    await openUrl(page, chatUrl);
    await waitTruthy(page, CHAT_READY, 'the chat column');
    await evaluate(page, "document.getElementById('header-details-toggle').click()");
    await evaluate(page, FOR_YOU);
    await sleep(1200);
    await waitTruthy(page, "document.querySelector('[data-chat-view-option=foryou][aria-pressed=true]') != null",
                     'For you');
  }],
];

const browser = await launchBrowser(chrome);
try {
  for (const [name, prepare] of views) {
    try {
      await shoot(browser, name, prepare);
    } catch (error) {
      throw new Error(\`view \${name}: \${error.message}\`);
    }
  }
} finally {
  await browser.close();
}
DRIVER

SHOOT_LOG="$SCRATCH" node "$SCRATCH/shoot.mjs" \
  "$URL" "$(printf '%s' "$AUTH" | sed 's/^Authorization: Bearer //')" "$OUT" "$MAIN" "$CHROME"

printf 'inner: fabrication and capture finished\n'
INNER
  exit $?
fi

# A verification that starts a server runs on a build host through the remote runner (AGENTS.md "Live
# Verification"), so on a caller host — one with the charliebot CLI — this script runs only inside
# remote-run's execution environment, which remote-exec marks with REMOTE_RUN_EXEC=1. The refusal comes
# before the browser lookup, the build and the trial server; a build host has no CLI and runs it directly.
if [[ ${REMOTE_RUN_EXEC:-} != 1 ]] && command -v charliebot >/dev/null 2>&1; then
  if hosts=$(charliebot config get remote_run.hosts 2>&1); then
    printf 'capture: this script starts a server, so on this host it runs only through the remote runner:\n' >&2
    printf '  dev/remote-run/run.sh dev/readme-screenshots/capture.sh\n' >&2
  elif [[ $hosts == *'config key remote_run.hosts is unset'* ]]; then
    printf 'capture: this script starts a server, so on this host it runs only through the remote runner,\n' >&2
    printf 'and remote_run.hosts is unset: set remote_run.hosts in the host configuration to the ssh aliases of the\n' >&2
    printf 'build hosts, in the order to try them, then run dev/remote-run/run.sh dev/readme-screenshots/capture.sh\n' >&2
  else
    printf '%s\n' "$hosts" >&2
    printf 'capture: cannot read remote_run.hosts from the host configuration; refusing to start a server on this host\n' >&2
  fi
  exit 2
fi

CHROME=$(resolve_chrome) || { printf 'capture: no browser binary; set README_CAPTURE_CHROME\n' >&2; exit 1; }
printf 'browser: %s (%s)\n' "$CHROME" "$("$CHROME" --version 2>/dev/null | head -1)"

build_binaries
BIN="$REPO_ROOT/rust/target/release"
COMMIT=$(git -C "$REPO_ROOT" rev-parse HEAD)
[[ $COMMIT =~ ^[0-9a-f]{40}$ ]] || { printf 'capture: %s is not a full commit sha\n' "$COMMIT" >&2; exit 1; }

# Reuse the trial's refusing endpoint for its mandatory probe. No provider login is needed.
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/readme-shots.XXXXXX")
mkdir -p "$SCRATCH/live-home"
endpoint=$(awk '/- id: charlie-code-release-refuse$/ {found=1} found && /api_base:/ {print $2; exit}' \
  "$REPO_ROOT/scripts/release/trial.sh")
jq -n --arg url "${endpoint:?missing trial refusal endpoint}" '
  {option: {id: "readme", model: "capture/stub", api_base: $url}}
' > "$SCRATCH/live-home/probe-answer.json"
jq '{backends: {options: [.option + {type: "charlie-code", label: "Charlie Code"}]}}' \
  "$SCRATCH/live-home/probe-answer.json" > "$SCRATCH/live-home/config.yaml"
pids=()
cleanup() {
  local pid
  for pid in "${pids[@]}"; do
    kill "$pid" 2>/dev/null || true
    wait "$pid" || true
  done
  if [[ $1 == 0 ]]; then
    rm -rf -- "$SCRATCH"
  else
    printf 'capture: failed; evidence stays in %s\n' "$SCRATCH"
  fi
}
trap 'status=$?; cleanup "$status"' EXIT

# serve UNIT [trial.sh options] -- COMMAND...: runs COMMAND against an isolated server of this commit.
serve() {
  local unit=$1 options=()
  shift
  while [[ $1 != -- ]]; do options+=("$1"); shift; done
  # No --tree-root: trial.sh's default temp root is a short sibling of the tree, and the runner's TMPDIR
  # is long enough that a tree-rooted temp root would overflow the socket-path preflight.
  # The browser's tmp is /tmp, not $TMPDIR: the runner's TMPDIR is /dev/shm, which the snap-confined
  # browser cannot write, and /tmp keeps the singleton socket short on every host.
  PATH="$SCRATCH/bin:$PATH" README_CAPTURE_TMPDIR=/tmp CHARLIEBOT_HOME="$SCRATCH/live-home" \
    CHARLIEBOT_TRIAL_PROBE_ANSWER="$SCRATCH/live-home/probe-answer.json" \
    systemd-run --user --scope -p MemoryMax=16G -p MemorySwapMax=0 --unit="$unit-$$" \
    "$REPO_ROOT/scripts/release/trial.sh" --serve --in-caller-scope \
    "${options[@]}" "$COMMIT" "$BIN/charliebot-server" "$@"
}

# The trial requires a CLI on PATH. No seeded run should launch one.
mkdir -p "$SCRATCH/bin"
ln -s /bin/false "$SCRATCH/bin/charlie-code"
ln -s /bin/false "$SCRATCH/bin/claude"
ln -s /bin/false "$SCRATCH/bin/codex"

# The seed names backends of the trial server's own configuration, which only a running trial holds, and the
# server reads session records once. So a first start reads the options and the second serves the seed.
serve readme-options -- bash -c '"$1" config get backends > "$2"' bash "$BIN/charliebot" "$SCRATCH/backends.json"

# pick_option FILTER WHAT: the id of the first option of the trial's configuration that FILTER selects.
pick_option() {
  jq -er --arg type "$LEAD_TYPE" "[.options[] | select($1) | .id][0] // empty" "$SCRATCH/backends.json" && return 0
  printf 'capture: the trial configuration has no %s\n' "$2" >&2
  return 1
}
LEAD=$(pick_option '.type == $type' "backend option of type $LEAD_TYPE for the lead")
export SEED="$SCRATCH/seed"
mkdir -p "$SEED"
cp "$REPO_ROOT/configs/readme-backend.json" "$SEED/.backend-option.json"
OTHER=$(jq -er 'select(.type == "codex") | .id // empty' "$SEED/.backend-option.json") || {
  printf 'capture: the seed has no backend option of type codex for the second worker\n' >&2
  exit 1
}
# The trial binds its disabled cron jobs to the first manifest entry. Keep them off the lead.
jq -n --arg id "ab10000000000007" '{sessions: [{id: $id}]}' > "$SEED/manifest.json"

seed_session() {
  local id=$1 name=$2 parent=$3 stamp dir="$SEED/$1"
  stamp=$(date -u -d "$4 minutes ago" +%FT%TZ)
  mkdir -p "$dir/data"
  jq -n --arg id "$id" --arg name "$name" --arg parent "$parent" --arg time "$stamp" \
    --arg backend "${5:-$LEAD}" '
    {schema_version: 2, id: $id, name: $name, status: "active", backend: $backend, group: "Fieldboard",
     created_at: $time, updated_at: $time, task: {goal: $name}} +
    if $parent == "" then {profile: "manager"}
    else {profile: "worker", task_parent_id: $parent,
          task: {goal: $name, task_type: "verify"}} end' > "$dir/metadata.json"
  jq -nc --arg id "$id" --arg parent "$parent" --arg time "$stamp" '
    {type: "task_created", id: $id, task_id: $id, timestamp: $time,
     actor: (if $parent == "" then "user" else "agent" end), task_parent_id: ($parent | select(. != "") // null)}
  ' > "$dir/data/chat_events.jsonl"
}
seed_session "$MAIN" 'Lead · Fix exports' '' 14
seed_session "$QUERY" 'Worker · Batch query' "$MAIN" 12
seed_session "$TEST" 'Worker · Test 50k' "$MAIN" 11 "$OTHER"
work="$SEED/$QUERY/data/runs/$QUERY-work"
mkdir -p "$work"
jq -n --arg session "$QUERY" --arg backend "$LEAD" '
  {id: ($session + "-work"), session_id: $session, kind: "work", backend: $backend,
   started_at: (now - 720 | todate), ended_at: (now - 240 | todate), exit_code: 0}
' > "$work/metadata.json"
seed_session ab10000000000005 'Improve offline search' '' 95
seed_session ab10000000000006 'Add keyboard shortcuts' '' 160
seed_session ab10000000000007 "Schedule maintenance" "" 200
sed -i 's/"active"/"archived"/' "$SEED/ab10000000000007/metadata.json"

DIR="$SEED/$MAIN"
mkdir -p "$DIR/artifacts"
cat > "$DIR/artifacts/waiting_release.html" <<'HTML'
<!doctype html><title>Export release</title><h1>Deploy after review?</h1>
<p>The change affects every project. We can deploy after checks pass or wait for the weekly release.</p>
HTML
jq -c -n --arg now "$(date -u +%FT%TZ)" '
  def event($minutes): {id: ("export-" + ($minutes|tostring)), timestamp: (($now|fromdate) - 60*$minutes | todate)};
  def reply($minutes; $text): event($minutes) + {type: "web_reply", content: $text, web_reply: {chars: ($text|length)}};
  event(13) + {type: "user", content: "The export page times out on large projects. Fix it."},
  reply(12; "I reproduced it with 50,000 tasks. One worker is tracing queries. Another is writing a regression test."),
  reply(4; "The query worker cut 50,000 label lookups to 100 by fetching 500 tasks at a time."),
  reply(2; "The export now takes 4 seconds. The reviewer is checking row order and tasks without labels " +
           "while the test worker runs the 50,000-task case."),
  reply(1; "Can I deploy once both checks pass, or should I wait for the weekly release?"),
  event(0) + {type: "run_finished", actor: "system", run_id: "export-trace",
    outcome: "success", input_event_ids: ["export-13"]}
' >> "$DIR/data/chat_events.jsonl"

jq --arg now "$(date -u +%FT%TZ)" --arg link "/absolute_filepath$DIR/artifacts/waiting_release.html" '
  .web_status = {
    updated_at: $now, goal: "Export 50,000 tasks within 30 seconds without changing the CSV.",
    remaining: ["Check row order and tasks without labels.", "Run the regression test on the old and new queries.",
                "Deploy the fix and time a production export."],
    now: "The export finished in 4 seconds. Review and regression testing are underway.",
    waiting: [{text: "Deploy as soon as both checks pass?", kind: "takeoff", since: $now, since_exact: true,
      context: "The fix affects every project. Without approval it stays in the weekly release.",
      link: $link}]
  }' "$DIR/metadata.json" > "$SCRATCH/lead.json"
mv "$SCRATCH/lead.json" "$DIR/metadata.json"

cat > "$DIR/artifacts/plan_01_v1.html" <<'HTML'
<!doctype html>
<meta charset="utf-8">
<title>Large project exports</title>
<style>
  body {max-width: 42em; margin: 2em auto; padding: 0 2em; font: 16px/1.5 system-ui; color: #213348}
  h1 {font-size: 1.5em}
  h2 {font-size: 1.1em}
  section {background: #edf8f4; border-left: 4px solid #15805e; padding: .1em 1.2em}
</style>
<h1>Keep large exports under 30 seconds</h1>
<p>Fieldboard makes one label query per task. On a project with 50,000 tasks the page times out before
the CSV downloads.</p>
<section>
<h2>Raise the timeout or batch the queries?</h2>
<p><strong>Batch the queries.</strong> Fetch labels for 500 tasks at a time. That cuts 50,000 lookups to
100 and keeps only one batch of labels in memory.</p>
<p>A longer timeout would leave the database doing the same work on every export.</p>
</section>
<h2>How we’ll check the fix</h2>
<p>Export 50,000 tasks and compare the CSV with the original, including row order and tasks without labels.
Count label queries so the test catches a slowdown even on a fast machine.</p>
HTML
jq -n --arg created "$(date -u -d '13 minutes ago' +%FT%TZ)" '
  {plans: [{id: 1, title: "Large project exports", takeoff: {v: 1, at: $created}, closed: null,
    versions: [{v: 1, file: "artifacts/plan_01_v1.html", created_at: $created, trigger: "initial"}]}]}
' > "$DIR/plans.json"

start_run() {
  local session=$1 kind=$2 backend=$3 dir pid
  dir="$SEED/$session/data/runs/$session-$kind"
  mkdir -p "$dir"
  sleep 120 &
  pid=$!
  pids+=("$pid")
  jq -n --arg session "$session" --arg kind "$kind" --arg backend "$backend" \
    --argjson pid "$pid" --arg tick "$(awk '{print $22}' "/proc/$pid/stat")" '
    {id: ($session + "-" + $kind), session_id: $session, kind: $kind, backend: $backend,
     started_at: (now - 180 | todate), ended_at: null, charliebot_home: env.SEED,
     pid: $pid, pid_start: $tick} +
    if $kind == "review" then {review_of_run_id: ($session + "-work")} else {} end
  ' > "$dir/metadata.tmp"
  mv "$dir/metadata.tmp" "$dir/metadata.json"
}
start_run "$TEST" work "$OTHER"
start_run "$QUERY" review "$LEAD"

printf 'trial: starting the isolated server for commit %s\n' "$COMMIT"
serve readme-shots --seed-home "$SEED" -- "$SCRIPT_PATH/capture.sh" --inner "$SCRATCH" "$CHROME"

printf '\n'
for name in team-desktop status-desktop plan-desktop chat-mobile; do
  file="$REPO_ROOT/docs/assets/readme/$name.png"
  [[ -s $file ]] || { printf 'capture: %s is missing\n' "$file" >&2; exit 1; }
  printf 'wrote docs/assets/readme/%s.png  sha256 %s\n' "$name" "$(sha256sum "$file" | cut -d' ' -f1)"
done
