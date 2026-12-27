use super::super::{ScanForm, scan_forms};

fn refused(command: &str) -> bool {
  let home = std::env::var("HOME").expect("the test cases name the home through HOME");
  let cwd = format!("{home}/workspace/repo");
  scan_forms(command, &cwd).unwrap().contains(&ScanForm::RootedSearch)
}

#[test]
fn a_slash_inside_a_quoted_search_pattern_is_text() {
  for command in [
    r#"rg -n "log_dir / |eval_path = " train/helpers.py train/evaluator.py"#,
    r#"rg -n "save_repaired|out_dir / stem" -g '*.py' ."#,
    r#"git show HEAD~1:./run.py | rg -n "<= 0.0:|res_next / res_dot""#,
    r#"rg -n "partition_count\(\)|EXPECTED_COUNT / " src/check.py"#,
    r#"rg -n "find / " docs"#,
    r#"ssh h "rg -n 'a / b' src""#,
    r#"git commit -m "read a / b""#,
  ] {
    assert!(!refused(command), "{command}");
  }
}

#[test]
fn a_root_passed_to_a_search_as_its_own_word_is_refused() {
  for search in ["find / -name x", "rg foo /home", "fd x ~", "grep -r x $HOME"] {
    for command in [
      search.to_string(),
      format!("bash -c '{search}'"),
      format!("bash -c \"{search}\""),
      format!("ssh h '{search}'"),
      format!("ssh h \"{search}\""),
    ] {
      assert!(refused(&command), "{command}");
    }
  }
  for command in [
    r#"find "/" -name x"#,
    r#"rg foo "/home""#,
    r#"grep -r x "$HOME""#,
    r#"rg -n "a / b" /"#,
    r#"ssh h "cd /tmp && find \"/\" -name x""#,
    r#"su -c "find / -name x""#,
    r#"find . -exec sh -c "find / -name x" \;"#,
    "$(which find) / -name x",
    // Unreadable to the shared reader.
    r#"rg -n "a / b" src; echo 'x"#,
  ] {
    assert!(refused(command), "{command}");
  }
}
