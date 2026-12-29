//! The leak gate the improve round and the repository's git hooks run:
//! `dev/improve/github-post.sh`, the outside-round entries (`dev/improve/outside-round.sh`,
//! `dev/improve/github-post-outside-round.sh`, `dev/improve/merge-outside-round.sh`), `dev/check-skills-host-leak.sh`,
//! `dev/leak-patterns.sh` and `dev/git-hooks/`.

mod lock_claims;
mod pr_create_renames;
mod push_screenshots;
mod round_cgroup;
mod web_fixtures;

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant, SystemTime};

use charliebot_shell_harness::{self as harness, Env, Run, Sandbox};
use charliebot_tasks::web_screenshots::{WindowSize, window_sizes};
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};

use round_cgroup::RoundCgroup;
use web_fixtures::{DEMO_FILE, write_demo, write_png};

const HOME_PATH_TEXT: &str = "the notes live under /home/someone/notes";
const TAILNET_TEXT: &str = "measured on example.ts.net";
const PATTERN_TERM: &str = "fictionalmarker";
const PATTERN_FILE_COMMENT: &str = "# local leak patterns";
const CLEAN_BODY: &str = "## Evidence\nbefore 259 ms, after 130 ms (n=50).\n";
const PR_URL: &str = "https://github.com/chnlich/charlie-bot/pull/5046";
const PATCH_PREFIX: &str = "api -X PATCH repos/chnlich/charlie-bot/pulls/5046";
/// The round's `repository` fact, in the `HOST/OWNER/REPO` form that `gh --repo` takes. Every gh call of a round names it.
const ROUND_REPOSITORY: &str = "github.com/chnlich/charlie-bot";
/// The round's origin as its clone configures it, and the SSH push URL that the outside merge entry sets for its
/// landing-queue push. The entry pushes over SSH as a round does, so its preflight reads an origin of this form.
const ROUND_ORIGIN: &str = "https://github.com/chnlich/charlie-bot";
const ROUND_SSH_PUSH_URL: &str = "git@github.com:chnlich/charlie-bot.git";

fn github_post() -> PathBuf {
  harness::repo_root().join("dev/improve/github-post.sh")
}

/// The credential-carrying environment variables the scanner reads. A test environment drops each so the only
/// credential a run can hold is the one the test plants.
const CREDENTIAL_ENV_NAMES: [&str; 6] = [
  "ANTHROPIC_AUTH_TOKEN",
  "CLAUDE_CODE_OAUTH_TOKEN",
  "CHARLIEBOT_RUN_TOKEN",
  "CHARLIE_CODE_API_KEY",
  "GH_TOKEN",
  "GITHUB_TOKEN",
];

/// The environment without the credential variables: a test that plants none collects zero credential values.
fn without_credential_env(mut env: Env) -> Env {
  for name in CREDENTIAL_ENV_NAMES {
    env.remove(name);
  }
  env
}

fn leak_scanner() -> PathBuf {
  harness::repo_root().join("dev/check-skills-host-leak.sh")
}

/// The github-post environment: the `gh` stub records its calls and answers the PR's URL read,
/// the profile home carries the pattern file, and git identity and config are pinned for the pushes.
/// The stub answers the claim check's merged-pull read of an unreadable claimant from GH_MERGED_HEAD and
/// GH_MERGED_PULL, or fails it when GH_PULL_LOOKUP_FAILS is set. That read posts nothing, so the log does not record it.
fn post_env(sandbox: &Sandbox, home: &Path, gh_log: &Path) -> Env {
  sandbox.stub(
    "gh",
    &format!(
      r#"case "$*" in
  *' --jq .html_url') printf '%s\n' '{PR_URL}' ;;
  *' -f state=closed '*)
    if [[ -n $GH_PULL_LOOKUP_FAILS ]]; then printf 'HTTP 502\n' >&2; exit 1; fi
    if [[ -n $GH_MERGED_HEAD && "$*" == *" head=chnlich:$GH_MERGED_HEAD "* ]]; then
      printf '%s\t2026-01-01T00:00:00Z\n' "$GH_MERGED_PULL"
    fi
    exit 0 ;;
esac
printf '%s\n' "$*" >> "$GH_CALL_LOG"
"#
    ),
  );
  // The round's own build is first on PATH in a round, and pr-create's screenshot check runs it; the test runs the
  // stand-in for that binary, so no host's charliebot decides the test's answer.
  charliebot_stub(sandbox);
  let mut env = sandbox.env();
  env.insert("HOME".to_string(), sandbox.root().display().to_string());
  env.insert("CHARLIEBOT_HOME".to_string(), home.display().to_string());
  env.insert("GH_CALL_LOG".to_string(), gh_log.display().to_string());
  // Empty config directories: the scanner reads the host's credential files only when no directory is named.
  env.insert(
    "CLAUDE_CONFIG_DIR".to_string(),
    sandbox.dir("claude-config-unset").display().to_string(),
  );
  env.insert("CODEX_HOME".to_string(), sandbox.dir("codex-home-unset").display().to_string());
  env.insert("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string());
  env.insert("GIT_CONFIG_GLOBAL".to_string(), "/dev/null".to_string());
  for name in ["GIT_AUTHOR_NAME", "GIT_COMMITTER_NAME"] {
    env.insert(name.to_string(), "Example".to_string());
  }
  for name in ["GIT_AUTHOR_EMAIL", "GIT_COMMITTER_EMAIL"] {
    env.insert(name.to_string(), "123+example@users.noreply.github.com".to_string());
  }
  // The round's launch directory with an empty in-flight list: the runner writes that list at launch, and the claim
  // check of pr-create and pr-merge reads it.
  let launch = sandbox.dir("round-launch");
  std::fs::write(launch.join("inflight-files.txt"), "").unwrap();
  std::fs::write(launch.join("repository"), format!("{ROUND_REPOSITORY}\n")).unwrap();
  // The review's launch record names the review backend that a web page change's screenshot check reads the record by.
  std::fs::create_dir_all(launch.join("review")).unwrap();
  std::fs::write(
    launch.join("review/option.json"),
    r#"{"option": {"id": "claude-review", "type": "cc-claude"}}"#,
  )
  .unwrap();
  write_live_sessions(&launch, &["abc", LIVE_SESSION]);
  env.insert("IMPROVE_LAUNCH_DIR".to_string(), launch.display().to_string());
  // The round's direction selects pr-create's code-style rule check. A test that runs inside a round must not inherit
  // it; a test that needs a direction sets it.
  env.remove("IMPROVE_DIRECTION");
  without_credential_env(env)
}

/// The profile home with one local pattern term in its pattern file.
fn pattern_home(sandbox: &Sandbox) -> PathBuf {
  let home = sandbox.dir("charliebot-home");
  std::fs::write(
    home.join("skills_leak_patterns.local.txt"),
    format!("{PATTERN_FILE_COMMENT}\n{PATTERN_TERM}\n"),
  )
  .unwrap();
  home
}

fn run(command: &mut Command) -> Run {
  harness::run(command)
}

fn run_in(command: &mut Command, cwd: &Path) -> Run {
  command.current_dir(cwd);
  run(command)
}

fn run_with_stdin(command: &mut Command, cwd: &Path, input: &str) -> Run {
  command.current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
  let mut child = harness::spawn(command);
  child.stdin.as_mut().expect("piped stdin").write_all(input.as_bytes()).expect("write stdin");
  let output = child.wait_with_output().expect("wait for the scanner");
  Run {
    code: output.status.code().unwrap_or(-1),
    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
  }
}

/// Runs one git command against `cwd` with exactly `env`, and returns its trimmed stdout.
fn git_in(env: &Env, cwd: &Path, args: &[&str]) -> String {
  let mut command = harness::command("git", env);
  command.args(args).current_dir(cwd);
  let run = run(&mut command);
  assert_eq!(run.code, 0, "git {args:?} did not run: {}", run.describe());
  run.stdout.trim().to_string()
}

fn git(env: &Env, cwd: &Path, args: &[&str]) -> String {
  let mut command = harness::command("git", env);
  command.args(args);
  let run = run_in(&mut command, cwd);
  assert_eq!(run.code, 0, "git {args:?}: {}", run.describe());
  run.stdout.trim().to_string()
}

fn gh_log_lines(gh_log: &Path) -> Vec<String> {
  std::fs::read_to_string(gh_log).unwrap_or_default().lines().map(str::to_string).collect()
}

/// A work clone with a bare repository as origin, one commit ahead of origin/main on
/// `improve/perf/topic-slug`.
fn push_repo(sandbox: &Sandbox, env: &Env) -> PathBuf {
  push_repo_changing(sandbox, env, "change.txt", "change\n")
}

/// `push_repo`, with the topic commit writing `text` to `path` instead of `change.txt`.
fn push_repo_changing(sandbox: &Sandbox, env: &Env, path: &str, text: &str) -> PathBuf {
  let origin = sandbox.dir("origin.git");
  let clone = sandbox.dir("clone");
  git(env, sandbox.root(), &["init", "--bare", "-q", origin.to_str().unwrap()]);
  git(env, sandbox.root(), &["init", "-q", "-b", "main", clone.to_str().unwrap()]);
  git(env, &clone, &["remote", "add", "origin", origin.to_str().unwrap()]);
  std::fs::write(clone.join("seed.txt"), "seed\n").unwrap();
  git(env, &clone, &["add", "seed.txt"]);
  git(env, &clone, &["commit", "-q", "-m", "seed commit"]);
  git(env, &clone, &["push", "-q", "origin", "main"]);
  git(env, &clone, &["switch", "-c", "improve/perf/topic-slug"]);
  std::fs::create_dir_all(clone.join(path).parent().unwrap()).unwrap();
  std::fs::write(clone.join(path), text).unwrap();
  git(env, &clone, &["add", path]);
  git(env, &clone, &["commit", "-q", "-m", "topic change"]);
  clone
}

fn ls_remote(env: &Env, clone: &Path) -> String {
  git(env, clone, &["ls-remote", "origin"])
}

fn body_file(sandbox: &Sandbox, name: &str, text: &str) -> PathBuf {
  let path = sandbox.root().join(name);
  std::fs::write(&path, text).unwrap();
  path
}

// -- github-post.sh --

fn post(sandbox: &Sandbox) -> (Env, PathBuf, PathBuf) {
  let home = pattern_home(sandbox);
  let gh_log = sandbox.root().join("gh-calls.log");
  let env = post_env(sandbox, &home, &gh_log);
  (env, gh_log, home)
}

/// The third field the in-flight list writes on a claim whose path origin/main has no object at.
const ABSENT_ON_MAIN: &str = "absent-on-origin-main";

/// Writes the round's in-flight list as the runner writes it at launch: one `path<TAB>branch` line per claim, with a
/// third field on a claim whose path origin/main lacks.
fn write_inflight_list_lines(env: &Env, lines: &[String]) {
  let list: String = lines.iter().map(|line| format!("{line}\n")).collect();
  std::fs::write(Path::new(&env["IMPROVE_LAUNCH_DIR"]).join("inflight-files.txt"), list).unwrap();
}

/// Writes the round's in-flight list for claims on paths that origin/main has: `path<TAB>branch` per claimed path.
fn write_inflight_list(env: &Env, claims: &[(&str, &str)]) {
  let lines: Vec<String> =
    claims.iter().map(|(path, branch)| format!("{path}\t{branch}")).collect();
  write_inflight_list_lines(env, &lines);
}

/// Writes `claims` as the in-flight list of the claim directory `dir`: `path<TAB>branch` per claim.
fn write_claims_into(dir: &Path, claims: &[(&str, &str)]) {
  let list: String = claims.iter().map(|(path, branch)| format!("{path}\t{branch}\n")).collect();
  write_claim_dir(dir, &list);
}

/// The lowercase hex sha256 of `text`, as a claim directory's record names a list.
fn sha256_hex(text: &str) -> String {
  Sha256::digest(text.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Writes `dir` as the claim directory that merge-outside-round-fresh.sh sends for an in-flight list: the list, its
/// repository fact, the local-only directory and the record of the list's sha256.
fn write_claim_dir(dir: &Path, list: &str) {
  std::fs::create_dir_all(dir.join("local-only")).unwrap();
  std::fs::write(dir.join("inflight-files.txt"), list).unwrap();
  std::fs::write(dir.join("repository"), format!("{ROUND_REPOSITORY}\n")).unwrap();
  let record = format!("sha256 {}\nbuilt 2026-12-10T10:00:00Z\n", sha256_hex(list));
  std::fs::write(dir.join("inflight-files.record"), record).unwrap();
}

#[test]
#[ignore = "integration"]
fn a_pr_comment_refuses_a_home_path() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let body = body_file(&sandbox, "body.md", &format!("## Evidence\n{HOME_PATH_TEXT}\n"));
  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["pr-comment", "--body-file"]).arg(&body).arg("123");
  let run = run_in(&mut command, sandbox.root());
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("body"), "{}", run.stderr);
  assert!(gh_log_lines(&gh_log).is_empty());
}

#[test]
#[ignore = "integration"]
fn a_pr_comment_refuses_a_tailnet_host() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let body = body_file(&sandbox, "body.md", &format!("## Evidence\n{TAILNET_TEXT}\n"));
  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["pr-comment", "--body-file"]).arg(&body).arg("123");
  let run = run_in(&mut command, sandbox.root());
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(gh_log_lines(&gh_log).is_empty());
}

#[test]
#[ignore = "integration"]
fn a_pr_comment_refuses_a_pattern_file_term() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let body = body_file(&sandbox, "body.md", &format!("## Evidence\nthe {PATTERN_TERM} value\n"));
  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["pr-comment", "--body-file"]).arg(&body).arg("123");
  let run = run_in(&mut command, sandbox.root());
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(gh_log_lines(&gh_log).is_empty());
}

#[test]
#[ignore = "integration"]
fn a_pr_comment_sends_a_clean_body() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["pr-comment", "--body-file"]).arg(&body).arg("123");
  let run = run_in(&mut command, sandbox.root());
  assert_eq!(run.code, 0, "{}", run.describe());
  let lines = gh_log_lines(&gh_log);
  assert_eq!(lines.len(), 1, "{lines:?}");
  assert!(lines[0].contains("pr comment"), "{}", lines[0]);
  assert!(lines[0].contains("123"), "{}", lines[0]);
  assert!(lines[0].contains(&format!("--repo {ROUND_REPOSITORY}")), "{}", lines[0]);
}

/// Outside a round no origin fact names the repository, so a comment that names no `--repo` refuses before gh runs.
/// Without the refusal, gh would read the repository of the working directory.
#[test]
#[ignore = "integration"]
fn a_pr_comment_outside_a_round_refuses_before_gh_when_it_names_no_repository() {
  let sandbox = Sandbox::new();
  let (mut env, gh_log, _home) = post(&sandbox);
  env.remove("IMPROVE_LAUNCH_DIR");
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["pr-comment", "--body-file"]).arg(&body).arg("123");
  let run = run_in(&mut command, sandbox.root());
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(gh_log_lines(&gh_log).is_empty(), "nothing may be sent:\n{}", run.describe());
}

/// A pr-comment names its pull request. Without a number, gh pr view with --repo cannot infer the PR from the current
/// branch, so the call refuses before any gh call: a plain comment and a verdict alike.
#[test]
#[ignore = "integration"]
fn a_pr_comment_without_a_pr_number_refuses_before_gh() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["pr-comment", "--body-file"]).arg(&body);
  let run = run_in(&mut command, sandbox.root());
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("without a PR number"), "{}", run.describe());
  assert!(
    run.stderr.contains("github-post.sh pr-comment"),
    "the usage line is not named: {}",
    run.describe()
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "a refused comment reached gh: {}", run.describe());

  let review = body_file(&sandbox, "review.md", CLEAN_REVIEW);
  let head = "0123456789abcdef0123456789abcdef01234567";
  let mut verdict = harness::command("bash", &env);
  verdict
    .arg(github_post())
    .args(["pr-comment", "--verdict-head", head, "--body-file"])
    .arg(&review);
  let run = run_in(&mut verdict, sandbox.root());
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("without a PR number"), "{}", run.describe());
  assert!(gh_log_lines(&gh_log).is_empty(), "a refused verdict reached gh: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_missing_pattern_file_exits_2() {
  let sandbox = Sandbox::new();
  let (env, gh_log, home) = post(&sandbox);
  std::fs::remove_file(home.join("skills_leak_patterns.local.txt")).unwrap();
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["pr-comment", "--body-file"]).arg(&body).arg("123");
  let run = run_in(&mut command, sandbox.root());
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(gh_log_lines(&gh_log).is_empty());
}

#[test]
#[ignore = "integration"]
fn a_pr_create_checks_title_and_body() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let clone = push_repo(&sandbox, &env);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);

  let mut command = harness::command("bash", &env);
  command
    .arg(github_post())
    .args(["pr-create", "--title"])
    .arg(format!("fix {HOME_PATH_TEXT}"))
    .args(["--body-file"])
    .arg(&body)
    .args(["--base", "main"]);
  let run = run_in(&mut command, &clone);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("title"), "{}", run.stderr);
  assert!(gh_log_lines(&gh_log).is_empty());

  // Without --head, pr-create takes the current branch, as gh does.
  let mut command = harness::command("bash", &env);
  command
    .arg(github_post())
    .args(["pr-create", "--title", "clean topic", "--body-file"])
    .arg(&body)
    .args(["--base", "main"]);
  let run = run_in(&mut command, &clone);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(gh_log_lines(&gh_log)[0].contains("pr create"), "{}", gh_log_lines(&gh_log)[0]);
}

/// A web page change's body names its demo by file name, so an absolute path in the body is a leak the scanner refuses
/// before the PR exists.
#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_an_absolute_path_in_the_body() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let clone = push_repo(&sandbox, &env);
  let body = body_file(&sandbox, "body.md", &format!("{CLEAN_BODY}Demo: {HOME_PATH_TEXT}\n"));
  let run = pr_create(&env, &clone, &body);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("Built-in pattern matches"), "{}", run.stderr);
  assert!(run.stderr.contains("hit in body"), "{}", run.stderr);
  assert!(gh_log_lines(&gh_log).is_empty(), "no refused body created a pull request");
}

#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_an_existing_claimed_path_and_allows_own_and_absent_claims() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let work = push_repo(&sandbox, &env);
  // The topic also edits seed.txt, which origin/main has. change.txt, the topic's other path, is not on origin/main.
  std::fs::write(work.join("seed.txt"), "seed, edited\n").unwrap();
  git(&env, &work, &["commit", "-q", "-am", "edit the seed"]);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  let create = |env: &Env| {
    let mut command = harness::command("bash", env);
    command
      .arg(github_post())
      .args(["pr-create", "--title", "clean topic", "--body-file"])
      .arg(&body);
    command.args(["--base", "main", "--head", HEAD_BRANCH]);
    run_in(&mut command, &work)
  };

  write_inflight_list(&env, &[("seed.txt", OTHER_CLAIMANT)]);
  let run = create(&env);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| line.contains("seed.txt") && line.contains(OTHER_CLAIMANT)),
    "{}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");

  write_inflight_list_lines(&env, &[format!("change.txt\t{OTHER_CLAIMANT}\t{ABSENT_ON_MAIN}")]);
  let run = create(&env);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(gh_log_lines(&gh_log)[0].contains("pr create"), "{}", gh_log_lines(&gh_log)[0]);

  write_inflight_list(&env, &[("seed.txt", HEAD_BRANCH), ("docs/unrelated.md", OTHER_CLAIMANT)]);
  let run = create(&env);
  assert_eq!(run.code, 0, "{}", run.describe());
  let creates = gh_log_lines(&gh_log).iter().filter(|line| line.contains("pr create")).count();
  assert_eq!(creates, 2, "{}", run.describe());
}

// -- claims that a three-way merge tests --

/// Writes `path` in `clone` as ten lines `line N`, with the line `edited` replaced by its text.
fn write_numbered(clone: &Path, path: &str, edited: Option<(usize, &str)>) {
  let text: String = (1..=10)
    .map(|line| match edited {
      Some((at, text)) if at == line => format!("{text}\n"),
      _ => format!("line {line}\n"),
    })
    .collect();
  std::fs::create_dir_all(clone.join(path).parent().unwrap()).unwrap();
  std::fs::write(clone.join(path), text).unwrap();
}

/// Replaces line `at` of `path` in `clone` with `text` and keeps the file's other lines, so an edit made after another
/// one keeps that edit.
fn edit_numbered(clone: &Path, path: &str, at: usize, text: &str) {
  let file = clone.join(path);
  let edited: String = std::fs::read_to_string(&file)
    .unwrap()
    .lines()
    .enumerate()
    .map(|(index, line)| if index + 1 == at { format!("{text}\n") } else { format!("{line}\n") })
    .collect();
  std::fs::write(file, edited).unwrap();
}

/// A work clone whose origin/main holds `path` as ten numbered lines. The claimant branch on origin edits line
/// `claim_line`, and the topic branch, HEAD_BRANCH, edits line `topic_line`: each branch is one commit ahead of main.
fn claim_repo(
  sandbox: &Sandbox,
  env: &Env,
  path: &str,
  claim_line: usize,
  topic_line: usize,
) -> PathBuf {
  claim_repo_with_main_edit(sandbox, env, path, claim_line, None, topic_line)
}

/// `claim_repo`, with origin/main also edited at `main_edit` after the claimant branched, so the claimant already
/// conflicts with main on that line. The topic branch starts from the edited main, so the head carries main's edit.
fn claim_repo_with_main_edit(
  sandbox: &Sandbox,
  env: &Env,
  path: &str,
  claim_line: usize,
  main_edit: Option<(usize, &str)>,
  topic_line: usize,
) -> PathBuf {
  let origin = sandbox.dir("origin.git");
  let clone = sandbox.dir("clone");
  git(env, sandbox.root(), &["init", "--bare", "-q", origin.to_str().unwrap()]);
  git(env, sandbox.root(), &["init", "-q", "-b", "main", clone.to_str().unwrap()]);
  git(env, &clone, &["remote", "add", "origin", origin.to_str().unwrap()]);
  write_numbered(&clone, path, None);
  git(env, &clone, &["add", path]);
  git(env, &clone, &["commit", "-q", "-m", "numbered lines"]);
  git(env, &clone, &["push", "-q", "origin", "main"]);
  git(env, &clone, &["switch", "-q", "-c", OTHER_CLAIMANT]);
  write_numbered(&clone, path, Some((claim_line, "claimant edit")));
  git(env, &clone, &["commit", "-q", "-am", "claimant edit"]);
  git(env, &clone, &["push", "-q", "origin", OTHER_CLAIMANT]);
  git(env, &clone, &["switch", "-q", "main"]);
  if let Some((line, text)) = main_edit {
    write_numbered(&clone, path, Some((line, text)));
    git(env, &clone, &["commit", "-q", "-am", "main edit"]);
    git(env, &clone, &["push", "-q", "origin", "main"]);
  }
  git(env, &clone, &["switch", "-q", "-c", HEAD_BRANCH]);
  edit_numbered(&clone, path, topic_line, "topic edit");
  git(env, &clone, &["commit", "-q", "-am", "topic edit"]);
  clone
}

#[test]
#[ignore = "integration"]
fn a_pr_create_passes_a_claim_whose_merge_with_the_diff_is_clean_and_names_it() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let clone = claim_repo(&sandbox, &env, "seed.txt", 1, 10);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  write_inflight_list(&env, &[("seed.txt", OTHER_CLAIMANT)]);

  let run = pr_create(&env, &clone, &body);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| line.contains("claim passed")
      && line.contains("seed.txt")
      && line.contains(OTHER_CLAIMANT)),
    "the passed claim names its path and branch: {}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log)[0].contains("pr create"), "{}", gh_log_lines(&gh_log)[0]);
}

#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_a_claim_whose_merge_with_the_diff_conflicts() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let clone = claim_repo(&sandbox, &env, "seed.txt", 5, 5);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  write_inflight_list(&env, &[("seed.txt", OTHER_CLAIMANT)]);

  let run = pr_create(&env, &clone, &body);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| line.contains("seed.txt")
      && line.contains(OTHER_CLAIMANT)
      && line.contains("conflicts")),
    "the refusal names the path, the claimant and the conflict: {}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");
}

#[test]
#[ignore = "integration"]
fn a_pr_create_passes_a_claim_already_in_conflict_with_main_when_the_round_adds_no_conflict_and_names_it_stale()
 {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  // origin/main edits line 1, which the claimant edits too, so the claimant conflicts with main there. The topic
  // edits line 10, a different region, so the round's merge holds the same conflict and nothing new.
  let clone = claim_repo_with_main_edit(&sandbox, &env, "seed.txt", 1, Some((1, "main edit")), 10);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  write_inflight_list(&env, &[("seed.txt", OTHER_CLAIMANT)]);

  let run = pr_create(&env, &clone, &body);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| {
      line.contains("claim passed")
        && line.contains("stale")
        && line.contains("rebase")
        && line.contains("seed.txt")
        && line.contains(OTHER_CLAIMANT)
    }),
    "the passed claim names its path, its claimant and the stale rebase: {}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log)[0].contains("pr create"), "{}", gh_log_lines(&gh_log)[0]);
}

#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_a_claim_already_in_conflict_with_main_when_the_round_changes_that_region() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  // origin/main and the topic both edit line 1, where the claimant edits too: the round adds a conflict region that
  // origin/main's merge does not have, so the claim refuses although it already conflicts with main.
  let clone = claim_repo_with_main_edit(&sandbox, &env, "seed.txt", 1, Some((1, "main edit")), 1);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  write_inflight_list(&env, &[("seed.txt", OTHER_CLAIMANT)]);

  let run = pr_create(&env, &clone, &body);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| line.contains("seed.txt")
      && line.contains(OTHER_CLAIMANT)
      && line.contains("conflicts")),
    "the refusal names the path, the claimant and the conflict: {}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");
}

#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_a_new_conflict_region_with_text_matching_an_existing_region() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let clone = claim_repo_with_main_edit(&sandbox, &env, "seed.txt", 1, Some((1, "main edit")), 10);
  // Add the same claimant edit at line 10, then make the round conflict with it using the same text as line 1's
  // existing conflict. The second region is new even though its text matches the first region exactly.
  git(&env, &clone, &["switch", "-q", OTHER_CLAIMANT]);
  edit_numbered(&clone, "seed.txt", 10, "claimant edit");
  git(&env, &clone, &["commit", "-q", "-am", "claimant second edit"]);
  git(&env, &clone, &["push", "-q", "origin", OTHER_CLAIMANT]);
  git(&env, &clone, &["switch", "-q", HEAD_BRANCH]);
  edit_numbered(&clone, "seed.txt", 10, "main edit");
  git(&env, &clone, &["commit", "-q", "-am", "topic conflict"]);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  write_inflight_list(&env, &[("seed.txt", OTHER_CLAIMANT)]);

  let run = pr_create(&env, &clone, &body);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| line.contains("seed.txt")
      && line.contains(OTHER_CLAIMANT)
      && line.contains("conflicts")),
    "the refusal names the path, the claimant and the added conflict: {}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");
}

#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_a_claim_whose_claimant_branch_origin_lacks_and_names_the_cause() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let clone = claim_repo(&sandbox, &env, "seed.txt", 1, 10);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  const UNPUSHED: &str = "charliebot/task-not-pushed";
  write_inflight_list(&env, &[("seed.txt", UNPUSHED)]);

  let run = pr_create(&env, &clone, &body);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| {
      line.contains("seed.txt")
        && line.contains(UNPUSHED)
        && line.contains("cannot read the claimant ref")
    }),
    "the refusal names the path, the claimant and the cause: {}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");
}

/// The clone of `claim_repo` whose claimant branch origin has deleted after the claimant was merged, and the in-flight
/// list that claims seed.txt for it. The caller sets the stub's answer to the merged-pull read.
fn deleted_claimant_repo(sandbox: &Sandbox, env: &Env) -> PathBuf {
  let clone = claim_repo(sandbox, env, "seed.txt", 1, 10);
  git(env, &clone, &["push", "-q", "origin", "--delete", OTHER_CLAIMANT]);
  write_inflight_list(env, &[("seed.txt", OTHER_CLAIMANT)]);
  clone
}

#[test]
#[ignore = "integration"]
fn a_pr_create_releases_an_unreadable_claimant_whose_pull_request_merged_and_names_it() {
  let sandbox = Sandbox::new();
  let (mut env, gh_log, _home) = post(&sandbox);
  let clone = deleted_claimant_repo(&sandbox, &env);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  env.insert("GH_MERGED_HEAD".to_string(), OTHER_CLAIMANT.to_string());
  env.insert("GH_MERGED_PULL".to_string(), "5909".to_string());

  let run = pr_create(&env, &clone, &body);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| {
      line.contains("claim released")
        && line.contains("seed.txt")
        && line.contains(OTHER_CLAIMANT)
        && line.contains("pull request #5909")
    }),
    "the released claim names its path, its branch and the merged pull request: {}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log)[0].contains("pr create"), "{}", gh_log_lines(&gh_log)[0]);
}

#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_an_unreadable_claimant_when_the_merged_pull_request_has_another_head() {
  let sandbox = Sandbox::new();
  let (mut env, gh_log, _home) = post(&sandbox);
  let clone = deleted_claimant_repo(&sandbox, &env);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  env.insert("GH_MERGED_HEAD".to_string(), OTHER_CLAIMANT_TWO.to_string());
  env.insert("GH_MERGED_PULL".to_string(), "5909".to_string());

  let run = pr_create(&env, &clone, &body);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| {
      line.contains("seed.txt")
        && line.contains(OTHER_CLAIMANT)
        && line.contains("cannot read the claimant ref")
        && line.contains("no merged pull request has head")
    }),
    "the refusal names the path, the claimant and that no merge fact exists: {}",
    run.stderr
  );
  assert!(!run.stderr.contains("claim released"), "{}", run.stderr);
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");
}

#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_an_unreadable_claimant_when_the_pull_request_read_fails() {
  let sandbox = Sandbox::new();
  let (mut env, gh_log, _home) = post(&sandbox);
  let clone = deleted_claimant_repo(&sandbox, &env);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  env.insert("GH_MERGED_HEAD".to_string(), OTHER_CLAIMANT.to_string());
  env.insert("GH_MERGED_PULL".to_string(), "5909".to_string());
  env.insert("GH_PULL_LOOKUP_FAILS".to_string(), "1".to_string());

  let run = pr_create(&env, &clone, &body);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| {
      line.contains(OTHER_CLAIMANT)
        && line.contains("cannot read the pull requests with head")
        && line.contains("HTTP 502")
    }),
    "a failed read names its cause and refuses, so an unknown result never passes: {}",
    run.stderr
  );
  assert!(!run.stderr.contains("claim released"), "{}", run.stderr);
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");
}

#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_work_origin_does_not_carry_even_when_the_claimant_branch_merges_clean() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let clone = claim_repo(&sandbox, &env, "seed.txt", 1, 10);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  write_inflight_list_lines(&env, &[format!("seed.txt\t{OTHER_CLAIMANT}\tlocal-only")]);

  let run = pr_create(&env, &clone, &body);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| {
      line.contains("seed.txt") && line.contains(OTHER_CLAIMANT) && line.contains("not on origin")
    }),
    "the refusal names the path, the claimant and that origin lacks the work: {}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");
}

// -- claims of a commit that origin does not carry --

/// The in-flight list line of a `local-only` claim on a committed path: the claimant's commit is the fourth field.
fn local_only_line(path: &str, commit: &str) -> String {
  format!("{path}\t{OTHER_CLAIMANT}\tlocal-only\t{commit}")
}

/// The launch's pack writer: it sources the kit's list writer and runs its pack function, `bundle_local_tip`, in the
/// claimant's agent checkout. Arguments: the list writer, the pack directory, the agent checkout and the commit.
const PACK_WRITER: &str = r#"source "$1"
main_ref=refs/improve/inflight/test
INFLIGHT_LOCAL_ONLY_DIR=$2
bundle_local_tip "$3" "$4""#;

/// Writes the launch's pack of `commit` into the round's `local-only/` directory. The pack holds the objects that origin
/// lacks of the commit: origin/main is the launch's base, and origin's refs are the boundary.
fn write_launch_pack(env: &Env, agent: &Path, commit: &str) -> PathBuf {
  let local_only = Path::new(&env["IMPROVE_LAUNCH_DIR"]).join("local-only");
  std::fs::create_dir_all(&local_only).unwrap();
  let mut command = harness::command("bash", env);
  command
    .args(["-c", PACK_WRITER, "launch-pack"])
    .arg(harness::repo_root().join("dev/improve/inflight-files.sh"))
    .arg(&local_only)
    .arg(agent)
    .arg(commit);
  let run = run_in(&mut command, agent);
  assert_eq!(run.code, 0, "the launch's pack of {commit} was not written: {}", run.describe());
  local_only.join(format!("{commit}.pack"))
}

/// A round clone and the claimant's agent checkout for a claimant commit that origin lacks. origin/main holds `path` as
/// ten numbered lines. The claimant branch lives in the agent checkout: when `pushed_line` is set, its first commit,
/// which edits that line, is pushed to origin; its unpushed commit edits `claim_line`. The round clone fetches origin's
/// main only, as the improve host's clone does, and its topic, HEAD_BRANCH, edits `topic_line`.
struct LocalClaim {
  round: PathBuf,
  agent: PathBuf,
  commit: String,
}

fn local_claim_repo(
  sandbox: &Sandbox,
  env: &Env,
  path: &str,
  claim_line: usize,
  topic_line: usize,
  pushed_line: Option<usize>,
) -> LocalClaim {
  let origin = sandbox.dir("origin.git");
  let agent = sandbox.dir("agent");
  let round = sandbox.dir("round");
  git(env, sandbox.root(), &["init", "--bare", "-q", origin.to_str().unwrap()]);
  git(env, sandbox.root(), &["init", "-q", "-b", "main", agent.to_str().unwrap()]);
  git(env, &agent, &["remote", "add", "origin", origin.to_str().unwrap()]);
  write_numbered(&agent, path, None);
  git(env, &agent, &["add", path]);
  git(env, &agent, &["commit", "-q", "-m", "numbered lines"]);
  git(env, &agent, &["push", "-q", "origin", "main"]);
  git(env, &agent, &["switch", "-q", "-c", OTHER_CLAIMANT]);
  if let Some(line) = pushed_line {
    edit_numbered(&agent, path, line, "pushed claimant edit");
    git(env, &agent, &["commit", "-q", "-am", "pushed claimant edit"]);
    git(env, &agent, &["push", "-q", "origin", OTHER_CLAIMANT]);
  }
  edit_numbered(&agent, path, claim_line, "claimant edit");
  git(env, &agent, &["commit", "-q", "-am", "unpushed claimant edit"]);
  let commit = git(env, &agent, &["rev-parse", "HEAD"]);
  git(env, &agent, &["switch", "-q", "main"]);
  git(env, &agent, &["update-ref", "refs/improve/inflight/test", "origin/main"]);
  git(env, &round, &["init", "-q"]);
  git(env, &round, &["remote", "add", "origin", origin.to_str().unwrap()]);
  git(env, &round, &["fetch", "-q", "--no-tags", "origin", "main"]);
  git(env, &round, &["switch", "-q", "-c", HEAD_BRANCH, "origin/main"]);
  edit_numbered(&round, path, topic_line, "topic edit");
  git(env, &round, &["commit", "-q", "-am", "topic edit"]);
  LocalClaim { round, agent, commit }
}

#[test]
#[ignore = "integration"]
fn a_pr_create_passes_a_local_only_claim_whose_merge_with_the_diff_is_clean_and_names_it() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let claim = local_claim_repo(&sandbox, &env, "seed.txt", 1, 10, None);
  write_launch_pack(&env, &claim.agent, &claim.commit);
  write_inflight_list_lines(&env, &[local_only_line("seed.txt", &claim.commit)]);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);

  let run = pr_create(&env, &claim.round, &body);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| line.contains("claim passed")
      && line.contains("seed.txt")
      && line.contains(OTHER_CLAIMANT)),
    "the passed local-only claim names its path and claimant: {}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log)[0].contains("pr create"), "{}", gh_log_lines(&gh_log)[0]);
}

#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_a_local_only_claim_whose_merge_with_the_diff_conflicts_and_origin_main_does_not()
 {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let claim = local_claim_repo(&sandbox, &env, "seed.txt", 5, 5, None);
  write_launch_pack(&env, &claim.agent, &claim.commit);
  write_inflight_list_lines(&env, &[local_only_line("seed.txt", &claim.commit)]);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);

  let run = pr_create(&env, &claim.round, &body);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| line.contains("seed.txt")
      && line.contains(OTHER_CLAIMANT)
      && line.contains("conflicts")),
    "the refusal names the path, the claimant and the conflict: {}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");
}

#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_a_local_only_claim_whose_pack_did_not_arrive_and_names_the_missing_objects()
{
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let claim = local_claim_repo(&sandbox, &env, "seed.txt", 1, 10, None);
  write_inflight_list_lines(&env, &[local_only_line("seed.txt", &claim.commit)]);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);

  let run = pr_create(&env, &claim.round, &body);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| {
      line.contains("seed.txt")
        && line.contains(OTHER_CLAIMANT)
        && line.contains("did not arrive")
        && line.contains(&claim.commit)
    }),
    "the refusal names the path, the claimant and the missing objects of the commit: {}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");
}

#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_a_local_only_claim_whose_pack_does_not_carry_its_commit() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let claim = local_claim_repo(&sandbox, &env, "seed.txt", 1, 10, None);
  let pack = write_launch_pack(&env, &claim.agent, &claim.commit);
  // The list names a commit that no object of the pack holds: the claimant's pack under another commit's name.
  const UNREADABLE: &str = "0123456789abcdef0123456789abcdef01234567";
  std::fs::copy(&pack, pack.with_file_name(format!("{UNREADABLE}.pack"))).unwrap();
  write_inflight_list_lines(&env, &[local_only_line("seed.txt", UNREADABLE)]);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);

  let run = pr_create(&env, &claim.round, &body);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| {
      line.contains("seed.txt")
        && line.contains(OTHER_CLAIMANT)
        && line.contains("does not carry claimant commit")
    }),
    "the refusal names the path, the claimant and the unreadable commit: {}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");
}

#[test]
#[ignore = "integration"]
fn a_pr_create_tests_a_local_only_claim_on_its_unpushed_commit_not_on_the_pushed_claimant_commit() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  // The claimant pushed an edit to line 1, then made an unpushed edit to line 5. The round edits line 5, which only the
  // unpushed commit changes. Lines 1 and 5 are apart, because git's merge counts edits on adjacent lines as a conflict:
  // the pushed edit merges clean with the round, so the refusal shows the test ran on the unpushed commit, and that the
  // pack's boundary was fetched.
  let claim = local_claim_repo(&sandbox, &env, "seed.txt", 5, 5, Some(1));
  write_launch_pack(&env, &claim.agent, &claim.commit);
  write_inflight_list_lines(&env, &[local_only_line("seed.txt", &claim.commit)]);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);

  let run = pr_create(&env, &claim.round, &body);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| line.contains("seed.txt")
      && line.contains(OTHER_CLAIMANT)
      && line.contains("conflicts")),
    "the refusal names the path, the claimant and the conflict with the unpushed commit: {}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");
}

// -- github-post.sh pr-create of moved code --

/// A work clone whose topic renames `tools/old_name.sh`. The base names the old path at `docs/index.md` line 3 and at
/// `tests/fixtures/captured.txt` line 2, a captured reply that keeps its old text.
fn rename_repo(sandbox: &Sandbox, env: &Env) -> PathBuf {
  let origin = sandbox.dir("origin.git");
  let clone = sandbox.dir("clone");
  git(env, sandbox.root(), &["init", "--bare", "-q", origin.to_str().unwrap()]);
  git(env, sandbox.root(), &["init", "-q", "-b", "main", clone.to_str().unwrap()]);
  git(env, &clone, &["remote", "add", "origin", origin.to_str().unwrap()]);
  std::fs::create_dir_all(clone.join("tools")).unwrap();
  std::fs::create_dir_all(clone.join("docs")).unwrap();
  std::fs::create_dir_all(clone.join("tests/fixtures")).unwrap();
  std::fs::write(clone.join("tools/old_name.sh"), "echo old\n").unwrap();
  std::fs::write(clone.join("docs/index.md"), "# Index\n\nThe script is tools/old_name.sh here.\n")
    .unwrap();
  std::fs::write(clone.join("tests/fixtures/captured.txt"), "header\nrun tools/old_name.sh\n")
    .unwrap();
  git(env, &clone, &["add", "-A"]);
  git(env, &clone, &["commit", "-q", "-m", "seed commit"]);
  git(env, &clone, &["push", "-q", "origin", "main"]);
  git(env, &clone, &["switch", "-c", HEAD_BRANCH]);
  git(env, &clone, &["mv", "tools/old_name.sh", "tools/new_name.sh"]);
  git(env, &clone, &["commit", "-q", "-m", "rename the script"]);
  clone
}

/// Commits the topic's reference update in `docs/index.md`, the one reference the base names outside recorded data.
fn point_docs_at_new_name(env: &Env, clone: &Path) {
  std::fs::write(clone.join("docs/index.md"), "# Index\n\nThe script is tools/new_name.sh here.\n")
    .unwrap();
  git(env, clone, &["commit", "-q", "-am", "point the docs at the new name"]);
}

#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_a_renamed_path_the_tree_still_names_until_the_reference_moves() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let clone = rename_repo(&sandbox, &env);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);

  let run = pr_create(&env, &clone, &body);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("docs/index.md:3"), "{}", run.stderr);
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");

  // The base's captured reply also names the old path, so the body names that recorded line as well.
  point_docs_at_new_name(&env, &clone);
  let named =
    body_file(&sandbox, "named.md", &format!("{CLEAN_BODY}Left: tests/fixtures/captured.txt:2\n"));
  let run = pr_create(&env, &clone, &named);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(gh_log_lines(&gh_log)[0].contains("pr create"), "{}", gh_log_lines(&gh_log)[0]);
}

#[test]
#[ignore = "integration"]
fn a_pr_create_accepts_a_recorded_line_that_keeps_its_old_name_only_when_the_body_names_it() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let clone = rename_repo(&sandbox, &env);
  point_docs_at_new_name(&env, &clone);

  let unnamed = body_file(&sandbox, "unnamed.md", CLEAN_BODY);
  let run = pr_create(&env, &clone, &unnamed);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("tests/fixtures/captured.txt:2"), "{}", run.stderr);
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");

  let named =
    body_file(&sandbox, "named.md", &format!("{CLEAN_BODY}Left: tests/fixtures/captured.txt:2\n"));
  let run = pr_create(&env, &clone, &named);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(gh_log_lines(&gh_log)[0].contains("pr create"), "{}", gh_log_lines(&gh_log)[0]);
}

#[test]
#[ignore = "integration"]
fn a_reference_file_that_another_branch_claims_still_blocks_its_update() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let clone = rename_repo(&sandbox, &env);
  point_docs_at_new_name(&env, &clone);
  let body =
    body_file(&sandbox, "body.md", &format!("{CLEAN_BODY}Left: tests/fixtures/captured.txt:2\n"));

  write_inflight_list(&env, &[("docs/index.md", OTHER_CLAIMANT)]);
  let run = pr_create(&env, &clone, &body);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| line.contains("docs/index.md") && line.contains(OTHER_CLAIMANT)),
    "{}",
    run.stderr
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");

  write_inflight_list(&env, &[]);
  let run = pr_create(&env, &clone, &body);
  assert_eq!(run.code, 0, "{}", run.describe());
}

// -- github-post.sh pr-create of the code-style direction --

/// The pinned JavaScript guide of the kit, as a rule line names it.
const JS_GUIDE: &str = "google-styleguide/jsguide.md";
const RUST_GUIDE: &str = "google-styleguide/rustguide.md";

/// The lines of the pinned JavaScript guide.
fn js_guide_lines() -> Vec<String> {
  let path = harness::repo_root().join("dev/improve").join(JS_GUIDE);
  let text =
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
  text.lines().map(str::to_string).collect()
}

/// The pinned Rust guide of the kit, as a rule line names it.
fn rust_guide_lines() -> Vec<String> {
  let path = harness::repo_root().join("dev/improve").join(RUST_GUIDE);
  let text =
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
  text.lines().map(str::to_string).collect()
}

/// The 1-based line of the first guide line that contains `needle`.
fn js_guide_line(lines: &[String], needle: &str) -> usize {
  lines
    .iter()
    .position(|line| line.contains(needle))
    .expect("the pinned JavaScript guide holds the rule")
    + 1
}

/// A single-line rule of the pinned JavaScript guide: its 1-based line and its words.
fn js_rule() -> (usize, String) {
  let lines = js_guide_lines();
  let words = "Each statement is followed by a line-break.";
  let line = js_guide_line(&lines, words);
  assert_eq!(lines[line - 1].trim(), words, "the rule's words are the whole cited line");
  (line, words.to_string())
}

/// A single-line rule of the pinned Rust guide: its 1-based line and its words.
fn rust_rule() -> (usize, String) {
  let lines = rust_guide_lines();
  let words = "Prefer unique ownership and borrowing over `Rc` and `Arc` for managing memory.";
  let line = lines
    .iter()
    .position(|line| line.contains(words))
    .expect("the pinned Rust guide holds the rule")
    + 1;
  assert_eq!(lines[line - 1].trim(), words, "the rule's words are the whole cited line");
  (line, words.to_string())
}

/// A rule that spans two lines of the pinned JavaScript guide: its line range and its words.
fn js_rule_span() -> (usize, usize, String) {
  let lines = js_guide_lines();
  let first = js_guide_line(&lines, "Every statement must be terminated with a semicolon.");
  let last = js_guide_line(&lines, "semicolon insertion is forbidden.");
  assert!(first < last, "the span runs forward");
  let words = lines[first - 1..last].iter().map(|line| line.trim()).collect::<Vec<_>>().join(" ");
  (first, last, words)
}

/// One rule line that cites `line` of the pinned JavaScript guide and quotes `quote`.
fn js_rule_citation(line: usize, quote: &str) -> String {
  format!("Rule: {JS_GUIDE}:{line} \"{quote}\"")
}

/// One rule line that cites `line` of the pinned Rust guide and quotes `quote`.
fn rust_rule_citation(line: usize, quote: &str) -> String {
  format!("Rule: {RUST_GUIDE}:{line} \"{quote}\"")
}

/// One rule line that cites lines `first` through `last` of the pinned JavaScript guide and quotes `quote`.
fn js_rule_range_citation(first: usize, last: usize, quote: &str) -> String {
  format!("Rule: {JS_GUIDE}:{first}-{last} \"{quote}\"")
}

/// The environment of a code-style round.
fn code_style_env(env: &Env) -> Env {
  let mut env = env.clone();
  env.insert("IMPROVE_DIRECTION".to_string(), "code_style".to_string());
  env
}

/// Runs pr-create of the clone's current branch with `body` as its body.
fn pr_create(env: &Env, clone: &Path, body: &Path) -> Run {
  let mut command = harness::command("bash", env);
  command.arg(github_post()).args(["pr-create", "--title", "clean topic", "--body-file"]).arg(body);
  command.args(["--base", "main"]);
  run_in(&mut command, clone)
}

#[test]
#[ignore = "integration"]
fn a_code_style_pr_create_sends_a_body_whose_rule_lines_quote_the_pinned_guide() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let env = code_style_env(&env);
  let clone = push_repo(&sandbox, &env);
  let (line, words) = js_rule();
  let (first, last, span) = js_rule_span();
  let body = body_file(
    &sandbox,
    "body.md",
    &format!(
      "{CLEAN_BODY}{}\n{}\n",
      js_rule_citation(line, &words),
      js_rule_range_citation(first, last, &span)
    ),
  );
  let run = pr_create(&env, &clone, &body);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(gh_log_lines(&gh_log)[0].contains("pr create"), "{}", gh_log_lines(&gh_log)[0]);
}

#[test]
#[ignore = "integration"]
fn a_code_style_pr_create_accepts_a_rule_from_the_pinned_rust_guide() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let env = code_style_env(&env);
  let clone = push_repo(&sandbox, &env);
  let (line, words) = rust_rule();
  let body =
    body_file(&sandbox, "body.md", &format!("{CLEAN_BODY}{}\n", rust_rule_citation(line, &words)));
  let run = pr_create(&env, &clone, &body);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(gh_log_lines(&gh_log)[0].contains("pr create"), "{}", gh_log_lines(&gh_log)[0]);
}

#[test]
#[ignore = "integration"]
fn a_code_style_pr_create_refuses_a_body_without_a_rule_line() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let env = code_style_env(&env);
  let clone = push_repo(&sandbox, &env);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  let run = pr_create(&env, &clone, &body);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("names no rule"), "{}", run.stderr);
  assert!(gh_log_lines(&gh_log).is_empty(), "no pull request was created");
}

#[test]
#[ignore = "integration"]
fn a_code_style_pr_create_refuses_each_rule_line_that_does_not_match_the_pinned_guide() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let env = code_style_env(&env);
  let clone = push_repo(&sandbox, &env);
  let (line, words) = js_rule();
  let past_end = js_guide_lines().len() + 1;
  // Words the guide does not hold, a citation past its last line, an unlisted guide, the writing-style rule file,
  // and each malformed rule-line form.
  let refusals: [(String, String); 6] = [
    (
      js_rule_citation(line, "Each statement is followed by a semicolon."),
      format!("{JS_GUIDE}:{line}"),
    ),
    (js_rule_citation(past_end, &words), format!("{JS_GUIDE}:{past_end}")),
    (
      format!("Rule: google-styleguide/unsupported.md:1 \"{words}\""),
      "is not a guide of this direction".to_string(),
    ),
    (
      format!("Rule: writing-style/genres/code.md:{line} \"{words}\""),
      "is not the rule line form".to_string(),
    ),
    (format!("* {}", js_rule_citation(line, &words)), "is not the rule line form".to_string()),
    (format!("1. {}", js_rule_citation(line, &words)), "is not the rule line form".to_string()),
  ];
  let indexed_refusals = refusals.iter().enumerate();
  for (index, (cited, named)) in indexed_refusals {
    let body = body_file(
      &sandbox,
      &format!("refused-{index}.md"),
      &format!("{CLEAN_BODY}{}\n{cited}\n", js_rule_citation(line, &words)),
    );
    let run = pr_create(&env, &clone, &body);
    assert_eq!(run.code, 2, "{}", run.describe());
    assert!(
      run.stderr.contains(named.as_str()),
      "the refusal does not name {named}:\n{}",
      run.stderr
    );
  }
  assert!(gh_log_lines(&gh_log).is_empty(), "no refused body created a pull request");
}

#[test]
#[ignore = "integration"]
fn a_pr_create_of_another_direction_takes_no_rule_check() {
  let sandbox = Sandbox::new();
  let (mut env, gh_log, _home) = post(&sandbox);
  env.insert("IMPROVE_DIRECTION".to_string(), "ux".to_string());
  let clone = push_repo(&sandbox, &env);
  let (line, _words) = js_rule();
  // A body with no rule line, and one whose rule line quotes words the guide does not hold: both pass.
  let plain = body_file(&sandbox, "plain.md", CLEAN_BODY);
  let miscited = body_file(
    &sandbox,
    "miscited.md",
    &format!(
      "{CLEAN_BODY}{}\n",
      js_rule_citation(line, "Each statement is followed by a semicolon.")
    ),
  );
  for body in [&plain, &miscited] {
    let run = pr_create(&env, &clone, body);
    assert_eq!(run.code, 0, "{}", run.describe());
  }
  assert_eq!(gh_log_lines(&gh_log).len(), 2, "both bodies created a pull request");
}

#[test]
#[ignore = "integration"]
fn a_pr_close_sends_the_comment_from_its_file() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let comment = body_file(&sandbox, "comment.txt", "improve-abandoned: topic — reason\n");
  let mut command = harness::command("bash", &env);
  command
    .arg(github_post())
    .args(["pr-close", "--comment-file"])
    .arg(&comment)
    .args(["--delete-branch", "123"]);
  let run = run_in(&mut command, sandbox.root());
  assert_eq!(run.code, 0, "{}", run.describe());
  let line = &gh_log_lines(&gh_log)[0];
  assert!(line.contains("pr close"), "{line}");
  assert!(line.contains("--delete-branch"), "{line}");
  assert!(line.contains("--comment"), "{line}");
  assert!(line.contains("improve-abandoned: topic"), "{line}");
}

#[test]
#[ignore = "integration"]
fn inline_text_flags_are_refused() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);

  let mut inline_edit = harness::command("bash", &env);
  inline_edit
    .arg(github_post())
    .args(["pr-edit", "--title", "clean topic", "--body"])
    .arg(HOME_PATH_TEXT)
    .arg("123");
  assert_eq!(run_in(&mut inline_edit, sandbox.root()).code, 2);

  let mut inline_comment = harness::command("bash", &env);
  inline_comment
    .arg(github_post())
    .args(["pr-comment", "--body-file"])
    .arg(&body)
    .arg(format!("--body={TAILNET_TEXT}"))
    .arg("123");
  assert_eq!(run_in(&mut inline_comment, sandbox.root()).code, 2);

  assert!(gh_log_lines(&gh_log).is_empty());
}

// -- github-post.sh pr-edit --

/// The REST PATCH calls the `gh` stub logged, one line per call.
fn patch_lines(gh_log: &Path) -> Vec<String> {
  gh_log_lines(gh_log).into_iter().filter(|line| line.starts_with("api -X PATCH")).collect()
}

#[test]
#[ignore = "integration"]
fn a_pr_edit_sends_the_title_alone() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["pr-edit", "--title", "clean topic", "5046"]);
  let run = run_in(&mut command, sandbox.root());
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(patch_lines(&gh_log), [format!("{PATCH_PREFIX} -f title=clean topic")]);
}

#[test]
#[ignore = "integration"]
fn a_pr_edit_sends_the_body_alone() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["pr-edit", "--body-file"]).arg(&body).arg("5046");
  let run = run_in(&mut command, sandbox.root());
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(patch_lines(&gh_log), [format!("{PATCH_PREFIX} -F body=@{}", body.display())]);
}

#[test]
#[ignore = "integration"]
fn a_pr_edit_sends_the_title_and_the_body_to_the_repo_it_names() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  let mut command = harness::command("bash", &env);
  command
    .arg(github_post())
    .args(["pr-edit", "--title", "clean topic", "--body-file"])
    .arg(&body)
    .args(["--repo", "chnlich/charlie-bot", "5046"]);
  let run = run_in(&mut command, sandbox.root());
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    gh_log_lines(&gh_log)
      .contains(&"api repos/chnlich/charlie-bot/pulls/5046 --jq .html_url".to_string()),
    "{:?}",
    gh_log_lines(&gh_log)
  );
  assert_eq!(
    patch_lines(&gh_log),
    [format!("{PATCH_PREFIX} -f title=clean topic -F body=@{}", body.display())]
  );
}

#[test]
#[ignore = "integration"]
fn a_pr_edit_leak_hit_sends_nothing() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);

  let mut title_hit = harness::command("bash", &env);
  title_hit
    .arg(github_post())
    .args(["pr-edit", "--title"])
    .arg(format!("fix {HOME_PATH_TEXT}"))
    .arg("5046");
  let run = run_in(&mut title_hit, sandbox.root());
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("title"), "{}", run.stderr);

  let leaky_body =
    body_file(&sandbox, "leaky.md", &format!("## Evidence\nthe {PATTERN_TERM} value\n"));
  let mut body_hit = harness::command("bash", &env);
  body_hit.arg(github_post()).args(["pr-edit", "--body-file"]).arg(&leaky_body).arg("5046");
  let run = run_in(&mut body_hit, sandbox.root());
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("body"), "{}", run.stderr);

  assert!(gh_log_lines(&gh_log).is_empty());
}

#[test]
#[ignore = "integration"]
fn a_pr_edit_refuses_an_argument_it_does_not_send() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args([
    "pr-edit",
    "--title",
    "clean topic",
    "--add-label",
    "bug",
    "5046",
  ]);
  let run = run_in(&mut command, sandbox.root());
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("--add-label"), "{}", run.stderr);
  assert!(gh_log_lines(&gh_log).is_empty());
}

/// pr-close and pr-edit name their pull request as pr-comment does: each refuses a call without a number before gh
/// runs.
#[test]
#[ignore = "integration"]
fn a_pr_close_and_a_pr_edit_without_a_pr_number_refuse_before_gh() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let comment = body_file(&sandbox, "comment.txt", "improve-abandoned: topic — reason\n");
  let mut close = harness::command("bash", &env);
  close
    .arg(github_post())
    .args(["pr-close", "--comment-file"])
    .arg(&comment)
    .arg("--delete-branch");
  let run = run_in(&mut close, sandbox.root());
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("without a PR number"), "{}", run.describe());

  let mut edit = harness::command("bash", &env);
  edit.arg(github_post()).args(["pr-edit", "--title", "clean topic"]);
  let run = run_in(&mut edit, sandbox.root());
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("without a PR number"), "{}", run.describe());
  assert!(
    gh_log_lines(&gh_log).is_empty(),
    "a refused close or edit reached gh: {:?}",
    gh_log_lines(&gh_log)
  );
}

#[test]
#[ignore = "integration"]
fn a_push_refuses_a_leaky_commit_message() {
  let sandbox = Sandbox::new();
  let (env, _gh_log, _home) = post(&sandbox);
  let clone = push_repo(&sandbox, &env);
  std::fs::write(clone.join("bad.txt"), "bad\n").unwrap();
  git(&env, &clone, &["add", "bad.txt"]);
  git(&env, &clone, &["commit", "-q", "-m", &format!("follow {HOME_PATH_TEXT}")]);

  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["push", "-u", "origin", "improve/perf/topic-slug"]);
  let run = run_in(&mut command, &clone);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stdout.contains("message"), "{}", run.describe());
  assert!(!ls_remote(&env, &clone).contains("improve/perf/topic-slug"));
}

#[test]
#[ignore = "integration"]
fn a_push_refuses_a_leaky_branch_name() {
  let sandbox = Sandbox::new();
  let (env, _gh_log, _home) = post(&sandbox);
  let clone = push_repo(&sandbox, &env);
  let branch = format!("improve/perf/{PATTERN_TERM}-topic");
  git(&env, &clone, &["switch", "-c", &branch]);
  std::fs::write(clone.join("change2.txt"), "change2\n").unwrap();
  git(&env, &clone, &["add", "change2.txt"]);
  git(&env, &clone, &["commit", "-q", "-m", "topic change two"]);

  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["push", "-u", "origin"]).arg(&branch);
  let run = run_in(&mut command, &clone);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stdout.contains("branch name"), "{}", run.describe());
  assert!(!ls_remote(&env, &clone).contains(&branch));
}

#[test]
#[ignore = "integration"]
fn a_push_scans_every_unpublished_commit_when_origin_main_is_unknown() {
  let sandbox = Sandbox::new();
  let (env, _gh_log, _home) = post(&sandbox);
  let clone = push_repo(&sandbox, &env);
  git(&env, &clone, &["update-ref", "-d", "refs/remotes/origin/main"]);
  std::fs::write(clone.join("bad.txt"), "bad\n").unwrap();
  git(&env, &clone, &["add", "bad.txt"]);
  git(&env, &clone, &["commit", "-q", "-m", &format!("follow {PATTERN_TERM}")]);

  // Without origin/main the check falls back to the commits no remote ref reaches, so the leaky message in the
  // unpublished history still refuses the push.
  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["push", "-u", "origin", "improve/perf/topic-slug"]);
  let run = run_in(&mut command, &clone);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(!ls_remote(&env, &clone).contains("improve/perf/topic-slug"));
}

#[test]
#[ignore = "integration"]
fn a_push_updates_the_bare_repository() {
  let sandbox = Sandbox::new();
  let (env, _gh_log, _home) = post(&sandbox);
  let clone = push_repo(&sandbox, &env);

  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["push", "-u", "origin", "improve/perf/topic-slug"]);
  let run = run_in(&mut command, &clone);
  assert_eq!(run.code, 0, "{}", run.describe());

  let head = git(&env, &clone, &["rev-parse", "HEAD"]);
  let refs = git(&env, &clone, &["ls-remote", "origin", "refs/heads/improve/perf/topic-slug"]);
  assert!(refs.contains(&head), "{refs}");
}

#[test]
#[ignore = "integration"]
fn a_tilde_profile_home_names_the_pattern_file_under_home() {
  let sandbox = Sandbox::new();
  let (mut env, gh_log, _home) = post(&sandbox);
  // The server's home rule expands a leading `~` to HOME. The pattern file sits at `<root>/charliebot-home`.
  env.insert("CHARLIEBOT_HOME".to_string(), "~/charliebot-home".to_string());
  let body = body_file(&sandbox, "body.md", &format!("## Evidence\nthe {PATTERN_TERM} value\n"));
  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["pr-comment", "--body-file"]).arg(&body).arg("123");
  let run = run_in(&mut command, sandbox.root());
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(gh_log_lines(&gh_log).is_empty());

  env.remove("EXTRA_PATTERNS_FILE");
  let mut scan = harness::command("bash", &env);
  scan.arg(leak_scanner()).arg("--stdin");
  let scan = run_with_stdin(&mut scan, sandbox.root(), &format!("the {PATTERN_TERM} value\n"));
  assert_eq!(scan.code, 1, "{}", scan.describe());
}

#[test]
#[ignore = "integration"]
fn the_stdin_mode_exit_codes() {
  let sandbox = Sandbox::new();
  let (mut env, _gh_log, home) = post(&sandbox);
  env.insert(
    "EXTRA_PATTERNS_FILE".to_string(),
    home.join("skills_leak_patterns.local.txt").display().to_string(),
  );

  let mut hit = harness::command("bash", &env);
  hit.arg(leak_scanner()).arg("--stdin");
  let hit = run_with_stdin(&mut hit, sandbox.root(), &format!("{HOME_PATH_TEXT}\n"));
  assert_eq!(hit.code, 1, "{}", hit.describe());
  assert!(hit.stdout.contains("1:"), "{}", hit.stdout);

  let mut term = harness::command("bash", &env);
  term.arg(leak_scanner()).arg("--stdin");
  let term = run_with_stdin(&mut term, sandbox.root(), &format!("the {PATTERN_TERM} value\n"));
  assert_eq!(term.code, 1, "{}", term.describe());
  assert!(!term.stdout.contains(PATTERN_FILE_COMMENT), "{}", term.stdout);

  let mut clean = harness::command("bash", &env);
  clean.arg(leak_scanner()).arg("--stdin");
  let clean = run_with_stdin(&mut clean, sandbox.root(), "clean text\n");
  assert_eq!(clean.code, 0, "{}", clean.describe());
}

/// Fake session ids. The built-in UUID rule matches each, so one passes only as the session value of a View line.
const SESSION_ID: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const OTHER_ID: &str = "ffffffff-0000-4111-8222-333333333333";

#[test]
#[ignore = "integration"]
fn a_session_id_passes_only_as_the_session_value_of_a_view_line() {
  let sandbox = Sandbox::new();
  let (env, _gh_log, _home) = post(&sandbox);
  let mut scan = harness::command("bash", &env);
  scan.arg(leak_scanner()).arg("--stdin");

  for admitted in [
    format!("View: /?session={SESSION_ID}"),
    format!("View: /?session={SESSION_ID}&tab=status"),
    format!("View: /?tab=status&session={SESSION_ID}"),
    format!("View (not-found): /?session={SESSION_ID}"),
    format!("View (not-found): /?tab=status&session={SESSION_ID}"),
    format!("View: /sessions/{SESSION_ID}/events"),
    format!("View: /sessions/{SESSION_ID}/events?tab=status"),
    format!("View (not-found): /sessions/{SESSION_ID}/events"),
    format!("View (not-found): /sessions/{SESSION_ID}/events?tab=status&x=1"),
  ] {
    let run = run_with_stdin(&mut scan, sandbox.root(), &format!("## Evidence\n{admitted}\n"));
    assert_eq!(run.code, 0, "{admitted}: {}", run.describe());
  }

  for (refused, why) in [
    (
      format!("View: /?session={SESSION_ID}\nEvidence {SESSION_ID}\n"),
      "the same id on another line",
    ),
    (format!("View: /?ref={SESSION_ID}\n"), "a View parameter other than session"),
    (format!("View: /{SESSION_ID}\n"), "the path outside the query"),
    (format!("View: https://example.invalid/?session={SESSION_ID}\n"), "a View value with a host"),
    (
      format!("View: /?session={SESSION_ID}&other={OTHER_ID}\n"),
      "a second UUID on the same View line",
    ),
    (
      format!("View: /?session={SESSION_ID}\nView: /?ref={OTHER_ID}\n"),
      "a UUID outside the session of a second View line",
    ),
    (format!("  View: /?session={SESSION_ID}\n"), "an indented View line"),
    (format!("  View (not-found): /?session={SESSION_ID}\n"), "an indented marked View line"),
    (format!("View (not-found): /{SESSION_ID}\n"), "the marked path outside the query"),
    (format!("{SESSION_ID}\n"), "the id on a line of its own"),
    (
      format!("View: /sessions/{SESSION_ID}/events?session={OTHER_ID}\n"),
      "a second UUID in the events view's query",
    ),
    (
      format!("View: /sessions/{SESSION_ID}/events?other={OTHER_ID}\n"),
      "a UUID in another parameter of the events view's query",
    ),
    (
      format!("View: /sessions/{SESSION_ID}/events?session={SESSION_ID}\n"),
      "the same id again in the events view's query",
    ),
    (format!("View: /sessions/{SESSION_ID}/chat\n"), "a session path that is not the events page"),
    (format!("View: /sessions/{SESSION_ID}\n"), "a session path without a page"),
    (format!("View: /sessions/{SESSION_ID}/events/\n"), "the events page with a trailing slash"),
    (
      format!("View: /sessions/{SESSION_ID}/eventsX\n"),
      "an events path with a longer last segment",
    ),
    (format!("View: /x/sessions/{SESSION_ID}/events\n"), "a sessions path that is not at the root"),
    (format!("  View: /sessions/{SESSION_ID}/events\n"), "an indented events View line"),
    (
      format!("View: https://example.invalid/sessions/{SESSION_ID}/events\n"),
      "an events View value with a host",
    ),
    (
      format!("View (not-found): /sessions/{SESSION_ID}/events?session={OTHER_ID}\n"),
      "a second UUID in a marked events view's query",
    ),
  ] {
    let run = run_with_stdin(&mut scan, sandbox.root(), &refused);
    assert_eq!(run.code, 1, "{why}: {}", run.describe());
  }
}

#[test]
#[ignore = "integration"]
fn a_pr_comment_admits_a_session_view_body_and_refuses_the_id_elsewhere() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let admitted = body_file(
    &sandbox,
    "admitted.md",
    &format!("## Evidence\nbefore and after.\n\nView: /?tab=status&session={SESSION_ID}\n"),
  );
  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["pr-comment", "--body-file"]).arg(&admitted).arg("123");
  let run = run_in(&mut command, sandbox.root());
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(gh_log_lines(&gh_log).len(), 1, "the admitted body is sent");

  let refused = body_file(
    &sandbox,
    "refused.md",
    &format!("View: /?session={SESSION_ID}\nEvidence {SESSION_ID}\n"),
  );
  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["pr-comment", "--body-file"]).arg(&refused).arg("123");
  let run = run_in(&mut command, sandbox.root());
  assert_eq!(run.code, 1, "{}", run.describe());
  assert_eq!(gh_log_lines(&gh_log).len(), 1, "the refused body sends nothing");
}

// -- the git hooks and the host scan --

/// The leak tools and the two hooks copied into `checkout`, at the paths a real checkout uses.
fn copy_leak_tools(checkout: &Path) {
  let dev = checkout.join("dev");
  std::fs::create_dir_all(dev.join("git-hooks")).unwrap();
  harness::copy_file(&leak_scanner(), &dev.join("check-skills-host-leak.sh"));
  harness::copy_file(
    &harness::repo_root().join("dev/leak-patterns.sh"),
    &dev.join("leak-patterns.sh"),
  );
  harness::copy_file(
    &harness::repo_root().join("dev/push-text-lists.sh"),
    &dev.join("push-text-lists.sh"),
  );
  for hook in ["pre-commit", "commit-msg"] {
    harness::copy_file(
      &harness::repo_root().join("dev/git-hooks").join(hook),
      &dev.join("git-hooks").join(hook),
    );
  }
}

/// The git variables that keep a test's commits independent of the host configuration and identity.
fn pinned_git_env(sandbox: &Sandbox) -> Env {
  let mut env = sandbox.env();
  env.insert("HOME".to_string(), sandbox.root().display().to_string());
  env.insert("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string());
  env.insert("GIT_CONFIG_GLOBAL".to_string(), "/dev/null".to_string());
  for name in ["GIT_AUTHOR_NAME", "GIT_COMMITTER_NAME"] {
    env.insert(name.to_string(), "Example".to_string());
  }
  for name in ["GIT_AUTHOR_EMAIL", "GIT_COMMITTER_EMAIL"] {
    env.insert(name.to_string(), "123+example@users.noreply.github.com".to_string());
  }
  without_credential_env(env)
}

/// A scratch repository carrying a copy of the leak tools and the hooks path installed.
fn leak_repo(sandbox: &Sandbox) -> (PathBuf, Env) {
  let repo = sandbox.dir("leak-repo");
  copy_leak_tools(&repo);
  let patterns = sandbox.dir("patterns");
  std::fs::write(patterns.join("secretmarker.txt"), "secretmarker\n").unwrap();

  let mut env = pinned_git_env(sandbox);
  env.insert(
    "EXTRA_PATTERNS_FILE".to_string(),
    patterns.join("secretmarker.txt").display().to_string(),
  );
  git(&env, sandbox.root(), &["init", "-q", "-b", "main", repo.to_str().unwrap()]);
  git(&env, &repo, &["config", "core.hooksPath", "dev/git-hooks"]);
  (repo, env)
}

/// A repository to commit to whose `core.hooksPath` is an absolute path into a second checkout that holds the
/// leak tools and the hooks. The repository itself has no `dev/` directory.
fn cross_checkout_repo(sandbox: &Sandbox) -> (PathBuf, Env) {
  let hooks_checkout = sandbox.dir("hooks-checkout");
  copy_leak_tools(&hooks_checkout);
  let repo = sandbox.dir("committer-repo");
  let patterns = sandbox.dir("patterns");
  std::fs::write(patterns.join("secretmarker.txt"), "secretmarker\n").unwrap();

  let mut env = pinned_git_env(sandbox);
  env.insert("CHARLIEBOT_HOME".to_string(), sandbox.dir("committer-home").display().to_string());
  env.insert(
    "EXTRA_PATTERNS_FILE".to_string(),
    patterns.join("secretmarker.txt").display().to_string(),
  );
  git(&env, sandbox.root(), &["init", "-q", "-b", "main", repo.to_str().unwrap()]);
  git(
    &env,
    &repo,
    &["config", "core.hooksPath", hooks_checkout.join("dev/git-hooks").to_str().unwrap()],
  );
  (repo, env)
}

fn leak_run(repo: &Path, env: &Env, args: &[&str]) -> Run {
  let mut command = harness::command("git", env);
  command.args(args);
  run_in(&mut command, repo)
}

#[test]
#[ignore = "integration"]
fn the_hooks_check_staged_bytes_and_commit_fields() {
  let sandbox = Sandbox::new();
  let (repo, env) = leak_repo(&sandbox);

  std::fs::write(repo.join("ordinary.bin"), b"\0SECRETmarker\0").unwrap();
  assert_eq!(leak_run(&repo, &env, &["add", "ordinary.bin"]).code, 0);
  std::fs::write(repo.join("ordinary.bin"), b"clean").unwrap();
  let commit = leak_run(&repo, &env, &["commit", "-m", "clean message"]);
  assert_ne!(commit.code, 0, "{}", commit.describe());
  assert!(commit.stderr.contains("ordinary.bin"), "{}", commit.stderr);

  assert_eq!(leak_run(&repo, &env, &["add", "ordinary.bin"]).code, 0);
  let commit = leak_run(&repo, &env, &["commit", "-m", "SECRETmarker"]);
  assert_ne!(commit.code, 0, "{}", commit.describe());
  assert!(commit.stderr.contains("commit message"), "{}", commit.stderr);
  assert!(!commit.stderr.contains("SECRETmarker"), "{}", commit.stderr);

  let mut bad_env = env.clone();
  bad_env.insert("GIT_AUTHOR_EMAIL".to_string(), "secretmarker@example.invalid".to_string());
  let commit = leak_run(&repo, &bad_env, &["commit", "-m", "clean message"]);
  assert_ne!(commit.code, 0, "{}", commit.describe());
  assert!(commit.stderr.contains("author identity"), "{}", commit.stderr);
  assert!(!commit.stderr.contains("secretmarker@example.invalid"), "{}", commit.stderr);

  let mut bad_env = env.clone();
  bad_env.insert("GIT_COMMITTER_EMAIL".to_string(), "secretmarker@example.invalid".to_string());
  let commit = leak_run(&repo, &bad_env, &["commit", "-m", "clean message"]);
  assert_ne!(commit.code, 0, "{}", commit.describe());
  assert!(commit.stderr.contains("committer identity"), "{}", commit.stderr);

  assert_eq!(leak_run(&repo, &env, &["commit", "-m", "clean message"]).code, 0);

  // A backend's generator-attribution lines are its own notices, not provenance the hooks judge: an
  // otherwise clean message that carries them commits. The forms are incident fixtures, not required ones.
  std::fs::write(repo.join("attributed.txt"), "clean\n").unwrap();
  assert_eq!(leak_run(&repo, &env, &["add", "attributed.txt"]).code, 0);
  let commit = leak_run(
    &repo,
    &env,
    &[
      "commit",
      "-m",
      "clean message",
      "-m",
      "Generated with [Devin](https://devin.ai)",
      "-m",
      "Co-Authored-By: Devin <158243242+devin-ai-integration[bot]@users.noreply.github.com>",
      "-m",
      "Co-Authored-By: Claude Haiku 5.5 <noreply@anthropic.com>",
    ],
  );
  assert_eq!(commit.code, 0, "{}", commit.describe());
}

#[test]
#[ignore = "integration"]
fn the_installed_checkouts_hooks_check_the_committers_tree() {
  let sandbox = Sandbox::new();
  let (repo, env) = cross_checkout_repo(&sandbox);

  std::fs::write(repo.join("leaked.txt"), "secretmarker\n").unwrap();
  assert_eq!(leak_run(&repo, &env, &["add", "leaked.txt"]).code, 0);
  let commit = leak_run(&repo, &env, &["commit", "-m", "add leaked file"]);
  assert_ne!(commit.code, 0, "{}", commit.describe());
  assert!(commit.stderr.contains("leaked.txt"), "{}", commit.stderr);

  assert_eq!(leak_run(&repo, &env, &["reset", "-q"]).code, 0);
  std::fs::remove_file(repo.join("leaked.txt")).unwrap();
  std::fs::write(repo.join("clean.txt"), "clean\n").unwrap();
  assert_eq!(leak_run(&repo, &env, &["add", "clean.txt"]).code, 0);
  let commit = leak_run(&repo, &env, &["commit", "-m", "add clean file"]);
  assert_eq!(commit.code, 0, "{}", commit.describe());

  // The landing's leak rules reach the message through the scanner of the hooks checkout.
  let commit =
    leak_run(&repo, &env, &["commit", "--allow-empty", "-m", &format!("note {SESSION_ID}")]);
  assert_ne!(commit.code, 0, "{}", commit.describe());
  assert!(commit.stderr.contains("commit message"), "{}", commit.describe());

  std::fs::write(repo.join("clean2.txt"), "clean\n").unwrap();
  assert_eq!(leak_run(&repo, &env, &["add", "clean2.txt"]).code, 0);
  let commit = leak_run(&repo, &env, &["commit", "-m", "note secretmarker"]);
  assert_ne!(commit.code, 0, "{}", commit.describe());
  assert!(commit.stderr.contains("commit message"), "{}", commit.stderr);

  assert_eq!(leak_run(&repo, &env, &["reset", "-q"]).code, 0);
  std::fs::remove_file(repo.join("clean2.txt")).unwrap();
  std::fs::create_dir_all(repo.join("web/features/demo")).unwrap();
  std::fs::write(repo.join("web/features/demo/leak_scan_files.txt"), "notes.txt\n").unwrap();
  std::fs::write(repo.join("notes.txt"), format!("{HOME_PATH_TEXT}\n")).unwrap();
  assert_eq!(
    leak_run(&repo, &env, &["add", "notes.txt", "web/features/demo/leak_scan_files.txt"]).code,
    0
  );
  let commit = leak_run(&repo, &env, &["commit", "-m", "add notes"]);
  assert_ne!(commit.code, 0, "{}", commit.describe());
  assert!(commit.stderr.contains("notes.txt"), "{}", commit.stderr);
}

#[test]
#[ignore = "integration"]
fn the_commit_msg_hook_refuses_the_landing_leak_rules_and_names_the_repair() {
  let sandbox = Sandbox::new();
  let (repo, env) = leak_repo(&sandbox);
  std::fs::write(repo.join("note.txt"), "clean\n").unwrap();
  assert_eq!(leak_run(&repo, &env, &["add", "note.txt"]).code, 0);

  // A full session or run id in the body is refused when the commit is made, and nothing is committed.
  let commit = leak_run(&repo, &env, &["commit", "-m", &format!("fix run {SESSION_ID}")]);
  assert_ne!(commit.code, 0, "{}", commit.describe());
  assert!(commit.stderr.contains("commit message"), "{}", commit.stderr);
  assert!(commit.stderr.contains(SESSION_ID), "{}", commit.stderr);
  assert!(commit.stderr.contains("first eight"), "{}", commit.stderr);
  assert_ne!(leak_run(&repo, &env, &["rev-parse", "--verify", "HEAD"]).code, 0);

  // The first eight characters of the id commit, and so does a View line's session value. A clean
  // commit prints nothing new: the scanner's summary stays out of the hook's output.
  let commit = leak_run(&repo, &env, &["commit", "-m", &format!("fix run {}", &SESSION_ID[..8])]);
  assert_eq!(commit.code, 0, "{}", commit.describe());
  assert!(!commit.stdout.contains("Summary: 0 matches"), "{}", commit.describe());
  assert!(!commit.stderr.contains("Summary: 0 matches"), "{}", commit.describe());
  let commit = leak_run(
    &repo,
    &env,
    &["commit", "--allow-empty", "-m", "subject", "-m", &format!("View: /?session={SESSION_ID}")],
  );
  assert_eq!(commit.code, 0, "{}", commit.describe());

  // A home path is refused the same way.
  let commit = leak_run(&repo, &env, &["commit", "--allow-empty", "-m", HOME_PATH_TEXT]);
  assert_ne!(commit.code, 0, "{}", commit.describe());
  assert!(commit.stderr.contains("commit message"), "{}", commit.stderr);
}

#[test]
#[ignore = "integration"]
fn the_commit_msg_hook_scans_comment_lines_the_message_keeps() {
  let sandbox = Sandbox::new();
  let (repo, env) = leak_repo(&sandbox);
  std::fs::write(repo.join("note.txt"), "clean\n").unwrap();
  assert_eq!(leak_run(&repo, &env, &["add", "note.txt"]).code, 0);

  // Git's whitespace cleanup keeps a `#` line of a `-F` message, so a full id on one is refused.
  let message = sandbox.root().join("message.txt");
  std::fs::write(&message, format!("subject\n# note run {SESSION_ID}\n")).unwrap();
  let commit = leak_run(&repo, &env, &["commit", "-F", message.to_str().unwrap()]);
  assert_ne!(commit.code, 0, "{}", commit.describe());
  assert!(commit.stderr.contains("commit message"), "{}", commit.stderr);
  assert!(commit.stderr.contains(SESSION_ID), "{}", commit.stderr);

  // A `#` line without a leak commits, and git stores it as written.
  std::fs::write(&message, "subject\n# a plain comment\n").unwrap();
  let commit = leak_run(&repo, &env, &["commit", "-F", message.to_str().unwrap()]);
  assert_eq!(commit.code, 0, "{}", commit.describe());
  let stored = git(&env, &repo, &["log", "-1", "--format=%B"]);
  assert!(stored.contains("# a plain comment"), "{stored}");
}

#[test]
#[ignore = "integration"]
fn the_commit_msg_hook_scans_only_the_text_git_stores() {
  let sandbox = Sandbox::new();
  let (repo, mut env) = leak_repo(&sandbox);

  // An editor that prepends the subject and keeps the template, as a `git commit --verbose` session
  // and a plain `git commit` leave it: the status comments and the diff sit in the hook's file.
  let editor = sandbox.root().join("prepend-editor.sh");
  harness::write_executable(
    &editor,
    "#!/bin/sh\n{ printf 'verbose subject\\n'; cat \"$1\"; } > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"\n",
  );
  env.insert("GIT_EDITOR".to_string(), editor.display().to_string());

  // A full id in the diff below the scissors line never reaches the stored message, so it commits.
  std::fs::write(repo.join("diffed.txt"), format!("id {SESSION_ID}\n")).unwrap();
  assert_eq!(leak_run(&repo, &env, &["add", "diffed.txt"]).code, 0);
  let commit = leak_run(&repo, &env, &["commit", "-v"]);
  assert_eq!(commit.code, 0, "{}", commit.describe());
  let stored = git(&env, &repo, &["log", "-1", "--format=%B"]);
  assert!(stored.contains("verbose subject"), "{stored}");
  assert!(!stored.contains(SESSION_ID), "{stored}");

  // The strip cleanup drops each comment line of an editor's message, pattern text and all: a staged
  // file named for a host pattern commits, because its template line never reaches the message.
  std::fs::write(repo.join("secretmarker.txt"), "clean\n").unwrap();
  assert_eq!(leak_run(&repo, &env, &["add", "secretmarker.txt"]).code, 0);
  let commit = leak_run(&repo, &env, &["commit"]);
  assert_eq!(commit.code, 0, "{}", commit.describe());
  assert!(!commit.stderr.contains("Summary: 0 matches"), "{}", commit.describe());
}

#[test]
#[ignore = "integration"]
fn the_host_scan_covers_tracked_gzip_and_explicit_files() {
  let sandbox = Sandbox::new();
  let (repo, env) = leak_repo(&sandbox);
  let fixture = repo.join("fixture.gz");

  let mut command = harness::command("bash", &env);
  command.args(["-c", "printf 'private SECRETmarker content' | gzip -n > fixture.gz"]);
  run_in(&mut command, &repo);
  assert_eq!(leak_run(&repo, &env, &["add", "fixture.gz"]).code, 0);

  for args in [&[][..], &["fixture.gz"][..]] {
    let mut command = harness::command("bash", &env);
    command.arg(tools_scanner(&repo));
    command.args(args);
    let run = run_in(&mut command, &repo);
    assert_ne!(run.code, 0, "{}", run.describe());
  }

  std::fs::write(&fixture, b"bad gzip").unwrap();
  let mut command = harness::command("bash", &env);
  command.arg(tools_scanner(&repo)).arg("fixture.gz");
  let run = run_in(&mut command, &repo);
  assert_ne!(run.code, 0, "{}", run.describe());
}

fn tools_scanner(repo: &Path) -> PathBuf {
  repo.join("dev/check-skills-host-leak.sh")
}

// -- github-post.sh pr-create's screenshot layout gate --

/// The `charliebot` stand-in that runs the built binary, which the screenshot check runs.
fn charliebot_stub(sandbox: &Sandbox) {
  let binary = harness::built_binary("charliebot").display().to_string();
  assert!(!binary.contains('\''), "the binary path carries no quote: {binary}");
  sandbox.stub("charliebot", &format!("exec '{binary}' \"$@\"\n"));
}

/// The `charliebot` stand-in of a pr-create run that copies each review record it is given to `$RECORD_COPY` before the
/// built binary runs. pr-create deletes its pre-review record when it exits, so the copy is the record it built.
fn charliebot_recording_review_record(sandbox: &Sandbox) {
  let binary = harness::built_binary("charliebot").display().to_string();
  assert!(!binary.contains('\''), "the binary path carries no quote: {binary}");
  let copy = [
    "previous=",
    "for argument in \"$@\"; do",
    "  if [ \"$previous\" = --review-record ]; then cp -- \"$argument\" \"$RECORD_COPY\"; fi",
    "  previous=$argument",
    "done",
  ]
  .join("\n");
  sandbox.stub("charliebot", &format!("{copy}\nexec '{binary}' \"$@\"\n"));
}

/// Writes `count` PNGs at each window size into `dir`, named as `shot_names(count)` names them.
fn write_window_shots(dir: &Path, count: usize) {
  for &WindowSize { width, height, .. } in window_sizes() {
    for copy in 0..count {
      write_png(&dir.join(format!("shot-{width}-{height}-{copy}.png")), width, height);
    }
  }
}

/// Writes a before and an after screenshot at each window size into `dir`, as a round's driver does, and returns
/// their names in window-size order. The round's body names these, so they sit at the evidence directory's top level.
fn write_round_pair(dir: &Path) -> Vec<String> {
  let mut names = Vec::new();
  for &WindowSize { width, height, .. } in window_sizes() {
    for state in ["before", "after"] {
      let name = format!("{state}-page-{width}x{height}.png");
      write_png(&dir.join(&name), width, height);
      names.push(name);
    }
  }
  write_demo(dir);
  names
}

/// Writes the screenshots a round takes beyond the body's pair into the evidence directory's extra subfolder, as
/// landing.md sets the layout: another state and a probe at each window size, and a header crop at another size.
fn write_extra_shots(evidence: &Path) {
  let extra = evidence.join("extra");
  std::fs::create_dir_all(&extra).unwrap();
  for &WindowSize { width, height, .. } in window_sizes() {
    write_png(&extra.join(format!("click-{width}x{height}.png")), width, height);
    write_png(&extra.join(format!("probe-{width}x{height}.png")), width, height);
  }
  write_png(&extra.join("header-crop-800x200.png"), 800, 200);
}

/// Writes a review record whose review read each of `reads`, at `path`, as `charliebot backend run` writes its
/// `events.ndjson`: a `Read` call on an assistant event, answered on the next user event by its result.
fn write_review_record(path: &Path, evidence: &Path, reads: &[String]) {
  let mut lines = Vec::new();
  let indexed_reads = reads.iter().enumerate();
  for (index, name) in indexed_reads {
    let id = format!("toolu_{index}");
    let file_path = evidence.join(name).display().to_string();
    lines.push(
      serde_json::json!({"type": "assistant", "message": {"content": [
        {"type": "tool_use", "id": id.clone(), "name": "Read", "input": {"file_path": file_path}}
      ]}})
      .to_string(),
    );
    lines.push(
      serde_json::json!({"type": "user", "message": {"content": [
        {"type": "tool_result", "tool_use_id": id, "is_error": false, "content": "ok"}
      ]}})
      .to_string(),
    );
  }
  std::fs::write(path, lines.join("\n") + "\n").unwrap();
}

/// A work clone whose topic changes a served web page, one commit ahead of origin/main on `improve/ux/topic-slug`.
fn web_push_repo(sandbox: &Sandbox, env: &Env) -> PathBuf {
  let origin = sandbox.dir("origin.git");
  let clone = sandbox.dir("clone");
  git(env, sandbox.root(), &["init", "--bare", "-q", origin.to_str().unwrap()]);
  git(env, sandbox.root(), &["init", "-q", "-b", "main", clone.to_str().unwrap()]);
  git(env, &clone, &["remote", "add", "origin", origin.to_str().unwrap()]);
  std::fs::create_dir_all(clone.join("web/static")).unwrap();
  std::fs::write(clone.join("web/static/ui.js"), "const label = 'before';\n").unwrap();
  git(env, &clone, &["add", "."]);
  git(env, &clone, &["commit", "-q", "-m", "seed commit"]);
  git(env, &clone, &["push", "-q", "origin", "main"]);
  git(env, &clone, &["switch", "-c", "improve/ux/topic-slug"]);
  std::fs::write(clone.join("web/static/ui.js"), "const label = 'after';\n").unwrap();
  git(env, &clone, &["commit", "-q", "-am", "topic change"]);
  clone
}

/// Runs `charliebot screenshots check` with `args`, feeding `changed` on standard input.
fn run_screenshots_check(env: &Env, cwd: &Path, changed: &str, args: &[&str]) -> Run {
  let mut command = harness::command("charliebot", env);
  command.args(["screenshots", "check"]).args(args);
  run_with_stdin(&mut command, cwd, changed)
}

/// Runs pr-create of the clone's current branch with the round's evidence directory.
fn pr_create_with_evidence(env: &Env, clone: &Path, body: &Path, evidence: &Path) -> Run {
  let mut command = harness::command("bash", env);
  command.arg(github_post()).args(["pr-create", "--title", "clean topic", "--body-file"]).arg(body);
  command.args(["--evidence-dir"]).arg(evidence).args(["--base", "main"]);
  run_in(&mut command, clone)
}

#[test]
#[ignore = "integration"]
fn a_round_pair_at_the_top_level_passes_the_screenshot_check_with_its_extra_shots_in_extra() {
  let sandbox = Sandbox::new();
  let (env, _gh_log, _home) = post(&sandbox);
  let evidence = sandbox.dir("evidence");
  let names = write_round_pair(&evidence);
  write_extra_shots(&evidence);
  let body = body_file(&sandbox, "body.md", &body_naming(&names, "\nView: /?session=abc\n"));
  let record = sandbox.root().join("events.ndjson");
  // A web change's review reads the approved demo as well as each named screenshot.
  let reads: Vec<String> =
    names.iter().cloned().chain(std::iter::once(DEMO_FILE.to_string())).collect();
  write_review_record(&record, &evidence, &reads);

  let launch_record = Path::new(&env["IMPROVE_LAUNCH_DIR"]).join("live-sessions.tsv");
  let run = run_screenshots_check(
    &env,
    sandbox.root(),
    "web/static/ui.js\n",
    &[
      "--dir",
      evidence.to_str().unwrap(),
      "--pr-body",
      body.to_str().unwrap(),
      "--review-record",
      record.to_str().unwrap(),
      "--review-backend",
      "cc-claude",
      "--live-sessions",
      launch_record.to_str().unwrap(),
    ],
  );

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("web page change: 1 path(s)"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_a_screenshot_at_the_top_level_that_the_body_does_not_name() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let clone = web_push_repo(&sandbox, &env);
  let evidence = sandbox.dir("evidence");
  let names = write_round_pair(&evidence);
  // A side shot that stayed beside the body's pair, which the merge's check would accept at its window size.
  let first = window_sizes()[0];
  let click = format!("after-click-{first}.png");
  write_png(&evidence.join(&click), first.width, first.height);
  let body = body_file(&sandbox, "body.md", &body_naming(&names, "\nView: /?session=abc\n"));

  let run = pr_create_with_evidence(&env, &clone, &body, &evidence);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(&click), "{}", run.stderr);
  assert!(
    !gh_log_lines(&gh_log).iter().any(|line| line.contains("pr create")),
    "no refused body created a pull request: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_pr_create_refuses_a_body_whose_screenshot_is_not_at_the_top_level() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let clone = web_push_repo(&sandbox, &env);
  let evidence = sandbox.dir("evidence");
  let names = write_round_pair(&evidence);
  // The body names a state that the round left in the extra subfolder.
  let extra = evidence.join("extra");
  std::fs::create_dir_all(&extra).unwrap();
  let first = window_sizes()[0];
  let tray = format!("after-tray-{first}.png");
  write_png(&extra.join(&tray), first.width, first.height);
  let mut named = names.clone();
  named.push(tray.clone());
  let body = body_file(&sandbox, "body.md", &body_naming(&named, "\nView: /?session=abc\n"));

  let run = pr_create_with_evidence(&env, &clone, &body, &evidence);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(&tray), "{}", run.stderr);
  assert!(
    !gh_log_lines(&gh_log).iter().any(|line| line.contains("pr create")),
    "no refused body created a pull request: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_pr_create_of_a_web_page_change_needs_the_evidence_directory() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let clone = web_push_repo(&sandbox, &env);
  let body = body_file(&sandbox, "body.md", "## Evidence\nno screenshot before the review.\n");

  let mut command = harness::command("bash", &env);
  command
    .arg(github_post())
    .args(["pr-create", "--title", "clean topic", "--body-file"])
    .arg(&body);
  command.args(["--base", "main"]);
  let run = run_in(&mut command, &clone);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("--evidence-dir"), "{}", run.stderr);
  assert!(
    !gh_log_lines(&gh_log).iter().any(|line| line.contains("pr create")),
    "no refused body created a pull request: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_pr_create_accepts_the_body_pair_at_the_top_level_and_the_extra_shots_in_extra() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let clone = web_push_repo(&sandbox, &env);
  let evidence = sandbox.dir("evidence");
  let names = write_round_pair(&evidence);
  write_extra_shots(&evidence);
  let body = body_file(&sandbox, "body.md", &body_naming(&names, "\nView: /?session=abc\n"));

  let run = pr_create_with_evidence(&env, &clone, &body, &evidence);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    gh_log_lines(&gh_log).iter().any(|line| line.contains("pr create")),
    "the pull request was created: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_pr_create_of_a_change_that_names_no_screenshot_and_alters_no_web_page_passes_unchanged() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let clone = push_repo(&sandbox, &env);
  // A stray shot in the evidence directory: the gate reads no evidence for a change that alters no web page.
  let evidence = sandbox.dir("evidence");
  write_png(&evidence.join("stray-800x600.png"), 800, 600);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);

  let run = pr_create_with_evidence(&env, &clone, &body, &evidence);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    gh_log_lines(&gh_log).iter().any(|line| line.contains("pr create")),
    "the pull request was created: {}",
    run.describe()
  );
}

// -- github-post.sh pr-merge --

/// The `gh` stand-in for `pr-merge` and the verdict comment: it refuses GraphQL reads, answers the REST reads from
/// files the test writes, runs the call's `--jq` filter with jq as gh does, records every call, and copies the
/// `--body-file` of a merge and of a comment aside so a test can read what reached GitHub.
const MERGE_GH_STUB: &str = r#"rest_pull() {
  if [[ $1 == "[.number, "* ]]; then
    cat "$GH_READBACK"
    return
  fi
  jq -n --arg state "${GH_PR_STATE:-OPEN}" --arg head "$GH_HEAD_SHA" --arg ref "$GH_HEAD_BRANCH" \
    --arg base "${GH_BASE_BRANCH:-main}" \
    --rawfile title "$GH_PR_TITLE" --rawfile body "$GH_PR_BODY" --rawfile draft "$GH_PR_DRAFT" '{number: 5046,
    state: ($state | ascii_downcase), merged_at: null, draft: ($draft | fromjson), title: ($title | rtrimstr("\n")),
    body: ($body | rtrimstr("\n")), head: {sha: $head, ref: $ref}, base: {ref: $base}, html_url: "https://github.com/chnlich/charlie-bot/pull/5046"}'
}
if [[ "$1" == pr && ("$2" == list || "$2" == diff || "$2" == view) ]]; then
  printf '%s\n' 'GraphQL: API rate limit already exceeded' >&2
  exit 1
fi
if [[ "$1" == api ]]; then
  case "$*" in
    *"/pulls/"*"/files"*) cat "$GH_CHANGED_PATHS" ;;
    *"/pulls/5046 --jq "*) rest_pull "${!#}" | jq --raw-output "${!#}" ;;
    # The landing queue's read of the pull request (land_queue.rs). It names the repository after the worktree's
    # origin, which here is a directory of the sandbox.
    "api -i repos/"*"/pulls/5046")
      printf 'HTTP/2.0 200 OK\n\n'
      rest_pull ""
      ;;
    # pr-merge writes the screenshots status on the merge head; the call log keeps it.
    "api --hostname github.com --method POST repos/chnlich/charlie-bot/statuses/"*) ;;
    *"/issues/5046/comments"*) jq -c .comments "$GH_COMMENTS" | jq --raw-output "${!#}" ;;
    "api -i repos/"*"/commits/"*"/check-runs"*)
      printf 'HTTP/2.0 200 OK\n\n'
      cat "$GH_CHECK_RUNS"
      ;;
    *)
      printf '%s\n' "$*" >> "$GH_CALL_LOG"
      printf 'the gh stand-in has no answer for: %s\n' "$*" >&2
      exit 1
      ;;
  esac
fi
printf '%s\n' "$*" >> "$GH_CALL_LOG"
if [[ "$1" != api && "$1 $2" != 'pr create' && "$1 $2" != 'pr merge' && "$1 $2" != 'pr comment' ]]; then
  printf 'the gh stand-in has no answer for: %s\n' "$*" >&2
  exit 1
fi
if [[ "$1 $2" == 'pr merge' && -n "${GH_MERGE_REFUSED-}" ]]; then
  printf '%s\n' 'the merge was refused' >&2
  exit 1
fi
if [[ "$1 $2" == 'pr merge' ]]; then
  while [[ $# -gt 0 ]]; do
    if [[ "$1" == --body-file ]]; then cp "$2" "$GH_MERGE_BODY"; fi
    shift
  done
fi
if [[ "$1 $2" == 'pr comment' ]]; then
  while [[ $# -gt 0 ]]; do
    if [[ "$1" == --body-file ]]; then cp "$2" "$GH_COMMENT_BODY"; fi
    shift
  done
fi
"#;

/// An older head that the pull request was rebased or fixed from.
const OLDER_SHA: &str = "89abcdef0123456789abcdef0123456789abcdef";
/// The squash commit that GitHub reports as the merged pull request's merge commit.
const MERGE_SHA: &str = "fedcba9876543210fedcba9876543210fedcba98";
/// The synthetic pull request's head branch, which is the round's own branch, and two branches of other live work.
const HEAD_BRANCH: &str = "improve/perf/topic-slug";
const OTHER_CLAIMANT: &str = "charliebot/task-1795416635-2e6cf3d4";
const OTHER_CLAIMANT_TWO: &str = "improve/ux/other-topic";
/// The review's stdout for a verdict with no issues, and for one with a finding at the bar of confidence 80.
const CLEAN_REVIEW: &str =
  "Code review: no issues found.\nScope: commits a1 and files web/static/ui.js.\n";
const FINDING_REVIEW: &str = "- The panel drops its first row (confidence 85) — web/static/ui.js: the loop bound is one short.\n";

/// The comment that `pr-comment --verdict-head <sha>` posts: the head line, a blank line, then the review's stdout.
fn verdict_comment(sha: &str, review: &str) -> String {
  format!("Review verdict on {sha}\n\n{review}")
}

/// The skills directory that the round's runner exports as `IMPROVE_SKILLS_DIR`.
const ROUND_SKILLS: &str = "/synthetic/improve/runner/bin/0123456789abcdef/skills";

/// A kit revision that the runner's checkout does not hold: a refusal names it.
const ABSENT_REVISION: &str = "fedcba9876543210fedcba9876543210fedcba98";

/// Makes the runner's checkout under the sandbox's home, `$HOME/improve/runner/charlie-bot`: a repository with one commit
/// per entry of `rules`, each commit's `skills/` tree holding that entry's text. Returns each commit's full sha, in
/// order. A merge outside a round reads a kit revision's skills from these commits.
fn runner_checkout(sandbox: &Sandbox, env: &Env, rules: &[&str]) -> Vec<String> {
  let checkout = sandbox.root().join("improve/runner/charlie-bot");
  std::fs::create_dir_all(&checkout).unwrap();
  git_in(env, &checkout, &["init", "-q", "-b", "main"]);
  let rule = checkout.join("skills/writing-style/genres/code.md");
  std::fs::create_dir_all(rule.parent().unwrap()).unwrap();
  rules
    .iter()
    .enumerate()
    .map(|(index, text)| {
      std::fs::write(&rule, text).unwrap();
      git_in(env, &checkout, &["add", "skills"]);
      let message = format!("kit revision {index}");
      git_in(
        env,
        &checkout,
        &[
          "-c",
          "user.name=Example",
          "-c",
          "user.email=123+example@users.noreply.github.com",
          "commit",
          "-q",
          "-m",
          &message,
        ],
      );
      git_in(env, &checkout, &["rev-parse", "HEAD"])
    })
    .collect()
}

/// One `Read` call of `path`, as a round's or a review's event log holds it.
fn read_call(path: &str) -> String {
  serde_json::json!({"type": "assistant", "message": {"content": [
    {"type": "tool_use", "id": "toolu_read", "name": "Read", "input": {"file_path": path}}
  ]}})
  .to_string()
}

/// One `Bash` call of `command`, as a round's or a review's event log holds it.
fn bash_call(command: &str) -> String {
  serde_json::json!({"type": "assistant", "message": {"content": [
    {"type": "tool_use", "id": "toolu_bash", "name": "Bash", "input": {"command": command}}
  ]}})
  .to_string()
}

/// The screenshot names that `MergeWorld::write_screenshots(count)` writes, in its order.
fn shot_names(count: usize) -> Vec<String> {
  window_sizes()
    .iter()
    .flat_map(|size| {
      (0..count).map(move |copy| format!("shot-{}-{}-{copy}.png", size.width, size.height))
    })
    .collect()
}

/// A pull request body that names each of `names` by its file name, then carries `rest`.
fn body_naming(names: &[String], rest: &str) -> String {
  let list: String = names.iter().map(|name| format!("- {name}\n")).collect();
  format!("## Evidence\nDemo: {DEMO_FILE}\n{list}{rest}")
}

/// One synthetic pull request for `pr-merge`: the changed paths, the title and body, the draft state, the call log and
/// the copied squash message, plus an evidence directory the caller fills with screenshots.
struct MergeWorld {
  sandbox: Sandbox,
  env: Env,
  /// The pull request's head: a real commit, present in the sandbox worktree and on its origin.
  head: String,
  gh_log: PathBuf,
  merge_body: PathBuf,
  comment_body: PathBuf,
  comments: PathBuf,
  evidence: PathBuf,
  pr_draft: PathBuf,
  readback: PathBuf,
  round_events: PathBuf,
  /// The `TMPDIR` of every run: pr-merge's temp directory is made here, so each exit path must leave this empty.
  scratch: PathBuf,
  /// The cgroup that `CHARLIEBOT_SESSION_CGROUP` names: an in-round merge's holder job moves into it. The world holds it
  /// until its drop ends and removes it.
  _round_cgroup: RoundCgroup,
}

impl MergeWorld {
  /// A pull request at the sandbox's head commit whose newest verdict comment reports no issues on that head. Its
  /// readback after the merge reports it merged at that head, until a test replaces the readback.
  fn new(changed: &str, pr_body: &str) -> MergeWorld {
    let sandbox = Sandbox::new();
    let home = pattern_home(&sandbox);
    let gh_log = sandbox.root().join("gh-calls.log");
    let env = post_env(&sandbox, &home, &gh_log);
    sandbox.stub("gh", MERGE_GH_STUB);
    // Every merge holds the landing queue's turn on origin, so the sandbox is a worktree whose origin is a bare
    // repository, and the pull request's head is a commit in both. The queue keys an entry by the head's check
    // completion, which the gh stub answers from a fixed check-runs document.
    let origin = sandbox.dir("origin.git");
    let root = sandbox.root();
    git_in(
      &env,
      root,
      &[
        "init",
        "-q",
        "--bare",
        "--initial-branch=main",
        origin.to_str().expect("the origin path is UTF-8"),
      ],
    );
    harness::install_pre_receive_leak_scan(&origin, sandbox.root())
      .expect("the origin leak scanner is installed");
    git_in(&env, root, &["init", "-q", "-b", "main"]);
    git_in(&env, root, &["remote", "add", "origin", &format!("file://{}", origin.display())]);
    std::fs::write(root.join("tracked.txt"), "base\n").unwrap();
    git_in(&env, root, &["add", "tracked.txt"]);
    git_in(&env, root, &["commit", "-q", "-m", "base"]);
    git_in(&env, root, &["push", "-q", "origin", "main"]);
    git_in(&env, root, &["commit", "-q", "--allow-empty", "-m", "pr head"]);
    git_in(&env, root, &["push", "-q", "origin", "HEAD:refs/heads/improve/pr-head"]);
    let head = git_in(&env, root, &["rev-parse", "HEAD"]);
    let check_runs = root.join("check-runs.json");
    std::fs::write(&check_runs, r#"{"check_runs":[{"completed_at":"2026-11-27T00:00:00Z"}]}"#)
      .unwrap();
    let changed_paths = sandbox.root().join("changed-paths");
    let pr_title = sandbox.root().join("pr-title");
    let pr_body_file = sandbox.root().join("pr-body");
    let merge_body = sandbox.root().join("merge-body");
    let comment_body = sandbox.root().join("comment-body");
    let comments = sandbox.root().join("comments.json");
    let pr_draft = sandbox.root().join("pr-draft");
    std::fs::write(&changed_paths, changed).unwrap();
    std::fs::write(&pr_title, "Improve the status panel\n").unwrap();
    std::fs::write(&pr_body_file, pr_body).unwrap();
    std::fs::write(&pr_draft, "false\n").unwrap();
    let mut env = env;
    env.insert("GH_CHANGED_PATHS".to_string(), changed_paths.display().to_string());
    env.insert("GH_PR_TITLE".to_string(), pr_title.display().to_string());
    env.insert("GH_PR_BODY".to_string(), pr_body_file.display().to_string());
    env.insert("GH_PR_DRAFT".to_string(), pr_draft.display().to_string());
    env.insert("GH_MERGE_BODY".to_string(), merge_body.display().to_string());
    env.insert("GH_COMMENT_BODY".to_string(), comment_body.display().to_string());
    env.insert("GH_COMMENTS".to_string(), comments.display().to_string());
    env.insert("GH_HEAD_SHA".to_string(), head.clone());
    env.insert("GH_HEAD_BRANCH".to_string(), HEAD_BRANCH.to_string());
    env.insert("GH_CHECK_RUNS".to_string(), check_runs.display().to_string());
    // A merge waits for the landing queue's turn, which pauses for 30 s in production twice: the queue polls origin
    // every CHARLIEBOT_LAND_QUEUE_POLL_MS, and merge-turn.sh reads the head every MERGE_TURN_WATCH_SECS. A landing's
    // check waits read GitHub every CHARLIEBOT_LAND_QUEUE_CHECK_POLL_MS, which is 30 s in production. These test
    // values keep every merge test from pausing for any of them.
    env.insert("CHARLIEBOT_LAND_QUEUE_POLL_MS".to_string(), "50".to_string());
    env.insert("CHARLIEBOT_LAND_QUEUE_CHECK_POLL_MS".to_string(), "50".to_string());
    env.insert("MERGE_TURN_WATCH_SECS".to_string(), "1".to_string());
    let evidence = sandbox.dir("evidence");
    // The round's launch directory already holds its in-flight list; add an empty event log until a test writes its
    // tool calls.
    let launch =
      PathBuf::from(env.get("IMPROVE_LAUNCH_DIR").expect("post_env sets IMPROVE_LAUNCH_DIR"));
    let round_events = launch.join("round-events.ndjson");
    std::fs::write(&round_events, "").unwrap();
    // The fixture's pull requests name the session `abc` in their View lines, and the round's launch record lists it.
    write_live_sessions(&launch, &["abc"]);
    env.insert("IMPROVE_SKILLS_DIR".to_string(), ROUND_SKILLS.to_string());
    let readback = sandbox.root().join("readback.json");
    env.insert("GH_READBACK".to_string(), readback.display().to_string());
    let scratch = sandbox.dir("scratch-tmp");
    env.insert("TMPDIR".to_string(), scratch.display().to_string());
    // A round's merge runs its holder job through round-job.sh, which starts the job only in the cgroup this names.
    let round_cgroup = RoundCgroup::new();
    env.insert("CHARLIEBOT_SESSION_CGROUP".to_string(), round_cgroup.path().display().to_string());
    let world = MergeWorld {
      sandbox,
      env,
      head,
      gh_log,
      merge_body,
      comment_body,
      comments,
      evidence,
      pr_draft,
      readback,
      round_events,
      scratch,
      _round_cgroup: round_cgroup,
    };
    world.set_comments(&[verdict_comment(&world.head, CLEAN_REVIEW)]);
    world.set_readback("MERGED", &world.head);
    world
  }

  /// A pull request merged outside a round: the environment names no round, and the round's facts sit in the evidence
  /// directory, as the runner keeps them at the round's end. The round's kit revision is a commit of the runner's
  /// checkout, which holds its skills tree.
  fn outside_round(changed: &str, pr_body: &str) -> MergeWorld {
    let mut world = MergeWorld::new(changed, pr_body);
    world.env.remove("IMPROVE_LAUNCH_DIR");
    world.env.remove("IMPROVE_SKILLS_DIR");
    world.env.remove("CHARLIEBOT_SESSION_CGROUP");
    std::fs::write(world.evidence.join("inflight-files.txt"), "").unwrap();
    write_claim_dir(&world.claims_dir(), "");
    std::fs::write(world.evidence.join("repository"), format!("{ROUND_REPOSITORY}\n")).unwrap();
    let revision =
      runner_checkout(&world.sandbox, &world.env, &["the round's kit rule\n"]).remove(0);
    std::fs::write(world.evidence.join("kit-revision"), format!("{revision}\n")).unwrap();
    world.round_events = world.evidence.join("round-events.ndjson");
    std::fs::write(&world.round_events, "").unwrap();
    world
  }

  /// The claim directory of an outside-round merge: the list that merge-outside-round-fresh.sh builds at merge time.
  fn claims_dir(&self) -> PathBuf {
    self.sandbox.root().join("claims")
  }

  /// The skills directory that the evidence's kit revision names, as a round at that revision names it:
  /// `$HOME/improve/runner/bin/<revision>/skills`. The host need not keep that directory.
  fn skills_dir(&self) -> PathBuf {
    let revision = std::fs::read_to_string(self.evidence.join("kit-revision")).unwrap();
    self.sandbox.root().join("improve/runner/bin").join(revision.trim()).join("skills")
  }

  /// `pr-merge` outside a round: `--evidence-dir` names this world's evidence directory, and `args` follow it.
  fn merge_from_evidence(&self, args: &[&str]) -> Run {
    self.merge_from_evidence_with_env(args, &[])
  }

  /// `pr-merge` outside a round with `extra` environment: `--evidence-dir` names this world's evidence directory.
  fn merge_from_evidence_with_env(&self, args: &[&str], extra: &[(&str, &str)]) -> Run {
    let evidence = self.evidence.display().to_string();
    let claims = self.claims_dir().display().to_string();
    let mut all = vec!["--claims-dir", claims.as_str(), "--evidence-dir", evidence.as_str()];
    all.extend_from_slice(args);
    self.merge_with_env(&all, extra)
  }

  /// The names left under the scratch `TMPDIR`, sorted.
  fn scratch_entries(&self) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(&self.scratch)
      .expect("the scratch TMPDIR exists")
      .map(|entry| {
        entry.expect("a readable scratch entry").file_name().to_string_lossy().into_owned()
      })
      .collect();
    names.sort();
    names
  }

  /// Asserts that pr-merge removed its temp directory, which holds the credential values. `context` names the exit.
  /// A round's TMPDIR also holds the merge's holder directory (merge-turn.sh), which a call that a signal cuts leaves:
  /// it holds the holder's relay files and no credential values, and the next pr-merge for the pull request removes it.
  fn assert_temp_dirs_removed(&self, context: &str) {
    let left: Vec<String> = self
      .scratch_entries()
      .into_iter()
      .filter(|name| !(name == "merge-turn" && self.env.contains_key("CHARLIEBOT_SESSION_CGROUP")))
      .collect();
    assert!(left.is_empty(), "pr-merge left {left:?} in its TMPDIR; {context}");
  }

  /// Whether the holder of the merge's directory has written its result, which its exit trap writes last: its temp
  /// directory is gone and its entry is released once it has.
  fn holder_result_written(&self) -> bool {
    std::fs::read_dir(self.scratch.join("merge-turn"))
      .map(|launches| {
        launches
          .filter_map(Result::ok)
          .any(|launch| launch.path().join("5046").join("done").exists())
      })
      .unwrap_or(false)
  }

  /// Writes the pull request as GitHub reads it after the merge: its state, its head and, for a merged pull request
  /// only, its merge commit.
  fn set_readback(&self, state: &str, head: &str) {
    let merged = state == "MERGED";
    let readback = serde_json::json!({
      "number": 5046,
      "state": if merged { "closed".to_string() } else { state.to_lowercase() },
      "merged_at": merged.then_some("2026-01-01T00:00:00Z"),
      "head": { "sha": head },
      "merge_commit_sha": merged.then_some(MERGE_SHA),
    });
    std::fs::write(&self.readback, readback.to_string()).unwrap();
  }

  /// The merge is pinned to the head that passed the verdict and evidence checks.
  fn expected_merge_call(&self) -> String {
    format!("pr merge --squash 5046 --match-head-commit {} --repo {ROUND_REPOSITORY}", self.head)
  }

  /// Replaces the pull request's comments, oldest first.
  fn set_comments(&self, bodies: &[String]) {
    let comments: Vec<Value> =
      bodies.iter().map(|body| serde_json::json!({ "body": body })).collect();
    std::fs::write(&self.comments, serde_json::json!({ "comments": comments }).to_string())
      .unwrap();
  }

  /// Writes `count` PNGs at each window size into the evidence directory.
  fn write_screenshots(&self, count: usize) {
    write_window_shots(&self.evidence, count);
    write_demo(&self.evidence);
  }

  /// Writes the review record of a review that read each of `reads` and the approved demo, which a web change's review
  /// reads as well, as `charliebot backend run` writes its `events.ndjson`.
  fn review_record(&self, reads: &[String]) -> PathBuf {
    let path = self.sandbox.root().join("events.ndjson");
    let reads: Vec<String> =
      reads.iter().cloned().chain(std::iter::once(DEMO_FILE.to_string())).collect();
    write_review_record(&path, &self.evidence, &reads);
    path
  }

  /// Writes the round's event log from `lines`: the stream-json of its tool calls, as the round's runner keeps it.
  fn round(&self, lines: &[String]) {
    std::fs::write(&self.round_events, lines.join("\n") + "\n").unwrap();
  }

  /// Writes a review's event log from `lines` in the sandbox and returns its path, for `--review-record`.
  fn review_events(&self, lines: &[String]) -> PathBuf {
    let path = self.sandbox.root().join("review-events.ndjson");
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    path
  }

  /// Pushes OTHER_CLAIMANT to the sandbox origin as one commit on main that writes `path`, then returns the sandbox
  /// worktree to the head, so the claim's merge with the head is computed.
  fn push_claimant_branch(&self, path: &str) {
    let root = self.sandbox.root();
    self.git(&["switch", "-q", "-c", OTHER_CLAIMANT, "main"]);
    std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
    std::fs::write(root.join(path), "claimant edit\n").unwrap();
    self.git(&["add", path]);
    self.git(&["commit", "-q", "-m", "claimant edit"]);
    self.git(&["push", "-q", "origin", OTHER_CLAIMANT]);
    self.git(&["switch", "-q", "--detach", &self.head]);
  }

  fn merge(&self, args: &[&str]) -> Run {
    let mut command = harness::command("bash", &self.env);
    command.arg(github_post()).arg("pr-merge").args(args);
    run_in(&mut command, self.sandbox.root())
  }

  fn comment(&self, args: &[&str]) -> Run {
    let mut command = harness::command("bash", &self.env);
    command.arg(github_post()).arg("pr-comment").args(args);
    run_in(&mut command, self.sandbox.root())
  }

  fn merge_calls(&self) -> Vec<String> {
    gh_log_lines(&self.gh_log).into_iter().filter(|line| line.starts_with("pr merge")).collect()
  }

  /// Runs one git command in the sandbox worktree and returns its trimmed stdout.
  fn git(&self, args: &[&str]) -> String {
    git_in(&self.env, self.sandbox.root(), args)
  }

  /// The landing queue's live refs on the sandbox origin, as (name, sha) pairs.
  fn queue_refs(&self) -> Vec<(String, String)> {
    self
      .git(&["ls-remote", "origin", "refs/land-turn/main", "refs/land-queue/*"])
      .lines()
      .filter_map(|line| {
        line.split_once('\t').map(|(sha, name)| (name.to_string(), sha.to_string()))
      })
      .collect()
  }

  /// The name on the turn's heartbeat commit, when the turn is held.
  fn turn_holder(&self) -> Option<String> {
    let (_, sha) = self.queue_refs().into_iter().find(|(name, _)| name == "refs/land-turn/main")?;
    Some(self.git(&["show", "-s", "--format=%s", &sha]))
  }

  /// The waiting entries in name order.
  fn entry_refs(&self) -> Vec<(String, String)> {
    self.queue_refs().into_iter().filter(|(name, _)| name.starts_with("refs/land-queue/")).collect()
  }

  /// A heartbeat commit on the pull request's head, stamped now, named `holder`.
  fn beat_commit(&self, holder: &str) -> String {
    let stamp = format!(
      "@{} +0000",
      SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock reads after 1970")
        .as_secs()
    );
    let mut command = harness::command("git", &self.env);
    command
      .current_dir(self.sandbox.root())
      .args([
        "-c",
        "commit.gpgsign=false",
        "commit-tree",
        "--no-gpg-sign",
        "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
        "-p",
        &self.head,
        "-m",
        holder,
      ])
      .env("GIT_AUTHOR_DATE", &stamp)
      .env("GIT_COMMITTER_DATE", &stamp);
    let run = run(&mut command);
    assert_eq!(run.code, 0, "git commit-tree: {}", run.describe());
    run.stdout.trim().to_string()
  }

  /// Holds the turn as `holder`.
  fn hold_turn(&self, holder: &str) {
    let sha = self.beat_commit(holder);
    self.git(&["push", "-q", "origin", &format!("{sha}:refs/land-turn/main")]);
  }

  /// Creates a waiting entry for the pull request as `round-launch`, keyed by `key`.
  fn hold_entry(&self, key: &str) -> String {
    let refname = format!("refs/land-queue/{key}-5046-round-launch");
    let sha = self.beat_commit(&refname);
    self.git(&["push", "-q", "origin", &format!("{sha}:{refname}")]);
    refname
  }

  /// Deletes one queue ref with a lease on the value it holds.
  fn delete_ref(&self, refname: &str) {
    let listed = self.git(&["ls-remote", "origin", refname]);
    let sha = listed
      .split_once('\t')
      .map(|(sha, _)| sha.to_string())
      .expect("the ref is held before it is deleted");
    self.git(&[
      "push",
      "-q",
      &format!("--force-with-lease={refname}:{sha}"),
      "origin",
      &format!(":{refname}"),
    ]);
  }

  /// The pr-merge command with `extra` environment, for a test that runs it in the background.
  fn merge_command(&self, args: &[&str], extra: &[(&str, &str)]) -> Command {
    let mut env = self.env.clone();
    for (name, value) in extra {
      env.insert((*name).to_string(), (*value).to_string());
    }
    let mut command = harness::command("bash", &env);
    command.arg(github_post()).arg("pr-merge").args(args).current_dir(self.sandbox.root());
    command
  }

  /// Runs pr-merge with `extra` environment.
  fn merge_with_env(&self, args: &[&str], extra: &[(&str, &str)]) -> Run {
    run(&mut self.merge_command(args, extra))
  }
}

/// Starts `command` in a thread and returns the channel its run arrives on.
fn spawn_merge(mut command: Command) -> Receiver<Run> {
  let (sender, receiver) = std::sync::mpsc::channel();
  std::thread::spawn(move || {
    let output = command.output().expect("pr-merge runs");
    sender
      .send(Run {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
      })
      .expect("the test receives the run");
  });
  receiver
}

/// Polls the sandbox origin until a waiting entry appears, or the limit runs out.
fn wait_for_entry(world: &MergeWorld, limit: Duration) -> (String, String) {
  let start = Instant::now();
  loop {
    if let Some(entry) = world.entry_refs().into_iter().next() {
      return entry;
    }
    assert!(start.elapsed() < limit, "no waiting entry appeared within {limit:?}");
    std::thread::sleep(Duration::from_millis(20));
  }
}

/// Polls until `name`'s heartbeat differs from `old_sha`, or the limit runs out.
fn wait_for_new_beat(world: &MergeWorld, name: &str, old_sha: &str, limit: Duration) -> String {
  let start = Instant::now();
  loop {
    if let Some((_, sha)) = world.entry_refs().into_iter().find(|(refname, _)| refname == name)
      && sha != old_sha
    {
      return sha;
    }
    assert!(start.elapsed() < limit, "the entry {name} did not heartbeat within {limit:?}");
    std::thread::sleep(Duration::from_millis(20));
  }
}

/// Polls until the entry `name` exists again, or the limit runs out.
fn wait_for_named_entry(world: &MergeWorld, name: &str, limit: Duration) -> (String, String) {
  let start = Instant::now();
  loop {
    if let Some(entry) = world.entry_refs().into_iter().find(|(refname, _)| refname == name) {
      return entry;
    }
    assert!(start.elapsed() < limit, "the entry {name} did not come back within {limit:?}");
    std::thread::sleep(Duration::from_millis(20));
  }
}

/// Starts the pr-merge `command` in its own process group, waits for its entry to appear, then sends SIGTERM to the
/// group, as a cut tool call does, so the waiting shell and its `acquire` child both receive it. Returns the entry's
/// name and the shell's exit status.
fn terminate_waiting_merge(world: &MergeWorld, mut command: Command) -> (String, ExitStatus) {
  use std::os::unix::process::CommandExt;
  command.process_group(0);
  let mut child = command.spawn().expect("pr-merge runs");
  let (name, _) = wait_for_entry(world, Duration::from_secs(20));
  // The process group the shell leads, read from /proc, since the signal must reach the waiting shell and the
  // `acquire` child it runs, as a cut tool call reaches them.
  let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.id())).expect("the shell runs");
  let group: u32 = stat
    .rsplit(") ")
    .next()
    .expect("the stat holds the state fields")
    .split_whitespace()
    .nth(2)
    .expect("pgrp")
    .parse()
    .expect("pgrp is a number");
  // SAFETY: the signal goes to the process group the signalled shell leads, the group a cut tool call signals.
  let sent = unsafe { libc::kill(-(group as libc::pid_t), libc::SIGTERM) };
  assert_eq!(sent, 0, "the signal reaches the process group {} of pid {}", group, child.id());
  let status = child.wait().expect("the signalled pr-merge exits");
  (name, status)
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_web_page_change_whose_evidence_lacks_a_window_size() {
  let world =
    MergeWorld::new("web/static/ui.js\nrust/crates/x/src/lib.rs\n", "View: /?session=abc\n");
  world.write_screenshots(1);

  let run = world.merge(&["--evidence-dir", world.evidence.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("screenshot"), "{}", run.stderr);
  assert!(
    world.merge_calls().is_empty(),
    "nothing may merge: {}\n{}",
    world.merge_calls().join("\n"),
    run.describe()
  );
  assert!(!world.merge_body.exists(), "no squash message was written");
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_web_page_change_without_a_view_line() {
  let names = shot_names(2);
  let world = MergeWorld::new("web/static/ui.js\n", &body_naming(&names, "before and after.\n"));
  world.write_screenshots(2);
  let record = world.review_record(&names);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("the body has no View line"), "{}", run.stderr);
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_view_value_that_is_not_a_path_and_query() {
  // A bare word and a value with a scheme and host both fail the value's form, and each refusal names the value.
  for value in ["diff", "https://view.example.invalid/host-auth"] {
    let names = shot_names(2);
    let world =
      MergeWorld::new("web/static/ui.js\n", &body_naming(&names, &format!("\nView: {value}\n")));
    world.write_screenshots(2);
    let record = world.review_record(&names);

    let run = world.merge(&[
      "--evidence-dir",
      world.evidence.to_str().unwrap(),
      "--review-record",
      record.to_str().unwrap(),
      "5046",
    ]);

    assert_eq!(run.code, 2, "{value}: {}", run.describe());
    assert!(run.stderr.contains("PR 5046"), "{value}: {}", run.stderr);
    assert!(run.stderr.contains(&format!("names `{value}`")), "{value}: {}", run.stderr);
    assert!(world.merge_calls().is_empty(), "{value}: nothing may merge: {}", run.describe());
    assert!(!world.merge_body.exists(), "{value}: no squash message was written");
  }
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_web_page_change_whose_review_record_lacks_a_read_of_a_named_screenshot() {
  let names = shot_names(2);
  let world =
    MergeWorld::new("web/static/ui.js\n", &body_naming(&names, "\nView: /?session=abc\n"));
  world.write_screenshots(2);
  let record = world.review_record(&names[1..]);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 2, "{}", run.describe());
  let first_shot = shot_names(1).remove(0);
  assert!(run.stderr.contains(&format!("shows no read of {first_shot}")), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
  assert!(!world.merge_body.exists(), "no squash message was written");
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_web_page_change_without_a_review_record() {
  let names = shot_names(2);
  let world =
    MergeWorld::new("web/static/ui.js\n", &body_naming(&names, "\nView: /?session=abc\n"));
  world.write_screenshots(2);

  let run = world.merge(&["--evidence-dir", world.evidence.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("--review-record"), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_the_pre_review_record_that_pr_create_built_and_takes_the_review_record() {
  let names = shot_names(2);
  let body = body_naming(&names, "\nView: /?session=abc\n");
  // pr-create checks the round's screenshots against the pre-review record it builds, and deletes it when it exits.
  let creating = Sandbox::new();
  let (mut env, _gh_log, _home) = post(&creating);
  let clone = web_push_repo(&creating, &env);
  let evidence = creating.dir("evidence");
  write_window_shots(&evidence, 2);
  write_demo(&evidence);
  let body_path = body_file(&creating, "body.md", &body);
  charliebot_recording_review_record(&creating);
  let copy = creating.root().join("pre-review-record.ndjson");
  env.insert("RECORD_COPY".to_string(), copy.display().to_string());
  let created = pr_create_with_evidence(&env, &clone, &body_path, &evidence);
  assert_eq!(created.code, 0, "{}", created.describe());

  // Its reads match the body, so the screenshot check alone would pass it: pr-merge refuses it by its first line.
  let world = MergeWorld::new("web/static/ui.js\n", &body);
  world.write_screenshots(2);
  let pre_review = world.sandbox.root().join("pre-review-record.ndjson");
  std::fs::copy(&copy, &pre_review).expect("the pre-review record is copied");
  let evidence_arg = world.evidence.to_str().unwrap();
  let refused = world.merge(&[
    "--evidence-dir",
    evidence_arg,
    "--review-record",
    pre_review.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(refused.code, 2, "{}", refused.describe());
  assert!(
    refused.stderr.contains("is a pre-review record that pr-create wrote"),
    "{}",
    refused.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", refused.describe());
  assert!(!world.merge_body.exists(), "no squash message was written");

  // The review's own record of the same reads passes in the same world, so the refusal is the record's line alone.
  let review = world.review_record(&names);
  let merged = world.merge(&[
    "--evidence-dir",
    evidence_arg,
    "--review-record",
    review.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(merged.code, 0, "{}", merged.describe());
  assert_eq!(world.merge_calls().len(), 1, "{}", merged.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_web_page_change_whose_top_level_holds_a_screenshot_the_body_does_not_name()
{
  let names = shot_names(2);
  let world =
    MergeWorld::new("web/static/ui.js\n", &body_naming(&names, "\nView: /?session=abc\n"));
  world.write_screenshots(2);
  // A side shot left at a window size beside the pair: the merge's check accepts it, but the layout does not.
  let first = window_sizes()[0];
  let tray = format!("after-tray-{}-{}.png", first.width, first.height);
  write_png(&world.evidence.join(&tray), first.width, first.height);
  let record = world.review_record(&names);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(&tray), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
  assert!(!world.merge_body.exists(), "no squash message was written");
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_of_a_non_web_change_needs_no_evidence_directory() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_carries_the_view_line_into_the_squash_message() {
  let names = shot_names(2);
  let world =
    MergeWorld::new("web/static/ui.js\n", &body_naming(&names, "\nView: /?session=abc\n"));
  world.write_screenshots(2);
  let record = world.review_record(&names);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 0, "{}", run.describe());
  let calls = world.merge_calls();
  assert_eq!(calls.len(), 1, "{}", run.describe());
  assert!(calls[0].starts_with("pr merge --squash 5046"), "{}", calls[0]);
  assert!(calls[0].contains(&format!("--match-head-commit {}", world.head)), "{}", calls[0]);
  assert!(calls[0].contains("--subject Improve the status panel"), "{}", calls[0]);
  let message = std::fs::read_to_string(&world.merge_body).expect("the squash message was written");
  // The View line moves out of the body copy so the squash commit carries it once.
  assert_eq!(
    message.lines().filter(|line| line.starts_with("View: ")).count(),
    1,
    "each View line lands once: {message}"
  );
  assert!(message.lines().any(|line| line == "View: /?session=abc"), "{message}");
  assert!(
    message.contains("## Evidence"),
    "the pull request body stays in the squash message: {message}"
  );
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_prints_the_pr_number_reviewed_head_merge_commit_and_state_read_back_from_github() {
  let names = shot_names(2);
  let world =
    MergeWorld::new("web/static/ui.js\n", &body_naming(&names, "\nView: /?session=abc\n"));
  world.write_screenshots(2);
  let record = world.review_record(&names);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 0, "{}", run.describe());
  // The title and body checks of a web change print nothing on a pass, so stdout is the merge result alone.
  assert_eq!(
    run.stdout,
    format!(
      "PR 5046\nReviewed head: {0}\nGitHub head: {0}\nMerge commit: {MERGE_SHA}\nState: MERGED\n",
      world.head
    ),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_whose_readback_does_not_show_the_merge_exits_4_and_claims_no_result() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", CLEAN_BODY);
  world.set_readback("OPEN", &world.head);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 4, "{}", run.describe());
  assert!(run.stderr.contains("OPEN"), "the readback's state is named: {}", run.describe());
  // The report carries the readback: GitHub reads the pull request open, so it names no merge commit.
  assert!(
    run.stdout.contains("State: OPEN\n"),
    "the report names the open state: {}",
    run.describe()
  );
  assert!(
    !run.stdout.contains("Merge commit:"),
    "an open pull request names no merge commit: {}",
    run.describe()
  );
  assert_eq!(world.merge_calls().len(), 1, "the merge was sent once: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_whose_merged_head_is_not_the_reviewed_head_exits_4() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", CLEAN_BODY);
  world.set_readback("MERGED", OLDER_SHA);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 4, "{}", run.describe());
  assert!(run.stderr.contains(OLDER_SHA), "the merged head is named: {}", run.describe());
  // The report states GitHub's head, which is not the reviewed head, so no reviewed-head merge is claimed.
  assert!(
    run.stdout.contains(&format!("GitHub head: {OLDER_SHA}\n")),
    "the report names GitHub's head: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_diff_that_changes_a_claimed_path_and_names_each_claimant() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\nrust/crates/y/src/main.rs\n", CLEAN_BODY);
  let claims = [
    ("rust/crates/x/src/lib.rs", OTHER_CLAIMANT),
    ("rust/crates/y/src/main.rs", OTHER_CLAIMANT_TWO),
  ];
  write_inflight_list(&world.env, &claims);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  for (path, claimant) in claims {
    assert!(
      run.stderr.lines().any(|line| line.contains(path) && line.contains(claimant)),
      "{}",
      run.stderr
    );
  }
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_allows_a_diff_claimed_only_by_its_own_branch_or_not_at_all() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", CLEAN_BODY);
  write_inflight_list(
    &world.env,
    &[("rust/crates/x/src/lib.rs", HEAD_BRANCH), ("docs/unrelated.md", OTHER_CLAIMANT)],
  );

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls().len(), 1, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_allows_a_diff_whose_only_claim_is_absent_from_origin_main() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", CLEAN_BODY);
  write_inflight_list_lines(
    &world.env,
    &[format!("rust/crates/x/src/lib.rs\t{OTHER_CLAIMANT}\t{ABSENT_ON_MAIN}")],
  );

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls().len(), 1, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_passes_a_claim_whose_merge_with_the_head_is_clean_and_names_it() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", CLEAN_BODY);
  world.push_claimant_branch("rust/crates/x/src/lib.rs");
  write_inflight_list(&world.env, &[("rust/crates/x/src/lib.rs", OTHER_CLAIMANT)]);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| line.contains("claim passed") && line.contains(OTHER_CLAIMANT)),
    "the passed claim names its branch: {}",
    run.stderr
  );
  assert_eq!(world.merge_calls().len(), 1, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_claim_whose_claimant_branch_origin_lacks_and_names_the_cause() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", CLEAN_BODY);
  const UNPUSHED: &str = "charliebot/task-not-pushed";
  write_inflight_list(&world.env, &[("rust/crates/x/src/lib.rs", UNPUSHED)]);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| {
      line.contains("rust/crates/x/src/lib.rs")
        && line.contains(UNPUSHED)
        && line.contains("cannot read the claimant ref")
    }),
    "the refusal names the path, the claimant and the cause: {}",
    run.stderr
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_draft_pull_request() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nmeasurements pending.\n");
  std::fs::write(&world.pr_draft, "true\n").unwrap();

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("a draft waits for its measurements"), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_pr_without_a_verdict_comment() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.set_comments(&["improve-waiting: main repair held by another direction".to_string()]);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("has no review verdict comment"), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_verdict_that_names_an_older_head() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.set_comments(&[verdict_comment(OLDER_SHA, CLEAN_REVIEW)]);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(OLDER_SHA) && run.stderr.contains(&world.head), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_verdict_on_the_head_that_reports_findings() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.set_comments(&[verdict_comment(&world.head, FINDING_REVIEW)]);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("reports findings"), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_passes_a_clean_verdict_on_the_head() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_reads_the_newest_verdict_after_a_fix_and_its_rerun() {
  // The round's fix moves the head to the pull request's head, and the rerun of the same review posts a clean verdict
  // on it.
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.set_comments(&[
    verdict_comment(OLDER_SHA, FINDING_REVIEW),
    verdict_comment(&world.head, CLEAN_REVIEW),
  ]);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_round_whose_event_log_reads_a_skill_outside_its_skills_dir() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  let stale = "/synthetic/checkout/skills/improve-worker/SKILL.md";
  world
    .round(&[read_call(stale), read_call(&format!("{ROUND_SKILLS}/writing-style/genres/code.md"))]);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains(&format!("skill read outside {ROUND_SKILLS}: {stale}")),
    "{}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_review_record_that_reads_a_skill_outside_its_skills_dir() {
  // A host copy of a skill file: a review that reads it has left the round's skills.
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.round(&[read_call(&format!("{ROUND_SKILLS}/writing-style/genres/code.md"))]);
  let stale = "~/.claude/skills/writing-style/genres/commits-and-prs.md";
  let review = world.review_events(&[bash_call(&format!("cat {stale}"))]);

  let run = world.merge(&["--review-record", review.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains(&format!("skill read outside {ROUND_SKILLS}: {stale}")),
    "{}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_passes_a_round_and_review_that_read_only_their_skills_dir_and_cite_skills_in_a_commit()
 {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  let kit_rule = format!("{ROUND_SKILLS}/writing-style/genres/code.md");
  world.round(&[
    read_call(&kit_rule),
    bash_call("git commit -m \"docs: cite skills/writing-style/genres/commits-and-prs.md\""),
  ]);
  let review = world.review_events(&[read_call(&kit_rule)]);

  let run = world.merge(&["--review-record", review.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_round_whose_event_log_is_missing() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  std::fs::remove_file(&world.round_events).unwrap();

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    world.merge_calls().is_empty(),
    "nothing may merge without the round's event log:\n{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_outside_a_round_passes_a_clean_change_on_its_evidence_directory_alone() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  let kit_rule = format!("{}/writing-style/genres/code.md", world.skills_dir().display());
  world.round(&[read_call(&kit_rule)]);

  let run = world.merge_from_evidence(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_outside_a_round_refuses_a_claimed_path_from_the_claim_directory() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  write_claims_into(&world.claims_dir(), &[("rust/crates/x/src/lib.rs", OTHER_CLAIMANT)]);

  let run = world.merge_from_evidence(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run
      .stderr
      .lines()
      .any(|line| line.contains("rust/crates/x/src/lib.rs") && line.contains(OTHER_CLAIMANT)),
    "{}",
    run.stderr
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_outside_a_round_refuses_a_stale_skill_read_in_the_evidence_copy() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  let stale = "/synthetic/checkout/skills/improve-worker/SKILL.md";
  world.round(&[read_call(stale)]);

  let run = world.merge_from_evidence(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  let skills = world.skills_dir().display().to_string();
  assert!(
    run.stderr.contains(&format!("skill read outside {skills}: {stale}")),
    "{}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_outside_a_round_stops_naming_each_fact_its_evidence_directory_lacks() {
  for fact in ["inflight-files.txt", "round-events.ndjson", "kit-revision"] {
    let world = MergeWorld::outside_round(
      "rust/crates/x/src/lib.rs\n",
      "## Evidence\nno screenshot needed.\n",
    );
    let missing = world.evidence.join(fact);
    std::fs::remove_file(&missing).unwrap();

    let run = world.merge_from_evidence(&["5046"]);

    assert_eq!(run.code, 2, "{fact}: {}", run.describe());
    assert!(run.stderr.contains(&missing.display().to_string()), "{fact}: {}", run.describe());
    assert!(world.merge_calls().is_empty(), "{fact}: nothing may merge:\n{}", run.describe());
  }
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_outside_a_round_names_the_kit_revision_whose_skills_the_runner_checkout_lacks() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  std::fs::write(world.evidence.join("kit-revision"), format!("{ABSENT_REVISION}\n")).unwrap();

  let run = world.merge_from_evidence(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(ABSENT_REVISION), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_outside_a_round_refuses_a_skill_read_of_another_kit_revision_in_the_checkout() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // A later kit revision in the same checkout: the evidence still names the first one.
  let later = runner_checkout(&world.sandbox, &world.env, &["a later kit rule\n"]).remove(0);
  let other = world
    .sandbox
    .root()
    .join("improve/runner/bin")
    .join(&later)
    .join("skills/writing-style/genres/code.md");
  world.round(&[read_call(&other.display().to_string())]);

  let run = world.merge_from_evidence(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  let skills = world.skills_dir().display().to_string();
  assert!(
    run.stderr.contains(&format!("skill read outside {skills}: {}", other.display())),
    "{}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_outside_a_round_needs_an_evidence_directory() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("--evidence-dir"), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge:\n{}", run.describe());
}

/// The fast heartbeat and the short bound that a queue test sets on top of `MergeWorld`'s environment, which holds the
/// fast poll and head watch. The production beat and bound are too long for a test, and the round's tool call is not
/// shortened by them.
const FAST_QUEUE: [(&str, &str); 2] =
  [("CHARLIEBOT_LAND_QUEUE_BEAT_MS", "100"), ("CHARLIEBOT_LAND_QUEUE_BOUND_SECS", "120")];

#[test]
#[ignore = "integration"]
fn a_pr_merge_refuses_a_charliebot_without_the_landing_queue_verbs() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // A binary from an older release has no queue verb: the kit script must refuse rather than merge outside the queue.
  let binary = harness::built_binary("charliebot").display().to_string();
  assert!(!binary.contains('\''), "the binary path carries no quote: {binary}");
  world.sandbox.stub(
    "charliebot",
    &format!("if [[ \"$1 $2\" == 'land queue' ]]; then exit 2; fi\nexec '{binary}' \"$@\"\n"),
  );

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("land queue acquire"),
    "the missing verb is named: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn an_in_round_pr_merge_waits_with_heartbeats_for_the_turn_and_merges_when_it_frees() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // Another writer holds the turn, so the round's merge must wait in the foreground.
  world.hold_turn("another writer");
  assert_eq!(world.turn_holder().as_deref(), Some("another writer"));
  // A round carries the launching session's CHARLIEBOT_SESSION_ID; its entry must still key on the launch id.
  let mut extra = FAST_QUEUE.to_vec();
  extra.push(("CHARLIEBOT_SESSION_ID", "00000000-0000-4000-8000-000000000010"));

  let run = spawn_merge(world.merge_command(&["5046"], &extra));
  let (name, first_beat) = wait_for_entry(&world, Duration::from_secs(20));
  assert!(name.ends_with("-round-launch"), "the entry carries the launch id: {name}");
  assert!(
    !name.contains("launching-worker-session"),
    "the entry never carries the session id: {name}"
  );
  // The waiter keeps its entry alive while the turn is held, and nothing merges yet.
  let second_beat = wait_for_new_beat(&world, &name, &first_beat, Duration::from_secs(20));
  assert_ne!(second_beat, first_beat, "the heartbeat moved while the turn was held");
  assert!(world.merge_calls().is_empty(), "nothing merges before the turn frees");

  world.delete_ref("refs/land-turn/main");
  let run =
    run.recv_timeout(Duration::from_secs(30)).expect("the merge finishes once the turn frees");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
  assert!(
    world.queue_refs().is_empty(),
    "the merge releases the turn and its entry: {:?}",
    world.queue_refs()
  );
}

#[test]
#[ignore = "integration"]
fn an_in_round_pr_merge_without_a_round_cgroup_exits_naming_the_variable() {
  let mut world =
    MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // round-job.sh starts the merge's holder job only in the cgroup that CHARLIEBOT_SESSION_CGROUP names. Without it the
  // holder never starts: the call relays the launcher's error and exits 2, and nothing merges or queues.
  world.env.remove("CHARLIEBOT_SESSION_CGROUP");

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("CHARLIEBOT_SESSION_CGROUP is unset"),
    "the error names the variable: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
  assert!(world.queue_refs().is_empty(), "no entry is queued: {:?}", world.queue_refs());
}

#[test]
#[ignore = "integration"]
fn an_in_round_pr_merge_that_reaches_its_bound_removes_its_entry_and_exits_75() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // No merge is sent at the bound, so GitHub reads the pull request open.
  world.set_readback("OPEN", &world.head);
  world.hold_turn("another writer");
  // A holder's bound is MERGE_TURN_HOLD_BOUND_SECS, which the script passes to the queue verb as --bound.
  let mut extra = FAST_QUEUE.to_vec();
  extra.push(("MERGE_TURN_HOLD_BOUND_SECS", "2"));

  let run = world.merge_with_env(&["5046"], &extra);

  assert_eq!(run.code, 75, "{}", run.describe());
  assert!(run.stderr.contains("did not come within"), "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
  assert!(world.entry_refs().is_empty(), "the bound removed the entry: {:?}", world.entry_refs());
  assert_eq!(
    world.turn_holder().as_deref(),
    Some("another writer"),
    "another writer's turn is untouched"
  );
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_merge_takes_the_turn_merges_and_releases_it() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");

  let run = world.merge_from_evidence(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
  assert!(
    world.queue_refs().is_empty(),
    "the merge releases the turn and its entry: {:?}",
    world.queue_refs()
  );
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_merge_without_the_turn_exits_75_and_a_retry_merges_once_the_turn_frees() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // No merge is sent at the bound, so GitHub reads the pull request open.
  world.set_readback("OPEN", &world.head);
  world.hold_turn("another writer");
  let evidence = world.evidence.display().to_string();
  let claims = world.claims_dir().display().to_string();
  let args = ["--claims-dir", claims.as_str(), "--evidence-dir", evidence.as_str(), "5046"];
  // An outside-round call's bound is MERGE_TURN_WAIT_SECS, which the script passes to the queue verb as --bound.
  let mut bounded = FAST_QUEUE.to_vec();
  bounded.push(("MERGE_TURN_WAIT_SECS", "2"));

  let waited = run(&mut world.merge_command(&args, &bounded));

  assert_eq!(waited.code, 75, "{}", waited.describe());
  assert!(waited.stderr.contains("did not come within"), "{}", waited.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", waited.describe());
  assert!(world.entry_refs().is_empty(), "the bound removed the entry: {:?}", world.entry_refs());
  assert_eq!(
    world.turn_holder().as_deref(),
    Some("another writer"),
    "another writer's turn is untouched"
  );

  // The caller retries later; the turn is free now, so the retry merges once, and GitHub then reads the merge.
  world.set_readback("MERGED", &world.head);
  world.delete_ref("refs/land-turn/main");
  let retried = run(&mut world.merge_command(&args, &FAST_QUEUE));

  assert_eq!(retried.code, 0, "{}", retried.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", retried.describe());
  assert!(
    world.queue_refs().is_empty(),
    "the retry releases the turn and its entry: {:?}",
    world.queue_refs()
  );
}

#[test]
#[ignore = "integration"]
fn a_signalled_in_round_pr_merge_leaves_its_entry_to_the_holder_bound() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.hold_turn("another writer");
  // The holder runs in a session of its own, so a cut tool call's signal does not reach it. The holder keeps its place
  // in the queue while the turn is held, and its bound ends it.
  let mut bounded = FAST_QUEUE.to_vec();
  bounded.push(("MERGE_TURN_HOLD_BOUND_SECS", "8"));
  let (name, status) = terminate_waiting_merge(&world, world.merge_command(&["5046"], &bounded));
  assert_eq!(status.code(), Some(143), "the shell exits through its TERM trap");
  assert!(!world.entry_refs().is_empty(), "the cut removed the holder's entry {name}");
  let start = Instant::now();
  while !world.entry_refs().is_empty() {
    assert!(
      start.elapsed() < Duration::from_secs(20),
      "the holder's bound did not remove the entry {name}"
    );
    std::thread::sleep(Duration::from_millis(50));
  }
  assert!(world.merge_calls().is_empty(), "nothing may merge: {:?}", world.merge_calls());
  assert_eq!(
    world.turn_holder().as_deref(),
    Some("another writer"),
    "another writer's turn is untouched"
  );
}

// Each exit path of pr-merge must remove its temp directory, which holds the credential values. The four paths below
// run once in a round and once outside one.

#[test]
#[ignore = "integration"]
fn an_in_round_pr_merge_removes_its_temp_directory_on_success() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");

  let run = world.merge_with_env(&["5046"], &FAST_QUEUE);

  assert_eq!(run.code, 0, "{}", run.describe());
  world.assert_temp_dirs_removed(&run.describe());
}

#[test]
#[ignore = "integration"]
fn an_in_round_pr_merge_removes_its_temp_directory_when_github_refuses_the_merge() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // GitHub refused the merge, so the pull request reads open after it: no merged readback counts as the merge.
  world.set_readback("OPEN", &world.head);
  let mut extra = FAST_QUEUE.to_vec();
  extra.push(("GH_MERGE_REFUSED", "1"));

  let run = world.merge_with_env(&["5046"], &extra);

  assert_eq!(run.code, 1, "gh's refusal status is the script's: {}", run.describe());
  assert_eq!(world.merge_calls().len(), 1, "the refused merge was sent once: {}", run.describe());
  assert!(
    world.queue_refs().is_empty(),
    "the refusal releases the turn and its entry: {:?}",
    world.queue_refs()
  );
  world.assert_temp_dirs_removed(&run.describe());
}

#[test]
#[ignore = "integration"]
fn an_in_round_pr_merge_removes_its_temp_directory_at_the_bound_exit_75() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // No merge is sent at the bound, so GitHub reads the pull request open.
  world.set_readback("OPEN", &world.head);
  world.hold_turn("another writer");
  // A holder's bound is MERGE_TURN_HOLD_BOUND_SECS, which the script passes to the queue verb as --bound.
  let mut bounded = FAST_QUEUE.to_vec();
  bounded.push(("MERGE_TURN_HOLD_BOUND_SECS", "2"));

  let run = world.merge_with_env(&["5046"], &bounded);

  assert_eq!(run.code, 75, "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
  world.assert_temp_dirs_removed(&run.describe());
}

#[test]
#[ignore = "integration"]
fn a_signalled_in_round_pr_merge_leaves_its_temp_directory_to_the_holder_bound() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.hold_turn("another writer");
  let mut bounded = FAST_QUEUE.to_vec();
  bounded.push(("MERGE_TURN_HOLD_BOUND_SECS", "8"));

  let (_, status) = terminate_waiting_merge(&world, world.merge_command(&["5046"], &bounded));

  assert_eq!(status.code(), Some(143), "the shell exits through its TERM trap");
  assert!(!world.holder_result_written(), "the holder wrote its result before its bound");
  // The holder writes its result last, after its temp directory and its entry are gone (merge-turn.sh): the done
  // marker says both are gone.
  let start = Instant::now();
  while !world.holder_result_written() {
    assert!(
      start.elapsed() < Duration::from_secs(20),
      "the holder did not reach its bound with a result"
    );
    std::thread::sleep(Duration::from_millis(50));
  }
  world.assert_temp_dirs_removed("the holder's bound");
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_merge_removes_its_temp_directory_on_success() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");

  let run = world.merge_from_evidence_with_env(&["5046"], &FAST_QUEUE);

  assert_eq!(run.code, 0, "{}", run.describe());
  world.assert_temp_dirs_removed(&run.describe());
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_merge_removes_its_temp_directory_when_github_refuses_the_merge() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // GitHub refused the merge, so the pull request reads open after it: no merged readback counts as the merge.
  world.set_readback("OPEN", &world.head);
  let mut extra = FAST_QUEUE.to_vec();
  extra.push(("GH_MERGE_REFUSED", "1"));

  let run = world.merge_from_evidence_with_env(&["5046"], &extra);

  assert_eq!(run.code, 1, "gh's refusal status is the script's: {}", run.describe());
  assert_eq!(world.merge_calls().len(), 1, "the refused merge was sent once: {}", run.describe());
  assert!(
    world.queue_refs().is_empty(),
    "the refusal releases the turn and its entry: {:?}",
    world.queue_refs()
  );
  world.assert_temp_dirs_removed(&run.describe());
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_merge_removes_its_temp_directory_at_the_bound_exit_75() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  // No merge is sent at the bound, so GitHub reads the pull request open.
  world.set_readback("OPEN", &world.head);
  world.hold_turn("another writer");
  // An outside-round call's bound is MERGE_TURN_WAIT_SECS, which the script passes to the queue verb as --bound.
  let mut bounded = FAST_QUEUE.to_vec();
  bounded.push(("MERGE_TURN_WAIT_SECS", "2"));

  let run = world.merge_from_evidence_with_env(&["5046"], &bounded);

  assert_eq!(run.code, 75, "{}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
  world.assert_temp_dirs_removed(&run.describe());
}

#[test]
#[ignore = "integration"]
fn a_signalled_outside_round_pr_merge_removes_its_temp_directory() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.hold_turn("another writer");
  let evidence = world.evidence.display().to_string();
  let claims = world.claims_dir().display().to_string();
  let args = ["--claims-dir", claims.as_str(), "--evidence-dir", evidence.as_str(), "5046"];

  let (_, status) = terminate_waiting_merge(&world, world.merge_command(&args, &FAST_QUEUE));

  assert_eq!(status.code(), Some(143), "the shell exits through its TERM trap");
  world.assert_temp_dirs_removed("a TERM signal");
}

#[test]
#[ignore = "integration"]
fn an_in_round_pr_merge_reenters_at_an_existing_entrys_original_key() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.hold_turn("another writer");
  // The entry is already waiting at a key older than the head's check completion: a repeated call keeps that place.
  let original = world.hold_entry("1700000000000");
  let run = spawn_merge(world.merge_command(&["5046"], &FAST_QUEUE));
  wait_for_new_beat(&world, &original, "0".repeat(40).as_str(), Duration::from_secs(20));
  assert_eq!(
    world.entry_refs().len(),
    1,
    "the repeated call keeps one entry: {:?}",
    world.entry_refs()
  );
  assert_eq!(world.entry_refs()[0].0, original, "the entry keeps its original key");

  world.delete_ref("refs/land-turn/main");
  let run =
    run.recv_timeout(Duration::from_secs(30)).expect("the merge finishes once the turn frees");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
  assert!(
    world.queue_refs().is_empty(),
    "the merge releases the turn and its entry: {:?}",
    world.queue_refs()
  );
}

#[test]
#[ignore = "integration"]
fn an_in_round_pr_merge_reenters_at_its_original_key_after_its_entry_disappears() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  world.hold_turn("another writer");
  let run = spawn_merge(world.merge_command(&["5046"], &FAST_QUEUE));
  let (name, _) = wait_for_entry(&world, Duration::from_secs(20));
  // A prune removes the entry, as a stalled push past the 180 s heartbeat limit would.
  world.delete_ref(&name);
  wait_for_named_entry(&world, &name, Duration::from_secs(20));

  world.delete_ref("refs/land-turn/main");
  let run =
    run.recv_timeout(Duration::from_secs(30)).expect("the merge finishes once the turn frees");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("re-entered at its original key"),
    "the re-entry is stated in the output: {}",
    run.describe()
  );
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
}

/// The entry point that merges outside a round: the merge script of the live revision's kit under `home`. A kit names
/// its revision by its place in the runner's bin, so the entry runs it from there and never from the checkout.
fn merge_outside_round(home: &Path) -> PathBuf {
  home.join("improve/runner/bin").join(LIVE_REVISION).join("kit/dev/improve/merge-outside-round.sh")
}

/// The live revision of the round host in the entry point tests: the revision that its latest launch linked.
const LIVE_REVISION: &str = "0123456789abcdef0123456789abcdef01234567";

/// The runner's bin directory under `home`: the live link `bin/charliebot` names `LIVE_REVISION`, and that revision's
/// directory holds its charliebot, which answers `screenshots sizes` with exit 0.
fn live_revision_bin(home: &Path) -> PathBuf {
  let bin = home.join("improve/runner/bin");
  std::fs::create_dir_all(&bin).unwrap();
  let live_cli = format!("charliebot-{LIVE_REVISION}");
  harness::write_executable(&bin.join(&live_cli), "#!/usr/bin/env bash\nexit 0\n");
  std::os::unix::fs::symlink(&live_cli, bin.join("charliebot")).unwrap();
  let live_dir = bin.join(LIVE_REVISION);
  std::fs::create_dir_all(&live_dir).unwrap();
  std::os::unix::fs::symlink(format!("../{live_cli}"), live_dir.join("charliebot")).unwrap();
  bin
}

/// Makes the sandbox root a clone whose origin holds the pull request's head at `refs/pull/5046/head`. The merge entry
/// fetches that head into the clone it runs in, so the entry needs a clone with an origin to fetch from. Returns the
/// bare origin's path, which `merge_push_auth_env` sends the entry's GitHub URLs back to.
fn pr_head_clone(sandbox: &Sandbox, env: &Env) -> String {
  let mut env = env.clone();
  env.insert("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string());
  env.insert("GIT_CONFIG_GLOBAL".to_string(), "/dev/null".to_string());
  for name in ["GIT_AUTHOR_NAME", "GIT_COMMITTER_NAME"] {
    env.insert(name.to_string(), "Example".to_string());
  }
  for name in ["GIT_AUTHOR_EMAIL", "GIT_COMMITTER_EMAIL"] {
    env.insert(name.to_string(), "123+example@users.noreply.github.com".to_string());
  }
  let root = sandbox.root();
  let origin = sandbox.dir("pr-origin.git");
  git_in(&env, root, &["init", "-q", "--bare", origin.to_str().unwrap()]);
  git_in(&env, root, &["init", "-q", "-b", "main"]);
  git_in(&env, root, &["remote", "add", "origin", origin.to_str().unwrap()]);
  std::fs::write(root.join("pr-head.txt"), "head\n").unwrap();
  git_in(&env, root, &["add", "pr-head.txt"]);
  git_in(&env, root, &["commit", "-q", "-m", "pr head"]);
  git_in(&env, root, &["push", "-q", "origin", "HEAD:refs/pull/5046/head"]);
  origin.display().to_string()
}

/// Adds one entry to the environment's git configuration, which every git process the command starts reads. The entry
/// takes the next index, so entries the entry point adds keep theirs.
fn add_git_config_entry(env: &mut Env, key: &str, value: &str) {
  let index: usize = env
    .get("GIT_CONFIG_COUNT")
    .map_or(0, |count| count.parse().expect("a numeric GIT_CONFIG_COUNT"));
  env.insert(format!("GIT_CONFIG_KEY_{index}"), key.to_string());
  env.insert(format!("GIT_CONFIG_VALUE_{index}"), value.to_string());
  env.insert("GIT_CONFIG_COUNT".to_string(), (index + 1).to_string());
}

/// Gives a merge entry the push authentication a round's clone has while the sandbox's origin stays local: the origin
/// names the round's GitHub repository, and `url.*.insteadOf` sends both that URL and the SSH push URL the entry sets
/// back to `local_origin`. Nothing reaches GitHub.
fn merge_push_auth_env(env: &mut Env, local_origin: &str) {
  add_git_config_entry(env, "remote.origin.url", ROUND_ORIGIN);
  add_git_config_entry(env, &format!("url.{local_origin}.insteadOf"), ROUND_ORIGIN);
  add_git_config_entry(env, &format!("url.{local_origin}.insteadOf"), ROUND_SSH_PUSH_URL);
}

/// A readable identity for the entry's `ssh -G` check: the stub answers each lookup with a key file in the sandbox, so
/// no host's SSH configuration decides the test.
fn stub_ssh_identity(sandbox: &Sandbox) {
  let key = sandbox.root().join("id_ed25519");
  std::fs::write(&key, "test identity\n").unwrap();
  sandbox.stub(
    "ssh",
    &format!("[[ $1 == -G ]] || exit 1\nprintf 'identityfile %s\\n' '{}'\n", key.display()),
  );
}

/// A round host for the entry point: the round profile home with its leak patterns file, the runner's live link and
/// tool directory for `LIVE_REVISION` (no directory for the round's kit revision), the runner's checkout holding the
/// round's kit revision, and the evidence directory of that round. The live kit's github-post.sh is a stub that writes
/// its profile home, its PATH and its arguments to `calls`, one per line.
struct RoundHost {
  sandbox: Sandbox,
  env: Env,
  bin: PathBuf,
  evidence: PathBuf,
  record: PathBuf,
  calls: PathBuf,
  kit_revision: String,
}

impl RoundHost {
  fn new() -> RoundHost {
    let sandbox = Sandbox::new();
    let home = sandbox.root().to_path_buf();
    let mut env = sandbox.env();
    env.insert("HOME".to_string(), home.display().to_string());
    env.remove("IMPROVE_LAUNCH_DIR");
    let round_home = home.join("improve/home");
    std::fs::create_dir_all(&round_home).unwrap();
    let patterns = format!("{PATTERN_FILE_COMMENT}\n{PATTERN_TERM}\n");
    std::fs::write(round_home.join("skills_leak_patterns.local.txt"), patterns).unwrap();
    let bin = live_revision_bin(&home);
    let live_dir = bin.join(LIVE_REVISION);
    let calls = home.join("calls.txt");
    assert!(!calls.display().to_string().contains('\''), "the calls path carries no quote");
    let kit_script = format!(
      "#!/usr/bin/env bash\nprintf '%s\\n' \"$CHARLIEBOT_HOME\" \"$PATH\" \"$@\" > '{}'\n",
      calls.display()
    );
    // The entry reads the pull request's number from gh, which the live revision's tool directory holds.
    harness::write_executable(
      &live_dir.join("gh"),
      "#!/usr/bin/env bash\n[[ $* == 'api --hostname github.com repos/chnlich/charlie-bot/pulls/5046 --jq .number' ]] \\\n  || exit 1\nprintf '5046\\n'\n",
    );
    let kit_dir = live_dir.join("kit/dev/improve");
    std::fs::create_dir_all(&kit_dir).unwrap();
    harness::write_executable(&kit_dir.join("github-post.sh"), kit_script);
    // The kit runs the repository's merge script and the files it sources, so each is linked beside the stub.
    for name in [
      "merge-outside-round.sh",
      "outside-round.sh",
      "side-env.sh",
      "kit-skills.sh",
      "github-repo.sh",
      "github-read.sh",
      "git-remote.sh",
      "fresh-claims.sh",
    ] {
      std::os::unix::fs::symlink(
        harness::repo_root().join("dev/improve").join(name),
        kit_dir.join(name),
      )
      .unwrap();
    }
    let kit_revision = runner_checkout(&sandbox, &env, &["the round's kit rule\n"]).remove(0);
    let local_origin = pr_head_clone(&sandbox, &env);
    merge_push_auth_env(&mut env, &local_origin);
    stub_ssh_identity(&sandbox);
    let evidence = home.join("evidence");
    std::fs::create_dir_all(&evidence).unwrap();
    std::fs::write(evidence.join("inflight-files.txt"), "").unwrap();
    std::fs::write(evidence.join("round-events.ndjson"), "").unwrap();
    std::fs::write(evidence.join("repository"), format!("{ROUND_REPOSITORY}\n")).unwrap();
    std::fs::write(evidence.join("kit-revision"), format!("{kit_revision}\n")).unwrap();
    write_claim_dir(&home.join("claims"), "");
    let record = evidence.join("review-events.ndjson");
    std::fs::write(&record, "").unwrap();
    RoundHost { sandbox, env, bin, evidence, record, calls, kit_revision }
  }

  /// The entry point merging pull request 5046 with this host's evidence directory and review record.
  fn merge(&self) -> Run {
    let mut command = harness::command("bash", &self.env);
    command
      .arg(merge_outside_round(self.sandbox.root()))
      .arg("--claims-dir")
      .arg(self.sandbox.root().join("claims"))
      .arg("--evidence-dir")
      .arg(&self.evidence)
      .arg("--review-record")
      .arg(&self.record)
      .arg("5046");
    run_in(&mut command, self.sandbox.root())
  }

  /// The lines the live kit's stub received on its last call: the profile home, the PATH, then the arguments. Empty
  /// when no call reached it.
  fn calls(&self) -> Vec<String> {
    std::fs::read_to_string(&self.calls)
      .map_or_else(|_| Vec::new(), |text| text.lines().map(str::to_string).collect())
  }
}

/// Asserts a refusal of the entry point: exit 2, the missing item named in stderr, and no call to the live kit.
fn assert_refused(host: &RoundHost, run: &Run, item: &Path) {
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(&item.display().to_string()), "{}", run.describe());
  assert!(host.calls().is_empty(), "nothing may merge:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_merge_outside_a_round_runs_the_live_kit_in_the_round_environment_when_every_item_is_present() {
  let host = RoundHost::new();
  // The round ran an older kit revision than the live one, and this host keeps no directory for it: the skills come
  // from the runner checkout's git content.
  assert!(
    !host.bin.join(&host.kit_revision).exists(),
    "the evidence revision has no directory on this host"
  );
  let run = host.merge();
  assert_eq!(run.code, 0, "{}", run.describe());
  let calls = host.calls();
  let round_home = host.sandbox.root().join("improve/home").display().to_string();
  assert_eq!(calls[0], round_home, "{}", run.describe());
  let live_tools = host.bin.join(LIVE_REVISION).display().to_string();
  assert!(calls[1].starts_with(&format!("{live_tools}:")), "{}", run.describe());
  let expected = [
    "pr-merge".to_string(),
    "--evidence-dir".to_string(),
    host.evidence.display().to_string(),
    "--claims-dir".to_string(),
    host.sandbox.root().join("claims").display().to_string(),
    "--review-record".to_string(),
    host.record.display().to_string(),
    "5046".to_string(),
  ];
  assert_eq!(&calls[2..], expected.as_slice(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_merge_outside_a_round_refuses_a_round_host_without_its_leak_patterns_file() {
  let host = RoundHost::new();
  let patterns = host.sandbox.root().join("improve/home/skills_leak_patterns.local.txt");
  std::fs::remove_file(&patterns).unwrap();
  let run = host.merge();
  assert_refused(&host, &run, &patterns);
}

#[test]
#[ignore = "integration"]
fn a_merge_outside_a_round_does_not_read_the_live_link_and_runs_its_own_kit_without_it() {
  let host = RoundHost::new();
  let link = host.bin.join("charliebot");
  std::fs::remove_file(&link).unwrap();
  let run = host.merge();
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains(&format!("kit revision: {LIVE_REVISION}")), "{}", run.describe());
  assert!(!host.calls().is_empty(), "the merge reached its kit:\n{}", run.describe());
  assert!(!link.exists() && !link.is_symlink(), "the merge recreated the live link");
}

#[test]
#[ignore = "integration"]
fn a_merge_outside_a_round_refuses_a_live_charliebot_that_does_not_run() {
  let host = RoundHost::new();
  let live_binary = host.bin.join(LIVE_REVISION).join("charliebot");
  let live_cli = host.bin.join(format!("charliebot-{LIVE_REVISION}"));
  harness::write_executable(&live_cli, "#!/usr/bin/env bash\nexit 1\n");
  let run = host.merge();
  assert_refused(&host, &run, &live_binary);
}

#[test]
#[ignore = "integration"]
fn a_merge_outside_a_round_refuses_a_round_host_without_its_live_kit_script() {
  let host = RoundHost::new();
  let kit_script = host.bin.join(LIVE_REVISION).join("kit/dev/improve/github-post.sh");
  std::fs::remove_file(&kit_script).unwrap();
  let run = host.merge();
  assert_refused(&host, &run, &kit_script);
}

#[test]
#[ignore = "integration"]
fn a_merge_outside_a_round_refuses_an_evidence_revision_whose_skills_the_runner_checkout_lacks() {
  let host = RoundHost::new();
  // The checkout holds the round host's own kit revision, so a refusal here proves that no other revision's skills
  // stand in for the missing one.
  std::fs::write(host.evidence.join("kit-revision"), format!("{ABSENT_REVISION}\n")).unwrap();
  let run = host.merge();
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(ABSENT_REVISION), "{}", run.describe());
  assert!(host.calls().is_empty(), "nothing may merge:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_merge_outside_a_round_refuses_an_evidence_directory_that_lacks_a_round_fact() {
  for fact in ["inflight-files.txt", "round-events.ndjson", "kit-revision", "repository"] {
    let host = RoundHost::new();
    let missing = host.evidence.join(fact);
    std::fs::remove_file(&missing).unwrap();
    let run = host.merge();
    assert_refused(&host, &run, &missing);
  }
}

#[test]
#[ignore = "integration"]
fn a_merge_outside_a_round_refuses_to_run_inside_a_round() {
  let host = RoundHost::new();
  let mut env = host.env.clone();
  env.insert("IMPROVE_LAUNCH_DIR".to_string(), host.evidence.display().to_string());
  let mut command = harness::command("bash", &env);
  command
    .arg(merge_outside_round(host.sandbox.root()))
    .arg("--claims-dir")
    .arg(host.sandbox.root().join("claims"))
    .arg("--evidence-dir")
    .arg(&host.evidence)
    .arg("5046");
  let run = run_in(&mut command, host.sandbox.root());
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("IMPROVE_LAUNCH_DIR"), "{}", run.describe());
  assert!(host.calls().is_empty(), "nothing may merge:\n{}", run.describe());
}

/// The entry point that runs a github-post.sh verb outside a round, in this repository.
fn post_outside_round() -> PathBuf {
  harness::repo_root().join("dev/improve/github-post-outside-round.sh")
}

/// A round host for the entry point that posts outside a round: the round profile home with its leak patterns file, and
/// the runner's live revision whose kit is this checkout, so the real github-post.sh and leak scripts run. That
/// revision's tool directory holds a gh stub that logs each call to `gh_log`. The environment names no ~/.charliebot.
/// `claims` is the claim directory that a pr-create outside a round checks its claims against. `entry` is the entry
/// point under the live revision's kit, the path the round host runs it from, so a pr-create runs under its own
/// revision.
struct PostHost {
  sandbox: Sandbox,
  env: Env,
  gh_log: PathBuf,
  evidence: PathBuf,
  claims: PathBuf,
  entry: PathBuf,
}

impl PostHost {
  fn new() -> PostHost {
    let sandbox = Sandbox::new();
    let home = sandbox.root().to_path_buf();
    let mut env = sandbox.env();
    env.insert("HOME".to_string(), home.display().to_string());
    env.remove("IMPROVE_LAUNCH_DIR");
    let round_home = home.join("improve/home");
    std::fs::create_dir_all(&round_home).unwrap();
    let patterns = format!("{PATTERN_FILE_COMMENT}\n{PATTERN_TERM}\n");
    std::fs::write(round_home.join("skills_leak_patterns.local.txt"), patterns).unwrap();
    let bin = live_revision_bin(&home);
    let live_dir = bin.join(LIVE_REVISION);
    std::os::unix::fs::symlink(harness::repo_root(), live_dir.join("kit")).unwrap();
    let gh_log = home.join("gh-calls.log");
    // The claim check's merged-pull read posts nothing: the stub answers it with no merged pull request, unlogged.
    let gh_stub = format!(
      "#!/usr/bin/env bash\n[[ \"$*\" == *' -f state=closed '* ]] && exit 0\nprintf '%s\\n' \"$*\" >> '{}'\n",
      gh_log.display()
    );
    harness::write_executable(&live_dir.join("gh"), gh_stub);
    let evidence = home.join("evidence");
    std::fs::create_dir_all(&evidence).unwrap();
    std::fs::write(evidence.join("inflight-files.txt"), "").unwrap();
    std::fs::write(evidence.join("repository"), format!("{ROUND_REPOSITORY}\n")).unwrap();
    // The claim directory that create-outside-round-fresh.sh sends: an empty list, built at call time.
    let claims = home.join("claims");
    write_claim_dir(&claims, "");
    env.insert(
      "CLAUDE_CONFIG_DIR".to_string(),
      sandbox.dir("claude-config-unset").display().to_string(),
    );
    env.insert("CODEX_HOME".to_string(), sandbox.dir("codex-home-unset").display().to_string());
    env.insert("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string());
    env.insert("GIT_CONFIG_GLOBAL".to_string(), "/dev/null".to_string());
    for name in ["GIT_AUTHOR_NAME", "GIT_COMMITTER_NAME"] {
      env.insert(name.to_string(), "Example".to_string());
    }
    for name in ["GIT_AUTHOR_EMAIL", "GIT_COMMITTER_EMAIL"] {
      env.insert(name.to_string(), "123+example@users.noreply.github.com".to_string());
    }
    let entry = live_dir.join("kit/dev/improve/github-post-outside-round.sh");
    PostHost { sandbox, env: without_credential_env(env), gh_log, evidence, claims, entry }
  }

  /// Runs the entry point with `args` from `cwd`.
  fn post(&self, cwd: &Path, args: &[&str]) -> Run {
    let mut command = harness::command("bash", &self.env);
    command.arg(&self.entry).args(args);
    run_in(&mut command, cwd)
  }

  /// pr-create of the topic branch that `push_repo` makes, from `clone`, with `body`, the evidence directory and the
  /// claim directory.
  fn create(&self, clone: &Path, body: &Path) -> Run {
    let body = body.to_str().unwrap();
    let evidence = self.evidence.to_str().unwrap();
    let claims = self.claims.to_str().unwrap();
    let args = ["pr-create", "--title", "clean topic", "--body-file", body];
    let rest =
      ["--base", "main", "--head", HEAD_BRANCH, "--evidence-dir", evidence, "--claims-dir", claims];
    self.post(clone, &[&args[..], &rest[..]].concat())
  }

  /// The gh calls the entry point's stub received, one per line.
  fn gh_calls(&self) -> Vec<String> {
    gh_log_lines(&self.gh_log)
  }
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_comment_reads_the_round_home_pattern_file_and_sends_a_clean_body() {
  let host = PostHost::new();
  assert!(
    !host.sandbox.root().join(".charliebot").exists(),
    "the test home names no ~/.charliebot"
  );
  let clean = body_file(&host.sandbox, "clean.md", CLEAN_BODY);
  let run = host.post(
    host.sandbox.root(),
    &["pr-comment", "--repo", ROUND_REPOSITORY, "--body-file", clean.to_str().unwrap(), "123"],
  );
  assert_eq!(run.code, 0, "{}", run.describe());
  let calls = host.gh_calls();
  assert_eq!(calls.len(), 1, "{calls:?}");
  assert!(calls[0].contains(&format!("--repo {ROUND_REPOSITORY}")), "{}", calls[0]);
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_comment_refuses_a_term_of_the_round_home_pattern_file() {
  let host = PostHost::new();
  let leaky =
    body_file(&host.sandbox, "leaky.md", &format!("## Evidence\nthe {PATTERN_TERM} value\n"));
  let run = host.post(
    host.sandbox.root(),
    &["pr-comment", "--repo", ROUND_REPOSITORY, "--body-file", leaky.to_str().unwrap(), "123"],
  );
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("host-leak check hit in body"), "{}", run.describe());
  assert!(host.gh_calls().is_empty(), "nothing was sent");
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_comment_without_a_pr_number_refuses_before_gh() {
  let host = PostHost::new();
  let clean = body_file(&host.sandbox, "clean.md", CLEAN_BODY);
  let run = host.post(
    host.sandbox.root(),
    &["pr-comment", "--repo", ROUND_REPOSITORY, "--body-file", clean.to_str().unwrap()],
  );
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("without a PR number"), "{}", run.describe());
  assert!(host.gh_calls().is_empty(), "a refused comment reached gh: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_create_reads_the_round_home_pattern_file_and_sends_a_clean_body() {
  let host = PostHost::new();
  let clone = push_repo(&host.sandbox, &host.env);
  let clean = body_file(&host.sandbox, "clean.md", CLEAN_BODY);
  let run = host.create(&clone, &clean);
  assert_eq!(run.code, 0, "{}", run.describe());
  let calls = host.gh_calls();
  assert_eq!(calls.len(), 1, "{calls:?}");
  assert!(calls[0].starts_with("pr create"), "{}", calls[0]);
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_create_refuses_a_term_of_the_round_home_pattern_file() {
  let host = PostHost::new();
  let clone = push_repo(&host.sandbox, &host.env);
  let leaky =
    body_file(&host.sandbox, "leaky.md", &format!("## Evidence\nthe {PATTERN_TERM} value\n"));
  let run = host.create(&clone, &leaky);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(host.gh_calls().is_empty(), "nothing was sent");
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_create_refuses_a_claim_in_its_claim_directory() {
  let host = PostHost::new();
  let clone = push_repo(&host.sandbox, &host.env);
  // The topic also edits seed.txt, which origin/main has, and the claim directory's in-flight list claims it.
  std::fs::write(clone.join("seed.txt"), "seed, edited\n").unwrap();
  git(&host.env, &clone, &["commit", "-q", "-am", "edit the seed"]);
  write_claims_into(&host.claims, &[("seed.txt", OTHER_CLAIMANT)]);
  let clean = body_file(&host.sandbox, "clean.md", CLEAN_BODY);
  let run = host.create(&clone, &clean);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.lines().any(|line| line.contains("seed.txt") && line.contains(OTHER_CLAIMANT)),
    "{}",
    run.stderr
  );
  assert!(host.gh_calls().is_empty(), "no pull request was created");
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_create_takes_no_claim_from_its_evidence_directory() {
  let host = PostHost::new();
  let clone = push_repo(&host.sandbox, &host.env);
  // The topic edits seed.txt. The launch snapshot in the evidence directory names a claim on it, and the claim
  // directory, built at call time, names none: the pull request passes.
  std::fs::write(clone.join("seed.txt"), "seed, edited\n").unwrap();
  git(&host.env, &clone, &["commit", "-q", "-am", "edit the seed"]);
  write_claims_into(&host.evidence, &[("seed.txt", OTHER_CLAIMANT)]);
  let clean = body_file(&host.sandbox, "clean.md", CLEAN_BODY);
  let run = host.create(&clone, &clean);
  assert_eq!(run.code, 0, "{}", run.describe());
  let calls = host.gh_calls();
  assert_eq!(calls.len(), 1, "{calls:?}");
  assert!(calls[0].starts_with("pr create"), "{}", calls[0]);
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_create_refuses_a_claim_directory_whose_record_names_another_list() {
  let host = PostHost::new();
  let clone = push_repo(&host.sandbox, &host.env);
  // The record names the empty list that PostHost::new wrote; the list now holds a claim.
  std::fs::write(host.claims.join("inflight-files.txt"), format!("seed.txt\t{OTHER_CLAIMANT}\n"))
    .unwrap();
  let clean = body_file(&host.sandbox, "clean.md", CLEAN_BODY);
  let run = host.create(&clone, &clean);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("does not name the sha256"), "{}", run.stderr);
  assert!(host.gh_calls().is_empty(), "no pull request was created");
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_create_needs_the_evidence_directory() {
  let host = PostHost::new();
  let clone = push_repo(&host.sandbox, &host.env);
  let clean = body_file(&host.sandbox, "clean.md", CLEAN_BODY);
  let args = ["pr-create", "--title", "clean topic", "--body-file", clean.to_str().unwrap()];
  let claims = host.claims.to_str().unwrap();
  let run = host.post(
    &clone,
    &[&args[..], &["--base", "main", "--head", HEAD_BRANCH, "--claims-dir", claims]].concat(),
  );
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("--evidence-dir"), "{}", run.describe());
  assert!(host.gh_calls().is_empty(), "nothing was sent");
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_create_needs_a_claim_directory() {
  let host = PostHost::new();
  let clone = push_repo(&host.sandbox, &host.env);
  let clean = body_file(&host.sandbox, "clean.md", CLEAN_BODY);
  let args = ["pr-create", "--title", "clean topic", "--body-file", clean.to_str().unwrap()];
  let evidence = host.evidence.to_str().unwrap();
  let run = host.post(
    &clone,
    &[&args[..], &["--base", "main", "--head", HEAD_BRANCH, "--evidence-dir", evidence]].concat(),
  );
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("--claims-dir"), "{}", run.describe());
  assert!(host.gh_calls().is_empty(), "nothing was sent");
}

#[test]
#[ignore = "integration"]
fn an_outside_round_post_refuses_a_round_home_without_its_leak_patterns_file_by_name() {
  let host = PostHost::new();
  let patterns = host.sandbox.root().join("improve/home/skills_leak_patterns.local.txt");
  std::fs::remove_file(&patterns).unwrap();
  let clean = body_file(&host.sandbox, "clean.md", CLEAN_BODY);
  let run =
    host.post(host.sandbox.root(), &["pr-comment", "--body-file", clean.to_str().unwrap(), "123"]);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(&patterns.display().to_string()), "{}", run.describe());
  assert!(host.gh_calls().is_empty(), "nothing was sent");
}

#[test]
#[ignore = "integration"]
fn an_outside_round_post_refuses_a_missing_round_home_by_name() {
  let host = PostHost::new();
  let round_home = host.sandbox.root().join("improve/home");
  std::fs::remove_dir_all(&round_home).unwrap();
  let clean = body_file(&host.sandbox, "clean.md", CLEAN_BODY);
  let run =
    host.post(host.sandbox.root(), &["pr-comment", "--body-file", clean.to_str().unwrap(), "123"]);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(&round_home.display().to_string()), "{}", run.describe());
  assert!(host.gh_calls().is_empty(), "nothing was sent");
}

#[test]
#[ignore = "integration"]
fn an_outside_round_post_refuses_to_run_inside_a_round() {
  let host = PostHost::new();
  let mut env = host.env.clone();
  env.insert("IMPROVE_LAUNCH_DIR".to_string(), host.evidence.display().to_string());
  let clean = body_file(&host.sandbox, "clean.md", CLEAN_BODY);
  let mut command = harness::command("bash", &env);
  command.arg(post_outside_round()).args([
    "pr-comment",
    "--body-file",
    clean.to_str().unwrap(),
    "123",
  ]);
  let run = run_in(&mut command, host.sandbox.root());
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("IMPROVE_LAUNCH_DIR"), "{}", run.describe());
  assert!(host.gh_calls().is_empty(), "nothing was sent");
}

#[test]
#[ignore = "integration"]
fn an_outside_round_pr_create_resolves_a_relative_evidence_directory_and_names_one_that_does_not_resolve()
 {
  let host = PostHost::new();
  let clone = push_repo(&host.sandbox, &host.env);
  let clean = body_file(&host.sandbox, "clean.md", CLEAN_BODY);
  let body = clean.to_str().unwrap();
  let claims = host.claims.to_str().unwrap();
  let pr_create = |evidence: &str| {
    let mut args = vec!["pr-create", "--title", "clean topic", "--body-file", body];
    args.extend([
      "--base",
      "main",
      "--head",
      HEAD_BRANCH,
      "--evidence-dir",
      evidence,
      "--claims-dir",
      claims,
    ]);
    host.post(&clone, &args)
  };
  // The entry runs in the clone, so ../evidence names the host's evidence directory.
  let run = pr_create("../evidence");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(host.gh_calls().len(), 1, "{:?}", host.gh_calls());
  let run = pr_create("../no-such-evidence");
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("no-such-evidence") && run.stderr.contains("relative path"),
    "{}",
    run.describe()
  );
  assert_eq!(host.gh_calls().len(), 1, "the refused call sent nothing");
}

/// Makes the round host's entry layout under the world's sandbox, which is its home: the round profile home with its
/// leak patterns file, and the runner's live revision. That revision's charliebot is the built binary, so the landing
/// queue answers as it does in a round, and its kit is this checkout.
fn live_entry_host(world: &MergeWorld) {
  let home = world.sandbox.root();
  let round_home = home.join("improve/home");
  std::fs::create_dir_all(&round_home).unwrap();
  let patterns = format!("{PATTERN_FILE_COMMENT}\n{PATTERN_TERM}\n");
  std::fs::write(round_home.join("skills_leak_patterns.local.txt"), patterns).unwrap();
  let bin = live_revision_bin(home);
  let binary = harness::built_binary("charliebot").display().to_string();
  assert!(!binary.contains('\''), "the binary path carries no quote: {binary}");
  let live_cli = bin.join(format!("charliebot-{LIVE_REVISION}"));
  harness::write_executable(&live_cli, format!("#!/usr/bin/env bash\nexec '{binary}' \"$@\"\n"));
  std::os::unix::fs::symlink(harness::repo_root(), bin.join(LIVE_REVISION).join("kit")).unwrap();
  stub_ssh_identity(&world.sandbox);
}

/// Runs the merge entry with `args` from the world's clone, which is the sandbox worktree. The entry pushes its
/// landing-queue ref over SSH, so its environment names the round's GitHub origin and sends those URLs back to the
/// sandbox's bare origin.
fn run_merge_entry(world: &MergeWorld, args: &[&str]) -> Run {
  let local_origin =
    git_in(&world.env, world.sandbox.root(), &["config", "--get", "remote.origin.url"]);
  let mut env = world.env.clone();
  merge_push_auth_env(&mut env, &local_origin);
  let mut command = harness::command("bash", &env);
  command.arg(merge_outside_round(world.sandbox.root())).args(args);
  run_in(&mut command, world.sandbox.root())
}

#[test]
#[ignore = "integration"]
fn a_merge_outside_a_round_resolves_a_relative_evidence_directory_and_names_one_that_does_not_resolve()
 {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  live_entry_host(&world);
  git_in(&world.env, world.sandbox.root(), &["push", "-q", "origin", "HEAD:refs/pull/5046/head"]);
  let claims = world.claims_dir().display().to_string();
  // The evidence directory is named relative to the clone the entry runs in, and resolves to that clone's evidence.
  let run =
    run_merge_entry(&world, &["--claims-dir", &claims, "--evidence-dir", "evidence", "5046"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
  // A relative path that does not resolve is refused by name, and the refusal says that the path is relative.
  let run = run_merge_entry(
    &world,
    &["--claims-dir", &claims, "--evidence-dir", "no-such-evidence", "5046"],
  );
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("no-such-evidence") && run.stderr.contains("relative path"),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_pr_head_the_clone_lacks_is_named_as_a_missing_object_and_the_entry_fetches_it_for_the_claim_check()
 {
  let mut world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  live_entry_host(&world);
  let origin = world.sandbox.root().join("origin.git");
  // A teammate's clone publishes the pull request's head to origin, and OTHER_CLAIMANT's branch there. The head changes
  // the claimed path; the claimant changes another file, so the two merge clean. This clone never fetches the head.
  let author = world.sandbox.dir("author");
  git_in(
    &world.env,
    world.sandbox.root(),
    &["clone", "-q", origin.to_str().unwrap(), author.to_str().unwrap()],
  );
  git_in(&world.env, &author, &["switch", "-q", "-c", OTHER_CLAIMANT, "origin/main"]);
  std::fs::write(author.join("other.txt"), "other\n").unwrap();
  git_in(&world.env, &author, &["add", "other.txt"]);
  git_in(&world.env, &author, &["commit", "-q", "-m", "other claim"]);
  git_in(
    &world.env,
    &author,
    &["push", "-q", "origin", &format!("HEAD:refs/heads/{OTHER_CLAIMANT}")],
  );
  git_in(&world.env, &author, &["switch", "-q", "-c", "pr-head", "origin/main"]);
  std::fs::create_dir_all(author.join("rust/crates/x/src")).unwrap();
  std::fs::write(author.join("rust/crates/x/src/lib.rs"), "pub fn x() {}\n").unwrap();
  git_in(&world.env, &author, &["add", "rust/crates/x/src/lib.rs"]);
  git_in(&world.env, &author, &["commit", "-q", "-m", "pr head"]);
  git_in(&world.env, &author, &["push", "-q", "origin", "HEAD:refs/pull/5046/head"]);
  let head = git_in(&world.env, &author, &["rev-parse", "HEAD"]);
  world.head = head.clone();
  world.env.insert("GH_HEAD_SHA".to_string(), head.clone());
  world.set_comments(&[verdict_comment(&head, CLEAN_REVIEW)]);
  world.set_readback("MERGED", &head);
  write_claims_into(&world.claims_dir(), &[("rust/crates/x/src/lib.rs", OTHER_CLAIMANT)]);

  // The claim check runs in a clone without the head: it names the missing object and reports no conflict.
  let run = world.merge_from_evidence(&["5046"]);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(&format!("missing object {head}")), "{}", run.describe());
  assert!(
    !run.stderr.contains("does not merge clean"),
    "a missing object is no conflict: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing merged: {}", run.describe());

  // The entry fetches the pull request's head into the clone, and the same claim check then passes.
  let evidence = world.evidence.display().to_string();
  let claims = world.claims_dir().display().to_string();
  let run =
    run_merge_entry(&world, &["--claims-dir", &claims, "--evidence-dir", &evidence, "5046"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("claim passed"), "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_comment_with_a_verdict_head_posts_the_head_line_that_pr_merge_reads() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  let review = world.sandbox.root().join("review.md");
  std::fs::write(&review, CLEAN_REVIEW).unwrap();

  let run = world.comment(&[
    "--verdict-head",
    &world.head,
    "--body-file",
    review.to_str().unwrap(),
    "--repo",
    "chnlich/charlie-bot",
    "5046",
  ]);

  assert_eq!(run.code, 0, "{}", run.describe());
  let posted =
    std::fs::read_to_string(&world.comment_body).expect("the verdict comment was posted");
  assert_eq!(posted, verdict_comment(&world.head, CLEAN_REVIEW), "{}", run.describe());
  let log = gh_log_lines(&world.gh_log);
  let calls: Vec<String> =
    log.iter().filter(|line| line.starts_with("pr comment")).cloned().collect();
  assert_eq!(calls.len(), 1, "{}", run.describe());
  assert!(!calls[0].contains("--verdict-head"), "gh receives no verdict flag: {}", calls[0]);
  assert!(
    log.contains(&"api repos/chnlich/charlie-bot/pulls/5046 --jq .head.sha".to_string()),
    "the verdict head was not read from the pull request the comment names: {log:?}"
  );
  // The comment the round posted is the one the merge reads back: the same head clears the merge.
  world.set_comments(&[posted]);
  let merge = world.merge(&["5046"]);
  assert_eq!(merge.code, 0, "{}", merge.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_comment_refuses_a_verdict_head_that_is_not_the_prs_full_head_and_posts_nothing() {
  // The pull request's head is the sandbox's head commit. Each call names a head that is empty, short, or an older
  // commit's full sha.
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  let review = world.sandbox.root().join("review.md");
  std::fs::write(&review, CLEAN_REVIEW).unwrap();
  let review = review.to_str().unwrap();
  let refusals = [
    ("an empty head", ""),
    ("a short sha", "0123abc"),
    ("a full sha that is not the head", OLDER_SHA),
  ];
  for (case, head) in refusals {
    let run = world.comment(&["--verdict-head", head, "--body-file", review, "5046"]);
    assert_eq!(run.code, 2, "{case}: {}", run.describe());
    assert!(
      run.stderr.contains(&world.head),
      "{case} does not name the pull request's head: {}",
      run.describe()
    );
    assert!(run.stderr.contains(head), "{case} does not name the given head: {}", run.describe());
    assert!(!world.comment_body.exists(), "{case} posted a comment");
  }
  let headless = world.comment(&["--body-file", review, "5046", "--verdict-head"]);
  assert_eq!(headless.code, 2, "{}", headless.describe());
  assert!(headless.stderr.contains("without a head value"), "{}", headless.describe());
  assert!(!world.comment_body.exists(), "a flag without a head posted a comment");
  assert!(
    gh_log_lines(&world.gh_log).iter().all(|line| !line.starts_with("pr comment")),
    "a refused verdict reached gh pr comment"
  );
}

/// A verdict's head is read from the pull request the call names: from the round's repository when the call names no
/// --repo, and the comment goes to that same pull request.
#[test]
#[ignore = "integration"]
fn a_pr_comment_verdict_reads_the_head_of_the_named_pr_in_the_round_repository() {
  let world = MergeWorld::new("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  let review = world.sandbox.root().join("review.md");
  std::fs::write(&review, CLEAN_REVIEW).unwrap();

  let run = world.comment(&[
    "--verdict-head",
    &world.head,
    "--body-file",
    review.to_str().unwrap(),
    "5046",
  ]);
  assert_eq!(run.code, 0, "{}", run.describe());
  let log = gh_log_lines(&world.gh_log);
  assert!(
    log.contains(
      &"api --hostname github.com repos/chnlich/charlie-bot/pulls/5046 --jq .head.sha".to_string()
    ),
    "the verdict head was not read from the named PR in the round repository: {log:?}"
  );
  assert!(
    log.iter().any(|line| line.starts_with(&format!("pr comment 5046 --repo {ROUND_REPOSITORY} "))),
    "the comment did not name the PR and the round repository: {log:?}"
  );
}

// -- the credential check: one scanner for the round's writes and the landing --

/// The fake credential value every case plants. It is long enough to pass the scanner's minimum length.
const CREDENTIAL_VALUE: &str = "fake-credential-value-0042";

/// The kinds of credential source the scanner reads.
#[derive(Clone, Copy, Debug)]
enum Kind {
  CredentialsLeaf,
  EnvToken,
  ClaudeFile,
  CodexFile,
}

const KINDS: [Kind; 4] = [Kind::CredentialsLeaf, Kind::EnvToken, Kind::ClaudeFile, Kind::CodexFile];

/// The sandbox environment with one credential value of `kind` planted, and the kind label the scanner must print.
fn planted_env(sandbox: &Sandbox, kind: Kind) -> (Env, &'static str) {
  let home = sandbox.dir("charliebot-home");
  std::fs::write(
    home.join("skills_leak_patterns.local.txt"),
    format!("{PATTERN_FILE_COMMENT}\n{PATTERN_TERM}\n"),
  )
  .unwrap();
  let gh_log = sandbox.root().join("gh-calls.log");
  let mut env = post_env(sandbox, &home, &gh_log);
  let label = match kind {
    Kind::CredentialsLeaf => {
      std::fs::write(
        home.join("credentials.yaml"),
        format!("planted:\n  api_key: {CREDENTIAL_VALUE}\n"),
      )
      .unwrap();
      "credentials.yaml leaf planted.api_key"
    }
    Kind::EnvToken => {
      env.insert("ANTHROPIC_AUTH_TOKEN".to_string(), CREDENTIAL_VALUE.to_string());
      "environment variable ANTHROPIC_AUTH_TOKEN"
    }
    Kind::ClaudeFile => {
      let dir = sandbox.dir("claude-config");
      std::fs::write(
        dir.join(".credentials.json"),
        format!(r#"{{"claudeAiOauth":{{"accessToken":"{CREDENTIAL_VALUE}","scopes":["user:inference"]}}}}"#),
      )
      .unwrap();
      env.insert("CLAUDE_CONFIG_DIR".to_string(), dir.display().to_string());
      "Claude credentials file"
    }
    Kind::CodexFile => {
      let dir = sandbox.dir("codex-home");
      std::fs::write(
        dir.join("auth.json"),
        format!(r#"{{"tokens":{{"access_token":"{CREDENTIAL_VALUE}"}}}}"#),
      )
      .unwrap();
      env.insert("CODEX_HOME".to_string(), dir.display().to_string());
      "Codex auth.json"
    }
  };
  (env, label)
}

/// A refused write: exit 3, the kind named on a stream, and the value on neither stream.
fn assert_credential_refusal(run: &Run, label: &str) {
  assert_eq!(run.code, 3, "{}", run.describe());
  assert!(
    run.stdout.contains(label) || run.stderr.contains(label),
    "the kind is named: {}",
    run.describe()
  );
  assert!(
    !run.stdout.contains(CREDENTIAL_VALUE) && !run.stderr.contains(CREDENTIAL_VALUE),
    "the value is never printed: {}",
    run.describe()
  );
}

/// The round's gh shim with its scanner beside it, on a PATH whose real gh stub logs its arguments. Returns the
/// environment, the shim's path and the kind label.
fn shim_setup(sandbox: &Sandbox, kind: Kind) -> (Env, PathBuf, &'static str) {
  let (mut env, label) = planted_env(sandbox, kind);
  let tools = sandbox.dir("tools");
  let read = |path: PathBuf| std::fs::read(path).unwrap();
  harness::write_executable(
    &tools.join("gh"),
    read(harness::repo_root().join("dev/improve/gh-shim.sh")),
  );
  harness::write_executable(&tools.join("check-skills-host-leak.sh"), read(leak_scanner()));
  harness::write_executable(
    &tools.join("leak-patterns.sh"),
    read(harness::repo_root().join("dev/leak-patterns.sh")),
  );
  let real = sandbox.dir("real-bin");
  harness::write_executable(&real.join("gh"), "printf '%s\\n' \"$*\" >> \"$GH_CALL_LOG\"\n");
  let inherited = env.get("PATH").cloned().expect("PATH is set");
  env.insert("PATH".to_string(), format!("{}:{}:{inherited}", tools.display(), real.display()));
  (env, tools.join("gh"), label)
}

#[test]
#[ignore = "integration"]
fn the_credential_check_names_each_kind_and_never_its_value() {
  let mut cases: Vec<(Kind, Option<&str>)> = KINDS.iter().map(|kind| (*kind, None)).collect();
  cases.extend(CREDENTIAL_ENV_NAMES.iter().map(|name| (Kind::EnvToken, Some(*name))));
  for (kind, env_name) in cases {
    let sandbox = Sandbox::new();
    let (mut env, label) = planted_env(&sandbox, kind);
    let label = match env_name {
      Some(name) => {
        env.remove("ANTHROPIC_AUTH_TOKEN");
        env.insert(name.to_string(), CREDENTIAL_VALUE.to_string());
        format!("environment variable {name}")
      }
      None => label.to_string(),
    };
    let values = sandbox.root().join("values");
    let mut collect = harness::command("bash", &env);
    collect.arg(leak_scanner()).arg("--credential-values");
    let collected = run(&mut collect);
    assert_eq!(collected.code, 0, "{}", collected.describe());
    std::fs::write(&values, &collected.stdout).unwrap();
    let mut check = harness::command("bash", &env);
    check.arg(leak_scanner()).arg("--credential-check").arg(&values).arg("scanned field");
    let refused =
      run_with_stdin(&mut check, sandbox.root(), &format!("the text holds {CREDENTIAL_VALUE}\n"));
    assert_credential_refusal(&refused, &label);
  }
}

#[test]
#[ignore = "integration"]
fn a_referenced_value_is_checked_and_an_unreadable_one_stops_the_check() {
  let sandbox = Sandbox::new();
  let (env, _) = planted_env(&sandbox, Kind::CredentialsLeaf);
  std::fs::write(
    sandbox.dir("charliebot-home").join("credentials.yaml"),
    "planted:\n  api_key: \"op://Vault/Item/key\"\n",
  )
  .unwrap();
  let collect = || {
    let mut command = harness::command("bash", &env);
    command.arg(leak_scanner()).arg("--credential-values");
    run(&mut command)
  };

  // The stand-in answers the one helper call the check makes, as the built binary does with a server.
  sandbox.stub("charliebot", &format!("printf '%s\\n' '{CREDENTIAL_VALUE}'\n"));
  let collected = collect();
  assert_eq!(collected.code, 0, "{}", collected.describe());
  assert_eq!(
    collected.stdout,
    format!("credentials.yaml leaf planted.api_key\t{CREDENTIAL_VALUE}\n")
  );

  sandbox.stub("charliebot", "echo 'needs the CharlieBot server' >&2\nexit 1\n");
  let refused = collect();
  assert_eq!(refused.code, 2, "{}", refused.describe());
  assert!(refused.stderr.contains("credentials.planted.api_key"), "{}", refused.describe());
}

#[test]
#[ignore = "integration"]
fn a_value_under_the_minimum_length_passes_the_credential_check() {
  let sandbox = Sandbox::new();
  let (env, _) = planted_env(&sandbox, Kind::CredentialsLeaf);
  // Eleven characters: under the scanner's minimum, so the value is not checked.
  std::fs::write(
    sandbox.dir("charliebot-home").join("credentials.yaml"),
    "planted:\n  api_key: fake-short1\n",
  )
  .unwrap();
  let values = sandbox.root().join("values");
  let mut collect = harness::command("bash", &env);
  collect.arg(leak_scanner()).arg("--credential-values");
  let collected = run(&mut collect);
  assert_eq!(collected.code, 0, "{}", collected.describe());
  assert!(collected.stdout.is_empty(), "no value is collected: {}", collected.describe());
  std::fs::write(&values, &collected.stdout).unwrap();
  let mut check = harness::command("bash", &env);
  check.arg(leak_scanner()).arg("--credential-check").arg(&values).arg("scanned field");
  let passed = run_with_stdin(&mut check, sandbox.root(), "the text holds fake-short1\n");
  assert_eq!(passed.code, 0, "{}", passed.describe());
}

#[test]
#[ignore = "integration"]
fn a_credentials_leaf_named_for_a_non_secret_is_left_out_of_the_values() {
  let sandbox = Sandbox::new();
  let (env, _) = planted_env(&sandbox, Kind::CredentialsLeaf);
  // The four skipped names, each as a last segment, and two leaves whose names only start with one of them:
  // `e.model_key` and `f.api_key` are the leaves that stay checked.
  std::fs::write(
    sandbox.dir("charliebot-home").join("credentials.yaml"),
    "a:\n  description: fake-description-a-0001\n\
     b:\n  model: fake-model-name-b-0002\n\
     c:\n  client_id: fake-client-id-c-0003\n\
     d:\n  app_id: fake-app-id-d-0004\n\
     e:\n  model_key: fake-model-key-e-0005\n\
     f:\n  api_key: fake-api-key-f-0006\n",
  )
  .unwrap();
  let mut collect = harness::command("bash", &env);
  collect.arg(leak_scanner()).arg("--credential-values");
  let collected = run(&mut collect);
  assert_eq!(collected.code, 0, "{}", collected.describe());
  let kinds: Vec<&str> =
    collected.stdout.lines().map(|line| line.split('\t').next().unwrap()).collect();
  assert_eq!(
    kinds,
    ["credentials.yaml leaf e.model_key", "credentials.yaml leaf f.api_key"],
    "{}",
    collected.describe()
  );
}

#[test]
#[ignore = "integration"]
fn the_list_mode_checks_every_field_in_one_process_and_names_the_first_hit() {
  let sandbox = Sandbox::new();
  let (env, label) = planted_env(&sandbox, Kind::CredentialsLeaf);
  let clean = sandbox.root().join("clean.txt");
  std::fs::write(&clean, "a clean text\n").unwrap();
  let leaking = sandbox.root().join("leaking.txt");
  std::fs::write(&leaking, format!("the text holds {CREDENTIAL_VALUE}\n")).unwrap();
  let values = sandbox.root().join("values");
  let mut collect = harness::command("bash", &env);
  collect.arg(leak_scanner()).arg("--credential-values");
  let collected = run(&mut collect);
  assert_eq!(collected.code, 0, "{}", collected.describe());
  std::fs::write(&values, &collected.stdout).unwrap();
  let list = sandbox.root().join("list");
  std::fs::write(
    &list,
    format!("clean field\t{}\nleaking field\t{}\n", clean.display(), leaking.display()),
  )
  .unwrap();
  let mut check = harness::command("bash", &env);
  check.arg(leak_scanner()).arg("--credential-check-list").arg(&values).arg(&list);
  assert_credential_refusal(&run(&mut check), label);
}

#[test]
#[ignore = "integration"]
fn a_credentials_file_that_does_not_parse_stops_the_check_without_printing_it() {
  let sandbox = Sandbox::new();
  let (env, _) = planted_env(&sandbox, Kind::CredentialsLeaf);
  std::fs::write(
    sandbox.dir("charliebot-home").join("credentials.yaml"),
    "planted:\n  - listed-unparsed-value\n",
  )
  .unwrap();
  let mut collect = harness::command("bash", &env);
  collect.arg(leak_scanner()).arg("--credential-values");
  let refused = run(&mut collect);
  assert_eq!(refused.code, 2, "{}", refused.describe());
  assert!(refused.stdout.is_empty(), "nothing is collected: {}", refused.describe());
  assert!(
    !refused.stderr.contains("listed-unparsed-value"),
    "the content is not printed: {}",
    refused.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_pr_comment_and_a_pr_create_refuse_a_credential_value_for_each_kind() {
  for kind in KINDS {
    let sandbox = Sandbox::new();
    let (env, label) = planted_env(&sandbox, kind);
    let body = body_file(&sandbox, "comment.md", &format!("Evidence with {CREDENTIAL_VALUE}\n"));
    let mut comment = harness::command("bash", &env);
    comment.arg(github_post()).args(["pr-comment", "--body-file"]).arg(&body).arg("5");
    assert_credential_refusal(&run_in(&mut comment, sandbox.root()), label);

    let clean = body_file(&sandbox, "clean.md", "## Evidence\nclean\n");
    let mut create = harness::command("bash", &env);
    create.arg(github_post()).args([
      "pr-create",
      "--title",
      &format!("Title {CREDENTIAL_VALUE}"),
      "--body-file",
    ]);
    create.arg(&clean).args(["--base", "main", "--head", "improve/perf/topic-slug"]);
    assert_credential_refusal(&run_in(&mut create, sandbox.root()), label);
    assert!(gh_log_lines(&sandbox.root().join("gh-calls.log")).is_empty(), "no gh call was sent");
  }
}

#[test]
#[ignore = "integration"]
fn a_push_refuses_a_credential_value_in_a_commit_message_for_each_kind() {
  for kind in KINDS {
    let sandbox = Sandbox::new();
    let (env, label) = planted_env(&sandbox, kind);
    let clone = push_repo(&sandbox, &env);
    std::fs::write(clone.join("bad.txt"), "bad\n").unwrap();
    git(&env, &clone, &["add", "bad.txt"]);
    git(&env, &clone, &["commit", "-q", "-m", &format!("follow {CREDENTIAL_VALUE}")]);
    let mut command = harness::command("bash", &env);
    command.arg(github_post()).args(["push", "-u", "origin", "improve/perf/topic-slug"]);
    assert_credential_refusal(&run_in(&mut command, &clone), label);
    assert!(!ls_remote(&env, &clone).contains("improve/perf/topic-slug"), "nothing was pushed");
  }
}

/// A clone that runs the repository's pre-push hook, its scanner and its pattern loader from its own dev directory.
fn hooked_clone(sandbox: &Sandbox, env: &Env) -> PathBuf {
  hook_clone(push_repo(sandbox, env), env)
}

/// `clone`, with the repository's pre-push hook, its scanner and its pattern loader installed from its own dev directory.
fn hook_clone(clone: PathBuf, env: &Env) -> PathBuf {
  let hooks = clone.join("dev/git-hooks");
  std::fs::create_dir_all(&hooks).unwrap();
  let root = harness::repo_root();
  harness::copy_file(&root.join("dev/git-hooks/pre-push"), &hooks.join("pre-push"));
  harness::copy_file(&leak_scanner(), &clone.join("dev/check-skills-host-leak.sh"));
  harness::copy_file(&root.join("dev/leak-patterns.sh"), &clone.join("dev/leak-patterns.sh"));
  harness::copy_file(&root.join("dev/push-text-lists.sh"), &clone.join("dev/push-text-lists.sh"));
  git(env, &clone, &["config", "core.hooksPath", "dev/git-hooks"]);
  clone
}

#[test]
#[ignore = "integration"]
fn a_push_refuses_a_credential_value_in_a_diff_through_the_pre_push_hook_for_each_kind() {
  for kind in KINDS {
    let sandbox = Sandbox::new();
    let (env, label) = planted_env(&sandbox, kind);
    let clone = hooked_clone(&sandbox, &env);
    std::fs::write(clone.join("bad.txt"), format!("the key is {CREDENTIAL_VALUE}\n")).unwrap();
    git(&env, &clone, &["add", "bad.txt"]);
    git(&env, &clone, &["commit", "-q", "-m", "clean message"]);

    // A bare git push: the hook refuses it, and git exits 1 with the kind named.
    let mut bare = harness::command("git", &env);
    bare.args(["push", "-q", "origin", "improve/perf/topic-slug"]);
    let refused = run_in(&mut bare, &clone);
    assert_ne!(refused.code, 0, "{}", refused.describe());
    assert_credential_refusal_text(&refused, label);
    assert!(!ls_remote(&env, &clone).contains("improve/perf/topic-slug"), "nothing was pushed");

    // The round's push: github-post passes the hook's refusal through as exit 3.
    let mut post = harness::command("bash", &env);
    post.arg(github_post()).args(["push", "-u", "origin", "improve/perf/topic-slug"]);
    assert_credential_refusal(&run_in(&mut post, &clone), label);
    assert!(!ls_remote(&env, &clone).contains("improve/perf/topic-slug"), "nothing was pushed");
  }
}

/// A refusal on the text streams only: a git push reports the hook's output on stderr.
fn assert_credential_refusal_text(run: &Run, label: &str) {
  assert!(run.stderr.contains(label), "the kind is named: {}", run.describe());
  assert!(
    !run.stdout.contains(CREDENTIAL_VALUE) && !run.stderr.contains(CREDENTIAL_VALUE),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_gh_shim_refuses_a_credential_value_in_an_argument_for_each_kind() {
  for kind in KINDS {
    let sandbox = Sandbox::new();
    let (env, shim, label) = shim_setup(&sandbox, kind);
    let mut command = harness::command(&shim, &env);
    command.args(["pr", "comment", "5", "--body", &format!("Evidence with {CREDENTIAL_VALUE}")]);
    assert_credential_refusal(&run_in(&mut command, sandbox.root()), label);
    assert!(
      gh_log_lines(&sandbox.root().join("gh-calls.log")).is_empty(),
      "the real gh did not run"
    );
  }
}

#[test]
#[ignore = "integration"]
fn a_gh_shim_refuses_a_credential_value_in_a_file_argument_for_each_kind() {
  for kind in KINDS {
    let sandbox = Sandbox::new();
    let (env, shim, label) = shim_setup(&sandbox, kind);
    let body = body_file(&sandbox, "comment.md", &format!("Evidence with {CREDENTIAL_VALUE}\n"));
    let mut comment = harness::command(&shim, &env);
    comment.args(["pr", "comment", "5", "--body-file"]).arg(&body);
    assert_credential_refusal(&run_in(&mut comment, sandbox.root()), label);

    let mut api = harness::command(&shim, &env);
    api
      .args(["api", "-X", "PATCH", "repos/o/r/pulls/5", "-F"])
      .arg(format!("body=@{}", body.display()));
    assert_credential_refusal(&run_in(&mut api, sandbox.root()), label);

    let mut stdin_body = harness::command(&shim, &env);
    stdin_body.args(["pr", "comment", "5", "--body-file", "-"]);
    let refused =
      run_with_stdin(&mut stdin_body, sandbox.root(), &format!("stdin holds {CREDENTIAL_VALUE}\n"));
    assert_credential_refusal(&refused, label);
    assert!(
      gh_log_lines(&sandbox.root().join("gh-calls.log")).is_empty(),
      "the real gh did not run"
    );
  }
}

#[test]
#[ignore = "integration"]
fn a_gh_api_field_refuses_a_credential_value_for_each_kind() {
  for kind in KINDS {
    let sandbox = Sandbox::new();
    let (env, shim, label) = shim_setup(&sandbox, kind);
    let mut command = harness::command(&shim, &env);
    command
      .args(["api", "-X", "PATCH", "repos/o/r/pulls/5", "-f"])
      .arg(format!("title=Title {CREDENTIAL_VALUE}"));
    assert_credential_refusal(&run_in(&mut command, sandbox.root()), label);
    assert!(
      gh_log_lines(&sandbox.root().join("gh-calls.log")).is_empty(),
      "the real gh did not run"
    );
  }
}

#[test]
#[ignore = "integration"]
fn a_gh_shim_passes_a_clean_call_to_the_real_gh() {
  let sandbox = Sandbox::new();
  let (env, shim, _) = shim_setup(&sandbox, Kind::CredentialsLeaf);
  let mut command = harness::command(&shim, &env);
  command.args(["pr", "view", "5", "--json", "url"]);
  let passed = run_in(&mut command, sandbox.root());
  assert_eq!(passed.code, 0, "{}", passed.describe());
  // A call that names its repository passes the same argument checks, and the real gh receives the flag.
  let mut named = harness::command(&shim, &env);
  named.args(["run", "list", "--repo", ROUND_REPOSITORY, "--branch", "main"]);
  let named_passed = run_in(&mut named, sandbox.root());
  assert_eq!(named_passed.code, 0, "{}", named_passed.describe());
  assert_eq!(
    gh_log_lines(&sandbox.root().join("gh-calls.log")),
    vec![
      "pr view 5 --json url".to_string(),
      format!("run list --repo {ROUND_REPOSITORY} --branch main")
    ]
  );
}

// -- the scanner's option handling and list modes --

/// A scanner run in the sandbox root with the given arguments and no stdin text.
fn scan(env: &Env, args: &[&str]) -> Run {
  let mut command = harness::command("bash", env);
  command.arg(leak_scanner()).args(args);
  run(&mut command)
}

#[test]
#[ignore = "integration"]
fn an_unknown_option_exits_2() {
  let sandbox = Sandbox::new();
  let env = pinned_git_env(&sandbox);
  for args in [&["--bogus"][..], &["--require-local-patterns", "--bogus"][..]] {
    let run = scan(&env, args);
    assert_eq!(run.code, 2, "{args:?}: {}", run.describe());
    assert!(run.stderr.contains("--bogus"), "{args:?}: {}", run.describe());
  }
}

#[test]
#[ignore = "integration"]
fn require_local_patterns_refuses_a_missing_empty_or_comments_only_file() {
  let sandbox = Sandbox::new();
  let mut env = pinned_git_env(&sandbox);
  let home = sandbox.dir("pattern-home");
  env.insert("CHARLIEBOT_HOME".to_string(), home.display().to_string());
  let file = home.join("skills_leak_patterns.local.txt");

  // Missing: the file was never written.
  let run = scan(&env, &["--require-local-patterns", "--stdin"]);
  assert_eq!(run.code, 2, "missing: {}", run.describe());

  // Empty, then comments-only: no active pattern.
  for contents in ["", "# only a comment\n\n  # another\n"] {
    std::fs::write(&file, contents).unwrap();
    let run = scan(&env, &["--require-local-patterns", "--stdin"]);
    assert_eq!(run.code, 2, "{contents:?}: {}", run.describe());
  }

  // Unreadable: the same refusal.
  std::fs::write(&file, format!("{PATTERN_TERM}\n")).unwrap();
  let mut perms = std::fs::metadata(&file).unwrap().permissions();
  use std::os::unix::fs::PermissionsExt;
  perms.set_mode(0o000);
  std::fs::set_permissions(&file, perms).unwrap();
  let run = scan(&env, &["--require-local-patterns", "--stdin"]);
  assert_eq!(run.code, 2, "unreadable: {}", run.describe());
  let mut perms = std::fs::metadata(&file).unwrap().permissions();
  perms.set_mode(0o644);
  std::fs::set_permissions(&file, perms).unwrap();

  // An active pattern passes the gate and scans.
  let run = scan(&env, &["--require-local-patterns", "--stdin"]);
  assert_eq!(run.code, 0, "active: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn the_list_modes_refuse_a_missing_list_or_target() {
  let sandbox = Sandbox::new();
  let mut env = pinned_git_env(&sandbox);
  let home = pattern_home(&sandbox);
  env.insert("CHARLIEBOT_HOME".to_string(), home.display().to_string());
  let values = sandbox.root().join("values");
  std::fs::write(&values, "").unwrap();
  let list = sandbox.root().join("list");
  std::fs::write(&list, format!("a field\t{}\n", sandbox.root().join("absent").display())).unwrap();

  for args in [
    vec!["--check-list", "/nonexistent"],
    vec!["--credential-check-list", values.to_str().unwrap(), "/nonexistent"],
    vec!["--check-list", list.to_str().unwrap()],
    vec!["--credential-check-list", values.to_str().unwrap(), list.to_str().unwrap()],
  ] {
    let run = scan(&env, &args);
    assert_eq!(run.code, 2, "{args:?}: {}", run.describe());
  }
}

#[test]
#[ignore = "integration"]
fn a_check_list_names_the_leaking_field() {
  let sandbox = Sandbox::new();
  let mut env = pinned_git_env(&sandbox);
  let home = pattern_home(&sandbox);
  env.insert("CHARLIEBOT_HOME".to_string(), home.display().to_string());
  let clean = body_file(&sandbox, "clean.txt", "clean text\n");
  let leaking = body_file(&sandbox, "leaking.txt", &format!("the {PATTERN_TERM} value\n"));
  let list = sandbox.root().join("list");
  std::fs::write(&list, format!("first\t{}\nsecond\t{}\n", clean.display(), leaking.display()))
    .unwrap();
  let run = scan(&env, &["--require-local-patterns", "--check-list", list.to_str().unwrap()]);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stdout.contains("Leak hit in second"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn host_patterns_only_skips_the_generic_rules() {
  let sandbox = Sandbox::new();
  let mut env = pinned_git_env(&sandbox);
  let home = pattern_home(&sandbox);
  env.insert("CHARLIEBOT_HOME".to_string(), home.display().to_string());

  // Generic leaks pass: the local patterns alone apply.
  let mut command = harness::command("bash", &env);
  command.arg(leak_scanner()).args(["--require-local-patterns", "--host-patterns-only", "--stdin"]);
  let run =
    run_with_stdin(&mut command, sandbox.root(), &format!("id {SESSION_ID}\n{HOME_PATH_TEXT}\n"));
  assert_eq!(run.code, 0, "{}", run.describe());

  // A local pattern still hits.
  let mut command = harness::command("bash", &env);
  command.arg(leak_scanner()).args(["--require-local-patterns", "--host-patterns-only", "--stdin"]);
  let run = run_with_stdin(&mut command, sandbox.root(), &format!("the {PATTERN_TERM} value\n"));
  assert_eq!(run.code, 1, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_diff_path_view_line_is_admitted_and_a_diff_added_view_line_is_refused() {
  let sandbox = Sandbox::new();
  let (env, _gh_log, _home) = post(&sandbox);
  let mut command = harness::command("bash", &env);
  command.arg(leak_scanner()).arg("--stdin");
  let admitted =
    run_with_stdin(&mut command, sandbox.root(), &format!("View: /diff?session={SESSION_ID}\n"));
  assert_eq!(admitted.code, 0, "{}", admitted.describe());
  let refused =
    run_with_stdin(&mut command, sandbox.root(), &format!("+View: /diff?session={SESSION_ID}\n"));
  assert_eq!(refused.code, 1, "{}", refused.describe());
}

#[test]
#[ignore = "integration"]
fn a_corrupt_gz_in_file_mode_exits_2() {
  let sandbox = Sandbox::new();
  let (repo, env) = leak_repo(&sandbox);
  std::fs::write(repo.join("fixture.gz"), b"not a gzip member").unwrap();
  let run = scan_in(&env, &repo, &["fixture.gz"]);
  assert_eq!(run.code, 2, "{}", run.describe());
}

/// A scanner run inside `cwd`, for the file mode that reads the repository.
fn scan_in(env: &Env, cwd: &Path, args: &[&str]) -> Run {
  let mut command = harness::command("bash", env);
  command.arg(cwd.join("dev/check-skills-host-leak.sh")).args(args);
  run_in(&mut command, cwd)
}

// -- the hooks' pattern requirements --

/// The hook environment of `leak_repo`, re-pointed at `patterns` as the only pattern file.
fn extra_patterns_env(env: &Env, patterns: &Path) -> Env {
  let mut env = env.clone();
  env.insert("EXTRA_PATTERNS_FILE".to_string(), patterns.display().to_string());
  env
}

#[test]
#[ignore = "integration"]
fn the_commit_hooks_refuse_a_missing_or_empty_pattern_file() {
  let sandbox = Sandbox::new();
  let (repo, env) = leak_repo(&sandbox);
  std::fs::write(repo.join("note.txt"), "clean\n").unwrap();

  for (label, file) in [
    ("missing", sandbox.root().join("absent-patterns")),
    ("empty", body_file(&sandbox, "empty-patterns", "")),
    ("comments-only", body_file(&sandbox, "comment-patterns", "# nothing active\n")),
  ] {
    let env = extra_patterns_env(&env, &file);
    assert_eq!(leak_run(&repo, &env, &["add", "note.txt"]).code, 0, "{label}");
    let commit = leak_run(&repo, &env, &["commit", "-m", "clean message"]);
    assert_ne!(commit.code, 0, "{label}: {}", commit.describe());
    assert!(commit.stderr.contains("patterns file"), "{label}: {}", commit.describe());
    assert_eq!(leak_run(&repo, &env, &["reset", "-q"]).code, 0, "{label}");
  }
}

#[test]
#[ignore = "integration"]
fn the_commit_hooks_catch_a_local_pattern_in_the_diff_and_the_message() {
  let sandbox = Sandbox::new();
  let (repo, env) = leak_repo(&sandbox);

  // `secretmarker` is the pattern file's term.
  std::fs::write(repo.join("note.txt"), "text secretmarker\n").unwrap();
  assert_eq!(leak_run(&repo, &env, &["add", "note.txt"]).code, 0);
  let commit = leak_run(&repo, &env, &["commit", "-m", "clean"]);
  assert_ne!(commit.code, 0, "{}", commit.describe());
  assert!(commit.stderr.contains("note.txt"), "{}", commit.describe());
  assert_eq!(leak_run(&repo, &env, &["reset", "-q"]).code, 0);

  std::fs::write(repo.join("note.txt"), "clean\n").unwrap();
  assert_eq!(leak_run(&repo, &env, &["add", "note.txt"]).code, 0);
  let commit = leak_run(&repo, &env, &["commit", "-m", "about secretmarker"]);
  assert_ne!(commit.code, 0, "{}", commit.describe());
  assert!(commit.stderr.contains("commit message"), "{}", commit.describe());
}

#[test]
#[ignore = "integration"]
fn the_pre_push_hook_refuses_a_missing_or_empty_pattern_file() {
  let sandbox = Sandbox::new();
  let (env, _gh_log, _home) = post(&sandbox);
  let clone = hooked_clone(&sandbox, &env);
  for (label, file) in [
    ("missing", sandbox.root().join("absent-patterns")),
    ("comments-only", body_file(&sandbox, "comment-patterns", "# nothing active\n")),
  ] {
    let env = extra_patterns_env(&env, &file);
    let mut push = harness::command("git", &env);
    push.args(["push", "-q", "origin", "improve/perf/topic-slug"]);
    let run = run_in(&mut push, &clone);
    assert_ne!(run.code, 0, "{label}: {}", run.describe());
    assert!(
      !ls_remote(&extra_patterns_env(&env, &file), &clone).contains("improve/perf/topic-slug"),
      "{label}: nothing was pushed"
    );
  }
}

#[test]
#[ignore = "integration"]
fn the_pre_push_hook_catches_a_local_pattern_in_each_published_text() {
  let sandbox = Sandbox::new();
  let (env, _gh_log, _home) = post(&sandbox);
  // EXTRA_PATTERNS_FILE adds a second term on top of the home file's fictionalmarker.
  let extra = body_file(&sandbox, "extra-patterns", &format!("{PATTERN_TERM}\nextramarker\n"));
  let env = extra_patterns_env(&env, &extra);

  let clone = hooked_clone(&sandbox, &env);
  let push = |env: &Env, clone: &Path| {
    let mut command = harness::command("git", env);
    command.args(["push", "-q", "origin", "HEAD:refs/heads/scanned"]);
    run_in(&mut command, clone)
  };

  // A pattern in the diff.
  std::fs::write(clone.join("note.txt"), "carries extramarker\n").unwrap();
  git(&env, &clone, &["add", "note.txt"]);
  git(&env, &clone, &["commit", "-q", "-m", "clean"]);
  let run = push(&env, &clone);
  assert_ne!(run.code, 0, "diff: {}", run.describe());
  assert!(run.stdout.contains("diff"), "diff: {}", run.describe());

  // A pattern in a `*.gz` blob.
  git(&env, &clone, &["reset", "--hard", "-q", "HEAD~1"]);
  let mut command = harness::command("bash", &env);
  command.args(["-c", "printf 'compressed extramarker' | gzip -n > blob.gz"]);
  run_in(&mut command, &clone);
  git(&env, &clone, &["add", "blob.gz"]);
  git(&env, &clone, &["commit", "-q", "-m", "clean"]);
  let run = push(&env, &clone);
  assert_ne!(run.code, 0, "gz: {}", run.describe());
  assert!(run.stdout.contains("blob.gz"), "gz: {}", run.describe());

  // A pattern in the message.
  git(&env, &clone, &["reset", "--hard", "-q", "HEAD~1"]);
  git(&env, &clone, &["commit", "-q", "--allow-empty", "-m", "about extramarker"]);
  let run = push(&env, &clone);
  assert_ne!(run.code, 0, "message: {}", run.describe());

  // A pattern in the author identity.
  git(&env, &clone, &["reset", "--hard", "-q", "HEAD~1"]);
  let mut bad_env = env.clone();
  bad_env.insert("GIT_AUTHOR_EMAIL".to_string(), "extramarker@example.invalid".to_string());
  git(&bad_env, &clone, &["commit", "-q", "--allow-empty", "-m", "clean"]);
  let run = push(&bad_env, &clone);
  assert_ne!(run.code, 0, "identity: {}", run.describe());
  assert!(run.stdout.contains("identity"), "identity: {}", run.describe());
  git(&env, &clone, &["reset", "--hard", "-q", "HEAD~1"]);

  // A pattern in the pushed ref name.
  let mut bad_ref = harness::command("git", &env);
  bad_ref.args(["push", "-q", "origin", "HEAD:refs/heads/feat-extramarker"]);
  let run = run_in(&mut bad_ref, &clone);
  assert_ne!(run.code, 0, "ref name: {}", run.describe());
  assert!(run.stdout.contains("ref name"), "ref name: {}", run.describe());
  assert!(!ls_remote(&env, &clone).contains("scanned"), "nothing was pushed");
}

#[test]
#[ignore = "integration"]
fn the_pre_push_hook_catches_a_generic_leak_in_a_touched_doc() {
  let sandbox = Sandbox::new();
  let (env, _gh_log, _home) = post(&sandbox);
  let clone = hooked_clone(&sandbox, &env);
  std::fs::create_dir_all(clone.join("skills/demo")).unwrap();
  std::fs::write(clone.join("skills/demo/notes.md"), format!("{HOME_PATH_TEXT}\n")).unwrap();
  git(&env, &clone, &["add", "skills/demo/notes.md"]);
  git(&env, &clone, &["commit", "-q", "-m", "add notes"]);
  let mut push = harness::command("git", &env);
  push.args(["push", "-q", "origin", "HEAD:refs/heads/scanned"]);
  let run = run_in(&mut push, &clone);
  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("doc skills/demo/notes.md"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn the_pre_push_hook_refuses_a_corrupt_gz_blob() {
  let sandbox = Sandbox::new();
  let (env, _gh_log, _home) = post(&sandbox);
  let clone = hooked_clone(&sandbox, &env);
  std::fs::write(clone.join("blob.gz"), b"not a gzip member").unwrap();
  git(&env, &clone, &["add", "blob.gz"]);
  git(&env, &clone, &["commit", "-q", "-m", "the fixture"]);
  let mut push = harness::command("git", &env);
  push.args(["push", "-q", "origin", "HEAD:refs/heads/scanned"]);
  let run = run_in(&mut push, &clone);
  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("decompress"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pre_push_credential_hit_writes_the_hit_file_and_github_post_passes_3() {
  let sandbox = Sandbox::new();
  let (env, _gh_log, _home) = post(&sandbox);
  let home = sandbox.root().join("charliebot-home");
  std::fs::write(
    home.join("credentials.yaml"),
    format!("planted:\n  api_key: {CREDENTIAL_VALUE}\n"),
  )
  .unwrap();
  let clone = hooked_clone(&sandbox, &env);
  std::fs::write(clone.join("bad.txt"), format!("the key is {CREDENTIAL_VALUE}\n")).unwrap();
  git(&env, &clone, &["add", "bad.txt"]);
  git(&env, &clone, &["commit", "-q", "-m", "clean"]);

  let hit_file = sandbox.root().join("credential-hit");
  let mut hooked = env.clone();
  hooked.insert("CHARLIEBOT_CREDENTIAL_HIT_FILE".to_string(), hit_file.display().to_string());
  let mut push = harness::command("git", &hooked);
  push.args(["push", "-q", "origin", "improve/perf/topic-slug"]);
  let refused = run_in(&mut push, &clone);
  assert_ne!(refused.code, 0, "{}", refused.describe());
  assert_credential_refusal_text(&refused, "credentials.yaml leaf planted.api_key");
  let hit = std::fs::read_to_string(&hit_file).expect("the hit file was written");
  assert!(hit.contains("credentials.yaml leaf planted.api_key"), "{hit}");
  assert!(!hit.contains(CREDENTIAL_VALUE), "the value is not written: {hit}");

  // The round's push passes the hook's credential refusal through as exit 3.
  let mut post = harness::command("bash", &env);
  post.arg(github_post()).args(["push", "-u", "origin", "improve/perf/topic-slug"]);
  let run = run_in(&mut post, &clone);
  assert_eq!(run.code, 3, "{}", run.describe());
  assert!(!ls_remote(&env, &clone).contains("improve/perf/topic-slug"), "nothing was pushed");
}

#[test]
#[ignore = "integration"]
fn the_pre_push_hook_skips_published_main_commits_after_rebase_and_checks_new_ones() {
  let sandbox = Sandbox::new();
  let (env, _gh_log, _home) = post(&sandbox);
  let clone = hooked_clone(&sandbox, &env);
  let branch = "improve/perf/topic-slug";
  git(&env, &clone, &["push", "-q", "-u", "origin", branch]);
  let initial_remote_tip = git(&env, &clone, &["rev-parse", "HEAD"]);

  // Advance origin/main from a separate clone with a commit whose message matches the local pattern file.
  let origin = sandbox.root().join("origin.git");
  let other = sandbox.dir("other-clone");
  git(
    &env,
    sandbox.root(),
    &["clone", "-q", "-b", "main", origin.to_str().unwrap(), other.to_str().unwrap()],
  );
  std::fs::write(other.join("main.txt"), "main move\n").unwrap();
  git(&env, &other, &["add", "main.txt"]);
  git(&env, &other, &["commit", "-q", "-m", &format!("main move {PATTERN_TERM}")]);
  git(&env, &other, &["push", "-q", "origin", "main"]);

  // Rebase the already-pushed task branch onto the moved origin/main and push with --force-with-lease.
  git(&env, &clone, &["fetch", "-q", "origin", "main"]);
  git(&env, &clone, &["rebase", "-q", "origin/main"]);
  let mut force_push = harness::command("git", &env);
  force_push.args(["push", "-q", "--force-with-lease", "origin", branch]);
  let passed = run_in(&mut force_push, &clone);
  assert_eq!(
    passed.code,
    0,
    "rebased push should skip published main commit: {}",
    passed.describe()
  );
  let rebased_tip = git(&env, &clone, &["rev-parse", "HEAD"]);
  assert_ne!(rebased_tip, initial_remote_tip);
  assert!(
    git(&env, &clone, &["ls-remote", "origin", &format!("refs/heads/{branch}")])
      .contains(&rebased_tip),
    "rebased tip should be on origin"
  );

  // A new local commit with a leaking message on the rebased branch is refused and named.
  git(&env, &clone, &["commit", "-q", "--allow-empty", "-m", &format!("local {PATTERN_TERM}")]);
  let bad_msg_sha = git(&env, &clone, &["rev-parse", "HEAD"]);
  let mut bad_msg_push = harness::command("git", &env);
  bad_msg_push.args(["push", "-q", "--force-with-lease", "origin", branch]);
  let refused = run_in(&mut bad_msg_push, &clone);
  assert_ne!(refused.code, 0, "{}", refused.describe());
  assert!(refused.stdout.contains(&bad_msg_sha), "{}", refused.describe());
  assert!(
    git(&env, &clone, &["ls-remote", "origin", &format!("refs/heads/{branch}")])
      .contains(&rebased_tip),
    "remote tip must not move on message leak"
  );

  // A new local commit with a leaking diff on the rebased branch is also refused and named.
  git(&env, &clone, &["reset", "--hard", "-q", "HEAD~1"]);
  std::fs::write(clone.join("leak.txt"), format!("value {PATTERN_TERM}\n")).unwrap();
  git(&env, &clone, &["add", "leak.txt"]);
  git(&env, &clone, &["commit", "-q", "-m", "clean message"]);
  let bad_diff_sha = git(&env, &clone, &["rev-parse", "HEAD"]);
  let mut bad_diff_push = harness::command("git", &env);
  bad_diff_push.args(["push", "-q", "--force-with-lease", "origin", branch]);
  let refused = run_in(&mut bad_diff_push, &clone);
  assert_ne!(refused.code, 0, "{}", refused.describe());
  assert!(refused.stdout.contains(&bad_diff_sha), "{}", refused.describe());
  assert!(
    git(&env, &clone, &["ls-remote", "origin", &format!("refs/heads/{branch}")])
      .contains(&rebased_tip),
    "remote tip must not move on diff leak"
  );

  // An ordinary fast-forward push passes when clean and refuses when a new commit leaks.
  git(&env, &clone, &["reset", "--hard", "-q", "HEAD~1"]);
  std::fs::write(clone.join("ff.txt"), "clean fast-forward\n").unwrap();
  git(&env, &clone, &["add", "ff.txt"]);
  git(&env, &clone, &["commit", "-q", "-m", "clean ff"]);
  let ff_tip = git(&env, &clone, &["rev-parse", "HEAD"]);
  let mut ff_push = harness::command("git", &env);
  ff_push.args(["push", "-q", "origin", branch]);
  let ff_passed = run_in(&mut ff_push, &clone);
  assert_eq!(ff_passed.code, 0, "{}", ff_passed.describe());
  assert!(
    git(&env, &clone, &["ls-remote", "origin", &format!("refs/heads/{branch}")]).contains(&ff_tip),
    "fast-forward tip should be on origin"
  );

  // Even without a local tracking ref for the branch, the existing remote tip itself is still excluded.
  git(&env, &other, &["fetch", "-q", "origin", &format!("{branch}:{branch}")]);
  git(&env, &other, &["checkout", "-q", branch]);
  git(
    &env,
    &other,
    &["commit", "-q", "--allow-empty", "-m", &format!("published elsewhere {PATTERN_TERM}")],
  );
  git(&env, &other, &["push", "-q", "origin", branch]);
  git(&env, &clone, &["fetch", "-q", "origin", branch]);
  git(&env, &clone, &["reset", "--hard", "-q", "FETCH_HEAD"]);
  git(&env, &clone, &["update-ref", "-d", &format!("refs/remotes/origin/{branch}")]);
  git(&env, &clone, &["commit", "-q", "--allow-empty", "-m", "clean atop remote tip"]);
  let mut unref_ff_push = harness::command("git", &env);
  unref_ff_push.args(["push", "-q", "origin", branch]);
  let unref_ff_passed = run_in(&mut unref_ff_push, &clone);
  assert_eq!(unref_ff_passed.code, 0, "{}", unref_ff_passed.describe());

  // A new branch keeps scanning commits not reachable from any remote ref.
  git(&env, &clone, &["switch", "-q", "-c", "new-topic", "origin/main"]);
  git(
    &env,
    &clone,
    &["commit", "-q", "--allow-empty", "-m", &format!("new branch {PATTERN_TERM}")],
  );
  let new_bad_sha = git(&env, &clone, &["rev-parse", "HEAD"]);
  let mut new_bad_push = harness::command("git", &env);
  new_bad_push.args(["push", "-q", "-u", "origin", "new-topic"]);
  let new_refused = run_in(&mut new_bad_push, &clone);
  assert_ne!(new_refused.code, 0, "{}", new_refused.describe());
  assert!(new_refused.stdout.contains(&new_bad_sha), "{}", new_refused.describe());
  assert!(!ls_remote(&env, &clone).contains("new-topic"));
}

// -- github-post.sh push and the required pattern file --

#[test]
#[ignore = "integration"]
fn pr_writes_refuse_an_empty_or_comments_only_pattern_file() {
  let sandbox = Sandbox::new();
  let (env, gh_log, home) = post(&sandbox);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);
  for contents in ["", "# only a comment\n"] {
    std::fs::write(home.join("skills_leak_patterns.local.txt"), contents).unwrap();
    let mut comment = harness::command("bash", &env);
    comment.arg(github_post()).args(["pr-comment", "--body-file"]).arg(&body).arg("5");
    let run = run_in(&mut comment, sandbox.root());
    assert_eq!(run.code, 2, "{contents:?}: {}", run.describe());
    let mut create = harness::command("bash", &env);
    create
      .arg(github_post())
      .args(["pr-create", "--title", "clean", "--body-file"])
      .arg(&body)
      .args(["--base", "main"]);
    let run = run_in(&mut create, sandbox.root());
    assert_eq!(run.code, 2, "{contents:?}: {}", run.describe());
  }
  assert!(gh_log_lines(&gh_log).is_empty(), "nothing was sent");
}

#[test]
#[ignore = "integration"]
fn a_push_checks_a_non_head_refspec_and_its_gz_blobs() {
  let sandbox = Sandbox::new();
  let (env, _gh_log, _home) = post(&sandbox);
  let clone = push_repo(&sandbox, &env);

  // A side branch whose tip holds the pattern in its diff and in a `*.gz` blob; HEAD stays clean.
  git(&env, &clone, &["switch", "-c", "side"]);
  std::fs::write(clone.join("note.txt"), format!("carries {PATTERN_TERM}\n")).unwrap();
  let mut command = harness::command("bash", &env);
  command.args(["-c", "printf 'compressed text' | gzip -n > blob.gz"]);
  run_in(&mut command, &clone);
  git(&env, &clone, &["add", "."]);
  git(&env, &clone, &["commit", "-q", "-m", "the side change"]);
  git(&env, &clone, &["switch", "-q", "improve/perf/topic-slug"]);

  for spec in ["side:side", "side:main"] {
    let run = {
      let mut command = harness::command("bash", &env);
      command.arg(github_post()).args(["push", "origin", spec]);
      run_in(&mut command, &clone)
    };
    assert_eq!(run.code, 1, "{spec}: {}", run.describe());
    assert!(run.stdout.contains("Leak hit in commit"), "{spec}: {}", run.describe());
    assert!(!ls_remote(&env, &clone).contains("refs/heads/side"), "{spec}: nothing was pushed");
  }

  // The same refspec through a gz blob: rewrite the side tip so only the blob carries the term.
  git(&env, &clone, &["switch", "-q", "side"]);
  std::fs::write(clone.join("note.txt"), "clean\n").unwrap();
  let mut command = harness::command("bash", &env);
  command.args(["-c", &format!("printf 'compressed {PATTERN_TERM}' | gzip -n > blob.gz")]);
  run_in(&mut command, &clone);
  git(&env, &clone, &["add", "."]);
  git(&env, &clone, &["commit", "-q", "--amend", "-m", "the side change"]);
  git(&env, &clone, &["switch", "-q", "improve/perf/topic-slug"]);
  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["push", "origin", "side:side"]);
  let run = run_in(&mut command, &clone);
  assert_eq!(run.code, 1, "gz: {}", run.describe());
  assert!(run.stdout.contains("blob.gz"), "gz: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_push_with_a_lone_remote_checks_the_current_branch() {
  let sandbox = Sandbox::new();
  let (env, _gh_log, _home) = post(&sandbox);
  let clone = push_repo(&sandbox, &env);
  std::fs::write(clone.join("bad.txt"), "bad\n").unwrap();
  git(&env, &clone, &["add", "bad.txt"]);
  git(&env, &clone, &["commit", "-q", "-m", &format!("follow {PATTERN_TERM}")]);

  let mut command = harness::command("bash", &env);
  command.arg(github_post()).args(["push", "-u", "origin"]);
  let run = run_in(&mut command, &clone);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(!ls_remote(&env, &clone).contains("improve/perf/topic-slug"));
}

// -- github-post.sh: the View sessions of a web page PR, checked against the launch record --

/// A session the live server knows, which the launch record lists.
const LIVE_SESSION: &str = "8b58f33e-b5ee-58e7-8520-9a416d12096f";
/// A session id the launch record does not list.
const ABSENT_SESSION: &str = "00000000-0000-4000-8000-0000000000aa";
/// The read time that each launch record in these tests names.
const RECORD_READ_AT: &str = "2026-11-27T14:29:35Z";
/// A changed path that alters a CharlieBot web page, and one that alters none.
const WEB_PATH: &str = "web/templates/index.html";
const PLAIN_PATH: &str = "docs/notes.md";

/// Writes the live sessions record into `dir`: its read time, then one line per session the record lists.
fn write_live_sessions(dir: &Path, sessions: &[&str]) {
  let lines: String = sessions.iter().map(|session| format!("{session}\tsession name\n")).collect();
  std::fs::write(dir.join("live-sessions.tsv"), format!("read_at\t{RECORD_READ_AT}\n{lines}"))
    .unwrap();
}

#[test]
#[ignore = "integration"]
fn a_web_pr_naming_a_session_the_launch_record_lists_is_sent_at_pr_create() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  write_live_sessions(Path::new(&env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);
  let clone = push_repo_changing(&sandbox, &env, WEB_PATH, "change\n");
  let evidence = sandbox.dir("evidence");
  let names = write_round_pair(&evidence);
  let body = body_file(
    &sandbox,
    "body.md",
    &body_naming(&names, &format!("\nView: /?session={LIVE_SESSION}\n")),
  );

  let run = pr_create_with_evidence(&env, &clone, &body, &evidence);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    gh_log_lines(&gh_log).iter().any(|line| line.contains("pr create")),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_web_pr_naming_a_session_the_launch_record_lacks_is_refused_at_pr_create() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  write_live_sessions(Path::new(&env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);
  let clone = push_repo_changing(&sandbox, &env, WEB_PATH, "change\n");
  let evidence = sandbox.dir("evidence");
  let names = write_round_pair(&evidence);
  let body = body_file(
    &sandbox,
    "body.md",
    &body_naming(&names, &format!("\nView: /?session={ABSENT_SESSION}\n")),
  );

  let run = pr_create_with_evidence(&env, &clone, &body, &evidence);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(ABSENT_SESSION), "the refusal names the session: {}", run.describe());
  assert!(
    run.stderr.contains(RECORD_READ_AT),
    "the refusal names the record's read time: {}",
    run.describe()
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "nothing may be sent: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_web_pr_naming_a_session_with_no_launch_record_stops_at_pr_create() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  std::fs::remove_file(Path::new(&env["IMPROVE_LAUNCH_DIR"]).join("live-sessions.tsv")).unwrap();
  let clone = push_repo_changing(&sandbox, &env, WEB_PATH, "change\n");
  let evidence = sandbox.dir("evidence");
  let names = write_round_pair(&evidence);
  let body = body_file(
    &sandbox,
    "body.md",
    &body_naming(&names, &format!("\nView: /?session={LIVE_SESSION}\n")),
  );

  let run = pr_create_with_evidence(&env, &clone, &body, &evidence);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("no live sessions record"), "the stop is named: {}", run.describe());
  assert!(gh_log_lines(&gh_log).is_empty(), "nothing may be sent: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_web_pr_naming_an_unlisted_session_with_the_not_found_marker_is_sent_at_pr_create() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  write_live_sessions(Path::new(&env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);
  let clone = push_repo_changing(&sandbox, &env, WEB_PATH, "change\n");
  let evidence = sandbox.dir("evidence");
  let names = write_round_pair(&evidence);
  let view = format!("\nView (not-found): /?session={ABSENT_SESSION}\n");
  let body = body_file(&sandbox, "body.md", &body_naming(&names, &view));

  let run = pr_create_with_evidence(&env, &clone, &body, &evidence);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    gh_log_lines(&gh_log).iter().any(|line| line.contains("pr create")),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_web_pr_naming_a_listed_session_with_the_not_found_marker_is_refused_at_pr_create() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  write_live_sessions(Path::new(&env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);
  let clone = push_repo_changing(&sandbox, &env, WEB_PATH, "change\n");
  let evidence = sandbox.dir("evidence");
  let names = write_round_pair(&evidence);
  let view = format!("\nView (not-found): /?session={LIVE_SESSION}\n");
  let body = body_file(&sandbox, "body.md", &body_naming(&names, &view));

  let run = pr_create_with_evidence(&env, &clone, &body, &evidence);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("View (not-found)"),
    "the refusal names the marker: {}",
    run.describe()
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "nothing may be sent: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_web_pr_with_an_events_view_of_a_listed_session_is_sent_at_pr_create() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  write_live_sessions(Path::new(&env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);
  let clone = push_repo_changing(&sandbox, &env, WEB_PATH, "change\n");
  let evidence = sandbox.dir("evidence");
  let names = write_round_pair(&evidence);
  let body = body_file(
    &sandbox,
    "body.md",
    &body_naming(&names, &format!("\nView: /sessions/{LIVE_SESSION}/events?tab=status\n")),
  );

  let run = pr_create_with_evidence(&env, &clone, &body, &evidence);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    gh_log_lines(&gh_log).iter().any(|line| line.contains("pr create")),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_web_pr_with_an_events_view_of_an_unlisted_session_is_refused_at_pr_create() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  write_live_sessions(Path::new(&env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);
  let clone = push_repo_changing(&sandbox, &env, WEB_PATH, "change\n");
  let evidence = sandbox.dir("evidence");
  let names = write_round_pair(&evidence);
  let body = body_file(
    &sandbox,
    "body.md",
    &body_naming(&names, &format!("\nView: /sessions/{ABSENT_SESSION}/events\n")),
  );

  let run = pr_create_with_evidence(&env, &clone, &body, &evidence);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(ABSENT_SESSION), "the refusal names the session: {}", run.describe());
  assert!(
    run.stderr.contains(RECORD_READ_AT),
    "the refusal names the record's read time: {}",
    run.describe()
  );
  assert!(gh_log_lines(&gh_log).is_empty(), "nothing may be sent: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_web_pr_with_a_marked_events_view_of_an_unlisted_session_is_sent_at_pr_create() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  write_live_sessions(Path::new(&env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);
  let clone = push_repo_changing(&sandbox, &env, WEB_PATH, "change\n");
  let evidence = sandbox.dir("evidence");
  let names = write_round_pair(&evidence);
  let body = body_file(
    &sandbox,
    "body.md",
    &body_naming(&names, &format!("\nView (not-found): /sessions/{ABSENT_SESSION}/events\n")),
  );

  let run = pr_create_with_evidence(&env, &clone, &body, &evidence);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    gh_log_lines(&gh_log).iter().any(|line| line.contains("pr create")),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_web_pr_with_a_second_session_in_an_events_view_is_refused_at_pr_create() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  write_live_sessions(Path::new(&env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);
  let clone = push_repo_changing(&sandbox, &env, WEB_PATH, "change\n");
  let evidence = sandbox.dir("evidence");
  let names = write_round_pair(&evidence);
  let body = body_file(
    &sandbox,
    "body.md",
    &body_naming(
      &names,
      &format!("\nView: /sessions/{LIVE_SESSION}/events?session={ABSENT_SESSION}\n"),
    ),
  );

  let run = pr_create_with_evidence(&env, &clone, &body, &evidence);

  assert_eq!(run.code, 1, "the leak check refuses the second id first: {}", run.describe());
  assert!(gh_log_lines(&gh_log).is_empty(), "nothing may be sent: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_that_alters_no_web_page_is_sent_whatever_sessions_its_views_name() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  write_live_sessions(Path::new(&env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);
  let clone = push_repo_changing(&sandbox, &env, PLAIN_PATH, "change\n");
  let body =
    body_file(&sandbox, "body.md", &format!("## Evidence\nView: /?session={ABSENT_SESSION}\n"));

  let run = pr_create(&env, &clone, &body);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    gh_log_lines(&gh_log).iter().any(|line| line.contains("pr create")),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_web_pr_whose_views_name_no_session_is_sent_without_a_launch_record() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  std::fs::remove_file(Path::new(&env["IMPROVE_LAUNCH_DIR"]).join("live-sessions.tsv")).unwrap();
  let clone = push_repo_changing(&sandbox, &env, WEB_PATH, "change\n");
  let evidence = sandbox.dir("evidence");
  let names = write_round_pair(&evidence);
  let body = body_file(&sandbox, "body.md", &body_naming(&names, "\nView: /plans\n"));

  let run = pr_create_with_evidence(&env, &clone, &body, &evidence);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    gh_log_lines(&gh_log).iter().any(|line| line.contains("pr create")),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_web_pr_naming_a_session_the_launch_record_lists_merges_at_pr_merge() {
  let names = shot_names(2);
  let body = body_naming(&names, &format!("\nView: /?session={LIVE_SESSION}\n"));
  let world = MergeWorld::new("web/static/ui.js\n", &body);
  world.write_screenshots(2);
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);
  let record = world.review_record(&names);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls().len(), 1, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_web_pr_naming_a_session_the_launch_record_lacks_is_refused_at_pr_merge() {
  let world = MergeWorld::new("web/static/ui.js\n", &format!("View: /?session={ABSENT_SESSION}\n"));
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);

  let run = world.merge(&["--evidence-dir", world.evidence.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(ABSENT_SESSION), "the refusal names the session: {}", run.describe());
  assert!(
    run.stderr.contains(RECORD_READ_AT),
    "the refusal names the record's read time: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_web_pr_naming_an_encoded_unlisted_session_is_refused_at_pr_merge() {
  let world =
    MergeWorld::new("web/static/ui.js\n", &format!("View: /?%73ession={ABSENT_SESSION}\n"));
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);

  let run = world.merge(&["--evidence-dir", world.evidence.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(ABSENT_SESSION), "the refusal names the session: {}", run.describe());
  assert!(
    run.stderr.contains(RECORD_READ_AT),
    "the refusal names the record time: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_web_pr_naming_an_unlisted_session_with_the_not_found_marker_merges_at_pr_merge() {
  let names = shot_names(2);
  let body = body_naming(&names, &format!("\nView (not-found): /?session={ABSENT_SESSION}\n"));
  let world = MergeWorld::new("web/static/ui.js\n", &body);
  world.write_screenshots(2);
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);
  let record = world.review_record(&names);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls().len(), 1, "{}", run.describe());
  let message = std::fs::read_to_string(&world.merge_body).expect("the squash message was written");
  let marked = format!("View (not-found): /?session={ABSENT_SESSION}");
  assert!(
    message.lines().any(|line| line == marked),
    "the squash message carries the marked line: {message}"
  );
}

#[test]
#[ignore = "integration"]
fn a_web_pr_naming_a_listed_session_with_the_not_found_marker_is_refused_at_pr_merge() {
  let world =
    MergeWorld::new("web/static/ui.js\n", &format!("View (not-found): /?session={LIVE_SESSION}\n"));
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);

  let run = world.merge(&["--evidence-dir", world.evidence.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("View (not-found)"),
    "the refusal names the marker: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_web_pr_with_an_events_view_of_a_listed_session_merges_at_pr_merge() {
  let names = shot_names(2);
  let body = body_naming(&names, &format!("\nView: /sessions/{LIVE_SESSION}/events?tab=status\n"));
  let world = MergeWorld::new("web/static/ui.js\n", &body);
  world.write_screenshots(2);
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);
  let record = world.review_record(&names);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls().len(), 1, "{}", run.describe());
  let message = std::fs::read_to_string(&world.merge_body).expect("the squash message was written");
  let view = format!("View: /sessions/{LIVE_SESSION}/events?tab=status");
  assert!(
    message.lines().any(|line| line == view),
    "the squash message carries the events View line: {message}"
  );
}

#[test]
#[ignore = "integration"]
fn a_web_pr_with_an_events_view_of_an_unlisted_session_is_refused_at_pr_merge() {
  let world =
    MergeWorld::new("web/static/ui.js\n", &format!("View: /sessions/{ABSENT_SESSION}/events\n"));
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);

  let run = world.merge(&["--evidence-dir", world.evidence.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(ABSENT_SESSION), "the refusal names the session: {}", run.describe());
  assert!(
    run.stderr.contains(RECORD_READ_AT),
    "the refusal names the record's read time: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_web_pr_with_a_marked_events_view_of_an_unlisted_session_merges_at_pr_merge() {
  let names = shot_names(2);
  let body =
    body_naming(&names, &format!("\nView (not-found): /sessions/{ABSENT_SESSION}/events\n"));
  let world = MergeWorld::new("web/static/ui.js\n", &body);
  world.write_screenshots(2);
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);
  let record = world.review_record(&names);

  let run = world.merge(&[
    "--evidence-dir",
    world.evidence.to_str().unwrap(),
    "--review-record",
    record.to_str().unwrap(),
    "5046",
  ]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls().len(), 1, "{}", run.describe());
  let message = std::fs::read_to_string(&world.merge_body).expect("the squash message was written");
  let marked = format!("View (not-found): /sessions/{ABSENT_SESSION}/events");
  assert!(
    message.lines().any(|line| line == marked),
    "the squash message carries the marked events line: {message}"
  );
}

#[test]
#[ignore = "integration"]
fn a_web_pr_with_a_second_session_in_an_events_view_is_refused_at_pr_merge() {
  let world = MergeWorld::new(
    "web/static/ui.js\n",
    &format!("View: /sessions/{LIVE_SESSION}/events?session={ABSENT_SESSION}\n"),
  );
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);

  let run = world.merge(&["--evidence-dir", world.evidence.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("names 2 sessions"),
    "the refusal names both sessions: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_web_pr_naming_a_session_with_no_launch_record_stops_at_pr_merge() {
  let world = MergeWorld::new("web/static/ui.js\n", &format!("View: /?session={LIVE_SESSION}\n"));
  std::fs::remove_file(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]).join("live-sessions.tsv"))
    .unwrap();

  let run = world.merge(&["--evidence-dir", world.evidence.to_str().unwrap(), "5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("no live sessions record"), "the stop is named: {}", run.describe());
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_non_web_pr_naming_a_session_the_launch_record_lacks_merges_at_pr_merge() {
  let world = MergeWorld::new(
    "rust/crates/x/src/lib.rs\n",
    &format!("## Evidence\nView: /?session={ABSENT_SESSION}\n"),
  );
  write_live_sessions(Path::new(&world.env["IMPROVE_LAUNCH_DIR"]), &[LIVE_SESSION]);

  let run = world.merge(&["5046"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(world.merge_calls(), [world.expected_merge_call()], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_outside_a_round_refuses_a_session_its_evidence_copy_lacks() {
  let world =
    MergeWorld::outside_round("web/static/ui.js\n", &format!("View: /?session={ABSENT_SESSION}\n"));
  write_live_sessions(&world.evidence, &[LIVE_SESSION]);

  let run = world.merge_from_evidence(&["5046"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(ABSENT_SESSION), "the refusal names the session: {}", run.describe());
  assert!(
    run.stderr.contains(RECORD_READ_AT),
    "the refusal names the record's read time: {}",
    run.describe()
  );
  assert!(world.merge_calls().is_empty(), "nothing may merge: {}", run.describe());
}

// -- the kit's gh calls name their repository --

/// A pull request merged from a directory that is no clone: its draft read names the round's repository, so gh receives
/// the same first call as from the clone. The draft refusal ends both runs before any read of the clone's git state.
#[test]
#[ignore = "integration"]
fn a_pr_merge_from_a_directory_outside_any_clone_names_the_round_repository_in_its_first_gh_call() {
  let world =
    MergeWorld::outside_round("rust/crates/x/src/lib.rs\n", "## Evidence\nno screenshot needed.\n");
  std::fs::write(&world.pr_draft, "true\n").unwrap();
  // The scratch directory sits beside the sandbox, which is a clone; git may not look above its parent.
  let elsewhere = Sandbox::new();
  let outside_log = elsewhere.root().join("gh-calls-outside.log");
  let mut env = world.env.clone();
  env.insert("GH_CALL_LOG".to_string(), outside_log.display().to_string());
  env.insert(
    "GIT_CEILING_DIRECTORIES".to_string(),
    elsewhere.root().parent().expect("the scratch directory has a parent").display().to_string(),
  );
  let mut outside = harness::command("bash", &env);
  outside
    .arg(github_post())
    .args(["pr-merge", "--claims-dir"])
    .arg(world.claims_dir())
    .args(["--evidence-dir"])
    .arg(&world.evidence)
    .arg("5046");
  let outside_run = run_in(&mut outside, elsewhere.root());
  let mut inside = harness::command("bash", &world.env);
  inside
    .arg(github_post())
    .args(["pr-merge", "--claims-dir"])
    .arg(world.claims_dir())
    .args(["--evidence-dir"])
    .arg(&world.evidence)
    .arg("5046");
  let inside_run = run_in(&mut inside, world.sandbox.root());

  assert_eq!(outside_run.code, 2, "{}", outside_run.describe());
  assert_eq!(inside_run.code, 2, "{}", inside_run.describe());
  let expected = "api --hostname github.com repos/chnlich/charlie-bot/pulls/5046 --jq .draft";
  assert_eq!(gh_log_lines(&outside_log), [expected], "{}", outside_run.describe());
  assert_eq!(gh_log_lines(&world.gh_log), [expected], "{}", inside_run.describe());
}

/// The gh calls of one shell script that name no repository, each as its logical line (a backslash joins the next line,
/// and a comment line is dropped). A call names its repository when its text carries `--repo` or `-R`, or an endpoint
/// path `repos/...`. A `{owner}` or `{repo}` placeholder is left for gh to fill from the working directory, so it names
/// none. The text of a call also takes the array definitions it expands (`"${args[@]}"`), so a call built from an array
/// passes when the script adds the flag to that array.
fn gh_calls_naming_no_repository(script: &str) -> Vec<String> {
  gh_calls(script).into_iter().filter(|call| !call.names_repository).map(|call| call.line).collect()
}

/// A gh call of a shell script: its logical line, and whether its text names the repository.
struct GhCall {
  line: String,
  names_repository: bool,
}

fn gh_calls(script: &str) -> Vec<GhCall> {
  let lines = shell_logical_lines(script);
  let call =
    Regex::new(r#"(?:^|[\s;|&(`$"'])gh\s+(?:(?:pr|run|api|repo|issue|release|workflow)\b|"\$\{)"#)
      .unwrap();
  let array = Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\[@\]\}").unwrap();
  let short_flag = Regex::new(r"(?:^|\s)-R(?:\s|$)").unwrap();
  let mut calls = Vec::new();
  for line in &lines {
    let Some(found) = call.find(line) else { continue };
    let mut text = line[found.start()..].to_string();
    let mut pending = array_names(&array, &text);
    let mut expanded = BTreeSet::new();
    while let Some(name) = pending.pop() {
      if !expanded.insert(name.clone()) {
        continue;
      }
      let definition = Regex::new(&format!(r"\b{name}\+?=\(")).unwrap();
      let matching_lines = lines.iter().filter(|other| definition.is_match(other));
      for other in matching_lines {
        text.push(' ');
        text.push_str(other);
        pending.extend(array_names(&array, other));
      }
    }
    let placeholder = text.contains("{owner}") || text.contains("{repo}");
    let named = text.contains("--repo") || short_flag.is_match(&text) || text.contains("repos/");
    calls.push(GhCall { line: line.trim().to_string(), names_repository: named && !placeholder });
  }
  calls
}

/// The logical lines of a shell script: comment lines are dropped, and a line that ends in a backslash joins the next.
fn shell_logical_lines(script: &str) -> Vec<String> {
  let mut lines = Vec::new();
  let mut pending = String::new();
  for raw in script.lines() {
    if raw.trim_start().starts_with('#') {
      continue;
    }
    match raw.trim_end().strip_suffix('\\') {
      Some(head) => {
        pending.push_str(head);
        pending.push(' ');
      }
      None => {
        pending.push_str(raw);
        lines.push(std::mem::take(&mut pending));
      }
    }
  }
  if !pending.is_empty() {
    lines.push(pending);
  }
  lines
}

fn array_names(array: &Regex, text: &str) -> Vec<String> {
  array.captures_iter(text).map(|capture| capture[1].to_string()).collect()
}

/// Every gh call in a kit script names its repository. The detector's own cases come first, so a detector that finds
/// nothing fails the test too.
#[test]
fn every_gh_call_in_the_improve_kit_names_its_repository() {
  assert_eq!(
    gh_calls_naming_no_repository("gh pr view \"$n\" --json title\n"),
    ["gh pr view \"$n\" --json title"]
  );
  assert_eq!(
    gh_calls_naming_no_repository("gh api -X PUT \"repos/{owner}/{repo}/pulls/1/update-branch\"\n")
      .len(),
    1
  );
  assert!(gh_calls_naming_no_repository("# gh pr view 5 --json title\n").is_empty());
  assert!(
    gh_calls_naming_no_repository(
      "view_args=(pr view)\nview_args+=(--repo \"$r\")\nx=$(gh \"${view_args[@]}\" --json url)\n"
    )
    .is_empty()
  );
  assert!(
    gh_calls_naming_no_repository("x=$(gh pr list \\\n  --repo \"$r\" --json number)\n").is_empty()
  );

  let kit = harness::repo_root().join("dev/improve");
  let mut seen = 0;
  let mut unnamed = Vec::new();
  for entry in std::fs::read_dir(&kit).expect("the improve kit directory") {
    let path = entry.expect("a kit entry").path();
    if path.extension().is_some_and(|ext| ext == "sh") {
      let script = std::fs::read_to_string(&path).expect("a kit script");
      for call in gh_calls(&script) {
        seen += 1;
        if !call.names_repository {
          unnamed.push(format!("{}: {}", path.display(), call.line));
        }
      }
    }
  }
  assert!(seen > 0, "the detector found no gh call in the kit, so the check proves nothing");
  assert!(unnamed.is_empty(), "gh calls that name no repository:\n{}", unnamed.join("\n"));
}
