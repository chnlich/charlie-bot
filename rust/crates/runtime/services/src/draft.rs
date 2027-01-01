//! The draft-platform contract: one feature per platform validates that platform's target and sends a draft's body
//! from the operator's own account.
//!
//! The drafts package owns the card, the approval endpoint, the send lock and the three session events. It reaches a
//! platform only through [`DraftPlatform`], so a new platform adds only its own module and its own registry entry. A
//! feature that drafts reaches the package only through the `DraftOps` service that the hooks registry holds, so no
//! feature group depends on the drafts package.

use std::path::Path;
use std::sync::Arc;

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::credentials::Credentials;
use charliebot_core::hot_reload::HotReload;
use charliebot_core::reply_to::ReplyTo;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_store::Store;
use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::caller_identity::CallerIdentity;

/// The live inputs a platform sender reads when it is built: the host config and the credentials as they are now.
pub struct DraftContext {
  pub config: Arc<HotReload<CharlieBotConfig>>,
  pub credentials: Arc<HotReload<Credentials>>,
}

impl DraftContext {
  /// The context built from the two live inputs.
  pub fn new(
    config: Arc<HotReload<CharlieBotConfig>>,
    credentials: Arc<HotReload<Credentials>>,
  ) -> Self {
    Self { config, credentials }
  }
}

/// What one successful send returned: the sending account and the message's URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftSent {
  /// The Slack user ID or the GitHub login the platform reports as the message's author.
  pub sender: String,
  /// The platform's URL for the sent message.
  pub url: String,
}

/// How a failed send left the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftFailureOutcome {
  /// The platform answered with an error, so nothing was sent.
  Rejected,
  /// The request timed out or its response was lost, so the message may have gone out.
  Unknown,
}

impl DraftFailureOutcome {
  /// The event's `outcome` value.
  pub fn as_str(self) -> &'static str {
    match self {
      DraftFailureOutcome::Rejected => "rejected",
      DraftFailureOutcome::Unknown => "unknown",
    }
  }

  /// Whether a `draft_failed` event's `outcome` value is [`Self::Unknown`].
  pub fn is_unknown(value: &str) -> bool {
    value == Self::Unknown.as_str()
  }
}

/// Why one send failed: the text the card shows and whether the target may hold the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftSendFailure {
  pub detail: String,
  pub outcome: DraftFailureOutcome,
}

impl DraftSendFailure {
  /// The send the platform refused: nothing reached the target.
  pub fn rejected(detail: impl Into<String>) -> Self {
    Self { detail: detail.into(), outcome: DraftFailureOutcome::Rejected }
  }

  /// The send whose response was lost: the target may hold the message.
  pub fn unknown(detail: impl Into<String>) -> Self {
    Self { detail: detail.into(), outcome: DraftFailureOutcome::Unknown }
  }
}

/// One run of a card's text: plain text, a mention or channel name, or a link.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DraftPart {
  pub kind: DraftPartKind,
  pub text: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub href: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DraftPartKind {
  Text,
  Mention,
  Link,
}

impl DraftPart {
  /// A run of the body as it is.
  pub fn text(text: impl Into<String>) -> Self {
    Self { kind: DraftPartKind::Text, text: text.into(), href: None }
  }
}

/// The refusal of a draft without a text.
pub const EMPTY_BODY: &str = "draft body is empty";

/// How a card shows one draft, with the platform's names resolved. The body that is sent stays the registered one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftDisplay {
  /// The platform as a person writes it, such as `Slack`.
  pub platform_name: String,
  /// The target as a person names it, such as `#general` or `owner/repo#3`.
  pub target: String,
  /// The line above the text: the title that the send publishes with the body, or the decision that it records.
  pub title: Option<String>,
  /// What the click decides, such as `Approve`, for a draft that is the operator's own decision. The card then names it
  /// on the button and links the target, so that the operator can look before the click.
  pub action: Option<String>,
  /// The link to the target, for the check after a send whose result is unknown.
  pub target_url: Option<String>,
  /// The body as the platform will show it.
  pub parts: Vec<DraftPart>,
}

/// One platform's draft support: its target validation, the target's card label, and the sender.
///
/// The drafts package builds an instance from the live [`DraftContext`] on each request, so the sender reads the
/// platform's credentials and host config as they are now.
pub trait DraftPlatform: Send + Sync {
  /// The platform name its drafts carry.
  fn name(&self) -> &'static str;

  /// One target in canonical form, or an error sentence the caller prints.
  fn validate_target(&self, target: &Value) -> Result<Value, String>;

  /// The target's one-line label for the draft card.
  fn target_label(&self, target: &Value) -> String;

  /// Whether a draft to `target` is the operator's own decision. It waits for the operator's click, or goes out on the
  /// operator's own words that `asked_by` names, whatever the body starts with. No automatic check may send it.
  fn operator_only(&self, _target: &Value) -> bool {
    false
  }

  /// Why a draft to an [`operator_only`](Self::operator_only) target waits for the click although it rests on the
  /// operator's own message of `asked_at`; `None` when it may go out. A platform that has such targets overrides this.
  fn asked_hold<'a>(
    &'a self,
    _target: &'a Value,
    _asked_at: UtcDateTime,
    _reading: BoxFuture<'a, Result<String, String>>,
  ) -> BoxFuture<'a, Option<String>> {
    Box::pin(async { Some("the platform cannot check this decision".to_string()) })
  }

  /// Refuses a body that `target` cannot take. A platform that has a target without a text overrides this.
  fn check_body(&self, _target: &Value, body: &str) -> Result<(), String> {
    if body.trim().is_empty() { Err(EMPTY_BODY.to_string()) } else { Ok(()) }
  }

  /// How the card shows the draft. A name that cannot be resolved stays as its raw id or token.
  fn display<'a>(&'a self, target: &'a Value, body: &'a str) -> BoxFuture<'a, DraftDisplay> {
    let display = DraftDisplay {
      platform_name: self.name().to_string(),
      target: self.target_label(target),
      title: None,
      action: None,
      target_url: None,
      parts: vec![DraftPart::text(body)],
    };
    Box::pin(async move { display })
  }

  /// The send of `body` exactly as registered. A transport failure after the request was sent reports `Unknown`; a
  /// platform error response reports `Rejected`.
  /// The one line that tells the session `session_id` whether a session waits for an answer to the message just sent at
  /// `url`, and how to wait when none does. `None` when there is nothing to say. It bounds its own reads, and a read
  /// that fails still answers without one.
  fn reply_line<'a>(
    &'a self,
    _home: &'a Path,
    _store: &'a Store,
    _session_id: &'a str,
    _target: &'a Value,
    _url: &'a str,
  ) -> BoxFuture<'a, Option<String>> {
    Box::pin(async { None })
  }

  fn send<'a>(
    &'a self,
    target: &'a Value,
    body: &'a str,
  ) -> BoxFuture<'a, Result<DraftSent, DraftSendFailure>>;

  /// The text that a held `body` waits with for the operator's click, or `None` when it waits as it is.
  fn held_body<'a>(&self, _body: &'a str) -> Option<&'a str> {
    None
  }

  /// The check an agent's send of a body with the auto-reply prefix passes before the send. `answers` is the message the
  /// caller says the body answers; `None` when the caller names none. An `Err` refuses the send and names what is
  /// missing. A platform that the check does not apply to keeps this default and sends as today.
  fn check_answer<'a>(
    &'a self,
    _target: &'a Value,
    _answers: Option<&'a str>,
  ) -> BoxFuture<'a, Result<AnswerVerdict, String>> {
    Box::pin(async { Ok(AnswerVerdict::Send) })
  }
}

/// One operator post that holds a send: when it was posted, its link and its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorPost {
  /// The post's time, in RFC 3339.
  pub at: String,
  /// The platform's link to the post.
  pub url: String,
  pub text: String,
}

/// A send that stays for the operator's click: the reason, and the operator posts that hold it. `posts` is empty when
/// the program's automatic check holds the draft, because that check reports only its reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
  pub reason: String,
  pub posts: Vec<OperatorPost>,
}

/// The platform's decision on an agent's send that [`DraftPlatform::check_answer`] checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerVerdict {
  /// The send goes out now.
  Send,
  /// The draft stays registered for the operator's click.
  Held(Held),
}

/// The constructor of one platform's [`DraftPlatform`] from the live [`DraftContext`].
pub type DraftPlatformFactory =
  Arc<dyn Fn(&DraftContext) -> anyhow::Result<Arc<dyn DraftPlatform>> + Send + Sync>;

/// One registered draft, in the form the send path hands to its platform. `reply_to` is the reply the draft answers,
/// stored as the event holds it; a draft without one holds `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct RegisteredDraft {
  pub draft_id: String,
  pub platform: String,
  pub target: Value,
  pub body: String,
  pub sha256: String,
  pub reply_to: Option<Value>,
  /// The operator's message that asked for the draft, as the registration checked it.
  pub asked_by: Option<u64>,
}

/// One draft to register. `target` is the platform's target object as requested, and `actor` names who registers it.
pub struct NewDraft {
  pub session_id: String,
  pub platform: String,
  pub target: Value,
  pub body: String,
  pub replaces: Option<String>,
  pub reply_to: Option<ReplyTo>,
  /// The event index of the operator's message, in the draft's session, that asks for this draft.
  pub asked_by: Option<u64>,
  pub actor: &'static str,
}

/// Who asks for a send, and so what the send path checks before the platform send.
pub enum Origin<'a> {
  /// An operator or an agent asks through the send route. An agent may send a draft that stores `asked_by`, which rests
  /// on that message of the operator. Any other draft needs a body that starts with the shared auto-reply prefix and a
  /// target that is not [`DraftPlatform::operator_only`], and the platform's [`DraftPlatform::check_answer`] decides
  /// the send with `answers`.
  Caller { caller: &'a CallerIdentity, answers: Option<&'a str> },
  /// The program starts the send of a draft that has a `reply_to`. The check decides whether the draft goes out.
  Automatic(&'a dyn AutomaticSendCheck),
}

/// The program's check before it sends a draft by itself. Its error ends the send with nothing posted or logged.
pub trait AutomaticSendCheck: Sync {
  fn check<'a>(
    &'a self,
    draft: &'a RegisteredDraft,
    reply_to: &'a ReplyTo,
  ) -> BoxFuture<'a, anyhow::Result<Verdict>>;
}

/// The check's decision on a draft that is about to be sent.
#[derive(Debug, Clone)]
pub enum Verdict {
  /// The draft goes out now.
  Send,
  /// The platform already holds a message equal to the draft: it is recorded as sent, and nothing is posted.
  AlreadyPosted(DraftSent),
  /// The draft stays for the operator. The reason is for the process log.
  Hold(String),
}

/// What a send did with the draft.
#[derive(Debug)]
pub enum SendOutcome {
  /// `draft_sent` is logged for the draft: it went out now, or the platform already held it.
  /// With the platform's [`DraftPlatform::reply_line`] for a send that a caller asked for.
  Sent(DraftSent, Option<String>),
  /// A check held the draft. Nothing was posted and nothing was logged.
  Held(Held),
}
