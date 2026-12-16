#!/usr/bin/env bash
# Move one CharlieBot host path to its owned home or restore it.
#
#   scripts/migrate-home-paths.sh <releases|logs|lock|publish|remote-runs> <forward|rollback> --confirm
#
# Each call moves exactly one component. It takes the shared host release lock, refuses active release, switch or land
# work and pending watches that name the path, and records counts and file snapshots under
# $CHARLIEBOT_HOME/run/migrate-home-paths/<component>. A failed step stops in place; it never retries or deletes its
# evidence. Production moves require --confirm on every call.
set -uo pipefail
umask 077

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
. "$SCRIPT_DIR/home-paths.sh"

OLD_RELEASES="$HOME/charliebot-releases"
OLD_LOGS="$HOME/charliebot-release-logs"
OLD_LOCK="$HOME/charliebot-release.lock"
OLD_PUBLISH="$HOME/charliebot-publish"
OLD_REMOTE_RUNS="$HOME/charliebot_runs"
USER_UNITS="$HOME/.config/systemd/user"
PROFILE_CONFIG="$CHARLIEBOT_PROFILE_HOME/config.yaml"
SESSIONS_DIR="$CHARLIEBOT_PROFILE_HOME/sessions"
STATE_ROOT="$CHARLIEBOT_PROFILE_HOME/run/migrate-home-paths"
PROFILE_EXCLUDE="$CHARLIEBOT_PROFILE_HOME/.git/info/exclude"

die() {
  echo "migrate-home-paths: $*" >&2
  exit 1
}

usage() {
  echo "usage: migrate-home-paths.sh <releases|logs|lock|publish|remote-runs> <forward|rollback> --confirm" >&2
  exit 2
}

[ "$#" -ge 2 ] || usage
GROUP=$1
DIRECTION=$2
[ "$#" -eq 3 ] && [ "$3" = --confirm ] \
  || die "--confirm is required for each production migration or rollback"
case "$DIRECTION" in
  forward | rollback) ;;
  *) usage ;;
esac

case "$GROUP" in
  releases)
    OLD=$OLD_RELEASES NEW=$CHARLIEBOT_RELEASES_HOME EXCLUDE=
    EDIT_FILES=("$USER_UNITS/charliebot-boot.service") ;;
  logs)
    OLD=$OLD_LOGS NEW=$CHARLIEBOT_RELEASE_LOG_HOME EXCLUDE=logs/release/
    EDIT_FILES=() ;;
  lock)
    OLD=$OLD_LOCK NEW=$CHARLIEBOT_RELEASE_LOCK_HOME EXCLUDE=run/
    EDIT_FILES=() ;;
  publish)
    OLD=$OLD_PUBLISH NEW=$CHARLIEBOT_PUBLISH_HOME EXCLUDE=publish/
    EDIT_FILES=("$PROFILE_CONFIG" "$USER_UNITS/charliebot-publish.service") ;;
  remote-runs)
    OLD=$OLD_REMOTE_RUNS NEW=$CHARLIEBOT_REMOTE_RUNS_HOME EXCLUDE=remote-runs/
    EDIT_FILES=() ;;
  *) usage ;;
esac

STATE="$STATE_ROOT/$GROUP"
if [ "$GROUP" = lock ]; then
  MOVED=("$OLD" "$OLD.holder")
  MOVED_NEW=("$NEW" "$NEW.holder")
else
  MOVED=("$OLD")
  MOVED_NEW=("$NEW")
fi

# The lock path is the old inode until its move, then the profile path. Both present means two locks already exist.
if [ -e "$OLD_LOCK" ] && [ -e "$CHARLIEBOT_RELEASE_LOCK_HOME" ]; then
  die "refused: both $OLD_LOCK and $CHARLIEBOT_RELEASE_LOCK_HOME exist"
fi
if [ -e "$OLD_LOCK" ]; then
  export CHARLIEBOT_RELEASE_LOCK="$OLD_LOCK"
elif [ -e "$CHARLIEBOT_RELEASE_LOCK_HOME" ]; then
  export CHARLIEBOT_RELEASE_LOCK="$CHARLIEBOT_RELEASE_LOCK_HOME"
else
  die "refused: neither host release lock exists"
fi
. "$SCRIPT_DIR/release/lock.sh"
release_lock_take migrate-home-paths.sh - || die "refused: the host release lock is held by a release or switch"
trap release_lock_release EXIT

tree_manifest() {
  local path regular_count link_count dir_count byte_count files links dirs bytes
  files=0 links=0 dirs=0 bytes=0
  for path in "$@"; do
    [ -e "$path" ] || [ -L "$path" ] || continue
    regular_count=$(find "$path" -type f -print | wc -l) || return 1
    link_count=$(find "$path" -type l -print | wc -l) || return 1
    dir_count=$(find "$path" -type d -print | wc -l) || return 1
    byte_count=$(find "$path" -type f -printf '%s\n' | awk '{ total += $1 } END { print total + 0 }') || return 1
    files=$((files + regular_count))
    links=$((links + link_count))
    dirs=$((dirs + dir_count))
    bytes=$((bytes + byte_count))
  done
  printf 'files=%s links=%s dirs=%s bytes=%s\n' "$files" "$links" "$dirs" "$bytes"
}

in_flight_checks() {
  local listing line pid command args trigger
  listing=$(cd "$REPO_ROOT" && charliebot land queue list 2>&1) \
    || die "refused: charliebot land queue list failed: $listing"
  while IFS= read -r line; do
    case "$line" in
      turn\ *) die "refused: a landing is in flight ($line)" ;;
    esac
  done <<< "$listing"
  listing=$(ps -eo pid=,comm=,args=) || die "refused: cannot inspect release, switch and land processes"
  while read -r pid command args; do
    case " $command $args " in
      *release.sh* | *switch-server.sh* | *"charliebot land"*)
        die "refused: an in-flight release, switch or land process exists (pid $pid: $command $args)" ;;
    esac
  done <<< "$listing"
  trigger=$(python3 -I - "$SESSIONS_DIR" "$HOME" "$CHARLIEBOT_PROFILE_HOME" "$@" <<'PY'
import json
import os
import re
import sys

sessions, home, profile, *match_paths = sys.argv[1:]
needles = set()
for path in match_paths:
    path = os.path.normpath(path)
    needles.add(path)
    for root, variable, forms in (
        (home, "HOME", ("$HOME/", "${HOME}/", "~/")),
        (profile, "CHARLIEBOT_HOME", ("$CHARLIEBOT_HOME/", "${CHARLIEBOT_HOME}/")),
    ):
        prefix = root.rstrip(os.sep) + os.sep
        if path.startswith(prefix):
            tail = path[len(prefix):]
            needles.update(form + tail for form in forms)
            if variable == "CHARLIEBOT_HOME" and profile == os.path.join(home, ".charliebot"):
                needles.add("~/.charliebot/" + tail)

patterns = [
    (path, re.compile(r"(?<![A-Za-z0-9._-])" + re.escape(path) + r"(?=$|[/\s\"'?#])"))
    for path in sorted(needles)
]

def matching_path(value):
    if isinstance(value, str):
        for path, pattern in patterns:
            if pattern.search(value):
                return path
    return None

def contains_target(value):
    path = matching_path(value)
    if path:
        return path
    if isinstance(value, dict):
        return next((path for item in value.values() if (path := contains_target(item))), None)
    if isinstance(value, list):
        return next((path for item in value if (path := contains_target(item))), None)
    return None

if os.path.isdir(sessions):
    with os.scandir(sessions) as entries:
        session_dirs = sorted((entry for entry in entries if entry.is_dir(follow_symlinks=False)), key=lambda entry: entry.name)
    for session in session_dirs:
        trigger_dir = os.path.join(session.path, "triggers")
        if not os.path.isdir(trigger_dir):
            continue
        with os.scandir(trigger_dir) as entries:
            trigger_files = sorted(
                (entry for entry in entries if entry.name.endswith(".json") and entry.is_file(follow_symlinks=False)),
                key=lambda entry: entry.name,
            )
        for entry in trigger_files:
            with open(entry.path, encoding="utf-8") as handle:
                record = json.load(handle)
            targets = record.get("watch_targets", [])
            path = contains_target(targets)
            if record.get("status") == "pending" and path:
                print(f"{path}\t{entry.path}")
                sys.exit(0)
PY
  ) || die "refused: cannot inspect pending watches under $SESSIONS_DIR"
  [ -z "$trigger" ] || die "refused: a pending watch names a component path: $trigger"
}

validate_profile_repository() {
  [ -d "$CHARLIEBOT_PROFILE_HOME/.git" ] \
    || die "refused: $CHARLIEBOT_PROFILE_HOME must be a git repository with a .git directory"
  [ ! -e "$CHARLIEBOT_PROFILE_HOME/.gitignore" ] \
    || die "refused: $CHARLIEBOT_PROFILE_HOME/.gitignore must be absent for migration exclusions"
  git -C "$CHARLIEBOT_PROFILE_HOME" rev-parse --git-dir > /dev/null 2>&1 \
    || die "refused: $CHARLIEBOT_PROFILE_HOME is not a git repository"
}

rewrite_paths_to_temp() {
  local file=$1 old_name=$2 new_path=$3 mode
  python3 -I - "$file" "$old_name" "$new_path" "$HOME" "$GROUP" <<'PY'
import os
import re
import stat
import sys

path, name, new, home, group = sys.argv[1:]
with open(path, encoding="utf-8") as handle:
    original = handle.read()
forms = ["$$HOME/" + name, "${HOME}/" + name, "$HOME/" + name, "~/" + name, home + "/" + name]
pattern = re.compile("(?:" + "|".join(re.escape(form) for form in forms) + r")(?=$|[/\s\"'?#])")
if group == "publish" and path.endswith("config.yaml"):
    lines = original.splitlines(keepends=True)
    in_publish = False
    count = 0
    rewritten = []
    for line in lines:
        if line and not line[0].isspace() and not line.startswith("#"):
            in_publish = line.split(":", 1)[0] == "publish"
        if in_publish:
            line, found = pattern.subn(lambda _: new, line)
            count += found
        rewritten.append(line)
    updated = "".join(rewritten)
else:
    updated, count = pattern.subn(lambda _: new, original)
if count == 0:
    raise SystemExit(f"migrate-home-paths: {path} contains no {name} path")
temporary = path + ".migrate-home-paths.tmp"
descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
    handle.write(updated)
    handle.flush()
    os.fsync(handle.fileno())
os.chmod(temporary, stat.S_IMODE(os.stat(path).st_mode))
print(temporary)
PY
}

file_sha() {
  sha256sum "$1" | awk '{ print $1 }'
}

require_git_exclude() {
  validate_profile_repository
  mkdir -p "$(dirname "$PROFILE_EXCLUDE")" || die "cannot create $(dirname "$PROFILE_EXCLUDE")"
  [ -f "$PROFILE_EXCLUDE" ] || : > "$PROFILE_EXCLUDE" || die "cannot create $PROFILE_EXCLUDE"
}

add_exclude() {
  [ -n "$EXCLUDE" ] || return 0
  require_git_exclude
  if ! grep -qxF -- "$EXCLUDE" "$PROFILE_EXCLUDE"; then
    : > "$STATE/exclude-added" || die "cannot record the $EXCLUDE exclusion"
    printf '%s\n' "$EXCLUDE" >> "$PROFILE_EXCLUDE" || die "cannot append $EXCLUDE to $PROFILE_EXCLUDE"
  else
    : > "$STATE/exclude-preexisting" || die "cannot record the existing $EXCLUDE exclusion"
  fi
}

remove_exclude() {
  [ -e "$STATE/exclude-added" ] || return 0
  awk -v exclude="$EXCLUDE" '$0 == exclude && !removed { removed=1; next } { print } END { if (!removed) exit 2 }' \
    "$PROFILE_EXCLUDE" > "$PROFILE_EXCLUDE.migrate-home-paths.tmp" \
    || die "cannot remove the migration exclusion from $PROFILE_EXCLUDE"
  mv -f -- "$PROFILE_EXCLUDE.migrate-home-paths.tmp" "$PROFILE_EXCLUDE" \
    || die "cannot replace $PROFILE_EXCLUDE"
}

reload_units() {
  systemctl --user daemon-reload || die "systemctl --user daemon-reload failed"
  if [ "$GROUP" = publish ]; then
    systemctl --user restart charliebot-publish.service \
      || die "restart of charliebot-publish.service failed"
    systemctl --user is-active --quiet charliebot-publish.service \
      || die "charliebot-publish.service is not active after restart"
  fi
}

forward_run() {
  [ ! -e "$STATE" ] || die "refused: $STATE contains prior migration evidence; resolve it before forwarding"
  [ -e "$OLD" ] || [ -L "$OLD" ] || die "refused: $OLD does not exist"
  local target file before after temporary index
  for target in "${MOVED_NEW[@]}"; do
    [ ! -e "$target" ] && [ ! -L "$target" ] || die "refused: $target already exists"
  done
  for file in "${EDIT_FILES[@]}"; do
    [ -f "$file" ] || die "refused: required configuration or unit file is missing: $file"
  done
  validate_profile_repository
  in_flight_checks "${MOVED[@]}"
  mkdir -p "$STATE" || die "cannot create $STATE"
  tree_manifest "${MOVED[@]}" > "$STATE/manifest-before" || die "cannot measure $OLD"
  : > "$STATE/started" || die "cannot record the migration start"
  mkdir -p "$(dirname "$NEW")" || die "cannot create the parent of $NEW"
  if [ "$GROUP" = releases ]; then
    mkdir -p "$HOME/tools" || die "cannot create $HOME/tools"
  fi
  for index in "${!MOVED[@]}"; do
    [ -e "${MOVED[$index]}" ] || [ -L "${MOVED[$index]}" ] || continue
    mv -- "${MOVED[$index]}" "${MOVED_NEW[$index]}" \
      || die "cannot move ${MOVED[$index]} to ${MOVED_NEW[$index]}; evidence in $STATE"
  done
  if [ "$GROUP" = lock ]; then
    RELEASE_LOCK_FILE=$NEW
    RELEASE_LOCK_RECORD="$NEW.holder"
  fi
  [ ! -e "$OLD" ] && [ ! -L "$OLD" ] || die "$OLD remains after the move; evidence in $STATE"
  tree_manifest "${MOVED_NEW[@]}" > "$STATE/manifest-after" || die "cannot measure $NEW"
  cmp -s "$STATE/manifest-before" "$STATE/manifest-after" \
    || die "moved content count or bytes differ: $(cat "$STATE/manifest-before") vs $(cat "$STATE/manifest-after")"
  for index in "${!EDIT_FILES[@]}"; do
    file=${EDIT_FILES[$index]}
    local name=${OLD##*/}
    [ "$GROUP" = publish ] && [ "$file" = "$PROFILE_CONFIG" ] && name=charliebot-publish
    before=$(file_sha "$file") || die "cannot hash $file"
    local snapshot="$STATE/snapshot-$index"
    cp -p -- "$file" "$snapshot" || die "cannot snapshot $file"
    temporary=$(rewrite_paths_to_temp "$file" "$name" "$NEW") \
      || die "cannot rewrite $name in $file; evidence in $STATE"
    after=$(file_sha "$temporary") || die "cannot hash rewritten file $temporary"
    printf '%s\t%s\t%s\t%s\n' "$file" "$snapshot" "$before" "$after" >> "$STATE/edits.tsv" \
      || die "cannot record the rewrite of $file"
    mv -f -- "$temporary" "$file" || die "cannot install the rewritten file $file"
  done
  [ "${#EDIT_FILES[@]}" -eq 0 ] || reload_units
  add_exclude
  : > "$STATE/done" || die "cannot record completion in $STATE"
  echo "migrate-home-paths: $GROUP forward done: $OLD -> $NEW"
  echo "migrate-home-paths: $(cat "$STATE/manifest-after")"
}

rollback_run() {
  [ -d "$STATE" ] || die "refused: no migration state exists at $STATE"
  [ ! -e "$STATE/rolled-back" ] || die "refused: $GROUP was already rolled back"
  local index file snapshot before after current
  in_flight_checks "${MOVED_NEW[@]}"
  if [ -e "$STATE/edits.tsv" ]; then
    while IFS=$'\t' read -r file snapshot before after; do
      [ -n "$file" ] || continue
      [ -f "$file" ] && [ -f "$snapshot" ] || die "refused: $file or its snapshot is missing"
      current=$(file_sha "$file") || die "cannot hash $file"
      [ "$current" = "$before" ] || [ "$current" = "$after" ] \
        || die "refused: $file changed after the forward; snapshot: $snapshot"
    done < "$STATE/edits.tsv"
  fi
  if [ -e "$STATE/manifest-before" ]; then
    tree_manifest "${MOVED[@]}" "${MOVED_NEW[@]}" > "$STATE/manifest-rollback-before" \
      || die "cannot measure $NEW"
    for index in "${!MOVED_NEW[@]}"; do
      [ -e "${MOVED_NEW[$index]}" ] || [ -L "${MOVED_NEW[$index]}" ] || continue
      [ ! -e "${MOVED[$index]}" ] && [ ! -L "${MOVED[$index]}" ] \
        || die "refused: ${MOVED[$index]} already exists"
      mv -- "${MOVED_NEW[$index]}" "${MOVED[$index]}" \
        || die "cannot move ${MOVED_NEW[$index]} back to ${MOVED[$index]}; evidence in $STATE"
    done
    if [ "$GROUP" = lock ]; then
      RELEASE_LOCK_FILE=$OLD_LOCK
      RELEASE_LOCK_RECORD="$OLD_LOCK.holder"
    fi
    tree_manifest "${MOVED[@]}" "${MOVED_NEW[@]}" > "$STATE/manifest-rollback-after" \
      || die "cannot measure $OLD"
    cmp -s "$STATE/manifest-rollback-before" "$STATE/manifest-rollback-after" \
      || die "rollback content count or bytes differ; evidence in $STATE"
  fi
  if [ -e "$STATE/edits.tsv" ]; then
    while IFS=$'\t' read -r file snapshot before after; do
      [ -n "$file" ] || continue
      cp -p -- "$snapshot" "$file" || die "cannot restore $file from $snapshot"
    done < "$STATE/edits.tsv"
    reload_units
  fi
  remove_exclude
  : > "$STATE/rolled-back" || die "cannot record rollback in $STATE"
  echo "migrate-home-paths: $GROUP rollback done: $NEW -> $OLD"
}

if [ "$DIRECTION" = forward ]; then
  forward_run
else
  rollback_run
fi
