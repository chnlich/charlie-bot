//! The one resolver for the option a call runs on: a `backends.calls` class or a backend id, picked by the server's pool
//! selection.
//!
//! `POST /api/backends/resolve` and the `charliebot backend` verbs both resolve here, so every caller reads the same
//! pick. A refusal names the key or the id to change.

use std::fmt::{self, Display, Formatter};

use charliebot_core::config::{CallClass, CallTarget, CharlieBotConfig};
use charliebot_store::metadata::UtcDateTime;

use crate::slot_selector::{Choice, SelectionContext, SlotSelector};

/// The path of the resolve route: the server answers it, and the `backend` verbs call it.
pub const RESOLVE_PATH: &str = "/api/backends/resolve";

/// Why a resolution gave no option: a refusal that names what to change, or a failure of the pool state.
#[derive(Debug)]
pub enum ResolveError {
  /// The key is unset, the id is unknown, or no member of the pool is selectable.
  Refused(String),
  /// The pool selection itself failed.
  Failed(anyhow::Error),
}

/// The slot a call of `class` runs on. `author` is the backend of the run that asks: an `improve_review` call leaves
/// that member out first, and falls back to it only when no other member in the target is selectable. A review call
/// resolves only to a member whose review runs can read images, as the reviewer selection does. An `improve_review`
/// call resolves only to a member whose backend type has a member kind the improve launcher accepts, as a keyed
/// round's member selection does, so the launcher never receives a review backend it cannot run. It also resolves only
/// to a login with a keyed round's token life, which the launcher checks on the review login too.
pub fn resolve_call(
  cfg: &CharlieBotConfig,
  selector: &SlotSelector<'_>,
  class: CallClass,
  author: Option<&str>,
) -> Result<Choice, ResolveError> {
  let improve_review = class == CallClass::ImproveReview;
  let ctx = SelectionContext::new(UtcDateTime::now())
    .with_image_reads(improve_review || class == CallClass::Review)
    .with_member_kind(improve_review)
    .with_keyed(improve_review);
  let id = match cfg.backends.calls.get(class) {
    None => {
      return Err(ResolveError::Refused(format!(
        "backends.calls.{} is unset; name a backends.options or backends.pools id for it in {}",
        class.key(),
        cfg.config_file_name()
      )));
    }
    Some(CallTarget::Backend(id)) => id.as_str(),
    Some(CallTarget::Session) => {
      let member = author.ok_or_else(|| {
        ResolveError::Refused(format!(
          "backends.calls.{} is 'session', which requires a session run token",
          class.key()
        ))
      })?;
      return select(selector, member, &ctx);
    }
  };
  if improve_review
    && let Some(author) = author
    && let Some(choice) =
      select_choice(selector, id, &ctx.clone().excluding(&[author.to_string()]))?
  {
    return Ok(choice);
  }
  select(selector, id, &ctx)
}

/// The target id and ordered member ids that `backends.calls.<class>` names: the members of the pool it names, in
/// config order, or the one option. A member id may name an option or a pool, so a caller that picks by a member's own
/// keys resolves each in turn. `session` names no fixed member: the call runs on the calling session's own backend.
pub fn call_target_members(
  cfg: &CharlieBotConfig,
  class: CallClass,
) -> Result<(String, Vec<String>), ResolveError> {
  let id = match cfg.backends.calls.get(class) {
    None => {
      return Err(ResolveError::Refused(format!(
        "backends.calls.{} is unset; name a backends.options or backends.pools id for it in {}",
        class.key(),
        cfg.config_file_name()
      )));
    }
    Some(CallTarget::Session) => {
      return Err(ResolveError::Refused(format!(
        "backends.calls.{} is 'session', which names no fixed member to resolve",
        class.key()
      )));
    }
    Some(CallTarget::Backend(id)) => id.clone(),
  };
  cfg.backends.check_backend_id(&id).map_err(ResolveError::Refused)?;
  let members = match cfg.backends.pool(&id) {
    Some(pool) => pool.all_members().map(|member| member.backend.clone()).collect(),
    None => vec![id.clone()],
  };
  Ok((id, members))
}

/// The slot a backend id runs on: an option that selects itself, or a pool's selectable member.
pub fn resolve_backend(
  cfg: &CharlieBotConfig,
  selector: &SlotSelector<'_>,
  id: &str,
) -> Result<Choice, ResolveError> {
  cfg.backends.check_backend_id(id).map_err(ResolveError::Refused)?;
  select(selector, id, &SelectionContext::new(UtcDateTime::now()))
}

/// The first slot of `id` that is selectable, or `None` when none is. Failures of the selection itself are errors.
fn select_choice(
  selector: &SlotSelector<'_>,
  id: &str,
  ctx: &SelectionContext,
) -> Result<Option<Choice>, ResolveError> {
  Ok(selector.select(id, ctx).map_err(ResolveError::Failed)?.choice)
}

fn select(
  selector: &SlotSelector<'_>,
  id: &str,
  ctx: &SelectionContext,
) -> Result<Choice, ResolveError> {
  match select_choice(selector, id, ctx)? {
    Some(choice) => Ok(choice),
    None => {
      Err(ResolveError::Refused(selector.exhausted_message(id, ctx).map_err(ResolveError::Failed)?))
    }
  }
}

impl Display for ResolveError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
    match self {
      ResolveError::Refused(message) => formatter.write_str(message),
      ResolveError::Failed(error) => write!(formatter, "{error:#}"),
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_core::config::{BackendOption, ConfigSchema, load_config};
  use charliebot_services::RuntimeHooks;
  use charliebot_services::account_usage::{AccountProvider, AccountUsageReading, ProviderAccount};
  use charliebot_services::backend::{
    AgentBackend, BackendFactory, BackendTraits, BackendTypeRegistration, Env, LaunchArgs,
    ResumeStyle, ReviewImageReads,
  };
  use charliebot_store::metadata::SessionMetadata;

  use super::*;
  use charliebot_core::slot::QuotaBucketKey;

  use crate::quota_ledger::{CooldownReason, QuotaLedger};
  use crate::slot_reservation::ReservationTable;
  use crate::slot_selector::{KEYED_MIN_TOKEN_TTL_SECONDS, RotationPositions};

  /// The factory of the test types, which no test launches.
  struct Unlaunched;

  impl BackendFactory for Unlaunched {
    fn build(
      &self,
      _option: Option<&BackendOption>,
      _cfg: &CharlieBotConfig,
      _launch: LaunchArgs,
    ) -> anyhow::Result<Box<dyn AgentBackend>> {
      anyhow::bail!("the call resolution test backend is not launched")
    }
  }

  /// The registry of the test types: each declares review runs that read images unless an option sets the switch
  /// false. The kinds the improve launcher accepts appear under their real type names, so the `improve_review`
  /// resolution's member-kind rule reads the same strings production does.
  fn synthetic_registry() -> RuntimeHooks {
    let mut hooks = RuntimeHooks::new();
    for type_name in [
      "synthetic",
      charliebot_core::backend_types::CC_CLAUDE,
      charliebot_core::backend_types::CODEX,
      "gemini",
      "devin",
      charliebot_core::backend_types::CC_OPENAI_COMPATIBLE,
      charliebot_core::backend_types::CC_ANTHROPIC_COMPATIBLE,
    ] {
      hooks
        .backend_type(BackendTypeRegistration {
          type_name,
          traits: BackendTraits {
            resume: ResumeStyle::CliFlag,
            restart_reattach: true,
            preassigned_session_id: false,
            family_prefix: None,
            manual_compact: false,
            compact_hint: None,
            resume_reloads_instructions: true,
            worker_resume_reloads_instructions: false,
            review_image_reads: ReviewImageReads::ReadTool { per_option: true },
          },
          option_model: |_| Ok(()),
          factory: Arc::new(Unlaunched),
          lifecycle: None,
          translate_fallback: false,
        })
        .expect("the test type registers");
    }
    hooks
  }

  /// One login per option, named as the option is. A login whose name starts with `short` has a minute of access-token
  /// life; every other login has a keyed round's.
  struct OneLogin;

  impl AccountProvider for OneLogin {
    fn provider_id(&self) -> &'static str {
      "claude"
    }

    fn recorded_label(&self, _meta: &SessionMetadata) -> Option<String> {
      None
    }

    fn accounts_for_option(
      &self,
      _cfg: &CharlieBotConfig,
      option: &BackendOption,
    ) -> anyhow::Result<Vec<ProviderAccount>> {
      Ok(vec![ProviderAccount { label: option.id.clone(), config_dir: None }])
    }

    fn quota_buckets(
      &self,
      _cfg: &CharlieBotConfig,
      _option: &BackendOption,
      label: Option<&str>,
    ) -> anyhow::Result<Vec<QuotaBucketKey>> {
      Ok(vec![QuotaBucketKey::Account {
        provider: "claude".to_string(),
        account: label.unwrap_or_default().to_string(),
        scope: "*".to_string(),
      }])
    }

    fn read_usage(
      &self,
      _cfg: &CharlieBotConfig,
      _option: &BackendOption,
      label: &str,
      _now: UtcDateTime,
    ) -> anyhow::Result<Option<AccountUsageReading>> {
      let life = if label.starts_with("short") { 60 } else { KEYED_MIN_TOKEN_TTL_SECONDS };
      Ok(Some(AccountUsageReading {
        sampled_at: None,
        windows: Vec::new(),
        last_event_at: None,
        credentials_present: true,
        token_ttl_seconds: Some(life),
      }))
    }

    fn reserves_five_hour_headroom(&self) -> bool {
      false
    }

    fn account_env(&self, _cfg: &CharlieBotConfig, _label: &str) -> anyhow::Result<Env> {
      Ok(Env::new())
    }
  }

  /// A pool `rev` of `members` that both review classes name. An id that starts with `gateway` draws on no login; every
  /// other id draws on its [`OneLogin`].
  fn review_pool(members: &[&str]) -> (tempfile::TempDir, CharlieBotConfig) {
    let options = members
      .iter()
      .map(|id| {
        let kind = if id.starts_with("gateway") {
          charliebot_core::backend_types::CC_ANTHROPIC_COMPATIBLE
        } else {
          "cc-claude"
        };
        format!("    - {{id: {id}, label: L, type: {kind}, model: m}}\n")
      })
      .collect::<String>();
    load(&format!(
      "backends:\n  options:\n{options}  pools:\n    - {{id: rev, label: Rev, rule: rotate, members: [{}]}}\n  calls:\n    review: rev\n    improve_review: rev\n",
      members.join(", ")
    ))
  }

  /// The id that a `class` call on `members` resolves to, or the refusal, on a fresh selector whose cc-claude logins are
  /// [`OneLogin`]'s.
  fn pick_with_logins(
    members: &[&str],
    class: CallClass,
    author: Option<&str>,
  ) -> Result<String, String> {
    let (home, cfg) = review_pool(members);
    let mut registry = synthetic_registry();
    registry
      .account_provider(charliebot_core::backend_types::CC_CLAUDE, Arc::new(OneLogin))
      .expect("the test provider registers");
    let selector = SlotSelector::new(
      &cfg,
      Arc::new(registry),
      Arc::new(QuotaLedger::open(home.path())),
      Arc::new(ReservationTable::new(true)),
      Arc::new(RotationPositions::default()),
    );
    resolve_call(&cfg, &selector, class, author)
      .map(|choice| choice.option.id)
      .map_err(|error| error.to_string())
  }

  #[test]
  fn improve_review_alone_leaves_out_a_login_short_of_a_keyed_rounds_token_life() {
    let members = ["short-a", "long-b"];
    assert_eq!(pick_with_logins(&members, CallClass::ImproveReview, None).unwrap(), "long-b");
    assert_eq!(pick_with_logins(&members, CallClass::Review, None).unwrap(), "short-a");
  }

  /// The floor holds in the pass that leaves the author out and in the fallback that returns the author.
  #[test]
  fn improve_review_returns_to_the_author_when_every_other_login_is_short() {
    let picked = pick_with_logins(&["long-a", "short-b"], CallClass::ImproveReview, Some("long-a"));
    assert_eq!(picked.unwrap(), "long-a");
  }

  #[test]
  fn improve_review_with_only_short_logins_takes_the_gateway_member_or_names_the_token_life() {
    let picked = pick_with_logins(
      &["short-a", "short-b", "gateway-c"],
      CallClass::ImproveReview,
      Some("short-a"),
    );
    assert_eq!(picked.unwrap(), "gateway-c");

    let refusal =
      pick_with_logins(&["short-a", "short-b"], CallClass::ImproveReview, None).unwrap_err();
    let cause = format!("token life 60s is under {KEYED_MIN_TOKEN_TTL_SECONDS}s");
    assert!(refusal.contains(&cause), "{refusal}");
  }

  /// The selector over `cfg`, with an empty reservation table and the given ledger.
  fn selector_over<'a>(cfg: &'a CharlieBotConfig, ledger: &Arc<QuotaLedger>) -> SlotSelector<'a> {
    SlotSelector::new(
      cfg,
      Arc::new(synthetic_registry()),
      Arc::clone(ledger),
      Arc::new(ReservationTable::new(true)),
      Arc::new(RotationPositions::default()),
    )
  }

  /// Hold the option `id` out until `until`, as a quota error.
  fn hold_out(
    ledger: &QuotaLedger,
    id: &str,
    until: Option<charliebot_store::metadata::UtcDateTime>,
  ) {
    let now = charliebot_store::metadata::UtcDateTime::now();
    ledger
      .record(
        QuotaBucketKey::Option { option_id: id.to_string() },
        CooldownReason::QuotaError,
        "exhausted",
        until,
        now,
      )
      .unwrap();
  }

  fn load(yaml: &str) -> (tempfile::TempDir, CharlieBotConfig) {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.yaml"), yaml).unwrap();
    let schema = ConfigSchema {
      sections: Vec::new(),
      legacy_keys: Vec::new(),
      backend_types: vec![
        "synthetic",
        charliebot_core::backend_types::CC_CLAUDE,
        charliebot_core::backend_types::CODEX,
        "gemini",
        "devin",
        charliebot_core::backend_types::CC_OPENAI_COMPATIBLE,
        charliebot_core::backend_types::CC_ANTHROPIC_COMPATIBLE,
      ],
    };
    let cfg = load_config(home.path(), &schema).unwrap();
    (home, cfg)
  }

  #[test]
  fn improve_review_excludes_author_first_and_falls_back_when_no_other_is_selectable() {
    let (home, cfg) = load(
      "backends:\n  options:\n    - {id: a, label: A, type: cc-claude, model: m}\n    - {id: b, label: B, type: cc-claude, model: m}\n  pools:\n    - {id: rev, label: Rev, rule: rotate, members: [a, b]}\n  calls:\n    improve_review: rev\n",
    );
    let ledger = Arc::new(QuotaLedger::open(home.path()));
    let selector = selector_over(&cfg, &ledger);

    let picked = resolve_call(&cfg, &selector, CallClass::ImproveReview, Some("a")).unwrap();
    assert_eq!(picked.option.id, "b");

    // When `b` is unavailable, fall back to `a` instead of failing on a single selectable member.
    let future = charliebot_store::metadata::UtcDateTime::from(
      time::OffsetDateTime::now_utc() + time::Duration::hours(1),
    );
    hold_out(&ledger, "b", Some(future));
    let fallback = resolve_call(&cfg, &selector, CallClass::ImproveReview, Some("a")).unwrap();
    assert_eq!(fallback.option.id, "a");
  }

  #[test]
  fn review_calls_resolve_only_to_an_option_whose_review_runs_read_images() {
    let (home, cfg) = load(
      "backends:\n  options:\n    - {id: blind, label: B, type: cc-claude, model: m, enable_review_image_reads: false}\n    - {id: reader, label: R, type: cc-claude, model: m}\n  pools:\n    - {id: rev, label: Rev, rule: rotate, members: [blind, reader]}\n  calls:\n    worker: rev\n    review: rev\n    improve_review: rev\n",
    );
    let selector = selector_over(&cfg, &Arc::new(QuotaLedger::open(home.path())));

    let review = resolve_call(&cfg, &selector, CallClass::Review, None).unwrap();
    assert_eq!(review.option.id, "reader");
    let improve = resolve_call(&cfg, &selector, CallClass::ImproveReview, Some("reader")).unwrap();
    assert_eq!(improve.option.id, "reader");
    // A call that is not a review keeps every member of the pool.
    let worker = resolve_call(&cfg, &selector, CallClass::Worker, None).unwrap();
    assert_eq!(worker.option.id, "blind");
  }

  /// An `improve_review` call never resolves to a member whose type has no member kind the improve launcher accepts:
  /// a mixed pool resolves to an accepted member, and the author fallback does the same rather than taking the
  /// unsupported member the author-exclusion pass left out.
  #[test]
  fn improve_review_never_resolves_to_a_member_without_a_member_kind() {
    let (home, cfg) = load(
      "backends:\n  options:\n    - {id: swe, label: S, type: devin, model: m}\n    - {id: claude, label: C, type: cc-claude, model: m}\n  pools:\n    - {id: rev, label: Rev, rule: rotate, members: [swe, claude]}\n  calls:\n    improve_review: rev\n",
    );
    let selector = selector_over(&cfg, &Arc::new(QuotaLedger::open(home.path())));

    for author in [None, Some("swe"), Some("claude")] {
      let picked = resolve_call(&cfg, &selector, CallClass::ImproveReview, author).unwrap();
      assert_eq!(picked.option.id, "claude", "author {author:?} still picks the accepted member");
    }
  }

  #[test]
  fn stored_work_requires_image_reads_only_when_requested() {
    use charliebot_store::metadata::{SessionMetadata, TaskProfile, TaskSpec};

    let (home, cfg) = load(
      "backends:
  options:
    - {id: blind, label: B, type: synthetic, model: b, enable_review_image_reads: false}
    - {id: reader, label: R, type: synthetic, model: r}
  pools:
    - {id: work, label: Work, rule: rotate, members: [blind, reader]}
  calls:
    worker: work
",
    );
    let ledger = Arc::new(QuotaLedger::open(home.path()));
    let pool = crate::backend_pool::BackendPool::new(
      Arc::new(synthetic_registry()),
      Arc::clone(&ledger),
      Arc::new(ReservationTable::new(true)),
      Arc::new(RotationPositions::default()),
    );
    let mut meta = SessionMetadata::new("child", "Child", TaskProfile::Worker);
    meta.backend = "work".to_string();
    let pick = |meta: &SessionMetadata| crate::model_pool::turn_member(&pool, &cfg, meta).unwrap();
    meta.task = Some(serde_json::from_str::<TaskSpec>(r#"{"goal":"read"}"#).unwrap());
    assert_eq!(pick(&meta).as_deref(), Some("blind"));
    meta.set_extra(crate::model_pool::POOL_MEMBER_FIELD, serde_json::json!("blind"));
    meta.task.as_mut().unwrap().needs_images = true;
    assert_eq!(pick(&meta).as_deref(), Some("reader"));
    hold_out(&ledger, "reader", None);
    assert_eq!(pick(&meta), None);
  }

  /// An `improve_review` target with no accepted member is refused: a single unsupported option, and a pool whose
  /// every member lacks a member kind.
  #[test]
  fn improve_review_refuses_a_target_with_no_member_kind() {
    let (home, single) = load(
      "backends:\n  options:\n    - {id: swe, label: S, type: devin, model: m}\n  calls:\n    improve_review: swe\n",
    );
    let selector = selector_over(&single, &Arc::new(QuotaLedger::open(home.path())));
    match resolve_call(&single, &selector, CallClass::ImproveReview, None) {
      Err(ResolveError::Refused(message)) => {
        assert!(message.contains("no member kind"), "{message}")
      }
      other => panic!("expected a refusal, got {other:?}"),
    }

    let (home, pooled) = load(
      "backends:\n  options:\n    - {id: swe, label: S, type: devin, model: m}\n    - {id: gem, label: G, type: gemini, model: m}\n  pools:\n    - {id: bare, label: Bare, rule: rotate, members: [swe, gem]}\n  calls:\n    improve_review: bare\n",
    );
    let selector = selector_over(&pooled, &Arc::new(QuotaLedger::open(home.path())));
    match resolve_call(&pooled, &selector, CallClass::ImproveReview, None) {
      Err(ResolveError::Refused(message)) => {
        assert!(message.contains("no member kind"), "{message}");
        assert!(message.contains("swe") && message.contains("gem"), "{message}");
      }
      other => panic!("expected a refusal, got {other:?}"),
    }
  }

  #[test]
  fn session_call_target_refuses_without_a_session_and_resolves_with_one() {
    let (home, cfg) = load(
      "backends:\n  options:\n    - {id: a, label: A, type: synthetic, model: m}\n  calls:\n    review: session\n",
    );
    let selector = selector_over(&cfg, &Arc::new(QuotaLedger::open(home.path())));

    let err = resolve_call(&cfg, &selector, CallClass::Review, None).unwrap_err();
    assert!(
      matches!(err, ResolveError::Refused(ref msg) if msg.contains("backends.calls.review")),
      "{err}"
    );

    let picked = resolve_call(&cfg, &selector, CallClass::Review, Some("a")).unwrap();
    assert_eq!(picked.option.id, "a");
  }

  /// The call classes ImproveReview, Compaction, WebSearch and Judge each refuse an unset key, naming the key to set
  /// rather than falling back.
  #[test]
  fn each_new_call_class_refuses_its_unset_key_by_name() {
    let (home, cfg) =
      load("backends:\n  options:\n    - {id: a, label: A, type: synthetic, model: m}\n");
    let selector = selector_over(&cfg, &Arc::new(QuotaLedger::open(home.path())));

    for class in
      [CallClass::ImproveReview, CallClass::Compaction, CallClass::WebSearch, CallClass::Judge]
    {
      let err = resolve_call(&cfg, &selector, class, Some("a")).unwrap_err();
      let key = format!("backends.calls.{}", class.key());
      assert!(
        matches!(err, ResolveError::Refused(ref message) if message.contains(&key)),
        "{class:?}: {err}"
      );
    }
  }

  /// A pool target gives its members in config order, so a caller that needs a member's own key reads them in the order
  /// the priority rule reads them. A target naming one option gives that option alone.
  #[test]
  fn call_target_members_reads_a_pools_members_in_config_order() {
    let (_home, cfg) = load(
      "backends:\n  options:\n    - {id: a, label: A, type: synthetic, model: m, billing: payg}\n    - {id: b, label: B, type: synthetic, model: m, billing: payg}\n    - {id: c, label: C, type: synthetic, model: m}\n  pools:\n    - {id: pool, label: Pool, rule: priority, members: [b, a]}\n  calls:\n    probe: pool\n    review: c\n",
    );

    let (target, members) = call_target_members(&cfg, CallClass::Probe).unwrap();
    assert_eq!(target, "pool");
    assert_eq!(members, vec!["b".to_string(), "a".to_string()]);

    let (target, members) = call_target_members(&cfg, CallClass::Review).unwrap();
    assert_eq!(target, "c");
    assert_eq!(members, vec!["c".to_string()]);
  }

  /// A `session` target names no member to pick, and an unset key names the key to set.
  #[test]
  fn call_target_members_refuses_session_and_unset_targets() {
    let (_home, cfg) = load("backends:\n  calls:\n    review: session\n");

    let err = call_target_members(&cfg, CallClass::Review).unwrap_err();
    assert!(
      matches!(err, ResolveError::Refused(ref message) if message.contains("backends.calls.review")),
      "{err}"
    );

    let err = call_target_members(&cfg, CallClass::Probe).unwrap_err();
    assert!(
      matches!(err, ResolveError::Refused(ref message) if message.contains("backends.calls.probe")),
      "{err}"
    );
  }
}
