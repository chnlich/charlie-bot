//! The server's hold on `config.star`. A changed file is taken only after the whole startup check passes; until then
//! every reader keeps the previous configuration, and the owner is told once by Slack DM and in the CharlieBot Manager
//! session. A home on `config.yaml` is left alone until a `config.star` appears.

mod check;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use charliebot_core::config::source::{CONFIG_FILENAME, evaluate_config_text};
use charliebot_core::config::{CharlieBotConfig, gate};
use charliebot_core::event_types::CONFIG_RELOAD_FAILED_EVENT;
use charliebot_core::hot_reload::HotReload;
use charliebot_core::paths;
use charliebot_core::repo_root::RepoRoot;
use charliebot_services::hooks::OwnerDmFn;
use charliebot_services::{FeatureContext, RuntimeHooks};
use charliebot_tasks::task_runtime::TaskRuntime;

use crate::state::AppState;

pub use check::{Refusal, checks_at_start, mask_for_star_home, preflight_checks};
use check::{mask, missing, star_path};

/// How often the file's state is read. It is also the longest a new valid version waits to be taken.
const POLL: Duration = Duration::from_secs(2);
/// How often a refused version is checked again.
const RECHECK: Duration = Duration::from_secs(60);
/// How often a notice that found no Manager session, or failed to post, is posted again.
const REPOST: Duration = Duration::from_secs(10);
/// How long a file must be still before its refusal is told, so a half-written file is never told.
const STILL: Duration = Duration::from_secs(10);

/// Hold the home's `config.star` for this process and take the file as it is, when the home has one. The server start
/// then checks what it took, and a failure stops the start. Returns the text taken.
pub fn hold_at_start(home: &Path) -> Result<Option<String>, String> {
  gate::hold(home);
  let path = star_path(home);
  if matches!(path.try_exists(), Ok(false)) {
    return Ok(None);
  }
  let text = std::fs::read_to_string(&path)
    .map_err(|error| format!("{}: {error}", paths::display(&path)))?;
  let document = evaluate_config_text(&path, text.clone()).map_err(|error| mask(home, error.0))?;
  gate::accept(home, document);
  Ok(Some(text))
}

/// Run `load` behind [`hold_at_start`], and return the text taken beside what it loaded.
pub fn load_held<T>(
  load: impl FnOnce() -> Result<T, String>,
) -> Result<(T, Option<String>), String> {
  let home = charliebot_core::home::charliebot_home_dir().map_err(|error| error.to_string())?;
  let taken = hold_at_start(&home)?;
  let loaded = load().map_err(|error| match taken {
    Some(_) => mask(&home, error),
    None => error,
  })?;
  Ok((loaded, taken))
}

/// Watch the configuration of the started server, which took `taken` at its start.
pub fn start(
  cfg: &CharlieBotConfig,
  repo_root: &RepoRoot,
  state: &AppState,
  taken: Option<String>,
) {
  let registry = Arc::clone(&state.features.hooks);
  let send_dm = registry.owner_dm_sender().map_err(|error| format!("{error:#}"));
  let (watcher, notices) = Watcher::new(
    cfg.charliebot_home.clone(),
    repo_root.path().to_path_buf(),
    std::env::var_os("PATH"),
    registry,
    Arc::clone(&state.features.config),
    taken,
    Instant::now(),
  );
  let tasks = Arc::clone(&state.handles.get().tasks);
  spawn(watcher, Outbox::new(Arc::clone(&state.features), tasks, send_dm), notices);
}

/// The state of a file that a write changes.
type Stamp = (i64, i64, u64, u64);

fn stamp(path: &Path) -> Option<(Stamp, Option<SystemTime>)> {
  let metadata = std::fs::metadata(path).ok()?;
  let stamp = (metadata.mtime(), metadata.mtime_nsec(), metadata.size(), metadata.ino());
  Some((stamp, metadata.modified().ok()))
}

/// One message to the owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice(pub String);

pub struct Watcher {
  home: PathBuf,
  repo_root: PathBuf,
  search_path: Option<OsString>,
  registry: Arc<RuntimeHooks>,
  config: Arc<HotReload<CharlieBotConfig>>,
  /// The text in use, or `None` while the configuration is `config.yaml`.
  taken: Option<String>,
  /// The file state of the last check, with when it was first seen. `None` is an absent file.
  seen: (Option<Stamp>, Instant),
  checked: Instant,
  /// Why the file as it is now is not in use.
  refused: Option<String>,
  /// The errors already told since a version was last taken.
  told: HashSet<String>,
  unused_yaml_told: bool,
}

impl Watcher {
  /// The watcher of a start that took `taken`, with the notices that the start owes.
  pub fn new(
    home: PathBuf,
    repo_root: PathBuf,
    search_path: Option<OsString>,
    registry: Arc<RuntimeHooks>,
    config: Arc<HotReload<CharlieBotConfig>>,
    taken: Option<String>,
    now: Instant,
  ) -> (Watcher, Vec<Notice>) {
    let path = star_path(&home);
    let mut watcher = Watcher {
      home,
      repo_root,
      search_path,
      registry,
      config,
      taken,
      // The first look compares the file with the text the start took.
      seen: (None, now),
      checked: now,
      refused: None,
      told: HashSet::new(),
      unused_yaml_told: false,
    };
    let mut notices = Vec::new();
    if let Some(text) = &watcher.taken {
      // The start took this text a moment ago, so it evaluates again.
      let lacking = match evaluate_config_text(&path, text.clone()) {
        Ok(document) => missing(&watcher.home, &document, watcher.search_path.as_deref()),
        Err(error) => vec![error.0],
      };
      if !lacking.is_empty() {
        let lacking = mask(&watcher.home, lacking.join("\n"));
        tracing::warn!(path = %paths::display(&path), error = %lacking, "config_star_incomplete");
        notices.push(Notice(format!(
          "config.star is in use, but something it names is missing, so what needs it will not work:\n{lacking}\nAdd \
           what is missing, or repair {}.",
          paths::display(&path)
        )));
      }
    }
    watcher.tell_unused_yaml(&mut notices);
    (watcher, notices)
  }

  /// One look at the files at `now`, `wall` on the file system's clock. It reads and checks files, so it runs off the
  /// async threads.
  pub fn look(&mut self, now: Instant, wall: SystemTime) -> Vec<Notice> {
    let path = star_path(&self.home);
    let current = stamp(&path);
    let file = current.map(|(stamp, _)| stamp);
    let moved = file != self.seen.0;
    if moved {
      self.seen = (file, now);
    }
    let mut notices = Vec::new();
    let still = now.duration_since(self.seen.1) >= STILL
      || current
        .and_then(|(_, modified)| wall.duration_since(modified?).ok())
        .is_some_and(|age| age >= STILL);
    match file {
      None => self.look_at_absent(now, moved),
      Some(_) => {
        let due = moved
          || now.duration_since(self.checked) >= RECHECK
          || (still && self.refused.as_ref().is_some_and(|error| !self.told.contains(error)));
        if due {
          self.checked = now;
          self.check_file(&path);
        }
      }
    }
    if let Some(error) = &self.refused
      && still
      && !self.told.contains(error)
    {
      let kept = "config.star is not in effect: the server keeps the previous configuration.";
      notices.push(Notice(format!("{kept}\n{error}")));
      self.told.insert(error.clone());
    }
    self.tell_unused_yaml(&mut notices);
    notices
  }

  /// A home whose `config.star` is gone goes back to `config.yaml` when it has one. The file must be absent at two
  /// looks, so a save that replaces it through a moment of absence changes nothing.
  fn look_at_absent(&mut self, now: Instant, moved: bool) {
    if moved {
      return;
    }
    if self.taken.is_none() {
      self.refused = None;
      self.told.clear();
      return;
    }
    let path = paths::display(&star_path(&self.home));
    if self.home.join(CONFIG_FILENAME).exists() {
      tracing::info!(path = %path, "config_star_removed");
      gate::release(&self.home);
      self.taken = None;
      self.refused = None;
      self.told.clear();
      self.reload();
    } else if self.refused.is_none() {
      self.refuse(format!("{path}: the file is missing"));
      self.checked = now;
    }
  }

  fn check_file(&mut self, path: &Path) {
    let text = match std::fs::read_to_string(path) {
      Ok(text) => text,
      Err(error) => return self.refuse(format!("{}: {error}", paths::display(path))),
    };
    if self.taken.as_ref() == Some(&text) {
      // Back to the version in use.
      self.refused = None;
      self.told.clear();
      return;
    }
    let checked =
      evaluate_config_text(path, text.clone()).map_err(|error| error.0).and_then(|document| {
        check::check_document(&self.registry, &self.repo_root, &self.home, &document)?;
        let lacking = missing(&self.home, &document, self.search_path.as_deref());
        if lacking.is_empty() { Ok(document) } else { Err(lacking.join("\n")) }
      });
    match checked {
      Ok(document) => {
        gate::accept(&self.home, document);
        self.taken = Some(text);
        self.refused = None;
        self.told.clear();
        tracing::info!(path = %paths::display(path), "config_star_taken");
        self.reload();
      }
      Err(error) => self.refuse(error),
    }
  }

  fn refuse(&mut self, error: String) {
    let error = mask(&self.home, error);
    if self.refused.as_ref() != Some(&error) {
      tracing::warn!(path = %paths::display(&star_path(&self.home)), error = %error, "config_star_refused");
    }
    self.refused = Some(error);
  }

  /// Load the configuration now, so what a load installs follows without a request.
  fn reload(&self) {
    if let Err(error) = self.config.get() {
      tracing::error!(error = %error, "{CONFIG_RELOAD_FAILED_EVENT}");
    }
  }

  /// Say once that `config.yaml` is unused while both files exist.
  fn tell_unused_yaml(&mut self, notices: &mut Vec<Notice>) {
    let yaml = self.home.join(CONFIG_FILENAME);
    let both = yaml.exists() && star_path(&self.home).exists();
    if !both {
      self.unused_yaml_told = false;
    } else if !self.unused_yaml_told && self.taken.is_some() {
      self.unused_yaml_told = true;
      notices.push(Notice(format!(
        "{} is unused: config.star is the configuration. Remove config.yaml, so nobody edits it by mistake.",
        paths::display(&yaml)
      )));
    }
  }
}

/// Where the notices go: one DM each, and one error each in the CharlieBot Manager session. A DM that fails is
/// logged. A session post that fails, or finds no Manager session yet, is tried again.
pub struct Outbox {
  features: Arc<FeatureContext>,
  tasks: Arc<TaskRuntime>,
  send_dm: Result<OwnerDmFn, String>,
  unposted: Vec<(String, Notice)>,
}

impl Outbox {
  pub fn new(
    features: Arc<FeatureContext>,
    tasks: Arc<TaskRuntime>,
    send_dm: Result<OwnerDmFn, String>,
  ) -> Outbox {
    Outbox { features, tasks, send_dm, unposted: Vec::new() }
  }

  /// Send the DM of each new notice, then post what waits for the session.
  pub async fn deliver(&mut self, notices: Vec<Notice>) {
    for notice in notices {
      let sent = match &self.send_dm {
        Ok(send) => send(&self.features, &notice.0).await.map_err(|error| format!("{error:#}")),
        Err(error) => Err(error.clone()),
      };
      if let Err(error) = sent {
        tracing::warn!(error = %error, "config_notice_dm_failed");
      }
      let input_id = format!(
        "config-notice:{}",
        charliebot_store::metadata::UtcDateTime::now().to_isoformat_text()
      );
      self.unposted.push((input_id, notice));
    }
    let new = !self.unposted.is_empty();
    self.post().await;
    if new && !self.unposted.is_empty() {
      tracing::warn!(waiting = self.unposted.len(), "config_notice_waits_for_manager_session");
    }
  }

  async fn post(&mut self) {
    let mut waiting = Vec::new();
    for (input_id, notice) in std::mem::take(&mut self.unposted) {
      match charliebot_cron::post_to_default_manager(&self.tasks, &input_id, &notice.0).await {
        Ok(true) => {}
        Ok(false) => waiting.push((input_id, notice)),
        Err(error) => {
          tracing::error!(error = %format!("{error:#}"), "config_notice_post_failed");
          waiting.push((input_id, notice));
        }
      }
    }
    self.unposted = waiting;
  }
}

/// Look at the files every [`POLL`] for as long as the server runs.
pub fn spawn(mut watcher: Watcher, mut outbox: Outbox, at_start: Vec<Notice>) {
  tokio::spawn(async move {
    outbox.deliver(at_start).await;
    let mut posted = Instant::now();
    loop {
      tokio::time::sleep(POLL).await;
      let (returned, notices) = tokio::task::spawn_blocking(move || {
        let notices = watcher.look(Instant::now(), SystemTime::now());
        (watcher, notices)
      })
      .await
      .expect("the config check does not panic");
      watcher = returned;
      if !notices.is_empty() || posted.elapsed() >= REPOST {
        posted = Instant::now();
        outbox.deliver(notices).await;
      }
    }
  });
}
