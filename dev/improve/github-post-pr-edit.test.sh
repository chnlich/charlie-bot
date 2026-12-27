#!/usr/bin/env bash
# Runs github-post.sh pr-edit against a stub gh on PATH, so no call reaches GitHub. The leak check reads the body before
# the PATCH. A body shaped as the round's instructions describe passes: a Demo line, a View line whose session id the
# check admits, and the screenshots by file name. A body that carries a run id is refused, and so is a run id on the
# View line beside the session, because the check admits only the session value. Each refusal sends nothing.
#
#   dev/improve/github-post-pr-edit.test.sh
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
POST=$SCRIPT_DIR/github-post.sh

TMP_ROOT=$(mktemp -d)
trap 'rm -rf -- "$TMP_ROOT"' EXIT
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export HOME=$TMP_ROOT/home
export CHARLIEBOT_HOME=$TMP_ROOT/profile
export GH_LOG=$TMP_ROOT/gh.log
mkdir -p -- "$HOME/bin" "$CHARLIEBOT_HOME"
export PATH=$HOME/bin:$PATH
# The posting script requires one leak pattern before any text leaves.
printf 'improve-test-pattern-never-present\n' >"$CHARLIEBOT_HOME/skills_leak_patterns.local.txt"

# The stub gh records each call. It answers the PR's URL read and accepts the REST PATCH; any other call fails the case.
cat >"$HOME/bin/gh" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$GH_LOG"
case "$*" in
  # The branch `topic` has one merged pull request and no open one.
  *' -f head=chnlich:topic '*) printf 'closed 5927\n' ;;
  'api repos/chnlich/charlie-bot --jq .default_branch') printf 'main\n' ;;
  'api repos/chnlich/charlie-bot/pulls/5927 --jq .html_url') printf '%s\n' 'https://github.com/chnlich/charlie-bot/pull/5927' ;;
  'api -X PATCH repos/chnlich/charlie-bot/pulls/5927 -F body=@'*) ;;
  *) exit 1 ;;
esac
EOF
chmod 755 -- "$HOME/bin/gh"

SESSION=$(printf '%08x-%04x-4%03x-8%03x-%012x' 0x6b1d2c3e 0x4f5a 0xb6c 0xd7e 0x9f0a1b2c3d4e)
RUN=$(printf '%08x-%04x-4%03x-9%03x-%012x' 0x4f9c2a1e 0x7b3d 0xe8a 0xc01 0x2d5e6f7a8b9c)

cat >"$TMP_ROOT/shaped.md" <<EOF
Shows the sidebar search row at the desktop and phone widths.

Demo: sidebar-search-after-1280.png
View: /?session=$SESSION
Before and after screenshots, by file name:
- sidebar-search-before-1280.png, sidebar-search-after-1280.png
- sidebar-search-before-390.png, sidebar-search-after-390.png

## Evidence
The search row keeps its width at both sizes, and the click result shows the change.
EOF

cat >"$TMP_ROOT/run-line.md" <<EOF
Shows the sidebar search row at the desktop and phone widths.

Run: $RUN

## Evidence
The search row keeps its width at both sizes.
EOF

cat >"$TMP_ROOT/run-on-view.md" <<EOF
Shows the sidebar search row at the desktop and phone widths.

Demo: sidebar-search-after-1280.png
View: /?session=$SESSION&run=$RUN

## Evidence
The search row keeps its width at both sizes.
EOF

case_name=
got=0
fail_case() {
  printf 'FAIL %s: %s\n' "$case_name" "$*" >&2
  cat -- "$TMP_ROOT/stderr" >&2 2>/dev/null || true
  exit 1
}

# run_pr_edit <body file>: run pr-edit of PR 5927 with the body. The status goes to got, the stdout and stderr to their
# files under TMP_ROOT, and the gh calls to GH_LOG.
run_pr_edit() {
  local status=0
  rm -f -- "$GH_LOG"
  "$POST" pr-edit --body-file "$1" --repo chnlich/charlie-bot 5927 >"$TMP_ROOT/stdout" 2>"$TMP_ROOT/stderr" || status=$?
  got=$status
}

# expect_sent <body file>: the body passes the leak check and the PATCH carries it.
expect_sent() {
  run_pr_edit "$1"
  (( got == 0 )) || fail_case "exit $got, want 0; stderr: $(<"$TMP_ROOT/stderr")"
  grep -qF 'https://github.com/chnlich/charlie-bot/pull/5927' "$TMP_ROOT/stdout" \
    || fail_case "stdout does not print the PR URL: $(<"$TMP_ROOT/stdout")"
  grep -qF "api -X PATCH repos/chnlich/charlie-bot/pulls/5927 -F body=@$1" "$GH_LOG" \
    || fail_case "the PATCH does not carry the body: $(<"$GH_LOG")"
}

# expect_refused <body file>: the leak check refuses the body, and no gh call reaches GitHub.
expect_refused() {
  run_pr_edit "$1"
  (( got == 1 )) || fail_case "exit $got, want 1"
  grep -qF 'host-leak check hit in body; nothing was sent' "$TMP_ROOT/stderr" \
    || fail_case "the refusal does not name the body"
  if [[ -e $GH_LOG ]]; then
    fail_case "gh was called: $(<"$GH_LOG")"
  fi
}

case_name='a body shaped as the round instructions describe'
expect_sent "$TMP_ROOT/shaped.md"

case_name='a branch selector finds the merged pull request of the branch'
rm -f -- "$GH_LOG"
"$POST" pr-edit --body-file "$TMP_ROOT/shaped.md" --repo chnlich/charlie-bot topic >"$TMP_ROOT/stdout" \
  2>"$TMP_ROOT/stderr" || fail_case "exit $?, want 0"
grep -qF 'api -X PATCH repos/chnlich/charlie-bot/pulls/5927 ' "$GH_LOG" || fail_case "no PATCH: $(<"$GH_LOG")"

case_name='a body with a run id on its own line'
expect_refused "$TMP_ROOT/run-line.md"

case_name='a body with a run id on the View line beside the session'
expect_refused "$TMP_ROOT/run-on-view.md"

printf 'github-post pr-edit tests passed\n'
