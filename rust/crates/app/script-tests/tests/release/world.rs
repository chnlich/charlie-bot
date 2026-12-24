//! The release's test world: one throwaway repository, release root, log root, stub directory and artifact fixture
//! under a sandbox of stub commands. Each test builds its own, so nothing touches ~/tools/charliebot-releases or the live
//! home. A stub `gh` answers the authentication, repository, run and artifact queries from files beside it. A stub
//! `systemctl` keeps the user manager untouched, so the preflight refusals and the stage verdicts run without
//! downloading a real binary.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use charliebot_shell_harness::{self as harness, Env, Run, Sandbox};
use serde_json::json;

use super::shared_world::{git, git_identity, sha256_hex};

/// The repository slug the stub gh reports for `repo view`.
pub const SLUG: &str = "example/charlie-bot";

/// One test's throwaway repository, bare origin, release root, log root, artifact fixture and stub CI behavior. The
/// repository has one commit on `origin/main` and one commit off it.
pub struct World {
  pub sandbox: Sandbox,
  pub repo: PathBuf,
  pub releases: PathBuf,
  /// The stage logs' root. A preflight refusal leaves it absent.
  pub logs: PathBuf,
  pub artifact: PathBuf,
  pub runtime: PathBuf,
  /// The temporary directory the script creates its artifact directory in: this world's TMPDIR, so one test's scan
  /// never sees another test's directories.
  pub tmp: PathBuf,
  /// The commit that `origin/main` names.
  pub on_main: String,
  /// One commit on top of `on_main`.
  pub off_main: String,
  /// The variables the release script sees.
  pub env: Env,
}

/// The stub gh's answers. `runs` is the JSON array `run list --workflow ci.yml` prints, and each `jobs` entry is the
/// JSON array that `run view <id>` wraps in `{"jobs": ...}`. `runs_error`, when set, is the stderr of a ci.yml `run
/// list` that fails. `run_lists`, when non-empty, is the sequence of `run list` answers: call n answers element n,
/// and every later call answers the last element. `check_runs` holds the JSON answer of each `api` call for the check
/// runs of the commit, in call order; the last answer repeats. `check_runs_error`, when set, is the stderr of that
/// query.
pub struct GhBehavior {
  pub auth: bool,
  pub runs: String,
  pub runs_error: Option<String>,
  pub run_lists: Vec<String>,
  pub jobs: BTreeMap<String, String>,
  pub check_runs: Vec<String>,
  pub check_runs_error: Option<String>,
  /// The JSON answer of the commit's workflow-runs list, each run with its check suite id, event, status and
  /// conclusion.
  pub workflow_runs: String,
  pub download_ok: bool,
  pub artifact_dir: PathBuf,
}

impl World {
  pub fn new() -> Self {
    let sandbox = Sandbox::new();
    let repo = sandbox.dir("repo");
    let origin = sandbox.dir("origin.git");
    let scripts = sandbox.dir("repo/scripts");
    let releases = sandbox.dir("releases");
    let logs = sandbox.root().join("logs");
    let artifact = sandbox.dir("artifact");
    let runtime = sandbox.dir("runtime");
    let home = sandbox.dir("home");
    harness::copy_file(
      &harness::repo_root().join("scripts/release.sh"),
      &scripts.join("release.sh"),
    );
    // release.sh sources the host release lock, the CI-run and required-check gates and the caller gate beside itself.
    fs::create_dir(scripts.join("release")).expect("the release scripts directory");
    harness::copy_file(
      &harness::repo_root().join("scripts/home-paths.sh"),
      &scripts.join("home-paths.sh"),
    );
    harness::copy_file(
      &harness::repo_root().join("scripts/release/lock.sh"),
      &scripts.join("release/lock.sh"),
    );
    harness::copy_file(
      &harness::repo_root().join("scripts/release/required-checks.sh"),
      &scripts.join("release/required-checks.sh"),
    );
    harness::copy_file(
      &harness::repo_root().join("scripts/release/ci-run.sh"),
      &scripts.join("release/ci-run.sh"),
    );
    harness::copy_file(
      &harness::repo_root().join("scripts/release/executor.sh"),
      &scripts.join("release/executor.sh"),
    );
    // The units stage installs the commit's units, read from this repository's commit object.
    harness::copy_file(
      &harness::repo_root().join("scripts/install-slice-units.sh"),
      &scripts.join("install-slice-units.sh"),
    );
    harness::copy_file(
      &harness::repo_root().join("scripts/systemd-user.sh"),
      &scripts.join("systemd-user.sh"),
    );
    let systemd = scripts.join("systemd");
    fs::create_dir_all(&systemd).expect("the unit directory");
    for unit in fs::read_dir(harness::repo_root().join("scripts/systemd")).expect("the unit files")
    {
      let unit = unit.expect("a unit file");
      harness::copy_file(&unit.path(), &systemd.join(unit.file_name()));
    }
    fs::write(repo.join("README.md"), "release test\n").expect("the README");
    // The install stage exports the commit's served trees beside the binaries, so the commit carries each of them.
    fs::create_dir_all(repo.join("web/templates")).expect("the web template directory");
    fs::write(repo.join("web/templates/index.html"), "<html>release index</html>\n")
      .expect("the web template");
    fs::create_dir_all(repo.join("web/static")).expect("the web static directory");
    fs::write(repo.join("web/static/app.js"), "window.release = true;\n").expect("the web script");
    fs::create_dir_all(repo.join("prompts")).expect("the prompt directory");
    fs::write(repo.join("prompts/task_base.md"), "<!-- section: shared_rules -->\nrelease rules\n")
      .expect("the prompt document");
    fs::create_dir_all(repo.join("skills/plan-approval")).expect("the skill directory");
    fs::write(repo.join("skills/plan-approval/SKILL.md"), "release skill\n")
      .expect("the skill file");
    // The commit's required list is the repository's own, so the gate reads the same eight names that CI reports.
    fs::create_dir(repo.join("dev")).expect("the dev directory");
    harness::copy_file(
      &harness::repo_root().join("dev/required-checks.txt"),
      &repo.join("dev/required-checks.txt"),
    );
    // The release installs the markdown under dev/improve/ and no program beside it.
    fs::create_dir(repo.join("dev/improve")).expect("the improve directory");
    fs::write(repo.join("dev/improve/direction.md"), "release direction\n")
      .expect("the direction file");
    fs::write(repo.join("dev/improve/run-program.sh"), "#!/usr/bin/env bash\necho program\n")
      .expect("the program file");
    // The development cron prompts are the repository's own.
    for file in DEV_CRON_PROMPTS {
      let target = repo.join(file);
      fs::create_dir_all(target.parent().expect("a prompt file has a directory"))
        .expect("the prompt file's directory");
      harness::copy_file(&harness::repo_root().join(file), &target);
    }
    // The prompt files that the shipped cron defaults name are the repository's own, so the release carries each.
    for file in shipped_prompt_files() {
      let target = repo.join(&file);
      fs::create_dir_all(target.parent().expect("a prompt file has a directory"))
        .expect("the prompt file's directory");
      harness::copy_file(&harness::repo_root().join(&file), &target);
    }
    // The user manager is never touched: its reload lands in the unit-calls log beside the sandbox.
    sandbox.stub(
      "systemctl",
      "printf '%s\\t%s\\n' \"${DBUS_SESSION_BUS_ADDRESS-}\" \"$*\" >> \"$UNIT_CALLS\"\n",
    );

    let mut env = sandbox.env();
    env.remove("CHARLIEBOT_RUN_TOKEN");
    // An agent session names its server's checkout; a test that needs a runtime clone sets its own.
    env.remove("CHARLIEBOT_REPO_ROOT");
    env.remove("GIT_CONFIG_COUNT");
    env.remove("GIT_CONFIG_KEY_0");
    env.remove("GIT_CONFIG_VALUE_0");
    env.insert("GIT_CONFIG_GLOBAL".to_string(), "/dev/null".to_string());
    // The gate's poll is instant in the tests; a test that needs a wait writes check runs that change between calls.
    env.insert("RELEASE_CHECK_POLL_SECS".to_string(), "0".to_string());
    let tmp = sandbox.dir("tmp");
    env.insert("TMPDIR".to_string(), tmp.display().to_string());
    env.insert(
      "UNIT_CALLS".to_string(),
      sandbox.root().join("unit-calls.log").display().to_string(),
    );
    env.insert(
      "CHARLIEBOT_SYSTEMD_USER_DIR".to_string(),
      sandbox.dir("user-units").display().to_string(),
    );
    env.insert("XDG_RUNTIME_DIR".to_string(), runtime.display().to_string());
    env.insert("DBUS_SESSION_BUS_ADDRESS".to_string(), "disabled:".to_string());
    for (name, value) in git_identity("release-test") {
      env.insert(name, value);
    }
    // Unset ~/.gitconfig and any user identity: the commits are the fixture's own.
    env.insert("HOME".to_string(), home.display().to_string());
    git(&env, &repo, &["init", "-q", "-b", "main"]);
    git(&env, &repo, &["add", "."]);
    git(&env, &repo, &["commit", "-q", "-m", "the release commit"]);
    let on_main = git(&env, &repo, &["rev-parse", "HEAD"]);
    git(&env, &origin, &["init", "--bare", "-q"]);
    git(&env, &repo, &["remote", "add", "origin", &origin.display().to_string()]);
    git(&env, &repo, &["push", "--quiet", "origin", "main"]);
    git(&env, &repo, &["fetch", "--quiet", "origin"]);
    git(&env, &repo, &["commit", "-q", "--allow-empty", "-m", "a commit off origin/main"]);
    let off_main = git(&env, &repo, &["rev-parse", "HEAD"]);
    // The checkout sits on origin/main, as a release run requires; the off-main commit stays in the object store.
    git(&env, &repo, &["reset", "--hard", "-q", &on_main]);

    install_artifacts(&artifact);
    let gh = sandbox.bin().join("gh");
    harness::copy_file(&stub_file("gh"), &gh);
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755))
      .expect("make the gh stub executable");
    fs::create_dir(releases.join("prior")).expect("the prior release");
    symlink("prior", releases.join("current")).expect("the current link");

    env.insert("CHARLIEBOT_RELEASES_DIR".to_string(), releases.display().to_string());
    env.insert("CHARLIEBOT_RELEASE_LOG_DIR".to_string(), logs.display().to_string());
    // The host release lock lives under the sandbox, never beside the user's home.
    env.insert(
      "CHARLIEBOT_RELEASE_LOCK".to_string(),
      sandbox.root().join("release.lock").display().to_string(),
    );

    let world =
      Self { sandbox, repo, releases, logs, artifact, runtime, tmp, on_main, off_main, env };
    world.write_gh(&world.gh_defaults());
    world
  }

  /// The stub directory, first on PATH.
  pub fn bin(&self) -> &Path {
    self.sandbox.bin()
  }

  /// The defaults the stub gh answers: authenticated, the test slug, one successful push run of commit 7 with its
  /// release-build job green, every required check green on the commit, and a passing artifact download.
  pub fn gh_defaults(&self) -> GhBehavior {
    let mut jobs = BTreeMap::new();
    jobs.insert(
      "7".to_string(),
      json!([{"name": "release-build", "conclusion": "success"}]).to_string(),
    );
    GhBehavior {
      auth: true,
      runs: json!([{
        "databaseId": 7,
        "event": "push",
        "headSha": self.on_main,
        "status": "completed",
        "conclusion": "success",
      }])
      .to_string(),
      runs_error: None,
      run_lists: Vec::new(),
      jobs,
      check_runs: vec![check_runs_json(
        required_check_names()
          .iter()
          .map(|name| synthetic_check(name, "completed", Some("success")))
          .collect(),
      )],
      check_runs_error: None,
      // The commit's push run already completed, as a release's does minutes after the merge.
      workflow_runs: workflow_runs_json(&[(1, "push", "completed", Some("success"))]),
      download_ok: true,
      artifact_dir: self.artifact.clone(),
    }
  }

  /// The files the stub gh reads beside itself, written from `behavior`.
  pub fn write_gh(&self, behavior: &GhBehavior) {
    let dir = self.bin().join("gh_behavior");
    fs::create_dir_all(&dir).expect("the gh behavior directory");
    fs::write(dir.join("auth"), if behavior.auth { "1\n" } else { "0\n" })
      .expect("the auth answer");
    fs::write(dir.join("slug"), format!("{SLUG}\n")).expect("the slug answer");
    // A run-list sequence answers runs_1, runs_2, ... in call order; `runs` answers every call when no sequence was
    // given, and every call past the sequence's end otherwise.
    if behavior.run_lists.is_empty() {
      fs::write(dir.join("runs"), format!("{}\n", behavior.runs)).expect("the runs answer");
    } else {
      for (index, answer) in behavior.run_lists.iter().enumerate() {
        fs::write(dir.join(format!("runs_{}", index + 1)), format!("{answer}\n"))
          .expect("a runs answer");
      }
      if let Some(last) = behavior.run_lists.last() {
        fs::write(dir.join("runs"), format!("{last}\n")).expect("the runs answer");
      }
    }
    fs::write(dir.join("run_list_calls"), "0\n").expect("the run-list call count");
    // An empty file means the run list succeeds.
    let runs_error =
      behavior.runs_error.as_deref().map(|message| format!("{message}\n")).unwrap_or_default();
    fs::write(dir.join("runs_error"), runs_error).expect("the run list error answer");
    for (id, jobs) in &behavior.jobs {
      fs::write(dir.join(format!("jobs-{id}")), format!("{{\"jobs\": {jobs}}}\n"))
        .expect("a jobs answer");
    }
    let check_runs_error =
      behavior.check_runs_error.as_deref().map(|message| format!("{message}\n"));
    fs::write(dir.join("check_runs_error"), check_runs_error.unwrap_or_default())
      .expect("the check-run error answer");
    for (index, answer) in behavior.check_runs.iter().enumerate() {
      fs::write(dir.join(format!("check_runs_{}", index + 1)), format!("{answer}\n"))
        .expect("a check-run answer");
    }
    if let Some(last) = behavior.check_runs.last() {
      fs::write(dir.join("check_runs"), format!("{last}\n")).expect("the check-run answer");
    }
    fs::write(dir.join("actions_runs"), format!("{}\n", behavior.workflow_runs))
      .expect("the workflow-runs answer");
    fs::write(dir.join("api_calls"), "0\n").expect("the API call count");
    fs::write(dir.join("download_ok"), if behavior.download_ok { "1\n" } else { "0\n" })
      .expect("the download answer");
    fs::write(dir.join("artifact_dir"), format!("{}\n", behavior.artifact_dir.display()))
      .expect("the artifact directory answer");
  }

  /// The repository's release script run for `commit`.
  pub fn release(&self, commit: &str) -> Run {
    let mut command = harness::command("bash", &self.env);
    command.arg(self.repo.join("scripts/release.sh")).arg(commit);
    harness::run(&mut command)
  }

  /// Pushes `commit` to the fixture's bare `origin/main` branch.
  pub fn push_origin_main(&self, commit: &str) {
    let refspec = format!("{commit}:refs/heads/main");
    git(&self.env, &self.repo, &["push", "--quiet", "origin", &refspec]);
  }

  /// The refusal contract shared by the preflight refusals: exit 2, no release directory, and no log directory.
  pub fn assert_refused_and_wrote_nothing(&self, run: &Run) {
    assert_eq!(run.code, 2, "{}", run.describe());
    assert!(!self.releases.join(&self.on_main).exists(), "{}", run.describe());
    assert!(!self.logs.exists(), "the refusal wrote {}", tree(&self.logs));
  }

  /// The one stage log named `name` under the log root. A run that names its stage log wrote it there.
  pub fn stage_log(&self, name: &str) -> PathBuf {
    for entry in fs::read_dir(&self.logs).expect("the log root") {
      let log = entry.expect("a log entry").path().join(name);
      if log.is_file() {
        return log;
      }
    }
    panic!("no {name} under {}", self.logs.display());
  }

  /// Every file and directory name under the log root, at any depth.
  pub fn log_names(&self) -> Vec<String> {
    let mut names = Vec::new();
    collect_names(&self.logs, &mut names);
    names
  }

  /// The entries under this world's TMPDIR: the artifact temporary directories the script creates and removes.
  pub fn artifact_temp_entries(&self) -> Vec<String> {
    match fs::read_dir(&self.tmp) {
      Ok(entries) => entries
        .map(|entry| entry.expect("a tmp entry").file_name().into_string().expect("a name"))
        .collect(),
      Err(_) => Vec::new(),
    }
  }

  /// The target that the `current` link names.
  pub fn current_link(&self) -> PathBuf {
    fs::read_link(self.releases.join("current")).expect("the current link")
  }

  /// Whether an install's temporary directory survives under the release root.
  pub fn has_temporary_release(&self) -> bool {
    let prefix = format!(".{}.", self.on_main);
    fs::read_dir(&self.releases).expect("the release root").any(|entry| {
      entry.expect("a release entry").file_name().to_string_lossy().starts_with(&prefix)
    })
  }

  /// An installed version directory named `commit` whose install time is `installed_at`, in Unix seconds: binaries,
  /// a web/ tree, the text trees and release.log. The prune reads the install time from release.log's mtime.
  pub fn version_dir(&self, commit: &str, installed_at: u64) -> PathBuf {
    let dir = self.releases.join(commit);
    for file in VERSION_FILES {
      let path = dir.join(file);
      fs::create_dir_all(path.parent().expect("a version file has a directory"))
        .expect("a version directory");
      fs::write(path, "version file\n").expect("a version file");
    }
    symlink("charliebot-server", dir.join("charliebot-prod")).expect("the prod link");
    let time = UNIX_EPOCH + Duration::from_secs(installed_at);
    for path in [dir.join("release.log"), dir.clone()] {
      fs::File::open(path)
        .and_then(|handle| handle.set_times(fs::FileTimes::new().set_modified(time)))
        .expect("the version directory's install time");
    }
    dir
  }

  /// Points `current` at `target`, a name under the release root.
  pub fn point_current_at(&self, target: &str) {
    fs::remove_file(self.releases.join("current")).expect("the current link");
    symlink(target, self.releases.join("current")).expect("the current link");
  }
}

impl Default for World {
  fn default() -> Self {
    Self::new()
  }
}

/// The files of a fixture version directory, beside its charliebot-prod link.
const VERSION_FILES: [&str; 7] = [
  "charliebot-server",
  "charliebot",
  "web/static/app.js",
  "prompts/task_base.md",
  "skills/plan-approval/SKILL.md",
  "dev/improve/direction.md",
  "release.log",
];

/// The development cron prompts a release installs.
pub const DEV_CRON_PROMPTS: [&str; 3] = [
  "dev/cron/failure_triage.md",
  "dev/cron/failure_triage_session.md",
  "dev/cron/tenx_project/prompt.md",
];

/// The relative prompt files that `configs/cron.default.yaml` names, as paths under the repository root. A top-level
/// `prompt_file` and each step's `prompt_file` count; an absolute or `~` path does not resolve against the repository.
pub fn shipped_prompt_files() -> Vec<String> {
  let text = fs::read_to_string(harness::repo_root().join("configs/cron.default.yaml"))
    .expect("the shipped cron defaults");
  let defaults: serde_yaml::Value =
    serde_yaml::from_str(&text).expect("the shipped cron defaults parse");
  let mut files = Vec::new();
  for task in defaults["scheduled_tasks"].as_sequence().expect("the scheduled tasks") {
    files.extend(task["prompt_file"].as_str().map(str::to_string));
    for step in task["steps"].as_sequence().into_iter().flatten() {
      files.extend(step["prompt_file"].as_str().map(str::to_string));
    }
  }
  files.retain(|file| !file.starts_with('/') && !file.starts_with('~'));
  files
}

/// The required check names of this repository, read from dev/required-checks.txt: each listed name, without the
/// optional `release-only` marker.
pub fn required_check_names() -> Vec<String> {
  fs::read_to_string(harness::repo_root().join("dev/required-checks.txt"))
    .expect("the required list reads")
    .lines()
    .map(str::trim)
    .filter(|line| !line.is_empty() && !line.starts_with('#'))
    .map(|line| line.split_whitespace().next().expect("a listed line names a check").to_string())
    .collect()
}

/// One check run as the check-runs list answers it: its name, status, and conclusion (`None` while it runs), with the
/// URL of its run.
pub fn synthetic_check(name: &str, status: &str, conclusion: Option<&str>) -> serde_json::Value {
  json!({
    "name": name,
    "status": status,
    "conclusion": conclusion,
    "html_url": format!("https://github.com/{SLUG}/actions/runs/{name}"),
  })
}

/// The JSON answer of one page of the check-runs list.
pub fn check_runs_json(checks: Vec<serde_json::Value>) -> String {
  json!({"total_count": checks.len(), "check_runs": checks}).to_string()
}

/// One check run that a workflow run of check suite `suite` holds, concluded as `conclusion`.
pub fn synthetic_check_in_suite(name: &str, conclusion: &str, suite: i64) -> serde_json::Value {
  let mut check = synthetic_check(name, "completed", Some(conclusion));
  check["check_suite"] = json!({"id": suite});
  check
}

/// The JSON answer of the workflow-runs list of a commit: each run as its check suite id, its event, its status and
/// its conclusion (`None` while the run is open).
pub fn workflow_runs_json(runs: &[(i64, &str, &str, Option<&str>)]) -> String {
  let runs: Vec<serde_json::Value> = runs
    .iter()
    .enumerate()
    .map(|(index, (suite, event, status, conclusion))| {
      json!({
        "id": index + 1,
        "check_suite_id": suite,
        "event": event,
        "status": status,
        "conclusion": conclusion,
      })
    })
    .collect();
  json!({"total_count": runs.len(), "workflow_runs": runs}).to_string()
}

/// The artifact fixture: both fake binaries, executable as the CI build's are, and the checksums `sha256sum -c`
/// verifies.
fn install_artifacts(artifact: &Path) {
  let binaries = [
    (
      "charliebot",
      "#!/usr/bin/env bash\nif [ \"$1 $2 $3\" = \"disk-sweep release-logs --apply\" ]; then\n  printf 'release_logs\\t/synthetic/log\\t0\\tcandidate\\tunchanged-168h\\n'\n  exit 0\nfi\nexit 1\n",
    ),
    ("charliebot-server", "fake server binary\n"),
  ];
  let mut checksums = String::new();
  for (name, contents) in binaries {
    let binary = artifact.join(name);
    charliebot_shell_harness::write_executable(&binary, contents);
    checksums.push_str(&format!("{}  {name}\n", sha256_hex(&binary)));
  }
  fs::write(artifact.join("sha256sums.txt"), checksums).expect("the artifact checksums");
}

/// A file beside this test target, such as the gh stub.
fn stub_file(name: &str) -> PathBuf {
  Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/release/stubs").join(name)
}

/// A git command in `cwd` with the fixture's identity. A failing command fails the test.
/// Every path under `root`, for an assertion message that names what a refusal wrote.
fn tree(root: &Path) -> String {
  if !root.exists() {
    return "(nothing)".to_string();
  }
  let mut paths = Vec::new();
  collect(root, &mut paths);
  paths.join(", ")
}

fn collect(dir: &Path, paths: &mut Vec<String>) {
  for entry in fs::read_dir(dir).expect("a directory") {
    let path = entry.expect("an entry").path();
    paths.push(path.display().to_string());
    if path.is_dir() {
      collect(&path, paths);
    }
  }
}

/// Every file and directory name under `root`, at any depth, in directory order.
fn collect_names(dir: &Path, names: &mut Vec<String>) {
  if !dir.exists() {
    return;
  }
  for entry in fs::read_dir(dir).expect("a directory") {
    let path = entry.expect("an entry").path();
    names.push(path.file_name().expect("a name").to_string_lossy().into_owned());
    if path.is_dir() {
      collect_names(&path, names);
    }
  }
}
