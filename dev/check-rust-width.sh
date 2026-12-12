#!/usr/bin/env bash
# The Rust width guard: the root rustfmt configuration sets the Rust line width, and a crate that has not migrated keeps
# a legacy override of the width. rustfmt uses the nearest configuration file and does not merge files, so each legacy
# override repeats every option of the root and differs only in max_width. The guard checks the tree: the root sets
# max_width = 100, and each other rustfmt configuration file equals the root with max_width = 120 in its place. With a
# base ref, it also fails a diff that adds an override: a new crate formats at the root's width, and a crate migrates by
# deleting its override. CI runs it in the rust-lint job, with the base ref on each pull request. Run it by hand from
# anywhere inside the checkout: `dev/check-rust-width.sh [<base-ref>]`. With --self-test, it also proves on synthetic
# repositories that the guard passes the diffs that keep the rule and fails the diffs that break it.
set -euo pipefail
shopt -s inherit_errexit

# The root configuration, and the width it sets and the width each legacy override sets.
ROOT_CONFIG=rust/rustfmt.toml
ROOT_WIDTH=100
LEGACY_WIDTH=120
# Every rustfmt configuration file in the checkout: rustfmt reads both names.
CONFIG_PATHSPECS=(':(glob)**/rustfmt.toml' ':(glob)**/.rustfmt.toml')
RULE='Rule: Rust width is 100; a crate with a legacy override is migrated by deleting it and formatting that crate.'

# Print one failure per configuration file of the checkout at <root> that breaks the tree rule: the root must set
# ROOT_WIDTH, and each other configuration file must equal the root with LEGACY_WIDTH in place of ROOT_WIDTH. Return 1
# after printing every failure, and 2 when git fails.
check_tree() {  # <root>
  local root=$1 status=0 files path
  if ! grep -qx "max_width = $ROOT_WIDTH" "$root/$ROOT_CONFIG"; then
    printf '%s does not set max_width = %s\n' "$ROOT_CONFIG" "$ROOT_WIDTH" >&2
    status=1
  fi
  files=$(git -C "$root" ls-files -- "${CONFIG_PATHSPECS[@]}") || return 2
  while IFS= read -r path; do
    [[ -n $path && $path != "$ROOT_CONFIG" ]] || continue
    expected=$(sed "s/^max_width = $ROOT_WIDTH\$/max_width = $LEGACY_WIDTH/" "$root/$ROOT_CONFIG")
    if ! cmp -s <(printf '%s\n' "$expected") "$root/$path"; then
      printf '%s differs from %s: a legacy override repeats every root option with max_width = %s\n' \
        "$path" "$ROOT_CONFIG" "$LEGACY_WIDTH" >&2
      status=1
    fi
  done <<< "$files"
  return "$status"
}

# Print one failure per configuration file that the diff from <base> to HEAD of the checkout at <root> adds, other than
# the root configuration, when <base> already sets ROOT_WIDTH. The diff that introduces the root width adds the legacy
# overrides of the crates that change at that width, so a base that does not set it adds no failure. Return 1 after
# printing every failure, and 2 when git fails.
check_added_overrides() {  # <root> <base>
  local root=$1 base=$2 status=0 change path diffs base_root=
  diffs=$(git -C "$root" diff --name-status --no-renames "$base...HEAD" -- "${CONFIG_PATHSPECS[@]}") || return 2
  if git -C "$root" cat-file -e "$base:$ROOT_CONFIG" 2>/dev/null; then
    base_root=$(git -C "$root" show "$base:$ROOT_CONFIG") || return 2
  fi
  if ! grep -qx "max_width = $ROOT_WIDTH" <<< "$base_root"; then
    return 0
  fi
  while IFS=$'\t' read -r change path; do
    [[ -n $path && $path != "$ROOT_CONFIG" ]] || continue
    if [[ $change == A ]]; then
      printf '%s: the diff adds a legacy override to a base that already sets max_width = %s; ' \
        "$path" "$ROOT_WIDTH" >&2
      printf 'a crate migrates by deleting its override\n' >&2
      status=1
    fi
  done <<< "$diffs"
  return "$status"
}

# Check the copy at <root>: the tree rule, and with a non-empty <base> the diff rule too. Return 1 for a broken rule,
# after printing the rule it enforces, and 2 when git fails, which a caller must not read as a clean tree.
check_root() {  # <root> <base>
  local root=$1 base=$2 tree=0 added=0
  check_tree "$root" || tree=$?
  if [[ -n $base ]]; then
    check_added_overrides "$root" "$base" || added=$?
  fi
  if (( tree == 2 || added == 2 )); then
    return 2
  fi
  if (( tree == 1 || added == 1 )); then
    printf '%s\n' "$RULE" >&2
    return 1
  fi
  return 0
}

# Print the text of a rustfmt configuration with the width <max_width>, as the root repeats the options.
rustfmt_config() {  # <max_width>
  printf 'edition = "2024"\ntab_spaces = 2\nmax_width = %s\nuse_small_heuristics = "Max"\n' "$1"
}

# Check the copy at <root> against <base> and compare its exit status, and the text it prints, with what the case
# expects.
expect() {  # <label> <root> <base, empty for the tree alone> <wanted status: 0 or 1> <needle, empty for none>
  local label=$1 root=$2 base=$3 wanted=$4 needle=$5 got=0 out
  out=$(check_root "$root" "$base" 2>&1) || got=$?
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
  local status=0 before base
  self_test_dir=$(mktemp -d)
  trap 'rm -rf "$self_test_dir"' EXIT
  git init -q "$self_test_dir"
  mkdir -p "$self_test_dir/rust/crates/app/one/src" "$self_test_dir/rust/crates/app/two/src"
  rustfmt_config 120 > "$self_test_dir/rust/rustfmt.toml"
  printf 'fn one() {}\n' > "$self_test_dir/rust/crates/app/one/src/lib.rs"
  printf 'fn two() {}\n' > "$self_test_dir/rust/crates/app/two/src/lib.rs"
  commit_all "$self_test_dir" before-rule
  before=$(git -C "$self_test_dir" rev-parse HEAD)
  rustfmt_config 100 > "$self_test_dir/rust/rustfmt.toml"
  rustfmt_config 120 > "$self_test_dir/rust/crates/app/one/rustfmt.toml"
  commit_all "$self_test_dir" base
  base=$(git -C "$self_test_dir" rev-parse HEAD)

  # The base passes the tree rule on its own, with no diff to check.
  expect 'the base tree keeps the rule' "$self_test_dir" '' 0 '' || status=1

  # A base ref that git cannot resolve fails the check with exit 2: it does not pass as an empty diff.
  expect 'an unknown base ref fails rather than passing' "$self_test_dir" 'no-such-ref' 2 '' || status=1

  # The diff that introduces the root width adds the legacy overrides of the crates that change at that width. Its base
  # sets 120 and has no override, so the diff passes.
  git -C "$self_test_dir" reset -q --hard "$before"
  rustfmt_config 100 > "$self_test_dir/rust/rustfmt.toml"
  rustfmt_config 120 > "$self_test_dir/rust/crates/app/one/rustfmt.toml"
  rustfmt_config 120 > "$self_test_dir/rust/crates/app/two/rustfmt.toml"
  commit_all "$self_test_dir" introduce-rule
  expect 'the diff that introduces the root width and its overrides passes' "$self_test_dir" "$before" 0 '' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # A new crate with no override formats at the root's width, so the rule holds.
  mkdir -p "$self_test_dir/rust/crates/app/three/src"
  printf 'fn three() {}\n' > "$self_test_dir/rust/crates/app/three/src/lib.rs"
  commit_all "$self_test_dir" new-crate
  expect 'a new crate at the root width passes' "$self_test_dir" "$base" 0 '' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # A diff that adds a legacy override fails at its path.
  rustfmt_config 120 > "$self_test_dir/rust/crates/app/two/rustfmt.toml"
  commit_all "$self_test_dir" add-override
  expect 'a diff that adds a legacy override fails at its path' "$self_test_dir" "$base" 1 \
    'rust/crates/app/two/rustfmt.toml: the diff adds a legacy override' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # An override whose options drift from the root fails the tree rule at its path, even when the diff does not add it.
  rustfmt_config 120 | sed 's/^tab_spaces = 2$/tab_spaces = 4/' > "$self_test_dir/rust/crates/app/one/rustfmt.toml"
  commit_all "$self_test_dir" drift
  expect 'an override whose tab_spaces drifts from the root fails at its path' "$self_test_dir" "$base" 1 \
    'rust/crates/app/one/rustfmt.toml differs from rust/rustfmt.toml' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # An override that raises the width above the legacy width fails at its path.
  rustfmt_config 130 > "$self_test_dir/rust/crates/app/one/rustfmt.toml"
  commit_all "$self_test_dir" raise-override
  expect 'an override that raises the width to 130 fails at its path' "$self_test_dir" "$base" 1 \
    'rust/crates/app/one/rustfmt.toml differs from rust/rustfmt.toml' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # The root that sets a width other than ROOT_WIDTH fails the tree rule.
  rustfmt_config 120 > "$self_test_dir/rust/rustfmt.toml"
  commit_all "$self_test_dir" raise-root
  expect 'a root that raises the width to 120 fails' "$self_test_dir" "$base" 1 \
    'rust/rustfmt.toml does not set max_width = 100' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # A migration deletes an override, and the crate then formats at the root's width: the diff passes.
  git -C "$self_test_dir" rm -q rust/crates/app/one/rustfmt.toml
  commit_all "$self_test_dir" migrate
  expect 'a diff that deletes an override passes' "$self_test_dir" "$base" 0 '' || status=1

  return "$status"
}

case "${1:-}" in
  --self-test) self_test ;;
  *)
    cd "$(git rev-parse --show-toplevel)"
    check_root "$PWD" "${1:-}"
    ;;
esac
