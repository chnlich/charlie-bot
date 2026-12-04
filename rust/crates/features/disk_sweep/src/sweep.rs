use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::git::GIT_DIR_NAME;
use charliebot_core::{event_types, paths, proc_identity};
use charliebot_registry::worktree_removal::{WorktreeRemoval, WorktreeRemovalFn};
use charliebot_store::chat_events::{self, LineRule, LogReadError};
use charliebot_store::layout;
use charliebot_store::metadata::{MetadataReadError, TaskSpec, read_metadata_object};
use charliebot_store::run_records::{RUN_METADATA_NAME, RunRecord, read_run_record_file};
use chrono::{DateTime, Utc};
use serde_json::Value;
use walkdir::{DirEntry, WalkDir};

use crate::config::{self, DiskSweepConfig};
use crate::{archive, git, linked, process, references, standing};

const CLOSED_WORKTREE_DAYS: i64 = 3;
const KEPT_WORKTREE_DAYS: i64 = 14;
const SCRATCH_DAYS: i64 = 14;

#[derive(Clone, Debug)]
pub struct SweepRoots {
  pub worktree_root: PathBuf,
  pub scratch_root: PathBuf,
  pub sessions_root: PathBuf,
  pub proc_root: PathBuf,
  /// The `disk_sweep:` section: its standing classes, and its `reference_command`, which runs once per scan.
  pub disk_sweep: DiskSweepConfig,
}

impl SweepRoots {
  pub fn from_config(cfg: &CharlieBotConfig) -> Self {
    Self {
      worktree_root: PathBuf::from(&cfg.paths.worktree_dir),
      scratch_root: PathBuf::from(&cfg.paths.scratch_dir),
      sessions_root: cfg.sessions_dir(),
      proc_root: PathBuf::from(proc_identity::PROC_ROOT),
      disk_sweep: cfg.section::<DiskSweepConfig>(config::NAME).clone(),
    }
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SweepKind {
  Worktree,
  Scratch,
}

impl SweepKind {
  fn as_str(self) -> &'static str {
    match self {
      Self::Worktree => "worktree",
      Self::Scratch => "scratch",
    }
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SweepAction {
  Skip,
  Delete,
  ArchiveDelete,
}

impl SweepAction {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Skip => "skip",
      Self::Delete => "delete",
      Self::ArchiveDelete => "archive+delete",
    }
  }
}

/// What a sweep does with the rows it selects: `List` reports them, `Apply` removes or archives them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SweepMode {
  List,
  Apply,
}

#[derive(Clone, Debug)]
pub struct SweepRow {
  pub kind: SweepKind,
  pub path: PathBuf,
  pub freed_bytes: u64,
  pub action: SweepAction,
  pub reason: String,
  owner_run: Option<RunRecord>,
}

impl SweepRow {
  pub fn to_tsv(&self) -> String {
    [
      self.kind.as_str().to_string(),
      paths::display(&self.path),
      self.freed_bytes.to_string(),
      self.action.as_str().to_string(),
      self.reason.clone(),
    ]
    .iter()
    .map(|field| field.replace(['\t', '\r', '\n'], " "))
    .collect::<Vec<_>>()
    .join("\t")
  }

  /// The run that owns this row's worktree, or the reason a worktree row without one cannot be removed.
  fn owner(&self) -> Result<&RunRecord> {
    self.owner_run.as_ref().context("worktree has no owner run")
  }

  /// The file that receives this worktree's uncommitted changes, inside its owning run's directory.
  fn archive_path(&self, sessions_root: &Path) -> Result<PathBuf> {
    let run = self.owner()?;
    Ok(layout::runs_dir(&sessions_root.join(&run.session_id)).join(&run.id).join("worktree-changes.tar"))
  }

  /// Marks the row skipped with `reason`, dropping the bytes it would have freed.
  fn mark_skipped(&mut self, reason: &str) {
    self.action = SweepAction::Skip;
    self.reason = reason.to_string();
    self.freed_bytes = 0;
  }

  /// Records what one worktree inspection says to do with the row: skip it with the inspection's reason, remove it
  /// outright, or archive its changes and then remove it.
  fn record_worktree_inspection(&mut self, inspection: &git::WorktreeInspection) {
    if let Some(reason) = inspection.skip_reason {
      self.mark_skipped(reason);
    } else if inspection.status.is_empty() {
      self.action = SweepAction::Delete;
      self.reason = "closed-task".to_string();
    } else {
      self.action = SweepAction::ArchiveDelete;
      self.reason = "uncommitted-changes".to_string();
    }
  }

  /// The worktree preflight: inspects the row's worktree and records the inspection's verdict.
  fn worktree_preflight(&mut self) -> Result<()> {
    self.record_worktree_inspection(&git::inspect_worktree(&self.path)?);
    Ok(())
  }

  /// The scratch preflight: skips a directory that is too young or that the scratch keep rules hold.
  fn scratch_preflight(&mut self, now: DateTime<Utc>) -> Result<()> {
    if tree_latest_mtime(&self.path)? >= scratch_cutoff(now) {
      self.mark_skipped("too-young");
      return Ok(());
    }
    if let Some(reason) = scratch_keep_reason(&self.path)? {
      self.mark_skipped(reason);
    }
    Ok(())
  }

  /// The row prepared for the apply pass: its verdict, the archive of a dirty worktree's changes, and the processes
  /// that hold its path. `Skip` leaves the row unchanged. The other variants report what to remove.
  fn prepare_apply(mut self, roots: SweepRoots, now: DateTime<Utc>) -> (Result<PreparedApply>, HashSet<u32>) {
    let mut unreadable = HashSet::new();
    let result = (|| -> Result<PreparedApply> {
      match self.kind {
        SweepKind::Worktree => {
          let inspection = git::inspect_worktree(&self.path)?;
          self.record_worktree_inspection(&inspection);
          if self.action == SweepAction::Skip {
            return Ok(PreparedApply::Skip(self));
          }
          if self.action == SweepAction::ArchiveDelete {
            let archive_path = self.archive_path(&roots.sessions_root)?;
            archive::archive_worktree(&self.path, &archive_path, &inspection.untracked)?;
            let (used, unreadable_now) = process::in_use_paths(std::slice::from_ref(&self.path), &roots.proc_root)?;
            unreadable.extend(unreadable_now);
            if used.contains(&self.path) {
              self.mark_skipped("in-use");
              return Ok(PreparedApply::Skip(self));
            }
          }
          Ok(PreparedApply::RemoveWorktree(self))
        }
        SweepKind::Scratch => {
          self.scratch_preflight(now)?;
          if self.action == SweepAction::Skip {
            return Ok(PreparedApply::Skip(self));
          }
          let (used, unreadable_now) = process::in_use_paths(&[self.path.clone()], &roots.proc_root)?;
          unreadable.extend(unreadable_now);
          if used.contains(&self.path) {
            self.mark_skipped("in-use");
            return Ok(PreparedApply::Skip(self));
          }
          let linked = linked::linked_worktrees(&nested_repositories(&self.path)?)?
            .context("scratch candidate holds a .git file that points outside its main repository")?;
          if let Some(refusal) = linked::remove_linked_worktrees(&linked)? {
            self.mark_skipped(&format!("worktree-remove-refused: {refusal}"));
            return Ok(PreparedApply::Skip(self));
          }
          // A candidate that is itself a linked worktree is gone once git removed it.
          if self.path.try_exists().with_context(|| format!("inspecting {}", self.path.display()))? {
            make_dirs_owner_writable(&self.path)?;
            fs::remove_dir_all(&self.path)
              .with_context(|| format!("removing scratch directory {}", self.path.display()))?;
          }
          Ok(PreparedApply::ScratchRemoved(self))
        }
      }
    })();
    (result, unreadable)
  }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SweepFailure {
  pub path: PathBuf,
  pub reason: String,
}

#[derive(Clone, Debug, Default)]
pub struct SweepReport {
  pub rows: Vec<SweepRow>,
  pub unreadable_proc_count: usize,
  pub failures: Vec<SweepFailure>,
  /// The standing classes' selection. Selection only: no apply step removes these candidates yet.
  pub standing: Vec<standing::ClassSelection>,
}

impl SweepReport {
  /// The number of rows a sweep removes or archives: the rows whose action is not [`SweepAction::Skip`].
  pub fn deleted_count(&self) -> usize {
    self.rows.iter().filter(|row| row.action != SweepAction::Skip).count()
  }

  /// The bytes a sweep frees: the `freed_bytes` of every row it removes or archives, summed.
  pub fn freed_bytes(&self) -> u64 {
    self.rows.iter().filter(|row| row.action != SweepAction::Skip).map(|row| row.freed_bytes).sum()
  }

  /// The number of rows a sweep leaves in place: the rows whose action is [`SweepAction::Skip`].
  pub fn skipped_count(&self) -> usize {
    self.rows.iter().filter(|row| row.action == SweepAction::Skip).count()
  }

  /// The `charliebot disk-sweep list` output: every candidate as a TSV row, then the total line, then the standing
  /// classes' lines. The total counts the rows only.
  pub fn list_lines(&self) -> String {
    let mut lines: Vec<String> = self.rows.iter().map(SweepRow::to_tsv).collect();
    lines.push(self.total_line());
    lines.extend(standing::list_lines(&self.standing));
    lines.join("\n") + "\n"
  }

  /// The scheduled run's result: the rows it removes or archives, the skipped rows counted per reason code, then the
  /// total line. The reason code is the reason up to its first `:`.
  pub fn apply_summary(&self) -> String {
    let mut lines: Vec<String> =
      self.rows.iter().filter(|row| row.action != SweepAction::Skip).map(SweepRow::to_tsv).collect();
    let mut skipped: BTreeMap<&str, usize> = BTreeMap::new();
    let skipped_rows = self.rows.iter().filter(|row| row.action == SweepAction::Skip);
    for row in skipped_rows {
      let code = row.reason.split(':').next().unwrap_or("");
      *skipped.entry(code).or_default() += 1;
    }
    lines.extend(skipped.iter().map(|(code, count)| format!("skipped\t{code}\t{count}")));
    lines.push(self.total_line());
    lines.join("\n")
  }

  pub fn total_line(&self) -> String {
    format!(
      "total\t{}\t{}\t{}\t{}",
      self.deleted_count(),
      self.freed_bytes(),
      self.skipped_count(),
      self.unreadable_proc_count
    )
  }
}

/// One sweep of the supplied roots at the supplied time, in the supplied [`SweepMode`].
///
/// `remove_worktree` performs each removal the sweep decides, and the task runtime registers it in the registry.
pub async fn run_sweep(
  roots: SweepRoots,
  mode: SweepMode,
  now: DateTime<Utc>,
  remove_worktree: WorktreeRemovalFn,
) -> Result<SweepReport> {
  let scan_roots = roots.clone();
  let scanned = on_blocking(move || scan(scan_roots, now)).await?;
  let mut report = scanned.report;
  let mut unreadable = scanned.unreadable;
  if mode == SweepMode::Apply {
    for index in 0..report.rows.len() {
      if report.rows[index].action == SweepAction::Skip {
        continue;
      }
      let path = report.rows[index].path.clone();
      let proc_root = roots.proc_root.clone();
      let (used, unreadable_now) = on_blocking(move || {
        let (used_paths, unreadable) = process::in_use_paths(std::slice::from_ref(&path), &proc_root)?;
        Ok((used_paths.contains(&path), unreadable))
      })
      .await?;
      unreadable.extend(unreadable_now);
      if used {
        report.rows[index].mark_skipped("in-use");
        continue;
      }
      let row = report.rows[index].clone();
      let apply_roots = roots.clone();
      let (prepared, unreadable_now) = on_blocking(move || Ok(row.prepare_apply(apply_roots, now))).await?;
      unreadable.extend(unreadable_now);
      match prepared {
        Ok(PreparedApply::Skip(row)) => report.rows[index] = row,
        Ok(PreparedApply::ScratchRemoved(row)) => report.rows[index] = row,
        Ok(PreparedApply::RemoveWorktree(row)) => match apply_worktree_removal(&row, &roots, remove_worktree).await {
          Ok(()) => report.rows[index] = row,
          Err(error) => record_apply_failure(&mut report, index, row, error.to_string()),
        },
        Err(error) => {
          let row = report.rows[index].clone();
          record_apply_failure(&mut report, index, row, error.to_string());
        }
      }
    }
  }
  report.unreadable_proc_count = unreadable.len();
  Ok(report)
}

struct ScanResult {
  report: SweepReport,
  unreadable: HashSet<u32>,
}

fn scan(roots: SweepRoots, now: DateTime<Utc>) -> Result<ScanResult> {
  // First, so a standing class that fails its guards stops the whole run before any path is looked at.
  let standing = standing::select(&roots.disk_sweep, standing::Inputs { now, uid: standing::current_uid() })?;
  let worktree_root = absolute(&roots.worktree_root)?;
  let scratch_root = absolute(&roots.scratch_root)?;
  let groups = load_run_groups(&roots.sessions_root)?;
  let mut rows = worktree_rows(&roots.sessions_root, &groups, &worktree_root, now)?;
  let open = open_worktrees(&roots.sessions_root, &groups)?;
  rows.extend(scratch_rows(&open, &scratch_root, now)?);
  let resolved_scratch_root = paths::realpath(&scratch_root);
  for row in &mut rows {
    if row.action != SweepAction::Skip
      && ((row.kind == SweepKind::Worktree && row.path == worktree_root)
        || (row.kind == SweepKind::Scratch && row.path == resolved_scratch_root))
    {
      row.mark_skipped("unsafe-root");
    }
  }
  // The command runs once per scan. Its failure returns here, before any removal, so the whole sweep removes nothing.
  if let Some(command) = &roots.disk_sweep.reference_command {
    let records = references::load(command)?;
    for row in &mut rows {
      if row.action != SweepAction::Skip && references::names(&records, &row.path) {
        row.mark_skipped("external-reference");
      }
    }
  }
  let eligible =
    rows.iter().filter(|row| row.action != SweepAction::Skip).map(|row| row.path.clone()).collect::<Vec<_>>();
  let (used, unreadable) = process::in_use_paths(&eligible, &roots.proc_root)?;
  for row in &mut rows {
    if used.contains(&row.path) {
      row.mark_skipped("in-use");
    }
  }
  for row in &mut rows {
    if row.kind == SweepKind::Worktree && row.action != SweepAction::Skip {
      row.worktree_preflight()?;
    }
  }
  let eligible =
    rows.iter().filter(|row| row.action != SweepAction::Skip).map(|row| row.path.clone()).collect::<Vec<_>>();
  let freed = inode_blocks(&eligible)?;
  for row in &mut rows {
    if row.action != SweepAction::Skip {
      row.freed_bytes = freed.get(&row.path).copied().unwrap_or_default();
    }
  }
  Ok(ScanResult {
    report: SweepReport { rows, unreadable_proc_count: unreadable.len(), failures: Vec::new(), standing },
    unreadable,
  })
}

type RunGroups = BTreeMap<PathBuf, BTreeMap<String, Vec<RunRecord>>>;

fn load_run_groups(sessions_root: &Path) -> Result<RunGroups> {
  let mut groups: RunGroups = BTreeMap::new();
  if !sessions_root.is_dir() {
    return Ok(groups);
  }
  for session_dir in git::sorted_entries(sessions_root)? {
    if !session_dir.path().is_dir() {
      continue;
    }
    let runs_dir = layout::runs_dir(&session_dir.path());
    if !runs_dir.is_dir() {
      continue;
    }
    for run_dir in git::sorted_entries(&runs_dir)? {
      if !run_dir.path().is_dir() {
        continue;
      }
      let metadata_path = run_dir.path().join(RUN_METADATA_NAME);
      if !metadata_path.is_file() {
        continue;
      }
      let record: RunRecord = match read_run_record_file(&metadata_path) {
        Ok(record) => record,
        Err(MetadataReadError::Io(error)) => {
          return Err(anyhow::Error::new(error).context(format!("reading run metadata {}", metadata_path.display())));
        }
        Err(MetadataReadError::Json(message)) => {
          return Err(
            anyhow::Error::msg(message).context(format!("unreadable run metadata at {}", metadata_path.display())),
          );
        }
      };
      let session_id = session_dir.file_name().to_string_lossy().into_owned();
      let run_id = run_dir.file_name().to_string_lossy().into_owned();
      if record.session_id != session_id || record.id != run_id {
        bail!(
          "run metadata at {} names session/run {:?}/{:?}, but its directory is {:?}/{:?}",
          metadata_path.display(),
          record.session_id,
          record.id,
          session_id,
          run_id
        );
      }
      let Some(worktree_path) = record.worktree_path.as_deref() else {
        continue;
      };
      let worktree_path = absolute(&PathBuf::from(paths::expanduser(worktree_path)))?;
      groups.entry(worktree_path).or_default().entry(record.session_id.clone()).or_default().push(record);
    }
  }
  Ok(groups)
}

fn worktree_rows(
  sessions_root: &Path,
  groups: &RunGroups,
  worktree_root: &Path,
  now: DateTime<Utc>,
) -> Result<Vec<SweepRow>> {
  let mut rows = Vec::new();
  for (path, owners) in groups {
    if !path.is_dir() {
      continue;
    }
    let mut row = SweepRow {
      kind: SweepKind::Worktree,
      path: path.clone(),
      freed_bytes: 0,
      action: SweepAction::Skip,
      reason: String::new(),
      owner_run: None,
    };
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
      row.reason = "worktree-symlink".to_string();
      rows.push(row);
      continue;
    }
    if !path.starts_with(worktree_root) {
      row.reason = "outside-worktree-root".to_string();
      rows.push(row);
      continue;
    }
    let mut owner_closes = Vec::new();
    let mut any_keep = false;
    let mut owner_missing = false;
    let mut owner_open = false;
    for session_id in owners.keys() {
      let Some(keep) = task_keep_worktree(sessions_root, session_id)? else {
        owner_missing = true;
        continue;
      };
      any_keep |= keep;
      match latest_closed_at(&sessions_root.join(session_id))? {
        Some(closed_at) => owner_closes.push(closed_at),
        None => owner_open = true,
      }
    }
    if owner_missing {
      row.reason = "unknown-owner".to_string();
      rows.push(row);
      continue;
    }
    if owner_open {
      row.reason = "task-open".to_string();
      rows.push(row);
      continue;
    }
    if owner_closes.len() != owners.len() {
      row.reason = "unknown-owner".to_string();
      rows.push(row);
      continue;
    }
    let newest_close = owner_closes.into_iter().max().expect("every owner has one close time");
    let age_days = (now - newest_close).num_seconds() as f64 / 86_400.0;
    let wait_days = if any_keep { KEPT_WORKTREE_DAYS } else { CLOSED_WORKTREE_DAYS };
    if age_days < wait_days as f64 {
      continue;
    }
    let Some(run) = choose_owner_run(owners) else {
      row.reason = "unknown-owner".to_string();
      rows.push(row);
      continue;
    };
    row.owner_run = Some(run);
    row.action = SweepAction::Delete;
    row.reason = "closed-task".to_string();
    rows.push(row);
  }
  Ok(rows)
}

fn task_keep_worktree(sessions_root: &Path, session_id: &str) -> Result<Option<bool>> {
  let metadata_path = layout::metadata_path(&sessions_root.join(session_id));
  if !metadata_path.is_file() {
    return Ok(None);
  }
  let metadata = read_metadata_object(&metadata_path).map_err(|error| match error {
    MetadataReadError::Io(error) => {
      anyhow::Error::new(error).context(format!("reading session metadata {}", metadata_path.display()))
    }
    MetadataReadError::Json(message) => {
      anyhow::Error::msg(message).context(format!("reading session metadata {}", metadata_path.display()))
    }
  })?;
  let metadata =
    metadata.with_context(|| format!("session metadata at {} is not an object", metadata_path.display()))?;
  let Some(task) = metadata.get("task").filter(|task| task.is_object()) else {
    return Ok(None);
  };
  let task: TaskSpec = serde_json::from_value(task.clone())
    .with_context(|| format!("invalid task metadata at {}", metadata_path.display()))?;
  Ok(Some(task.keep_worktree))
}

fn latest_closed_at(session_dir: &Path) -> Result<Option<DateTime<Utc>>> {
  let event_paths = chat_events::session_log_paths(session_dir)
    .with_context(|| format!("reading directory {}", layout::archives_dir(session_dir).display()))?;
  let mut latest = None;
  for event_path in event_paths {
    let lines = chat_events::read_chat_lines(&event_path, LineRule::PerLine)
      .with_context(|| format!("reading chat events {}", event_path.display()))?;
    for line in lines {
      let line = match line {
        Ok(line) => line,
        Err(LogReadError::Line { number, error, .. }) => {
          return Err(error).with_context(|| format!("reading {}:{number}", event_path.display()));
        }
        Err(error) => return Err(error.into()),
      };
      let event: Value =
        line.decode().with_context(|| format!("invalid chat event at {}:{}", event_path.display(), line.number))?;
      event
        .as_object()
        .with_context(|| format!("chat event at {}:{} is not an object", event_path.display(), line.number))?;
      let kind = event.get("type").and_then(Value::as_str).unwrap_or_default();
      if [event_types::CLONE_START, event_types::TASK_CLOSED, event_types::TASK_REOPENED].contains(&kind) {
        latest = Some(event);
      }
    }
  }
  let Some(event) = latest else {
    return Ok(None);
  };
  if event.get("type").and_then(Value::as_str) != Some(event_types::TASK_CLOSED) {
    return Ok(None);
  }
  let timestamp =
    event.get("timestamp").and_then(Value::as_str).with_context(|| "task_closed event has no timestamp")?;
  let closed_at = DateTime::parse_from_rfc3339(timestamp)
    .with_context(|| format!("invalid task_closed timestamp: {timestamp}"))?
    .with_timezone(&Utc);
  Ok(Some(closed_at))
}

fn choose_owner_run(owners: &BTreeMap<String, Vec<RunRecord>>) -> Option<RunRecord> {
  owners
    .values()
    .flatten()
    .filter(|record| {
      record.repo_path.as_deref().is_some_and(|path| !path.is_empty())
        && record.branch_name.as_deref().is_some_and(|branch| !branch.is_empty())
    })
    .min_by(|left, right| left.started_at.cmp(&right.started_at).then_with(|| left.id.cmp(&right.id)))
    .cloned()
}

fn scratch_rows(open: &[OpenWorktree], scratch_root: &Path, now: DateTime<Utc>) -> Result<Vec<SweepRow>> {
  if !scratch_root.is_dir() {
    return Ok(Vec::new());
  }
  let cutoff = scratch_cutoff(now);
  let mut rows = Vec::new();
  for entry in git::sorted_entries(scratch_root)? {
    let path = absolute(&entry.path())?;
    if !path.is_dir() {
      continue;
    }
    let mut row = SweepRow {
      kind: SweepKind::Scratch,
      path: path.clone(),
      freed_bytes: 0,
      action: SweepAction::Skip,
      reason: String::new(),
      owner_run: None,
    };
    if fs::symlink_metadata(&path)?.file_type().is_symlink() {
      row.reason = "scratch-symlink".to_string();
      rows.push(row);
      continue;
    }
    let newest = match tree_latest_mtime(&path) {
      Ok(newest) => newest,
      Err(error) if error.downcast_ref::<io::Error>().is_some() => {
        row.reason = format!("unreadable-path: {error}");
        rows.push(row);
        continue;
      }
      Err(error) => return Err(error),
    };
    if newest >= cutoff {
      continue;
    }
    if holds_open_worktree(open, &path) {
      row.reason = "task-open".to_string();
      rows.push(row);
      continue;
    }
    if let Some(reason) = scratch_keep_reason(&path)? {
      row.reason = reason.to_string();
      rows.push(row);
      continue;
    }
    row.action = SweepAction::Delete;
    row.reason = "old-scratch".to_string();
    rows.push(row);
  }
  Ok(rows)
}

/// A run record's worktree whose owning session is still open, with its real path. Open work is active, so a
/// scratch candidate that holds it is kept.
struct OpenWorktree {
  path: PathBuf,
  real_path: PathBuf,
}

fn open_worktrees(sessions_root: &Path, groups: &RunGroups) -> Result<Vec<OpenWorktree>> {
  let mut open_sessions: HashMap<&str, bool> = HashMap::new();
  let mut open = Vec::new();
  for (worktree, owners) in groups {
    let mut holds_open_session = false;
    for session_id in owners.keys() {
      let is_open = match open_sessions.get(session_id.as_str()) {
        Some(is_open) => *is_open,
        None => {
          let is_open = latest_closed_at(&sessions_root.join(session_id))?.is_none();
          open_sessions.insert(session_id, is_open);
          is_open
        }
      };
      holds_open_session |= is_open;
    }
    if holds_open_session {
      open.push(OpenWorktree { path: worktree.clone(), real_path: paths::realpath(worktree) });
    }
  }
  Ok(open)
}

/// Whether an open worktree lies under `candidate`, compared both as written and as its real path.
fn holds_open_worktree(open: &[OpenWorktree], candidate: &Path) -> bool {
  let real_candidate = paths::realpath(candidate);
  open.iter().any(|worktree| worktree.path.starts_with(candidate) || worktree.real_path.starts_with(&real_candidate))
}

/// Why a scratch candidate stays, or `None`. A `.git` file that points outside its main repository's worktree list
/// keeps it as `foreign-gitdir`. Otherwise every nested repository must pass the same checks as a worktree.
fn scratch_keep_reason(path: &Path) -> Result<Option<&'static str>> {
  let repositories = nested_repositories(path)?;
  if linked::linked_worktrees(&repositories)?.is_none() {
    return Ok(Some("foreign-gitdir"));
  }
  for repository in &repositories {
    if let Some(reason) = git::repo_unsaved_reason(repository)? {
      return Ok(Some(reason));
    }
  }
  Ok(None)
}

/// Gives `u+rwx` to every real directory under `path`, `path` included, so a read-only tree still removes. The walk
/// follows no symlink: a link's target keeps its mode, and file permissions never change.
fn make_dirs_owner_writable(path: &Path) -> Result<()> {
  for entry in WalkDir::new(path).sort_by_file_name() {
    let entry = entry.map_err(walk_io_error)?;
    if !entry.file_type().is_dir() {
      continue;
    }
    let mut permissions = entry
      .metadata()
      .map_err(walk_error)
      .with_context(|| format!("inspecting scratch path {}", entry.path().display()))?
      .permissions();
    permissions.set_mode(permissions.mode() | 0o700);
    fs::set_permissions(entry.path(), permissions)
      .with_context(|| format!("making {} owner-writable for removal", entry.path().display()))?;
  }
  Ok(())
}

fn tree_latest_mtime(path: &Path) -> Result<f64> {
  let metadata = fs::symlink_metadata(path).with_context(|| format!("inspecting {}", path.display()))?;
  let mut latest = mtime(&metadata);
  for entry in scratch_walk(path)? {
    let entry = entry?;
    let metadata = entry
      .metadata()
      .map_err(walk_error)
      .with_context(|| format!("inspecting scratch path {}", entry.path().display()))?;
    latest = latest.max(mtime(&metadata));
  }
  Ok(latest)
}

fn nested_repositories(path: &Path) -> Result<Vec<PathBuf>> {
  let mut repositories = Vec::new();
  // The scan reports the candidate itself when it holds `.git`, and never walks into one.
  let walk = WalkDir::new(path)
    .sort_by_file_name()
    .into_iter()
    .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != GIT_DIR_NAME);
  for entry in walk {
    let entry = entry.map_err(walk_io_error)?;
    if !entry.file_type().is_dir() {
      continue;
    }
    let git_dir = entry.path().join(GIT_DIR_NAME);
    match git_dir.symlink_metadata() {
      Ok(_) => repositories.push(entry.into_path()),
      Err(error) if error.kind() == io::ErrorKind::NotFound => {}
      Err(error) => return Err(error).with_context(|| format!("inspecting scratch path {}", git_dir.display())),
    }
  }
  Ok(repositories)
}

/// A walk over the scratch trees. It yields every entry below `path` in sorted order, and raises inspection
/// errors. The root is never walked, because the caller lstats it itself. Symlinked directories are listed but
/// not descended.
fn scratch_walk(path: &Path) -> Result<impl Iterator<Item = Result<DirEntry>>> {
  let walk = WalkDir::new(path).min_depth(1).sort_by_file_name().into_iter();
  Ok(walk.map(|entry| entry.map_err(walk_io_error)))
}

/// The filesystem error behind a walk error: the walk does not follow links, so only the filesystem fails it. The
/// callers classify it by its `io::Error` kind.
fn walk_error(error: walkdir::Error) -> io::Error {
  error.into_io_error().expect("a walk that does not follow links only fails on the filesystem")
}

/// An entry that cannot be listed stops the walk with its filesystem error.
fn walk_io_error(error: walkdir::Error) -> anyhow::Error {
  let path = error.path().map(|path| format!("reading directory {}", path.display()));
  let error = walk_error(error);
  match path {
    Some(path) => anyhow::Error::new(error).context(path),
    None => anyhow::Error::new(error),
  }
}

fn mtime(metadata: &fs::Metadata) -> f64 {
  metadata.mtime() as f64 + metadata.mtime_nsec() as f64 / 1_000_000_000.0
}

fn inode_blocks(paths: &[PathBuf]) -> Result<HashMap<PathBuf, u64>> {
  let mut inodes: HashMap<(u64, u64), (u64, u64, u64, PathBuf)> = HashMap::new();
  for path in paths {
    collect_inodes(path, path, &mut inodes)?;
  }
  let mut freed = HashMap::new();
  for (links, blocks, seen, first_path) in inodes.values() {
    if seen >= links || *links == 0 {
      *freed.entry(first_path.clone()).or_insert(0) += *blocks;
    }
  }
  Ok(freed)
}

fn collect_inodes(
  path: &Path,
  candidate: &Path,
  inodes: &mut HashMap<(u64, u64), (u64, u64, u64, PathBuf)>,
) -> Result<()> {
  for entry in scratch_walk(path)? {
    let entry = entry?;
    let metadata = entry
      .metadata()
      .map_err(walk_error)
      .with_context(|| format!("inspecting removal candidate {}", entry.path().display()))?;
    let key = (metadata.dev(), metadata.ino());
    match inodes.get_mut(&key) {
      Some(record) => record.2 += 1,
      None => {
        inodes.insert(key, (metadata.nlink(), metadata.blocks() * 512, 1, candidate.to_path_buf()));
      }
    }
  }
  Ok(())
}

/// The instant a scratch directory must predate to be swept: [`SCRATCH_DAYS`] before `now`, in seconds since the Unix
/// epoch.
fn scratch_cutoff(now: DateTime<Utc>) -> f64 {
  now.timestamp() as f64 + now.timestamp_subsec_nanos() as f64 / 1_000_000_000.0 - (SCRATCH_DAYS * 24 * 60 * 60) as f64
}

enum PreparedApply {
  Skip(SweepRow),
  RemoveWorktree(SweepRow),
  ScratchRemoved(SweepRow),
}

async fn apply_worktree_removal(row: &SweepRow, roots: &SweepRoots, remove_worktree: WorktreeRemovalFn) -> Result<()> {
  let run = row.owner()?;
  let branch_name = run.branch_name.as_deref().context("worktree owner run has no branch name")?;
  let worktree_path = paths::display(&row.path);
  let worktree_dir = row.path.clone();
  let run_id = run.id.clone();
  let owner_session_id = run.session_id.clone();
  let worktree_root = roots.worktree_root.clone();
  let branch_name = branch_name.to_string();
  let handle = tokio::runtime::Handle::current();
  let log_fields = serde_json::Map::from_iter([
    (event_types::RUN_ID.to_string(), Value::String(run_id.clone())),
    ("session".to_string(), Value::String(owner_session_id)),
  ]);
  let error = on_blocking(move || {
    // The removal runs in the worktree's own main repository, resolved from its `.git` pointer: the owner run's
    // recorded `repo_path` can name a directory an earlier sweep already removed.
    let repo_path = paths::display(&git::main_checkout(&worktree_dir)?);
    Ok(handle.block_on(async move {
      remove_worktree(WorktreeRemoval {
        repo_path: &repo_path,
        worktree_path: &worktree_path,
        branch_name: &branch_name,
        owner_id: &run_id,
        worktree_parent: &worktree_root,
        log_fields: &log_fields,
        label: "Disk sweep worktree",
        fail_event: "disk_sweep_remove_failed",
        remove_failed_event: "disk_sweep_remove_failed",
      })
      .await
    }))
  })
  .await?;
  if let Some(error) = error {
    bail!("{error}");
  }
  Ok(())
}

fn record_apply_failure(report: &mut SweepReport, index: usize, mut row: SweepRow, reason: String) {
  row.mark_skipped("apply-failed");
  report.failures.push(SweepFailure { path: row.path.clone(), reason });
  report.rows[index] = row;
}

async fn on_blocking<T, F>(operation: F) -> Result<T>
where
  T: Send + 'static,
  F: FnOnce() -> Result<T> + Send + 'static,
{
  tokio::task::spawn_blocking(operation).await.context("disk sweep blocking task panicked")?
}

fn absolute(path: &Path) -> Result<PathBuf> {
  let path = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir()?.join(path) };
  let mut normalized = PathBuf::new();
  for component in path.components() {
    match component {
      Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
      Component::RootDir => normalized.push(component.as_os_str()),
      Component::CurDir => {}
      Component::ParentDir => {
        normalized.pop();
      }
      Component::Normal(part) => normalized.push(part),
    }
  }
  Ok(normalized)
}

#[cfg(test)]
mod tests;
