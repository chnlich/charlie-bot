#!/usr/bin/env bash
# Move one CharlieBot host path to its owned home or restore it.
#
#   scripts/migrate-home-paths.sh <releases|logs|lock|publish|remote-runs> <forward|rollback> --confirm
#
# Each call moves exactly one component. It takes the shared host release lock, refuses active release, switch or land
# work and pending watches that name the path, and records counts and file snapshots under
# $CHARLIEBOT_HOME/run/migrate-home-paths/<component>. Every rewrite is computed before the first move, so a refused
# rewrite moves nothing. After each move the old path is a link to the new one, so a live process that still uses the
# old path keeps working.
#
# A home with config.star: the script edits no configuration, because a Starlark file can build a path from parts and no
# text rewrite of it is safe. While the group's section of the evaluated file (`charliebot release-helper
# config-render`) still names the path that is about to move, it stops before any change and names the section and the
# new path to write by hand; publish also needs its section to name the new path. A rollback asks for the old path the
# same way. The unit file is rewritten on both kinds of home.
#
# When the new home is already a directory, its old entries move one by one into it and the old
# directory becomes a link to it. A failed step stops in place; it never retries or deletes its evidence. Production
# moves require --confirm on every call.
set -uo pipefail
umask 077

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="${CHARLIEBOT_REPO_ROOT:-$(cd "$SCRIPT_DIR/.." && pwd)}"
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

# EDIT_FILES[i] has its paths rewritten in the section EDIT_SECTIONS[i] of the file; an empty section rewrites the whole
# file. EDIT_OPTIONAL[i] is 1 when the file may legitimately lack the path: a missing file is skipped, and a file that
# names no path is left untouched, with no snapshot and no edits.tsv row. A required edit (0) refuses in both cases.
# The releases and logs paths sit in config.yaml's disk_sweep section. The publish unit is a whole file.
case "$GROUP" in
  releases)
    OLD=$OLD_RELEASES NEW=$CHARLIEBOT_RELEASES_HOME EXCLUDE=
    EDIT_FILES=("$PROFILE_CONFIG") EDIT_SECTIONS=(disk_sweep) EDIT_OPTIONAL=(1) ;;
  logs)
    OLD=$OLD_LOGS NEW=$CHARLIEBOT_RELEASE_LOG_HOME EXCLUDE=logs/release/
    EDIT_FILES=("$PROFILE_CONFIG") EDIT_SECTIONS=(disk_sweep) EDIT_OPTIONAL=(1) ;;
  lock)
    OLD=$OLD_LOCK NEW=$CHARLIEBOT_RELEASE_LOCK_HOME EXCLUDE=run/
    EDIT_FILES=() EDIT_SECTIONS=() EDIT_OPTIONAL=() ;;
  publish)
    OLD=$OLD_PUBLISH NEW=$CHARLIEBOT_PUBLISH_HOME EXCLUDE=publish/
    EDIT_FILES=("$PROFILE_CONFIG" "$USER_UNITS/charliebot-publish.service") EDIT_SECTIONS=(publish "")
    EDIT_OPTIONAL=(0 0) ;;
  remote-runs)
    OLD=$OLD_REMOTE_RUNS NEW=$CHARLIEBOT_REMOTE_RUNS_HOME EXCLUDE=remote-runs/
    EDIT_FILES=() EDIT_SECTIONS=() EDIT_OPTIONAL=() ;;
  *) usage ;;
esac

STAR_CONFIG=
STAR_SECTION=
STAR_REQUIRED=0
if [ "${#EDIT_FILES[@]}" -gt 0 ] && [[ $(home_config_file "$CHARLIEBOT_PROFILE_HOME") == *.star ]]; then
  STAR_CONFIG="$CHARLIEBOT_PROFILE_HOME/config.star"
  STAR_SECTION=${EDIT_SECTIONS[0]}
  STAR_REQUIRED=$((1 - EDIT_OPTIONAL[0]))
  EDIT_FILES=("${EDIT_FILES[@]:1}")
  EDIT_SECTIONS=("${EDIT_SECTIONS[@]:1}")
  EDIT_OPTIONAL=("${EDIT_OPTIONAL[@]:1}")
fi

# names_path TEXT PATH: TEXT names PATH or something under it, written absolute or from the home directory.
names_path() {
  local text=$1 path=$2 form pattern forms=("$2")
  if [[ $path == "$HOME"/* ]]; then
    form=${path#"$HOME"/}
    forms+=("~/$form" "\$HOME/$form" "\${HOME}/$form")
  fi
  for form in "${forms[@]}"; do
    pattern=$(printf '%s' "$form" | sed 's/[][\.*^$()+?{}|]/\\&/g')
    grep -qE -- "$pattern(\$|[/[:space:]\"'?#}])" <<< "$text" && return 0
  done
  return 1
}

# check_star_config FROM TO: on a config.star home, refuse while the group's section still names FROM, and, for a
# required section, while it does not name TO.
check_star_config() {
  local from=$1 to=$2 rendered section
  [ -n "$STAR_CONFIG" ] || return 0
  rendered=$(charliebot release-helper config-render "$STAR_CONFIG") \
    || die "refused: cannot evaluate $STAR_CONFIG"
  section=$(awk -v head="$STAR_SECTION:" '/^[^ #-]/ { inside = index($0, head) == 1 } inside' <<< "$rendered")
  ! names_path "$section" "$from" \
    || die "refused: the $STAR_SECTION section of $STAR_CONFIG names $from and this script does not edit config.star; change it to $to by hand, then run again"
  [ "$STAR_REQUIRED" -eq 0 ] || names_path "$section" "$to" \
    || die "refused: the $STAR_SECTION section of $STAR_CONFIG does not name $to; write it there by hand, then run again"
}

# A profile home without a .git entry has no exclude file to write, so its moves run without the exclusion.
exclude_applies() {
  [ -n "$EXCLUDE" ] && [ -e "$CHARLIEBOT_PROFILE_HOME/.git" ]
}

STATE="$STATE_ROOT/$GROUP"
if [ "$GROUP" = lock ]; then
  BASE_MOVED=("$OLD" "$OLD.holder")
  BASE_MOVED_NEW=("$NEW" "$NEW.holder")
else
  BASE_MOVED=("$OLD")
  BASE_MOVED_NEW=("$NEW")
fi

# Sets MOVED and MOVED_NEW: one pair per entry of a merged directory, else the group's base pairs.
set_pairs() {
  local name
  MOVED=()
  MOVED_NEW=()
  if [ "$MERGED" -eq 1 ]; then
    for name in "${MERGED_NAMES[@]}"; do
      MOVED+=("$OLD/$name")
      MOVED_NEW+=("$NEW/$name")
    done
  else
    MOVED=("${BASE_MOVED[@]}")
    MOVED_NEW=("${BASE_MOVED_NEW[@]}")
  fi
}

# The real lock file is the one this run takes: the old path until its move, then the profile path. A link at the old
# path names that same lock. Taking through the link would write the holder record through it, and the exit trap
# would then remove the link itself, so the real file is named instead. Two real locks, one at each path, refuse.
if [ -e "$OLD_LOCK" ] && [ ! -L "$OLD_LOCK" ] \
  && [ -e "$CHARLIEBOT_RELEASE_LOCK_HOME" ] && [ ! -L "$CHARLIEBOT_RELEASE_LOCK_HOME" ]; then
  die "refused: both $OLD_LOCK and $CHARLIEBOT_RELEASE_LOCK_HOME exist"
fi
if [ -e "$CHARLIEBOT_RELEASE_LOCK_HOME" ] && [ ! -L "$CHARLIEBOT_RELEASE_LOCK_HOME" ]; then
  export CHARLIEBOT_RELEASE_LOCK="$CHARLIEBOT_RELEASE_LOCK_HOME"
elif [ -e "$OLD_LOCK" ] && [ ! -L "$OLD_LOCK" ]; then
  export CHARLIEBOT_RELEASE_LOCK="$OLD_LOCK"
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
  # The script or subcommand may sit behind a wrapper (timeout, systemd-run, bash -c), so each word is matched by
  # basename: wait_release.sh is not release.sh.
  while read -r pid command args; do
    read -r -a words <<< "$args"
    for ((i = 0; i < ${#words[@]}; i++)); do
      case "${words[i]##*/}" in
        release.sh | switch-server.sh)
          die "refused: an in-flight release, switch or land process exists (pid $pid: $command $args)" ;;
        charliebot)
          if [ "${words[i + 1]:-}" = land ]; then
            die "refused: an in-flight release, switch or land process exists (pid $pid: $command $args)"
          fi ;;
      esac
    done
  done <<< "$listing"
  trigger=$(node - "$SESSIONS_DIR" "$HOME" "$CHARLIEBOT_PROFILE_HOME" "$@" <<'JS'
const fs = require('node:fs');
const path = require('node:path');

const [sessionsDir, home, profile, ...matchPaths] = process.argv.slice(2);

// str.isspace() and the re \s escape share one set: the Unicode whitespace characters.
const SPACE_SRC = String.raw`\t\n\v\f\r \x1c-\x1f\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000`;
const BOUNDARY = String.raw`(?=$|[/` + SPACE_SRC + String.raw`"'?#}])`;

// os.path.normpath: resolve '.' and '..' textually and drop trailing separators.
function normpath(p) {
  if (p === '') return '.';
  const absolute = p.startsWith('/');
  const doubled = p.startsWith('//') && !p.startsWith('///');
  const parts = [];
  for (const part of p.split('/')) {
    if (part === '' || part === '.') continue;
    if (part === '..') {
      if (parts.length > 0 && parts[parts.length - 1] !== '..') parts.pop();
      else if (!absolute) parts.push(part);
    } else {
      parts.push(part);
    }
  }
  const joined = parts.join('/');
  if (absolute) return (doubled ? '//' : '/') + joined;
  return joined === '' ? '.' : joined;
}

function escapeRe(s) {
  return s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

// Code-point order, as sorted() applies to strings.
function byCodePoint(a, b) {
  const ca = Array.from(a);
  const cb = Array.from(b);
  const n = Math.min(ca.length, cb.length);
  for (let i = 0; i < n; i += 1) {
    const d = ca[i].codePointAt(0) - cb[i].codePointAt(0);
    if (d !== 0) return d;
  }
  return ca.length - cb.length;
}

const needles = new Set();
for (const matchPath of matchPaths) {
  const p = normpath(matchPath);
  needles.add(p);
  for (const [root, charlie, forms] of [
    [home, false, ['$HOME/', '${HOME}/', '~/']],
    [profile, true, ['$CHARLIEBOT_HOME/', '${CHARLIEBOT_HOME}/']],
  ]) {
    const prefix = root.replace(/\/+$/, '') + '/';
    if (p.startsWith(prefix)) {
      const tail = p.slice(prefix.length);
      for (const form of forms) needles.add(form + tail);
      if (charlie && profile === path.posix.join(home, '.charliebot')) {
        needles.add('~/.charliebot/' + tail);
      }
    }
  }
}

const patterns = Array.from(needles)
  .sort(byCodePoint)
  .map((needle) => ({
    needle,
    re: new RegExp('(?<![A-Za-z0-9._-])' + escapeRe(needle) + BOUNDARY),
  }));

function matchingNeedle(value) {
  if (typeof value === 'string') {
    for (const { needle, re } of patterns) {
      if (re.test(value)) return needle;
    }
  }
  return null;
}

function containsTarget(value) {
  const hit = matchingNeedle(value);
  if (hit !== null) return hit;
  if (value !== null && typeof value === 'object') {
    const items = Array.isArray(value) ? value : Object.values(value);
    for (const item of items) {
      const found = containsTarget(item);
      if (found !== null) return found;
    }
  }
  return null;
}

// A remote watch target (kind remote_pid, or a non-empty host) names a path on another machine, so its path is
// not compared with this machine's paths. Only the entries of watch_targets are skipped; nested fields are not.
function isRemoteWatchTarget(target) {
  if (target === null || typeof target !== 'object' || Array.isArray(target)) return false;
  return target.kind === 'remote_pid'
    || (typeof target.host === 'string' && target.host.trim().length > 0);
}

function localWatchTargets(targets) {
  if (!Array.isArray(targets)) return targets;
  return targets.filter((target) => !isRemoteWatchTarget(target));
}

// ignoreBOM keeps a leading byte-order mark in the text, as Python's utf-8 codec does.
const utf8 = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true });

// Text-mode read: UTF-8 with universal newlines, so \r\n and \r become \n.
function readUtf8(file) {
  return utf8.decode(fs.readFileSync(file)).replace(/\r\n?/g, '\n');
}

// Python's json module reads NaN, Infinity and -Infinity as numbers, and JSON.parse refuses them. Outside a
// string each becomes null: neither a number nor null is a string, so neither names a path. The text is walked
// rather than matched with a regular expression, which overflows V8's backtrack stack on a long string.
const PYTHON_CONSTANTS = ['-Infinity', 'Infinity', 'NaN'];
function parseTrigger(text) {
  let json = '';
  let copied = 0;
  let i = 0;
  while (i < text.length) {
    if (text[i] === '"') {
      i += 1;
      while (i < text.length && text[i] !== '"') i += text[i] === '\\' ? 2 : 1;
      i += 1;
    } else {
      const constant = PYTHON_CONSTANTS.find((name) => text.startsWith(name, i));
      if (constant === undefined) {
        i += 1;
      } else {
        json += text.slice(copied, i) + 'null';
        i += constant.length;
        copied = i;
      }
    }
  }
  return JSON.parse(json + text.slice(copied));
}

function isDirectory(p) {
  try {
    return fs.statSync(p).isDirectory();
  } catch {
    return false;
  }
}

if (isDirectory(sessionsDir)) {
  const sessionDirs = fs
    .readdirSync(sessionsDir, { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .sort((a, b) => byCodePoint(a.name, b.name));
  for (const session of sessionDirs) {
    const triggerDir = path.posix.join(sessionsDir, session.name, 'triggers');
    if (!isDirectory(triggerDir)) continue;
    const triggerFiles = fs
      .readdirSync(triggerDir, { withFileTypes: true })
      .filter((entry) => entry.name.endsWith('.json') && entry.isFile())
      .sort((a, b) => byCodePoint(a.name, b.name));
    for (const entry of triggerFiles) {
      const filePath = path.posix.join(triggerDir, entry.name);
      const record = parseTrigger(readUtf8(filePath));
      if (record === null || typeof record !== 'object' || Array.isArray(record)) {
        throw new Error(`trigger record is not a JSON object: ${filePath}`);
      }
      const hit = containsTarget(localWatchTargets(record.watch_targets ?? []));
      if (record.status === 'pending' && hit !== null) {
        fs.writeSync(1, `${hit}\t${filePath}\n`);
        process.exit(0);
      }
    }
  }
}
JS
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

# Prints the temporary file holding the rewritten text. With a zero-match optional edit it prints nothing and exits 0.
rewrite_paths_to_temp() {
  local file=$1 name=$2 new_path=$3 section=$4 optional=$5
  node - "$file" "$name" "$new_path" "$HOME" "$section" "$optional" <<'JS'
const fs = require('node:fs');

const [file, name, newPath, home, section, optional] = process.argv.slice(2);

// str.isspace() and the re \s escape share one set: the Unicode whitespace characters.
const SPACE_SRC = String.raw`\t\n\v\f\r \x1c-\x1f\x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000`;
const SPACE_START = new RegExp(`^[${SPACE_SRC}]`);
const BOUNDARY = String.raw`(?=$|[/` + SPACE_SRC + String.raw`"'?#}])`;

// ignoreBOM keeps a leading byte-order mark in the text, as Python's utf-8 codec does.
const original = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true })
  .decode(fs.readFileSync(file))
  .replace(/\r\n?/g, '\n');

// str.splitlines(keepends=True): \n, \r, \r\n, \v, \f, \x1c-\x1e, \x85, \u2028 and \u2029 end a line.
function splitLines(text) {
  const lines = [];
  let last = 0;
  for (const match of text.matchAll(/\r\n|[\n\r\x0b\x0c\x1c-\x1e\x85\u2028\u2029]/g)) {
    lines.push(text.slice(last, match.index) + match[0]);
    last = match.index + match[0].length;
  }
  if (last < text.length) lines.push(text.slice(last));
  return lines;
}

function escapeRe(s) {
  return s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

const forms = ['$$HOME/' + name, '${HOME}/' + name, '$HOME/' + name, '~/' + name, home + '/' + name];
const pattern = new RegExp('(?:' + forms.map(escapeRe).join('|') + ')' + BOUNDARY, 'g');

let count = 0;
const replace = (text) =>
  text.replace(pattern, () => {
    count += 1;
    return newPath;
  });

let updated;
if (section === '') {
  updated = replace(original);
} else {
  let inSection = false;
  const rewritten = [];
  for (const line of splitLines(original)) {
    let out = line;
    if (line.length > 0 && !SPACE_START.test(line) && !line.startsWith('#')) {
      inSection = line.split(':', 1)[0] === section;
    }
    if (inSection) out = replace(out);
    rewritten.push(out);
  }
  updated = rewritten.join('');
}

if (count === 0) {
  if (optional === '1') process.exit(0);
  fs.writeSync(2, `migrate-home-paths: ${file} contains no ${name} path\n`);
  process.exit(1);
}

const temporary = file + '.migrate-home-paths.tmp';
const fd = fs.openSync(
  temporary,
  fs.constants.O_WRONLY | fs.constants.O_CREAT | fs.constants.O_EXCL,
  0o600
);
try {
  fs.writeFileSync(fd, updated, 'utf8');
  fs.fsyncSync(fd);
} finally {
  fs.closeSync(fd);
}
fs.chmodSync(temporary, fs.statSync(file).mode & 0o7777);
fs.writeSync(1, temporary + '\n');
JS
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
  exclude_applies || return 0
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

# Only the publish unit is reloaded: its unit file and its config are installed and restarted together. Each systemctl
# call goes through systemd-user.sh, which sets the user bus from XDG_RUNTIME_DIR.
reload_publish() {
  "$SCRIPT_DIR/systemd-user.sh" systemctl daemon-reload || die "systemctl --user daemon-reload failed"
  "$SCRIPT_DIR/systemd-user.sh" systemctl restart charliebot-publish.service \
    || die "restart of charliebot-publish.service failed"
  "$SCRIPT_DIR/systemd-user.sh" systemctl is-active --quiet charliebot-publish.service \
    || die "charliebot-publish.service is not active after restart"
}

forward_run() {
  [ ! -e "$STATE" ] || die "refused: $STATE contains prior migration evidence; resolve it before forwarding"
  [ -e "$OLD" ] || [ -L "$OLD" ] || die "refused: $OLD does not exist"
  local target file before after temporary index name snapshot
  MERGED=0
  MERGED_NAMES=()
  if [ "$GROUP" != lock ] && [ -d "$NEW" ] && [ ! -L "$NEW" ]; then
    [ -d "$OLD" ] && [ ! -L "$OLD" ] || die "refused: $NEW exists and $OLD is not a real directory"
    MERGED=1
    while IFS= read -r -d '' name; do
      MERGED_NAMES+=("$name")
    done < <(find "$OLD" -mindepth 1 -maxdepth 1 -printf '%f\0')
  fi
  set_pairs
  for target in "${MOVED_NEW[@]}"; do
    [ ! -e "$target" ] && [ ! -L "$target" ] || die "refused: $target already exists"
  done
  for index in "${!EDIT_FILES[@]}"; do
    file=${EDIT_FILES[$index]}
    [ "${EDIT_OPTIONAL[$index]}" -eq 1 ] || [ -f "$file" ] \
      || die "refused: required configuration or unit file is missing: $file"
  done
  if exclude_applies; then
    validate_profile_repository
  fi
  check_star_config "$OLD" "$NEW"
  in_flight_checks "${BASE_MOVED[@]}"
  mkdir -p "$STATE" || die "cannot create $STATE"
  if [ "$MERGED" -eq 1 ]; then
    : > "$STATE/merged-names" || die "cannot record the merged entries in $STATE"
    for name in "${MERGED_NAMES[@]}"; do
      printf '%s\n' "$name" >> "$STATE/merged-names" || die "cannot record the merged entries in $STATE"
    done
  fi
  tree_manifest "${MOVED[@]}" > "$STATE/manifest-before" || die "cannot measure $OLD"
  : > "$STATE/started" || die "cannot record the migration start"
  mkdir -p "$(dirname "$NEW")" || die "cannot create the parent of $NEW"
  # Every rewrite is computed before the first move, so a refused rewrite leaves every old path as it was.
  TEMPORARIES=()
  TEMPORARY_TARGETS=()
  for index in "${!EDIT_FILES[@]}"; do
    file=${EDIT_FILES[$index]}
    if [ "${EDIT_OPTIONAL[$index]}" -eq 1 ] && [ ! -f "$file" ]; then
      continue
    fi
    temporary=$(rewrite_paths_to_temp "$file" "${OLD##*/}" "$NEW" "${EDIT_SECTIONS[$index]}" "${EDIT_OPTIONAL[$index]}") \
      || die "cannot rewrite ${OLD##*/} in $file; no path moved, evidence in $STATE"
    # An optional file that names no path needs no rewrite, so it gets no snapshot and no edits.tsv row.
    [ -n "$temporary" ] || continue
    before=$(file_sha "$file") || die "cannot hash $file"
    snapshot="$STATE/snapshot-$index"
    cp -p -- "$file" "$snapshot" || die "cannot snapshot $file"
    after=$(file_sha "$temporary") || die "cannot hash rewritten file $temporary"
    printf '%s\t%s\t%s\t%s\n' "$file" "$snapshot" "$before" "$after" >> "$STATE/edits.tsv" \
      || die "cannot record the rewrite of $file"
    TEMPORARIES+=("$temporary")
    TEMPORARY_TARGETS+=("$file")
  done
  # Each old path becomes a link as soon as its entry has moved, so a stop here leaves every old path usable.
  for index in "${!MOVED[@]}"; do
    if [ -e "${MOVED[$index]}" ] || [ -L "${MOVED[$index]}" ]; then
      mv -- "${MOVED[$index]}" "${MOVED_NEW[$index]}" \
        || die "cannot move ${MOVED[$index]} to ${MOVED_NEW[$index]}; evidence in $STATE"
    fi
    ln -sT -- "${MOVED_NEW[$index]}" "${MOVED[$index]}" \
      || die "cannot link ${MOVED[$index]} to ${MOVED_NEW[$index]}; evidence in $STATE"
  done
  if [ "$MERGED" -eq 1 ]; then
    for name in "${MERGED_NAMES[@]}"; do
      rm -- "$OLD/$name" || die "cannot remove the link $OLD/$name; evidence in $STATE"
    done
    rmdir -- "$OLD" || die "cannot remove $OLD after its entries moved; evidence in $STATE"
    ln -sT -- "$NEW" "$OLD" || die "cannot link $OLD to $NEW; evidence in $STATE"
  fi
  if [ "$GROUP" = lock ]; then
    RELEASE_LOCK_FILE=$NEW
    RELEASE_LOCK_RECORD="$NEW.holder"
  fi
  tree_manifest "${MOVED_NEW[@]}" > "$STATE/manifest-after" || die "cannot measure $NEW"
  cmp -s "$STATE/manifest-before" "$STATE/manifest-after" \
    || die "moved content count or bytes differ: $(cat "$STATE/manifest-before") vs $(cat "$STATE/manifest-after")"
  for index in "${!TEMPORARIES[@]}"; do
    mv -f -- "${TEMPORARIES[$index]}" "${TEMPORARY_TARGETS[$index]}" \
      || die "cannot install the rewritten file ${TEMPORARY_TARGETS[$index]}; evidence in $STATE"
  done
  if [ "$GROUP" = publish ]; then
    reload_publish
  fi
  add_exclude
  : > "$STATE/done" || die "cannot record completion in $STATE"
  echo "migrate-home-paths: $GROUP forward done: $OLD -> $NEW"
  echo "migrate-home-paths: $(cat "$STATE/manifest-after")"
}

# The paths that hold each pair's content before a rollback: the new path when it exists, else the old path when it is
# real. A link at the old path is the forward's link, not content, so it is not counted.
rollback_held_paths() {
  local index
  HELD=()
  for index in "${!MOVED[@]}"; do
    if [ -e "${MOVED_NEW[$index]}" ] || [ -L "${MOVED_NEW[$index]}" ]; then
      HELD+=("${MOVED_NEW[$index]}")
    elif [ -e "${MOVED[$index]}" ] && [ ! -L "${MOVED[$index]}" ]; then
      HELD+=("${MOVED[$index]}")
    fi
  done
}

rollback_run() {
  [ -d "$STATE" ] || die "refused: no migration state exists at $STATE"
  [ ! -e "$STATE/rolled-back" ] || die "refused: $GROUP was already rolled back"
  local index file snapshot before after current src dst name
  MERGED=0
  MERGED_NAMES=()
  if [ -e "$STATE/merged-names" ]; then
    MERGED=1
    while IFS= read -r name; do
      MERGED_NAMES+=("$name")
    done < "$STATE/merged-names"
  fi
  set_pairs
  check_star_config "$NEW" "$OLD"
  in_flight_checks "${BASE_MOVED_NEW[@]}"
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
    rollback_held_paths
    tree_manifest "${HELD[@]}" > "$STATE/manifest-rollback-before" || die "cannot measure $NEW"
    # A merged old path is a link to the new directory; it becomes a real directory before its entries return.
    if [ "$MERGED" -eq 1 ] && [ -L "$OLD" ]; then
      [ "$(readlink -- "$OLD")" = "$NEW" ] || die "refused: $OLD is a link, not to $NEW"
      rm -- "$OLD" && mkdir -- "$OLD" || die "cannot recreate $OLD as a directory; evidence in $STATE"
    fi
    for index in "${!MOVED[@]}"; do
      src=${MOVED_NEW[$index]} dst=${MOVED[$index]}
      if [ -L "$dst" ]; then
        [ "$(readlink -- "$dst")" = "$src" ] || die "refused: $dst is a link, not to $src"
        rm -- "$dst" || die "cannot remove the link $dst; evidence in $STATE"
      fi
      if [ -e "$src" ] || [ -L "$src" ]; then
        [ ! -e "$dst" ] && [ ! -L "$dst" ] || die "refused: $dst already exists"
        mv -- "$src" "$dst" || die "cannot move $src back to $dst; evidence in $STATE"
        ln -sT -- "$dst" "$src" || die "cannot link $src to $dst; evidence in $STATE"
      fi
    done
    if [ "$GROUP" = lock ]; then
      RELEASE_LOCK_FILE=$OLD_LOCK
      RELEASE_LOCK_RECORD="$OLD_LOCK.holder"
    fi
    tree_manifest "${MOVED[@]}" > "$STATE/manifest-rollback-after" || die "cannot measure $OLD"
    cmp -s "$STATE/manifest-rollback-before" "$STATE/manifest-rollback-after" \
      || die "rollback content count or bytes differ; evidence in $STATE"
  fi
  if [ -e "$STATE/edits.tsv" ]; then
    while IFS=$'\t' read -r file snapshot before after; do
      [ -n "$file" ] || continue
      cp -p -- "$snapshot" "$file" || die "cannot restore $file from $snapshot"
    done < "$STATE/edits.tsv"
    if [ "$GROUP" = publish ]; then
      reload_publish
    fi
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
