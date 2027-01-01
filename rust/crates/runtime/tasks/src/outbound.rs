//! Check public GitHub pushes and classified gh writes with the embedded landing scanner.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use charliebot_core::git::{GIT_PROGRAM, REMOTE_NAME, object_exists_args};

use crate::git::{self, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC};
use crate::land;
use crate::leak_scan::{self, Stage};
use crate::push_guard::{self, PushLine, is_zero_oid};

/// The `owner/repo` a github.com remote URL names, or `None` for another host or a URL of another shape. The push
/// guard resolves its GitHub target through it, so a non-GitHub remote never reaches the check.
pub fn github_owner_repo(url: &str) -> Option<String> {
  if !git::remote_url_is_github(url) {
    return None;
  }
  let repo = git::repo_from_remote_url(url)?;
  owner_repo_parts(&repo).map(|(owner, name)| format!("{owner}/{name}"))
}

/// Whether a remote URL and a push destination's `owner/repo` name one GitHub repository, so the remote's
/// tracking refs say what the destination already holds. GitHub owner and repository names compare without
/// case, as `same_repo` in the gh wrapper and `withheld` in `direct_landing` treat them.
fn same_github_repo(url: &str, owner_repo: &str) -> bool {
  github_owner_repo(url).is_some_and(|repo| repo.eq_ignore_ascii_case(owner_repo))
}

fn owner_repo_parts(owner_repo: &str) -> Option<(&str, &str)> {
  let (owner, repo) = owner_repo.split_once('/')?;
  let name_ok = |name: &str| {
    !name.is_empty()
      && name != "."
      && name != ".."
      && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
  };
  (name_ok(owner) && name_ok(repo)).then_some((owner, repo))
}

pub fn hook_scans_outbound(hook: &Path) -> bool {
  std::fs::read(hook)
    .is_ok_and(|bytes| bytes == include_bytes!("../../../../../dev/git-hooks/pre-push"))
}

/// How GitHub reports a repository's visibility. Anything but `private` or `internal` — `public`, an unknown word
/// and an unreadable answer — counts as public, so the check errs toward scanning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Visibility {
  Public,
  Private,
}

// Serialize reads across wrapper processes without storing visibility or creating a lock file.
async fn repo_visibility(home: &Path, owner_repo: &str) -> Visibility {
  if owner_repo_parts(owner_repo).is_none() {
    return Visibility::Public;
  }
  let read = async {
    let lock = std::fs::File::open(home).ok()?;
    loop {
      match lock.try_lock() {
        Ok(()) => break,
        Err(std::fs::TryLockError::WouldBlock) => {
          tokio::time::sleep(Duration::from_millis(10)).await
        }
        Err(_) => return None,
      }
    }
    fetch_visibility(owner_repo).await
  };
  match tokio::time::timeout(Duration::from_millis(1400), read).await {
    Ok(Some(word)) => visibility_of(&word),
    _ => Visibility::Public,
  }
}

fn visibility_of(word: &str) -> Visibility {
  match word {
    "private" | "internal" => Visibility::Private,
    _ => Visibility::Public,
  }
}

/// `gh api repos/<owner>/<repo> --jq .visibility` through the host's own `gh` — never the agent wrapper, so the
/// read spends the host login and sends nothing else. `None` on any failure: an unreadable visibility counts as
/// public.
async fn fetch_visibility(owner_repo: &str) -> Option<String> {
  let output = crate::github_api::run_host_gh(
    Path::new("/"),
    &[
      "api".to_string(),
      "--hostname".to_string(),
      charliebot_core::github_rest::WEB_HOST.to_string(),
      format!("repos/{owner_repo}"),
      "--jq".to_string(),
      ".visibility".to_string(),
    ],
  )
  .await
  .ok()?;
  if !output.success {
    return None;
  }
  let word = String::from_utf8_lossy(&output.stdout).trim().to_string();
  (!word.is_empty()).then_some(word)
}

/// The pattern file the scanner reads: `EXTRA_PATTERNS_FILE` when set, else `skills_leak_patterns.local.txt` of the
/// profile home — the resolution `dev/leak-patterns.sh` makes.
fn pattern_file(home: &Path) -> PathBuf {
  match std::env::var("EXTRA_PATTERNS_FILE") {
    Ok(extra) if !extra.is_empty() => PathBuf::from(extra),
    _ => home.join("skills_leak_patterns.local.txt"),
  }
}

/// Whether the pattern file gives the scanner a pattern to match: it exists, reads, and holds a line outside
/// comments and blanks — the same test the scanner's `--require` makes.
fn names_have_patterns(home: &Path) -> bool {
  let Ok(text) = std::fs::read_to_string(pattern_file(home)) else {
    return false;
  };
  text.lines().any(|line| {
    let line = line.trim();
    !line.is_empty() && !line.starts_with('#')
  })
}

/// The one-line notice a missing or unusable pattern file earns: the credential check ran, the names did not.
fn names_not_checked() -> String {
  "outbound check: no usable local pattern file, so private names were not checked".to_string()
}

/// The warning a host-pattern hit earns: the place and the matched text the scanner printed, and the repair the
/// agent is asked for. The write goes on; the warning never changes the exit code.
fn pattern_warning(report: &str) -> String {
  let report = report.trim();
  let (field, matched) = match report.split_once(":\n") {
    Some((head, rest)) => {
      let field = head
        .trim_start_matches("Leak hit in ")
        .trim_end_matches(" (host patterns)")
        .trim()
        .to_string();
      (field, rest.trim().to_string())
    }
    None => (String::new(), report.to_string()),
  };
  if field.is_empty() {
    format!(
      "outbound check: a private name was found: {matched}. Replace it with a made-up sample, and keep the name \
       out of the commit, pull request and comment text that repairs it."
    )
  } else {
    format!(
      "outbound check: {field} holds a private name: {matched}. Replace it with a made-up sample, and keep the \
       name out of the commit, pull request and comment text that repairs it."
    )
  }
}

/// The scanner stages every check shares: the credential stage refuses a hit, the host-pattern stage warns. The
/// lists are `field<TAB>path` files the scanner reads itself.
async fn run_checks(stage: &Stage, cred_list: &Path, pattern_list: &Path) -> anyhow::Result<()> {
  let has_patterns = names_have_patterns(stage.home());
  if !has_patterns {
    eprintln!("{}", names_not_checked());
  }
  let values_path = stage.collect_credentials().await?;
  let values = values_path.display().to_string();
  let cred_list = cred_list.display().to_string();
  let (code, stdout, stderr) =
    leak_scan::run(stage, &["--credential-check-list", &values, &cred_list]).await?;
  match code {
    0 => {}
    leak_scan::CREDENTIAL_HIT_EXIT => {
      anyhow::bail!("outbound check refused the write: {}", String::from_utf8_lossy(&stdout).trim())
    }
    _ => anyhow::bail!("the credential check could not run (exit {code}): {stderr}"),
  }

  if !has_patterns {
    return Ok(());
  }
  let pattern_list = pattern_list.display().to_string();
  let Ok((code, stdout, _)) =
    leak_scan::run(stage, &["--host-patterns-only", "--check-list", &pattern_list]).await
  else {
    eprintln!("{}", names_not_checked());
    return Ok(());
  };
  match code {
    0 => {}
    1 => eprintln!("{}", pattern_warning(&String::from_utf8_lossy(&stdout))),
    _ => eprintln!("{}", names_not_checked()),
  }
  Ok(())
}

/// Check the `field<TAB>path` texts of one `gh` write bound for `owner_repo`. A private repository and an empty
/// list pass unchecked; a credential hit is the error the caller prints before refusing the write.
pub async fn check_texts(home: &Path, owner_repo: &str, list: &Path) -> anyhow::Result<()> {
  let entries = std::fs::read_to_string(list).map_err(|error| {
    anyhow::anyhow!("cannot read the outbound check list {}: {error}", list.display())
  })?;
  if !entries.lines().any(|line| !line.trim().is_empty()) {
    return Ok(());
  }
  if repo_visibility(home, owner_repo).await == Visibility::Private {
    return Ok(());
  }
  let stage = Stage::create(home)?;
  run_checks(&stage, list, list).await
}

/// Check the commits the pre-push `input` publishes to `owner_repo` on `repo`. A push that publishes nothing, and
/// a push to a private repository, pass unchecked; a credential hit is the error the caller prints before
/// refusing the push.
pub async fn check_push(
  home: &Path,
  repo: &Path,
  input: &[u8],
  owner_repo: &str,
) -> anyhow::Result<()> {
  let lines = push_guard::push_lines(input)?;
  let publish: Vec<&PushLine<'_>> =
    lines.iter().filter(|line| !is_zero_oid(line.local_sha)).collect();
  if publish.is_empty() || repo_visibility(home, owner_repo).await == Visibility::Private {
    return Ok(());
  }
  let stage = Stage::create(home)?;
  let (cred, all) = collect_push_texts(repo, &publish, &stage, owner_repo).await?;
  let cred_list = stage.dir().join("cred.list");
  let all_list = stage.dir().join("all.list");
  std::fs::write(&cred_list, cred)
    .map_err(|error| anyhow::anyhow!("cannot write the credential check list: {error}"))?;
  std::fs::write(&all_list, all)
    .map_err(|error| anyhow::anyhow!("cannot write the pattern check list: {error}"))?;
  run_checks(&stage, &cred_list, &all_list).await
}

/// The `field<TAB>path` lists of the texts a push publishes, as `(credential, host-pattern)` contents for the
/// caller to write into the stage. Mirrors `dev/push-text-lists.sh` and `dev/git-hooks/pre-push`: the commits are
/// those reachable from each pushed ref and from no remote ref, and each contributes its message, its diff or its
/// added lines, its identity and its decompressed `*.gz` blobs. The doc stage the charlie-bot hook adds is not
/// part of the shared check.
async fn collect_push_texts(
  repo: &Path,
  lines: &[&PushLine<'_>],
  stage: &Stage,
  owner_repo: &str,
) -> anyhow::Result<(String, String)> {
  let mut cred = String::new();
  let mut all = String::new();
  let mut seen = HashSet::new();
  let mut index = 0;
  for (serial, line) in lines.iter().enumerate() {
    let refs = stage.dir().join(format!("refs-{serial}"));
    std::fs::write(&refs, format!("{}\n{}\n", line.local_ref, line.remote_ref)).map_err(
      |error| anyhow::anyhow!("cannot write the pushed ref names {}: {error}", refs.display()),
    )?;
    push_entry(&mut cred, &mut all, &format!("ref name\t{}\n", refs.display()));
    let kind = git_bytes(repo, &["cat-file", "-t", line.local_sha]).await?;
    if kind != b"commit\n" {
      let body = git_bytes(repo, &["cat-file", "-p", line.local_sha]).await?;
      let file = stage_file(stage.dir(), &format!("object-{serial}"), &body)?;
      push_entry(&mut cred, &mut all, &format!("pushed object\t{}\n", file.display()));
    }
    for sha in pushed_shas(repo, line, owner_repo).await? {
      if !seen.insert(sha.clone()) {
        continue;
      }
      collect_commit_texts(repo, &sha, stage.dir(), index, &mut cred, &mut all).await?;
      index += 1;
    }
  }
  Ok((cred, all))
}

/// Append one `field<TAB>path` line to both lists.
fn push_entry(cred: &mut String, all: &mut String, entry: &str) {
  cred.push_str(entry);
  all.push_str(entry);
}

/// Exclude history already published at the destination.
async fn pushed_shas(
  repo: &Path,
  line: &PushLine<'_>,
  owner_repo: &str,
) -> anyhow::Result<Vec<String>> {
  let remote_known = !is_zero_oid(line.remote_sha) && {
    let spec = format!("{}^{{commit}}", line.remote_sha);
    git::git_stdout(
      repo,
      &object_exists_args(&spec),
      SUBPROCESS_GIT_READ_TIMEOUT_ASYNC,
      "git cat-file",
    )
    .await
    .0
  };
  let mut args = vec!["rev-list", line.local_sha, "--not"];
  if remote_known {
    args.push(line.remote_sha);
  }
  // A tracking ref for a different destination says nothing about this push. The destination's own refs count
  // on an update too: a branch that merged or rebased onto the base publishes none of its commits again.
  let (ok, url, _) = git::git_stdout(
    repo,
    &["remote", "get-url", REMOTE_NAME],
    SUBPROCESS_GIT_READ_TIMEOUT_ASYNC,
    "git remote",
  )
  .await;
  if ok && same_github_repo(url.trim(), owner_repo) {
    args.push("--remotes=origin");
  }
  let (ok, out, err) =
    git::git_stdout(repo, &args, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC, "git rev-list").await;
  if !ok {
    anyhow::bail!("cannot list the commits for the outbound check: {err}");
  }
  Ok(out.lines().map(str::to_string).collect())
}

/// One commit's outbound texts into the stage and its `field<TAB>path` lines into the two lists — the port of
/// `collect_commit_texts` in `dev/push-text-lists.sh` without the doc stage the shared check does not run. A git
/// read or a gzip failure is an error, so a push never skips a text unchecked.
async fn collect_commit_texts(
  repo: &Path,
  sha: &str,
  dir: &Path,
  tag: usize,
  cred: &mut String,
  all: &mut String,
) -> anyhow::Result<()> {
  let message = git_bytes(repo, &["show", "-s", "--format=%B", sha]).await?;
  let message_file = stage_file(dir, &format!("message-{tag}"), &message)?;
  push_entry(cred, all, &format!("commit {sha} message\t{}\n", message_file.display()));

  let diff = git_bytes(
    repo,
    &[
      "show",
      "--format=",
      "--patch",
      "--diff-merges=first-parent",
      "--no-textconv",
      "--text",
      "--no-color",
      "--no-ext-diff",
      sha,
    ],
  )
  .await?;
  let diff_file = stage_file(dir, &format!("diff-{tag}"), &diff)?;
  cred.push_str(&format!("commit {sha} diff\t{}\n", diff_file.display()));
  // The pattern stage reads only what the commit adds: a removed line adds no bytes to the remote.
  let added = land::added_text(&String::from_utf8_lossy(&diff));
  let added_file = stage_file(dir, &format!("added-{tag}"), added.as_bytes())?;
  all.push_str(&format!("commit {sha} diff\t{}\n", added_file.display()));

  let identity = git_bytes(repo, &["show", "-s", "--format=%an <%ae>%n%cn <%ce>", sha]).await?;
  let identity_file = stage_file(dir, &format!("identity-{tag}"), &identity)?;
  push_entry(cred, all, &format!("commit {sha} identity\t{}\n", identity_file.display()));

  let touched = git_bytes(
    repo,
    &["diff-tree", "--root", "--no-commit-id", "--name-only", "-r", "--diff-filter=ACMR", sha],
  )
  .await?;
  let mut index = 0;
  for path in String::from_utf8_lossy(&touched).lines().filter(|line| !line.is_empty()) {
    if !path.ends_with(".gz") {
      continue;
    }
    index += 1;
    let spec = format!("{sha}:{path}");
    let (ok, blob, _) =
      git::git_bytes(repo, &["show", spec.as_str()], SUBPROCESS_GIT_READ_TIMEOUT_ASYNC, "git show")
        .await;
    if !ok {
      anyhow::bail!("cannot read a compressed blob of commit {sha}");
    }
    let plain = land::gunzip(&format!("blob {index} of commit {sha}"), &blob)?;
    let blob_file = stage_file(dir, &format!("blob-{tag}-{index}"), &plain)?;
    push_entry(cred, all, &format!("commit {sha} blob {index}\t{}\n", blob_file.display()));
  }
  Ok(())
}

/// The stdout bytes of one local git read, or the error that names the read. These reads never wait on a remote.
async fn git_bytes(repo: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
  let (ok, out, err) =
    git::git_bytes(repo, args, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC, GIT_PROGRAM).await;
  if ok {
    Ok(out)
  } else {
    anyhow::bail!("git {} failed for the outbound check: {err}", args.join(" "))
  }
}

/// Write `bytes` as `dir/name` and return its path.
fn stage_file(dir: &Path, name: &str, bytes: &[u8]) -> anyhow::Result<PathBuf> {
  let path = dir.join(name);
  std::fs::write(&path, bytes).map_err(|error| {
    anyhow::anyhow!("cannot write the outbound check text {}: {error}", path.display())
  })?;
  Ok(path)
}

#[cfg(test)]
mod tests;
