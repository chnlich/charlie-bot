//! One pipeline run: a burst and an as-of time in, a decision out. The burst is named by its last message. Code reads the
//! message and runs the bot and external checks before any model call. The classifier proposes searches, code fetches the
//! sources the filters admit, the writer writes, and the checker verifies. Only the writer, which has read the sources,
//! finds that a message has no answer in them. A source reaches the writer only through the filters in `sources`.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::cli_host::CliHost;
use charliebot_agents::tool_less_pool::ToolLessCall;
use charliebot_core::config::{CallClass, CharlieBotConfig, GITHUB_USER_TOKEN_COMMAND_PATH};
use charliebot_core::github_rest::WEB_BASE;
use charliebot_core::home::SLACK_AUTO_REPLY_FILE_NAME;
use charliebot_core::ssh::SSH_PROGRAM;
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::Env;
use charliebot_tasks::land::write_credential::host_token;
use serde_json::Value;
use tokio::sync::Notify;

use super::audience::{self, Audience};
use super::burst_read::{self, Burst};
use super::calls::{self, Choice, ModelKind, OperatorName, Refused, Verdict};
use super::citations::{self, Names};
use super::decision::{Decision, Kind, SkipReason, Source, SourceKind};
use super::fixed_text::{self, Language, Unread};
use super::found_files::FoundFiles;
use super::github::{
  GITHUB_API_BASE, GithubReader, Hit, README, RepoFile, Repository, linked_issues, owner,
};
use super::job_source::{JobMaterial, JobSource, JobTime};
use super::material::{self, Item, Material, Newer, Rendered};
use super::message::{self, MessageRef};
use super::passages;
use super::reader::{Operator, SearchSort, SlackReader};
use super::sources::{self, SEARCH_PAGE_LIMIT};
use super::ts::SlackTs;
use crate::platforms::slack::config::{NAME, SlackConfig};
use crate::platforms::slack::slack_client::API_BASE;
use crate::platforms::slack::token::{TokenKind, token};

const CLASSIFY_TIMEOUT: Duration = Duration::from_secs(60);
const WRITE_TIMEOUT: Duration = Duration::from_secs(180);
/// The most public Slack matches one reply's material carries, over all its searches.
const MAX_SLACK_MATERIAL: usize = 10;
/// The most public Slack matches one search adds to a reply's material.
const MAX_SLACK_MATCHES: usize = 3;
/// The most issues and pull requests one search adds to a reply's material.
const MAX_ISSUE_MATCHES: usize = 3;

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
  /// The cron handler's decision, made on the burst as it stands now.
  Live,
  /// The backfill's decision, made as the job stood at the burst's last message.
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
    Self::open_with(
      &host.cfg,
      Arc::clone(&host.registry),
      &host.base_env.values,
      Arc::clone(&host.pool),
    )
    .await
  }

  /// A pipeline over the process's config, hooks, base environment and backend pool: the parts `open` reads from a host.
  pub async fn open_with(
    cfg: &'a CharlieBotConfig,
    registry: Arc<RuntimeHooks>,
    base_env: &'a Env,
    pool: Arc<BackendPool>,
  ) -> Result<Pipeline<'a>> {
    let slack_cfg = cfg.section::<SlackConfig>(NAME);
    let orgs = slack_cfg.auto_reply_orgs.clone();
    let github_token = if orgs.is_empty() {
      None
    } else {
      let command = cfg.github.user_token_command.as_deref().with_context(|| {
        format!(
          "{GITHUB_USER_TOKEN_COMMAND_PATH} is unset; slack.auto_reply_orgs needs it to read GitHub"
        )
      })?;
      Some(host_token(command).await?)
    };
    let reads = Reads {
      slack_api: registry.api_base_override(NAME).unwrap_or(API_BASE).to_string(),
      slack_token: token(&cfg.charliebot_home, TokenKind::User)?,
      github_api: registry.api_base_override("github").unwrap_or(GITHUB_API_BASE).to_string(),
      github_token,
      orgs,
      job_hosts: slack_cfg.auto_reply_job_hosts.clone(),
      job_ssh: SSH_PROGRAM.to_string(),
    };
    let operator_name = cfg
      .ui
      .user_name
      .clone()
      .context("ui.user_name is unset; the auto-reply names the operator in its fixed replies")?;
    let preferences = read_preferences(&cfg.charliebot_home)?;
    let backends = Backends { cfg, registry, base_env, pool };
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
  /// `timing` says. None when `reference` is a bot's post, which no decision is made for. `direct` says the
  /// channel is a direct message or a group direct message, whose thread bursts read the top level too.
  pub async fn decide(
    &self,
    reference: &MessageRef,
    as_of: SlackTs,
    timing: Timing,
    direct: bool,
  ) -> Result<Option<Decided>> {
    self.decide_with_notice(reference, as_of, timing, direct, None).await
  }

  pub(super) async fn decide_with_notice(
    &self,
    reference: &MessageRef,
    as_of: SlackTs,
    timing: Timing,
    direct: bool,
    reply_due: Option<&Notify>,
  ) -> Result<Option<Decided>> {
    let started = Instant::now();
    let Some(burst) = burst_read::read(&self.slack, reference, as_of, direct).await? else {
      return Ok(None);
    };
    let decision = self.decide_burst(&burst, as_of, timing, started, reply_due).await?;
    Ok(Some(Decided { burst, decision }))
  }

  /// The decision on a burst that has been read: the external check, the classifier, the job and
  /// other sources, the writer and the checker.
  async fn decide_burst(
    &self,
    burst: &Burst,
    as_of: SlackTs,
    timing: Timing,
    started: Instant,
    reply_due: Option<&Notify>,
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
    let mut material = conversation(burst, self.operator_id())?;
    let listed = self.listed_repositories().await?;
    let names = Names::of(&listed);
    let repositories: Vec<Repository> =
      listed.into_iter().filter(|repo| self.readable(repo)).collect();
    let choices: Vec<Choice<'_>> = repositories
      .iter()
      .map(|repo| Choice { name: &repo.full_name, description: &repo.description })
      .collect();
    let conversation = material.rendered()?;
    let place = place_of(&channel);
    let mut classified = calls::classify(
      &self.classifier(),
      self.operator_name(),
      &choices,
      &burst_text,
      &conversation,
      place,
    )
    .await?;
    if classified.kind == ModelKind::NoReply && classified.waiting_for.trim().is_empty() {
      // Silence is the small model's word alone unless the writer's model agrees: a sender who waits for the operator
      // is handed over, whatever the small model said.
      classified = calls::classify(
        &self.writer(),
        self.operator_name(),
        &choices,
        &burst_text,
        &conversation,
        place,
      )
      .await?;
    }
    match classified.kind {
      ModelKind::NoReply if classified.waiting_for.trim().is_empty() => {
        return Ok(Decision::silent(Kind::NoReply, SkipReason::NoReply, started.elapsed()));
      }
      ModelKind::Sensitive => {
        return Ok(Decision::silent(Kind::Sensitive, SkipReason::Sensitive, started.elapsed()));
      }
      // The classifier has read no source, so it cannot know that the operator alone can answer. A
      // sender who waits for the operator gets a reply, whatever class the model named.
      ModelKind::NoReply | ModelKind::NeedsOperator | ModelKind::Answer => {}
    }
    // Every decision from here on carries an answer or a handover.
    if let Some(reply_due) = reply_due {
      reply_due.notify_one();
    }
    // A message that needs a job's status or log reads the job source first, and the job items
    // join the other sources. With no job item, the other sources still answer, and the record
    // keeps `job_info_missing`.
    let jobs = if classified.needs_job_info {
      self.jobs.material(&burst_text, timing.job_time(burst.last.ts), as_of).await
    } else {
      JobMaterial::default()
    };
    let job_info_missing = classified.needs_job_info && jobs.items.is_empty();
    for item in jobs.items {
      material.admit(item);
    }

    let searches = sources::searches(&classified.search_words);
    self.admit_slack(&mut material, &searches, as_of, burst).await?;
    if let Some(github) = &self.github {
      // A name outside the list is no repository a colleague can open, so it is dropped like any
      // unreadable source.
      let picked: Vec<&str> = repositories
        .iter()
        .map(|repo| repo.full_name.as_str())
        .filter(|name| classified.repositories.iter().any(|picked| picked == name))
        .collect();
      let lookup = Lookup { github, readable: &repositories, picked, searches: &searches, as_of };
      self.admit_files(&mut material, &lookup).await?;
      self.admit_issues(&mut material, &lookup).await?;
      self.admit_links(&mut material, &lookup, &burst_text).await?;
    }
    let decision =
      self.answer(&burst_text, language, &material, &jobs.unread, &names, started).await?;
    Ok(Decision { job_info_missing, ..decision })
  }

  /// The decision on a message whose sources are read: the writer's reply when it rests on a source
  /// and the checker passes it, and the hand-over otherwise. A reply that goes out says which jobs
  /// of `unread` it could not read, and then the burst also waits for the operator.
  async fn answer(
    &self,
    message: &str,
    language: Language,
    material: &Material,
    unread: &[(String, Unread)],
    names: &Names,
    started: Instant,
  ) -> Result<Decision> {
    let newer = material.newer_kinds();
    let newer_rendered = material.newer_rendered();
    if !material.has_source() {
      // No source settles any part of the message, so the writer has nothing to write from, and the
      // burst goes to the operator.
      return Ok(self.handed_over(SkipReason::NeedsOperator, language, started, newer));
    }
    let rendered = material.rendered()?;
    // A draft that the checks refuse is written once more, with the reasons. A second refusal is a hand-over.
    let round =
      match self.draft_round(message, material, &rendered, &newer_rendered, names, None).await? {
        Round::Refused(refused) => {
          self
            .draft_round(message, material, &rendered, &newer_rendered, names, Some(&refused))
            .await?
        }
        round => round,
      };
    let (reply, sources, left_for_operator) = match round {
      Round::Passed { reply, sources, left_for_operator } => (reply, sources, left_for_operator),
      Round::Handed(reason) => return Ok(self.handed_over(reason, language, started, newer)),
      Round::Refused(_) => {
        return Ok(self.handed_over(SkipReason::CheckFailed, language, started, newer));
      }
    };
    let answered = Decision {
      kind: Kind::Answer,
      reply: Some(self.marked(&reply)),
      sources,
      skip_reason: None,
      job_info_missing: false,
      newer_source_kinds: newer,
      elapsed: started.elapsed(),
    };
    if !left_for_operator && unread.is_empty() {
      return Ok(answered);
    }
    // The answered part goes out, and the burst still waits for the operator.
    let mut lines = vec![reply];
    lines.extend(unread.iter().map(|(job, what)| fixed_text::job_unread(language, job, *what)));
    lines.push(fixed_text::rest_over(language, &self.operator_name));
    Ok(Decision {
      kind: Kind::NeedsOperator,
      reply: Some(self.marked(&lines.join("\n"))),
      skip_reason: Some(SkipReason::NeedsOperator),
      ..answered
    })
  }

  /// Writes one draft of the reply, from `refused` when it is given, and checks it: the sources it cites, the checker,
  /// and the citation check.
  async fn draft_round(
    &self,
    message: &str,
    material: &Material,
    rendered: &[Rendered],
    newer: &[Newer],
    names: &Names,
    refused: Option<&Refused>,
  ) -> Result<Round> {
    let draft = calls::write(
      &self.writer(),
      self.operator_name(),
      message,
      rendered,
      newer,
      self.preferences.as_deref(),
      refused,
    )
    .await?;
    let reply = draft.reply.trim();
    if reply.is_empty() {
      // The material does not answer the message: the writer gives no reply, and the burst goes to
      // the operator.
      return Ok(Round::Handed(SkipReason::NeedsOperator));
    }
    let sources = material.sources(&draft.used)?;
    if sources.is_empty() {
      // An answer rests on the material it cites. A reply that cites no citable source is a
      // hand-over.
      return Ok(Round::Handed(SkipReason::NeedsOperator));
    }
    let cited: Vec<Rendered> =
      rendered.iter().filter(|item| draft.used.contains(&item.n)).cloned().collect();
    let verdict = calls::check(&self.writer(), message, &cited, newer, reply).await?;
    let unsupported: Vec<&String> = verdict
      .facts
      .iter()
      .filter(|(_, source)| source.trim().is_empty())
      .map(|(fact, _)| fact)
      .collect();
    if !verdict.pass || !unsupported.is_empty() {
      tracing::info!(event = "slack_auto_reply_check_failed", failed = ?verdict.failed, unsupported = unsupported.len(), "the checker refused the draft");
      let reasons = checker_reasons(&verdict, &unsupported);
      return Ok(Round::Refused(Refused { draft: reply.to_string(), reasons }));
    }
    let shared = material.shared_texts(&draft.used)?;
    if let Some(refusal) =
      citations::refusal(self.github.as_ref(), names, &self.orgs, reply, &sources, &shared).await?
    {
      tracing::info!(
        event = "slack_auto_reply_citation_refused",
        refusal,
        "the draft names or cites what colleagues cannot open or read as current"
      );
      let reasons = vec![refusal.to_string()];
      return Ok(Round::Refused(Refused { draft: reply.to_string(), reasons }));
    }
    Ok(Round::Passed {
      reply: reply.to_string(),
      sources,
      left_for_operator: draft.left_for_operator,
    })
  }

  /// Who can read the burst. A conversation shared outside the company is external without a user
  /// read. Otherwise the asker decides: a guest or a user of another team is external. Only then
  /// does the conversation's own audience stand.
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

  /// Public Slack matches of each search as of `as_of`, bounded to the as-of day. Each search adds
  /// `MAX_SLACK_MATCHES` and reads up to `SEARCH_PAGE_LIMIT` pages to find them. A match from a
  /// private source, an AI reply, a message of the burst itself, a match without a channel, a post
  /// without text or a repeat is dropped. A newer match is left out and its kind is recorded.
  async fn admit_slack(
    &self,
    material: &mut Material,
    searches: &[String],
    as_of: SlackTs,
    burst: &Burst,
  ) -> Result<()> {
    let mut seen = HashSet::new();
    let mut slack_total = 0;
    for search in searches {
      let dated = sources::dated_slack_query(search, as_of.utc_date()?)?;
      let mut admitted = 0;
      let mut page: u64 = 1;
      let mut pages: u64 = 1;
      while admitted < MAX_SLACK_MATCHES
        && slack_total < MAX_SLACK_MATERIAL
        && page <= pages.min(SEARCH_PAGE_LIMIT)
      {
        let (matches, total) = self.slack.search(&dated, SearchSort::Score, page).await?;
        pages = total;
        for hit in &matches {
          if !sources::admit_slack_match(hit.get("channel"))
            || sources::is_burst_message(hit, burst)?
          {
            continue;
          }
          let text = message::text(hit)?;
          if fixed_text::is_ai_reply(text) || text.trim().is_empty() {
            continue;
          }
          let time = message::ts(hit)?;
          if time > as_of {
            // The hint names the newer post but not its text: the reply answers as of the burst's
            // time, and a newer post's words must not reach the models.
            let user = hit.get("username").and_then(Value::as_str).unwrap_or("?");
            let link = hit.get("permalink").and_then(Value::as_str).unwrap_or("");
            let hint = format!("{user} {link}");
            material.note_newer(SourceKind::SlackSearch, hint.trim());
            continue;
          }
          let link = sources::link_of(hit.get("permalink").and_then(Value::as_str));
          if admitted == MAX_SLACK_MATCHES
            || slack_total == MAX_SLACK_MATERIAL
            || !seen.insert(link.clone())
          {
            continue;
          }
          admitted += 1;
          slack_total += 1;
          let user = hit
            .get("username")
            .and_then(Value::as_str)
            .context("Slack search match has no username")?;
          material.admit(Item {
            kind: SourceKind::SlackSearch,
            text: format!("{user}: {text}"),
            link,
            time,
            context_only: false,
            host: None,
          });
        }
        page += 1;
      }
    }
    Ok(())
  }

  /// The README of each picked repository and the files that the searches single out, each read as
  /// it stood at the as-of time and cut to the passages the searches are about. A file that did not
  /// exist yet is left out and its kind is recorded.
  async fn admit_files(&self, material: &mut Material, lookup: &Lookup<'_>) -> Result<()> {
    let mut found = FoundFiles::default();
    for full_name in &lookup.picked {
      found.add(vec![RepoFile { full_name: full_name.to_string(), path: README.to_string() }]);
    }
    for scope in self.scopes(lookup) {
      for search in lookup.searches {
        let files = lookup.github.search_code(search, &scope).await?;
        found.add(files.into_iter().filter(|file| lookup.reads(&file.full_name)).collect());
      }
    }
    for file in found.best() {
      let commit = lookup.github.commit_at(&file.full_name, lookup.as_of).await?;
      let text = match &commit {
        Some(commit) => lookup.github.file_at(&file, commit).await?,
        None => None,
      };
      let (Some(commit), Some(text)) = (commit, text) else {
        material.note_newer(SourceKind::GithubCode, &format!("{} {}", file.full_name, file.path));
        continue;
      };
      let RepoFile { full_name, path } = &file;
      let head = format!("{full_name} {path}\n");
      let budget = material::limit(SourceKind::GithubCode) - head.chars().count();
      // A README says what its repository is, also when it holds none of the words.
      let passages = passages::of(&text, lookup.searches, budget)
        .or_else(|| (path == README).then(|| text.chars().take(budget).collect()));
      if let Some(passages) = passages {
        material.admit(Item {
          kind: SourceKind::GithubCode,
          text: format!("{head}{passages}"),
          link: Some(format!("{WEB_BASE}{full_name}/blob/{commit}/{path}")),
          time: lookup.as_of,
          context_only: false,
          host: None,
        });
      }
    }
    Ok(())
  }

  /// The issues and pull requests that each search finds, up to `MAX_ISSUE_MATCHES` for one search.
  async fn admit_issues(&self, material: &mut Material, lookup: &Lookup<'_>) -> Result<()> {
    let as_of_day = lookup.as_of.utc_date()?;
    let mut seen = HashSet::new();
    for scope in self.scopes(lookup) {
      for search in lookup.searches {
        let mut admitted = 0;
        for hit in lookup.github.search_issues(search, &scope, as_of_day).await? {
          if admitted == MAX_ISSUE_MATCHES {
            break;
          }
          if seen.insert(hit.link.clone()) && admit_issue(material, lookup, hit) {
            admitted += 1;
          }
        }
      }
    }
    Ok(())
  }

  /// The issues and pull requests a message links, from the orgs only.
  async fn admit_links(
    &self,
    material: &mut Material,
    lookup: &Lookup<'_>,
    text: &str,
  ) -> Result<()> {
    for (owner, repo, number) in linked_issues(text) {
      if !self.orgs.iter().any(|org| org.eq_ignore_ascii_case(&owner)) {
        continue;
      }
      if let Some(hit) = lookup.github.linked(&owner, &repo, number).await? {
        admit_issue(material, lookup, hit);
      }
    }
    Ok(())
  }

  /// The search qualifiers: the picked repositories, or each org when none is picked.
  fn scopes(&self, lookup: &Lookup<'_>) -> Vec<String> {
    if lookup.picked.is_empty() {
      return self.orgs.iter().map(|org| format!("org:{org}")).collect();
    }
    let picked: Vec<String> = lookup.picked.iter().map(|name| format!("repo:{name}")).collect();
    vec![picked.join(" ")]
  }

  /// Every repository of the orgs, archived ones too: the reply may name none that a colleague cannot open.
  async fn listed_repositories(&self) -> Result<Vec<Repository>> {
    let mut listed = Vec::new();
    if let Some(github) = &self.github {
      for org in &self.orgs {
        listed.extend(github.repositories(org).await?);
      }
    }
    Ok(listed)
  }

  /// Whether the classifier and the sources may read `repo`: public or internal in an org that is read.
  fn readable(&self, repo: &Repository) -> bool {
    sources::admit_repository(owner(&repo.full_name), repo.visibility.as_deref(), &self.orgs)
  }

  /// The decision that hands the burst to the operator: the hand-over sentence in the burst's
  /// language, with no sources.
  fn handed_over(
    &self,
    reason: SkipReason,
    language: Language,
    started: Instant,
    newer_source_kinds: Vec<SourceKind>,
  ) -> Decision {
    Decision {
      kind: Kind::NeedsOperator,
      reply: Some(self.marked(&fixed_text::hand_over(language, &self.operator_name))),
      sources: Vec::new(),
      skip_reason: Some(reason),
      job_info_missing: false,
      newer_source_kinds,
      elapsed: started.elapsed(),
    }
  }

  /// The operator's name from `ui.user_name`, as replies state it.
  pub fn operator_display_name(&self) -> &str {
    &self.operator_name
  }

  fn marked(&self, text: &str) -> String {
    fixed_text::marked(text, &self.operator_name)
  }

  fn operator_name(&self) -> OperatorName<'_> {
    OperatorName { name: &self.operator_name, user_id: &self.operator.user_id }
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

  fn classifier(&self) -> ToolLessCall<'_> {
    self.call(CallClass::ColdRead, CLASSIFY_TIMEOUT)
  }

  fn writer(&self) -> ToolLessCall<'_> {
    self.call(CallClass::Thread, WRITE_TIMEOUT)
  }
}

/// What one decision looks up on GitHub: the repositories it may read, the ones the classifier
/// picked, the searches, and the time the sources are read at.
struct Lookup<'a> {
  github: &'a GithubReader,
  readable: &'a [Repository],
  picked: Vec<&'a str>,
  searches: &'a [String],
  as_of: SlackTs,
}

impl Lookup<'_> {
  fn reads(&self, full_name: &str) -> bool {
    self.readable.iter().any(|repo| repo.full_name.eq_ignore_ascii_case(full_name))
  }
}

/// One writing of the reply and its checks.
enum Round {
  /// The reply passed the checks. `left_for_operator` says that a part of the message still waits for the operator.
  Passed { reply: String, sources: Vec<Source>, left_for_operator: bool },
  /// The material gives no answer, or the reply cites no source: a hand-over.
  Handed(SkipReason),
  /// The checker or the citation check refused the draft, and the reasons go to the writer.
  Refused(Refused),
}

/// The reasons that a checker refusal gives the writer: the checker's failed rules, and each fact that no words of the
/// material state. A refusal that names neither still gives one reason.
fn checker_reasons(verdict: &Verdict, unsupported: &[&String]) -> Vec<String> {
  let mut reasons: Vec<String> =
    verdict.failed.iter().map(|rule| format!("the checker failed its rule {rule}")).collect();
  reasons.extend(
    unsupported.iter().map(|fact| format!("no words of the material state this fact: {fact}")),
  );
  if reasons.is_empty() {
    reasons.push("the checker did not pass the draft".to_string());
  }
  reasons
}

/// Admits one issue or pull request when its repository is readable, and records a newer one by
/// kind. Says whether it was admitted.
fn admit_issue(material: &mut Material, lookup: &Lookup<'_>, hit: Hit) -> bool {
  if !lookup.reads(&hit.full_name) {
    return false;
  }
  if hit.updated > lookup.as_of {
    material.note_newer(hit.kind, hit.link.as_deref().unwrap_or(hit.text.as_str()));
    return false;
  }
  material.admit(Item {
    kind: hit.kind,
    text: hit.text,
    link: hit.link,
    time: hit.updated,
    context_only: false,
    host: None,
  });
  true
}

/// Where the burst's messages were sent, as the classifier reads it: a direct message with the operator, a group
/// direct message, or a channel.
fn place_of(channel: &Value) -> &'static str {
  if channel.get("is_im").and_then(Value::as_bool) == Some(true) {
    "dm"
  } else if channel.get("is_mpim").and_then(Value::as_bool) == Some(true) {
    "group_dm"
  } else {
    "channel"
  }
}

/// The messages of the burst's conversation as the first items of its material. The operator's own posts are labelled
/// `operator`, so the models read them as the operator's words. An AI reply in the operator's name is not the
/// operator's word, and keeps the sender's id.
fn conversation(burst: &Burst, operator: &str) -> Result<Material> {
  let mut material = Material::default();
  for (time, conversation_message) in &burst.context {
    let text = message::text(conversation_message)?;
    let ai_reply = fixed_text::is_ai_reply(text);
    let speaker = if message::user(conversation_message) == Some(operator) && !ai_reply {
      "operator"
    } else {
      message::speaker(conversation_message)?
    };
    material.admit(Item {
      kind: SourceKind::Conversation,
      text: format!("{speaker}: {text}"),
      link: None,
      time: *time,
      context_only: ai_reply,
      host: None,
    });
  }
  Ok(material)
}

/// The operator's own preference note, read from the profile home when it exists.
fn read_preferences(home: &Path) -> Result<Option<String>> {
  match std::fs::read_to_string(home.join(SLACK_AUTO_REPLY_FILE_NAME)) {
    Ok(note) => Ok(Some(note)),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error).context("read the operator's auto-reply preferences"),
  }
}
