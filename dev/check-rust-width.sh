#!/usr/bin/env bash
# The Rust width guard: the root rustfmt configuration sets the Rust line width, and no other rustfmt configuration file
# overrides it. CI runs it in the rust-lint job. Run it by hand from anywhere inside the checkout:
# `dev/check-rust-width.sh`. With --self-test, it also proves on synthetic repositories that the guard passes a tree that
# keeps the rule and fails a tree that breaks it.
set -euo pipefail
shopt -s inherit_errexit

# The root configuration and the width it sets.
ROOT_CONFIG=rust/rustfmt.toml
ROOT_WIDTH=100
# Every rustfmt configuration file in the checkout: rustfmt reads both names.
CONFIG_PATHSPECS=(':(glob)**/rustfmt.toml' ':(glob)**/.rustfmt.toml')
RULE="Rule: Rust width is $ROOT_WIDTH, set in $ROOT_CONFIG, the only rustfmt configuration file."

# Check the checkout at <root>: the root configuration sets ROOT_WIDTH, and no other configuration file is tracked.
# Return 1 for a broken rule, after printing every failure and the rule, and 2 when git fails, which a caller must not
# read as a clean tree.
check_root() {  # <root>
  local root=$1 status=0 files path
  if ! grep -qx "max_width = $ROOT_WIDTH" "$root/$ROOT_CONFIG"; then
    printf '%s does not set max_width = %s\n' "$ROOT_CONFIG" "$ROOT_WIDTH" >&2
    status=1
  fi
  files=$(git -C "$root" ls-files -- "${CONFIG_PATHSPECS[@]}") || return 2
  while IFS= read -r path; do
    [[ -n $path && $path != "$ROOT_CONFIG" ]] || continue
    printf '%s: only %s may configure rustfmt\n' "$path" "$ROOT_CONFIG" >&2
    status=1
  done <<< "$files"
  if (( status != 0 )); then
    printf '%s\n' "$RULE" >&2
  fi
  return "$status"
}

# Print the text of a rustfmt configuration with the width <max_width>.
rustfmt_config() {  # <max_width>
  printf 'edition = "2024"\ntab_spaces = 2\nmax_width = %s\nuse_small_heuristics = "Max"\n' "$1"
}

# Check the copy at <root> and compare its exit status, and the text it prints, with what the case expects.
expect() {  # <label> <root> <wanted status: 0 or 1> <needle, empty for none>
  local label=$1 root=$2 wanted=$3 needle=$4 got=0 out
  out=$(check_root "$root" 2>&1) || got=$?
  if [[ $got -ne $wanted ]] || { [[ -n $needle ]] && ! grep -qF -- "$needle" <<< "$out"; } ||
    { [[ $wanted -eq 1 ]] && ! grep -qF -- "$RULE" <<< "$out"; }; then
    printf 'self-test FAILED: %s (exit %s, wanted %s, needle %s)\n%s\n' "$label" "$got" "$wanted" "$needle" "$out" >&2
    return 1
  fi
  printf 'self-test ok: %s\n' "$label"
  return 0
}

# Commit every change in the copy at <root> under a fixed identity.
commit_all() {  # <root> <message>
  git -C "$1" add -A
  git -C "$1" -c user.name=rust-width-check -c user.email=rust-width-check@example.invalid \
    -c commit.gpgSign=false commit -q -m "$2"
}

# Prove the guard on synthetic repositories. Each case starts from the base commit, so one case's edits never reach the
# next case. The copy lives in a global so the EXIT trap can still name it after the function returns.
self_test() {
  local status=0 base name
  self_test_dir=$(mktemp -d)
  trap 'rm -rf "$self_test_dir"' EXIT
  git init -q "$self_test_dir"
  mkdir -p "$self_test_dir/rust/crates/app/one/src"
  rustfmt_config 100 > "$self_test_dir/rust/rustfmt.toml"
  printf 'fn one() {}\n' > "$self_test_dir/rust/crates/app/one/src/lib.rs"
  commit_all "$self_test_dir" base
  base=$(git -C "$self_test_dir" rev-parse HEAD)

  expect 'the base tree keeps the rule' "$self_test_dir" 0 '' || status=1

  # A second configuration file fails at its path, under either name rustfmt reads.
  for name in rustfmt.toml .rustfmt.toml; do
    rustfmt_config 120 > "$self_test_dir/rust/crates/app/one/$name"
    commit_all "$self_test_dir" add-override
    expect "a crate $name fails at its path" "$self_test_dir" 1 \
      "rust/crates/app/one/$name: only rust/rustfmt.toml may configure rustfmt" || status=1
    git -C "$self_test_dir" reset -q --hard "$base"
  done

  # The root that sets a width other than ROOT_WIDTH fails.
  rustfmt_config 120 > "$self_test_dir/rust/rustfmt.toml"
  commit_all "$self_test_dir" raise-root
  expect 'a root that raises the width to 120 fails' "$self_test_dir" 1 \
    'rust/rustfmt.toml does not set max_width = 100' || status=1

  return "$status"
}

case "${1:-}" in
  --self-test) self_test ;;
  '')
    cd "$(git rev-parse --show-toplevel)"
    check_root "$PWD"
    ;;
  *)
    printf 'usage: dev/check-rust-width.sh [--self-test]\n' >&2
    exit 2
    ;;
esac
