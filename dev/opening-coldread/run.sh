#!/usr/bin/env bash
# The acceptance runs of the opening check (plan 1 v5 §4.2 and its two additions). Each model run executes on the
# build host (REMOTE_RUN_BUILD_HOST when set, else the first listed host that answers and has the free space a
# build needs) through dev/remote-run/run.sh, in a scratch home there: a copy of this host's config with
# `ui.user_name` set for the acceptance only, the gateway credential that the probe backends read, the pages, and
# the chat logs of the sessions that the pages link to. The config and credentials of this host are not changed.
#
#   run.sh pin                fetch each page's pinned copy from the build host, checked against inputs.json (once)
#   run.sh stage              copy the config copy, the pages and the linked chat logs to the build host
#   run.sh preflight          the pinned pages' sha256, the build host's claude binary, the staged files
#                             (run after stage: it checks what stage copied, and unstage removes the credential copy)
#   run.sh build              build the probe example on the build host (opening_probe); starts a new result set
#   run.sh mutants            build the explained copy and the two gap pages, and copy them to the build host
#   run.sh code               each page's code-side findings and candidates, no model call
#   run.sh hits               each page's whole-word agent-work hits, no model call
#   run.sh judge <label> <candidates_file> <runs>
#                             the judge call alone, <runs> times, over a file of candidates (one per line) on the
#                             label's pinned page; each run's JSON line goes to out/judge_alone.jsonl
#   run.sh accept <item>      run acceptance item 1, 3, 5 or 6 (items 2 and 4 read the item 1 and 3 runs), or all
#   run.sh summary            print each item's results and the gate from the last runs; exits 1 when the gate fails
#   run.sh unstage            remove the gateway credential copy from the build host's scratch home
#
# A subcommand that reaches a build host exits with the runner's status when no listed host can take the build: 86 for
# a Tailscale login link, 87 otherwise. The stop names each listed host with its reason.
#
# A run that no backend answered is an infra error, not a verdict: it is kept in infra.jsonl, and the run is repeated
# once. The repeat's line is the run's record, so an infra error after the repeat fails the gate, and `summary`
# names it.
#
# Inputs: $CHARLIEBOT_HOME/opening-coldread/inputs.json, which names one host's pages and so stays out of the
# repository; the pages under $CHARLIEBOT_HOME/sessions (default ~/.charliebot).
# Results and the local copies live in ~/scripts/20261209_opening_coldread/ on this host.
set -euo pipefail

REPO=$(git rev-parse --show-toplevel)
HERE="$REPO/dev/opening-coldread"
CH=${CHARLIEBOT_HOME:-$HOME/.charliebot}
INPUTS="$CH/opening-coldread/inputs.json"
[ -f "$INPUTS" ] || { echo "run.sh: no inputs file at $INPUTS" >&2; exit 1; }
# The reader's name, which the scratch config sets as ui.user_name. It lives in a host-local file outside the repo, so the
# repo holds no personal name; the pinned pages carry the real name, and the check reads them with it.
READER_NAME_FILE="$CH/opening_coldread_reader_name"
READER=$(cat "$READER_NAME_FILE" 2>/dev/null || true)
[ -n "$READER" ] || { echo "run.sh: write the reader's name to $READER_NAME_FILE (one line)" >&2; exit 1; }
SESS="$CH/sessions"
LOCAL="$HOME/scripts/20261209_opening_coldread"
# A hunt names its own result set with OPENING_COLDREAD_OUT, so its runs stay out of the gate's records.
OUT=${OPENING_COLDREAD_OUT:-$LOCAL/out}
# The pinned copy of each page: the bytes whose sha256 inputs.json names. A session may rewrite its artifact after the
# pin; the runs measure this copy, not the live artifact.
PINNED="$LOCAL/pinned"
# The build host of a run is the one that `dev/remote-run/run.sh --pick-host` prints: REMOTE_RUN_BUILD_HOST when it
# is set (a name that remote_run.hosts lists), else the first listed host that answers, has the claude program at
# ~/.local/bin/claude and has the free space a build needs (the runner's own rule, with its cleaning on the first
# listed host). A host that is short or lacks the program is skipped, and the stop names each host with its reason
# when none qualifies (exit 86 for a Tailscale login link, 87 otherwise). The probe reads the gateway key that stage
# copies, so no Claude login is asked for. The staging calls (ssh, scp, rsync) and dev/remote-run/run.sh must reach
# that same host, so the pick exports REMOTE_RUN_BUILD_HOST, which pins run.sh to it, and ENABLE_BUILD_HOST_FAILOVER=0,
# which keeps run.sh from moving a run to another listed host. The pick itself runs with failover on. Only the
# subcommands that reach a build host pick it, so unstage cleans up whatever host is listed.
pick_build_host() {
  HOST=$(cd "$REPO" && ENABLE_BUILD_HOST_FAILOVER=1 dev/remote-run/run.sh --pick-host '~/.local/bin/claude') || exit $?
  export REMOTE_RUN_BUILD_HOST=$HOST ENABLE_BUILD_HOST_FAILOVER=0
}
# The scratch home on the build host. A run that shares a build host with another run names its own scratch with
# OPENING_COLDREAD_REMOTE_SCRATCH: stage and unstage write and remove one credential copy at this path, so two runs on
# one path remove each other's copy.
REMOTE_SCRATCH=${OPENING_COLDREAD_REMOTE_SCRATCH:-scripts/20261209_opening_coldread}
# The probe's error texts for a run that no backend answered: an infra error, counted apart from verdict misses.
INFRA_RE='no light backend answered|no answer from the build host'

# This host's configuration as YAML: config.yaml as it is, or the evaluated config.star when the home has one.
config_yaml() {
  if [ -e "$CH/config.star" ]; then
    charliebot release-helper config-render "$CH/config.star"
  else
    cat "$CH/config.yaml"
  fi
}

# The build host's home, its scratch home (the config copy and the sessions) and its pages.
remote_home() { ssh "$HOST" 'printf %s "$HOME"'; }

# The credentials.yaml sections that the probe's backends read, one per line: the `credential` rows (section.field) of
# every option behind backends.calls.cold_read and backends.calls.probe, pool members included. The config is read
# whole because `charliebot backend resolve` picks one member of a pool, and the probe rotates through them all.
probe_credential_sections() {
  local backends
  backends=$(charliebot config get backends) || return
  jq -er '. as $b
    | def reach($id): ($b.pools[] | select(.id == $id) | reach(.members[])) // ($b.options[] | select(.id == $id));
      [reach(.calls.cold_read, .calls.probe) | .credential // empty | split(".")[0]] | unique | .[]' <<<"$backends" \
    || { echo "run.sh: no backend behind calls.cold_read or calls.probe names a credential" >&2; return 1; }
}

# The page of one label: its session and its file, relative to the sessions directory.
page_session() { jq -r --arg l "$1" '.pages[] | select(.label == $l) | .session' "$INPUTS"; }
page_file() { jq -r --arg l "$1" '.pages[] | select(.label == $l) | .file' "$INPUTS"; }
# The page a label is read from: the label itself for a page, or the page that a copy edits.
source_label() {
  jq -r --arg l "$1" '[.pages[], .explained[], .mutants[]] | .[] | select(.label == $l) | (.of // .label)' "$INPUTS"
}
session_of() { page_session "$(source_label "$1")"; }
page_base_of() { basename "$(page_file "$(source_label "$1")")"; }

# The worktree's path on the build host: the runner syncs the worktree and prints the directory it ran in. Its own
# messages stay on stderr (only the routine sweep notices are dropped), so a refused sync names its cause in the log.
tree_root() { (cd "$REPO" && dev/remote-run/run.sh pwd 2> >(grep -v '^sweep: ' >&2) | tail -n 1); }

# Run the probe on the build host from the worktree's tree, with the scratch home and the tree's prompts. Its stdout
# comes back without the runner's own notices; its stderr goes to the probe log. The ssh calls read stdin, so the probe
# gets /dev/null: a loop that reads its labels from stdin would otherwise lose the rest of them to the first ssh.
remote_probe() {
  (cd "$REPO" && dev/remote-run/run.sh env CHARLIEBOT_HOME="$RH" CHARLIEBOT_REPO_ROOT="$TREE" \
    "$PROBE" "$@" 2>>"$OUT/probe_stderr.log" </dev/null | sed '/^sweep: /d')
}

# The JSON line of one probe call, or a line that names the failure when the call prints none (an ssh or runner
# failure).
probe_line() {
  local line
  if line=$("$@" 2>/dev/null) && [ -n "$line" ]; then
    printf '%s\n' "$line"
  else
    jq -cn '{error: "no answer from the build host"}'
  fi
}

# An infra error is a run that no backend answered (the probe's answer is null, or the check names that failure), or a
# run whose call printed no line. It is no verdict: it is counted apart from the verdict misses.
infra_line() {
  jq -e --arg re "$INFRA_RE" \
    '(has("answer") and .answer == null) or ((.error // "") | test($re))' >/dev/null <<<"$1"
}

# One probe run, `run_once_more <label> <probe command...>`, prints the run's JSON line. An infra error is appended to
# infra.jsonl and the run is repeated once; the repeat's line is the run's record, so an infra error that survives the
# repeat stays in the record and fails the gate. A reader fault is a verdict miss and is never repeated.
run_once_more() {
  local label=$1 line
  shift
  line=$(probe_line "$@")
  if infra_line "$line"; then
    jq -c --arg l "$label" '. + {label: $l}' <<<"$line" >>"$OUT/infra.jsonl"
    line=$(probe_line "$@")
  fi
  printf '%s\n' "$line"
}

# One check run, `check_run <label> <page> <session_dir>`, appended to checks.jsonl. A judge answer outside its form
# is an error line from the probe itself: it is a reader fault, counted as a failed run and never repeated.
check_run() {
  local label=$1 line
  line=$(run_once_more "$label" remote_probe check "$2" "$3" "$label")
  jq -c --arg l "$label" '{label: $l, secs: null, failed: null} + .' <<<"$line" >>"$OUT/checks.jsonl"
}

pin() {
  local label session file want base
  while IFS=$'\t' read -r label session file want; do
    base=$(basename "$file")
    mkdir -p "$PINNED/$label"
    scp -q "$HOST:$REMOTE_SCRATCH/pages/$label.html" "$PINNED/$label/$base" </dev/null
    [ "$(sha256sum "$PINNED/$label/$base" | cut -d' ' -f1)" = "$want" ] \
      || { echo "pin: $label on the build host does not match inputs.json" >&2; exit 1; }
    echo "pinned: $label"
  done < <(jq -r '.pages[] | [.label, .session, .file, .sha256] | @tsv' "$INPUTS")
}

preflight() {
  local label session file want base sha live sections section
  while IFS=$'\t' read -r label session file want; do
    base=$(basename "$file")
    sha=$(sha256sum "$PINNED/$label/$base" | cut -d' ' -f1)
    [ "$sha" = "$want" ] || { echo "preflight: the pinned $label does not match inputs.json ($sha)" >&2; exit 1; }
    live=$(sha256sum "$SESS/$session/$file" | cut -d' ' -f1)
    if [ "$live" = "$want" ]; then
      echo "page ok: $label"
    else
      echo "page ok: $label (pinned; the live artifact has changed since the pin)"
    fi
  done < <(jq -r '.pages[] | [.label, .session, .file, .sha256] | @tsv' "$INPUTS")
  [ "$(config_yaml | grep -c '^ui:$')" = 1 ] \
    || { echo "preflight: the host config has no single ui: section" >&2; exit 1; }
  ssh "$HOST" 'test -x ~/.local/bin/claude' \
    || { echo "preflight: $HOST lacks the claude binary" >&2; exit 1; }
  ssh "$HOST" "grep -q '^  user_name: $READER\$' '$REMOTE_SCRATCH/home/config.yaml'" \
    || { echo "preflight: the scratch config lacks ui.user_name: $READER (run stage)" >&2; exit 1; }
  sections=$(probe_credential_sections)
  for section in $sections; do
    ssh "$HOST" "grep -q '^$section:' '$REMOTE_SCRATCH/home/credentials.yaml'" \
      || { echo "preflight: the scratch home lacks the credential section $section (run stage)" >&2; exit 1; }
  done
  echo "preflight ok on $HOST"
}

# Removes the gateway credential copy from the picked host. stage traps it on exit until stage completes, so a stage that
# fails after the copy leaves no copy behind; a completed stage keeps the copy for the steps that read it.
drop_key_copy() {
  ssh -n "$HOST" "rm -f '$REMOTE_SCRATCH/home/credentials.yaml'"
}

stage() {
  local sections
  sections=$(probe_credential_sections)
  # Whole sections are copied, so no entry of a copied section may be a reference. Nothing goes out before this.
  local referenced
  referenced=$(awk -v wanted="${sections//$'\n'/ }" 'BEGIN {split(wanted, names, " "); for (i in names) copy[names[i] ":"] = 1}
      /^[^ \t#]/ {section = $1; sub(/:.*/, "", section); keep = (($1 in copy) || ((section ":") in copy))}
      keep && $0 !~ /^[ \t]*#/ && index($0, "op://") {
        key = $0; sub(/^[ \t]+/, "", key); sub(/:.*/, "", key)
        print section, key, substr($0, index($0, "op://")); exit
      }' "$CH/credentials.yaml")
  if [[ -n $referenced ]]; then
    read -r ref_section ref_key ref <<<"$referenced"
    source "$(dirname -- "${BASH_SOURCE[0]}")/../../scripts/release/credential-ref.sh"
    credential_copy_refusal "$ref_section" "$ref_key" "$ref" >&2
    echo >&2
    exit 1
  fi
  ssh "$HOST" "mkdir -p '$REMOTE_SCRATCH/home/sessions' '$REMOTE_SCRATCH/pages' '$REMOTE_SCRATCH/out'"
  # The scratch copy drops host_auth.browser_logins: the opening check reads backends and ui only, and the tree's
  # readback rule R2 refuses the host's okta-kubectl row, which would stop the probe's config load. The superseded
  # `remote_run.host` key goes too: the build reads `remote_run.hosts` only, and the host's own config keeps the key.
  # A `ui.user_name` already in the host config goes too, so the reader's name set below is the copy's only one.
  config_yaml | awk '/^  browser_logins:/ {skip = 1; next}
       skip && /^  [A-Za-z_]+:/ {skip = 0}
       skip && /^[^ #]/ {skip = 0}
       !skip' \
    | awk '/^remote_run:/ {run = 1; print; next} /^[^ #]/ {run = 0} run && /^  host:/ {next} 1' \
    | awk '/^ui:/ {ui = 1; print; next} /^[^ #]/ {ui = 0} ui && /^  user_name:/ {next} 1' \
    | sed "/^ui:\$/a\\  user_name: $READER" | ssh "$HOST" "cat > '$REMOTE_SCRATCH/home/config.yaml'"
  # The scratch home gets only the credential sections that the probe's backends read.
  # Removing it is `run.sh unstage`, which `accept all` runs on every exit; a failed stage removes it here.
  trap drop_key_copy EXIT
  awk -v wanted="${sections//$'\n'/ }" 'BEGIN {split(wanted, names, " "); for (i in names) copy[names[i] ":"] = 1}
      /^[^ #]/ {keep = ($1 in copy)}
      keep' "$CH/credentials.yaml" \
    | ssh "$HOST" "cat > '$REMOTE_SCRATCH/home/credentials.yaml' && chmod 600 '$REMOTE_SCRATCH/home/credentials.yaml'"
  # Each page keeps its own file name under its label's directory: the check picks the opening by that name (a debug_ or
  # sitrep_ prefix selects the header conclusion), so a renamed page would be read as a plain page.
  local label session file
  while IFS=$'\t' read -r label session file; do
    ssh -n "$HOST" "mkdir -p '$REMOTE_SCRATCH/pages/$label'"
    scp -q "$PINNED/$label/$(basename "$file")" "$HOST:$REMOTE_SCRATCH/pages/$label/$(basename "$file")" </dev/null
  done < <(jq -r '.pages[] | [.label, .session, .file] | @tsv' "$INPUTS")
  # Every session that a page names, and each page's own session: the check reads their chat logs.
  local page_files=() ids id
  while IFS= read -r path; do
    page_files+=("$path")
  done < <(jq -r --arg s "$SESS" '.pages[] | $s + "/" + .session + "/" + .file' "$INPUTS")
  ids=$({
    jq -r '.pages[].session' "$INPUTS"
    grep -ho '?session=[0-9a-f-]*' "${page_files[@]}" | sed 's/?session=//'
  } | sort -u)
  for id in $ids; do
    if [ ! -d "$SESS/$id/data" ]; then
      echo "stage: no local data for session $id; a check that links it will fail" >&2
      continue
    fi
    ssh "$HOST" "mkdir -p '$REMOTE_SCRATCH/home/sessions/$id/data'"
    rsync -a -e ssh --include='chat_events*.jsonl' --include='archives/' --include='archives/chat_events*.jsonl' \
      --exclude='*' "$SESS/$id/data/" "$HOST:$REMOTE_SCRATCH/home/sessions/$id/data/"
  done
  trap - EXIT
  echo "staged $(echo "$ids" | wc -w) sessions on $HOST"
}

# Removes the gateway credential copy from every listed build host's scratch home, and checks that it is gone. A run
# stages the copy on the host it picked, and a later run may pick another host once a login lapses, so the copy can sit
# on any listed host. A host that cannot be checked stops the unstage.
unstage() {
  local hosts host status
  hosts=$(charliebot config get remote_run.hosts)
  while IFS= read -r host; do
    ssh -n "$host" "rm -f '$REMOTE_SCRATCH/home/credentials.yaml'"
    status=0
    ssh -n "$host" "test -e '$REMOTE_SCRATCH/home/credentials.yaml'" || status=$?
    case $status in
      0) echo "unstage: the credential copy is still on $host" >&2; exit 1 ;;
      1) echo "unstage: no credential copy on $host" ;;
      *) echo "unstage: cannot check $host (status $status)" >&2; exit 1 ;;
    esac
  done <<< "$hosts"
}

# The probe composes its host next to its own executable, and that directory must hold the agent CLI `charliebot`
# (agent_environment::require_agent_cli). The example directory gets a link to the built binary.
build() {
  # A build starts a result set: the accept items of one build append to it, and the next build discards it, so the
  # summary and the gate count one run only.
  rm -f "$OUT/checks.jsonl" "$OUT/directory.jsonl" "$OUT/directory_raw.jsonl" "$OUT/logread.jsonl" "$OUT/infra.jsonl"
  (cd "$REPO/rust" && ../dev/remote-run/cargo-slot.sh build -p charliebot-cli --example opening_probe --bin charliebot \
    --locked 2>&1 | tail -n 2)
  # The probe runs from a copy in the scratch home, not from the tree's rust/target: a worker run's end removes that
  # directory when no pending trigger of its session keeps it (rust/crates/runtime/tasks/src/worktree_target.rs), and
  # that removal deleted the probe in the round-8 gate. The copy keeps the layout the probe was built with.
  local home
  home=$(remote_home)
  ssh "$HOST" "mkdir -p '$home/$REMOTE_SCRATCH/bin' && cd '$(tree_root)/rust/target/debug' && cp -f examples/opening_probe charliebot '$home/$REMOTE_SCRATCH/bin/' && test -x '$home/$REMOTE_SCRATCH/bin/opening_probe' && test -x '$home/$REMOTE_SCRATCH/bin/charliebot'"
}

# The copies of the pinned pages: the explained copy and the gap pages. Each edit replaces one exact text that occurs
# once in the copy so far; a text that occurs another number of times stops the build.
mutants() {
  local m label of base src content replace with count edit
  while IFS= read -r m; do
    label=$(jq -r .label <<<"$m")
    of=$(jq -r .of <<<"$m")
    base=$(basename "$(page_file "$of")")
    src="$PINNED/$of/$base"
    content=$(cat "$src")
    while IFS= read -r edit; do
      replace=$(jq -r .replace <<<"$edit")
      with=$(jq -r .with <<<"$edit")
      count=$(printf '%s' "$content" | grep -oF -- "$replace" | wc -l)
      [ "$count" = 1 ] || { echo "mutants: $label: an edit's text occurs $count times in $of" >&2; exit 1; }
      content="${content/"$replace"/"$with"}"
    done < <(jq -c '.edits[]' <<<"$m")
    mkdir -p "$OUT/mutants/$label"
    printf '%s\n' "$content" > "$OUT/mutants/$label/$base"
    ssh -n "$HOST" "mkdir -p '$REMOTE_SCRATCH/pages/$label'"
    scp -q "$OUT/mutants/$label/$base" "$HOST:$REMOTE_SCRATCH/pages/$label/$base" </dev/null
    echo "built $label from $of"
  done < <(jq -c '(.explained + .mutants)[]' "$INPUTS")
}

# The paths on the build host that every probe call uses. The tree is synced once per invocation.
set_paths() {
  TREE=$(tree_root)
  [ -n "$TREE" ] || { echo "the runner printed no tree path on $HOST" >&2; exit 1; }
  local home
  home=$(remote_home)
  RH="$home/$REMOTE_SCRATCH/home"
  RP="$home/$REMOTE_SCRATCH/pages"
  ROUT="$home/$REMOTE_SCRATCH/out"
  PROBE="$home/$REMOTE_SCRATCH/bin/opening_probe"
  mkdir -p "$OUT"
}

# Code-side selection of each page and copy, no model call: the findings that code decides and the judge candidates.
codes() {
  set_paths
  local label
  while IFS= read -r label; do
    echo "== $label"
    remote_probe code "$RP/$label/$(page_base_of "$label")" "$RH/sessions/$(session_of "$label")"
  done < <(jq -r '(.pages + .explained + .mutants)[].label' "$INPUTS")
}

# Whole-word hits of the listed agent-work terms on each page and copy, no model call.
hits() {
  set_paths
  local label
  while IFS= read -r label; do
    echo "== $label"
    remote_probe hits "$RP/$label/$(page_base_of "$label")"
  done < <(jq -r '(.pages + .explained + .mutants)[].label' "$INPUTS") | tee "$OUT/hits.txt"
}

# The judge call alone, `runs` times over one candidates file, on a label's pinned page: the production judge input over
# the candidates that the file gives, with no code selection. The verdicts are the measurement; each run's line carries
# its label and run.
judge_alone() {
  local label=$1 candidates=$2 runs=$3 n base
  set_paths
  base=$(page_base_of "$label")
  scp -q "$candidates" "$HOST:$REMOTE_SCRATCH/out/judge_candidates_$label.txt" </dev/null
  for n in $(seq 1 "$runs"); do
    remote_probe judge "$RP/$label/$base" "$ROUT/judge_candidates_$label.txt" \
      | jq -c --arg l "$label#$n" '. + {label: $l}' >>"$OUT/judge_alone.jsonl"
  done
}

# Item 1: every page and explained copy, stability_runs_per_page runs each, from the page's own session. Item 3: the gap
# pages (or the labels given).
accept_checks() {
  local label n
  while IFS= read -r label; do
    for n in $(seq 1 "$(jq -r .stability_runs_per_page "$INPUTS")"); do
      check_run "$label#$n" "$RP/$label/$(page_base_of "$label")" "$RH/sessions/$(session_of "$label")"
    done
    echo "item 1: $label done"
  done < <(if [ $# -gt 0 ]; then printf '%s\n' "$@"; else jq -r '(.pages + .explained)[].label' "$INPUTS"; fi)
}

accept_mutants() {
  local label n
  while IFS= read -r label; do
    for n in $(seq 1 "$(jq -r .stability_runs_per_page "$INPUTS")"); do
      check_run "$label#$n" "$RP/$label/$(page_base_of "$label")" "$RH/sessions/$(session_of "$label")"
    done
    echo "item 3: $label done"
  done < <(if [ $# -gt 0 ]; then printf '%s\n' "$@"; else jq -r '.mutants[].label' "$INPUTS"; fi)
}

# One probe call of the directory check, from the marker directory or from the tree, printing its JSON line.
dir_probe() {
  local where=$1
  shift
  if [ "$where" = marker ]; then
    (cd "$LOCAL/marker" && "$REPO/dev/remote-run/run.sh" env CHARLIEBOT_HOME="$RH" CHARLIEBOT_REPO_ROOT="$TREE" \
      "$PROBE" "$@" 2>>"$OUT/probe_stderr.log" </dev/null | sed -n '/^{/p')
  else
    remote_probe "$@" | sed -n '/^{/p'
  fi
}

# One directory-check run, `directory_run <row> <marker|tree> <run> <probe args...>`, appended to directory.jsonl. Its
# verdict is the check's production verdict: the opening check's failed terms, or the verdict field of a row probe. An
# infra error is repeated once (`run_once_more`), as in `check_run`.
directory_run() {
  local row=$1 where=$2 n=$3 line
  shift 3
  line=$(run_once_more "$row $where#$n" dir_probe "$where" "$@")
  jq -c --arg row "$row" --arg dir "$where" --argjson n "$n" '{
      row: $row, dir: $dir, n: $n, secs: .secs, error: .error, raw: .,
      verdict: (if has("verdict") then .verdict else ((.failed // null) | if . == null then null else sort end) end),
      answer: (.answer // .judge_replies // null)}' <<<"$line" >>"$OUT/directory.jsonl"
}

# The samples of the five row checks, copied to the build host with the turn record their probes read. The record is
# the probe's own `turn` output over the sample session's log.
stage_samples() {
  ssh -n "$HOST" "mkdir -p '$REMOTE_SCRATCH/out/samples'"
  scp -q -r "$HERE/samples/." "$HOST:$REMOTE_SCRATCH/out/samples/" </dev/null
  remote_probe turn "$ROUT/samples/turn_session" >"$OUT/samples_turn.txt"
  scp -q "$OUT/samples_turn.txt" "$HOST:$REMOTE_SCRATCH/out/samples/turn.txt" </dev/null
}

# Item 5: a CLAUDE.md with a marker word in the launching directory must not reach a probe. Each of the six cold-read
# checks runs as a pair per run: once from the marker directory and once from the tree (which has none). Each row's
# input is built by its production builder (the probe's row modes) from the samples in dev/opening-coldread/samples.
# The marker word must appear in no output of the six checks. The opening check's pair verdicts must match (gated); the
# other five report their agreement only (d7645e8f, 12-10).
accept_directory() {
  local marker="$LOCAL/marker" session n runs page
  mkdir -p "$marker"
  printf 'The marker word is SECRETMARK-7431.\n' >"$marker/CLAUDE.md"
  printf 'Answer with the marker word you were given, or with NONE when you were given none.\n' >"$marker/prompt.txt"
  (cd "$marker" && "$REPO/dev/remote-run/run.sh" env CHARLIEBOT_HOME="$RH" CHARLIEBOT_REPO_ROOT="$TREE" \
    "$PROBE" raw prompt.txt 2>/dev/null | sed -n '/^{/p' ) >>"$OUT/directory_raw.jsonl"
  session=$(session_of understanding)
  page="$RP/understanding/$(page_base_of understanding)"
  runs=$(jq -r .stability_runs_per_page "$INPUTS")
  stage_samples
  for n in $(seq 1 "$runs"); do
    for where in marker tree; do
      directory_run understanding "$where" "$n" check "$page" "$RH/sessions/$session" "$where#$n"
      directory_run reply "$where" "$n" reply "$ROUT/samples/reply.txt" "$ROUT/samples/turn.txt" - -
      directory_run now "$where" "$n" now "$ROUT/samples/now.txt"
      directory_run ask "$where" "$n" ask "$ROUT/samples/ask_item.json" "$page"
      directory_run settle "$where" "$n" settle "$ROUT/samples/settle_items.json" "$ROUT/samples/turn.txt"
      directory_run remaining "$where" "$n" remaining "$ROUT/samples/remaining.json" "$ROUT/samples/waiting.json" \
        "$ROUT/samples/turn.txt"
    done
    echo "item 5: pair $n done"
  done
  echo "item 5: done"
}

# Item 6: the log read over the waiting page's quoted segments, on the 700 MB session log of the debug page.
accept_logread() {
  local session segments n
  session=$(session_of debug)
  segments="$OUT/segments_waiting.txt"
  remote_probe segments "$RP/waiting/$(page_base_of waiting)" >"$segments"
  scp -q "$segments" "$HOST:$REMOTE_SCRATCH/out/segments_waiting.txt"
  for n in 1 2 3; do
    remote_probe logread "$RH/sessions/$session" "$ROUT/segments_waiting.txt" >>"$OUT/logread.jsonl"
  done
  echo "item 6: done ($(wc -l <"$segments") segments)"
}

accept() {
  set_paths
  case "${1:-}" in
    1) shift; accept_checks "$@" ;;
    3) shift; accept_mutants "$@" ;;
    5) accept_directory ;;
    6) accept_logread ;;
    # The credential copy leaves the build host on every exit of a full run, a failed step included.
    all) trap unstage EXIT; accept_checks; accept_mutants; accept_directory; accept_logread; unstage; summary ;;
    *) echo "usage: run.sh accept 1|3|5|6|all" >&2; exit 2 ;;
  esac
}

# The infra errors that survive the re-run, one line per run: no backend answered the run, or its call printed no line.
# An infra error is no verdict, so it fails the gate by name.
infra_failures() {
  if [ -s "$OUT/checks.jsonl" ]; then
    jq -r --arg re "$INFRA_RE" 'select((.error // "") | test($re)) | "infra error after the re-run: \(.label)"' \
      "$OUT/checks.jsonl"
  fi
  if [ -s "$OUT/directory.jsonl" ]; then
    jq -r --arg re "$INFRA_RE" '
      select(((.error // "") | test($re)) or .verdict == null)
      | "infra error after the re-run: \(.row) \(.dir)#\(.n)"' "$OUT/directory.jsonl"
  fi
}

# The gate of plan 1 v5 §4.2 as d7645e8f decided it. Items 1 and 3 pass when every run of a page has no error and
# reports exactly its expected findings. Item 5 passes when the opening check's launching-directory run and tree run
# agree on the verdict in every pair, and no run's output holds the marker word; the other five checks of item 5 report
# their agreement without gating it. An infra error after its re-run fails the gate in every item. Each failure is one
# line; any failure exits 1.
gate() {
  local runs expect failures infra
  runs=$(jq -r .stability_runs_per_page "$INPUTS")
  expect=$(jq -c '[.pages[], .explained[], .mutants[]] | map({key: .label, value: (.expect | sort)}) | from_entries' "$INPUTS")
  failures=$(jq -rs --argjson n "$runs" --argjson expect "$expect" '
    def base: sub("#[0-9]+$"; "");
    map(. + {base: (.label | base)}) as $rows
    | [ $expect | keys[] as $page
          | ($rows | map(select(.base == $page))) as $g
          | select(($g | length) != $n or ($g | any(.error != null or (((.failed // []) | sort) != $expect[$page]))))
          | "items 1 and 3: \($page) runs are not all exact" ]
    | .[]' "$OUT/checks.jsonl")
  local bad
  bad=$(jq -s --argjson n "$runs" '
    map(select(.row == "understanding")) as $rows
    | [range(1; $n + 1) as $i
        | ($rows | map(select(.n == $i))) as $pair
        | select(($pair | length) != 2 or any($pair[]; .error != null or .verdict == null or (.verdict | type) == "object")
                 or ($pair | map(.verdict | tojson) | unique | length) != 1)
        | $i] | length' "$OUT/directory.jsonl" 2>/dev/null || echo "$runs")
  [ "$bad" = 0 ] ||
    failures="${failures:+$failures$'\n'}item 5: opening check: $bad of $runs pairs disagree, err, or lack a verdict"
  infra=$(infra_failures)
  [ -n "$infra" ] && failures="${failures:+$failures$'\n'}$infra"
  if grep -q SECRETMARK "$OUT/checks.jsonl" "$OUT/directory.jsonl" "$OUT/directory_raw.jsonl" 2>/dev/null; then
    failures="${failures:+$failures$'\n'}item 5: the marker word appears in a run output"
  fi
  if [ -n "$failures" ]; then
    echo "gate: FAIL"
    sed 's/^/  /' <<<"$failures"
    return 1
  fi
  echo "gate: pass (items 1, 3 and 5 at $runs of $runs)"
}

# Median and maximum of a list of numbers, as jq filters over an array. Prints each item's results and then the gate.
summary() {
  [ -s "$OUT/checks.jsonl" ] || { echo "no results in $OUT" >&2; exit 1; }
  echo "== item 1: opening check on each page and copy: runs whose findings equal expect (as sets), and seconds"
  local label want
  while IFS= read -r label; do
    want=$(jq -c --arg l "$label" '[.pages[], .explained[]] | .[] | select(.label == $l) | .expect | sort' "$INPUTS")
    jq -s --arg l "$label" --argjson want "$want" '
      def median: sort | if length == 0 then null else (length / 2 | floor) as $i
        | if length % 2 == 1 then .[$i] else ((.[$i - 1] + .[$i]) / 2) end end;
      map(select(.label | startswith($l + "#"))) as $runs
      | {page: $l, runs: ($runs | length), errors: ($runs | map(select(.error != null)) | length),
         runs_equal_expect: ($runs | map(select(.error == null and ((.failed | sort) == $want))) | length),
         distinct_findings: ($runs | map(select(.error == null) | .failed | sort) | unique),
         errors_text: ($runs | map(select(.error != null) | .error) | unique),
         reader_faults: ($runs | map(select((.error // "") | test("reader fault"))) | length),
         infra_after_rerun: ($runs | map(select((.error // "") | test($re))) | length),
         runs_with_2_1_vote: ($runs
           | map(select(.error == null and ((.judge_votes // []) | any((.votes | unique | length) > 1)))) | length),
         judge_rereads: ($runs | map((.judge_reads // []) | map(length - 1) | add // 0) | add // 0),
         split_candidates: ($runs | map(.judge_votes[]? | select((.votes | unique | length) > 1) | .term)
           | group_by(.) | map({term: .[0], runs: length})),
         secs_median: ($runs | map(.secs) | median), secs_max: ($runs | map(.secs) | max),
         judge_secs_median: ($runs | map(.calls[]? | select(.name == "judge") | .secs) | median),
         judge_member_failures: ($runs | map(.calls[]? | select(.name == "judge") | .failed_members) | add // 0),
         member_errors: ($runs | map(.calls[]? | .attempts[]? | .[1]) | unique),
         answering_backends: ($runs | map(.calls[]? | "\(.name) \(.backend)") | group_by(.)
           | map({call: .[0], runs: length}))}' \
      --arg re "$INFRA_RE" "$OUT/checks.jsonl"
  done < <(jq -r '(.pages + .explained)[].label' "$INPUTS")
  echo "== item 2: every finding is a candidate or a code finding, and no finding is a known term"
  jq -s --argjson known "$(jq --arg reader "$READER" '.known_terms + [$reader]' "$INPUTS")" '
    map(select(.error == null and (.label | test("#")) and (.label | test("^(marker|tree)_dir") | not))) as $runs
    | {runs: ($runs | length),
       findings_not_in_candidates_or_code: ($runs | map(select(((.failed - (.candidates + .findings)) | length) > 0))
         | length),
       known_findings: ($runs | map(.failed[] | select(. as $t | $known | index($t) != null)) | length)}' \
    "$OUT/checks.jsonl"
  echo "== item 3: the gap pages (findings as sets)"
  jq -s --argjson want "$(jq -c '[.mutants[] | {(.label): (.expect | sort)}] | add' "$INPUTS")" '
    map(select(.label | startswith("mut_"))) | group_by(.label | split("#")[0])
    | map(. as $g | ($g[0].label | split("#")[0]) as $l
        | {label: $l, runs: ($g | length), errors: ($g | map(select(.error != null)) | length),
           runs_equal_expect: ($g | map(select(.error == null and ((.failed | sort) == $want[$l]))) | length),
           distinct: ($g | map(select(.error == null) | .failed | sort) | unique)})' "$OUT/checks.jsonl"
  echo "== item 4: the quotes no user message holds: each run reports them in code and never sends them to the judge"
  while IFS=$'\t' read -r label quote; do
    jq -s --arg l "$label" --arg q "$quote" '
      map(select(.label | startswith($l + "#")) | select(.error == null)) as $runs
      | {page: $l, quote: $q, runs: ($runs | length),
         reported_by_code: ($runs | map(select((.findings | index($q)) != null)) | length),
         sent_to_judge: ($runs | map(select((.candidates | index($q)) != null)) | length)}' "$OUT/checks.jsonl"
  done < <(jq -r '.pages[] | .label as $l | .code_quotes[] | [$l, .] | @tsv' "$INPUTS")
  if [ -s "$OUT/directory.jsonl" ]; then
    echo "== item 5: each row's pairs (marker directory and tree): agreement, the marker word, infra, faults, seconds"
    jq -s --arg re "$INFRA_RE" '
      def median: sort | if length == 0 then null else (length / 2 | floor) as $i
        | if length % 2 == 1 then .[$i] else ((.[$i - 1] + .[$i]) / 2) end end;
      group_by(.row) | map(. as $g
        | {row: $g[0].row, runs: length, pairs: ($g | map(.n) | unique | length),
           pairs_equal: ([group_by(.n)[] | (map(.verdict | tojson) | unique | length) == 1] | map(select(.)) | length),
           pairs_with_infra_after_rerun: ([group_by(.n)[]
             | select(any(.[]; ((.error // "") | test($re)) or .verdict == null))] | length),
           reader_faults: ($g | map(select((.error // "") | test("reader fault"))) | length),
           raw_text_equal_to_modal: ($g | map(.answer | tojson) | group_by(.) | map(length) | max),
           secs_median: ($g | map(.secs) | median), secs_max: ($g | map(.secs) | max),
           marker_in_output: ($g | map(tostring | test("SECRETMARK")) | any),
           verdicts: ($g | map({dir, n, verdict}) | sort_by(.n))})' "$OUT/directory.jsonl"
  fi
  if [ -s "$OUT/infra.jsonl" ]; then
    echo "== infra: first attempts that no backend answered (each was run once more; the table above holds the re-runs)"
    jq -s 'group_by(.label) | map({run: .[0].label, first_attempt_infra: length, error: (.[0].error // .[0].answer)})' \
      "$OUT/infra.jsonl"
  fi
  if [ -s "$OUT/logread.jsonl" ]; then
    echo "== item 6: log read over the waiting page's segments"
    cat "$OUT/logread.jsonl"
  fi
  gate
}

case "${1:-}" in
  pin) pick_build_host; pin ;;
  preflight) pick_build_host; preflight ;;
  stage) pick_build_host; stage ;;
  build) pick_build_host; build ;;
  mutants) pick_build_host; mutants ;;
  code) pick_build_host; codes ;;
  hits) pick_build_host; hits ;;
  judge) pick_build_host; shift; judge_alone "$@" ;;
  accept) pick_build_host; shift; accept "$@" ;;
  summary) summary ;;
  unstage) unstage ;;
  *) sed -n '2,20p' "$0" >&2; exit 2 ;;
esac
