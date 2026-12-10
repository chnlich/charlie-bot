# Where the poor-network sides build, and how one side's server is built. run.sh sources this file, and the file defines
# functions only.
#
# A side builds in its own cargo target directory, <build root>/poor-network-<side>. The build root never lies inside
# the run's out directory: the evidence copies every entry of that directory to the agent box, and one target directory
# is 1.2-1.6 GiB. Inside an improve round the build root is the round's pinned target cache, which target-cache.sh names
# and remote-runner.sh trims at the round's start, under its size cap and free-space floor. Outside a round nothing
# defaults: the caller names the root with --build-dir.
#
# Beside each binary, <binary>.source-commit holds the full sha of the commit the side was built from. The serve check
# of the trial (scripts/release/trial-side-cli.sh) reads it and names that commit in its refusal.
#
# The run directory keeps each side's record, server-<side>.txt: the commit the binary was built from, the binary's path
# and its sha256. The binary itself stays in the build root.

source "$(dirname "${BASH_SOURCE[0]}")/../improve/target-cache.sh"

# build_side_root <--build-dir value, or empty> <out directory>: prints the build root, created when absent. Without a
# value, a run inside an improve round takes the round's target cache, and any other run exits 2 and names the missing
# location. A root inside the out directory also exits 2. The path is resolved first, so a symlink into the out
# directory is refused too.
build_side_root() {
  local named=$1 out_dir=$2 root
  out_dir=$(cd -- "$out_dir" && pwd -P) || return $?
  if [[ -n $named ]]; then
    root=$named
  elif [[ -n ${IMPROVE_DIRECTION:-} ]]; then
    root=$(target_cache_root "$HOME")/$IMPROVE_DIRECTION
  else
    printf '%s\n' "poor-network: no build location: pass --build-dir DIR, outside --out-dir," \
      "or run inside an improve round, whose IMPROVE_DIRECTION names its target cache" >&2
    return 2
  fi
  root=$(realpath -m -- "$root") || return $?
  if [[ $out_dir == / || $root == "$out_dir" || $root/ == "$out_dir"/* ]]; then
    printf 'poor-network: the build root %s lies inside --out-dir %s; build products stay out of the evidence\n' \
      "$root" "$out_dir" >&2
    return 2
  fi
  mkdir -p -- "$root"
  printf '%s\n' "$root"
}

# build_side_server <source directory> <side> <commit> <build root> <run directory>: builds the server, CLI and
# mock-home of the source directory's rust workspace into <build root>/poor-network-<side>, writes
# <run directory>/server-<side>.txt, writes <binary>.source-commit, and prints the server binary's path. The commit is
# the full 40-character sha the side was built from. A failed build, or one that leaves no executable server, returns 1
# after naming it.
build_side_server() {
  local source_dir=$1 side=$2 commit=$3 build_root=$4 run_dir=$5
  local target=$build_root/poor-network-$side binary sha
  binary=$target/release/charliebot-server
  if ! (cd "$source_dir/rust" && CARGO_TARGET_DIR="$target" \
    cargo build --release --locked -p charliebot-server -p charliebot-cli -p charliebot-mock-home); then
    printf 'poor-network: the %s side did not build from %s\n' "$side" "$source_dir" >&2
    return 1
  fi
  [[ -x $binary ]] || {
    printf 'poor-network: the %s side build left no executable %s\n' "$side" "$binary" >&2
    return 1
  }
  printf '%s\n' "$commit" >"$binary.source-commit"
  sha=$(sha256sum -- "$binary" | cut -d' ' -f1)
  printf 'commit %s\nbinary %s\nsha256 %s\n' "$commit" "$binary" "$sha" >"$run_dir/server-$side.txt"
  printf '%s\n' "$binary"
}

# side_server_binary <side> <source directory> <commit> <build root> <run directory> <given binary, or empty>: prints
# the server binary of a side. Without a given binary, it builds the side (build_side_server). With one, the side runs
# that binary unbuilt: <run directory>/server-<side>.txt names the commit, the binary's path and the binary's sha256, and
# no source-commit record is written beside the binary, which the run does not own. The commit is the one the side's
# trial measures, so the caller passes a binary built from it.
side_server_binary() {
  local side=$1 source_dir=$2 commit=$3 build_root=$4 run_dir=$5 given=$6 sha
  if [[ -z $given ]]; then
    build_side_server "$source_dir" "$side" "$commit" "$build_root" "$run_dir"
    return
  fi
  # Command substitution does not inherit errexit here, so each step that can fail names its own exit.
  sha=$(sha256sum -- "$given" | cut -d' ' -f1) \
    || { printf 'poor-network: the %s side server %s cannot be read for its sha256\n' "$side" "$given" >&2; return 1; }
  printf 'commit %s\nbinary %s\nsha256 %s\n' "$commit" "$given" "$sha" >"$run_dir/server-$side.txt" \
    || { printf 'poor-network: the %s side record %s cannot be written\n' "$side" "$run_dir/server-$side.txt" >&2
         return 1; }
  printf '%s\n' "$given"
}
