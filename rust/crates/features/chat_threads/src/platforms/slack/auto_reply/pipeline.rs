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
use charliebot_core::config::{CallClass, CharlieBotConfig};
use charliebot_core::home::SLACK_AUTO_REPLY_FILE_NAME;
use charliebot_core::ssh::SSH_PROGRAM;
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::Env;
use charliebot_tasks::land::write_credential::host_token;
use serde_json::Value;

use super::audience::{self, Audience};
use super::burst_read::{self, Burst};
use super::calls::{self, Choice, ModelKind, OperatorName};
use super::citations::{self, Names};
use super::decision::{Decision, Kind, SkipReason, SourceKind};
use super::fixed_text::{self, Language};
use super::found_files::FoundFiles;
use super::github::{
  GITHUB_API_BASE, GithubReader, Hit, README, RepoFile, Repository, linked_issues, owner,
};
use super::job_source::{JobSource, JobTime};
use super::material::{self, Item, Material, Rendered};
use super::message::{self, MessageRef};
use super::passages;
use super::reader::{Operator, SearchSort, SlackReader};
use super::sources::{self, SEARCH_PAGE_LIMIT};
use super::ts::SlackTs;
use crate::platforms::slack::config::{NAME, SlackConfig};
use crate::platforms::slack::slack_client::API_BASE;
use crate::platforms::slack::token::{TokenKind, token};

const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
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
      let command = cfg.github.user_token_command.as_deref().context(
        "github.user_token_command is unset; slack.auto_reply_orgs needs it to read GitHub",
      )?;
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

  /// The decision on a burst that has been read: the external check, the classifier, the job and
  /// other sources, the writer and the checker.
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
    let mut material = conversation(burst)?;
    let listed = self.listed_repositories().await?;
    let names = Names::of(&listed);
    let repositories: Vec<Repository> =
      listed.into_iter().filter(|repo| self.readable(repo)).collect();
    let choices: Vec<Choice<'_>> = repositories
      .iter()
      .map(|repo| Choice { name: &repo.full_name, description: &repo.description })
      .collect();
    let conversation = material.rendered()?;
    let mut classified =
      calls::classify(&self.probe(), self.operator_name(), &choices, &burst_text, &conversation)
        .await?;
    if classified.kind == ModelKind::NoReply && classified.waiting_for.trim().is_empty() {
      // Silence is the small model's word alone unless the writer's model agrees: a sender who waits for the operator
      // is handed over, whatever the small model said.
      classified =
        calls::classify(&self.writer(), self.operator_name(), &choices, &burst_text, &conversation)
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
    // A message that needs a job's status or log reads the job source first, and the job items
    // join the other sources. With no job item, the other sources still answer, and the record
    // keeps `job_info_missing`.
    let job_items = if classified.needs_job_info {
      self.jobs.material(&burst_text, timing.job_time(burst.last.ts), as_of).await
    } else {
      Vec::new()
    };
    let job_info_missing = classified.needs_job_info && job_items.is_empty();
    for item in job_items {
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
    let decision = self.answer(&burst_text, language, &material, &names, started).await?;
    Ok(Decision { job_info_missing, ..decision })
  }

  /// The decision on a message whose sources are read: the writer's reply when it rests on a source
  /// and the checker passes it, and the hand-over otherwise.
  async fn answer(
    &self,
    message: &str,
    language: Language,
    material: &Material,
    names: &Names,
    started: Instant,
  ) -> Result<Decision> {
    let newer = material.newer_kinds();
    if !material.has_source() {
      // No source settles any part of the message, so the writer has nothing to write from, and the
      // burst goes to the operator.
      return Ok(self.handed_over(SkipReason::NeedsOperator, language, started, newer));
    }
    let rendered = material.rendered()?;
    let preferences = self.preferences.as_deref();
    let draft =
      calls::write(&self.writer(), self.operator_name(), message, &rendered, preferences).await?;
    let reply = draft.reply.trim();
    if reply.is_empty() {
      // The material does not answer the message: the writer gives no reply, and the burst goes to
      // the operator.
      return Ok(self.handed_over(SkipReason::NeedsOperator, language, started, newer));
    }
    let sources = material.sources(&draft.used)?;
    if sources.is_empty() {
      // An answer rests on the material it cites. A reply that cites no citable source is a
      // hand-over.
      return Ok(self.handed_over(SkipReason::NeedsOperator, language, started, newer));
    }
    let cited: Vec<Rendered> =
      rendered.into_iter().filter(|item| draft.used.contains(&item.n)).collect();
    let verdict = calls::check(&self.writer(), message, &cited, reply).await?;
    let unsupported = verdict.facts.values().filter(|source| source.trim().is_empty()).count();
    if !verdict.pass || unsupported > 0 {
      tracing::info!(event = "slack_auto_reply_check_failed", failed = ?verdict.failed, unsupported, "the checker refused the draft");
      return Ok(self.handed_over(SkipReason::CheckFailed, language, started, newer));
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
      return Ok(self.handed_over(SkipReason::CheckFailed, language, started, newer));
    }
    let answered = Decision {
      kind: Kind::Answer,
      reply: Some(fixed_text::marked(reply)),
      sources,
      skip_reason: None,
      job_info_missing: false,
      newer_source_kinds: newer,
      elapsed: started.elapsed(),
    };
    if !draft.left_for_operator {
      return Ok(answered);
    }
    // The answered part goes out, and the burst still waits for the operator.
    let rest = fixed_text::rest_over(language, &self.operator_name);
    Ok(Decision {
      kind: Kind::NeedsOperator,
      reply: Some(fixed_text::marked(&format!("{reply}\n{rest}"))),
      skip_reason: Some(SkipReason::NeedsOperator),
      ..answered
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
            material.note_newer(SourceKind::SlackSearch);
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
        material.note_newer(SourceKind::GithubCode);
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
          link: Some(format!("https://github.com/{full_name}/blob/{commit}/{path}")),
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
      reply: Some(fixed_text::marked(&fixed_text::hand_over(language, &self.operator_name))),
      sources: Vec::new(),
      skip_reason: Some(reason),
      job_info_missing: false,
      newer_source_kinds,
      elapsed: started.elapsed(),
    }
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

  fn probe(&self) -> ToolLessCall<'_> {
    self.call(CallClass::Probe, PROBE_TIMEOUT)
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

/// Admits one issue or pull request when its repository is readable, and records a newer one by
/// kind. Says whether it was admitted.
fn admit_issue(material: &mut Material, lookup: &Lookup<'_>, hit: Hit) -> bool {
  if !lookup.reads(&hit.full_name) {
    return false;
  }
  if hit.updated > lookup.as_of {
    material.note_newer(hit.kind);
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

/// The messages of the burst's conversation as the first items of its material.
fn conversation(burst: &Burst) -> Result<Material> {
  let mut material = Material::default();
  for (time, conversation_message) in &burst.context {
    let text = message::text(conversation_message)?;
    material.admit(Item {
      kind: SourceKind::Conversation,
      text: format!("{}: {text}", message::speaker(conversation_message)?),
      link: None,
      time: *time,
      context_only: fixed_text::is_ai_reply(text),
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
