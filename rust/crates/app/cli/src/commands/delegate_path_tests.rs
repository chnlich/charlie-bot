use charliebot_tasks::delegate_sources::SourceCheckError;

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
    delegate_sources::check_source_files(
      &text,
      None,
      &[dir],
      &mut delegate_sources::Refs::default(),
    )
    .unwrap();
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
  git(&repo, &["init", "-q", "-b", "main"]);
  git(&repo, &["config", "user.name", "Test"]);
  git(&repo, &["config", "user.email", "test@example.test"]);
  fs::create_dir(repo.join("src")).unwrap();
  fs::write(repo.join("src/code.rs"), "code").unwrap();
  git(&repo, &["add", "."]);
  git(&repo, &["commit", "-qm", "initial"]);
  git(&repo, &["update-ref", "refs/remotes/origin/topic", "HEAD"]);
  git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
  let target = Some((repo.as_path(), "main"));
  for source in ["src/code.rs", "topic:src/code.rs", "`topic:src/code.rs` (note)"] {
    let text =
      delegate_sources::normalize(&spec(Path::new(source)), target, &[tmp.path()]).unwrap();
    delegate_sources::check_source_files(
      &text,
      target,
      &[tmp.path()],
      &mut delegate_sources::Refs::default(),
    )
    .unwrap();
  }
  for source in ["../repo/src/code.rs", "host:src/code.rs", "topic:missing", "topic:/src/code.rs"] {
    assert!(delegate_sources::normalize(&spec(Path::new(source)), target, &[tmp.path()]).is_err());
  }
  git(&repo, &["branch", "unpublished"]);
  delegate_sources::normalize(
    &spec(Path::new("src/code.rs")),
    Some((repo.as_path(), "unpublished")),
    &[tmp.path()],
  )
  .unwrap();
  let clone = tmp.path().join("clone");
  git(tmp.path(), &["clone", "-q", repo.to_str().unwrap(), clone.to_str().unwrap()]);
  git(&repo, &["remote", "add", "origin", "git@example.test:owner/repo.git"]);
  let rewrite = format!("url.{}.insteadOf", repo.display());
  git(&repo, &["config", &rewrite, "git@example.test:owner/repo.git"]);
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
      delegate_sources::normalize(&task, target, &[tmp.path()]).unwrap(),
      spec(Path::new("src/code.rs"))
    );
    validate_task_spec_markdown(&task, StoreTaskType::Implement.as_str()).unwrap();
    let message = delegate_sources::check_source_files(
      &task,
      target,
      &[tmp.path()],
      &mut delegate_sources::Refs::default(),
    )
    .unwrap_err()
    .to_string();
    assert!(message.contains(copy.to_str().unwrap()), "{message}");
    assert!(message.contains("src/code.rs"), "{message}");
  }
  let normalize = |source: &Path| delegate_sources::normalize(&spec(source), target, &[tmp.path()]);
  assert!(normalize(Path::new("origin/topic:src/code.rs")).is_err());
  git(&repo, &["branch", "topic"]);
  assert_eq!(
    normalize(Path::new("origin/topic:src/code.rs")).unwrap(),
    spec(Path::new("topic:src/code.rs"))
  );
  let dir = clone.join("src");
  assert_eq!(normalize(&dir).unwrap(), spec(Path::new("src")));
  fs::write(dir.join("code.rs"), "edit").unwrap();
  let error = normalize(&dir.join("code.rs")).unwrap_err().to_string();
  assert_eq!(error.lines().count(), 1);
  assert!(error.contains(dir.join("code.rs").to_str().unwrap()));
  assert!(error.contains("origin/main") && error.contains("<branch>:<path>"));
  assert!(normalize(&dir).is_err());
  fs::write(dir.join("code.rs"), "code").unwrap();
  fs::write(dir.join("extra"), "extra").unwrap();
  assert!(normalize(&dir.join("extra")).is_err());
  assert!(normalize(&dir).is_err());
  fs::write(clone.join(".git/info/exclude"), "extra\n").unwrap();
  assert!(normalize(&dir).is_ok());

  git(&repo, &["switch", "-qc", "other"]);
  git(&repo, &["mv", "src/code.rs", "src/other.rs"]);
  git(&repo, &["commit", "-qm", "rename"]);
  assert!(normalize(&repo.join("src/other.rs")).is_err());
  assert!(normalize(Path::new("src/other.rs")).is_err());
  assert!(normalize(Path::new("src/code.rs")).is_ok());
  assert!(normalize(Path::new("src/code.rs (base only)")).is_ok());

  // Origin advanced before delegation, but the tracking ref still names the initial commit.
  git(&repo, &["update-ref", "refs/heads/main", "HEAD"]);
  assert!(normalize(&dir.join("code.rs")).is_err());
  assert!(normalize(Path::new("src/code.rs")).is_err());
  assert!(normalize(Path::new("src/other.rs")).is_ok());
  let host_file = tmp.path().join("LESSONS.md");
  fs::write(&host_file, "reference").unwrap();
  delegate_sources::check_source_files(
    &spec(&host_file),
    target,
    &[tmp.path()],
    &mut delegate_sources::Refs::default(),
  )
  .unwrap();
  let body_path =
    SOURCE_FILES_SPEC.replace("## Source Files\n", "## Source Files\n- (none)\n").replace(
      "## Required Behavior\n",
      &format!("## Required Behavior\n- {}\n", clone.join("src/code.rs").display()),
    );
  delegate_sources::check_source_files(
    &body_path,
    target,
    &[tmp.path()],
    &mut delegate_sources::Refs::default(),
  )
  .unwrap();
  validate_task_spec_markdown(&spec(&clone.join("src/code.rs")), StoreTaskType::Implement.as_str())
    .unwrap();
  git(&clone, &["remote", "remove", "origin"]);
  delegate_sources::check_source_files(
    &spec(&clone.join("src/code.rs")),
    target,
    &[tmp.path()],
    &mut delegate_sources::Refs::default(),
  )
  .unwrap();
}

#[test]
#[ignore = "integration"]
fn source_files_fetch_the_branch_origin_advanced_past_the_last_fetch() {
  use std::fs;
  use std::process::Command;

  fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
      .arg("-C")
      .arg(dir)
      .args(args)
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env("GIT_CONFIG_NOSYSTEM", "1")
      .env("GIT_CONFIG_COUNT", "0")
      .output()
      .unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
  }
  fn spec(source: &str) -> String {
    SOURCE_FILES_SPEC.replace("## Source Files\n", &format!("## Source Files\n- {source}\n"))
  }

  let tmp = tempfile::tempdir().unwrap();
  let origin = tmp.path().join("origin.git");
  git(tmp.path(), &["init", "--bare", "-q", origin.to_str().unwrap()]);
  git(&origin, &["symbolic-ref", "HEAD", "refs/heads/main"]);

  // `seed` authors the first main; `clone` is the delegate target whose last fetch is the clone.
  let seed = tmp.path().join("seed");
  git(tmp.path(), &["clone", "-q", origin.to_str().unwrap(), seed.to_str().unwrap()]);
  git(&seed, &["config", "user.name", "Test"]);
  git(&seed, &["config", "user.email", "test@example.test"]);
  fs::create_dir(seed.join("src")).unwrap();
  fs::write(seed.join("src/code.rs"), "code").unwrap();
  fs::write(seed.join("src/moving.rs"), "v1").unwrap();
  fs::write(seed.join("src/old.rs"), "old").unwrap();
  git(&seed, &["add", "."]);
  git(&seed, &["commit", "-qm", "initial"]);
  git(&seed, &["push", "-q", "-u", "origin", "main"]);
  let clone = tmp.path().join("clone");
  git(tmp.path(), &["clone", "-q", origin.to_str().unwrap(), clone.to_str().unwrap()]);
  git(&clone, &["config", "user.name", "Test"]);
  git(&clone, &["config", "user.email", "test@example.test"]);

  // A second clone advances main past clone's tracking ref, renames a path, and pushes a branch.
  let other = tmp.path().join("other");
  git(tmp.path(), &["clone", "-q", origin.to_str().unwrap(), other.to_str().unwrap()]);
  git(&other, &["config", "user.name", "Test"]);
  git(&other, &["config", "user.email", "test@example.test"]);
  fs::write(other.join("src/moving.rs"), "v2").unwrap();
  git(&other, &["mv", "src/old.rs", "src/new.rs"]);
  git(&other, &["add", "."]);
  git(&other, &["commit", "-qm", "advance"]);
  git(&other, &["push", "-q", "origin", "main"]);
  git(&other, &["checkout", "-qb", "feature"]);
  fs::write(other.join("src/feature.rs"), "feature").unwrap();
  git(&other, &["add", "."]);
  git(&other, &["commit", "-qm", "feature"]);
  git(&other, &["push", "-q", "-u", "origin", "feature"]);
  git(&other, &["checkout", "-q", "main"]);

  let target = Some((clone.as_path(), "main"));
  let normalize = |source: &str| delegate_sources::normalize(&spec(source), target, &[tmp.path()]);

  // Unchanged paths pass in both the relative and the local-copy form.
  assert_eq!(normalize("src/code.rs").unwrap(), spec("src/code.rs"));
  assert_eq!(
    normalize(&clone.join("src/code.rs").display().to_string()).unwrap(),
    spec("src/code.rs")
  );
  // A path the advance changed or renamed is refused in both forms.
  for bad in [
    clone.join("src/moving.rs").display().to_string(),
    clone.join("src/old.rs").display().to_string(),
    "src/old.rs".to_string(),
  ] {
    assert!(normalize(&bad).is_err(), "{bad}");
  }
  // A branch pushed after the last fetch passes through `<branch>:<path>`.
  assert_eq!(normalize("feature:src/feature.rs").unwrap(), spec("feature:src/feature.rs"));
  // `./` reads as the plain path, keeping its note.
  assert_eq!(normalize(".//src/code.rs").unwrap(), spec("src/code.rs"));
  let dotted = normalize("./src/code.rs (note)").unwrap();
  assert!(dotted.contains("## Source Files\n- src/code.rs\n"), "{dotted}");
  assert!(dotted.contains("## Path Notes\n- src/code.rs (note)\n"), "{dotted}");

  // No origin: the local branch is read.
  let local = tmp.path().join("local");
  git(tmp.path(), &["init", "-q", "-b", "main", local.to_str().unwrap()]);
  git(&local, &["config", "user.name", "Test"]);
  git(&local, &["config", "user.email", "test@example.test"]);
  fs::create_dir(local.join("src")).unwrap();
  fs::write(local.join("src/code.rs"), "local").unwrap();
  git(&local, &["add", "."]);
  git(&local, &["commit", "-qm", "local"]);
  assert!(
    delegate_sources::normalize(
      &spec("src/code.rs"),
      Some((local.as_path(), "main")),
      &[tmp.path()]
    )
    .is_ok()
  );

  // A base branch origin does not hold reads the local branch.
  git(&clone, &["checkout", "-qb", "wip"]);
  fs::write(clone.join("src/wip.rs"), "wip").unwrap();
  git(&clone, &["add", "."]);
  git(&clone, &["commit", "-qm", "wip"]);
  assert!(
    delegate_sources::normalize(&spec("src/wip.rs"), Some((clone.as_path(), "wip")), &[tmp.path()])
      .is_ok()
  );
  git(&clone, &["checkout", "-q", "main"]);

  // An origin that cannot be reached stops the command with git's error, not a refusal.
  let lost = tmp.path().join("lost");
  git(tmp.path(), &["init", "-q", "-b", "main", lost.to_str().unwrap()]);
  git(&lost, &["config", "user.name", "Test"]);
  git(&lost, &["config", "user.email", "test@example.test"]);
  fs::create_dir(lost.join("src")).unwrap();
  fs::write(lost.join("src/code.rs"), "lost").unwrap();
  git(&lost, &["add", "."]);
  git(&lost, &["commit", "-qm", "lost"]);
  git(&lost, &["remote", "add", "origin", tmp.path().join("missing.git").to_str().unwrap()]);
  let error = delegate_sources::normalize(
    &spec("src/code.rs"),
    Some((lost.as_path(), "main")),
    &[tmp.path()],
  )
  .unwrap_err();
  assert!(matches!(error, SourceCheckError::Failed(_)), "{error}");
  // A spec with no repo-relative entry starts no fetch and passes the same repository.
  assert!(
    delegate_sources::normalize(&spec("(none)"), Some((lost.as_path(), "main")), &[tmp.path()])
      .is_ok()
  );
}
