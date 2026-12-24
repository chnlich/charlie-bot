//! The turn contribution of a chat thread, shared by every platform: the thread-reply contract a manager turn reads, the
//! turn-end check that holds the reply to it, the chat renderer of the platform's reply event, and the turn notice and
//! failed-turn audit. The platform's driver supplies its contract part and its adapter (`ChannelDriver`).

use std::marker::PhantomData;
use std::sync::Arc;

use charliebot_core::RepoRoot;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::run_kind::RunKind;
use charliebot_services::FeatureContext;
use charliebot_services::Late;
use charliebot_services::turn::{
  CheckResult, EventRenderer, RuleSegment, TurnContribution, TurnInput,
};
use charliebot_session_api::Handles;
use charliebot_store::metadata::SessionMetadata;
use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::driver::ChannelDriver;
use crate::listener::arrival;
use crate::listener::{sender_opener, sender_role};
use crate::reply_event::reply_line;
use crate::thread_entry::reply_check::{THREAD_REPLY_ENTRY, check_session_reply, show_turn_notice};
use crate::thread_entry::{self, thread_reply_contract, thread_reply_segments};

/// The turn contribution of the chat platform `D`. It holds the handles the driver's adapter and the failed-turn audit
/// need, because the turn trait takes only the features.
pub struct ChannelTurn<D: ChannelDriver> {
  handles: Late<Handles>,
  driver: PhantomData<fn() -> D>,
}

impl<D: ChannelDriver> ChannelTurn<D> {
  pub fn new(handles: Late<Handles>) -> Self {
    Self { handles, driver: PhantomData }
  }
}

impl<D: ChannelDriver> TurnContribution for ChannelTurn<D> {
  fn instruction_segments(
    &self,
    meta: &SessionMetadata,
    kind: &str,
    cfg: &CharlieBotConfig,
    repo: &RepoRoot,
  ) -> anyhow::Result<Vec<RuleSegment>> {
    if kind != RunKind::ManagerTurn.as_str() {
      return Ok(Vec::new());
    }
    let Some(part) = D::contract_part(meta, cfg)? else {
      return Ok(Vec::new());
    };
    let contract = thread_reply_contract(repo, &cfg.charliebot_home, D::platform(), &part)?;
    Ok(thread_reply_segments(contract))
  }

  fn event_renderers(&self) -> Vec<(&'static str, EventRenderer)> {
    vec![(D::platform().reply_event_type, reply_message::<D>)]
  }

  /// The lines that state a chat message's place and `--thread` value, its sender role and the platform bot's own name
  /// to the turn. A platform whose block names no bot name gets the other lines alone.
  fn input_preamble(&self, _meta: &SessionMetadata, input_event: &Value) -> Option<String> {
    // Each platform's hook sees every input; only the one whose block the input carries states its lines.
    input_event.get(D::platform().name)?;
    let lines: Vec<String> = [
      arrival::place_line(input_event),
      sender_role::role_line(input_event, D::platform().name),
      sender_role::bot_name_line(input_event, D::platform()),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
  }

  /// The opener that names the platform message's writer, in place of the session framing.
  fn agent_message_source(&self, _meta: &SessionMetadata, input_event: &Value) -> Option<String> {
    sender_opener::opener(input_event, D::platform())
  }

  fn applies_to_turn(
    &self,
    features: &FeatureContext,
    meta: &SessionMetadata,
  ) -> anyhow::Result<bool> {
    thread_entry::thread_applies_to_turn(features, meta, D::platform())
  }

  fn show_turn_notice<'a>(
    &'a self,
    features: &'a Arc<FeatureContext>,
    session_id: &'a str,
    turn: &'a [Value],
    exit_code: i64,
    message: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async move {
      let handles = self.handles.get();
      let adapter = D::adapter(&handles);
      Ok(show_turn_notice(&adapter, features, session_id, turn, exit_code, message).await?)
    })
  }

  fn after_turn_end<'a>(
    &'a self,
    features: &'a Arc<FeatureContext>,
    session_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let handles = self.handles.get();
      let adapter = D::adapter(&handles);
      thread_entry::clear_turn_acks(&adapter, features, session_id)
    })
  }

  fn after_failed_turn<'a>(
    &'a self,
    _features: &'a Arc<FeatureContext>,
    session_id: &'a str,
    done_event: &'a Value,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let handles = self.handles.get();
      let adapter = D::adapter(&handles);
      thread_entry::audit_failed_turn(&adapter, &handles, session_id, done_event).await?;
      Ok(())
    })
  }

  fn turn_end_check_names(&self) -> &'static [&'static str] {
    &[THREAD_REPLY_ENTRY]
  }

  fn run_turn_end_check<'a>(
    &'a self,
    name: &'a str,
    features: &'a Arc<FeatureContext>,
    input: &'a TurnInput,
  ) -> BoxFuture<'a, anyhow::Result<CheckResult>> {
    Box::pin(async move {
      match name {
        THREAD_REPLY_ENTRY => check_session_reply(D::platform(), features, input).await,
        other => {
          anyhow::bail!(
            "the {} contribution answers no turn-end check named {other}",
            D::platform().display_name
          )
        }
      }
    })
  }
}

/// The chat line of the platform's `*_reply` event.
fn reply_message<D: ChannelDriver>(event: &Value) -> Value {
  reply_line(D::platform(), event)
}

#[cfg(test)]
mod tests {
  use std::ffi::OsString;
  use std::fs;
  use std::path::Path;

  use charliebot_core::test_support::synthetic_config;
  use charliebot_store::metadata::{SessionMetadata, TaskProfile};
  use serde_json::json;
  use tempfile::TempDir;

  use super::*;
  use crate::driver::OriginFixture;

  /// A synthetic checkout whose prompts hold `docs` only, each with its short marker text.
  fn checkout(docs: &[(&str, &str)]) -> (TempDir, RepoRoot) {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("prompts")).unwrap();
    for (name, text) in docs {
      fs::write(dir.path().join("prompts").join(name), text).unwrap();
    }
    let repo = RepoRoot::new(Some(OsString::from(dir.path()))).unwrap();
    (dir, repo)
  }

  /// The synthetic checkout that holds the platform's three contract docs.
  fn full_checkout<D: ChannelDriver>() -> (TempDir, RepoRoot) {
    checkout(&[
      (D::platform().scope_doc, "SCOPE"),
      ("thread_reply_redline.md", "RED"),
      ("thread_reply_format.md", "FORMAT"),
    ])
  }

  /// A manager session whose platform origin field holds `origin`.
  fn manager_with<D: ChannelDriver>(origin: Value) -> SessionMetadata {
    let mut meta = SessionMetadata::new("synthetic-session", "Session 1", TaskProfile::Manager);
    meta.extra.insert(D::platform().origin_field.to_string(), origin);
    meta
  }

  fn instruction<D: ChannelDriver>(
    meta: &SessionMetadata,
    kind: &str,
    repo: &RepoRoot,
  ) -> anyhow::Result<Vec<RuleSegment>> {
    ChannelTurn::<D>::new(charliebot_services::Late::default()).instruction_segments(
      meta,
      kind,
      &synthetic_config("/synthetic/home"),
      repo,
    )
  }

  fn a_manager_run_gets_the_contract_as_one_full_segment<D: OriginFixture>() {
    let (_dir, repo) = full_checkout::<D>();
    let meta = manager_with::<D>(D::complete_origin());
    let segments = instruction::<D>(&meta, "manager_turn", &repo).unwrap();
    let part = D::contract_part(&meta, &synthetic_config("/synthetic/home")).unwrap().unwrap();
    assert_eq!(segments.len(), 2);
    assert_eq!(segments[0].text, format!("{part}\n\nSCOPE"));
    assert_eq!(segments[1].text, "RED\nFORMAT");
    assert!(segments.iter().all(|segment| segment.delivery == "full"));
    let refs: Vec<&str> = segments
      .iter()
      .flat_map(|segment| segment.sources.iter())
      .map(|source| source.source_ref.as_str())
      .collect();
    let scope = format!("prompts/{}", D::platform().scope_doc);
    assert_eq!(
      refs,
      [scope.as_str(), "prompts/thread_reply_redline.md", "prompts/thread_reply_format.md"]
    );
    assert!(
      segments
        .iter()
        .flat_map(|segment| segment.sources.iter())
        .all(|source| source.scope == "base" && source.source_session_id.is_none())
    );
  }

  fn only_a_manager_run_of_a_thread_gets_the_contract<D: OriginFixture>() {
    let (_dir, repo) = full_checkout::<D>();
    for kind in ["work", "review"] {
      assert!(
        instruction::<D>(&manager_with::<D>(D::complete_origin()), kind, &repo).unwrap().is_empty(),
        "{kind}"
      );
    }
    let no_origin = SessionMetadata::new("synthetic-session", "Session 1", TaskProfile::Manager);
    assert!(instruction::<D>(&no_origin, "manager_turn", &repo).unwrap().is_empty());
    assert!(
      instruction::<D>(&manager_with::<D>(Value::Null), "manager_turn", &repo).unwrap().is_empty()
    );
  }

  fn a_stored_origin_missing_a_field_fails_the_build<D: OriginFixture>() {
    let (_dir, repo) = full_checkout::<D>();
    let meta = manager_with::<D>(D::origin_missing_a_field());
    let error = instruction::<D>(&meta, "manager_turn", &repo).unwrap_err();
    let platform = D::platform();
    let expected = format!("{} is not a {} origin", platform.origin_field, platform.display_name);
    assert!(error.to_string().starts_with(&expected), "{error}");
  }

  fn a_missing_contract_doc_fails_the_build_with_its_name_and_cause<D: OriginFixture>() {
    let scope = D::platform().scope_doc;
    let (_dir, repo) = checkout(&[(scope, "SCOPE"), ("thread_reply_format.md", "FORMAT")]);
    let meta = manager_with::<D>(D::complete_origin());
    let error = instruction::<D>(&meta, "manager_turn", &repo).unwrap_err();
    assert!(
      error.to_string().starts_with("thread_reply_redline.md prompt not found at "),
      "{error}"
    );
  }

  fn a_thread_instruction_carries_the_scope_file_the_checkout_holds<D: OriginFixture>() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
      .ancestors()
      .nth(4)
      .expect("the chat-threads crate sits under the checkout");
    let scope = fs::read_to_string(root.join("prompts").join(D::platform().scope_doc))
      .expect("the platform's scope file is in the checkout");
    let repo =
      RepoRoot::new(Some(root.to_path_buf().into_os_string())).expect("the checkout root is valid");
    let segments =
      instruction::<D>(&manager_with::<D>(D::complete_origin()), "manager_turn", &repo).unwrap();
    assert!(
      segments[0].text.contains(scope.trim_end()),
      "the {} instruction omits its scope file",
      D::platform().name
    );
  }

  fn a_thread_instruction_carries_the_summons_rule_of_the_reply_format<D: OriginFixture>() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
      .ancestors()
      .nth(4)
      .expect("the chat-threads crate sits under the checkout");
    let format = fs::read_to_string(root.join("prompts").join("thread_reply_format.md"))
      .expect("the reply format is in the checkout");
    let summons_rule = format
      .split("\n## ")
      .find(|section| section.starts_with("Summons and replies"))
      .expect("the reply format has a Summons and replies section");
    let repo =
      RepoRoot::new(Some(root.to_path_buf().into_os_string())).expect("the checkout root is valid");
    let segments =
      instruction::<D>(&manager_with::<D>(D::complete_origin()), "manager_turn", &repo).unwrap();
    assert!(
      segments[1].text.contains(summons_rule.trim_end()),
      "the {} instruction omits the reply format's summons rule",
      D::platform().name
    );
  }

  fn the_reply_renders_its_content<D: OriginFixture>() {
    let platform = D::platform();
    let render = |event: Value| reply_message::<D>(&event).to_string();
    assert_eq!(
      render(json!({"content": "Done"})),
      format!(r#"{{"role":"thread_reply","platform":"{}","content":"Done"}}"#, platform.name)
    );
    assert_eq!(
      render(json!({})),
      format!(r#"{{"role":"thread_reply","platform":"{}","content":""}}"#, platform.name)
    );
    assert_eq!(
      render(json!({"content": {"message": "Done", "sent": true}})),
      format!(
        r#"{{"role":"thread_reply","platform":"{}","content":"{{'message': 'Done', 'sent': True}}"}}"#,
        platform.name
      )
    );
  }

  /// Runs every shared turn-contribution scenario for the platform `D`.
  macro_rules! scenarios_for {
    ($module:ident, $driver:ty) => {
      mod $module {
        #[test]
        fn a_manager_run_gets_the_contract_as_one_full_segment() {
          super::a_manager_run_gets_the_contract_as_one_full_segment::<$driver>();
        }
        #[test]
        fn only_a_manager_run_of_a_thread_gets_the_contract() {
          super::only_a_manager_run_of_a_thread_gets_the_contract::<$driver>();
        }
        #[test]
        fn a_stored_origin_missing_a_field_fails_the_build() {
          super::a_stored_origin_missing_a_field_fails_the_build::<$driver>();
        }
        #[test]
        fn a_missing_contract_doc_fails_the_build_with_its_name_and_cause() {
          super::a_missing_contract_doc_fails_the_build_with_its_name_and_cause::<$driver>();
        }
        #[test]
        fn a_thread_instruction_carries_the_scope_file_the_checkout_holds() {
          super::a_thread_instruction_carries_the_scope_file_the_checkout_holds::<$driver>();
        }
        #[test]
        fn a_thread_instruction_carries_the_summons_rule_of_the_reply_format() {
          super::a_thread_instruction_carries_the_summons_rule_of_the_reply_format::<$driver>();
        }
        #[test]
        fn the_reply_renders_its_content() {
          super::the_reply_renders_its_content::<$driver>();
        }
      }
    };
  }

  scenarios_for!(slack, crate::platforms::slack::driver::SlackDriver);
  scenarios_for!(feishu, crate::platforms::feishu::driver::FeishuDriver);
  scenarios_for!(discord, crate::platforms::discord::driver::DiscordDriver);
}
