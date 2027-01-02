#!/usr/bin/env bash
# Tests the shell side of the live sample: the switch in live-sample.sh and the selection in live-sample-select.sh. The
# selection runs on a copy of the fixture session tree, with a stub charliebot on PATH that serves the public URL. The
# cases check the switch, the rows each hour selects, the one-session and zero-session cases, the failure on an
# unparseable metadata.json, and the backward scan across block boundaries.
#
#   dev/improve/live-sample.test.sh
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
MODULE=$SCRIPT_DIR/live-sample-select.sh
SAMPLE=$SCRIPT_DIR/live-sample.sh
FIXTURE_SESSIONS=$SCRIPT_DIR/fixtures/live-sample/sessions
PUBLIC_URL=https://fixture.invalid:18498
ID_A=11111111-aaaa-4aaa-8aaa-000000000001
ID_B=22222222-bbbb-4bbb-8bbb-000000000002
ID_C=33333333-cccc-4ccc-8ccc-000000000003
TMP_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/live-sample-test.XXXXXX")
trap 'rm -rf -- "$TMP_ROOT"' EXIT
failures=0

mkdir -p "$TMP_ROOT/bin"
cat >"$TMP_ROOT/bin/charliebot" <<'EOF'
#!/usr/bin/env bash
# Stub charliebot: answers the one call that the selection makes.
if [[ $* != 'config get server.public_url' ]]; then
  echo "stub charliebot: unexpected call: $*" >&2
  exit 1
fi
echo "$FIXTURE_PUBLIC_URL"
EOF
chmod +x "$TMP_ROOT/bin/charliebot"

# check <description> <command...>: count a failure when the command fails.
check() {
  local description=$1
  shift
  if "$@"; then
    echo "ok: $description"
  else
    echo "FAIL: $description" >&2
    failures=$((failures + 1))
  fi
}

# run_select <payload> <root> [VAR=value...]: run live_sample_select in a clean environment. Sets RUN_STATUS and
# RUN_STDERR.
run_select() {
  local payload=$1 root=$2
  shift 2
  RUN_STATUS=0
  RUN_STDERR=$(env -i PATH="$TMP_ROOT/bin:$PATH" FIXTURE_PUBLIC_URL="$PUBLIC_URL" "$@" \
    bash -c 'source "$1"; live_sample_select "$2" "$3"' _ "$MODULE" "$payload" "$root" 2>&1 >/dev/null) \
    || RUN_STATUS=$?
}

# copy_fixture <name>: copy the fixture sessions into the test root, set the HTML mtimes that the selection reads, and
# print the copy's root.
copy_fixture() {
  local root=$TMP_ROOT/$1/sessions
  mkdir -p "$TMP_ROOT/$1"
  cp -R "$FIXTURE_SESSIONS" "$root"
  touch -d 2026-12-12T09:00:00Z "$root/$ID_A/artifacts/plan.html"
  touch -d 2026-12-12T11:00:00Z "$root/$ID_A/artifacts/plan v2.html"
  touch -d 2026-12-12T09:30:00Z "$root/$ID_C/artifacts/notes.html"
  printf '%s\n' "$root"
}

NOW_12=$(date -u -d 2026-12-12T12:00:00Z +%s)
NOW_13=$(date -u -d 2026-12-12T13:00:00Z +%s)
NOW_LATE=$(date -u -d 2026-12-20T12:00:00Z +%s)

# The switch off reads nothing and writes nothing, even when the sessions root is missing.
payload=$(mktemp -d "$TMP_ROOT/payload.XXXXXX")
run_select "$payload" "$TMP_ROOT/missing"
check "switch unset: status 0" [ "$RUN_STATUS" -eq 0 ]
check "switch unset: writes no file" [ -z "$(ls -A "$payload")" ]
run_select "$payload" "$TMP_ROOT/missing" ENABLE_LIVE_SAMPLE=0
check "switch 0: status 0" [ "$RUN_STATUS" -eq 0 ]
check "switch 0: writes no file" [ -z "$(ls -A "$payload")" ]

# A switch value other than 0 or 1 fails and names the switch.
run_select "$payload" "$TMP_ROOT/missing" ENABLE_LIVE_SAMPLE=yes
check "invalid switch: status 1" [ "$RUN_STATUS" -eq 1 ]
check "invalid switch: names the switch" grep -q ENABLE_LIVE_SAMPLE <<<"$RUN_STDERR"

# The sample script carries the executable bit its header documents, and runs directly.
check "live-sample.sh is executable" [ -x "$SAMPLE" ]

# The sample script with the switch off exits 0 and creates no evidence directory.
off_status=0
env -i PATH="$PATH" "$SAMPLE" "$TMP_ROOT/evidence-off" >/dev/null 2>&1 || off_status=$?
check "live-sample.sh with the switch unset: status 0" [ "$off_status" -eq 0 ]
check "live-sample.sh with the switch unset: creates no evidence" [ ! -e "$TMP_ROOT/evidence-off" ]
invalid_status=0
env -i PATH="$PATH" ENABLE_LIVE_SAMPLE=2 bash "$SAMPLE" "$TMP_ROOT/evidence-off" >/dev/null 2>&1 || invalid_status=$?
check "live-sample.sh with an invalid switch: status 1" [ "$invalid_status" -eq 1 ]

# A sessions root that cannot be listed fails with a reason and writes no file.
payload=$(mktemp -d "$TMP_ROOT/payload.XXXXXX")
run_select "$payload" "$TMP_ROOT/missing" ENABLE_LIVE_SAMPLE=1 LIVE_SAMPLE_NOW_EPOCH="$NOW_12"
check "missing root: status 1" [ "$RUN_STATUS" -eq 1 ]
check "missing root: names a reason" [ -n "$RUN_STDERR" ]
check "missing root: writes no file" [ -z "$(ls -A "$payload")" ]

# Hour 12 over three eligible sessions (A at 11:30, B at 10:20, C at 09:00) selects positions 0 and 1: A with its newest
# HTML artifact, then B with no artifact. The session D's latest human message is older than the window, and session F
# has none; E is updated before the window.
root=$(copy_fixture full)
payload=$(mktemp -d "$TMP_ROOT/payload.XXXXXX")
run_select "$payload" "$root" ENABLE_LIVE_SAMPLE=1 LIVE_SAMPLE_NOW_EPOCH="$NOW_12"
check "hour 12: status 0" [ "$RUN_STATUS" -eq 0 ]
expected=$(printf '%s\t%s\n%s\t%s\n%s\t%s' \
  "$ID_A" "$PUBLIC_URL/?session=$ID_A" \
  "$ID_A" "$PUBLIC_URL/absolute_filepath$root/$ID_A/artifacts/plan%20v2.html" \
  "$ID_B" "$PUBLIC_URL/?session=$ID_B")
check "hour 12: selects A (newest HTML) and B" [ "$(<"$payload/live-sample-select.tsv")" = "$expected" ]

# Hour 13 selects positions 1 and 2: B, then C with its HTML artifact.
payload=$(mktemp -d "$TMP_ROOT/payload.XXXXXX")
run_select "$payload" "$root" ENABLE_LIVE_SAMPLE=1 LIVE_SAMPLE_NOW_EPOCH="$NOW_13"
expected=$(printf '%s\t%s\n%s\t%s\n%s\t%s' \
  "$ID_B" "$PUBLIC_URL/?session=$ID_B" \
  "$ID_C" "$PUBLIC_URL/?session=$ID_C" \
  "$ID_C" "$PUBLIC_URL/absolute_filepath$root/$ID_C/artifacts/notes.html")
check "hour 13: selects B and C" [ "$(<"$payload/live-sample-select.tsv")" = "$expected" ]

# One eligible session is the only position, so one session is selected.
single=$(copy_fixture single)
rm -rf -- "$single/$ID_B" "$single/$ID_C"
payload=$(mktemp -d "$TMP_ROOT/payload.XXXXXX")
run_select "$payload" "$single" ENABLE_LIVE_SAMPLE=1 LIVE_SAMPLE_NOW_EPOCH="$NOW_13"
expected=$(printf '%s\t%s\n%s\t%s' \
  "$ID_A" "$PUBLIC_URL/?session=$ID_A" \
  "$ID_A" "$PUBLIC_URL/absolute_filepath$single/$ID_A/artifacts/plan%20v2.html")
check "one eligible session: selects A only" [ "$(<"$payload/live-sample-select.tsv")" = "$expected" ]

# No eligible session passes and writes an empty selection file so host3 sees the launcher ran selection.
payload=$(mktemp -d "$TMP_ROOT/payload.XXXXXX")
run_select "$payload" "$root" ENABLE_LIVE_SAMPLE=1 LIVE_SAMPLE_NOW_EPOCH="$NOW_LATE"
check "no eligible session: status 0" [ "$RUN_STATUS" -eq 0 ]
check "no eligible session: writes empty selection" bash -c '[[ -f $1 && ! -s $1 ]]' _ "$payload/live-sample-select.tsv"

# The bound applies inside the one-process scan and writes no selection file. A stub node that sleeps past the
# bound puts the deadline inside the scan, where the shell version's slow tac did.
big_select_root=$TMP_ROOT/big-select/sessions
mkdir -p "$big_select_root/$ID_A/data"
cat >"$big_select_root/$ID_A/metadata.json" <<'EOF'
{"id":"11111111-aaaa-4aaa-8aaa-000000000001","name":"big","status":"active","updated_at":"2026-12-12T11:45:00.000000Z"}
EOF
printf '%s\n' '{"id":"h","type":"user","timestamp":"2026-12-12T10:00:00.000000+00:00","content":"early"}' >"$big_select_root/$ID_A/data/chat_events.jsonl"
for ((i = 0; i < 6000; i++)); do
  printf '%s\n' '{"id":"t","type":"run_finished","timestamp":"2026-12-12T11:00:00.000000+00:00","outcome":"success"}'
done >>"$big_select_root/$ID_A/data/chat_events.jsonl"
slow_bin=$TMP_ROOT/slow-bin
mkdir -p "$slow_bin"
node_bin=$(command -v node)
cat >"$slow_bin/node" <<EOF
#!/usr/bin/env bash
sleep 1
exec $node_bin "\$@"
EOF
chmod +x "$slow_bin/node"
payload=$(mktemp -d "$TMP_ROOT/payload.XXXXXX")
run_select "$payload" "$big_select_root" PATH="$slow_bin:$TMP_ROOT/bin:$PATH" \
  ENABLE_LIVE_SAMPLE=1 LIVE_SAMPLE_NOW_EPOCH="$NOW_12" LIVE_SAMPLE_SELECT_SECONDS=1
check "selection deadline inside the scan: status 1" [ "$RUN_STATUS" -eq 1 ]
check "selection deadline inside the scan: names bound" grep -q 'passed 1 seconds' <<<"$RUN_STDERR"
check "selection deadline inside the scan: writes no file" [ ! -e "$payload/live-sample-select.tsv" ]

# Switch-state and mismatch checks in live-sample.sh.
launch_absent=$TMP_ROOT/launch-absent
mkdir -p "$launch_absent"
key_test=$TMP_ROOT/sample-key
profile_test=$TMP_ROOT/sample-profile
mkdir -p "$profile_test"
: >"$profile_test/stale"
absent_status=0
absent_err=$(env -i PATH="$PATH" ENABLE_LIVE_SAMPLE=1 IMPROVE_LAUNCH_DIR="$launch_absent" \
  LIVE_SAMPLE_KEY_FILE="$key_test" LIVE_SAMPLE_PROFILE_DIR="$profile_test" \
  bash "$SAMPLE" "$TMP_ROOT/evidence-absent" 2>&1 >/dev/null) || absent_status=$?
check "host3 1 with absent selection: status 1" [ "$absent_status" -eq 1 ]
check "host3 1 with absent selection: names launcher" grep -q '线上样本未取：启动端未选样' <<<"$absent_err"
check "host3 1 with absent selection: removes stale profile" [ ! -e "$profile_test" ]

launch_empty=$TMP_ROOT/launch-empty
mkdir -p "$launch_empty"
: >"$launch_empty/live-sample-select.tsv"
nokey_status=0
nokey_err=$(env -i PATH="$PATH" ENABLE_LIVE_SAMPLE=1 IMPROVE_LAUNCH_DIR="$launch_empty" \
  LIVE_SAMPLE_KEY_FILE="$key_test" LIVE_SAMPLE_PROFILE_DIR="$profile_test" \
  bash "$SAMPLE" "$TMP_ROOT/evidence-nokey" 2>&1 >/dev/null) || nokey_status=$?
check "host3 1 with missing key: status 1" [ "$nokey_status" -eq 1 ]
check "host3 1 with missing key: names no key" grep -q '线上样本未取：无密钥' <<<"$nokey_err"

printf 'secret-live-token\n' >"$key_test"
chmod 600 "$key_test"
mkdir -p "$profile_test"
: >"$profile_test/stale"
empty_status=0
empty_out=$(env -i PATH="$PATH" ENABLE_LIVE_SAMPLE=1 IMPROVE_LAUNCH_DIR="$launch_empty" \
  LIVE_SAMPLE_KEY_FILE="$key_test" LIVE_SAMPLE_PROFILE_DIR="$profile_test" \
  bash "$SAMPLE" "$TMP_ROOT/evidence-empty" 2>&1) || empty_status=$?
check "host3 1 with empty selection: status 0" [ "$empty_status" -eq 0 ]
check "host3 1 with empty selection: prints no eligible" grep -q '没有可取的会话' <<<"$empty_out"
check "host3 1 with empty selection: deletes key file" [ ! -e "$key_test" ]
check "host3 1 with empty selection: removes stale profile" [ ! -e "$profile_test" ]
check "host3 1 with empty selection: prints no key bytes" bash -c '! grep -qF secret-live-token <<<"$1"' _ "$empty_out"

printf 'secret-live-token\n' >"$key_test"
chmod 600 "$key_test"
mismatch_status=0
mismatch_err=$(env -i PATH="$PATH" ENABLE_LIVE_SAMPLE=0 IMPROVE_LAUNCH_DIR="$launch_empty" \
  LIVE_SAMPLE_KEY_FILE="$key_test" LIVE_SAMPLE_PROFILE_DIR="$profile_test" \
  bash "$SAMPLE" "$TMP_ROOT/evidence-mismatch" 2>&1 >/dev/null) || mismatch_status=$?
check "launcher 1 with host3 0: status 0" [ "$mismatch_status" -eq 0 ]
check "launcher 1 with host3 0: names host3 switch 0 on stderr" grep -q '线上样本未取：host3 开关为 0' <<<"$mismatch_err"
check "launcher 1 with host3 0: deletes forwarded key file" [ ! -e "$key_test" ]

# Key forwarding helper tests: residue cleanup, 0600 remote file via stdin, local delete, fail-closed, no key leak.
fwd_bin=$TMP_ROOT/fwd-bin
mkdir -p "$fwd_bin"
cat >"$fwd_bin/charliebot" <<'EOF'
#!/usr/bin/env bash
if [[ ${1-} == switch-helper && ${2-} == home-helper && ${3-} == access-key ]]; then
  if [[ ${FAKE_HELPER_FAIL:-0} == 1 ]]; then
    echo "no charliebot.access_key in credentials.yaml" >&2
    exit 1
  fi
  if [[ -e $5 ]]; then
    echo "target already exists: $5" >&2
    exit 1
  fi
  umask 077
  printf '%s\n' "$FAKE_KEY_VALUE" >"$5"
  exit 0
fi
echo "unexpected charliebot call: $*" >&2
exit 1
EOF
cat >"$fwd_bin/ssh" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$@" >"$FAKE_SSH_ARGS"
if [[ ${FAKE_SSH_FAIL:-0} == 1 ]]; then
  echo "ssh permission denied" >&2
  exit 1
fi
shift
bash -c "$1"
EOF
chmod +x "$fwd_bin/charliebot" "$fwd_bin/ssh"

local_key=$TMP_ROOT/fwd-local/access-key
remote_key=$TMP_ROOT/fwd-remote/access-key
fwd_fail_dir=$TMP_ROOT/fwd-fail
mkdir -p "$TMP_ROOT/fwd-local" "$fwd_fail_dir"
printf 'stale-residue\n' >"$local_key"
cat >"$fwd_bin/ssh-rewrite" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$@" >"$FAKE_SSH_ARGS"
if [[ ${FAKE_SSH_FAIL:-0} == 1 ]]; then
  echo "ssh transport error" >&2
  exit 1
fi
shift
cmd=${1//"$FAKE_LOCAL_KEY"/"$FAKE_REMOTE_KEY"}
cmd=${cmd//"$FAKE_LOCAL_DIR"/"$FAKE_REMOTE_DIR"}
bash -c "$cmd"
EOF
chmod +x "$fwd_bin/ssh-rewrite"

SECRET_VAL='live-forward-secret-98765'
fwd_out=$(env -i PATH="$fwd_bin:$PATH" ENABLE_LIVE_SAMPLE=1 LIVE_SAMPLE_KEY_FILE="$local_key" \
  FAKE_KEY_VALUE="$SECRET_VAL" FAKE_SSH_ARGS="$TMP_ROOT/ssh.args" \
  FAKE_LOCAL_KEY="$local_key" FAKE_REMOTE_KEY="$remote_key" \
  FAKE_LOCAL_DIR="${local_key%/*}" FAKE_REMOTE_DIR="${remote_key%/*}" \
  bash -c 'source "$1"; live_sample_forward_key host3 "$2" "$3" ssh-rewrite' \
  _ "$SAMPLE" "$TMP_ROOT/profile" "$fwd_fail_dir" 2>&1)
check "forward key: clears residue and delivers key on remote" [ "$(<"$remote_key")" = "$SECRET_VAL" ]
check "forward key: remote key has mode 600" [ "$(stat -c %a -- "$remote_key")" = "600" ]
check "forward key: deletes local key copy at once" [ ! -e "$local_key" ]
check "forward key: prints no key in output" bash -c '! grep -qF "$1" <<<"$2"' _ "$SECRET_VAL" "$fwd_out"
check "forward key: prints no key in ssh args" bash -c '! grep -qF "$1" "$2"' _ "$SECRET_VAL" "$TMP_ROOT/ssh.args"

rm -f "$TMP_ROOT/ssh.args"
helper_fail_status=0
helper_fail_out=$(env -i PATH="$fwd_bin:$PATH" ENABLE_LIVE_SAMPLE=1 LIVE_SAMPLE_KEY_FILE="$local_key" \
  FAKE_HELPER_FAIL=1 FAKE_KEY_VALUE="$SECRET_VAL" FAKE_SSH_ARGS="$TMP_ROOT/ssh.args" \
  bash -c 'source "$1"; live_sample_forward_key host3 "$2" "$3" ssh-rewrite' \
  _ "$SAMPLE" "$TMP_ROOT/profile" "$fwd_fail_dir" 2>&1) || helper_fail_status=$?
check "forward key helper failure: exits 1" [ "$helper_fail_status" -eq 1 ]
check "forward key helper failure: names reason" grep -q 'cannot read access key' <<<"$helper_fail_out"
check "forward key helper failure: never invokes ssh" [ ! -e "$TMP_ROOT/ssh.args" ]

ssh_fail_status=0
ssh_fail_out=$(env -i PATH="$fwd_bin:$PATH" ENABLE_LIVE_SAMPLE=1 LIVE_SAMPLE_KEY_FILE="$local_key" \
  FAKE_SSH_FAIL=1 FAKE_KEY_VALUE="$SECRET_VAL" FAKE_SSH_ARGS="$TMP_ROOT/ssh.args" \
  bash -c 'source "$1"; live_sample_forward_key host3 "$2" "$3" ssh-rewrite' \
  _ "$SAMPLE" "$TMP_ROOT/profile" "$fwd_fail_dir" 2>&1) || ssh_fail_status=$?
check "forward key ssh failure: exits 1" [ "$ssh_fail_status" -eq 1 ]
check "forward key ssh failure: names reason" grep -q 'cannot forward access key' <<<"$ssh_fail_out"
check "forward key ssh failure: deletes local key" [ ! -e "$local_key" ]
check "forward key ssh failure: prints no key" bash -c '! grep -qF "$1" <<<"$2"' _ "$SECRET_VAL" "$ssh_fail_out"

# A metadata.json that does not parse fails the selection and writes no file.
broken=$(copy_fixture broken)
printf 'not json\n' >"$broken/$ID_A/metadata.json"
payload=$(mktemp -d "$TMP_ROOT/payload.XXXXXX")
run_select "$payload" "$broken" ENABLE_LIVE_SAMPLE=1 LIVE_SAMPLE_NOW_EPOCH="$NOW_12"
check "unparseable metadata: status 1" [ "$RUN_STATUS" -eq 1 ]
check "unparseable metadata: writes no file" [ ! -e "$payload/live-sample-select.tsv" ]

# The backward scan finds a human message that lies beyond the first block, and stops at an event older than the
# window. One root holds both event logs: session A qualifies through its early human message, and session B's
# older human message ends its scan, so only A's row is written.
scan_root=$TMP_ROOT/block-scan/sessions
mkdir -p "$scan_root/$ID_A/data" "$scan_root/$ID_B/data"
cat >"$scan_root/$ID_A/metadata.json" <<EOF
{"id":"$ID_A","name":"scan A","status":"active","updated_at":"2026-12-12T11:45:00.000000Z"}
EOF
cat >"$scan_root/$ID_B/metadata.json" <<EOF
{"id":"$ID_B","name":"scan B","status":"active","updated_at":"2026-12-12T11:45:00.000000Z"}
EOF
printf '%s\n' '{"id":"h","type":"user","timestamp":"2026-12-12T10:00:00.000000+00:00","content":"early"}' \
  >"$scan_root/$ID_A/data/chat_events.jsonl"
for ((i = 0; i < 6000; i++)); do
  printf '%s\n' '{"id":"t","type":"run_finished","timestamp":"2026-12-12T11:00:00.000000+00:00","outcome":"success"}'
done >>"$scan_root/$ID_A/data/chat_events.jsonl"
printf '%s\n' '{"id":"h","type":"user","timestamp":"2026-12-11T11:00:00.000000+00:00","content":"older"}' \
  >"$scan_root/$ID_B/data/chat_events.jsonl"
for ((i = 0; i < 6000; i++)); do
  printf '%s\n' '{"id":"t","type":"run_finished","timestamp":"2026-12-12T11:00:00.000000+00:00","outcome":"success"}'
done >>"$scan_root/$ID_B/data/chat_events.jsonl"
payload=$(mktemp -d "$TMP_ROOT/payload.XXXXXX")
run_select "$payload" "$scan_root" ENABLE_LIVE_SAMPLE=1 LIVE_SAMPLE_NOW_EPOCH="$NOW_12"
expected=$(printf '%s\t%s' "$ID_A" "$PUBLIC_URL/?session=$ID_A")
check "block scan: finds the human message across blocks, stops at an older event" \
  [ "$(<"$payload/live-sample-select.tsv")" = "$expected" ]

# A user event whose request_id starts with a switch check's prefix is no human message. One root holds two sessions
# whose only user events carry the two prefixes: neither is eligible, so the selection is empty.
switch_root=$TMP_ROOT/switch-checks/sessions
mkdir -p "$switch_root/$ID_A/data" "$switch_root/$ID_B/data"
cat >"$switch_root/$ID_A/metadata.json" <<EOF
{"id":"$ID_A","name":"switch probes","status":"active","updated_at":"2026-12-12T11:45:00.000000Z"}
EOF
cat >"$switch_root/$ID_B/metadata.json" <<EOF
{"id":"$ID_B","name":"switch chat checks","status":"active","updated_at":"2026-12-12T11:45:00.000000Z"}
EOF
printf '%s\n' \
  '{"id":"p1","type":"user","timestamp":"2026-12-12T11:00:00.000000+00:00","content":"probe","request_id":"switch-server-probe:'"$ID_A"'"}' \
  '{"id":"p2","type":"run_finished","timestamp":"2026-12-12T11:05:00.000000+00:00","outcome":"success"}' \
  '{"id":"p3","type":"user","timestamp":"2026-12-12T11:30:00.000000+00:00","content":"probe","request_id":"switch-server-probe:'"$ID_A"':again"}' \
  >"$switch_root/$ID_A/data/chat_events.jsonl"
printf '%s\n' \
  '{"id":"c1","type":"user","timestamp":"2026-12-12T11:10:00.000000+00:00","content":"check","request_id":"switch-chat-check:'"$ID_B"'"}' \
  '{"id":"c2","type":"run_finished","timestamp":"2026-12-12T11:15:00.000000+00:00","outcome":"success"}' \
  >"$switch_root/$ID_B/data/chat_events.jsonl"
payload=$(mktemp -d "$TMP_ROOT/payload.XXXXXX")
run_select "$payload" "$switch_root" ENABLE_LIVE_SAMPLE=1 LIVE_SAMPLE_NOW_EPOCH="$NOW_12"
check "switch checks only: status 0" [ "$RUN_STATUS" -eq 0 ]
check "switch checks only: writes empty selection" bash -c '[[ -f $1 && ! -s $1 ]]' _ "$payload/live-sample-select.tsv"

# A person's message before newer switch checks keeps the session eligible, ordered by the person's message: the
# scan passes over the checks, selects the session, and its row carries the person's message time.
mixed_root=$TMP_ROOT/switch-mixed/sessions
mkdir -p "$mixed_root/$ID_C/data"
cat >"$mixed_root/$ID_C/metadata.json" <<EOF
{"id":"$ID_C","name":"person then checks","status":"active","updated_at":"2026-12-12T11:55:00.000000Z"}
EOF
printf '%s\n' \
  '{"id":"m1","type":"user","timestamp":"2026-12-12T11:00:00.000000+00:00","content":"operator message"}' \
  '{"id":"m2","type":"run_finished","timestamp":"2026-12-12T11:20:00.000000+00:00","outcome":"success"}' \
  '{"id":"m3","type":"user","timestamp":"2026-12-12T11:50:00.000000+00:00","content":"probe","request_id":"switch-server-probe:'"$ID_C"':mark"}' \
  '{"id":"m4","type":"user","timestamp":"2026-12-12T11:55:00.000000+00:00","content":"check","request_id":"switch-chat-check:'"$ID_C"':mark"}' \
  >"$mixed_root/$ID_C/data/chat_events.jsonl"
payload=$(mktemp -d "$TMP_ROOT/payload.XXXXXX")
run_select "$payload" "$mixed_root" ENABLE_LIVE_SAMPLE=1 LIVE_SAMPLE_NOW_EPOCH="$NOW_12"
mixed_expected=$(printf '%s\t%s' "$ID_C" "$PUBLIC_URL/?session=$ID_C")
check "person message before switch checks: selects the session" \
  [ "$(<"$payload/live-sample-select.tsv")" = "$mixed_expected" ]
human_epoch=$(date -u -d 2026-12-12T11:00:00Z +%s)
scan_status=0
scan_rows=$(node "$SCRIPT_DIR/live-sample-select.mjs" "$mixed_root" "$((NOW_12 - 86400))" \
  "$(( $(date +%s) + 600 ))" 262144) || scan_status=$?
check "person message before switch checks: scan status 0" [ "$scan_status" -eq 0 ]
check "person message before switch checks: the row carries the person's message time" \
  [ "$scan_rows" = "$human_epoch"$'\t'"$ID_C" ]

# A checkout reached through a symlink selects the same rows, and an empty record is skipped.
ln -s "$(dirname "$MODULE")" "$TMP_ROOT/linked-improve"
mkdir -p "$scan_root/empty-record"
: >"$scan_root/empty-record/metadata.json"
payload=$(mktemp -d "$TMP_ROOT/payload.XXXXXX")
MODULE=$TMP_ROOT/linked-improve/${MODULE##*/} run_select "$payload" "$scan_root" \
  ENABLE_LIVE_SAMPLE=1 LIVE_SAMPLE_NOW_EPOCH="$NOW_12"
check "symlinked checkout and empty record: same selection" \
  [ "$(<"$payload/live-sample-select.tsv")" = "$expected" ]

if (( failures > 0 )); then
  echo "live-sample tests: $failures failed" >&2
  exit 1
fi
echo "live-sample tests: all passed"
