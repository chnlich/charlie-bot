//! Which repositories a task may land on directly: `github.direct_land_repos`.
//!
//! With the field absent, every repo implement task lands as its spec says. With the field present, only a repository
//! whose `origin` it lists takes a landing; every other one gets its reviewed task branch published, and its base stays
//! unchanged. `apply_at_dispatch` writes that delivery into the stored spec, so the worker, the reviewer and the
//! completion check read one statement; `charliebot land` calls `withheld` as the enforcement point.
//!
//! The field also limits force-push grants: no grant names the default branch of a repository it withholds
//! (`default_branch_refusal`, read at dispatch and at the push).
//!
//! A repository is matched by the URLs `origin` pushes to (`pushurl`, else `url`), as configured and not as
//! `insteadOf` rewrites them, so every clone of it gets the same answer. An origin that is missing or not on
//! github.com is not listed.

use std::path::Path;

use charliebot_core::git::REMOTE_NAME;
use charliebot_store::metadata::TaskType;

use crate::delivery_mode::{self, BRANCH, DELIVERY_HEADING, Delivery};
use crate::git::{
  SUBPROCESS_GIT_READ_TIMEOUT_ASYNC, git_proc_bytes, git_remote_default_branch_and_tip,
  remote_url_is_github, repo_from_remote_url,
};

/// The config field that grants direct landing.
pub const CONFIG_FIELD: &str = "github.direct_land_repos";

/// The configured `origin` URL values of `key` in `repo`, empty where the key is unset.
async fn configured(repo: &Path, key: &str) -> Result<Vec<String>, String> {
  let key = format!("remote.{REMOTE_NAME}.{key}");
  let proc =
    git_proc_bytes(repo, &["config", "--get-all", &key], SUBPROCESS_GIT_READ_TIMEOUT_ASYNC)
      .await
      .map_err(|error| format!("git config {key} failed in {}: {}", repo.display(), error.text()))?;
  match proc.returncode {
    0 => Ok(String::from_utf8_lossy(&proc.stdout).lines().map(str::to_string).collect()),
    // git answers 1 for a key that is not set.
    1 => Ok(Vec::new()),
    code => Err(format!(
      "git config {key} failed in {} with exit {code}: {}",
      repo.display(),
      String::from_utf8_lossy(&proc.stderr).trim()
    )),
  }
}

/// The GitHub `owner/repo` of each URL that `repo`'s `origin` pushes to, `None` for a URL that is not on github.com.
pub(crate) async fn origin_names(repo: &Path) -> Result<Vec<Option<String>>, String> {
  let mut urls = configured(repo, "pushurl").await?;
  if urls.is_empty() {
    urls = configured(repo, "url").await?;
  }
  Ok(
    urls
      .iter()
      .map(|url| repo_from_remote_url(url).filter(|_| remote_url_is_github(url)))
      .collect(),
  )
}

/// The name of `repo` when `granted` withholds direct landing from it, `None` when it may land. The name is the
/// origin's `owner/repo`, or the repository path where the origin is not on GitHub: an origin URL can hold a
/// credential, so no message quotes it.
pub async fn withheld(granted: Option<&[String]>, repo: &Path) -> Result<Option<String>, String> {
  let Some(granted) = granted else {
    return Ok(None);
  };
  let names = origin_names(repo).await?;
  let listed = |name: &Option<String>| {
    name.as_ref().is_some_and(|name| granted.iter().any(|entry| entry.eq_ignore_ascii_case(name)))
  };
  if !names.is_empty() && names.iter().all(listed) {
    return Ok(None);
  }
  let unlisted = names.into_iter().find(|name| !listed(name)).flatten();
  Ok(Some(unlisted.unwrap_or_else(|| repo.display().to_string())))
}

/// Why no force-push grant may name `branch` of `repo`, or `None` when one may. The one refused branch is the branch
/// that origin names as its default, in a repository that `granted` withholds. A default branch that cannot be read is
/// an error.
pub async fn default_branch_refusal(
  granted: Option<&[String]>,
  repo: &Path,
  branch: &str,
) -> Result<Option<String>, String> {
  let Some(name) = withheld(granted, repo).await? else {
    return Ok(None);
  };
  let (default, _) = git_remote_default_branch_and_tip(repo).await.map_err(|error| {
    format!("cannot tell whether {branch} is the default branch of {name}, which is not in {CONFIG_FIELD}: {error}")
  })?;
  Ok((branch == default).then(|| {
    format!(
      "{branch} is the default branch of {name}, which is not in {CONFIG_FIELD}, so no force-push grant covers it. \
       Publish the change on a task branch"
    )
  }))
}

/// Applies the grant to the spec of a repo task before any dispatch check reads it. An implement task, or a bound
/// round (no task type, which runs the implement workflow), of a withheld repository gets `## Delivery` `- branch`
/// added, and an explicit `- land` is refused. Returns the withheld repository's name. Every other task keeps its spec.
pub async fn apply_at_dispatch(
  granted: Option<&[String]>,
  spec: &mut String,
  task_type: Option<TaskType>,
  repo: Option<&str>,
) -> Result<Option<String>, String> {
  let Some(repo) = repo.filter(|repo| !repo.is_empty()) else {
    return Ok(None);
  };
  if !matches!(task_type, None | Some(TaskType::Implement)) {
    return Ok(None);
  }
  let Some(name) = withheld(granted, Path::new(repo)).await? else {
    return Ok(None);
  };
  match delivery_mode::declared(spec)? {
    Some(Delivery::Land) => {
      return Err(format!(
        "{name} is not in {CONFIG_FIELD}, so no task lands on its base branch and `## {DELIVERY_HEADING}` `- land` is \
         refused. Declare `## {DELIVERY_HEADING}` with `- {BRANCH}`, or drop the section: the reviewed task branch is \
         published and the base stays unchanged"
      ));
    }
    Some(Delivery::Branch) => {}
    None => *spec = format!("{}\n\n## {DELIVERY_HEADING}\n- {BRANCH}\n", spec.trim_end()),
  }
  Ok(Some(name))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::git::run_git;

  fn repo(urls: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    assert!(run_git(dir.path(), &["init", "-q"]).status.success());
    for (key, url) in urls {
      assert!(
        run_git(dir.path(), &["config", "--add", &format!("remote.origin.{key}"), url])
          .status
          .success()
      );
    }
    dir
  }

  async fn withheld_name(granted: Option<&[&str]>, repo: &Path) -> Option<String> {
    let granted: Option<Vec<String>> =
      granted.map(|list| list.iter().map(|entry| entry.to_string()).collect());
    withheld(granted.as_deref(), repo).await.unwrap()
  }

  async fn name(granted: Option<&[&str]>, urls: &[(&str, &str)]) -> Option<String> {
    let dir = repo(urls);
    withheld_name(granted, dir.path()).await
  }

  #[tokio::test]
  async fn a_listed_github_origin_lands_in_each_of_its_url_forms() {
    let listed: &[&str] = &["Acme/Widget"];
    for url in [
      "https://github.com/acme/widget",
      "https://github.com/acme/widget.git",
      "git@github.com:acme/widget.git",
      "ssh://git@github.com:22/ACME/widget",
    ] {
      let dir = repo(&[("url", url)]);
      assert_eq!(withheld_name(Some(listed), dir.path()).await, None, "{url}");
      assert!(withheld_name(Some(&[]), dir.path()).await.is_some(), "{url}");
      assert_eq!(withheld_name(None, dir.path()).await, None, "{url}");
    }
  }

  #[tokio::test]
  async fn an_origin_the_field_does_not_list_is_withheld() {
    let listed: &[&str] = &["Acme/Widget"];
    assert_eq!(
      name(Some(listed), &[("url", "git@github.com:acme/other.git")]).await.as_deref(),
      Some("acme/other")
    );
    // A non-GitHub host, a local path, a missing origin and a second push destination are not listed.
    for urls in [
      &[("url", "git@gitlab.example:acme/widget.git")][..],
      &[("url", "/srv/git/widget.git")],
      &[],
      &[("url", "git@github.com:acme/widget"), ("pushurl", "git@github.com:acme/other")],
    ] {
      assert!(name(Some(listed), urls).await.is_some(), "{urls:?}");
    }
  }

  #[tokio::test]
  async fn dispatch_states_branch_delivery_for_a_withheld_repository_and_refuses_land() {
    let dir = repo(&[("url", "git@github.com:acme/widget.git")]);
    let path = dir.path().to_str().unwrap();
    let plain = "## Goal\nShip.\n";
    let apply = async |granted: &[&str], spec: &str, task_type| {
      let granted: Vec<String> = granted.iter().map(|entry| entry.to_string()).collect();
      let mut spec = spec.to_string();
      apply_at_dispatch(Some(&granted), &mut spec, task_type, Some(path))
        .await
        .map(|name| (name, spec))
    };
    for task_type in [None, Some(TaskType::Implement)] {
      let (name, spec) = apply(&[], plain, task_type).await.unwrap();
      assert_eq!(name.as_deref(), Some("acme/widget"));
      assert_eq!(delivery_mode::declared(&spec), Ok(Some(Delivery::Branch)));
      // Applying again, as the server does after the CLI, changes nothing.
      assert_eq!(apply(&[], &spec, task_type).await.unwrap().1, spec);
    }
    let refusal = apply(&[], "## Delivery\n- land\n", Some(TaskType::Implement)).await.unwrap_err();
    assert!(refusal.contains("acme/widget") && refusal.contains(CONFIG_FIELD), "{refusal}");
    assert!(refusal.contains("`- branch`"), "{refusal}");
    assert_eq!(apply(&[], plain, Some(TaskType::QuickEdit)).await.unwrap().1, plain);
    assert_eq!(apply(&["acme/widget"], plain, Some(TaskType::Implement)).await.unwrap().1, plain);
  }
}
