//! The git process of one push whose refs are all queue refs. A stop must not leave a push that reaches origin after the stopped command has
//! read the queue to release its refs. So the process runs in a task of its own, which a dropped caller does not
//! cancel, and in a process group of its own, which a stop sent to the command's group (as `timeout` sends it) does not
//! reach. The task holds the site's push lock until git ends, and `Claim::release` waits for that lock.

use anyhow::Context as _;

use super::site::{PUSH_TIMEOUT, Pushed, Site};

/// Runs `git <args>` in the site's worktree with `env`, to its end or to `PUSH_TIMEOUT`.
pub(super) async fn run(
  site: &Site,
  args: Vec<String>,
  env: &[(&str, &str)],
) -> anyhow::Result<Pushed> {
  let running = site.pushing.clone().lock_owned().await;
  let worktree = site.worktree.clone();
  let env: Vec<(String, String)> =
    env.iter().map(|(name, value)| ((*name).to_string(), (*value).to_string())).collect();
  let push = tokio::spawn(async move {
    let _running = running;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let env: Vec<(&str, &str)> =
      env.iter().map(|(name, value)| (name.as_str(), value.as_str())).collect();
    charliebot_core::git::output_in_own_group_within(&worktree, &args, &env, PUSH_TIMEOUT).await
  });
  Ok(match push.await.context("the git push task failed")? {
    Ok(Some(output)) if output.status.success() => Pushed::Done,
    Ok(Some(output)) => Pushed::Refused(String::from_utf8_lossy(&output.stderr).trim().to_string()),
    Ok(None) => Pushed::Refused(format!("git push timed out after {}s", PUSH_TIMEOUT.as_secs())),
    Err(error) => Pushed::Refused(format!("git push failed to start: {error}")),
  })
}
