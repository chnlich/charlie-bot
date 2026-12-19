# shellcheck shell=bash
# The PATH pairing of a serve trial's command. trial_command_path gives the command a bare mock-home that is the
# executable beside the server binary under test, while every other name, bare charliebot included, resolves as the
# caller's PATH defines it. The pair is a one-entry directory inside the trial tree that holds a mock-home symlink to
# that executable; the caller prepends only that directory to the command's PATH, so the trial's own calls keep their
# resolution. A server binary with no executable mock-home beside it pairs nothing: the command keeps the caller's
# PATH, and no dangling link shadows it. This file defines functions only.

# trial_command_path TREE BINARY: print the directory to prepend to the serve command's PATH, or nothing when no
# executable mock-home sits beside BINARY. BINARY may be a relative path; the link names the absolute mock-home.
# Return 1 when the binary's directory or the pair directory cannot be made.
trial_command_path() {
  local tree=$1 binary=$2 binary_dir mock_home pair_dir
  binary_dir=$(cd -- "$(dirname -- "$binary")" && pwd -P) || return 1
  mock_home=$binary_dir/mock-home
  [[ -f $mock_home && -x $mock_home ]] || return 0
  pair_dir=$tree/command-path
  mkdir -m 700 -- "$pair_dir" || return 1
  ln -s -- "$mock_home" "$pair_dir/mock-home" || return 1
  printf '%s\n' "$pair_dir"
}
