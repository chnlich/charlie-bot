//! One pipeline run: a burst and an as-of time in, a decision out. The burst is named by its last message. Code reads the
//! message and runs the bot and external checks before any model call. The classifier proposes search words, code
//! fetches the sources the filters admit, the writer writes, and the checker verifies. A source reaches the writer only
//! through the filters in `sources`.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::cli_host::CliHost;
use charliebot_agents::tool_less_pool::ToolLessCall;
use charliebot_core::config::{CallClass, CharlieBotConfig};
use charliebot_core::home::SLACK_AUTO_REPLY_FILE_NAME;
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::Env;
use charliebot_tasks::land::write_credential::host_token;
use serde_json::Value;

use super::audience::{self, Audience};
use super::burst_read::{self, Burst};
use super::calls::{self, ModelKind};
use super::decision::{Decision, Kind, SkipReason, SourceKind};
use super::fixed_text::{self, Language};
use super::github::{GITHUB_API_BASE, GithubReader, Hit, RepoFacts, linked_issues};
use super::job_source::{JOB_SSH_PROGRAM, JobSource, JobTime};
use super::material::{Item, Material};
use super::message::{self, MessageRef};
use super::reader::{Operator, SlackReader};
use super::sources::{self, SEARCH_PAGE_LIMIT};
use super::ts::SlackTs;
use crate::platforms::slack::config::{NAME, SlackConfig};
use crate::platforms::slack::slack_client::API_BASE;
use crate::platforms::slack::token::{TokenKind, token};

const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const WRITE_TIMEOUT: Duration = Duration::from_secs(180);
/// The most public Slack matches one reply's material carries.
const MAX_SLACK_MATERIAL: usize = 10;

/// The model side of a pipeline: the config that names each call's backend, the registry that builds it, the child
/// environment, and the pool that rotates the members.
pub struct Backends<'a> {
  pub cfg: &'a CharlieBotConfig,
  pub registry: Arc<RuntimeHooks>,
  pub base_env: &'a Env,
  pub pool: Arc<BackendPool>,
}

/// The read side of a pipeline: the Slack and GitHub endpoints and tokens, the orgs whose
/// repositories may be read, and the Slurm hosts the job source reads through the `ssh` program.
pub struct Reads {
  pub slack_api: String,
  pub slack_token: String,
  pub github_api: String,
  pub github_token: Option<String>,
  pub orgs: Vec<String>,
  pub job_hosts: Vec<String>,
  pub job_ssh: String,
}

pub struct Pipeline<'a> {
  backends: Backends<'a>,
  slack: SlackReader,
  github: Option<GithubReader>,
  orgs: Vec<String>,
  jobs: JobSource,
  operator: Operator,
  operator_name: String,
  preferences: Option<String>,
}

/// What a decision is made for. A live decision reads the job material as it is now. A backfill
/// answers as the job stood when the burst's last message was sent, which is the cutoff of the
/// backfill rule in `job_source`.
#[derive(Clone, Copy, Debug)]
pub enum Timing {
  // The live handler makes the live decision. It lands in its own task, so nothing on this branch
  // constructs this variant.
  #[allow(dead_code)]
  Live,
  Backfill,
}

impl Timing {
  fn job_time(self, last: SlackTs) -> JobTime {
    match self {
      Timing::Live => JobTime::Live,
      Timing::Backfill => JobTime::Backfill(last),
    }
  }
}

/// One pipeline run's outcome: the decision and the burst it was made on. The record of the burst takes its text from
/// this burst, so the record holds the text the classifier and the writer got.
pub struct Decided {
  pub burst: Burst,
  pub decision: Decision,
}

impl<'a> Pipeline<'a> {
  /// The pipeline of the process host: the operator's user token, the GitHub token when `slack.auto_reply_orgs` names an
  /// org, the operator's name from `ui.user_name`, and the preference note from the profile home.
  pub async fn open(host: &'a CliHost) -> Result<Pipeline<'a>> {
    let cfg = &host.cfg;
    let slack_cfg = cfg.section::<SlackConfig>(NAME);
    let orgs = slack_cfg.auto_reply_orgs.clone();
    let github_token = if orgs.is_empty() {
      None
    } else {
      let command = cfg.github.user_token_command.as_deref().context(
        "github.user_token_command is unset; slack.auto_reply_orgs needs it to read GitHub",
      )?;
      Some(host_token(command).await?)
    };
    let reads = Reads {
      slack_api: host.registry.api_base_override(NAME).unwrap_or(API_BASE).to_string(),
      slack_token: token(&cfg.charliebot_home, TokenKind::User)?,
      github_api: host.registry.api_base_override("github").unwrap_or(GITHUB_API_BASE).to_string(),
      github_token,
      orgs,
      job_hosts: slack_cfg.auto_reply_job_hosts.clone(),
      job_ssh: JOB_SSH_PROGRAM.to_string(),
    };
    let operator_name = cfg
      .ui
      .user_name
      .clone()
      .context("ui.user_name is unset; the auto-reply names the operator in its fixed replies")?;
    let preferences = read_preferences(&cfg.charliebot_home)?;
    let backends = Backends {
      cfg,
      registry: Arc::clone(&host.registry),
      base_env: &host.base_env.values,
      pool: Arc::clone(&host.pool),
    };
    Self::connect(backends, reads, operator_name, preferences).await
  }

  /// A pipeline over the given backends and reads. Reads the operator's identity once.
  pub async fn connect(
    backends: Backends<'a>,
    reads: Reads,
    operator_name: String,
    preferences: Option<String>,
  ) -> Result<Pipeline<'a>> {
    let slack = SlackReader::new(reads.slack_api, reads.slack_token)?;
    let github = if reads.orgs.is_empty() {
      None
    } else {
      let token = reads.github_token.context("the GitHub token is unset for the orgs it reads")?;
      Some(GithubReader::new(reads.github_api, token)?)
    };
    let jobs = JobSource::new(reads.job_hosts, reads.job_ssh)?;
    let operator = slack.operator().await?;
    Ok(Pipeline {
      backends,
      slack,
      github,
      orgs: reads.orgs,
      jobs,
      operator,
      operator_name,
      preferences,
    })
  }

  /// The operator's Slack user id.
  pub fn operator_id(&self) -> &str {
    &self.operator.user_id
  }

  /// The operator's Slack reads, for the backfill's own reads of the same workspace.
  pub fn slack(&self) -> &SlackReader {
    &self.slack
  }

  /// The decision for the burst that holds `reference`, read as it stood at `as_of`, and made as
  /// `timing` says. None when `reference` is a bot's post, which no decision is made for.
  pub async fn decide(
    &self,
    reference: &MessageRef,
    as_of: SlackTs,
    timing: Timing,
  ) -> Result<Option<Decided>> {
    let started = Instant::now();
    let Some(burst) = burst_read::read(&self.slack, reference, as_of).await? else {
      return Ok(None);
    };
    let decision = self.decide_burst(&burst, as_of, timing, started).await?;
    Ok(Some(Decided { burst, decision }))
  }

  /// The decision on a burst that has been read: the external check, the classifier, the sources, the writer and the
  /// checker.
  async fn decide_burst(
    &self,
    burst: &Burst,
    as_of: SlackTs,
    timing: Timing,
    started: Instant,
  ) -> Result<Decision> {
    let channel = self.slack.channel(&burst.channel).await?;
    match self.audience(&burst.asker, &channel).await? {
      Audience::Internal => {}
      Audience::External => {
        return Ok(Decision::silent(Kind::External, SkipReason::External, started.elapsed()));
      }
      Audience::Unknown => {
        return Ok(Decision::silent(
          Kind::External,
          SkipReason::ExternalUnknown,
          started.elapsed(),
        ));
      }
    }

    let burst_text = burst.text()?;
    let language = fixed_text::language_of(&burst_text);
    let classified = calls::classify(&self.probe(), &burst_text).await?;
    match classified.kind {
      ModelKind::NoReply => {
        return Ok(Decision::silent(Kind::NoReply, SkipReason::NoReply, started.elapsed()));
      }
      ModelKind::Sensitive => {
        return Ok(Decision::silent(Kind::Sensitive, SkipReason::Sensitive, started.elapsed()));
      }
      ModelKind::NeedsOperator => {
        return Ok(self.handed_over(SkipReason::NeedsOperator, language, started, Vec::new()));
      }
      ModelKind::Answer => {}
    }
    // A message that needs a job's status or log gets that job material from the job source, and
    // the other sources add to it. With no job material, the burst goes to the operator as a
    // hand-over.
    let job_items = if classified.needs_job_info {
      let items = self.jobs.material(&burst_text, timing.job_time(burst.last.ts)).await;
      if items.is_empty() {
        let mut decision =
          self.handed_over(SkipReason::NeedsOperator, language, started, Vec::new());
        decision.job_info_missing = true;
        return Ok(decision);
      }
      items
    } else {
      Vec::new()
    };

    let mut material = Material::default();
    for (_, conversation_message) in &burst.context {
      let text = message::text(conversation_message)?;
      material.admit(Item {
        kind: SourceKind::Conversation,
        text: format!("{}: {text}", message::speaker(conversation_message)?),
        link: None,
        context_only: fixed_text::is_ai_reply(text),
        host: None,
      });
    }
    for item in job_items {
      material.admit(item);
    }
    let query = sources::search_query(&classified.search_words);
    let mut repos = RepoFacts::default();
    if let Some(query) = &query {
      self.admit_slack(&mut material, query, as_of, burst).await?;
      if let Some(github) = &self.github {
        self.admit_github(&mut material, github, query, as_of, &mut repos).await?;
      }
    }
    if let Some(github) = &self.github {
      self.admit_links(&mut material, github, &burst_text, as_of, &mut repos).await?;
    }

    let rendered = material.rendered();
    let draft =
      calls::write(&self.writer(), &burst_text, &rendered, self.preferences.as_deref()).await?;
    let newer = material.newer_kinds();
    let reply = draft.reply.trim();
    if reply.is_empty() {
      // The material does not answer the message: the writer gives no reply, and the burst goes to the operator.
      return Ok(self.handed_over(SkipReason::NeedsOperator, language, started, newer));
    }
    let sources = material.sources(&draft.used)?;
    if sources.is_empty() {
      // An answer rests on the material it cites. A reply that cites no citable source is a hand-over.
      return Ok(self.handed_over(SkipReason::NeedsOperator, language, started, newer));
    }
    let verdict = calls::check(&self.probe(), &burst_text, &rendered, reply).await?;
    if !verdict.pass {
      tracing::info!(event = "slack_auto_reply_check_failed", failed = ?verdict.failed, "the checker refused the draft");
      return Ok(self.handed_over(SkipReason::CheckFailed, language, started, newer));
    }
    Ok(Decision {
      kind: Kind::Answer,
      reply: Some(fixed_text::marked(reply)),
      sources,
      skip_reason: None,
      job_info_missing: false,
      newer_source_kinds: newer,
      elapsed: started.elapsed(),
    })
  }

  /// Who can read the burst. A conversation shared outside the company is external without a user read. Otherwise the
  /// asker decides: a guest or a user of another team is external. Only then does the conversation's own audience stand.
  async fn audience(&self, asker: &str, channel: &Value) -> Result<Audience> {
    let conversation = audience::of_conversation(channel);
    if conversation == Audience::External {
      return Ok(conversation);
    }
    let user = self.slack.user(asker).await?;
    if audience::asker_outside(&user, &self.operator.team_id)? {
      return Ok(Audience::External);
    }
    Ok(conversation)
  }

  /// Public Slack matches of `query` as of `as_of`, read from the first pages up to `SEARCH_PAGE_LIMIT`, with the search
  /// bounded to the as-of day. A match from a private source, an AI reply, a message of the burst itself or a match
  /// without a channel is dropped. A newer match is left out and its kind is recorded.
  async fn admit_slack(
    &self,
    material: &mut Material,
    query: &str,
    as_of: SlackTs,
    burst: &Burst,
  ) -> Result<()> {
    let dated = sources::dated_slack_query(query, as_of.utc_date()?)?;
    let mut admitted = 0;
    let mut page: u64 = 1;
    let mut pages: u64 = 1;
    while page <= pages.min(SEARCH_PAGE_LIMIT) {
      let (matches, total) = self.slack.search(&dated, page).await?;
      pages = total;
      for hit in &matches {
        if !sources::admit_slack_match(hit.get("channel")) {
          continue;
        }
        if sources::is_burst_message(hit, burst)? {
          continue;
        }
        let text = message::text(hit)?;
        if fixed_text::is_ai_reply(text) {
          continue;
        }
        if message::ts(hit)? > as_of {
          material.note_newer(SourceKind::SlackSearch);
          continue;
        }
        if admitted == MAX_SLACK_MATERIAL {
          continue;
        }
        admitted += 1;
        let user = hit
          .get("username")
          .and_then(Value::as_str)
          .context("Slack search match has no username")?;
        material.admit(Item {
          kind: SourceKind::SlackSearch,
          text: format!("{user}: {text}"),
          link: sources::link_of(hit.get("permalink").and_then(Value::as_str)),
          context_only: false,
          host: None,
        });
      }
      page += 1;
    }
    Ok(())
  }

  /// GitHub code and issue results of each org for `query`, read from the first pages up to `SEARCH_PAGE_LIMIT`. Issue
  /// search is bounded to the as-of day.
  async fn admit_github(
    &self,
    material: &mut Material,
    github: &GithubReader,
    query: &str,
    as_of: SlackTs,
    repos: &mut RepoFacts,
  ) -> Result<()> {
    let as_of_day = as_of.utc_date()?;
    for org in &self.orgs {
      for page in 1..=SEARCH_PAGE_LIMIT {
        let found = github.search_code(query, org, page).await?;
        for hit in found.hits {
          self.admit_github_hit(material, github, hit, as_of, repos).await?;
        }
        if !found.more {
          break;
        }
      }
      for page in 1..=SEARCH_PAGE_LIMIT {
        let found = github.search_issues(query, org, as_of_day, page).await?;
        for hit in found.hits {
          self.admit_github_hit(material, github, hit, as_of, repos).await?;
        }
        if !found.more {
          break;
        }
      }
    }
    Ok(())
  }

  /// The issues and pull requests a message links, from the orgs only.
  async fn admit_links(
    &self,
    material: &mut Material,
    github: &GithubReader,
    text: &str,
    as_of: SlackTs,
    repos: &mut RepoFacts,
  ) -> Result<()> {
    for (owner, repo, number) in linked_issues(text) {
      if !self.orgs.iter().any(|org| org.eq_ignore_ascii_case(&owner)) {
        continue;
      }
      if let Some(hit) = github.linked(&owner, &repo, number).await? {
        self.admit_github_hit(material, github, hit, as_of, repos).await?;
      }
    }
    Ok(())
  }

  /// Admits one GitHub result when its repository reads public or internal, and records a newer one by kind. A code
  /// result has no time of its own, so it is newer when its repository changed after the as-of time.
  async fn admit_github_hit(
    &self,
    material: &mut Material,
    github: &GithubReader,
    hit: Hit,
    as_of: SlackTs,
    repos: &mut RepoFacts,
  ) -> Result<()> {
    let repo_visibility = repos.visibility(github, &hit.full_name).await?;
    if !sources::admit_repository(hit.owner(), repo_visibility.as_deref(), &self.orgs) {
      return Ok(());
    }
    let newer = match hit.updated {
      Some(updated) => updated > as_of,
      None => repos.changed_since(github, &hit.full_name, as_of).await?,
    };
    if newer {
      material.note_newer(hit.kind);
      return Ok(());
    }
    material.admit(Item {
      kind: hit.kind,
      text: hit.text,
      link: hit.link,
      context_only: false,
      host: None,
    });
    Ok(())
  }

  /// The decision that hands the burst to the operator: the hand-over sentence in the burst's language, with no sources.
  fn handed_over(
    &self,
    reason: SkipReason,
    language: Language,
    started: Instant,
    newer_source_kinds: Vec<SourceKind>,
  ) -> Decision {
    Decision {
      kind: Kind::NeedsOperator,
      reply: Some(fixed_text::marked(&fixed_text::hand_over(language, &self.operator_name))),
      sources: Vec::new(),
      skip_reason: Some(reason),
      job_info_missing: false,
      newer_source_kinds,
      elapsed: started.elapsed(),
    }
  }

  fn call(&self, class: CallClass, timeout: Duration) -> ToolLessCall<'_> {
    ToolLessCall {
      cfg: self.backends.cfg,
      registry: Arc::clone(&self.backends.registry),
      base_env: self.backends.base_env,
      pool: Arc::clone(&self.backends.pool),
      class,
      timeout,
    }
  }

  fn probe(&self) -> ToolLessCall<'_> {
    self.call(CallClass::Probe, PROBE_TIMEOUT)
  }

  fn writer(&self) -> ToolLessCall<'_> {
    self.call(CallClass::Thread, WRITE_TIMEOUT)
  }
}

/// The operator's own preference note, read from the profile home when it exists.
fn read_preferences(home: &Path) -> Result<Option<String>> {
  match std::fs::read_to_string(home.join(SLACK_AUTO_REPLY_FILE_NAME)) {
    Ok(note) => Ok(Some(note)),
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error).context("read the operator's auto-reply preferences"),
  }
}
