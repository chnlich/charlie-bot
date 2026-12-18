use charliebot_store::metadata::TaskType;

use super::{parse, validate, validate_for_task};

#[test]
fn recursive_globs_are_refused_and_supported_forms_parse() {
  for item in ["/a/**", "/a/**/foo.txt"] {
    let spec = format!("## Expected Outputs\n- {item}");
    let error = validate(&spec, None).expect_err("recursive globs are refused").to_string();
    assert!(error.contains("** recursive globs are not accepted"), "{error}");
  }

  for (item, expected) in [
    ("/a/*.txt", vec!["/a/*.txt".to_string()]),
    ("/a/plain.txt", vec!["/a/plain.txt".to_string()]),
    ("ref:refs/heads/main", vec!["ref:refs/heads/main".to_string()]),
    ("(none)", Vec::new()),
  ] {
    let spec = format!("## Expected Outputs\n- {item}");
    assert_eq!(parse(&spec).expect("the form parses"), Some(expected));
  }
}

#[test]
fn previously_refused_expected_output_forms_remain_refused() {
  let root = tempfile::tempdir().expect("a temporary directory is available");
  let worktree = root.path().join("worktrees");
  let worktree_output = worktree.join("task/report.md");
  let cases: [(String, bool); 12] = [
    ("The landed commit was merged.".to_string(), false),
    ("examplehost:~/scripts/out.txt".to_string(), false),
    ("src/lib.rs".to_string(), false),
    (worktree_output.display().to_string(), true),
    ("report.md".to_string(), false),
    ("/synthetic/report.md (final report)".to_string(), false),
    ("~/scripts/probe/out.txt".to_string(), false),
    ("/synthetic/report.md（输出文件）".to_string(), false),
    ("artifacts/out.md（说明）".to_string(), false),
    ("/synthetic/report.md）".to_string(), false),
    ("result.md".to_string(), false),
    ("/synthetic/report.md plus a sentence".to_string(), false),
  ];

  for (item, is_worktree_path) in cases {
    let spec = format!("## Expected Outputs\n- {item}");
    let error = if is_worktree_path {
      validate_for_task(&spec, None, TaskType::Implement, &worktree, &[])
        .expect_err("worktree outputs are refused")
        .to_string()
    } else {
      validate(&spec, None).expect_err("the former refusal remains refused").to_string()
    };
    assert!(error.contains(&format!("expected output '{item}'")), "{item}: {error}");
  }
}

#[test]
fn task_validation_returns_the_parsed_entries() {
  let worktree = tempfile::tempdir().expect("a temporary directory is available");
  let entries = validate_for_task(
    "## Expected Outputs\n- /synthetic/output/report.md",
    None,
    TaskType::Implement,
    worktree.path(),
    &[],
  )
  .expect("the absolute output path is accepted");
  assert_eq!(entries, vec!["/synthetic/output/report.md".to_string()]);
}

#[test]
fn tmpfs_expected_outputs_are_refused_outside_the_allowed_root() {
  use std::os::unix::fs::symlink;

  let home = tempfile::Builder::new().prefix("outputs-home-").tempdir_in("/tmp").expect("a temporary home");
  let outside =
    tempfile::Builder::new().prefix("outputs-outside-").tempdir_in("/tmp").expect("a separate temporary directory");
  let worktrees = home.path().join("worktrees");
  let allowed_file = home.path().join("sessions/s1/data/runs/r1/report.md");
  let outside_file = outside.path().join("report.md");
  std::fs::create_dir_all(allowed_file.parent().unwrap()).unwrap();
  std::fs::create_dir_all(&worktrees).unwrap();
  std::fs::write(&allowed_file, "allowed").unwrap();
  std::fs::write(&outside_file, "outside").unwrap();

  let outside_spec = format!("## Expected Outputs\n- {}", outside_file.display());
  let parse_error = parse(&outside_spec).unwrap_err().to_string();
  assert!(parse_error.contains("tmpfs root outside the allowed directories"), "{parse_error}");
  let validation_error =
    validate_for_task(&outside_spec, None, TaskType::Implement, &worktrees, &[home.path()]).unwrap_err().to_string();
  assert!(validation_error.contains("tmpfs root outside the allowed directories"), "{validation_error}");

  let allowed_spec = format!("## Expected Outputs\n- {}", allowed_file.display());
  validate_for_task(&allowed_spec, None, TaskType::Implement, &worktrees, &[home.path()])
    .expect("a path inside the allowed temporary home passes");

  let symlink_file = home.path().join("sessions/s1/data/runs/r1/link.md");
  symlink(&outside_file, &symlink_file).unwrap();
  let symlink_spec = format!("## Expected Outputs\n- {}", symlink_file.display());
  let symlink_error =
    validate_for_task(&symlink_spec, None, TaskType::Implement, &worktrees, &[home.path()]).unwrap_err().to_string();
  assert!(symlink_error.contains("tmpfs root outside the allowed directories"), "{symlink_error}");
}
