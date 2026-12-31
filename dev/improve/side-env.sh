# The one owner of the paths and the environment that an improve side runs with.
#
# A round's own side inherits these values from the round runner, which sources this file and calls its functions. A kit
# entry that runs a side outside a round sources the same file (through outside-round.sh) and calls the same functions
# with the values it resolves, so a manual side takes the same profile home, checkout, probe answer, kit, skills,
# browser, round start stamp and PATH that a round side takes. Only the values that cannot exist outside a round differ:
# the entry names its own pinned checkout and its own run directory.
#
# The round's home and runner root under the user's home, and the scratch root that holds the round's directories, are
# owned here: side_env_round_home, side_env_runner_root and side_env_resolve_scratch_root. The browser, and the names
# that repository code and round tools read it from, are SIDE_ENV_BROWSER_INPUTS and side_env_resolve_browser. A round
# policy value that no side reads, ENABLE_ROUND_MERGE, stays in round-merge.sh.
#
# The side environment is set in two steps, as the round sets it. side_env_export_launch runs before the round's CLI
# setup, because that setup runs the round's tools from the PATH it sets. side_env_export runs after the setup and the
# write boundary's check, and sets the kit, the browser and the member CLIs' PATH. The shared mock home that the sides
# seed from is IMPROVE_MOCK_HOME: side_env_resolve_mock_home names it and side_env_export_mock_home exports it, after the
# runner has generated it.
#
# Sourced, not run: this file defines functions and constants and runs nothing.

# The Playwright build whose Chrome every round tool starts. Build 1248 is Google Chrome for Testing 156.0.8078.4, the
# build the improve host holds under the runner's own home. A Playwright update that drops this build stops every
# round at its start, which names the path that is missing.
readonly SIDE_ENV_BROWSER_BUILD='chromium-1248'

# The environment inputs through which repository code and round tools pick a Chrome binary. The round environment sets
# each of them to the round's browser. landing.md's "The round's browser" section lists the same names: change both
# together.
readonly -a SIDE_ENV_BROWSER_INPUTS=(
  IMPROVE_BROWSER
  LIVE_SHOT_CHROME
  POOR_NETWORK_CHROME
  CHARLIEBOT_TEST_CHROME_BIN
  CHROME_BIN
  README_CAPTURE_CHROME
)

# side_env_round_home <home directory>: print the round profile home under that home.
side_env_round_home() {
  printf '%s/improve/home\n' "$1"
}

# side_env_runner_root <home directory>: print the runner root under that home, which holds each kit revision's tools.
side_env_runner_root() {
  printf '%s/improve/runner\n' "$1"
}

# side_env_resolve_scratch_root: set side_env_scratch_root to the directory that holds the round's two scratch
# directories and a side's own TMPDIR: IMPROVE_SCRATCH_ROOT when it is set, else /tmp, where the write boundary allows
# them. A value that is not an absolute path to a writable directory leaves the reason in side_env_error and returns 1.
side_env_resolve_scratch_root() {
  side_env_scratch_root=${IMPROVE_SCRATCH_ROOT-/tmp}
  if [[ $side_env_scratch_root != /* ]]; then
    side_env_error="IMPROVE_SCRATCH_ROOT is not an absolute path: $side_env_scratch_root"
    return 1
  fi
  if [[ ! -d $side_env_scratch_root || ! -w $side_env_scratch_root ]]; then
    side_env_error="IMPROVE_SCRATCH_ROOT names a missing or unwritable directory: $side_env_scratch_root"
    return 1
  fi
}

# side_env_resolve_mock_home <home directory> <mock-home binary>: set side_env_mock_home to the shared mock home that the
# binary's version names under that home. A binary that cannot report its version, or a version that is not a directory
# name, leaves the reason in side_env_error and returns 1.
side_env_resolve_mock_home() {
  local home=$1 binary=$2 version
  if ! version=$("$binary" version 2>&1); then
    side_env_error="cannot read mock-home version from $binary: ${version:-mock-home version returned no diagnostic}"
    return 1
  fi
  if [[ ! $version =~ ^[[:alnum:]_.-]+$ || $version == . || $version == .. ]]; then
    side_env_error="mock-home version is not a directory name: $version"
    return 1
  fi
  side_env_mock_home=$home/improve/mock-home/$version
}

# side_env_export_mock_home <directory>: export IMPROVE_MOCK_HOME as the shared mock home that a round's sides read and
# seed from. mock-home writes the manifest last, so a directory without a non-empty manifest is not a complete home: it
# leaves the reason in side_env_error and returns 1.
side_env_export_mock_home() {
  local directory=$1
  if [[ ! -s $directory/manifest.json ]]; then
    side_env_error="the shared mock home is incomplete; missing manifest: $directory/manifest.json"
    return 1
  fi
  export IMPROVE_MOCK_HOME=$directory
}

# side_env_round_stamp: print the round's start stamp, which names its evidence directory.
side_env_round_stamp() {
  date -u +%Y%m%dT%H%M%SZ
}

# side_env_resolve_browser <home directory>: set side_env_browser_path to the one executable Chrome of the pinned build
# under <home>, or leave the reason in side_env_browser_error and return 1. A round takes no browser from PATH, because
# the system chromium is a snap wrapper, and snap-confine cannot start inside the round's write boundary.
side_env_resolve_browser() {
  local home=$1 build_dir candidate
  local -a found=()
  build_dir="$home/.cache/ms-playwright/$SIDE_ENV_BROWSER_BUILD"
  for candidate in "$build_dir"/chrome-linux*/chrome; do
    [[ -x $candidate ]] && found+=("$candidate")
  done
  case ${#found[@]} in
    1)
      side_env_browser_path=${found[0]}
      return 0
      ;;
    0)
      side_env_browser_error="the round's browser is missing: no executable Chrome at $build_dir/chrome-linux*/chrome"
      return 1
      ;;
    *)
      side_env_browser_error="the round's browser is ambiguous: ${found[*]}"
      return 1
      ;;
  esac
}

# side_env_tmpdir <directory>: export TMPDIR as the side's scratch root. The round's scope makes the directory under the
# round TMPDIR; an outside entry makes one under the host's short scratch root, which the trial's socket paths need.
side_env_tmpdir() {
  export TMPDIR=$1
}

# side_env_claude_config_dir <home directory>: print the Claude config directory a side uses under that home. The round
# and a kit entry outside a round both take it from here, so the directory's name has one owner.
side_env_claude_config_dir() {
  printf '%s/.claude-improve\n' "$1"
}

# side_env_kit_cli: print the charliebot of the kit revision, the --helper-cli that a serve side passes to its trial for
# the kit-role verbs. The kit and its charliebot sit side by side under one directory in a round (the runner's commit
# bin) and outside a round (the runner's bin of the live revision), so the path is the kit's parent's charliebot.
side_env_kit_cli() {
  printf '%s/../charliebot\n' "$IMPROVE_KIT_DIR"
}

# side_env_export_launch <key=value...>: export the launch values of a side and put the runner's tools first on PATH.
#   Required: home (the round profile home), repo_root (the checkout of the served commit), claude_config_dir,
#   direction, probe_answer (the file CHARLIEBOT_TRIAL_PROBE_ANSWER names) and runner_bin (the runner's bin directory).
#   Optional: launch_dir and repository, each exported only when given.
# A required value that is missing or empty leaves the reason in side_env_error and returns 1, so no value is exported
# as an empty default.
side_env_export_launch() {
  local argument key value name base
  local home= repo_root= claude_config_dir= direction= probe_answer= runner_bin= launch_dir= repository=
  for argument in "$@"; do
    key=${argument%%=*}
    value=${argument#*=}
    case $key in
      home | repo_root | claude_config_dir | direction | probe_answer | runner_bin | launch_dir | repository)
        printf -v "$key" '%s' "$value"
        ;;
      *)
        side_env_error="not a launch side environment key: $key"
        return 1
        ;;
    esac
  done
  for name in home repo_root claude_config_dir direction probe_answer runner_bin; do
    if [[ -z ${!name} ]]; then
      side_env_error="$name is empty, so the side environment is not complete"
      return 1
    fi
  done
  export CHARLIEBOT_HOME=$home
  export CHARLIEBOT_REPO_ROOT=$repo_root
  export CLAUDE_CONFIG_DIR=$claude_config_dir
  export IMPROVE_DIRECTION=$direction
  export CHARLIEBOT_TRIAL_PROBE_ANSWER=$probe_answer
  if [[ -n $launch_dir ]]; then
    export IMPROVE_LAUNCH_DIR=$launch_dir
  fi
  if [[ -n $repository ]]; then
    export IMPROVE_REPOSITORY=$repository
  fi
  base=${PATH:-/usr/local/bin:/usr/bin:/bin}
  export PATH="$runner_bin:$HOME/.local/bin:$HOME/.cargo/bin:$base"
}

# side_env_export <key=value...>: export the kit, the skills and the browser of a side, and put the directories of the
# served tree's tools first on PATH.
#   Required: kit_revision, kit_dir, skills_dir and browser (the one Chrome that every round tool starts).
#   Optional: path_prefix, the directories put first on PATH, which may be empty when a side has none.
# A required value that is missing or empty leaves the reason in side_env_error and returns 1.
side_env_export() {
  local argument key value name input
  local kit_revision= kit_dir= skills_dir= browser= path_prefix=
  for argument in "$@"; do
    key=${argument%%=*}
    value=${argument#*=}
    case $key in
      kit_revision | kit_dir | skills_dir | browser | path_prefix)
        printf -v "$key" '%s' "$value"
        ;;
      *)
        side_env_error="not a side environment key: $key"
        return 1
        ;;
    esac
  done
  for name in kit_revision kit_dir skills_dir browser; do
    if [[ -z ${!name} ]]; then
      side_env_error="$name is empty, so the side environment is not complete"
      return 1
    fi
  done
  export IMPROVE_KIT_REVISION=$kit_revision
  export IMPROVE_KIT_DIR=$kit_dir
  export IMPROVE_SKILLS_DIR=$skills_dir
  for input in "${SIDE_ENV_BROWSER_INPUTS[@]}"; do
    export "$input=$browser"
  done
  if [[ -n $path_prefix ]]; then
    export PATH="$path_prefix:$PATH"
  fi
}
