//! A search that names no path searches the directory it runs in. Its verdict is the verdict of the same command
//! with `.`: a store directory, reached by a `cd` in the command or by the hook's cwd, refuses it, and a small
//! directory accepts it. A grep without a recursive flag, and an rg that standard input feeds, read no directory and
//! stay accepted.

use super::{ScanForm, scan_forms};

/// Each search with no path, and the same search with `.`. Both are judged from the hook's cwd, which these cases set
/// by the `cd` in the command or by the cwd of the test.
const REFUSED_IN_STORE: &[(&str, &str)] = &[
  (
    "cd {home}/.charliebot && grep -rl foo --include=*.json",
    "cd {home}/.charliebot && grep -rl foo --include=*.json .",
  ),
  ("cd {home}/.charliebot && rg -l foo", "cd {home}/.charliebot && rg -l foo ."),
  ("cd {home}/.charliebot && find -name foo", "cd {home}/.charliebot && find . -name foo"),
  (
    "cd {home}/.charliebot && grep -rl foo --include=*.json 2>/dev/null | head",
    "cd {home}/.charliebot && grep -rl foo --include=*.json 2>/dev/null . | head",
  ),
  (
    "cd {home}/.charliebot && rg -l foo 2>&1 >/dev/null",
    "cd {home}/.charliebot && rg -l foo 2>&1 >/dev/null .",
  ),
  (
    "cd {home}/.charliebot && find -name foo 2>/dev/null | head",
    "cd {home}/.charliebot && find . -name foo 2>/dev/null | head",
  ),
  (
    "cd {home}/.charliebot && grep -d recurse -l foo",
    "cd {home}/.charliebot && grep -d recurse -l foo .",
  ),
  (
    "cd {home}/.charliebot && grep --directories=recurse -l foo",
    "cd {home}/.charliebot && grep --directories=recurse -l foo .",
  ),
  (
    "cd {home}/.charliebot && grep -drecurse -l foo",
    "cd {home}/.charliebot && grep -drecurse -l foo .",
  ),
  (
    "cd {home}/.charliebot && grep --dereference-recursive -l foo",
    "cd {home}/.charliebot && grep --dereference-recursive -l foo .",
  ),
];

/// The same searches with the hook's cwd in the store, and no `cd`. The substitution rows are a search inside a
/// double-quoted `$(...)` or backtick pair, and a search inside a double-quoted substitution that holds a double-quoted
/// pattern.
const REFUSED_FROM_STORE_CWD: &[(&str, &str)] = &[
  ("grep -rl foo --include=*.json", "grep -rl foo --include=*.json ."),
  ("rg -l foo | head", "rg -l foo . | head"),
  ("find -name foo", "find . -name foo"),
  ("cat x || rg foo", "cat x || rg foo ."),
  (r#"echo "$(grep -r foo 2>/dev/null)""#, r#"echo "$(grep -r foo . 2>/dev/null)""#),
  (r#"echo "n: $(grep -rl foo | wc -l)""#, r#"echo "n: $(grep -rl foo . | wc -l)""#),
  ("echo \"`grep -rl foo`\"", "echo \"`grep -rl foo .`\""),
  ("echo `grep -rl foo`", "echo `grep -rl foo .`"),
  (r#"x="$(grep -rl foo)""#, r#"x="$(grep -rl foo .)""#),
  (r#"echo "$(find -name foo)""#, r#"echo "$(find . -name foo)""#),
  (r#"echo "$(find)""#, r#"echo "$(find .)""#),
  (r#"echo "$(grep -rl "foo")""#, r#"echo "$(grep -rl "foo" .)""#),
  (r#"echo "$(echo "$(grep -rl foo)")""#, r#"echo "$(echo "$(grep -rl foo .)")""#),
];

/// The same searches with the hook's cwd in a small directory, and no `cd`.
const ACCEPTED_FROM_SMALL_CWD: &[(&str, &str)] = &[
  ("grep -rl foo --include=*.rs", "grep -rl foo --include=*.rs ."),
  ("rg -l foo", "rg -l foo ."),
  ("find -name foo", "find . -name foo"),
  (
    "cd {home}/workspace/charlie-bot/rust && grep -rl foo --include=*.rs",
    "cd {home}/workspace/charlie-bot/rust && grep -rl foo --include=*.rs .",
  ),
  (
    "cd {home}/workspace/charlie-bot/rust && rg -l foo",
    "cd {home}/workspace/charlie-bot/rust && rg -l foo .",
  ),
  (r#"echo "$(grep -r foo 2>/dev/null)""#, r#"echo "$(grep -r foo . 2>/dev/null)""#),
  (r#"echo "n: $(grep -rl foo | wc -l)""#, r#"echo "n: $(grep -rl foo . | wc -l)""#),
  ("echo \"`grep -rl foo`\"", "echo \"`grep -rl foo .`\""),
  ("echo `grep -rl foo`", "echo `grep -rl foo .`"),
  (r#"x="$(grep -rl foo)""#, r#"x="$(grep -rl foo .)""#),
  (r#"echo "$(find -name foo)""#, r#"echo "$(find . -name foo)""#),
  (r#"echo "$(find)""#, r#"echo "$(find .)""#),
  (r#"echo "$(grep -rl "foo")""#, r#"echo "$(grep -rl "foo" .)""#),
  (r#"echo "$(echo "$(grep -rl foo)")""#, r#"echo "$(echo "$(grep -rl foo .)")""#),
];

/// Searches that read standard input or no recursive directory. Each stays accepted from the store.
const ACCEPTED_IN_STORE: &[&str] = &[
  "cat x | grep foo",
  "grep foo",
  "grep -l foo --include=*.json",
  "grep -d read -l foo",
  "cat x | rg foo",
  "cat x | (rg foo)",
  "(cat x) | rg foo",
  "rg foo < file.txt",
];

/// The fd search, which takes its path after its options. Its verdict in the store is the verdict of the same command
/// with `.`.
const FD_PAIRS: &[(&str, &str)] = &[
  ("cd {home}/.charliebot && fd foo", "cd {home}/.charliebot && fd foo ."),
  ("cd {home}/.charliebot && fd -e json -x cat", "cd {home}/.charliebot && fd -e json . -x cat"),
];

fn home() -> String {
  std::env::var("HOME").expect("the test cases name the home through HOME")
}

fn expand(template: &str) -> String {
  template.replace("{home}", &home())
}

/// The verdict of a command as the hook reads it from the given cwd.
fn verdict(command: &str) -> Vec<ScanForm> {
  scan_forms(&expand(command), &format!("{}/.charliebot", home())).unwrap()
}

fn verdict_from(command: &str, cwd: &str) -> Vec<ScanForm> {
  scan_forms(&expand(command), &expand(cwd)).unwrap()
}

#[test]
fn a_search_with_no_path_in_the_store_is_refused_as_with_a_dot() {
  for (bare, dotted) in REFUSED_IN_STORE {
    assert!(!verdict_from(bare, &home()).is_empty(), "{bare}");
    assert_eq!(verdict_from(bare, &home()), verdict_from(dotted, &home()), "{bare}");
  }
  for (bare, dotted) in REFUSED_FROM_STORE_CWD {
    assert!(!verdict(bare).is_empty(), "{bare}");
    assert_eq!(verdict(bare), verdict(dotted), "{bare}");
  }
}

#[test]
fn a_search_with_no_path_in_a_small_directory_is_accepted_as_with_a_dot() {
  for (bare, dotted) in ACCEPTED_FROM_SMALL_CWD {
    let small = format!("{}/workspace/charlie-bot/rust", home());
    assert!(verdict_from(bare, &small).is_empty(), "{bare}");
    assert_eq!(verdict_from(bare, &small), verdict_from(dotted, &small), "{bare}");
  }
}

#[test]
fn a_search_that_reads_stdin_or_no_recursive_directory_stays_accepted() {
  for command in ACCEPTED_IN_STORE {
    assert!(verdict(command).is_empty(), "{command}");
  }
}

#[test]
fn a_recursive_grep_that_names_the_store_is_refused_by_its_directories_flag() {
  assert!(!verdict("grep -d recurse -l foo {home}/.charliebot").is_empty());
  assert!(verdict("grep -d read -l foo {home}/.charliebot").is_empty());
}

#[test]
fn a_find_whose_global_option_precedes_the_store_root_walks_the_store() {
  for command in [
    "find -L {home}/.charliebot -name foo",
    "find -H {home}/.charliebot -name foo",
    "find -L . -name foo",
  ] {
    assert_eq!(verdict(command), vec![ScanForm::FindWalk], "{command}");
  }
}

#[test]
fn an_fd_with_no_path_has_the_verdict_of_the_same_command_with_a_dot() {
  for (bare, dotted) in FD_PAIRS {
    assert_eq!(verdict_from(bare, &home()), verdict_from(dotted, &home()), "{bare}");
  }
}
