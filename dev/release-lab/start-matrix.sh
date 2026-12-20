#!/usr/bin/env bash
# The release lab's start matrix: cold server-start timing through scripts/release/startup-lab.sh. Sourced by run.sh;
# this file defines functions only and uses the lab paths, readers and logging that run.sh defines.

# ---- the start matrix ------------------------------------------------------------------------------------------------

# startup_build_link: the build directory scripts/release/startup-lab.sh reads for the build it is asked to start, named
# `to`: the two binaries and the commit they were built from, as that script's own `install` writes them.
startup_build_link() {
  local bin="$STARTUP/bin-to"
  rm -rf "$bin"
  mkdir -p "$bin" || fail "the startup lab's build directory writes: $bin"
  ln -sfn "$TOOLS/release/charliebot-server" "$bin/charliebot-server" \
    && ln -sfn "$TOOLS/release/charliebot" "$bin/charliebot" \
    && ln -sfn "$TOOLS/COMMIT" "$bin/COMMIT" \
    || fail "the startup lab's build links write: $bin"
}

# startup_lab_copy: the start matrix's copy of startup-lab.sh. The copy redirects only the trial tree root: the short
# /tmp link keeps the trial's tmux and browser socket paths inside the sun_path budget while the link's target keeps the
# large tree in the lab's scratch directory. The source script and the server it times are unchanged.
startup_lab_copy() {
  local source="$FLOW/scripts/release/startup-lab.sh" copy="$FLOW/scripts/release/startup-lab-lab.sh"
  cp "$source" "$copy" || fail "the startup-lab copy writes: $copy"
  [ "$(grep -cF -- '--tree-root "$LAB/trials"' "$copy")" = 1 ] \
    || fail 'startup-lab.sh has one tree-root use for the lab copy'
  sed -i 's|--tree-root "$LAB/trials"|--tree-root "$STARTUP_LAB_TRIAL_ROOT"|' "$copy"
  [ "$(grep -cF -- '--tree-root "$STARTUP_LAB_TRIAL_ROOT"' "$copy")" = 1 ] \
    || fail 'the startup-lab copy redirects its tree root'
}

# startup_lab_layout: the entries scripts/release/startup-lab.sh reads, pointed at this lab's seed, tools and build.
# The probe answer travels as a file: no stand-in server answers the live home's resolve API in a starts run.
startup_lab_layout() {
  startup_build_link
  [ -d "$SEED" ] || fail "the lab seed home exists; run --prepare: $SEED"
  [ -f "$STARTUP/live-home/config.yaml" ] || fail "the lab live home exists; run --prepare: $STARTUP/live-home"
  printf '{"option":%s}\n' "$PROBE_OPTION" > "$STARTUP/live-home/probe-answer.json" \
    || fail "the probe answer file writes: $STARTUP/live-home/probe-answer.json"
  mkdir -p "$STARTUP/trials" || fail "the startup trial directory writes: $STARTUP/trials"
  STARTUP_LAB_TRIAL_ROOT="/tmp/rlt-$(id -u)" || fail 'the execution user id is readable'
  export STARTUP_LAB_TRIAL_ROOT
  ln -sfnT "$STARTUP/trials" "$STARTUP_LAB_TRIAL_ROOT" \
    || fail "the short startup trial link writes: $STARTUP_LAB_TRIAL_ROOT"
  startup_lab_copy
}

# run_one_start: one cold start of --to on the seed home with K readers. The readers start when the trial creates its
# server log and stop at server_ready, so every start has the same schedule around the boot. The startup lab runs from
# the flow checkout, whose git history holds the commit its trial extracts.
run_one_start() {
  local readers=$1 run=$2 pid rc ready read_bytes void=false started=0
  local trial_tree="$STARTUP/trials/trial-${TO:0:12}"
  local out proc_entries
  load1=$(cut -d' ' -f1 /proc/loadavg)
  proc_entries=$(find /proc -maxdepth 1 -name '[0-9]*' 2> /dev/null | wc -l)
  RUN_DIR="$RUNS_DIR/$(date -u +%Y%m%dT%H%M%SZ)-start-r$readers-$run"
  mkdir -p "$RUN_DIR" || fail "the run directory writes: $RUN_DIR"
  rm -rf "$trial_tree"
  out="$RUN_DIR/startup-lab.out"
  log "start $run with $readers reader(s): $TO cold on the seed home, load $load1"

  ( STARTUP_LAB_DIR="$STARTUP" LAB_START=release \
    CHARLIEBOT_TRIAL_PROBE_ANSWER="$STARTUP/live-home/probe-answer.json" \
    "$FLOW/scripts/release/startup-lab-lab.sh" time to cold "r$readers-$run" ) > "$out" 2>&1 &
  pid=$!
  READERS_PID=
  while kill -0 "$pid" 2> /dev/null; do
    if [ "$started" = 0 ] && [ -s "$trial_tree/server-1.log" ]; then
      started=1
      start_readers "$readers" 600
    fi
    if [ -n "$READERS_PID" ] && grep -qE '[[:space:]]server_ready[[:space:]]' "$trial_tree/server-1.log" 2> /dev/null; then
      stop_readers
    fi
    sleep 0.05
  done
  wait "$pid"
  rc=$?
  stop_readers
  ready=$(sed -n 's/.*ready_in_ms=\([0-9]*\).*/\1/p' "$out" | tail -1)
  read_bytes=$(sed -n 's/.*disk_read_bytes=\([0-9]*\).*/\1/p' "$out" | tail -1)
  local void=false
  if [ "$rc" -ne 0 ] || [ -z "$ready" ]; then void=true; fi
  printf '{"kind":"start","to":"%s","cache":"cold","readers":%s,"run":%s,"ready_in_ms":%s,"read_bytes":%s,"load1":%s,"proc_entries":%s,"execution_host":"%s","exit":%s,"void":%s}\n' \
    "$TO" "$readers" "$run" "$(json_num "$ready")" "$(json_num "$read_bytes")" "$load1" "$proc_entries" "$HOST_IDENTITY" "$rc" "$void"
  [ "$void" = false ]
}

run_starts() {
  local counts=() k n attempt
  IFS=, read -r -a counts <<< "$READERS"
  for k in "${counts[@]}"; do
    [[ $k =~ ^[0-9]+$ ]] || fail "--readers in --mode starts is a comma-separated list of reader counts: $READERS"
    for ((n = 1; n <= RUNS; n++)); do
      for ((attempt = 1; attempt <= 3; attempt++)); do
        run_one_start "$k" "$n" && break
        log "start $n with $k reader(s) is void on attempt $attempt; starting it again"
      done
      [ "$attempt" -le 3 ] || BAD_RUNS=$((BAD_RUNS + 1))
    done
  done
}
