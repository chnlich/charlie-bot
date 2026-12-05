# The round's session TMPDIR, /tmp/improve-<direction>-tmp/, which holds each scope's TMPDIR. remote-runner.sh sources
# this file from the launch directory. empty_round_tmpdir is the one removal of the session TMPDIR's entries: the
# round's start calls it before the agent starts, which clears what a round killed by SIGKILL left, and the round's end
# calls it after the round's processes and serve units are gone. The file defines a function only. It relies on the
# runner's ROUND_TMPDIR and STDERR_PREFIX.

# empty_round_tmpdir: remove every entry of the round's session TMPDIR, files and directories, hidden ones included.
# Each entry that stays is printed with its path, and the removal goes on to the other entries. Returns 1 when an entry
# stayed, or when the session TMPDIR is not a plain directory: a symbolic link in its place stops the removal before it
# starts, so the removal never reaches the directory that the link names.
empty_round_tmpdir() {
  local entry status=0
  local -a entries=()
  if [[ ! -d $ROUND_TMPDIR || -L $ROUND_TMPDIR ]]; then
    printf '%s the round'"'"'s TMPDIR is not a plain directory: %s\n' "$STDERR_PREFIX" "$ROUND_TMPDIR" >&2
    return 1
  fi
  shopt -s dotglob nullglob
  entries=("$ROUND_TMPDIR"/*)
  shopt -u dotglob nullglob
  for entry in "${entries[@]}"; do
    rm -rf -- "$entry" || {
      printf '%s cannot remove an entry of the round TMPDIR: %s\n' "$STDERR_PREFIX" "$entry" >&2
      status=1
    }
  done
  return "$status"
}
