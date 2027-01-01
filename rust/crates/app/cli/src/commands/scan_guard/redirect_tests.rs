//! A redirection or a pipe in a search command does not change the search's verdict. Each case that carries one is
//! held against the same search without it, so a redirection before the path, after it, or glued to a file-name
//! filter reads the same as the bare form.

use super::{ScanForm, scan_forms};

/// The redirections a command writes beside its path. `{R}` in a template takes each of them in turn.
const REDIRECTIONS: &[&str] = &[
  "2>/dev/null",
  "2>&1",
  "> out.txt",
  ">out.txt",
  "&> out.txt",
  "&>/dev/null",
  ">> out.txt",
  "< /dev/null",
];

/// Searches the guard refuses without a redirection. `{R}` takes each redirection, and `{home}` the test's home.
const REFUSED: &[&str] = &[
  "grep -rl X --include=*.json {home}/.charliebot {R}",
  "grep -rl X {R} --include=*.json {home}/.charliebot",
  "grep -rl X --include=*.json {R} {home}/.charliebot",
  "grep -rl X {home}/.charliebot {R}",
  "grep -rl '<div>' {home}/.charliebot {R}",
  "rg -l '=>' {R} {home}/.charliebot",
  "grep -rl \\<div\\> {home}/.charliebot {R}",
  "rg -l X {home}/.charliebot/sessions -g '*.jsonl' {R}",
  "rg -l X {R} -g '*.jsonl' {home}/.charliebot/sessions",
  "find / {R} -name X",
  "find {R} / -name X",
  "fd X {home} {R}",
  "find {home}/.charliebot {R} -newermt @1 -name X",
  "find {R} {home}/.charliebot -newermt @1 -name X",
  "cat {home}/.charliebot/sessions/*/data/runs/*/events.jsonl {R}",
  "{R} cat {home}/.charliebot/sessions/*/data/runs/*/events.jsonl",
];

/// Searches the guard accepts without a redirection, and still accepts with one.
const ACCEPTED: &[&str] = &[
  "rg -l X {home}/.charliebot/sessions -g 'chat_events*.jsonl' {R}",
  "rg -l X {R} -g 'chat_events*.jsonl' {home}/.charliebot/sessions",
  "grep -l X {R} {home}/.charliebot/sessions/*/metadata.json",
  "grep -l '=>' {R} {home}/.charliebot/sessions/*/metadata.json",
  "find / {R} -maxdepth 4 -name X",
  "rg {R} --max-depth 3 -l X {home}",
  "find {home}/.charliebot/sessions {R} -maxdepth 2 -name X",
  "cat {home}/.charliebot/sessions/*/data/runs/*/metadata.json {R}",
  "grep -rl X {R} {home}/workspace/charlie-bot/rust",
];

/// Searches the guard refuses as written: a redirection glued to a path or a filter, a pipe with no space, and a
/// file-name filter on each side of the store path.
const REFUSED_AS_WRITTEN: &[&str] = &[
  "grep -rl X --include=*.json {home}/.charliebot>/dev/null",
  "grep -rl X --include=*.json>/dev/null {home}/.charliebot",
  "grep -rl X --include=*.json {home}/.charliebot&>/dev/null",
  "grep -rl X {home}/.charliebot|head",
  "rg -l X -g '*.jsonl' {home}/.charliebot;echo done",
  "grep -rl X --include=*.toml {home}/.charliebot --include=*.json",
];

/// Searches the guard accepts as written.
const ACCEPTED_AS_WRITTEN: &[&str] = &[
  "rg -l X {home}/.charliebot/sessions -g '*.md'|head",
  "grep -l X {home}/.charliebot/sessions/*/metadata.json>out.txt",
];

/// The refused templates run in `REFUSED_PARTS` tests and the accepted ones in `ACCEPTED_PARTS`, so each test stays
/// well inside the unit-test time limit. A part checks every `PARTS`-th template of its list, so a template added
/// to a list is checked by exactly one part and no part can leave it out.
const REFUSED_PARTS: usize = 4;
const ACCEPTED_PARTS: usize = 3;

fn home() -> String {
  std::env::var("HOME").expect("the test cases name the home through HOME")
}

fn expand(template: &str, redirection: &str) -> String {
  template.replace("{R}", redirection).replace("{home}", &home())
}

#[test]
fn the_incident_search_is_refused_with_its_redirection_and_pipe() {
  // On 12-17 at 00:15Z a recursive grep of the store, with two file-name filters, its stderr sent to /dev/null and
  // its output piped on, passed the guard and read the store for more than 15 minutes.
  let home = home();
  let command = format!(
    r#"cd {home}/.charliebot && grep -rl "text" --include=*.toml --include=*.json . 2>/dev/null | grep -v sessions | head"#
  );
  assert_eq!(scan_forms(&command, &home).unwrap(), vec![ScanForm::RunLogSearch], "{command}");
  let probe =
    format!("cd {home}/.charliebot && grep -rl foo --include=*.json . 2>/dev/null | head");
  assert_eq!(scan_forms(&probe, &home).unwrap(), vec![ScanForm::RunLogSearch], "{probe}");
}

/// The templates of `list` that part `part` of `parts` checks: every `parts`-th one.
fn share(list: &[&'static str], parts: usize, part: usize) -> Vec<&'static str> {
  list
    .iter()
    .copied()
    .enumerate()
    .filter_map(|(index, template)| (index % parts == part).then_some(template))
    .collect()
}

/// The refused templates of one part, bare and with each redirection: the bare search is refused, and every
/// redirection gives the same forms.
fn refused_verdicts(part: usize) {
  let home = home();
  for template in share(REFUSED, REFUSED_PARTS, part) {
    let bare = expand(template, "");
    let plain = scan_forms(&bare, &home).unwrap();
    assert!(!plain.is_empty(), "{bare}");
    for redirection in REDIRECTIONS {
      let command = expand(template, redirection);
      assert_eq!(scan_forms(&command, &home).unwrap(), plain, "{command}");
    }
  }
}

/// The accepted templates of one part, bare and with each redirection: the bare search is accepted, and every
/// redirection gives no form.
fn accepted_verdicts(part: usize) {
  let home = home();
  for template in share(ACCEPTED, ACCEPTED_PARTS, part) {
    let bare = expand(template, "");
    assert!(scan_forms(&bare, &home).unwrap().is_empty(), "{bare}");
    for redirection in REDIRECTIONS {
      let command = expand(template, redirection);
      assert!(scan_forms(&command, &home).unwrap().is_empty(), "{command}");
    }
  }
}

#[test]
fn a_redirection_before_or_after_the_path_keeps_a_refused_verdict_1() {
  refused_verdicts(0);
}

#[test]
fn a_redirection_before_or_after_the_path_keeps_a_refused_verdict_2() {
  refused_verdicts(1);
}

#[test]
fn a_redirection_before_or_after_the_path_keeps_a_refused_verdict_3() {
  refused_verdicts(2);
}

#[test]
fn a_redirection_before_or_after_the_path_keeps_a_refused_verdict_4() {
  refused_verdicts(3);
}

#[test]
fn a_redirection_before_or_after_the_path_keeps_an_accepted_verdict_1() {
  accepted_verdicts(0);
}

#[test]
fn a_redirection_before_or_after_the_path_keeps_an_accepted_verdict_2() {
  accepted_verdicts(1);
}

#[test]
fn a_redirection_before_or_after_the_path_keeps_an_accepted_verdict_3() {
  accepted_verdicts(2);
}

#[test]
fn a_quote_only_word_in_a_session_directory_names_no_path() {
  // In a session directory, a word that is only a quote names no path. It must not resolve to the directory, or the
  // `<` after it would cut the search's argument and leave the directory as a recursive search's own path.
  let home = home();
  let sessions = format!("{home}/.charliebot/sessions");
  for command in [r#"grep -rl "<" ./abc"#, "grep -rl '<' ./abc"] {
    assert!(scan_forms(command, &sessions).unwrap().is_empty(), "{command}");
  }
}

#[test]
fn a_glued_redirection_or_pipe_keeps_the_verdict() {
  let home = home();
  for template in REFUSED_AS_WRITTEN {
    let command = expand(template, "");
    assert!(!scan_forms(&command, &home).unwrap().is_empty(), "{command}");
  }
  for template in ACCEPTED_AS_WRITTEN {
    let command = expand(template, "");
    assert!(scan_forms(&command, &home).unwrap().is_empty(), "{command}");
  }
}
