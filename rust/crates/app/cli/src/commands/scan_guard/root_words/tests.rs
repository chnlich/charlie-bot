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

#[test]
fn a_lone_slash_that_is_a_pattern_or_a_separator_is_no_root() {
  for command in [
    r#"ls -p | rg -v /"#,
    r#"ls -p | rg -v "/""#,
    r#"rg -e / src"#,
    r#"grep -rn '"/' src/paths.rs"#,
    r#"grep -rn x src | awk -F / '{print $1}'"#,
    r#"grep -rn -F / src"#,
    r#"cd src && rg -n "\"dir\"|run / \"[a-z]+\" /" a/*.py"#,
    r#"ssh h 'ls -p | rg -v /'"#,
    r#"ssh h "awk x f | rg -v \"/\"""#,
    r#"echo "- never run \`tool find\` on a / b" >> memo.md"#,
    r#"printf '%s\n' "grep the a / b notes" >> memo.md"#,
    r#"charliebot session tree --root x | head; echo "no find / here" >> memo.md; df -h / | tail -1"#,
  ] {
    assert!(!refused(command), "{command}");
  }
}

#[test]
fn a_slash_that_is_a_search_root_stays_refused() {
  for command in [
    "grep -r x $P /",
    "grep -r $P /",
    "grep -r / /",
    "grep -r -f / /",
    "grep -r -e -e /",
    "grep -r -e x -- -e /",
    "rg -e --regexp /",
    "rg -e x /",
    "rg --files /",
    "grep -r --reg=x /",
    "grep -r --fil=patterns /",
    "find / -xdev",
    r#"rg -v "$(find / -name x)" src"#,
    "ssh h 'rg -v / /'",
    r#"echo "find / -name x" | sh"#,
    r#"echo "find / -name x" > s; sudo sh s"#,
    r#"echo "find / -name x" > s; bash s"#,
    r#"echo "$(find / -name x) done""#,
    r#"echo "find / -name x" > s; flock l bash s"#,
    r#"echo "find / -name x" > s; make -f s"#,
    r#"echo "find / -name x" > s; charliebot scan-run -- bash s"#,
  ] {
    assert!(refused(command), "{command}");
  }
}
