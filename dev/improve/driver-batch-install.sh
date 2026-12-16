#!/usr/bin/env bash
# Install one ux driver batch into ~/improve/ux/drivers. It is the only path that writes that directory.
#
#   dev/improve/driver-batch-install.sh <staged dir> <batch name>
#
# The staged dir is a batch: a MANIFEST.sha256 and the batch's .mjs drivers. The batch is the whole installed set, so
# the installed drivers hold exactly the staged files. Run it on host3. Preflight, in order:
#   1. driver-manifest-check.sh passes on the staged dir; the check also refuses a batch whose driver imports a
#      relative file that does not exist, so every installed driver can load its imports;
#   2. no remote-runner.sh or trial-side.sh process runs under $HOME/improve/launch/: a round would read the drivers.
# Then the batch is copied to ~/improve/ux/drivers.new-<batch>, the modes are set, and the copy is checked: the copy
# passes driver-manifest-check.sh, and its MANIFEST.sha256 is the staged one. Two renames follow: the old drivers
# directory to ~/improve/ux/drivers.bak-<UTC time>, then the copy to ~/improve/ux/drivers. One mv cannot replace a
# non-empty directory, so the old one moves aside first. After the renames, driver-manifest-check.sh runs on drivers,
# and one line `<batch>\t<UTC time>\tpass` is appended to ~/improve/ux/install-record.tsv.
#
# A failure before the first rename leaves drivers untouched and removes the copy. A failure after the first rename
# moves the old directory back to drivers, keeps the failed copy at drivers.new-<batch>, and says so on stderr.
# The batch name is one path component: it starts with a letter or digit and holds letters, digits, dots, underscores
# and dashes.
set -uo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
CHECK="$SCRIPT_DIR/driver-manifest-check.sh"

die() {
  printf 'driver-batch-install: %s\n' "$*" >&2
  exit 1
}

if [[ $# -ne 2 ]]; then
  die "usage: driver-batch-install.sh <staged dir> <batch name>"
fi
staged=$1
batch=$2
if [[ ! $batch =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]]; then
  die "batch name '$batch' is not one path component"
fi
if [[ ! -d $staged ]]; then
  die "staged dir $staged does not exist"
fi

ux_root="$HOME/improve/ux"
drivers="$ux_root/drivers"
new="$ux_root/drivers.new-$batch"
record="$ux_root/install-record.tsv"
stamp=$(date -u +%Y%m%dT%H%M%SZ)
bak="$ux_root/drivers.bak-$stamp"
if [[ ! -d $drivers ]]; then
  die "$drivers does not exist; there is no old set to move aside"
fi
if [[ -e $bak ]]; then
  die "$bak already exists; pick another moment or look at it first"
fi

"$CHECK" "$staged" >/dev/null || die "staged batch $staged fails its manifest check; nothing installed"

# The launch directory of this HOME. A process started from it runs a round that reads these drivers.
ps_out=$(ps -eww -o pid= -o args=) || die "ps failed; the stop check cannot run"
running=$(grep -F -- "$HOME/improve/launch/" <<<"$ps_out" | grep -E '(remote-runner|trial-side)\.sh')
if [[ -n $running ]]; then
  printf '%s\n' "$running" >&2
  die "a round is running under $HOME/improve/launch/ (its processes are above); refusing the install"
fi

created=0
discard_copy() {
  if (( created )); then
    rm -rf -- "$new"
  fi
  die "$*"
}

# Restore the old set after the first rename. A copy that is at drivers moves to drivers.new-<batch> first, so the
# failed copy stays for inspection and drivers is free for the old set.
restore_old() {
  local reason=$1
  if [[ -e $drivers ]]; then
    mv -- "$drivers" "$new" || die "$reason; moving the installed copy to $new failed; the old set is at $bak"
  fi
  mv -- "$bak" "$drivers" || die "$reason; moving $bak back to $drivers failed; the old set is at $bak"
  die "$reason; restored the old drivers directory from $bak; the failed copy is at $new"
}

mkdir -- "$new" || die "could not create $new; it may be left from an earlier run: look at it, then remove it"
created=1

(cd -- "$staged" && cp -- * "$new"/) || discard_copy "copying $staged to $new failed"

shopt -s nullglob
for f in "$new"/*; do
  case $f in
    */MANIFEST.sha256) chmod 644 -- "$f" ;;
    *.sh) chmod 700 -- "$f" ;;
    *) chmod 600 -- "$f" ;;
  esac || discard_copy "setting the mode of $f failed"
done
shopt -u nullglob

"$CHECK" "$new" >/dev/null || discard_copy "the copy $new fails its manifest check"
cmp -s -- "$staged/MANIFEST.sha256" "$new/MANIFEST.sha256" \
  || discard_copy "the copy's MANIFEST.sha256 differs from the staged one"

mv -- "$drivers" "$bak" || discard_copy "moving $drivers aside to $bak failed"
mv -- "$new" "$drivers" || restore_old "moving the copy to $drivers failed"

check_out=$("$CHECK" "$drivers") || restore_old "the installed drivers fail the post-install check"
printf '%s\t%s\tpass\n' "$batch" "$stamp" >>"$record" || restore_old "appending to $record failed"

printf 'driver-batch-install: installed %s (%s entries); the old set is at %s; record in %s\n' \
  "$batch" "$check_out" "$bak" "$record"
