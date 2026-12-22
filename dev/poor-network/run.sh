#!/usr/bin/env bash
# The poor-network bench's entry command. It runs on the build host inside a synced tree, through
# dev/remote-run/run.sh, and drives the scenarios of README.md against a trial server on the mock home.
#
#   REMOTE_RUN_BUILD_HOST=<listed alias> ENABLE_BUILD_HOST_FAILOVER=0 dev/remote-run/run.sh dev/poor-network/run.sh \
#     --side both --out-dir <dir> --build-dir <dir> \
#     --before-rev <rev> --before-clone <clone>
#   REMOTE_RUN_BUILD_HOST=<listed alias> ENABLE_BUILD_HOST_FAILOVER=0 dev/remote-run/run.sh dev/poor-network/run.sh \
#     --side both --out-dir <dir> --build-dir <dir> \
#     --before-clone <clone> --change-patch <file>
#   REMOTE_RUN_BUILD_HOST=<listed alias> ENABLE_BUILD_HOST_FAILOVER=0 dev/remote-run/run.sh dev/poor-network/run.sh \
#     --side after --out-dir <dir> --build-dir <dir> \
#     --before-run <stored run dir> --before-bench-rev <rev> --open-cpu-rate <rate>
#
# --side before  measures --before-rev (default origin/main, a commit of --before-clone, which holds it);
# --side after   measures this tree;
#                With --before-run DIR, it measures this tree after the stored before side in DIR (a run dir of
#                --side both, with its before.json and seed.sha256). The seed copy, the Chrome and the bench code must
#                equal the stored side's: the bench code is --before-bench-rev's, and this tree may differ from it only
#                in run.sh, README.md and the test files. Its open cells check their newest-row targets against DIR's.
# --side both    measures the before side, then the after side, back to back in one invocation.
#                With --before-rev, the before side is that commit, measured now. Without it, the before side is the
#                stored reference commit R (before-store.mjs): each row R holds is reused when its key matches and the
#                A/A result marks it load-safe, and the rest are measured now. The after side is R with --change-patch
#                applied, a patch of the change (git diff <merge-base> HEAD --binary); an empty file means no change. A
#                patch that does not apply to R exits 2 and names --before-rev <merge-base>, which measures the change
#                on its own base.
#                The open scenario runs both sides at one CPU rate: the after side runs its open cells at the rate the
#                before side's reference cell derived, or at the stored rows' rate, so the sides' numbers compare.
#                A before side whose CLI the serve check refuses (its commit predates 2ee8aab9ca) exits 2 before the
#                trial starts, and the message names its full commit.
# --scenarios auto   the rows the change's files reach (scenario-map.mjs), with the default four always included. The
#                files come from --change-patch in the stored mode, or from --change-files FILE (one path per line)
#                with --before-rev.
# --detach       starts the run as a transient systemd user unit and returns at once; the log is <out-dir>/pn-<id>.log.
# --seed-only    sizes the sessions on each side the run names (bench --mode seed), writes each side's sizes to its
#                JSON and stops: no scenario, no store update and no report. The sizing check takes minutes, so a
#                sizing change is checked on both sides before a bench lock is taken for the measurement.
# --scenario-repetitions NAME=N,...  gives the named scenarios their own repetition count; the rest take --repetitions.
# --foryou-shots  after the after side's measurement, writes the For-you screenshots (switch, retry and offline reopen at
#                the three CSS sizes) into <run dir>/foryou-shots; needs the foryou scenario.
# --enable-worker-transfer-record  adds workerTransfers and workerLifecycle to scenario 1 and stream rep (default off).
# --seed-home DIR  the view home that the run copies as its seed (default: the shared home
#                  ~/improve/mock-home/<version>-view-<sessions>). A run with a pinned home names it here, so a
#                  rebuild of the shared home cannot change the run's seed; each side still checks the copy's
#                  content hash, which the run records in seed.sha256.
# --build-dir DIR  the directory that holds each side's cargo target directory, DIR/poor-network-<side>. It lies outside
#                  --out-dir, so the run directory holds no build tree. Inside an improve round the default is the
#                  round's pinned target cache; any other run must name DIR, and without it the run exits 2 before
#                  it starts.
# --server-binary FILE  the side that --side before or --side after names runs FILE, an executable server binary, and
#                  skips its build. FILE's directory holds the charliebot and mock-home of that build, which the trial
#                  checks. The caller builds FILE from the side's commit; the run records that commit and FILE's sha256
#                  in server-<side>.txt and does not check the build. With --side both the run exits 2: one FILE cannot
#                  be both sides' build.
# --only-row NAME  runs and reports only the row NAME: a scenario as --scenarios names it, or an open cell as
#                  open:<condition> (row-names.mjs lists them). It takes the place of --scenarios and --open-conditions,
#                  and the run exits 2 when it is given with either.
#
# A run holds the host's run lock from its start to its end (lock.sh), so its builds, trial servers and steps run
# with no other poor-network run on the host. Within a run, the bench holds the bench lock one step at a time
# (bench.mjs, step-gate.mjs): it takes the lock for a preparation stage, a probe or a measurement, gives it up after a
# step when another process is queued for it, and takes it again behind that process, so the improve sides interleave
# between its steps. --lock-wait SECONDS is how long the run's wait for the run lock and each take of the bench lock
# waits (default 7200). A run or a side that cannot take its lock in time exits 75.
# --open-conditions LIST  the open scenario's cells: any of
#                         link,held,reset,flaps,offline,release,release-offline,replied-offline (default
#                         link,held,reset,flaps,offline,release). The reference cell always runs, since the CPU rate
#                         is derived from it. Stored-copy rows are measured only on the after side because main has no
#                         offline-copy client.
# --open-cpu-rate RATE  every side runs the open scenario's cells at RATE instead of a rate its reference derives, so
#                sides of separate invocations (two benches on one product) compare at one CPU speed. Each side's JSON
#                still records the rate its own reference cell derives.
#
# Each side runs as the command of `scripts/release/trial.sh --serve`, so the trial starts, checks and stops the server
# the bench measures, and proves that no process of the trial remains. The bench's own children (Chrome, the proxy, the
# TLS front) end with the bench. The server's charlie-code backend is the scripted stub in dev/poor-network/stub; the
# run hands the trial that same stand-in endpoint as its probe answer, so the bench host needs no live server. The
# trial's tree is unique to this invocation and side, so two invocations on one commit never share a tree.
#
# Each side's trial tree goes under TMPDIR when the caller sets it, and under /tmp otherwise, so a caller inside a
# writable sandbox keeps the trees in its scratch.
#
# The synced tree must have no uncommitted change, and its tree id must equal the tree of the origin commit that the
# caller's upload recorded (harness-identity.mjs). Each side's JSON names that origin commit (harnessCommit), the tree
# (harnessTree) and the synthetic commit of the sync (syncCommit), which is not the origin.
#
# Exit: 0 both sides measured; 1 a measurement or build failed; 2 a precondition failed, nothing started, or the
# change does not apply to R; 4 a scenario that passed on the before side fails on the after side; 5 a segment's CPU
# probe failed the rate gate twice; 75 the run's wait for the run lock, or a side's wait for the bench lock, ran out.
set -euo pipefail

readonly SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly BENCH_DIR="$SCRIPT_DIR"
source "$SCRIPT_DIR/lock.sh"
source "$SCRIPT_DIR/build-side.sh"
# How long a side's written JSON may sit beside a bench that does not exit, before the runner ends the trial tree.
readonly SIDE_EXIT_GRACE_SECONDS=120
# The trial's server ports. trial.sh's default range (18650-18669) is the improve perf trials' on the benchmark host, and two trials
# that pick the same free port race at startup (fy6: "port 18651 is held by another process"). 18600-18799 is claimed by
# the release lab, so the bench takes 18800-18819, which no repo script names.
readonly BENCH_PORT_MIN=18800
readonly BENCH_PORT_MAX=18819
readonly RATE_GATE_EXIT=5

side=both
out_dir=
before_clone=
before_rev=
before_run=
before_bench_rev=
change_patch=
change_files=
repetitions=5
scenarios=background,held,reset,stream
open_conditions=link,held,reset,flaps,offline,release
assets_dir=
detach=0
seed_only=0
foryou_shots=0
enable_worker_record=0
scenario_repetitions=
lock_wait=$BENCH_LOCK_WAIT_SECONDS
open_rate_args=()
seed_home=
build_dir=
server_binary=
only_row=
scenarios_given=0
open_conditions_given=0
# The arguments as the caller gave them, and the caller's directory: a run that takes the run lock runs this script
# again with them from that directory, before the parse below shifts the arguments away.
invocation_args=("$@")
invocation_dir=$PWD

usage() {
  # The header block runs from line 2 to the `set -euo pipefail` that ends it, so an added line never drops text.
  sed -n '2,/^set -euo pipefail$/{/^set -euo pipefail$/d;p}' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

die() {
  local code=$1
  shift
  printf 'poor-network: %s\n' "$*" >&2
  exit "$code"
}

# The content hash of a seed home: the sha256 of the sha256sum listing of its files, in path order.
seed_content_hash() {
  (cd "$1" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum | cut -d' ' -f1)
}

while (($#)); do
  case $1 in
    --side) side=${2:?--side needs a value}; shift 2 ;;
    --out-dir) out_dir=${2:?--out-dir needs a value}; shift 2 ;;
    --before-clone) before_clone=${2:?--before-clone needs a value}; shift 2 ;;
    --before-rev) before_rev=${2:?--before-rev needs a value}; shift 2 ;;
    --before-run) before_run=${2:?--before-run needs a value}; shift 2 ;;
    --before-bench-rev) before_bench_rev=${2:?--before-bench-rev needs a value}; shift 2 ;;
    --change-patch) change_patch=${2:?--change-patch needs a value}; shift 2 ;;
    --change-files) change_files=${2:?--change-files needs a value}; shift 2 ;;
    --repetitions) repetitions=${2:?--repetitions needs a value}; shift 2 ;;
    --scenarios) scenarios=${2:?--scenarios needs a value}; scenarios_given=1; shift 2 ;;
    --open-conditions) open_conditions=${2:?--open-conditions needs a value}; open_conditions_given=1; shift 2 ;;
    --open-cpu-rate) open_rate_args=(--open-cpu-rate "${2:?--open-cpu-rate needs a value}"); shift 2 ;;
    --assets-dir) assets_dir=${2:?--assets-dir needs a value}; shift 2 ;;
    --lock-wait) lock_wait=${2:?--lock-wait needs a value}; shift 2 ;;
    --seed-home) seed_home=${2:?--seed-home needs a value}; shift 2 ;;
    --build-dir) build_dir=${2:?--build-dir needs a value}; shift 2 ;;
    --server-binary) server_binary=${2:?--server-binary needs a value}; shift 2 ;;
    --only-row) only_row=${2:?--only-row needs a value}; shift 2 ;;
    --detach) detach=1; shift ;;
    --seed-only) seed_only=1; shift ;;
    --scenario-repetitions) scenario_repetitions=${2:?--scenario-repetitions needs a value}; shift 2 ;;
    --foryou-shots) foryou_shots=1; shift ;;
    --enable-worker-transfer-record) enable_worker_record=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die 2 "unknown argument: $1" ;;
  esac
done

case $side in
  before|after|both) ;;
  *) die 2 "--side must be before, after or both, got $side" ;;
esac
[[ -n $out_dir ]] || die 2 "--out-dir is required: the run's files go there, outside the tree"
[[ $repetitions =~ ^[1-9][0-9]*$ ]] || die 2 "--repetitions must be a positive integer, got $repetitions"
[[ $lock_wait =~ ^[1-9][0-9]*$ ]] || die 2 "--lock-wait must be a positive number of seconds, got $lock_wait"
if [[ -n $server_binary ]]; then
  [[ $side != both ]] \
    || die 2 "--server-binary names the server of one side: pass --side before or --side after, not both"
  [[ -f $server_binary && -x $server_binary ]] || die 2 "--server-binary $server_binary is not an executable file"
  server_binary=$(realpath -- "$server_binary")
  [[ -x $(dirname -- "$server_binary")/charliebot ]] \
    || die 2 "--server-binary $server_binary has no executable charliebot beside it: the serve check runs that CLI"
fi
if [[ -n $only_row ]]; then
  ((scenarios_given == 0 && open_conditions_given == 0)) \
    || die 2 "--only-row names the scenario and open condition itself: drop --scenarios and --open-conditions"
  row_selection=$(node "$BENCH_DIR/row-names.mjs" "$only_row") || exit $?
  scenarios=$(node -p "JSON.parse(process.argv[1]).scenarios" "$row_selection")
  row_conditions=$(node -p "JSON.parse(process.argv[1]).openConditions ?? ''" "$row_selection")
  [[ -z $row_conditions ]] || open_conditions=$row_conditions
fi
mode_args=()
if ((seed_only)); then
  mode_args=(--mode seed)
fi
if [[ $side != after ]]; then
  [[ -n $before_clone ]] || die 2 "--before-clone is required for --side $side"
fi
if [[ -n $before_run || -n $before_bench_rev ]]; then
  [[ $side == after ]] || die 2 "--before-run and --before-bench-rev require --side after"
  [[ -n $before_run && -n $before_bench_rev ]] || die 2 "--before-run and --before-bench-rev must be passed together"
  [[ -d $before_run ]] || die 2 "--before-run $before_run is not a directory"
  [[ -f $before_run/before.json ]] || die 2 "--before-run $before_run has no before.json"
  [[ -f $before_run/seed.sha256 ]] || die 2 "--before-run $before_run has no seed.sha256"
  before_run=$(cd "$before_run" && pwd)
fi
# The stored mode: both sides without --before-rev. Its before side is the stored reference R and its after side is R
# with the change's patch applied.
mode=explicit
if [[ $side == both && -z $before_rev ]]; then
  mode=stored
  [[ -n $change_patch ]] || die 2 "--side both without --before-rev measures the stored reference R and needs" \
    "--change-patch FILE: the change as git diff <merge-base> HEAD --binary (an empty file for none)"
  [[ -f $change_patch ]] || die 2 "--change-patch $change_patch is not a file"
fi
if [[ $side == before && -z $before_rev ]]; then
  before_rev=origin/main
fi

tree=$(git -C "$BENCH_DIR" rev-parse --show-toplevel) || die 2 "$BENCH_DIR is not in a git tree"
bench_trial_script="$tree/scripts/release/trial.sh"
# side_cli_check: the serve check the trial runs on a side's CLI; measure_before runs it on the before side's build.
source "$tree/scripts/release/trial-side-cli.sh"
mkdir -p "$out_dir"
out_dir=$(cd "$out_dir" && pwd)
# Resolved before the cd below, so a relative --build-dir names the caller's directory.
build_root=$(build_side_root "$build_dir" "$out_dir") || exit $?
cd "$out_dir"
run_id=$(date -u +%Y%m%dT%H%M%SZ)

if ((detach)); then
  log="$out_dir/pn-$run_id.log"
  detached_env=()
  [[ -z ${CARGO_HOME:-} ]] || detached_env+=(--setenv="CARGO_HOME=$CARGO_HOME")
  [[ -z ${RUSTUP_HOME:-} ]] || detached_env+=(--setenv="RUSTUP_HOME=$RUSTUP_HOME")
  if [[ ${POOR_NETWORK_CHROME+x} ]]; then
    detached_env+=(--setenv="POOR_NETWORK_CHROME=$POOR_NETWORK_CHROME")
  fi
  # The remote runner's TMPDIR belongs to the SSH command. Carry a caller's scratch path into the detached run only
  # when it is inside HOME, where the task keeps its durable files.
  if [[ -n ${TMPDIR:-} && $TMPDIR == "$HOME/"* ]]; then
    mkdir -p "$TMPDIR"
    detached_env+=(--setenv="TMPDIR=$TMPDIR")
  fi
  # The build root is resolved here, where a round's IMPROVE_DIRECTION is set: the detached unit does not inherit it.
  forwarded=(--side "$side" --out-dir "$out_dir" --repetitions "$repetitions"
    --scenarios "$scenarios" --open-conditions "$open_conditions" --lock-wait "$lock_wait"
    --build-dir "$build_root" ${open_rate_args+"${open_rate_args[@]}"})
  [[ -n $before_rev ]] && forwarded+=(--before-rev "$before_rev")
  [[ -n $before_clone ]] && forwarded+=(--before-clone "$before_clone")
  [[ -n $before_run ]] && forwarded+=(--before-run "$before_run")
  [[ -n $before_bench_rev ]] && forwarded+=(--before-bench-rev "$before_bench_rev")
  [[ -n $change_patch ]] && forwarded+=(--change-patch "$change_patch")
  [[ -n $change_files ]] && forwarded+=(--change-files "$change_files")
  [[ -n $assets_dir ]] && forwarded+=(--assets-dir "$assets_dir")
  [[ -n $seed_home ]] && forwarded+=(--seed-home "$seed_home")
  [[ -n $server_binary ]] && forwarded+=(--server-binary "$server_binary")
  if ((seed_only)); then
    forwarded+=(--seed-only)
  fi
  [[ -n $scenario_repetitions ]] && forwarded+=(--scenario-repetitions "$scenario_repetitions")
  ((foryou_shots)) && forwarded+=(--foryou-shots)
  ((enable_worker_record)) && forwarded+=(--enable-worker-transfer-record)
  systemd-run --user --unit="pn-$run_id" --collect --working-directory="$tree" \
    --setenv=PATH="$PATH" --setenv=HOME="$HOME" \
    "${detached_env[@]}" \
    bash -c "exec bash '$BENCH_DIR/run.sh' ${forwarded[*]@Q} > '$log' 2>&1" >/dev/null
  printf 'started transient unit pn-%s; log: %s\n' "$run_id" "$log"
  exit 0
fi

# The run lock: this run holds it from here to its end, so its builds, trial servers and steps run with no other run
# on the host. This shell runs this script again under the lock, from the caller's directory, and exits with that copy's
# status. POOR_NETWORK_RUN_LOCKED names a marker file that the copy removes once it holds the lock, so a 75 with the
# marker left is the run lock's wait running out; the copy's own 75 (a side that did not get the bench lock) passes
# through with its message. A wait that runs out names the holder, says why the holder is unreadable, or says that no
# holder is visible: a PID namespace's /proc/locks leaves out a lock whose owner is outside it.
if [[ -z ${POOR_NETWORK_RUN_LOCKED:-} ]]; then
  holder=$(bench_lock_holder_text "$BENCH_RUN_LOCK_FILE")
  if [[ -n $holder ]]; then
    echo "poor-network: waiting up to $lock_wait s for the run lock, held by $holder"
  else
    echo "poor-network: waiting up to $lock_wait s for the run lock"
  fi
  export POOR_NETWORK_RUN_LOCKED="$out_dir/.run-lock-wait-$$"
  : >"$POOR_NETWORK_RUN_LOCKED"
  cd "$invocation_dir"
  status=0
  bench_run_lock_run "$lock_wait" bash "$SCRIPT_DIR/run.sh" "${invocation_args[@]}" || status=$?
  if ((status == BENCH_LOCK_TIMEOUT_EXIT)) && [[ -e $POOR_NETWORK_RUN_LOCKED ]]; then
    rm -- "$POOR_NETWORK_RUN_LOCKED"
    holder=$(bench_lock_holder_text "$BENCH_RUN_LOCK_FILE")
    if [[ -n $holder ]]; then
      holder="held by $holder"
    else
      holder="the holder is not visible from here"
    fi
    die "$BENCH_LOCK_TIMEOUT_EXIT" "the run lock was not taken within $lock_wait s; $holder"
  fi
  rm -f -- "$POOR_NETWORK_RUN_LOCKED"
  exit "$status"
fi
rm -f -- "$POOR_NETWORK_RUN_LOCKED"

# The Chrome the bench drives. chrome-binary.mjs holds the rule for it, and the tests use the same rule. The trial
# replaces HOME for its own tree, so the discovery happens here.
chrome=$(node "$BENCH_DIR/chrome-binary-path.mjs") || exit $?
export POOR_NETWORK_CHROME=$chrome
chrome_version=$("$chrome" --version 2>/dev/null | head -1)
[[ -n $chrome_version ]] || die 2 "$chrome --version printed nothing"

bench_tree=$(git -C "$tree" rev-parse 'HEAD:dev/poor-network')
# The harness identity: the origin commit that the upload recorded, and the synced tree, which must be clean and equal
# that commit's tree. A mismatch exits 2 here, before any side starts. Every side's JSON names the three values,
# whatever server each side measures.
harness_identity=$(node "$BENCH_DIR/harness-identity.mjs" "$tree") || exit $?
harness_commit=$(node -p "JSON.parse(process.argv[1]).harnessCommit" "$harness_identity")
harness_tree=$(node -p "JSON.parse(process.argv[1]).harnessTree" "$harness_identity")
sync_commit=$(node -p "JSON.parse(process.argv[1]).syncCommit" "$harness_identity")
after_commit=$sync_commit
after_src=$tree
after_label="tree $(git -C "$tree" rev-parse 'HEAD^{tree}')"

before_bench_commit=
stored_bench_tree=
expected_seed_hash=
if [[ -n $before_run ]]; then
  if before_bench_commit=$(git -C "$tree" rev-parse --verify --quiet "$before_bench_rev^{commit}"); then
    :
  elif [[ -n $before_clone ]]; then
    before_bench_commit=$(git -C "$before_clone" rev-parse --verify --quiet "$before_bench_rev^{commit}") \
      || die 2 "--before-bench-rev $before_bench_rev does not name a commit in $tree or $before_clone"
    if ! git -C "$tree" fetch -q "$before_clone" "$before_bench_commit" 2>/dev/null; then
      git -C "$tree" fetch -q "$before_clone" '+refs/heads/*:refs/before-bench/heads/*' '+refs/remotes/*:refs/before-bench/remotes/*'
    fi
    git -C "$tree" cat-file -e "$before_bench_commit^{commit}" 2>/dev/null \
      || die 2 "failed to fetch --before-bench-rev $before_bench_commit from $before_clone"
  else
    die 2 "--before-bench-rev $before_bench_rev does not name a commit in $tree; pass --before-clone"
  fi
  stored_bench_tree=$(git -C "$tree" rev-parse --verify --quiet "$before_bench_commit:dev/poor-network") \
    || die 2 "--before-bench-rev $before_bench_commit has no dev/poor-network tree"
  disallowed_bench_paths=()
  while IFS= read -r changed_path; do
    [[ -n $changed_path ]] || continue
    case $changed_path in
      dev/poor-network/run.sh|dev/poor-network/README.md|dev/poor-network/*.test.mjs) ;;
      *) disallowed_bench_paths+=("$changed_path") ;;
    esac
  done < <(
    {
      git -C "$tree" diff --name-only "$before_bench_commit" -- dev/poor-network
      git -C "$tree" ls-files --others --exclude-standard -- dev/poor-network
    } | LC_ALL=C sort -u
  )
  if ((${#disallowed_bench_paths[@]} > 0)); then
    die 2 "dev/poor-network differs from $before_bench_commit in disallowed path(s): ${disallowed_bench_paths[*]}"
  fi
  expected_seed_hash=$(awk 'NR == 1 { print $1 }' "$before_run/seed.sha256")
  [[ $expected_seed_hash =~ ^[0-9a-f]{64}$ ]] \
    || die 2 "$before_run/seed.sha256 does not carry a sha256 checksum"
  passed_open_rate=
  if ((${#open_rate_args[@]} >= 2)); then
    passed_open_rate=${open_rate_args[1]}
  fi
  before_open_rate=$(node -e '
    const fs = require("node:fs");
    const [beforeFile, actualChrome, scenariosCsv, seedOnly, passedRate] = process.argv.slice(1);
    const before = JSON.parse(fs.readFileSync(beforeFile, "utf8"));
    if (before.side !== "before" || before.status !== "measured") {
      console.error(`${beforeFile} is not a measured before side (side=${before.side}, status=${before.status})`);
      process.exit(1);
    }
    const beforeChrome = before.chrome?.version;
    if (!beforeChrome) {
      console.error(`${beforeFile} carries no chrome.version`);
      process.exit(1);
    }
    const norm = (s) => {
      const m = String(s).trim().match(/\d+(?:\.\d+)+/);
      return m ? m[0] : String(s).trim();
    };
    if (norm(beforeChrome) !== norm(actualChrome)) {
      console.error(`Chrome version mismatch: this run has ${actualChrome.trim()}, stored before side has ${beforeChrome}`);
      process.exit(1);
    }
    const rate = before.open?.cpu?.rate;
    if (seedOnly === "0" && `,${scenariosCsv},`.includes(",open,")) {
      if (!before.open?.reference?.id || !Array.isArray(before.open?.cells)) {
        console.error(`${beforeFile} carries no open targets`);
        process.exit(1);
      }
      if (typeof rate !== "number" || !(rate >= 1)) {
        console.error(`${beforeFile} open.cpu.rate is ${JSON.stringify(rate)}`);
        process.exit(1);
      }
      if (passedRate !== "" && Number(passedRate) !== rate) {
        console.error(`--open-cpu-rate ${passedRate} differs from stored before side rate ${rate}`);
        process.exit(1);
      }
      process.stdout.write(String(rate));
    }
  ' "$before_run/before.json" "$chrome_version" "$scenarios" "$seed_only" "$passed_open_rate") \
    || die 2 "stored before side validation failed for $before_run"
  if [[ -n $before_open_rate && ${#open_rate_args[@]} -eq 0 ]]; then
    open_rate_args=(--open-cpu-rate "$before_open_rate")
  fi
  if [[ -n $seed_home ]]; then
    [[ -d $seed_home ]] || die 2 "--seed-home $seed_home is not a directory"
    seed_home_hash=$(seed_content_hash "$seed_home")
    [[ $seed_home_hash == "$expected_seed_hash" ]] \
      || die 2 "seed checksum mismatch: $seed_home has $seed_home_hash, stored before side $before_run has $expected_seed_hash"
  fi
fi

run_dir="$out_dir/$run_id"
mkdir -p "$run_dir"
readonly RUN_DIR=$run_dir
export POOR_NETWORK_ASSETS=${assets_dir:-$out_dir/assets}
mkdir -p "$POOR_NETWORK_ASSETS"

# The stub backend goes first on the server's PATH, so the charlie-code backend runs the scripted reply.
export PATH="$BENCH_DIR/stub:$PATH"

echo "poor-network: run $run_id side=$side mode=$mode chrome=$chrome"
echo "poor-network: after tree $tree at $after_label"
if [[ -n $before_run ]]; then
  echo "poor-network: stored before run $before_run (bench rev $before_bench_commit)"
  echo "poor-network: stored benchTree $stored_bench_tree; new benchTree $bench_tree"
  echo "poor-network: compared dev/poor-network files:"
  git -C "$tree" ls-tree -r --name-only "$before_bench_commit" -- dev/poor-network | sed 's/^/  /'
  echo "poor-network: dev/poor-network diff vs $before_bench_commit:"
  git -C "$tree" diff --stat "$before_bench_commit" -- dev/poor-network
  echo "poor-network: dev/poor-network/run.sh diff vs $before_bench_commit:"
  git -C "$tree" diff "$before_bench_commit" -- dev/poor-network/run.sh
  node -e '
    const fs = require("node:fs");
    const { execFileSync } = require("node:child_process");
    const [outFile, tree, commit, storedTree, newTree] = process.argv.slice(1);
    const git = (...args) => execFileSync("git", ["-C", tree, ...args], { encoding: "utf8" });
    const comparedFiles = git("ls-tree", "-r", "--name-only", commit, "--", "dev/poor-network")
      .split("\n").filter(Boolean);
    const diffStat = git("diff", "--stat", commit, "--", "dev/poor-network");
    const runShDiff = git("diff", commit, "--", "dev/poor-network/run.sh");
    fs.writeFileSync(outFile, `${JSON.stringify({
      beforeBenchCommit: commit,
      storedBenchTree: storedTree,
      newBenchTree: newTree,
      comparedFiles,
      diffStat,
      runShDiff,
    }, null, 2)}\n`);
  ' "$run_dir/bench-identity.json" "$tree" "$before_bench_commit" "$stored_bench_tree" "$bench_tree"
fi

# The store's paths, and the stored reference R of this run when it has one.
store_paths=$(node "$BENCH_DIR/before-store.mjs" paths)
store_root=$(node -p "JSON.parse(process.argv[1]).root" "$store_paths")
load_safe_file=$(node -p "JSON.parse(process.argv[1]).loadSafe" "$store_paths")

# The changed files: from the patch in the stored mode, or from the named list. `auto` reads them below.
changed_files=()
if [[ $mode == stored ]]; then
  if [[ -s $change_patch ]]; then
    while IFS=$'\t' read -r _added _removed path_name; do
      changed_files+=("$path_name")
    done < <(git apply --numstat "$change_patch")
  fi
elif [[ -n $change_files ]]; then
  [[ -f $change_files ]] || die 2 "--change-files $change_files is not a file"
  mapfile -t changed_files <"$change_files"
fi
if [[ $scenarios == auto ]]; then
  [[ ${#changed_files[@]} -gt 0 || $mode == stored ]] \
    || die 2 "--scenarios auto needs the changed files: --change-files FILE with --before-rev"
  selection=$(node "$BENCH_DIR/scenario-map.mjs" ${changed_files[@]+"${changed_files[@]}"})
  scenarios=$(node -p "JSON.parse(process.argv[1]).scenarios.join(',')" "$selection")
  open_list=$(node -p "JSON.parse(process.argv[1]).openConditions.join(',')" "$selection")
  [[ -z $open_list ]] || open_conditions=$open_list
  echo "poor-network: --scenarios auto selected $scenarios; open conditions ${open_list:-none};" \
    "from ${#changed_files[@]} changed file(s)"
fi

# The after tree's build. In the stored mode, R is the reference: its clone takes the change's patch.
if [[ $mode == stored ]]; then
  stored_rev=$(node "$BENCH_DIR/before-store.mjs" pick "$store_root" || true)
  if [[ -n $stored_rev ]]; then
    before_rev_resolved=$stored_rev
  else
    before_rev_resolved=$(git -C "$before_clone" rev-parse --verify --quiet 'origin/main^{commit}') \
      || die 2 "origin/main does not name a commit in $before_clone; fetch it there first"
  fi
fi

# Prepares the after tree: in the stored mode, a clone of the before clone at R, with the change applied. The rebase
# that the stored mode asks for is a patch on R: a change that does not apply names the base to measure instead.
prepare_after_src() {
  local rev=$1
  local after_repo="$run_dir/after-repo"
  git clone -q --shared --no-checkout "$before_clone" "$after_repo"
  git -C "$after_repo" checkout -q --detach "$rev"
  if [[ -s $change_patch ]]; then
    git -C "$after_repo" apply --whitespace=nowarn "$change_patch" \
      || die 2 "the change in $change_patch does not apply to $rev; to measure the change on its own base," \
        "run with --before-rev <merge-base of the change>"
  fi
  after_src=$after_repo
  after_commit=$(git -C "$after_repo" rev-parse HEAD)
  if [[ -s $change_patch ]]; then
    after_label="$rev + change $(sha256sum "$change_patch" | cut -c1-12)"
  else
    after_label="$rev"
  fi
}

# The stored plan of the run's rows against R: each row's decision, the stored files it reuses and the open rate they
# ran at. $1 is the stale rule: report keeps a stale row's decision; measure measures it once R has moved to a newer
# one.
plan_stored_rows() {
  node "$BENCH_DIR/before-store.mjs" plan --rev "$before_rev_resolved" --chrome "$chrome_version" \
    --seed "$seed_hash" --tree "$bench_tree" --scenarios "$scenarios" --open-conditions "$open_csv" \
    --root "$store_root" --loadsafe "$load_safe_file" --stale "$1"
}

# The default mock home holds DEFAULT_HOME_SESSIONS sessions: the view's rows that the bench's own sessions do not, each
# one a session of the mock's active corpus, with a task spec sized to the live view's rows (the view shape). The trial
# binds the default cron tasks to one of those sessions, so they add no row. The mock binary is the tree's own.
(cd "$tree/rust" && cargo build --release --locked -p charliebot-mock-home)
mock_bin="$tree/rust/target/release/mock-home"
[[ -x $mock_bin ]] || die 1 "the build did not produce mock-home"
mock_version=$("$mock_bin" version)
mock_sessions=$(node -e '
  import(process.argv[1]).then((profile) => {
    process.stdout.write(String(profile.DEFAULT_HOME_SESSIONS));
  });
' "file://$BENCH_DIR/profile.mjs")
# A run that names the search scenario takes the search home instead: the view home's sessions plus the search view's
# match sets (archived sessions named for each query). The default homes keep their own names and bytes.
home_shape=view
case ",$scenarios," in
  *,search,*) home_shape=search ;;
esac
if [[ -n $seed_home ]]; then
  [[ $home_shape == view ]] || die 2 "--seed-home holds the view home; the search scenario needs the search home"
  mock_home=$seed_home
else
  mock_home="$HOME/improve/mock-home/$mock_version-$home_shape-$mock_sessions"
  if [[ ! -d $mock_home ]]; then
    echo "poor-network: generating the $home_shape home of $mock_sessions sessions at $mock_home"
    "$mock_bin" generate "$mock_home" --sessions "$mock_sessions" --shape "$home_shape"
  fi
fi
# Each side reads a copy of the home that this run owns: the shared home is also the improve trials' seed, and a change
# to it would move the newest-row targets between the sides. Each side copies the home into a scratch directory of its
# own, under the out directory so that it lies on the run directory's filesystem, and the run removes the scratch
# directories when it ends. The run records the home's content hash here, and each side checks its copy's hash before
# the side starts.
seed_scratch_dirs=()
remove_seed_scratch() {
  local scratch
  for scratch in ${seed_scratch_dirs[@]+"${seed_scratch_dirs[@]}"}; do
    rm -rf -- "$scratch"
  done
}
trap remove_seed_scratch EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
seed_hash=$(seed_content_hash "$mock_home")
if [[ -n $before_run && $seed_hash != "$expected_seed_hash" ]]; then
  die 2 "seed checksum mismatch: $mock_home has $seed_hash, stored before side $before_run has $expected_seed_hash"
fi
printf '%s  %s\n' "$seed_hash" "$mock_home" > "$run_dir/seed.sha256"
# The source's manifest.json names the test data this run measured: its sha256 goes beside seed.sha256.
[[ -f $mock_home/manifest.json ]] || die 2 "$mock_home has no manifest.json"
manifest_hash=$(sha256sum "$mock_home/manifest.json" | cut -d' ' -f1)
printf '%s  %s\n' "$manifest_hash" "$mock_home/manifest.json" > "$run_dir/seed-manifest.sha256"
echo "poor-network: seed $mock_home content sha256 $seed_hash"
# The view the seed declares: its manifest's session count and the bench's own sessions. A manifest with no count stops
# the run here, and the bench checks the served view against this count.
view_rows=$(node "$BENCH_DIR/view-home.mjs" "$mock_home") || exit $?
echo "poor-network: seed $mock_home declares a view of $view_rows rows"

# stage_side_seed SIDE: copies the home into the side's scratch directory, checks the copy's content hash against the
# run's, and writes <run dir>/SIDE-seed.sha256 naming the scratch directory. It sets side_seed_home to the copy. The
# copy runs before the side starts, so it lies outside the side's timed interval.
stage_side_seed() {
  local name=$1 scratch copy_hash
  # The callers run this inside a || list, where bash ignores set -e, so each step that could fail names its own exit.
  scratch=$(mktemp -d "$out_dir/.seed-$name-XXXXXX") || die 1 "the $name side's scratch directory was not created"
  seed_scratch_dirs+=("$scratch")
  side_seed_home=$scratch/$(basename "$mock_home")
  cp -a "$mock_home" "$side_seed_home" || die 1 "the $name side's seed copy of $mock_home failed"
  copy_hash=$(seed_content_hash "$side_seed_home") || die 1 "the $name side's seed copy $side_seed_home was not hashed"
  [[ $copy_hash == "$seed_hash" ]] \
    || die 1 "the $name side's seed copy $side_seed_home has $copy_hash; the run recorded $seed_hash"
  printf '%s  %s\n' "$copy_hash" "$scratch" > "$run_dir/$name-seed.sha256"
  echo "poor-network: $name side seed $mock_home copied to $scratch (content sha256 $copy_hash)"
}

# run_staged_side SIDE DIR ARGS...: stages the side's seed copy, then runs run_side from DIR in the background and waits.
# bash starts a background job with INT ignored, so the subshell restores the default: Ctrl-C reaches the side as it
# does in the foreground, and the job keeps the run's stdin. The wait returns when INT or TERM arrives, so the run's
# trap removes the scratch directories at once rather than when the side ends.
run_staged_side() {
  local name=$1 dir=$2
  shift 2
  stage_side_seed "$name"
  (trap - INT; cd "$dir" && run_side "$name" "$@") <&0 &
  wait "$!"
}

node "$BENCH_DIR/reply.mjs" "$run_dir/replies"

# A bench-owned home for the trial: its config names a stand-in endpoint the stub never calls, and holds no credential,
# so the trial copies no live key and reaches no live model. The trial reads only this option's api_base; it writes its
# own option, charlie-code-release-trial, which the bench's sessions use.
live_home="$run_dir/live-home"
mkdir -p "$live_home"
cat >"$live_home/config.yaml" <<'YAML'
backends:
  options:
    - id: bench-endpoint
      label: Bench endpoint
      type: charlie-code
      model: bench/stub
      api_base: http://127.0.0.1:9/v1
YAML
# The trial reads its probe endpoint from the live home's `backends.calls.probe` through the home's server, and the
# bench host runs no server. CHARLIEBOT_TRIAL_PROBE_ANSWER names the answer instead: the same stand-in option, which the
# stub never calls.
probe_answer="$live_home/probe-answer.json"
cat >"$probe_answer" <<'JSON'
{"option": {"id": "bench-endpoint", "model": "bench/stub", "api_base": "http://127.0.0.1:9/v1"}}
JSON

# Runs one side as the command of a serve trial. $1 side, $2 trial script, $3 commit, $4 server binary, $5 the rows
# the side measures (its scenarios and open conditions, as the bench reads them).
run_side() {
  local name=$1 trial_script=$2 commit=$3 server_bin=$4 trial_root trial_status
  local side_scenarios=$5 side_conditions=${6:-$open_conditions}
  # Each invocation and side owns its trial tree: the tree outlives a yield of the lock, so a second invocation on the
  # same commit must not find it.
  # The root is unique to this side and invocation, and short enough for trial.sh's socket-path preflight (side-root.sh).
  trial_root=$("$BENCH_DIR/side-root.sh")
  local label=$commit
  [[ $name == after ]] && label=$after_label
  export CHARLIEBOT_HOME=$live_home
  export CHARLIEBOT_TRIAL_PROBE_ANSWER=$probe_answer
  export CHARLIEBOT_RELEASE_RUN_DIR="$run_dir/evidence-$name"
  export POOR_NETWORK_REPLY_DIR="$run_dir/replies"
  # Chrome's process-singleton socket lives under TMPDIR, and the trial points TMPDIR into its tree. The caller's own
  # TMPDIR is short and writable, so Chrome gets it back beside the trial's long one.
  export POOR_NETWORK_CHROME_TMPDIR=${TMPDIR:-/tmp}
  export TRIAL_PORT_MIN=$BENCH_PORT_MIN TRIAL_PORT_MAX=$BENCH_PORT_MAX
  # The after side of one invocation checks its newest-row targets against the before side's JSON.
  local expect_args=() reps_args=() shots_args=() worker_args=()
  # bench.mjs reads the flag as a key and its value, so the pass-through sends the value 1 after the flag.
  if ((enable_worker_record)); then
    worker_args=(--enable-worker-transfer-record 1)
  fi
  [[ -z $scenario_repetitions ]] || reps_args=(--scenario-repetitions "$scenario_repetitions")
  if [[ $name == after ]] && ((foryou_shots)); then
    shots_args=(--foryou-shots-dir "$run_dir/foryou-shots")
  fi
  if [[ $name == after && $mode == explicit && $seed_only == 0 \
    && ",$side_scenarios," == *",open,"* ]]; then
    if [[ $side == both ]]; then
      expect_args=(--expect-targets "$run_dir/before.json")
    elif [[ -n $before_run ]]; then
      expect_args=(--expect-targets "$before_run/before.json")
    fi
  fi
  # The trial starts and stops the server; the bench takes the lock one step at a time inside it (bench.mjs).
  set +e
  systemd-run --user --scope -p MemoryMax=16G -p MemorySwapMax=0 \
    --unit="pn-$run_id-$name" "$trial_script" --serve --in-caller-scope \
    --tree-root "$trial_root" --seed-home "$side_seed_home" \
    "$commit" "$server_bin" -- \
    node "$BENCH_DIR/bench.mjs" --side "$name" --out "$run_dir/$name.json" \
      --mock-home "$side_seed_home" --mock-home-bin "$mock_bin" --reply-dir "$run_dir/replies" \
      --assets "$POOR_NETWORK_ASSETS" --commit "$label" --harness-commit "$harness_commit" \
      --harness-tree "$harness_tree" --sync-commit "$sync_commit" \
      --repetitions "$repetitions" --scenarios "$side_scenarios" --open-conditions "$side_conditions" \
      --lock-wait "$lock_wait" \
      ${open_rate_args+"${open_rate_args[@]}"} ${expect_args+"${expect_args[@]}"} \
      ${mode_args+"${mode_args[@]}"} ${reps_args+"${reps_args[@]}"} ${shots_args+"${shots_args[@]}"} \
      ${worker_args+"${worker_args[@]}"} &
  trial_pid=$!
  # The side JSON is the bench's last artifact, and a bench that has written it can still sit alive and hold the trial.
  # Once the JSON is SIDE_EXIT_GRACE_SECONDS old and the trial still runs, the runner ends the trial tree itself, so the
  # kill loses nothing but the hang.
  local json_seen_at="" ended_tree=0
  while :; do
    kill -0 "$trial_pid" 2>/dev/null || break
    if [[ -f "$run_dir/$name.json" ]]; then
      [[ -n $json_seen_at ]] || json_seen_at=$(date +%s)
      if (( $(date +%s) - json_seen_at >= SIDE_EXIT_GRACE_SECONDS )) \
        && systemctl --user is-active --quiet "pn-$run_id-$name.scope"; then
        echo "poor-network: the $name side's JSON is ${SIDE_EXIT_GRACE_SECONDS}s old and its bench is still running;" \
          "ending the trial tree"
        systemctl --user stop "pn-$run_id-$name.scope"
        ended_tree=1
      fi
    fi
    sleep 5
  done
  wait "$trial_pid"
  trial_status=$?
  # A tree the runner ended on purpose leaves the side's own verdict in its JSON; the kill is not a failure.
  if ((ended_tree)); then
    trial_status=0
  fi
  set -e
  if ((trial_status == BENCH_LOCK_TIMEOUT_EXIT)); then
    die "$BENCH_LOCK_TIMEOUT_EXIT" "the $name side did not get the bench lock within $lock_wait s"
  fi
  echo "poor-network: $name side exit $trial_status"
  [[ -f "$run_dir/$name.json" ]] || die 1 "the $name side wrote no JSON"
  if ((trial_status == RATE_GATE_EXIT)); then
    die "$RATE_GATE_EXIT" "the $name side's CPU probe failed the rate gate twice; see $run_dir/$name.json"
  fi
  # trial.sh removes its tree and temp root; the empty root from mktemp goes with them.
  rmdir "$trial_root"
  return "$trial_status"
}

# name_trial_commit COMMIT SOURCE names COMMIT in the bench tree for the trial that runs its side (side-commit.sh). Both
# sides run the bench tree's trial.sh, so each side's commit must be there before its trial starts.
name_trial_commit() {
  bash "$BENCH_DIR/side-commit.sh" "$tree" "$1" "$2" \
    || die 2 "the trial commit $1 cannot be named in $tree from $2"
}

# The before side: the commit `before_rev_resolved` (stored mode) or `before_rev` (explicit mode), measured for the rows
# named below. Its server is built from that commit; both sides use the bench tree's trial script.
measure_before() {
  local rev=$1 side_scenarios=$2 side_conditions=$3
  local before_commit before_bin before_src
  before_commit=$(git -C "$before_clone" rev-parse --verify --quiet "$rev^{commit}") \
    || die 2 "$rev does not name a commit in $before_clone; fetch it there first"
  before_src="$run_dir/before-src"
  mkdir -p "$before_src"
  git -C "$before_clone" archive "$before_commit" | tar -x -C "$before_src"
  echo "poor-network: before commit $before_commit from $before_clone"
  name_trial_commit "$before_commit" "$before_clone"
  before_bin=$(side_server_binary before "$before_src" "$before_commit" "$build_root" "$run_dir" "$server_binary")
  # The trial refuses a side whose CLI lacks serve-on-free-port, which a commit older than 2ee8aab9ca lacks. The same
  # check runs here, before the trial starts, so the refusal exits 2 and names the commit.
  if ! serve_refusal=$(side_cli_check "$(dirname "$before_bin")/charliebot" "$before_bin"); then
    printf '%s\n' "$serve_refusal" >&2
    die 2 "the before side at $before_commit is refused by the serve check: its charliebot has no serve-on-free-port" \
      "verb, which 2ee8aab9ca added; a before commit older than 2ee8aab9ca cannot be measured"
  fi
  run_staged_side before "$before_src" "$bench_trial_script" "$before_commit" "$before_bin" \
    "$side_scenarios" "$side_conditions" \
    || die "$?" "the before side failed; see $run_dir/before.json"
}

# The bench's rows: the scenarios and open conditions the run selected. Stored mode splits them into the rows it
# measures on the before side and the rows it reuses.
stored_files=()
before_scenarios=
before_conditions=
stored_mode_before=0
if [[ $mode == stored ]]; then
  stored_mode_before=1
  open_csv=
  if [[ ",$scenarios," == *,open,* ]]; then
    open_csv=$open_conditions
  fi
  plan=$(plan_stored_rows report)
  stale=$(node -p "Object.values(JSON.parse(process.argv[1]).decisions).includes('stale')" "$plan")
  if [[ $stale == true ]]; then
    # A stored row that failed its target on R: the run takes the newest origin/main as its reference and measures
    # every row there, so R's failing row is replaced by the newest main's measurement.
    before_rev_resolved=$(git -C "$before_clone" rev-parse --verify --quiet 'origin/main^{commit}')
    echo "poor-network: a stored row failed its target on the stored R;" \
      "this run takes origin/main $before_rev_resolved as R"
    plan=$(plan_stored_rows measure)
  fi
  echo "poor-network: stored plan for R $before_rev_resolved: $plan"
  while IFS= read -r stored_file; do
    [[ -z $stored_file ]] || stored_files+=("$stored_file")
  done < <(node -p "JSON.parse(process.argv[1]).reuse.join('\\n')" "$plan")
  stored_open_rate=$(node -p "JSON.parse(process.argv[1]).openRate ?? ''" "$plan")
  measured_rows=$(node -p "Object.entries(JSON.parse(process.argv[1]).decisions)
    .filter(([, d]) => d === 'measure').map(([r]) => r).join(',')" "$plan")
  for row in ${measured_rows//,/ }; do
    case $row in
      open:reference) ;;
      open:*) before_conditions+="${before_conditions:+,}${row#open:}" ;;
      *) before_scenarios+="${before_scenarios:+,}$row" ;;
    esac
  done
  # The search row is measured on every run, so both sides measure it whatever the store holds.
  if [[ ",$scenarios," == *,search,* ]]; then
    before_scenarios+="${before_scenarios:+,}search"
  fi
  # The open group is measured whole (before-store.mjs planRows), so the reference cell runs with the conditions.
  if [[ -n $before_conditions ]]; then
    before_scenarios+="${before_scenarios:+,}open"
  fi
  if [[ -n $stored_open_rate && ${#open_rate_args[@]} -eq 0 ]]; then
    open_rate_args=(--open-cpu-rate "$stored_open_rate")
    echo "poor-network: the open cells run at the stored rows' CPU rate $stored_open_rate"
  fi
fi

if [[ $mode == stored ]]; then
  prepare_after_src "$before_rev_resolved"
fi
if [[ $side != before ]]; then
  after_bin=$(side_server_binary after "$after_src" "$after_commit" "$build_root" "$run_dir" "$server_binary")
fi


# Shares the open CPU rate that the before side derived: the after side runs its open cells at that rate, so the two
# sides' numbers compare at one CPU speed. The before side has measured (a failure would have stopped above), so its
# JSON names the rate whenever the open scenario was selected.
share_open_rate() {
  local open_cpu_rate
  open_cpu_rate=$(node -e '
    const side = require(process.argv[1]);
    const rate = side.open?.cpu?.rate;
    if (typeof rate !== "number" || !(rate >= 1)) {
      throw new Error(`before.json open.cpu.rate is ${JSON.stringify(rate)}`);
    }
    process.stdout.write(String(rate));
  ' "$run_dir/before.json") || die 1 "could not read the open CPU rate to share from $run_dir/before.json"
  open_rate_args=(--open-cpu-rate "$open_cpu_rate")
  echo "poor-network: the after side runs the open scenario at the before side's CPU rate $open_cpu_rate"
}

if [[ $side == before || $side == both ]]; then
  if ((seed_only)); then
    # The sizing check measures and stores no row, so its before side sits at R whatever the store holds.
    measure_before "${before_rev_resolved:-$before_rev}" "$scenarios" "$open_conditions"
  elif [[ $mode == explicit || $side == before ]]; then
    measure_before "$before_rev" "$scenarios" "$open_conditions"
  elif [[ -n $before_scenarios || -n $before_conditions ]]; then
    measure_before "$before_rev_resolved" "$before_scenarios" "$before_conditions"
  fi
  if [[ $side == both && ",$scenarios," == *",open,"* && ${#open_rate_args[@]} -eq 0 ]] && ((!seed_only)); then
    share_open_rate
  fi
fi

if [[ $stored_mode_before == 1 ]]; then
  # The before side the report reads: the rows measured now, with the stored rows merged in, each row's source named.
  measured_arg=()
  [[ -f $run_dir/before.json ]] && measured_arg=(--measured "$run_dir/before.json")
  stored_arg=()
  ((${#stored_files[@]} == 0)) || stored_arg=(--stored "$(IFS=,; echo "${stored_files[*]}")")
  if [[ $side == both ]]; then
    template_arg=(--template "$run_dir/after.json")
  fi
fi

if [[ $side == after || $side == both ]]; then
  name_trial_commit "$after_commit" "$after_src"
  run_staged_side after "$after_src" "$bench_trial_script" "$after_commit" "$after_bin" \
    "$scenarios" "$open_conditions" \
    || die "$?" "the after side failed; see $run_dir/after.json"
fi

if ((seed_only)); then
  echo "poor-network: seed-only sizes in $run_dir"
  exit 0
fi

if [[ $stored_mode_before == 1 ]]; then
  node "$BENCH_DIR/before-store.mjs" assemble --out "$run_dir/before-assembled.json" \
    ${measured_arg+"${measured_arg[@]}"} ${template_arg+"${template_arg[@]}"} ${stored_arg+"${stored_arg[@]}"}
  # The rows measured now are stored when they are load-safe; the stored ones are already there.
  if [[ -n ${measured_rows:-} && -f $run_dir/before.json ]]; then
    node "$BENCH_DIR/before-store.mjs" save --rev "$before_rev_resolved" --chrome "$chrome_version" \
      --seed "$seed_hash" --tree "$bench_tree" --rows "$measured_rows" \
      --side "$run_dir/before.json" --root "$store_root" --loadsafe "$load_safe_file" >/dev/null
  fi
  mv "$run_dir/before-assembled.json" "$run_dir/before.json"
fi

echo "poor-network: JSON in $run_dir"
if [[ $side == both ]]; then
  node "$BENCH_DIR/report.mjs" "$run_dir/before.json" "$run_dir/after.json"
elif [[ -n $before_run ]]; then
  node "$BENCH_DIR/report.mjs" "$before_run/before.json" "$run_dir/after.json"
else
  node "$BENCH_DIR/report.mjs" "$run_dir/$side.json"
fi
