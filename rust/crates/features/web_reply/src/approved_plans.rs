//! The approved, open plans of the profile home. Their approved version text is settled text for the waiting-item
//! judge, and their take-off `hosts` drive the judge's deterministic host check.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::anyhow;
use charliebot_registry::FeatureContext;
use charliebot_registry::registry::PlanRegistryFn;
use serde_json::Value;

use crate::metadata::WaitingItem;
use crate::plan_links::PlanLinks;
use crate::reply::{self, WebReplyError};

/// One approved version of an open plan lineage.
pub struct ApprovedPlan {
  pub session_id: String,
  pub plan_id: i64,
  pub title: String,
  pub file: String,
  pub hosts: Vec<String>,
  pub text: Arc<str>,
}

impl ApprovedPlan {
  /// The label a refusal uses: the plan's session, id and approved version file.
  pub fn label(&self) -> String {
    format!("approved open plan {} of session {}, approved version {}", self.plan_id, self.session_id, self.file)
  }
}

/// Every approved open plan of the home, read from session plan registries alone.
pub struct ApprovedPlans {
  sessions_dir: PathBuf,
  read_plans: PlanRegistryFn,
  plans: Vec<ApprovedPlan>,
}

impl ApprovedPlans {
  pub fn plans(&self) -> &[ApprovedPlan] {
    &self.plans
  }

  /// The plan lineages `item` points to through the file links of its text, context or link.
  pub fn plan_references(
    &self,
    features: &FeatureContext,
    session_id: &str,
    item: &WaitingItem,
  ) -> Result<HashSet<(String, i64)>, WebReplyError> {
    let scan_context = reply::file_link_scan_context(features, session_id)?;
    let mut links = PlanLinks::new(self.sessions_dir.clone(), self.read_plans);
    Ok(
      links
        .item_bindings(item, &scan_context)?
        .into_iter()
        .map(|binding| (binding.session_id, binding.plan_id))
        .collect(),
    )
  }

  /// The deterministic host refusal of `item`: the first approved open plan whose `hosts` the item's text or context
  /// names as a whole word, unless the item points to that plan. The model takes no part in this comparison.
  pub fn host_refusal(&self, item: &WaitingItem, references: &HashSet<(String, i64)>) -> Option<String> {
    for plan in &self.plans {
      let Some(host) = plan.hosts.iter().find(|host| item_names_host(item, host)) else {
        continue;
      };
      if references.contains(&(plan.session_id.clone(), plan.plan_id)) {
        continue;
      }
      return Some(format!("{} covers host {host}", plan.label()));
    }
    None
  }
}

/// Load the approved open plans under `sessions_dir`. The walk reads each direct session directory's registry through
/// the registered plan-registry reader and the approved version file each registry names; it opens no run log.
pub async fn load(features: &FeatureContext) -> Result<ApprovedPlans, WebReplyError> {
  let cfg = features.config.get().map_err(|error| WebReplyError::Failed(error.into()))?;
  let sessions_dir = cfg.sessions_dir();
  let read_plans = features.registry.plan_registry_reader().map_err(WebReplyError::Failed)?;
  tokio::task::spawn_blocking(move || load_sync(sessions_dir, read_plans))
    .await
    .map_err(|error| WebReplyError::Failed(error.into()))?
    .map_err(WebReplyError::Failed)
}

fn load_sync(sessions_dir: PathBuf, read_plans: PlanRegistryFn) -> anyhow::Result<ApprovedPlans> {
  let mut plans = Vec::new();
  for entry in
    fs::read_dir(&sessions_dir).map_err(|error| anyhow!("{} is unreadable: {error}", sessions_dir.display()))?
  {
    let entry = entry?;
    let session_dir = entry.path();
    if !session_dir.is_dir() {
      continue;
    }
    let session_id = entry.file_name().to_string_lossy().into_owned();
    let Some(registry) = read_plans(&session_dir)? else { continue };
    for plan in &registry {
      if let Some(plan) = approved_plan(&session_id, &session_dir, plan)? {
        plans.push(plan);
      }
    }
  }
  plans.sort_by(|left, right| {
    left.session_id.cmp(&right.session_id).then(left.plan_id.cmp(&right.plan_id)).then(left.file.cmp(&right.file))
  });
  Ok(ApprovedPlans { sessions_dir, read_plans, plans })
}

/// The plan's approved version when the lineage is open, or `None` for a closed or unapproved plan.
fn approved_plan(session_id: &str, session_dir: &Path, plan: &Value) -> anyhow::Result<Option<ApprovedPlan>> {
  if !plan.get("closed").unwrap_or(&Value::Null).is_null() {
    return Ok(None);
  }
  let takeoff = plan.get("takeoff").unwrap_or(&Value::Null);
  if takeoff.is_null() {
    return Ok(None);
  }
  let takeoff = takeoff.as_object().ok_or_else(|| anyhow!("plan takeoff of session {session_id} is not an object"))?;
  let approved_v = takeoff
    .get("v")
    .and_then(Value::as_i64)
    .ok_or_else(|| anyhow!("a takeoff of session {session_id} has no integer v"))?;
  let plan_id = plan
    .get("id")
    .and_then(Value::as_i64)
    .ok_or_else(|| anyhow!("an approved plan of session {session_id} has no integer id"))?;
  let versions = plan
    .get("versions")
    .and_then(Value::as_array)
    .ok_or_else(|| anyhow!("approved plan {plan_id} of session {session_id} has no versions list"))?;
  let version = versions
    .iter()
    .find(|version| version.get("v").and_then(Value::as_i64) == Some(approved_v))
    .ok_or_else(|| anyhow!("approved plan {plan_id} of session {session_id} has no version {approved_v}"))?;
  let file = version
    .get("file")
    .and_then(Value::as_str)
    .ok_or_else(|| anyhow!("approved plan {plan_id} of session {session_id} version {approved_v} has no file"))?
    .to_string();
  let title = plan
    .get("title")
    .and_then(Value::as_str)
    .ok_or_else(|| anyhow!("approved plan {plan_id} of session {session_id} has no title"))?
    .to_string();
  let hosts = match takeoff.get("hosts") {
    None => Vec::new(),
    Some(Value::Array(hosts)) => hosts
      .iter()
      .map(|host| {
        host.as_str().map(str::to_string).ok_or_else(|| anyhow!("a hosts entry of plan {plan_id} is not text"))
      })
      .collect::<anyhow::Result<Vec<_>>>()?,
    Some(_) => return Err(anyhow!("the hosts of approved plan {plan_id} of session {session_id} are not a list")),
  };
  let path = session_dir.join(&file);
  // A page the registry names but the disk lacks is no settled text. Its take-off hosts still decide the host check,
  // and the error names the lineage so the plan gets closed.
  let text = match fs::read_to_string(&path) {
    Ok(html) => charliebot_html::document_text(&html)
      .map_err(|error| anyhow!("{} does not parse as HTML: {error}", path.display()))?,
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
      tracing::error!(
        target: "charliebot_web_reply",
        session_id,
        plan_id,
        path = %path.display(),
        "approved_plan_page_missing"
      );
      String::new()
    }
    Err(error) => return Err(anyhow!("{} is unreadable: {error}", path.display())),
  };
  Ok(Some(ApprovedPlan { session_id: session_id.to_string(), plan_id, title, file, hosts, text: Arc::from(text) }))
}

/// Whether `item`'s text or context names `host` as an exact whole name.
fn item_names_host(item: &WaitingItem, host: &str) -> bool {
  names_whole_host(&item.text, host) || item.context.as_deref().is_some_and(|context| names_whole_host(context, host))
}

/// Whether `text` contains `host` without a host-name character touching either side. The comparison is exact and
/// case-sensitive; `vert` in `reboot-vert` or `vertical` is not the host `vert`.
fn names_whole_host(text: &str, host: &str) -> bool {
  if host.is_empty() || host.chars().any(char::is_whitespace) {
    return false;
  }
  text.match_indices(host).any(|(start, matched)| {
    let before = text[..start].chars().next_back();
    let after = text[start + matched.len()..].chars().next();
    before.is_none_or(|ch| !host_name_char(ch)) && after.is_none_or(|ch| !host_name_char(ch))
  })
}

/// A character that makes a host name part of a longer word. Host names use ASCII letters, digits and hyphens; the
/// underscore joins the word characters the scanner refuses to split.
fn host_name_char(ch: char) -> bool {
  ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_host_matches_only_as_a_whole_name() {
    assert!(names_whole_host("restart vert now", "vert"));
    assert!(names_whole_host("restart（vert）now", "vert"));
    assert!(!names_whole_host("run reboot-vert", "vert"));
    assert!(!names_whole_host("vertical scaling", "vert"));
    assert!(!names_whole_host("vert2", "vert"));
    assert!(!names_whole_host("my_vert", "vert"));
    assert!(!names_whole_host("Vert", "vert"));
  }
}
