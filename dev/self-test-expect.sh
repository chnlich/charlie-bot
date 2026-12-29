# The case assertion of the guard scripts' self-tests. This file defines a function only. A guard sources it.

# Run the command and compare its exit status, and the text it prints, with what the case expects. With a rule text, an
# expected failure must also print it.
expect_outcome() {  # <label> <wanted status: 0 or 1> <needle, empty for none> <rule, empty for none> <command>...
  local label=$1 wanted=$2 needle=$3 rule=$4 got=0 out
  shift 4
  out=$("$@" 2>&1) || got=$?
  if [[ $got -ne $wanted ]] || { [[ -n $needle ]] && ! grep -qF -- "$needle" <<< "$out"; } ||
    { [[ $wanted -eq 1 && -n $rule ]] && ! grep -qF -- "$rule" <<< "$out"; }; then
    printf 'self-test FAILED: %s (exit %s, wanted %s, needle %s)\n%s\n' "$label" "$got" "$wanted" "$needle" "$out" >&2
    return 1
  fi
  printf 'self-test ok: %s\n' "$label"
}
