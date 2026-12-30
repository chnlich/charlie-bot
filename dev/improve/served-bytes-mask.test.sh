#!/usr/bin/env bash
# Tests of dev/improve/served-bytes-mask.sh, the served-bytes mask of an improve round: each fixture on standard
# input compares byte for byte with its expected output, so a failure of one mask cannot hide another. The fixtures
# cover the pass-through of unrelated bytes (including a missing final newline), the window.SESSIONS_ROOT quoted
# value at its whitespace forms, the complete trial-tree path segment inside longer paths, file: URLs and quoted
# values, and the segments that must stay: a prefix or suffix, a commit part that is not 12 lowercase hex digits,
# uppercase hex, and a uid that is not decimal. The globalThis.SHELL_CONFIG fixtures cover the 16-digit hex value and
# the values and names that must stay. The default manager session fixtures cover its masked values in the
# page bootstrap and the listing, and each neighbouring value that must still differ.
#
#   dev/improve/served-bytes-mask.test.sh
set -uo pipefail

TEST_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
MASK="$TEST_DIR/served-bytes-mask.sh"
ROOT=$(mktemp -d)
trap 'rm -rf -- "$ROOT"' EXIT
FIXTURES="$ROOT/fixtures"
mkdir -p -- "$FIXTURES"

failures=0
pass() { printf 'PASS %s\n' "$1"; }
fail() {
  printf 'FAIL %s\n' "$1" >&2
  failures=$((failures + 1))
}
# expect_same <name> <expected file> <actual file>: the two files hold the same bytes.
expect_same() {
  if cmp -s -- "$2" "$3"; then
    pass "$1"
  else
    fail "$1"
    diff -- "$2" "$3" | head -20 >&2 || true
  fi
}
# check <name>: runs the filter on fixtures/<name>.in and compares its standard output with fixtures/<name>.want.
check() {
  "$MASK" <"$FIXTURES/$1.in" >"$ROOT/out"
  expect_same "$1" "$FIXTURES/$1.want" "$ROOT/out"
}

echo '== served-bytes-mask: bytes outside the masks pass through'

cat >"$FIXTURES/plain.in" <<'EOF'
GET / HTTP/1.1 200
/tmp/charliebot-other/file.js
/home/user/.charliebot/sessions/22294b83-d26c-5f19-9f10-d706d163177d/data/chat_events.jsonl
uuid 550e8400-e29b-41d4-a716-446655440000
at 2026-12-20T06:09:00.123Z
port 8080 nonce deadbeefcafe build release-2026-12-20
café 日本語 テスト
EOF
cp -- "$FIXTURES/plain.in" "$FIXTURES/plain.want"
check plain

printf 'a tail with no newline: /tmp/charliebot-other/file.js' >"$FIXTURES/no-newline.in"
cp -- "$FIXTURES/no-newline.in" "$FIXTURES/no-newline.want"
check no-newline

echo '== served-bytes-mask: the window.SESSIONS_ROOT quoted value'

cat >"$FIXTURES/sessions-root.in" <<'EOF'
<script>window.SESSIONS_ROOT = "/tmp/charliebot-release-trial-129637-b95c2ac72e64/home/.charliebot/sessions";</script>
window.SESSIONS_ROOT="/compact/path";
window.SESSIONS_ROOT = "";
mywindow.SESSIONS_ROOT = "/not-window";
window.SESSIONS_ROOTX = "/not-root";
window.SESSIONS_ROOT == "/comparison";
window.SESSIONS_ROOT = '/single-quoted';
x.window.SESSIONS_ROOT = "/not-global";
EOF
cat >"$FIXTURES/sessions-root.want" <<'EOF'
<script>window.SESSIONS_ROOT = <SESSIONS-ROOT>;</script>
window.SESSIONS_ROOT=<SESSIONS-ROOT>;
window.SESSIONS_ROOT = <SESSIONS-ROOT>;
mywindow.SESSIONS_ROOT = "/not-window";
window.SESSIONS_ROOTX = "/not-root";
window.SESSIONS_ROOT == "/comparison";
window.SESSIONS_ROOT = '/single-quoted';
x.window.SESSIONS_ROOT = "/not-global";
EOF
# A line with a tab on each side of `=` keeps the tabs.
printf '  window.SESSIONS_ROOT\t=\t"/tabbed/path";\n' >>"$FIXTURES/sessions-root.in"
printf '  window.SESSIONS_ROOT\t=\t<SESSIONS-ROOT>;\n' >>"$FIXTURES/sessions-root.want"
check sessions-root

echo '== served-bytes-mask: the globalThis.SHELL_CONFIG fingerprint'

cat >"$FIXTURES/shell-config.in" <<'EOF'
    globalThis.SHELL_CONFIG = "0123456789abcdef";
globalThis.SHELL_CONFIG="fedcba9876543210";
EOF
cat >"$FIXTURES/shell-config.want" <<'EOF'
    globalThis.SHELL_CONFIG = <SHELL-CONFIG>;
globalThis.SHELL_CONFIG=<SHELL-CONFIG>;
EOF
check shell-config

cat >"$FIXTURES/shell-config-stays.in" <<'EOF'
globalThis.SHELL_CONFIG = "0123456789abcde";
globalThis.SHELL_CONFIG = "0123456789abcdef0";
globalThis.SHELL_CONFIG = "0123456789abcdeg";
globalThis.SHELL_CONFIG = "0123456789ABCDEF";
globalThis.OLD_SHELL_CONFIG = "0123456789abcdef";
globalThis.SHELL_CONFIG_OLD = "0123456789abcdef";
x.globalThis.SHELL_CONFIG = "0123456789abcdef";
globalThis.SHELL_CONFIG == "0123456789abcdef";
EOF
cp -- "$FIXTURES/shell-config-stays.in" "$FIXTURES/shell-config-stays.want"
check shell-config-stays

echo '== served-bytes-mask: the trial-tree path segment'

cat >"$FIXTURES/voice-recordings.in" <<'EOF'
<audio src="/tmp/charliebot-release-trial-129637-b95c2ac72e64/home/.charliebot/sessions/s1/voice/a.wav"></audio>
EOF
cat >"$FIXTURES/voice-recordings.want" <<'EOF'
<audio src="/tmp/<TRIAL-TREE>/home/.charliebot/sessions/s1/voice/a.wav"></audio>
EOF
check voice-recordings

cat >"$FIXTURES/trial-tree-multi.in" <<'EOF'
a /tmp/charliebot-release-trial-129637-b95c2ac72e64/x b /tmp/charliebot-release-trial-999999-abcdef123456/y
c charliebot-release-trial-1-000000000001 d file:///tmp/charliebot-release-trial-42-deadbeefcafe/z
EOF
cat >"$FIXTURES/trial-tree-multi.want" <<'EOF'
a /tmp/<TRIAL-TREE>/x b /tmp/<TRIAL-TREE>/y
c <TRIAL-TREE> d file:///tmp/<TRIAL-TREE>/z
EOF
check trial-tree-multi

cat >"$FIXTURES/quoted-end.in" <<'EOF'
{"audio_url":"/tmp/charliebot-release-trial-129637-b95c2ac72e64"}
src='/tmp/charliebot-release-trial-129637-b95c2ac72e64'
bare end charliebot-release-trial-129637-b95c2ac72e64
EOF
cat >"$FIXTURES/quoted-end.want" <<'EOF'
{"audio_url":"/tmp/<TRIAL-TREE>"}
src='/tmp/<TRIAL-TREE>'
bare end <TRIAL-TREE>
EOF
check quoted-end

printf 'no-newline tail: /tmp/charliebot-release-trial-7-abcdef123456' >"$FIXTURES/no-newline-mask.in"
printf 'no-newline tail: /tmp/<TRIAL-TREE>' >"$FIXTURES/no-newline-mask.want"
check no-newline-mask

echo '== served-bytes-mask: segments that are not the trial tree stay'

cat >"$FIXTURES/trial-tree-boundary.in" <<'EOF'
/tmp/xcharliebot-release-trial-129637-b95c2ac72e64/prefix
/tmp/old-charliebot-release-trial-129637-b95c2ac72e64/dash-prefix
/tmp/charliebot-release-trial-129637-b95c2ac72e64-old/suffix
/tmp/charliebot-release-trial-129637-b95c2ac72e64.bak/dot-suffix
EOF
cp -- "$FIXTURES/trial-tree-boundary.in" "$FIXTURES/trial-tree-boundary.want"
check trial-tree-boundary

cat >"$FIXTURES/trial-tree-shape.in" <<'EOF'
/tmp/charliebot-release-trial-129637-b95c2ac72e6/eleven-hex
/tmp/charliebot-release-trial-129637-b95c2ac72e641/thirteen-hex
/tmp/charliebot-release-trial-129637-B95C2AC72E64/uppercase
/tmp/charliebot-release-trial-abc123-b95c2ac72e64/alpha-uid
/tmp/charliebot-release-trial-12a34-b95c2ac72e64/mixed-uid
/tmp/charliebot-release-trial-serve-20261220T060900Z-1234/serve-unit
EOF
cp -- "$FIXTURES/trial-tree-shape.in" "$FIXTURES/trial-tree-shape.want"
check trial-tree-shape

echo '== served-bytes-mask: the default manager session'

MANAGER=5c8c312d-fd22-5991-8bc8-ed8fa419a76a
OTHER=11111111-2222-4333-8444-555555555555
# pack_ids <uuid>...: the listing's id column, the ids' bytes as one base64url string.
pack_ids() {
  printf '%s' "$@" | tr -d - | perl -MMIME::Base64=encode_base64url -0777 -ne 'print encode_base64url(pack("H*", $_))'
}
# page <session id> <created_at> <event id> <first minute> <second delta> <second event id> <first created minute>
# <second created minute>: the two chat page lines that carry session values, in the server's spelling. <session id> is
# both the open session and the first row. CREATED_ENCODING adds members to the `$encoded` table.
page() {
  printf '    const SESSION_BOOTSTRAP = {"messages": [{"text": "a } \\" {"}], "session": {"created_at": "%s", ' "$2"
  printf '"created_by_event": {"event_id": "%s", "session_id": "%s"}, "id": "%s", ' "$3" "$1" "$1"
  printf '"round_ratings": {}, "updated_at": "%s"}, "usage": {"model": ""}};\n' "$2"
  printf '    const INITIAL_SESSIONS = {"$encoded":{"id": "uuid-b64", "updated_at": "delta"%s},' "${CREATED_ENCODING:-}"
  printf '"created_at":[%s,%s],' "$7" "$8"
  printf '"created_by_event":[{"event_id": "%s", "session_id": "%s"},{"event_id": "%s", "session_id": "%s"}],' \
    "$3" "$1" "$6" "$OTHER"
  printf '"id":"%s","updated_at":[%s,%s,-1440]};\n' "$(pack_ids "$1" "$OTHER")" "$4" "$5"
}
EVENT_A=aaaaaaaa-0000-4000-8000-000000000001
EVENT_B=bbbbbbbb-0000-4000-8000-000000000002
EVENT_C=cccccccc-0000-4000-8000-000000000003
T1=2026-01-01T10:00:00.000001Z
T2=2026-01-01T10:05:00.000002Z
# The second row's updated minute is 1000 in both trials: 1600 - 600 and 1605 - 605.
page "$MANAGER" "$T1" "$EVENT_A" 1600 -600 "$EVENT_C" 1700 900 | "$MASK" >"$ROOT/trial-one"
page "$MANAGER" "$T2" "$EVENT_B" 1605 -605 "$EVENT_C" 1706 900 | "$MASK" >"$ROOT/trial-two"
expect_same manager-values-equal "$ROOT/trial-one" "$ROOT/trial-two"

# differs <name> <page arguments>...: the masked page is not the masked page of the first trial.
differs() {
  page "${@:2}" | "$MASK" >"$ROOT/$1"
  if cmp -s -- "$ROOT/trial-one" "$ROOT/$1"; then fail "$1"; else pass "$1"; fi
}
differs second-row-time "$MANAGER" "$T1" "$EVENT_A" 1600 -599 "$EVENT_C" 1700 900
differs second-row-event-id "$MANAGER" "$T1" "$EVENT_A" 1600 -600 "$EVENT_B" 1700 900
differs second-row-created-at "$MANAGER" "$T1" "$EVENT_A" 1600 -600 "$EVENT_C" 1700 901
# A created_at column that `$encoded` names is in a form the mask does not know, so its first cell still differs.
CREATED_ENCODING=', "created_at": "delta"'
page "$MANAGER" "$T1" "$EVENT_A" 1600 -600 "$EVENT_C" 1700 900 | "$MASK" >"$ROOT/encoded-one"
page "$MANAGER" "$T1" "$EVENT_A" 1600 -600 "$EVENT_C" 1706 900 | "$MASK" >"$ROOT/encoded-two"
if cmp -s -- "$ROOT/encoded-one" "$ROOT/encoded-two"; then fail encoded-created-at; else pass encoded-created-at; fi
unset CREATED_ENCODING

# Without the manager session the page passes through, so another session's creation time and event id still differ.
page "$OTHER" "$T1" "$EVENT_A" 1600 -600 "$EVENT_C" 1700 900 >"$FIXTURES/no-manager.in"
cp -- "$FIXTURES/no-manager.in" "$FIXTURES/no-manager.want"
check no-manager
page "$OTHER" "$T2" "$EVENT_A" 1600 -600 "$EVENT_C" 1700 900 | "$MASK" >"$ROOT/other-created-at"
if cmp -s -- "$FIXTURES/no-manager.in" "$ROOT/other-created-at"; then fail other-created-at; else pass other-created-at; fi
# The listing alone: another session's created_at cell still differs.
page "$OTHER" "$T1" "$EVENT_A" 1600 -600 "$EVENT_C" 1706 900 | "$MASK" >"$ROOT/other-created-minute"
if cmp -s -- "$FIXTURES/no-manager.in" "$ROOT/other-created-minute"; then fail other-created-minute; else pass other-created-minute; fi

if (( failures > 0 )); then
  printf 'served-bytes-mask tests: %s failed\n' "$failures" >&2
  exit 1
fi
echo 'served-bytes-mask tests: all passed'
