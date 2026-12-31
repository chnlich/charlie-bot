//! The review-run write boundary: a verified `RunKind::Review` run with an assigned `worktree_path` may write only
//! inside that worktree, its own `runs/<run_id>` directory, `/tmp`, `/dev/null`, and the paths its task declares in
//! `## Expected Outputs`. Every other write target is refused before the tool runs. A run without a token, a non-review
//! run, and a review run without a worktree pass untouched; a token that does not verify is an error, never a pass.

use std::path::{Path, PathBuf};

use charliebot_core::config::sessions_dir_in;
use charliebot_core::paths::{self, realpath};
use charliebot_core::run_kind::RunKind;
use charliebot_core::run_token::RunTokenClaims;
use charliebot_store::layout;
use charliebot_store::metadata::TaskSpec;
use charliebot_store::run_records::{self, RunRecord};
use charliebot_tasks::caller_identity;
use charliebot_tasks::expected_outputs;
use serde_json::Value;

use super::metadata_write::{self, Roots, WriteRule, normalize, resolve};

/// The refusal for a command the boundary cannot read.
const UNREADABLE: &str = "scan-guard could not read this command well enough to check it for a write outside the review run's boundary";

/// The allowed write roots of one review run, each realpath-resolved so a `..` or symlink cannot step outside them.
struct Boundary {
  /// The assigned worktree, as the run record names it, for the refusal text.
  worktree_text: String,
  worktree: PathBuf,
  /// This run's own directory, as constructed, for the refusal text.
  run_dir_text: String,
  run_dir: PathBuf,
  tmp: PathBuf,
  null: PathBuf,
  /// The normalized path entries the declaring spec's `## Expected Outputs` names; `ref:` entries never reach here.
  outputs: Vec<String>,
}

/// The refusal for a hook event under the review write boundary, or `None` when the call writes nothing refused.
pub(super) fn refusal(event: &Value) -> Result<Option<String>, String> {
  super::run_boundary::refusal(event, "review write", check)
}

/// `refusal` with the caller named directly: the token's home is `home`, its text is `token`.
fn check(event: &Value, home: &Path, token: &str) -> Result<Option<String>, String> {
  let caller = caller_identity::verify(home, token).map_err(|error| format!("{error:#}"))?;
  let run = &caller.run;
  if run.kind != RunKind::Review {
    return Ok(None);
  }
  let Some(worktree) = run.worktree_path.as_deref().filter(|path| !path.is_empty()) else {
    return Ok(None);
  };
  let boundary = Boundary::new(home, &caller.claims, run, worktree, caller.task.as_ref())?;
  let judge = |text: &str, dir: Option<&str>, roots: &Roots| boundary.judge(text, dir, roots);
  let rule = WriteRule { judge: &judge, probe: None, unreadable: UNREADABLE, for_loops: true };
  metadata_write::refusal_with(event, &rule)
}

impl Boundary {
  /// The boundary of the run `claims` names: its worktree, its own run directory under `home`, and the outputs its
  /// declaring run's spec declares. The directory paths come from the signed claims, the identity `verify` established,
  /// not from record fields the record itself could misstate.
  fn new(
    home: &Path,
    claims: &RunTokenClaims,
    run: &RunRecord,
    worktree: &str,
    task: Option<&TaskSpec>,
  ) -> Result<Self, String> {
    let session_dir = sessions_dir_in(home).join(&claims.session_id);
    let run_dir = layout::run_dir(&session_dir, &claims.run_id);
    let declaring = declaring_run(&session_dir, run)?;
    let allowed = [session_dir.as_path(), home];
    let entries = expected_outputs::declared_entries(&declaring, task, &allowed)
      .map_err(|error| format!("{error:#}"))?
      .unwrap_or_default();
    let outputs = entries
      .iter()
      .filter(|entry| expected_outputs::git_reference(entry).is_none())
      .map(|entry| normalize(entry))
      .collect();
    Ok(Self {
      worktree_text: worktree.to_string(),
      worktree: realpath(Path::new(worktree)),
      run_dir_text: paths::display(&run_dir),
      run_dir: realpath(&run_dir),
      tmp: realpath(Path::new("/tmp")),
      null: realpath(Path::new("/dev/null")),
      outputs,
    })
  }

  /// `Some(reason)` when the write target `text` — resolved against `dir` — lands outside the boundary. A target the
  /// guard cannot place is refused: the boundary fails closed.
  fn judge(&self, text: &str, dir: Option<&str>, roots: &Roots) -> Option<String> {
    let Some(path) = resolve(text, dir, roots) else {
      return Some(format!(
        "scan-guard cannot read the path of this write target ({text}), so it refuses the write. Give a literal path \
         in a place this review run may write, for example under /tmp."
      ));
    };
    if self.allowed(&path) {
      return None;
    }
    Some(self.refusal(&path))
  }

  /// Whether normalized absolute `path` lands inside an allowed root: the worktree, this run's directory, `/tmp`,
  /// `/dev/null`, or a declared Expected Output — each compared realpath-resolved so a link cannot step out, and the
  /// declared entries also matched on the resolved path so a linked declared directory still counts.
  fn allowed(&self, path: &str) -> bool {
    let resolved = realpath(Path::new(path));
    paths::is_within(&resolved, &self.worktree)
      || paths::is_within(&resolved, &self.run_dir)
      || paths::is_within(&resolved, &self.tmp)
      || resolved == self.null
      || expected_outputs::declares_path(&self.outputs, path)
      || expected_outputs::declares_path(&self.outputs, &paths::display(&resolved))
  }

  /// The refusal one blocked target earns, naming the review-run context, the target and the allowed scope.
  fn refusal(&self, target: &str) -> String {
    format!(
      "scan-guard refuses this write: the call runs as a review run, which may write only inside its assigned \
       worktree ({}), this run's own directory ({}), /tmp, /dev/null, or a path the task declares in Expected \
       Outputs; blocked target: {target}",
      self.worktree_text, self.run_dir_text
    )
  }
}

/// The run whose pinned spec declares `run`'s outputs: the run itself, or for a review run the work run it reviews.
/// The record read is the same file `caller_identity::verify` reads for the caller.
fn declaring_run(session_dir: &Path, run: &RunRecord) -> Result<RunRecord, String> {
  if run.kind != RunKind::Review {
    return Ok(run.clone());
  }
  let work_run_id = run
    .review_of_run_id
    .as_deref()
    .ok_or_else(|| format!("review run {} names no work run", run.id))?;
  let path = layout::run_metadata_path(&layout::run_dir(session_dir, work_run_id));
  run_records::read_run_record_file(&path)
    .map_err(|error| format!("reading the reviewed run record {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
  use charliebot_core::run_token;
  use serde_json::json;
  use tempfile::{Builder, TempDir};

  use super::*;

  const KEY: &str = "synthetic-key";
  const SESSION: &str = "s1";
  const WORK_RUN: &str = "r1";
  const REVIEW_RUN: &str = "r2";

  /// One synthetic profile home plus the directories around it. The worktree root comes from `tempfile::tempdir()`,
  /// so it lands under the process temporary directory, inside an improve round's write boundary, and each path is
  /// canonicalized so the realpath checks agree with the strings the tests build. The home sits on `/dev/shm`: the
  /// boundary allows every write under `/tmp`, and refused targets live under the home, so the home must resolve
  /// outside `/tmp`; `/dev/shm` is the tmpfs the round's boundary opens as a device path, where `/var/tmp` stays
  /// closed. The "outside" target is a symlink inside the fixture root — a sibling of the worktree — pointing at a
  /// unique path under `/var/tmp` the test never creates or writes: a write target through it resolves outside
  /// `/tmp` and outside the worktree, so the boundary's `/tmp` allowance cannot mask a denial, while the only setup
  /// write — the symlink — stays inside the temporary directory.
  struct Fixture {
    _home_dir: TempDir,
    _root_dir: TempDir,
    home: PathBuf,
    worktree: PathBuf,
    outside: PathBuf,
    declared: PathBuf,
    token: String,
  }

  impl Fixture {
    /// A review-run fixture whose work run pins a spec declaring `outputs` — the `- ` lines of its
    /// `## Expected Outputs` section.
    fn new(outputs: &str) -> Fixture {
      Self::build("review", Some(WORK_RUN), true, outputs)
    }

    /// A work-run fixture: the caller's record is a `Work` run.
    fn work() -> Fixture {
      Self::build("work", None, true, "- (none)\n")
    }

    /// A review run that names no worktree: the boundary does not apply.
    fn review_without_worktree() -> Fixture {
      Self::build("review", Some(WORK_RUN), false, "- (none)\n")
    }

    /// A review run whose `review_of_run_id` names a run that does not exist.
    fn broken_review() -> Fixture {
      let fixture = Fixture::new("- (none)\n");
      let record_path = fixture.run_dir(REVIEW_RUN).join(run_records::RUN_METADATA_NAME);
      let mut record: Value =
        serde_json::from_str(&std::fs::read_to_string(&record_path).unwrap()).unwrap();
      record["review_of_run_id"] = json!("missing-run");
      std::fs::write(&record_path, record.to_string()).unwrap();
      fixture
    }

    /// The fixture skeleton. `kind` shapes the caller's run record, `review_of` its `review_of_run_id`, `worktree`
    /// whether the record names one, and `outputs` fills the work run's pinned spec's Expected Outputs section.
    fn build(kind: &str, review_of: Option<&str>, worktree: bool, outputs: &str) -> Fixture {
      // The home must resolve outside /tmp — the boundary allows every /tmp write, and this fixture's refused
      // targets live under the home. /dev/shm is the tmpfs an improve round's write boundary opens as a device
      // path; /var/tmp stays closed there, so the fixture could not be built under it.
      let home_dir = Builder::new().prefix("home-").tempdir_in("/dev/shm").unwrap();
      let home = std::fs::canonicalize(home_dir.path()).unwrap();
      let root_dir = Builder::new().prefix("root-").tempdir().unwrap();
      let root = std::fs::canonicalize(root_dir.path()).unwrap();
      let worktree_path = root.join("wt");
      std::fs::create_dir(&worktree_path).unwrap();
      // The negative target resolves under /var/tmp through a symlink that stays a sibling of the worktree under
      // the fixture root, so `..` and in-worktree link escapes still land on it. The /var/tmp path is never created.
      let outside = root.join("out");
      let dangling = Path::new("/var/tmp").join(root.file_name().unwrap());
      std::os::unix::fs::symlink(&dangling, &outside).unwrap();
      std::fs::write(home.join("credentials.yaml"), format!("charliebot:\n  access_key: {KEY}\n"))
        .unwrap();
      let session_dir = home.join("sessions").join(SESSION);
      let declared = session_dir.join("declared");
      let runs = session_dir.join("data").join("runs");
      std::fs::create_dir_all(runs.join(WORK_RUN)).unwrap();
      std::fs::create_dir_all(runs.join(REVIEW_RUN)).unwrap();
      std::fs::create_dir_all(&declared).unwrap();
      let spec = home.join("task-spec.md");
      std::fs::write(&spec, format!("## Goal\nreview fixture\n\n## Expected Outputs\n{outputs}"))
        .unwrap();
      let mut caller_record = json!({"id": REVIEW_RUN, "session_id": SESSION, "kind": kind});
      if let Some(work_run) = review_of {
        caller_record["review_of_run_id"] = json!(work_run);
      }
      if worktree {
        caller_record["worktree_path"] = json!(worktree_path.display().to_string());
      }
      let records = [
        (
          WORK_RUN,
          json!({
            "id": WORK_RUN,
            "session_id": SESSION,
            "kind": "work",
            "task_spec_ref": spec.display().to_string(),
          }),
        ),
        (REVIEW_RUN, caller_record),
      ];
      for (run, record) in records {
        std::fs::write(runs.join(run).join(run_records::RUN_METADATA_NAME), record.to_string())
          .unwrap();
      }
      std::fs::write(
        layout::metadata_path(&session_dir),
        json!({"name": "synthetic", "profile": "worker"}).to_string(),
      )
      .unwrap();
      let token = run_token::sign_run_token(
        &RunTokenClaims {
          session_id: SESSION.to_string(),
          run_id: REVIEW_RUN.to_string(),
          agent: "reviewer".into(),
        },
        KEY,
      )
      .unwrap();
      Fixture {
        _home_dir: home_dir,
        _root_dir: root_dir,
        home,
        worktree: worktree_path,
        outside,
        declared,
        token,
      }
    }

    /// Rewrite the work run's pinned spec, which `declared_entries` reads on each check.
    fn declare(&self, outputs: &str) {
      std::fs::write(
        self.home.join("task-spec.md"),
        format!("## Goal\nreview fixture\n\n## Expected Outputs\n{outputs}"),
      )
      .unwrap();
    }

    /// Set the session task's `repo_path`, the repository whose tmpfs-rooted outputs the boundary admits.
    fn set_task_repo(&self, repo: &Path) {
      let metadata = json!({"name": "synthetic", "profile": "worker", "task": {"repo_path": repo.display().to_string()}});
      std::fs::write(
        layout::metadata_path(&self.home.join("sessions").join(SESSION)),
        metadata.to_string(),
      )
      .unwrap();
    }

    fn check(&self, event: &Value) -> Result<Option<String>, String> {
      check(event, &self.home, &self.token)
    }

    fn tree(&self) -> String {
      self.worktree.display().to_string()
    }

    fn out(&self) -> String {
      self.outside.display().to_string()
    }

    fn declared(&self) -> String {
      self.declared.display().to_string()
    }

    fn run_dir(&self, run: &str) -> PathBuf {
      self.home.join("sessions").join(SESSION).join("data").join("runs").join(run)
    }

    fn file_event(tool: &str, field: &str, path: &str) -> Value {
      json!({"tool_name": tool, "tool_input": {field: path}, "cwd": "/work"})
    }

    /// Assert one hook event passes the boundary.
    fn allowed(&self, event: &Value) {
      if let Some(reason) = self.check(event).unwrap() {
        panic!("expected {event} to pass, refused with {reason}");
      }
    }

    /// Assert a Bash command passes the boundary.
    fn bash_allowed(&self, command: &str) {
      self
        .allowed(&json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": "/work"}));
    }

    /// The refusal reason of a Bash command that must be refused.
    fn bash_refused(&self, command: &str) -> String {
      let event = json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": "/work"});
      self.check(&event).unwrap().unwrap_or_else(|| panic!("expected a refusal for `{command}`"))
    }
  }

  #[test]
  fn writes_inside_the_worktree_pass_for_every_tool_form() {
    let fixture = Fixture::new("- (none)\n");
    let inside = format!("{}/src/main.rs", fixture.tree());
    for tool in ["Write", "Edit", "MultiEdit"] {
      fixture.allowed(&Fixture::file_event(tool, "file_path", &inside));
    }
    fixture.allowed(&Fixture::file_event("NotebookEdit", "notebook_path", &inside));
    for tool in ["write", "edit"] {
      fixture.allowed(&json!({"tool_name": tool, "tool_input": {"file_path": inside}}));
    }
    fixture.allowed(&json!({
      "tool_name": "apply_patch",
      "tool_input": {"command": format!("*** Begin Patch\n*** Update File: {inside}\n@@\n-a\n+b\n*** End Patch")},
      "cwd": "/work",
    }));
    for command in [
      format!("echo x > {inside}"),
      format!("echo x >> {inside}"),
      format!("cp /tmp/a {inside}"),
      format!("tee {inside}"),
      format!("python3 -c \"open('{inside}', 'w').write('x')\""),
      format!("sed -i s/a/b/ {inside}"),
    ] {
      fixture.bash_allowed(&command);
      fixture.allowed(&json!({"tool_name": "exec", "tool_input": {"command": command}}));
    }
  }

  #[test]
  fn writes_outside_the_boundary_are_refused_for_every_tool_form() {
    let fixture = Fixture::new("- (none)\n");
    let target = format!("{}/file.txt", fixture.out());
    for tool in ["Write", "Edit", "MultiEdit"] {
      let event = Fixture::file_event(tool, "file_path", &target);
      let reason = fixture.check(&event).unwrap().expect("the write is refused");
      assert!(reason.contains("review run"), "{reason}");
      assert!(reason.contains(&target), "{reason}");
    }
    fixture
      .check(&Fixture::file_event("NotebookEdit", "notebook_path", &target))
      .unwrap()
      .expect("refused");
    for tool in ["write", "edit"] {
      let event = json!({"tool_name": tool, "tool_input": {"file_path": target}});
      assert!(fixture.check(&event).unwrap().is_some(), "{tool}");
    }
    let patch = format!("*** Begin Patch\n*** Add File: {target}\n+x\n*** End Patch");
    let event =
      json!({"tool_name": "apply_patch", "tool_input": {"command": patch}, "cwd": "/work"});
    assert!(fixture.check(&event).unwrap().is_some());
    for command in [
      format!("echo x > {target}"),
      format!("echo x >> {target}"),
      format!("echo x 2> {target}"),
      format!("cp /tmp/a {target}"),
      format!("mv /tmp/a {target}"),
      format!("tee {target}"),
      format!("touch {target}"),
      format!("mkdir {target}"),
      format!("rm {target}"),
      format!("truncate -s 0 {target}"),
      format!("dd if=/dev/zero of={target}"),
      format!("sed -i s/a/b/ {target}"),
      format!("python3 -c \"open('{target}', 'w').write('x')\""),
      format!("node -e \"require('fs').writeFileSync('{target}', 'x')\""),
    ] {
      fixture.bash_refused(&command);
      let event = json!({"tool_name": "exec", "tool_input": {"command": command}});
      assert!(fixture.check(&event).unwrap().is_some(), "{command}");
    }
  }

  #[test]
  fn dotdot_and_symlink_escapes_from_the_worktree_are_refused() {
    let fixture = Fixture::new("- (none)\n");
    let tree = fixture.tree();
    let out = fixture.out();
    // `..` folds out of the worktree lexically.
    let sibling = Path::new(&out).file_name().unwrap().to_string_lossy();
    fixture.bash_refused(&format!("echo x > {tree}/../{sibling}/file.txt"));
    // A symlink inside the worktree that points outside it.
    let link = Path::new(&tree).join("escape");
    std::os::unix::fs::symlink(Path::new(&out), &link).unwrap();
    let via_link = format!("{}/file.txt", link.display());
    fixture.bash_refused(&format!("echo x > {via_link}"));
    let event = Fixture::file_event("Write", "file_path", &via_link);
    assert!(fixture.check(&event).unwrap().is_some());
  }

  #[test]
  fn tmp_dev_null_the_run_directory_and_declared_outputs_pass() {
    let fixture = Fixture::new("- (none)\n");
    fixture.declare(&format!(
      "- {}/report.md\n- {}/glob-*.json\n",
      fixture.declared(),
      fixture.declared()
    ));
    fixture.bash_allowed("echo x > /tmp/review-check.txt");
    fixture.bash_allowed("echo x > /dev/null");
    fixture.bash_allowed(&format!("echo x > {}/notes.md", fixture.run_dir(REVIEW_RUN).display()));
    fixture.bash_allowed(&format!("echo x > {}/report.md", fixture.declared()));
    fixture.bash_allowed(&format!("echo x > {}/glob-1.json", fixture.declared()));
    // A path beside the declared ones is not declared.
    fixture.bash_refused(&format!("echo x > {}/other.txt", fixture.declared()));
    fixture.bash_refused(&format!("echo x > {}/glob-1.md", fixture.declared()));
    // The work run's directory and the session's own metadata stay outside this run's directory.
    fixture.bash_refused(&format!("echo x > {}/notes.md", fixture.run_dir(WORK_RUN).display()));
    let session_meta = fixture.home.join("sessions").join(SESSION).join("metadata.json");
    fixture.bash_refused(&format!("echo x > {}", session_meta.display()));
    // Reads outside the boundary and ordinary commands stay free.
    fixture.bash_allowed(&format!("cat {}/file.txt", fixture.out()));
    fixture.bash_allowed("git status");
    fixture.bash_allowed("cargo test -p charliebot-cli");
  }

  #[test]
  fn a_for_loop_over_plain_words_writes_each_item_path() {
    let fixture = Fixture::new("- (none)\n");
    fixture.bash_allowed("for n in a b; do echo x > /tmp/$n.txt; done");
    fixture.bash_allowed(&format!("for n in a b; do echo x > {}/$n.txt; done", fixture.tree()));
    fixture.bash_allowed("for n in a b; do ( cd /tmp ); echo x > /tmp/$n/f; done");
    fixture.bash_refused(&format!("for n in a b; do echo x > {}/$n.txt; done", fixture.out()));
    fixture.bash_refused(&format!("for n in a b; do cd {}; echo x > $n/f; done", fixture.out()));
    fixture.bash_refused("for n in a b; do cd /tmp; echo x > $n/f; done");
    fixture.bash_refused("for n in a b; do echo x > $n/f; cd /tmp; done");
    fixture.bash_refused("for n in a b; do eval 'cd /tmp'; echo x > $n/f; done");
    fixture.bash_refused(&format!(
      "f() {{ cd {}; }}; for n in a b; do f; echo x > $n/f; done",
      fixture.out()
    ));
    fixture.bash_refused("for n in a b; do echo x > /tmp/$n.$m; done");
    fixture.bash_refused("for n in *; do echo x > /tmp/$n; done");
    fixture.bash_refused("for n in a b; do n=/etc/x; echo y > /tmp/$n; done");
  }

  #[test]
  fn an_unreadable_target_asks_for_a_literal_path_and_a_forbidden_one_names_the_boundary() {
    let fixture = Fixture::new("- (none)\n");
    let unreadable = fixture.bash_refused("echo x > \"$OUT/x\"");
    assert!(unreadable.contains("cannot read the path"), "{unreadable}");
    let forbidden = fixture.bash_refused(&format!("echo x > {}/x", fixture.out()));
    assert!(forbidden.contains("blocked target: "), "{forbidden}");
    fixture.bash_allowed("echo x > /tmp/review-scratch.txt");
  }

  #[test]
  fn a_work_run_and_a_review_run_without_worktree_pass() {
    let work = Fixture::work();
    work.allowed(&Fixture::file_event("Write", "file_path", &format!("{}/file.txt", work.out())));
    let review = Fixture::review_without_worktree();
    review.allowed(&Fixture::file_event(
      "Write",
      "file_path",
      &format!("{}/file.txt", review.out()),
    ));
  }

  #[test]
  fn a_forged_token_and_a_missing_reviewed_run_are_errors() {
    let fixture = Fixture::new("- (none)\n");
    let event = Fixture::file_event("Write", "file_path", "/synthetic/anywhere");
    assert!(check(&event, &fixture.home, "forged").is_err());
    assert!(Fixture::broken_review().check(&event).is_err());
  }

  #[test]
  fn an_unallowed_tmpfs_output_in_the_pinned_spec_fails_the_boundary() {
    let fixture = Fixture::new("- (none)\n");
    fixture.declare("- /tmp/unrelated-outside.txt\n");
    let event = Fixture::file_event("Write", "file_path", "/tmp/unrelated-outside.txt");
    assert!(
      fixture.check(&event).is_err(),
      "an unallowed tmpfs output never enters the write allowlist"
    );

    let home = fixture.home.display();
    fixture.declare(&format!("- {home}/report.md\n- {}/report.md\n", fixture.declared()));
    fixture.allowed(&Fixture::file_event("Write", "file_path", &format!("{home}/report.md")));
    fixture.allowed(&Fixture::file_event(
      "Write",
      "file_path",
      &format!("{}/report.md", fixture.declared()),
    ));
  }

  #[test]
  fn a_tmpfs_output_inside_the_task_repo_path_is_admitted_and_an_unrelated_one_refused() {
    let repo = Builder::new().prefix("repo-").tempdir().unwrap();
    assert!(paths::tmpfs_outside(repo.path(), &[]), "TMPDIR must resolve under a tmpfs root");
    let repo_path = std::fs::canonicalize(repo.path()).unwrap();
    let report = repo_path.join("report.md");
    let fixture = Fixture::new("- (none)\n");
    fixture.declare(&format!("- {}\n", report.display()));
    // Without the task's repo_path the repository's tmpfs output is an unallowed tmpfs root.
    assert!(
      fixture
        .check(&Fixture::file_event("Write", "file_path", &report.display().to_string()))
        .is_err()
    );

    fixture.set_task_repo(&repo_path);
    fixture.allowed(&Fixture::file_event("Write", "file_path", &report.display().to_string()));

    fixture.declare(&format!("- {}\n- /tmp/unrelated-outside.txt\n", report.display()));
    let event = Fixture::file_event("Write", "file_path", "/tmp/unrelated-outside.txt");
    assert!(
      fixture.check(&event).is_err(),
      "an unrelated /tmp output stays refused beside a repo_path output"
    );
  }
}
