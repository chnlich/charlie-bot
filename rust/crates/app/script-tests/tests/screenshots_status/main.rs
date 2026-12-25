//! The step of `.github/workflows/screenshots-status.yml` that classifies the changed paths, run as the workflow file
//! holds it, against a stub `gh` and a stub classifier CLI. `charliebot land` writes main as the pull request's head
//! commit, so the pull request run's conclusion shows on main: a change routed to `charliebot land` or pr-merge passes
//! its pull request run without a status, and the push run on main requires the `charliebot/screenshots` success status
//! that those routes write.

use std::path::{Path, PathBuf};

use charliebot_shell_harness::{self as harness, Env, Run, Sandbox};

const REPO: &str = "owner/repo";
const PROTECTED: &str = "rust/crates/runtime/tasks/src/land.rs";

/// The steps of the workflow's job.
fn steps() -> Vec<serde_yaml::Value> {
  let path = harness::repo_root().join(".github/workflows/screenshots-status.yml");
  let text = std::fs::read_to_string(&path)
    .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
  let workflow: serde_yaml::Value = serde_yaml::from_str(&text).expect("the workflow parses");
  workflow["jobs"]["screenshots-status"]["steps"]
    .as_sequence()
    .expect("the job lists steps")
    .clone()
}

/// The `run` text of the step that classifies the changed paths: the step whose environment names `HEAD_SHA`.
fn classify_step() -> String {
  let steps = steps();
  let step =
    steps.iter().find(|step| step["env"]["HEAD_SHA"].is_string()).expect("a step names HEAD_SHA");
  step["run"].as_str().expect("the step runs a script").to_string()
}

/// The classifier path that the build step writes to `GITHUB_ENV` as `CLASSIFY`: the first such line, which is the
/// `charliebot-web-paths` build.
fn classifier_path() -> String {
  steps()
    .iter()
    .find_map(|step| {
      Some(step["run"].as_str()?.split_once("CLASSIFY=")?.1.split_once('"')?.0.to_string())
    })
    .expect("a step writes CLASSIFY")
}

/// `gh`: records each call in `gh.log`, answers the pull request's file list with the protected file, a commit's pull
/// requests with `pulls/<sha>.json`, and a commit's combined status with `status/<sha>.json`.
const GH_STUB: &str = r#"printf '%s\n' "$*" >> "$STUB_STATE/gh.log"
case "$*" in
  "api --paginate repos/"*"/files?per_page=100") printf '[{"filename":"%s"}]\n' "$PROTECTED_PATH" ;;
  "api --method POST "*) ;;
  "api repos/"*"/pulls") sha=${2%/pulls}; sha=${sha##*/}; cat "$STUB_STATE/pulls/$sha.json" 2>/dev/null || echo '[]' ;;
  "api repos/"*"/status") sha=${2%/status}; sha=${sha##*/}; cat "$STUB_STATE/status/$sha.json" 2>/dev/null \
    || echo '{"statuses":[]}' ;;
  *) echo "unexpected gh call: $*" >&2; exit 9 ;;
esac
"#;

/// The classifier: keeps the changed paths it read, prints `CLASSIFY_LINE`, and exits `CLASSIFY_EXIT`.
const CLASSIFIER_STUB: &str = r#"#!/usr/bin/env bash
cat > "$STUB_STATE/changed.seen"
[[ -z "$CLASSIFY_LINE" ]] || printf '%s\n' "$CLASSIFY_LINE"
exit "$CLASSIFY_EXIT"
"#;

struct World {
  sandbox: Sandbox,
  env: Env,
  work: PathBuf,
  state: PathBuf,
  base: String,
  head: String,
}

impl World {
  /// A checkout whose head commit changes a protected file, with the classifier built at its workflow path.
  fn new() -> Self {
    let sandbox = Sandbox::new();
    let state = sandbox.dir("state");
    let work = sandbox.dir("work");
    let mut env = sandbox.env();
    env.insert("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string());
    env.insert("GIT_CONFIG_GLOBAL".to_string(), "/dev/null".to_string());
    for name in ["GIT_AUTHOR_NAME", "GIT_COMMITTER_NAME"] {
      env.insert(name.to_string(), "Example".to_string());
    }
    for name in ["GIT_AUTHOR_EMAIL", "GIT_COMMITTER_EMAIL"] {
      env.insert(name.to_string(), "123+example@users.noreply.github.com".to_string());
    }
    env.insert("STUB_STATE".to_string(), state.display().to_string());
    env.insert("PROTECTED_PATH".to_string(), PROTECTED.to_string());
    env.insert("GH_TOKEN".to_string(), "synthetic-token".to_string());
    env.insert("REPO".to_string(), REPO.to_string());
    sandbox.stub("gh", GH_STUB);
    git(&env, &work, &["init", "-q", "-b", "main"]);
    write(&work, "README.md", "base\n");
    let base = commit(&env, &work, "base");
    write(&work, PROTECTED, "// changed\n");
    let head = commit(&env, &work, "change a protected file");
    let path = classifier_path();
    let classifier = work.join(&path);
    env.insert("CLASSIFY".to_string(), path);
    std::fs::create_dir_all(classifier.parent().unwrap()).unwrap();
    harness::write_executable(&classifier, CLASSIFIER_STUB);
    let step = sandbox.root().join("step.sh");
    std::fs::write(&step, classify_step()).unwrap();
    World { sandbox, env, work, state, base, head }
  }

  /// The step on `event` with the classifier exiting `exit` after printing `line`.
  fn run(&self, event: &str, exit: i32, line: &str) -> Run {
    let mut env = self.env.clone();
    env.insert("EVENT".to_string(), event.to_string());
    env.insert("NUMBER".to_string(), if event == "pull_request" { "12" } else { "" }.to_string());
    env.insert("BASE_SHA".to_string(), self.base.clone());
    env.insert("HEAD_SHA".to_string(), self.head.clone());
    env.insert("CLASSIFY_EXIT".to_string(), exit.to_string());
    env.insert("CLASSIFY_LINE".to_string(), line.to_string());
    // The shell and options GitHub runs a `run` step with.
    let mut command = harness::command("bash", &env);
    command
      .args(["--noprofile", "--norc", "-eo", "pipefail"])
      .arg(self.sandbox.root().join("step.sh"));
    command.current_dir(&self.work);
    harness::run(&mut command)
  }

  fn gh_log(&self) -> String {
    std::fs::read_to_string(self.state.join("gh.log")).unwrap_or_default()
  }

  fn status(&self, sha: &str, state: &str) {
    let body =
      format!(r#"{{"statuses":[{{"context":"charliebot/screenshots","state":"{state}"}}]}}"#);
    write(&self.state, &format!("status/{sha}.json"), &body);
  }

  fn merged_pull(&self, merge_commit: &str, head: &str) {
    let body =
      format!(r#"[{{"number":12,"merge_commit_sha":"{merge_commit}","head":{{"sha":"{head}"}}}}]"#);
    write(&self.state, &format!("pulls/{}.json", self.head), &body);
  }
}

fn git(env: &Env, cwd: &Path, args: &[&str]) -> String {
  let mut command = harness::command("git", env);
  command.args(args).current_dir(cwd);
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "git {args:?}: {}", run.describe());
  run.stdout.trim().to_string()
}

fn commit(env: &Env, work: &Path, message: &str) -> String {
  git(env, work, &["add", "."]);
  git(env, work, &["commit", "-q", "-m", message]);
  git(env, work, &["rev-parse", "HEAD"])
}

fn write(root: &Path, path: &str, body: &str) {
  let file = root.join(path);
  std::fs::create_dir_all(file.parent().unwrap()).unwrap();
  std::fs::write(file, body).unwrap();
}

/// The classifier's two routed answers: a protected file exits 3, a web page change exits 1 and names itself.
const ROUTED: [(i32, &str); 2] =
  [(3, "protected path: 1 path(s)"), (1, "web page change: 1 path(s)")];

#[test]
#[ignore = "integration"]
fn a_pull_request_routed_to_land_passes_and_writes_no_status() {
  for (exit, line) in ROUTED {
    let world = World::new();
    let run = world.run("pull_request", exit, line);
    assert_eq!(run.code, 0, "{}", run.describe());
    assert!(
      !world.gh_log().contains("--method POST"),
      "the run wrote a status: {}",
      world.gh_log()
    );
  }
}

#[test]
#[ignore = "integration"]
fn a_pull_request_with_no_routed_change_writes_the_success_status() {
  let world = World::new();
  let run = world.run("pull_request", 0, "");
  assert_eq!(run.code, 0, "{}", run.describe());
  let post = format!("api --method POST repos/{REPO}/statuses/{} -f state=success", world.head);
  assert!(world.gh_log().contains(&post), "{}", world.gh_log());
}

#[test]
#[ignore = "integration"]
fn a_push_of_a_landed_change_passes_on_the_status_its_landing_wrote() {
  for (exit, line) in ROUTED {
    let world = World::new();
    world.status(&world.head, "success");
    let run = world.run("push", exit, line);
    assert_eq!(run.code, 0, "{}", run.describe());
    // The push classifies the paths that main's move changed.
    let seen = std::fs::read_to_string(world.state.join("changed.seen")).unwrap();
    assert_eq!(seen, format!("{PROTECTED}\n"));
    assert!(
      !world.gh_log().contains("--method POST"),
      "the push wrote a status: {}",
      world.gh_log()
    );
  }
}

#[test]
#[ignore = "integration"]
fn a_push_of_a_routed_change_without_the_success_status_fails() {
  for state in [None, Some("pending"), Some("failure")] {
    for (exit, line) in ROUTED {
      let world = World::new();
      if let Some(state) = state {
        world.status(&world.head, state);
      }
      let run = world.run("push", exit, line);
      assert_eq!(run.code, 1, "{state:?}: {}", run.describe());
    }
  }
}

#[test]
#[ignore = "integration"]
fn a_squash_merge_passes_on_the_status_of_the_pull_request_head_it_merged() {
  let world = World::new();
  let pr_head = "c".repeat(40);
  world.status(&pr_head, "success");
  world.merged_pull(&world.head, &pr_head);
  let run = world.run("push", 3, "protected path: 1 path(s)");
  assert_eq!(run.code, 0, "{}", run.describe());

  // A pull request that this commit did not merge lends it no status.
  let world = World::new();
  world.status(&pr_head, "success");
  world.merged_pull(&"d".repeat(40), &pr_head);
  let run = world.run("push", 3, "protected path: 1 path(s)");
  assert_eq!(run.code, 1, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_classification_that_did_not_pass_fails_on_both_events() {
  for event in ["pull_request", "push"] {
    let world = World::new();
    world.status(&world.head, "success");
    let run = world.run(event, 2, "");
    assert_eq!(run.code, 1, "{event}: {}", run.describe());
  }
}

#[test]
#[ignore = "integration"]
fn a_push_with_no_routed_change_passes_without_reading_a_status() {
  let world = World::new();
  let run = world.run("push", 0, "");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.gh_log().is_empty(), "{}", world.gh_log());
}

#[test]
#[ignore = "integration"]
fn a_push_hands_the_classifier_each_changed_name_as_git_has_it() {
  // `git diff --name-only` quotes a name that holds a quote, a backslash or a non-ASCII byte, so the classifier would
  // miss a protected directory's file under that name. The push reads the names NUL-separated.
  let mut world = World::new();
  let name = "rust/crates/runtime/tasks/src/web_screenshots/页\"q.rs";
  write(&world.work, name, "// changed\n");
  // Only the named file is committed: `commit` would also add the classifier stub that `World::new` wrote.
  git(&world.env, &world.work, &["add", name]);
  git(
    &world.env,
    &world.work,
    &["commit", "-q", "-m", "a file under a protected directory, with a name git quotes"],
  );
  world.base = world.head.clone();
  world.head = git(&world.env, &world.work, &["rev-parse", "HEAD"]);
  world.status(&world.head, "success");
  let run = world.run("push", 3, "protected path: 1 path(s)");
  assert_eq!(run.code, 0, "{}", run.describe());
  let seen = std::fs::read_to_string(world.state.join("changed.seen")).unwrap();
  assert_eq!(seen, format!("{name}\n"));
}
