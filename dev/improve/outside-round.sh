# The round host's setup for a kit entry that runs outside a round: the round profile home and the live revision's
# tools. Two entries source it: merge-outside-round.sh (a merge) and github-post-outside-round.sh (every other
# github-post.sh verb). This file is the one owner of that setup, so the two entries resolve the home and the tools
# the same way.
#
# The runner keeps each kit revision's tools under ~/improve/runner/bin/<revision>/: the charliebot that a round calls,
# the gh shim, the leak scripts and the kit (kit/). The link ~/improve/runner/bin/charliebot names the live revision,
# the revision of the latest launch. The round profile home is ~/improve/home, which the runner refreshes at every
# launch with the leak patterns file that github-post.sh reads. No copy of that file is made anywhere else.
#
# refuse <reason>: name the reason on stderr, with the entry's own name, and exit 2. Nothing is sent.
#
# outside_round_absolute <option> <path>: set resolved_path to the absolute form of an evidence directory, or refuse by
# name when a relative path does not resolve.
#
# outside_round_enter: refuse by name when the round profile home, its leak patterns file or the live revision's
# tools are missing or do not run. Otherwise set CHARLIEBOT_HOME to the round profile home, put the live revision's
# tool directory first on PATH, and set live_script to the live kit's github-post.sh. Call it before any text leaves
# the host.
#
# Sourced, not run: this file defines functions and runs nothing.

refuse() {
  printf '%s: %s; nothing was sent.\n' "${0##*/}" "$*" >&2
  exit 2
}

# outside_round_absolute <option> <path>: set resolved_path to the absolute form of the directory that <option> names.
# A relative path resolves against the current directory. One that does not resolve refuses by name and says it is
# relative, so the caller does not report a missing file beneath a directory the user meant elsewhere. This sets a
# variable rather than printing one, because a refusal inside command substitution would exit only that subshell.
outside_round_absolute() {
  local option=$1 path=$2
  if [[ $path == /* ]]; then
    resolved_path=$path
    return 0
  fi
  resolved_path=$(realpath -e -- "$path" 2> /dev/null) \
    || refuse "$option names the relative path \"$path\", which does not resolve from $PWD; give an absolute path"
}

outside_round_enter() {
  [[ -z ${IMPROVE_LAUNCH_DIR-} ]] \
    || refuse "IMPROVE_LAUNCH_DIR names a round, and this entry point runs outside a round"

  # The round profile home and the runner root, as remote-runner.sh sets them.
  local round_home="$HOME/improve/home" runner_root="$HOME/improve/runner"
  [[ -d $round_home ]] || refuse "the round profile home is missing: $round_home"
  local patterns="$round_home/skills_leak_patterns.local.txt"
  [[ -r $patterns ]] || refuse "the round profile home lacks its leak patterns file: $patterns"

  local live_link="$runner_root/bin/charliebot"
  [[ -L $live_link ]] || refuse "the live charliebot link is missing: $live_link"
  local live_target live live_binary
  live_target=$(readlink -- "$live_link")
  live=${live_target#charliebot-}
  [[ $live_target == "charliebot-$live" && $live =~ ^[0-9a-f]{40}$ ]] \
    || refuse "the live charliebot link names no kit revision: $live_link -> $live_target"
  live_dir="$runner_root/bin/$live"
  live_binary="$live_dir/charliebot"
  [[ -x $live_binary ]] || refuse "the live revision $live has no charliebot: $live_binary"
  [[ $(readlink -f -- "$live_binary") == "$(readlink -f -- "$live_link")" ]] \
    || refuse "the live revision's charliebot does not resolve to the live link: $live_binary"
  "$live_binary" screenshots sizes > /dev/null || refuse "the live charliebot does not run: $live_binary"

  live_script="$live_dir/kit/dev/improve/github-post.sh"
  [[ -x $live_script ]] || refuse "the live revision $live has no kit script: $live_script"

  export CHARLIEBOT_HOME=$round_home
  export PATH="$live_dir:$PATH"
}
