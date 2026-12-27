//! Git checks that a landing makes on a task branch and on its origin: whether each commit a branch adds has reached
//! the base, and which repository origin names. `git.rs` re-exports them, so callers reach them through `git`.

use std::collections::HashMap;
use std::path::Path;

use charliebot_core::git::{
  REMOTE_NAME, merge_base_args, output_within, remote_url_key, strip_remote_ref,
};
use charliebot_core::github_rest::WEB_HOST;

use super::{
  SUBPROCESS_GIT_READ_TIMEOUT_ASYNC, git_fetch, git_proc_bytes, git_stdout, repo_from_remote_url,
  trimmed,
};

/// Whether *branch*'s commits past *creation* have reached *target*, each commit by ancestry or by a
/// patch-equivalent commit. Returns the commit of *target* that holds the branch's tip: the tip itself
/// when it is an ancestor, else the patch-equivalent commit that a rebase or cherry-pick made, or the
/// one commit that a squash merge wrote for the branch's whole change.
///
/// A rebased landing gives its commits new shas, so the ancestry check alone would refuse it. A commit
/// with neither an ancestor nor a patch-equivalent commit fails the verification and the reason names it.
/// The upstream search reads the commits of `merge-base(creation, target)..target` only, so a base that
/// moved far past the creation point costs the commits added since the two histories last met.
pub async fn git_verify_branch_landed(
  repo_path: &Path,
  target: &str,
  branch: &str,
  tip: &str,
  creation: &str,
) -> Result<String, String> {
  if let Some(remote_branch) = strip_remote_ref(target) {
    // Judge the published tip, not a possibly stale remote-tracking ref.
    let (fetched, fetch_detail) = git_fetch(repo_path, REMOTE_NAME, remote_branch).await;
    if !fetched {
      return Err(format!("could not fetch {target} in {}: {fetch_detail}", repo_path.display()));
    }
  }
  let range = format!("{creation}..{tip}");
  let not_target = format!("^{target}");
  let missing =
    git_stdout_lines(repo_path, &["rev-list", "--reverse", &range, &not_target], branch).await?;
  if missing.is_empty() {
    return Ok(tip.to_string());
  }
  let base = match git_proc_bytes(
    repo_path,
    &merge_base_args(creation, target),
    SUBPROCESS_GIT_READ_TIMEOUT_ASYNC,
  )
  .await
  {
    Ok(proc) if proc.returncode == 0 => trimmed(&proc.stdout),
    Ok(proc) => {
      return Err(format!(
        "no merge base of {creation} and {target} in {}: {}",
        repo_path.display(),
        trimmed(&proc.stderr)
      ));
    }
    Err(error) => {
      return Err(format!("git merge-base {creation} {target} failed: {}", error.text()));
    }
  };
  let branch_patches = patch_ids_of_log(repo_path, &[&range, &not_target], branch).await?;
  let base_range = format!("{base}..{target}");
  let base_patches = patch_ids_of_log(repo_path, &[&base_range], target).await?;
  let mut base_commit_of: HashMap<String, String> = HashMap::new();
  for (patch, commit) in &base_patches {
    base_commit_of.entry(patch.clone()).or_insert_with(|| commit.clone());
  }
  // `missing` is oldest first and non-empty, so it ends with the tip: an ancestor of `target` has all
  // its ancestors reachable from `target` too, so a tip that `target` holds leaves `missing` empty.
  let mut tip_base = String::new();
  let mut unmatched = None;
  for commit in &missing {
    let matched = branch_patches
      .iter()
      .find(|(_, own)| own == commit)
      .and_then(|(patch, _)| base_commit_of.get(patch));
    match matched {
      Some(base_commit) => tip_base = base_commit.clone(),
      None => {
        unmatched = Some(commit);
        break;
      }
    }
  }
  let Some(commit) = unmatched else {
    return Ok(tip_base);
  };
  // A squash merge writes the branch's commits as one commit, whose patch no single commit of the branch has.
  if let Some(squashed) = squash_commit_of(repo_path, creation, tip, &base_patches).await? {
    return Ok(squashed);
  }
  Err(format!(
    "commit {commit} of work branch {branch} has no ancestor or patch-equivalent commit on {target} in {}",
    repo_path.display()
  ))
}

/// The stable patch-id of the change that `head` makes since its merge base with `base`, so a rebased or re-messaged
/// head keeps it. `None` when the change has no patch. `--full-index` puts a binary file's blob ids into the id, and
/// `--no-renames` a renamed file's paths, so two different changes of those kinds do not share one.
pub(crate) async fn change_patch_id(
  repo_path: &Path,
  base: &str,
  head: &str,
) -> Result<Option<String>, String> {
  let range = format!("{base}...{head}");
  let args = ["diff", "--no-color", "--no-ext-diff", "--no-renames", "--full-index", &range];
  let diff = match git_proc_bytes(repo_path, &args, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC).await {
    Ok(proc) if proc.returncode == 0 => proc.stdout,
    Ok(proc) => {
      return Err(format!(
        "git diff {range} failed in {}: {}",
        repo_path.display(),
        trimmed(&proc.stderr)
      ));
    }
    Err(error) => return Err(format!("git diff {range} failed: {}", error.text())),
  };
  let id = patch_id_output(repo_path, diff, &range).await?;
  Ok(id.split_whitespace().next().map(str::to_string))
}

/// The `(patch-id, commit)` pairs of the non-merge commits in the log of *revs*, computed with zero
/// context so changes to neighboring lines do not change the patch identity.
async fn patch_ids_of_log(
  repo_path: &Path,
  revs: &[&str],
  label: &str,
) -> Result<Vec<(String, String)>, String> {
  let mut args = vec!["log", "-p", "-U0", "--no-merges", "--no-color", "--no-ext-diff"];
  args.extend_from_slice(revs);
  let log = match git_proc_bytes(repo_path, &args, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC).await {
    Ok(proc) if proc.returncode == 0 => proc.stdout,
    Ok(proc) => {
      return Err(format!(
        "git log of {label} failed in {}: {}",
        repo_path.display(),
        trimmed(&proc.stderr)
      ));
    }
    Err(error) => return Err(format!("git log of {label} failed: {}", error.text())),
  };
  let patch_id = patch_id_output(repo_path, log, label).await?;
  Ok(
    patch_id
      .lines()
      .filter_map(|line| {
        let mut fields = line.split_whitespace();
        Some((fields.next()?.to_string(), fields.next()?.to_string()))
      })
      .collect(),
  )
}

/// The `git patch-id --stable` output of *input*, a log or a diff with its patches. `label` names the input in
/// errors.
async fn patch_id_output(repo_path: &Path, input: Vec<u8>, label: &str) -> Result<String, String> {
  let run = output_within(
    repo_path,
    &["patch-id", "--stable"],
    Some(input),
    &[],
    SUBPROCESS_GIT_READ_TIMEOUT_ASYNC,
  );
  match run.await {
    Ok(Some(output)) if output.status.success() => {
      Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
    Ok(Some(output)) => Err(format!(
      "git patch-id of {label} failed in {}: {}",
      repo_path.display(),
      String::from_utf8_lossy(&output.stderr).trim()
    )),
    Ok(None) => Err(format!("git patch-id of {label} timed out in {}", repo_path.display())),
    Err(error) => Err(format!("git patch-id of {label} failed to start: {error}")),
  }
}

/// The commit of *base_patches* whose patch is the whole change from *creation* to *tip*, the one commit a squash
/// merge of the branch writes. `None` when no such commit is on the base.
async fn squash_commit_of(
  repo_path: &Path,
  creation: &str,
  tip: &str,
  base_patches: &[(String, String)],
) -> Result<Option<String>, String> {
  let diff = match git_proc_bytes(
    repo_path,
    &["diff", "-U0", "--no-color", "--no-ext-diff", creation, tip],
    SUBPROCESS_GIT_READ_TIMEOUT_ASYNC,
  )
  .await
  {
    Ok(proc) if proc.returncode == 0 => proc.stdout,
    Ok(proc) => {
      return Err(format!(
        "git diff {creation} {tip} failed in {}: {}",
        repo_path.display(),
        trimmed(&proc.stderr)
      ));
    }
    Err(error) => return Err(format!("git diff {creation} {tip} failed: {}", error.text())),
  };
  let label = format!("the change from {creation} to {tip}");
  let whole = patch_id_output(repo_path, diff, &label).await?;
  let Some(patch) = whole.split_whitespace().next() else {
    return Ok(None);
  };
  Ok(base_patches.iter().find(|(id, _)| id == patch).map(|(_, commit)| commit.clone()))
}

/// The non-empty lines of a git command's stdout, or the failure as the reason.
async fn git_stdout_lines(
  repo_path: &Path,
  args: &[&str],
  label: &str,
) -> Result<Vec<String>, String> {
  match git_proc_bytes(repo_path, args, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC).await {
    Ok(proc) if proc.returncode == 0 => Ok(
      trimmed(&proc.stdout).lines().filter(|line| !line.is_empty()).map(str::to_string).collect(),
    ),
    Ok(proc) => Err(format!(
      "git {} failed for {label} in {}: {}",
      args[0],
      repo_path.display(),
      trimmed(&proc.stderr)
    )),
    Err(error) => Err(format!("git {} failed for {label}: {}", args[0], error.text())),
  }
}

/// Whether *url* names a GitHub origin: its host is `github.com`. Both forms git reads are parsed,
/// `scheme://[user@]host[:port]/path` and the scp form `[user@]host:path`.
pub fn remote_url_is_github(url: &str) -> bool {
  let url = url.trim();
  let authority = match url.split_once("://") {
    Some((_, rest)) => rest.split('/').next().unwrap_or_default(),
    None => url.split_once(':').map_or("", |(host, _)| host),
  };
  let host_and_port = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
  let host = host_and_port.split(':').next().unwrap_or_default();
  host.eq_ignore_ascii_case(WEB_HOST)
}

/// The `owner/repo` path and whether `origin` is on GitHub, read from the configured `remote.origin.url` rather than
/// `insteadOf`-rewritten `get-url`: a rewrite changes where git connects, while the configured URL names the host the
/// repository lives on.
pub(crate) async fn origin_repo_info(repo_path: &Path) -> anyhow::Result<(String, bool)> {
  let key = remote_url_key();
  let (ok, configured, err) = git_stdout(
    repo_path,
    &["config", "--get-all", key.as_str()],
    SUBPROCESS_GIT_READ_TIMEOUT_ASYNC,
    &format!("git config {key}"),
  )
  .await;
  if !ok {
    anyhow::bail!("git config {key} failed in {}: {err}", repo_path.display());
  }
  let url = configured
    .lines()
    .next()
    .ok_or_else(|| anyhow::anyhow!("origin of {} names no URL", repo_path.display()))?;
  let repo = repo_from_remote_url(url).ok_or_else(|| {
    anyhow::anyhow!("origin's URL {url} in {} names no owner/repo path", repo_path.display())
  })?;
  Ok((repo, remote_url_is_github(url)))
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::Path;
  use std::process::Output;

  use super::{git_verify_branch_landed, remote_url_is_github};
  use crate::git::run_git;

  fn git(repo: &Path, args: &[&str]) -> Output {
    run_git(repo, args)
  }

  #[test]
  fn an_origin_is_on_github_only_when_its_host_is_github_com() {
    for url in
      ["https://github.com/o/r.git", "git@github.com:o/r.git", "ssh://git@github.com:22/o/r"]
    {
      assert!(remote_url_is_github(url), "{url}");
    }
    for url in ["git@gitee.com:o/r.git", "https://github.example.com/o/r", "/srv/git/r.git"] {
      assert!(!remote_url_is_github(url), "{url}");
    }
  }

  /// Commits *file* with *body* on the checked-out branch of *repo* and returns the new commit's sha.
  fn commit_file(repo: &Path, file: &str, body: &str) -> String {
    fs::write(repo.join(file), body).expect("synthetic file is written");
    assert!(git(repo, &["add", "."]).status.success());
    assert!(git(repo, &["commit", "-q", "-m", file]).status.success());
    String::from_utf8(git(repo, &["rev-parse", "HEAD"]).stdout)
      .expect("git sha is UTF-8")
      .trim()
      .to_string()
  }

  async fn verify_landing_with_adjacent_change(
    changed_patch: bool,
  ) -> (Result<String, String>, String, String) {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let repo = root.path();
    assert!(git(repo, &["init", "-q", "-b", "main"]).status.success());
    assert!(git(repo, &["config", "user.email", "synthetic@example.test"]).status.success());
    assert!(git(repo, &["config", "user.name", "Synthetic"]).status.success());
    let creation = commit_file(repo, "file.txt", "first\noriginal\nadjacent\nlast\n");
    assert!(git(repo, &["switch", "-q", "-c", "feature"]).status.success());
    let first = commit_file(repo, "file.txt", "first\nupdated\nadjacent\nlast\n");
    let tip = commit_file(repo, "second.txt", "second\n");
    assert!(git(repo, &["switch", "-q", "main"]).status.success());
    commit_file(repo, "file.txt", "first\noriginal\nneighbor changed\nlast\n");
    let target_body = if changed_patch {
      "first\ndifferent\nneighbor changed\nlast\n"
    } else {
      "first\nupdated\nneighbor changed\nlast\n"
    };
    commit_file(repo, "file.txt", target_body);
    let target_tip = commit_file(repo, "second.txt", "second\n");
    let result = git_verify_branch_landed(repo, "main", "feature", &tip, &creation).await;
    (result, first, target_tip)
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn rebased_commits_with_changed_adjacent_context_are_landed() {
    let (result, _, target_tip) = verify_landing_with_adjacent_change(false).await;
    assert_eq!(result, Ok(target_tip));
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn rebased_commit_with_changed_patch_is_not_landed() {
    let (result, first, _) = verify_landing_with_adjacent_change(true).await;
    let reason = result.expect_err("a commit with different changed lines is not landed");
    assert!(reason.contains(&first), "{reason}");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_rebased_copy_of_each_commit_verifies_as_landed_and_a_changed_copy_names_its_commit() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let repo = root.path();
    assert!(git(repo, &["init", "-q", "-b", "main"]).status.success());
    assert!(git(repo, &["config", "user.email", "synthetic@example.test"]).status.success());
    assert!(git(repo, &["config", "user.name", "Synthetic"]).status.success());
    let creation = commit_file(repo, "base.txt", "base\n");

    // The work branch adds two commits; the base then takes rebased copies of both (new shas, same patches).
    assert!(git(repo, &["switch", "-q", "-c", "feature"]).status.success());
    commit_file(repo, "a.txt", "a\n");
    let tip = commit_file(repo, "b.txt", "b\n");
    assert!(git(repo, &["switch", "-q", "main"]).status.success());
    // The base moves past the creation point, so the copies take new shas instead of fast-forwarding.
    commit_file(repo, "moved.txt", "moved\n");
    let added = git(repo, &["rev-list", "--reverse", &format!("{creation}..feature")]);
    let added = String::from_utf8(added.stdout).expect("git sha is UTF-8");
    let mut pick = vec!["cherry-pick"];
    pick.extend(added.lines());
    assert!(git(repo, &pick).status.success());
    let base_tip =
      String::from_utf8(git(repo, &["rev-parse", "HEAD"]).stdout).expect("git sha is UTF-8");
    let base_tip = base_tip.trim().to_string();
    assert_ne!(base_tip, tip);

    let landed = git_verify_branch_landed(repo, "main", "feature", &tip, &creation).await;
    assert_eq!(landed, Ok(base_tip.clone()));

    // A variant whose first commit is the same patch and whose second changes the patch: the second is named.
    assert!(git(repo, &["switch", "-q", "-c", "variant", &creation]).status.success());
    commit_file(repo, "a.txt", "a\n");
    let changed = commit_file(repo, "b.txt", "changed\n");
    let refused = git_verify_branch_landed(repo, "main", "variant", &changed, &creation).await;
    let reason = refused.expect_err("a commit without a patch-equivalent commit is not landed");
    assert!(reason.contains(&changed), "{reason}");

    // A tip that the target already holds is landed by ancestry, and the commit reported is the tip itself.
    let own = git_verify_branch_landed(repo, "feature", "feature", &tip, &creation).await;
    assert_eq!(own, Ok(tip));
  }
}
