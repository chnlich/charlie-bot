use super::{tests::SOURCE_FILES_SPEC, *};

#[test]
fn worktree_retention_is_opt_in() {
  let args = ["delegate", "--task-spec-file", "task.md"];
  assert_eq!(DelegateCli::try_parse_from(args).unwrap().keep_worktree, None);
  for (value, expected) in [("1", true), ("true", true), ("0", false), ("false", false)] {
    let cli =
      DelegateCli::try_parse_from(args.into_iter().chain(["--keep-worktree", value])).unwrap();
    assert_eq!(cli.keep_worktree, Some(expected));
  }
  assert!(DelegateCli::try_parse_from(args.into_iter().chain(["--keep-worktree", "yes"])).is_err());
  assert!(
    DelegateCli::try_parse_from(["delegate", "--bound-task", "job", "--keep-worktree", "0"])
      .is_err()
  );
}

#[test]
fn minimal_sections_depend_on_the_task_reader() {
  let spec = delegate_sources::normalize(
    "## Goal\nG\n## Required Behavior\nB\n## Acceptance Tests\nA\n",
    None,
    &[],
  )
  .unwrap();
  for task in [StoreTaskType::QuickEdit, StoreTaskType::ScriptRun] {
    validate_task_spec_markdown(&spec, task.as_str()).unwrap();
  }
  for task in [StoreTaskType::Implement, StoreTaskType::Verify] {
    validate_task_spec_markdown(&spec, task.as_str()).unwrap_err();
  }
  validate_task_spec_markdown(&format!("{spec}\n## Reviewer Checklist\nCheck"), "implement")
    .unwrap();
}

#[test]
fn path_lists_keep_notes_and_whole_names() {
  let root = tempfile::tempdir().unwrap();
  let dir = root.path();
  let file = dir.join("report");
  let spaced = dir.join("report final");
  for path in [&file, &spaced] {
    std::fs::write(path, "data").unwrap();
  }
  for (entry, expected) in [
    (format!("`{}`", file.display()), &file),
    (format!("{} note", file.display()), &file),
    (format!("{}(note)", file.display()), &file),
    (format!("{}（note）", file.display()), &file),
    (spaced.display().to_string(), &spaced),
    (format!("`{}` note", spaced.display()), &spaced),
  ] {
    let spec = format!("## Source Files\n- {entry}\n## Expected Outputs\n- {entry}");
    let text = delegate_sources::normalize(&spec, None, &[dir]).unwrap();
    assert_eq!(delegate_sources::normalize(&text, None, &[dir]).unwrap(), text);
    assert!(text.starts_with(&format!("## Source Files\n- {}\n", expected.display())));
    assert_eq!(text.contains("note"), entry.contains("note"));
    delegate_sources::check_source_files(&text, None, &[dir]).unwrap();
    charliebot_tasks::expected_outputs::validate_with_allowed(&text, None, &[dir]).unwrap();
    assert_eq!(
      charliebot_tasks::expected_outputs::parse(&text).unwrap().unwrap(),
      [expected.to_str().unwrap()]
    );
  }
  let home = std::env::home_dir().unwrap();
  let text = delegate_sources::normalize(
    "## Source Files\n- ~/\n## Expected Outputs\n- `~/new.txt` note",
    None,
    &[&home],
  )
  .unwrap();
  assert!(text.contains(&format!("- {}/\n", home.display())));
  assert_eq!(
    charliebot_tasks::expected_outputs::parse(&text).unwrap().unwrap(),
    [home.join("new.txt").to_str().unwrap()]
  );
  for bad in [
    "missing",
    "/no/such/input",
    "host:path",
    "no clear path",
    "$HOME/file",
    "/tmp",
    "`/missing` note",
  ] {
    assert!(
      delegate_sources::normalize(&format!("## Source Files\n- {bad}"), None, &[]).is_err(),
      "{bad}"
    );
  }
  for bad in [
    "(none)（note）",
    "`(none)`",
    "/synthetic/report /synthetic/second",
    "/synthetic/*.md(draft)",
    "/synthetic/* final",
    "/synthetic/*.md [ab]",
    "/synthetic/job1 through job6",
    "/synthetic/report = 2ff0d04",
    "/synthetic/My Report.md",
    "/synthetic/My Results/out.csv",
    "/synthetic/My Report (final).md",
    "/synthetic/a.md and /synthetic/b.md",
    "/synthetic/a.md and b.md",
    "/synthetic/a.md, /synthetic/b.md",
    "/synthetic/a.md (x) and /synthetic/b.md (y)",
    "`/synthetic/a.md` and `/synthetic/b.md`",
    "/synthetic/a.md：table（draft）",
  ] {
    if let Ok(text) =
      delegate_sources::normalize(&format!("## Expected Outputs\n- {bad}"), None, &[])
    {
      assert!(charliebot_tasks::expected_outputs::validate(&text, None).is_err(), "{bad}");
    }
  }
}

#[test]
fn notes_after_a_new_output_are_dropped_from_its_path() {
  for note in
    [" one row per number", " (draft (v2))", "（评论草稿，已过校验）", "(see /synthetic/x.md)"]
  {
    let spec = format!("## Expected Outputs\n- /synthetic/report.md{note}");
    let text = delegate_sources::normalize(&spec, None, &[]).unwrap();
    assert_eq!(
      charliebot_tasks::expected_outputs::parse(&text).unwrap().unwrap(),
      ["/synthetic/report.md"],
      "{note}"
    );
  }
}

#[test]
#[ignore = "integration"]
fn source_files_resolve_against_the_task_repository() {
  use std::fs;
  use std::os::unix::fs::symlink;
  use std::process::Command;

  fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
      .arg("-C")
      .arg(dir)
      .args(args)
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env("GIT_CONFIG_NOSYSTEM", "1")
      .output()
      .unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
  }
  fn spec(source: &Path) -> String {
    SOURCE_FILES_SPEC
      .replace("## Source Files\n", &format!("## Source Files\n- {}\n", source.display()))
  }

  let tmp = tempfile::tempdir().unwrap();
  let repo = tmp.path().join("repo");
  fs::create_dir(&repo).unwrap();
  git(&repo, &["init", "-q"]);
  git(&repo, &["config", "user.name", "Test"]);
  git(&repo, &["config", "user.email", "test@example.test"]);
  fs::create_dir(repo.join("src")).unwrap();
  fs::write(repo.join("src/code.rs"), "code").unwrap();
  git(&repo, &["add", "."]);
  git(&repo, &["commit", "-qm", "initial"]);
  git(&repo, &["update-ref", "refs/remotes/origin/topic", "HEAD"]);
  for source in ["src/code.rs", "topic:src/code.rs", "`topic:src/code.rs` (note)"] {
    let text =
      delegate_sources::normalize(&spec(Path::new(source)), Some(&repo), &[tmp.path()]).unwrap();
    delegate_sources::check_source_files(&text, Some(&repo), &[tmp.path()]).unwrap();
  }
  for source in ["../repo/src/code.rs", "host:src/code.rs", "topic:missing", "topic:/src/code.rs"] {
    assert!(
      delegate_sources::normalize(&spec(Path::new(source)), Some(&repo), &[tmp.path()]).is_err()
    );
  }
  let clone = tmp.path().join("clone");
  git(tmp.path(), &["clone", "-q", repo.to_str().unwrap(), clone.to_str().unwrap()]);
  git(&repo, &["remote", "add", "origin", "git@example.test:owner/repo.git"]);
  git(&clone, &["remote", "set-url", "origin", "https://example.test/owner/repo"]);
  let worktree = tmp.path().join("worktree");
  git(&repo, &["worktree", "add", "-q", "--detach", worktree.to_str().unwrap()]);
  let link = tmp.path().join("linked-clone");
  symlink(&clone, &link).unwrap();
  let worktree_link = tmp.path().join("linked-worktree");
  symlink(&worktree, &worktree_link).unwrap();

  for (path, copy) in [
    (&repo, &repo),
    (&worktree, &worktree),
    (&clone, &clone),
    (&link, &clone),
    (&worktree_link, &worktree),
  ] {
    let source = path.join("src/code.rs");
    let task = spec(&source);
    assert_eq!(
      delegate_sources::normalize(&task, Some(&repo), &[tmp.path()]).unwrap(),
      spec(Path::new("src/code.rs"))
    );
    validate_task_spec_markdown(&task, StoreTaskType::Implement.as_str()).unwrap();
    let message = delegate_sources::check_source_files(&task, Some(&repo), &[tmp.path()])
      .unwrap_err()
      .to_string();
    assert!(message.contains(copy.to_str().unwrap()), "{message}");
    assert!(message.contains("src/code.rs"), "{message}");
  }
  let host_file = tmp.path().join("LESSONS.md");
  fs::write(&host_file, "reference").unwrap();
  delegate_sources::check_source_files(&spec(&host_file), Some(&repo), &[tmp.path()]).unwrap();
  let body_path =
    SOURCE_FILES_SPEC.replace("## Source Files\n", "## Source Files\n- (none)\n").replace(
      "## Required Behavior\n",
      &format!("## Required Behavior\n- {}\n", clone.join("src/code.rs").display()),
    );
  delegate_sources::check_source_files(&body_path, Some(&repo), &[tmp.path()]).unwrap();
  validate_task_spec_markdown(&spec(&clone.join("src/code.rs")), StoreTaskType::Implement.as_str())
    .unwrap();
  git(&clone, &["remote", "remove", "origin"]);
  delegate_sources::check_source_files(
    &spec(&clone.join("src/code.rs")),
    Some(&repo),
    &[tmp.path()],
  )
  .unwrap();
}
