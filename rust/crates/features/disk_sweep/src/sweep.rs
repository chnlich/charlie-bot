use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::{event_types, fsutil, paths, proc_identity, switch_sign};
use charliebot_services::session_path_removal::SessionPathRemovalFn;
use charliebot_services::worktree_removal::{WorktreeRemoval, WorktreeRemovalFn};
use charliebot_store::layout;
use charliebot_store::metadata::{MetadataReadError, TaskSpec, read_metadata_object};
use charliebot_store::run_records::{RunRecord, read_run_record_file};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use tokio::runtime::Handle;

use crate::config::{self, ClassName, DiskSweepConfig};
use crate::freed::{Ledger, TreeInodes};
use crate::git::WorktreeInspection;
use crate::mention_index::MentionIndex;
use crate::process::UnreadableProcesses;
use crate::realpath_memo::RealpathMemo;
use crate::standing::observed;
use crate::standing::records::{self, PathOutcome, PathResult};
use crate::standing::summary;
use crate::standing::{
  ApplyContext, ClassSelection, HostServices, Inputs, Scan, SessionFilesReport, TreeScan,
};
use crate::{archive, git, process, references, standing};
use charliebot_core::deadline::Deadline;

const CLOSED_WORKTREE_DAYS: i64 = 3;
const KEPT_WORKTREE_DAYS: i64 = 14;

#[derive(Clone, Debug)]
pub struct SweepRoots {
  pub worktree_root: PathBuf,
  pub sessions_root: PathBuf,
  pub proc_root: PathBuf,
  /// The directory an apply run writes its per-path record file into.
  pub records_dir: PathBuf,
  /// The profile home. The standing classes' guards read its sessions, pending triggers, host config and cron files.
  pub charliebot_home: PathBuf,
  /// The host's services the guards read: its systemd units and crontabs.
  pub host_services: HostServices,
  /// The `disk_sweep:` section: its standing classes, `task_worktrees`, and its `reference_command`, which runs once
  /// per scan.
  pub disk_sweep: DiskSweepConfig,
  /// The `accounts.codex` homes, for the `transcripts` classes.
  pub codex_homes: Vec<PathBuf>,
}

impl SweepRoots {
  pub fn from_config(cfg: &CharlieBotConfig) -> Self {
    let mut disk_sweep = cfg.section::<DiskSweepConfig>(config::NAME).clone();
    disk_sweep.include_release_logs(
      &cfg.charliebot_home,
      charliebot_core::home::release_logs_dir(&cfg.charliebot_home),
      charliebot_core::release_start::releases_dir(),
    );
    Self {
      worktree_root: PathBuf::from(&cfg.paths.worktree_dir),
      sessions_root: cfg.sessions_dir(),
      proc_root: PathBuf::from(proc_identity::PROC_ROOT),
      records_dir: records::dir_in(&cfg.charliebot_home),
      charliebot_home: cfg.charliebot_home.clone(),
      host_services: standing::host_services(),
      disk_sweep,
      codex_homes: cfg
        .accounts
        .codex
        .iter()
        .map(|login| PathBuf::from(&login.config_dir))
        .collect(),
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

/// What a sweep does with the paths it selects: `List` reports them, `Apply` removes them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SweepMode {
  List,
  Apply,
}

/// A linked worktree of a finished task, the candidate of the `task_worktrees` class.
#[derive(Clone, Debug)]
pub struct SweepRow {
  pub path: PathBuf,
  /// The row's listed bytes: the allocated blocks of its inodes whose every link lies in the worktree.
  pub listed_bytes: u64,
  /// The bytes removing this row frees, counted in the run's ledger. A list run counts every eligible row removed in
  /// row order; an apply run sets it when the row is deleted.
  pub freed_bytes: u64,
  pub action: SweepAction,
  pub reason: String,
  owner_run: Option<RunRecord>,
}

impl SweepRow {
  /// The row as a `list` TSV line: its class, path, freed bytes, action and reason.
  pub fn to_tsv(&self) -> String {
    [
      ClassName::TaskWorktrees.as_str().to_string(),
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
    Ok(layout::run_dir(&sessions_root.join(&run.session_id), &run.id).join("worktree-changes.tar"))
  }

  /// Marks the row skipped with `reason`, dropping the bytes it would have listed and freed.
  fn mark_skipped(&mut self, reason: &str) {
    self.action = SweepAction::Skip;
    self.reason = reason.to_string();
    self.listed_bytes = 0;
    self.freed_bytes = 0;
  }

  /// Records what one worktree inspection says to do with the row: skip it with the inspection's reason, remove it
  /// outright, or archive its changes and then remove it.
  fn record_worktree_inspection(&mut self, inspection: &WorktreeInspection) {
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

  /// The row prepared for the apply pass: its verdict, the archive of a dirty worktree's changes, and the processes
  /// that hold its path. `Skip` leaves the row unchanged. `RemoveWorktree` names a row to remove, with the tree the
  /// removal takes, read before the removal.
  fn prepare_apply(mut self, roots: &SweepRoots) -> (Result<PreparedApply>, UnreadableProcesses) {
    let mut unreadable = UnreadableProcesses::new();
    let result = (|| -> Result<PreparedApply> {
      let inspection = git::inspect_worktree(&self.path)?;
      self.record_worktree_inspection(&inspection);
      if self.action == SweepAction::Skip {
        return Ok(PreparedApply::Skip(self));
      }
      if self.action == SweepAction::ArchiveDelete {
        let archive_path = self.archive_path(&roots.sessions_root)?;
        archive::archive_worktree(&self.path, &archive_path, &inspection.untracked)?;
        let (used, unreadable_now) = process::in_use_paths(
          std::slice::from_ref(&self.path),
          &roots.proc_root,
          &RealpathMemo::default(),
        )?;
        unreadable.extend(unreadable_now);
        if used.contains(&self.path) {
          self.mark_skipped("in-use");
          return Ok(PreparedApply::Skip(self));
        }
      }
      // A worktree that vanished, or changed under its scan, has no inode count here, so its removal counts no
      // freed bytes. One with an entry that cannot be read stays.
      let tree = match TreeScan::of(&self.path)? {
        Scan::Tree(scan) => scan.tree,
        Scan::Changed => Default::default(),
        Scan::Unreadable => {
          self.mark_skipped("unreadable");
          return Ok(PreparedApply::Skip(self));
        }
      };
      Ok(PreparedApply::RemoveWorktree(self, tree))
    })();
    (result, unreadable)
  }
}

/// What a sweep reports: the `task_worktrees` rows, the standing classes' selection, and, after an apply run, one outcome
/// per path the run considered.
#[derive(Clone, Debug, Default)]
pub struct SweepReport {
  pub rows: Vec<SweepRow>,
  /// The standing classes' selection, in class order.
  pub standing: Vec<ClassSelection>,
  /// What the session-file guard read and kept, when a scratch class ran.
  pub session_files: Option<SessionFilesReport>,
  /// One outcome per path an apply run considered; empty for a list run.
  pub outcomes: Vec<PathOutcome>,
  /// The processes the guard could not read, by pid: other users' processes, and same-uid processes whose links the
  /// kernel withholds, which name their command and errno.
  pub unreadable: UnreadableProcesses,
  /// Why the run stopped before its last path, or `None` when it finished.
  pub stopped: Option<String>,
  /// The record file an apply run wrote, when it considered any path.
  pub records_file: Option<PathBuf>,
  /// The free space of the record directory before and after an apply run.
  pub free: Option<FreeSpace>,
}

#[derive(Clone, Debug)]
pub struct FreeSpace {
  pub dir: PathBuf,
  pub before: u64,
  pub after: u64,
}

impl SweepReport {
  /// The `charliebot disk-sweep list` output: each worktree row as a TSV line, then the total line, then the standing
  /// classes' lines. The total counts the worktree rows only.
  pub fn list_lines(&self) -> String {
    let mut lines: Vec<String> = self.rows.iter().map(SweepRow::to_tsv).collect();
    lines.push(self.total_line());
    lines.extend(standing::list_lines(&self.standing));
    lines.extend(self.session_files.iter().flat_map(SessionFilesReport::lines));
    lines.join("\n") + "\n"
  }

  /// The total line of a list run: the worktree rows it would remove, their freed bytes, the rows kept, and the
  /// processes that could not be read.
  pub fn total_line(&self) -> String {
    let deleted: Vec<&SweepRow> =
      self.rows.iter().filter(|row| row.action != SweepAction::Skip).collect();
    let freed: u64 = deleted.iter().map(|row| row.freed_bytes).sum();
    let skipped = self.rows.len() - deleted.len();
    format!("total\t{}\t{freed}\t{skipped}\t{}", deleted.len(), self.unreadable.len())
  }

  /// One `withheld` row per same-uid process the kernel's access check withheld: its pid, its command name and the errno
  /// of its first denial. Other users' processes are counted in the total line, not named.
  pub fn withheld_lines(&self) -> Vec<String> {
    process::withheld_lines(&self.unreadable)
  }

  /// The paths whose delete failed and the roots that could not be read, each as `path: reason`.
  pub fn failures(&self) -> Vec<String> {
    let deletes = self.outcomes.iter().filter_map(|outcome| match &outcome.result {
      PathResult::Failed(reason) => Some((&outcome.path, reason)),
      _ => None,
    });
    let roots = self
      .standing
      .iter()
      .flat_map(|selection| selection.skipped.iter().map(|root| (&root.root, &root.reason)));
    deletes
      .chain(roots)
      .map(|(path, reason)| format!("{}: {reason}", paths::display(path)))
      .collect()
  }

  /// The scheduled run's result: one class line per class that ran, the free space before and after, the record file,
  /// the kept paths counted per reason code, one `lock` row per holder of a skipped uv cache lock, one `withheld` row per
  /// withheld process, then the total line. The reason code is the reason up to its first `:`.
  pub fn apply_summary(&self) -> String {
    let mut classes: Vec<(ClassName, String)> = self
      .standing
      .iter()
      .map(|selection| (selection.class, standing::age_label(selection.age)))
      .collect();
    if self.outcomes.iter().any(|outcome| outcome.class == ClassName::TaskWorktrees) {
      classes.push((ClassName::TaskWorktrees, "closed-task".to_string()));
    }
    let mut lines = summary::class_lines(&classes, &self.outcomes);
    if let Some(free) = &self.free {
      lines.push(format!(
        "free\t{}\tbefore={}\tafter={}",
        paths::display(&free.dir),
        free.before,
        free.after
      ));
    }
    if let Some(file) = &self.records_file {
      lines.push(format!("records\t{}", paths::display(file)));
    }
    let mut kept: BTreeMap<&str, usize> = BTreeMap::new();
    for outcome in &self.outcomes {
      if let PathResult::Kept(reason) = &outcome.result {
        *kept.entry(reason.split(':').next().unwrap_or("")).or_default() += 1;
      }
    }
    lines.extend(kept.iter().map(|(code, count)| format!("skipped\t{code}\t{count}")));
    lines.extend(standing::lock_lines(&self.standing));
    lines.extend(standing::skipped_lines(&self.standing));
    lines.extend(self.session_files.iter().flat_map(SessionFilesReport::lines));
    lines.extend(self.withheld_lines());
    lines.push(self.apply_total_line());
    lines.join("\n")
  }

  fn apply_total_line(&self) -> String {
    let deleted: Vec<&PathOutcome> =
      self.outcomes.iter().filter(|outcome| outcome.result == PathResult::Deleted).collect();
    let freed: u64 = deleted.iter().map(|outcome| outcome.freed).sum();
    let skipped =
      self.outcomes.iter().filter(|outcome| matches!(outcome.result, PathResult::Kept(_))).count();
    format!("total\t{}\t{freed}\t{skipped}\t{}", deleted.len(), self.unreadable.len())
  }
}

/// One sweep of the supplied roots at the supplied time, in the supplied [`SweepMode`]. An apply run holds the home's
/// sweep sign (`charliebot_core::switch_sign`) from before its scan to after its last removal, so the release switch can tell the
/// sweep runs; a list run takes no sign.
///
/// `deadline` is the run's budget, started by the caller before the scan; an apply run restarts it once it holds the
/// sign, so a wait for a session-file move uses none of it. `remove_worktree` performs each worktree
/// removal the sweep decides, and the task runtime registers it in the registry. `session_remove` removes each path of
/// the `run_files` class, and is `None` when the runtime registers no such hook: a selection that enables `run_files`
/// then fails the run before the scan. A run stopped by its deadline or by a failed guard read returns a report with
/// `stopped` set; a configuration or read error before the scan returns `Err`.
pub async fn run_sweep(
  roots: SweepRoots,
  mode: SweepMode,
  now: DateTime<Utc>,
  mut deadline: Deadline,
  remove_worktree: WorktreeRemovalFn,
  session_remove: Option<SessionPathRemovalFn>,
) -> Result<SweepReport> {
  // An apply run holds the home's switch sign from before its scan to after its last removal, so the release switch
  // scripts can tell the sweep runs; a list run takes no sign.
  let _sign = match mode {
    SweepMode::Apply => {
      let home = roots.charliebot_home.clone();
      let hold = move || switch_sign::hold(&home).context("taking the switch sign");
      let sign = on_blocking(hold).await?;
      deadline.restart();
      Some(sign)
    }
    SweepMode::List => None,
  };
  let scan_roots = roots.clone();
  let scan_deadline = deadline.clone();
  let scanned = on_blocking(move || scan(scan_roots, now, &scan_deadline, session_remove)).await?;
  let mut report = scanned.report;
  let mut unreadable = scanned.unreadable;
  if mode == SweepMode::List && report.stopped.is_none() {
    // A list run reads the process table through the delete stage's own function, so it stops on the same read errors
    // and names the same in-use candidates.
    let proc_root = roots.proc_root.clone();
    let mut selections = std::mem::take(&mut report.standing);
    let (selections, checked) = on_blocking(move || {
      let checked = standing::split_in_use(&mut selections, &proc_root);
      Ok((selections, checked))
    })
    .await?;
    report.standing = selections;
    match checked {
      Ok(pids) => unreadable.extend(pids),
      Err(error) => report.stopped = Some(format!("{error:#}")),
    }
  }
  if mode == SweepMode::Apply {
    let records_dir = roots.records_dir.clone();
    let before = on_blocking(move || {
      fs::create_dir_all(&records_dir).with_context(|| {
        format!("creating disk sweep records directory {}", records_dir.display())
      })?;
      Ok(fsutil::free_bytes(&records_dir)?)
    })
    .await?;
    let mut outcomes = Vec::new();
    let mut stopped = report.stopped.take();
    // The run's removals, shared by the standing classes and the worktree rows, so an inode freed by either frees once.
    let mut ledger = Ledger::default();
    if stopped.is_none() {
      let selections = report.standing.clone();
      // A run with no selected class has nothing to guard, so a config with no class needs no `protected` list.
      let protected = if selections.is_empty() {
        Vec::new()
      } else {
        standing::protected_paths(&roots.disk_sweep)?
      };
      let proc_root = roots.proc_root.clone();
      let apply_deadline = deadline.clone();
      let home = roots.charliebot_home.clone();
      let devin_command = roots.host_services.devin_command.clone();
      let (applied, returned) = on_blocking(move || {
        let applied = standing::apply_with_ledger(
          &selections,
          &ApplyContext {
            now,
            protected: &protected,
            proc_root: &proc_root,
            deadline: &apply_deadline,
            home: &home,
            uid: standing::current_uid(),
            session_remove,
            devin_command: &devin_command,
          },
          &mut ledger,
        );
        Ok((applied, ledger))
      })
      .await?;
      ledger = returned;
      unreadable.extend(applied.unreadable);
      outcomes.extend(applied.outcomes);
      stopped = applied.stopped;
    } else {
      outcomes.extend(not_run_standing(&report.standing));
    }
    let rows = std::mem::take(&mut report.rows);
    let (rows, row_outcomes, row_unreadable, stopped) =
      apply_rows(rows, &roots, &deadline, remove_worktree, stopped, &mut ledger).await?;
    report.rows = rows;
    unreadable.extend(row_unreadable);
    outcomes.extend(row_outcomes);
    report.stopped = stopped;
    if !outcomes.is_empty() {
      report.records_file = Some(records::write(&roots.records_dir, now, &outcomes)?);
    }
    report.outcomes = outcomes;
    let records_dir = roots.records_dir.clone();
    let after = on_blocking(move || Ok(fsutil::free_bytes(&records_dir)?)).await?;
    report.free = Some(FreeSpace { dir: roots.records_dir.clone(), before, after });
  }
  report.unreadable = unreadable;
  Ok(report)
}

/// The worktree rows of a scan, the processes they could not be checked against, and whether the deadline stopped the
/// scan first.
struct WorktreeScan {
  rows: Vec<SweepRow>,
  unreadable: UnreadableProcesses,
  expired: bool,
}

struct ScanResult {
  report: SweepReport,
  unreadable: UnreadableProcesses,
}

fn scan(
  roots: SweepRoots,
  now: DateTime<Utc>,
  deadline: &Deadline,
  session_remove: Option<SessionPathRemovalFn>,
) -> Result<ScanResult> {
  // First, so a standing class that fails its guards stops the whole run before any worktree is looked at.
  let inputs = Inputs {
    now,
    uid: standing::current_uid(),
    home: roots.charliebot_home.clone(),
    services: roots.host_services.clone(),
    session_remove,
    codex_homes: roots.codex_homes.clone(),
  };
  let selection = standing::select(&roots.disk_sweep, inputs, deadline)?;
  let mut report = SweepReport {
    standing: selection.classes,
    session_files: selection.session_files,
    ..SweepReport::default()
  };
  let mut unreadable = UnreadableProcesses::new();
  if selection.expired {
    report.stopped = Some(deadline.stop_reason());
    return Ok(ScanResult { report, unreadable });
  }
  // The run records are read only when host config names the class, so a host without it reads none.
  if roots.disk_sweep.task_worktrees_enabled() {
    let worktrees = scan_worktrees(&roots, now, deadline)?;
    unreadable = worktrees.unreadable;
    report.rows = worktrees.rows;
    if worktrees.expired {
      report.stopped = Some(deadline.stop_reason());
    }
  }
  Ok(ScanResult { report, unreadable })
}

fn scan_worktrees(
  roots: &SweepRoots,
  now: DateTime<Utc>,
  deadline: &Deadline,
) -> Result<WorktreeScan> {
  let worktree_root = absolute(&roots.worktree_root)?;
  let groups = load_run_groups(&roots.sessions_root)?;
  let (mut rows, expired) =
    worktree_rows(&roots.sessions_root, &groups, &worktree_root, now, deadline)?;
  if expired {
    return Ok(WorktreeScan { rows, unreadable: UnreadableProcesses::new(), expired: true });
  }
  for row in &mut rows {
    if row.action != SweepAction::Skip && row.path == worktree_root {
      row.mark_skipped("unsafe-root");
    }
  }
  // The command runs once per scan. Its failure returns here, before any removal, so the whole sweep removes nothing.
  if let Some(command) = &roots.disk_sweep.reference_command {
    let records = MentionIndex::new(references::load(command)?);
    for row in &mut rows {
      if row.action != SweepAction::Skip
        && records.first_naming(&references::path_forms(&row.path)).is_some()
      {
        row.mark_skipped("external-reference");
      }
    }
  }
  let eligible = rows
    .iter()
    .filter(|row| row.action != SweepAction::Skip)
    .map(|row| row.path.clone())
    .collect::<Vec<_>>();
  let (used, unreadable) =
    process::in_use_paths(&eligible, &roots.proc_root, &RealpathMemo::default())?;
  for row in &mut rows {
    if used.contains(&row.path) {
      row.mark_skipped("in-use");
    }
  }
  for index in 0..rows.len() {
    if rows[index].action == SweepAction::Skip {
      continue;
    }
    // A stopped scan returns without removing anything: the rows it did not inspect are never applied.
    if deadline.expired() {
      return Ok(WorktreeScan { rows, unreadable, expired: true });
    }
    rows[index].worktree_preflight()?;
  }
  // A list run removes each eligible row in row order, so the ledger counts each inode once, on the row whose removal
  // drops its last link.
  let mut ledger = Ledger::default();
  let eligible_rows = rows.iter_mut().filter(|row| row.action != SweepAction::Skip);
  for row in eligible_rows {
    match TreeScan::of(&row.path)? {
      Scan::Tree(scan) => {
        row.listed_bytes = scan.bytes;
        row.freed_bytes = ledger.remove(&scan.tree);
      }
      Scan::Changed => {
        row.listed_bytes = 0;
        row.freed_bytes = 0;
      }
      Scan::Unreadable => row.mark_skipped("unreadable"),
    }
  }
  Ok(WorktreeScan { rows, unreadable, expired: false })
}

type RunGroups = BTreeMap<PathBuf, BTreeMap<String, Vec<RunRecord>>>;

fn load_run_groups(sessions_root: &Path) -> Result<RunGroups> {
  let mut groups: RunGroups = BTreeMap::new();
  if !sessions_root.is_dir() {
    return Ok(groups);
  }
  for session_dir in git::sorted_entries(sessions_root)? {
    let session_path = session_dir.path();
    if !observed::listed_dir(&session_path)? {
      continue;
    }
    let runs_dir = layout::runs_dir(&session_path);
    if !runs_dir.is_dir() {
      // A session without runs has none to load. A session the listing named that is gone now fails the load,
      // since its runs would otherwise leave their worktrees' owners.
      observed::listed_dir(&session_path)?;
      continue;
    }
    for run_dir in git::sorted_entries(&runs_dir)? {
      let run_path = run_dir.path();
      if !observed::listed_dir(&run_path)? {
        continue;
      }
      let metadata_path = layout::run_metadata_path(&run_path);
      if !metadata_path.is_file() {
        // A run without a record names no worktree. A run the listing named that is gone now fails the load.
        observed::listed_dir(&run_path)?;
        continue;
      }
      let record: RunRecord = match read_run_record_file(&metadata_path) {
        Ok(record) => record,
        Err(MetadataReadError::Io(error)) => {
          return Err(
            anyhow::Error::new(error)
              .context(format!("reading run metadata {}", metadata_path.display())),
          );
        }
        Err(MetadataReadError::Json(message)) => {
          return Err(
            anyhow::Error::msg(message)
              .context(format!("unreadable run metadata at {}", metadata_path.display())),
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
      groups
        .entry(worktree_path)
        .or_default()
        .entry(record.session_id.clone())
        .or_default()
        .push(record);
    }
  }
  Ok(groups)
}

/// The worktree rows of the run groups, and whether the deadline stopped the walk before its last group.
fn worktree_rows(
  sessions_root: &Path,
  groups: &RunGroups,
  worktree_root: &Path,
  now: DateTime<Utc>,
  deadline: &Deadline,
) -> Result<(Vec<SweepRow>, bool)> {
  let mut rows = Vec::new();
  for (path, owners) in groups {
    if deadline.expired() {
      return Ok((rows, true));
    }
    if !path.is_dir() {
      continue;
    }
    let mut row = SweepRow {
      path: path.clone(),
      listed_bytes: 0,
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
      match standing::latest_closed_at(&sessions_root.join(session_id))? {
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
  Ok((rows, false))
}

fn task_keep_worktree(sessions_root: &Path, session_id: &str) -> Result<Option<bool>> {
  let metadata_path = layout::metadata_path(&sessions_root.join(session_id));
  if !metadata_path.is_file() {
    return Ok(None);
  }
  let metadata = read_metadata_object(&metadata_path).map_err(|error| match error {
    MetadataReadError::Io(error) => anyhow::Error::new(error)
      .context(format!("reading session metadata {}", metadata_path.display())),
    MetadataReadError::Json(message) => anyhow::Error::msg(message)
      .context(format!("reading session metadata {}", metadata_path.display())),
  })?;
  let metadata = metadata
    .with_context(|| format!("session metadata at {} is not an object", metadata_path.display()))?;
  let Some(task) = metadata.get("task").filter(|task| task.is_object()) else {
    return Ok(None);
  };
  let task: TaskSpec = serde_json::from_value(task.clone())
    .with_context(|| format!("invalid task metadata at {}", metadata_path.display()))?;
  Ok(Some(task.keep_worktree))
}

fn choose_owner_run(owners: &BTreeMap<String, Vec<RunRecord>>) -> Option<RunRecord> {
  owners
    .values()
    .flatten()
    .filter(|record| {
      record.repo_path.as_deref().is_some_and(|path| !path.is_empty())
        && record.branch_name.as_deref().is_some_and(|branch| !branch.is_empty())
    })
    .min_by(|left, right| {
      left.started_at.cmp(&right.started_at).then_with(|| left.id.cmp(&right.id))
    })
    .cloned()
}

/// Applies the worktree rows in order. A row the scan kept is recorded as kept. A row the run reaches is rechecked for
/// processes, then archived and removed, and its removal is counted in `ledger`. Once the run is stopped, each row to
/// remove is recorded as not run. Returns the rows, one outcome per row, the processes that could not be read, and the
/// stop reason.
async fn apply_rows(
  mut rows: Vec<SweepRow>,
  roots: &SweepRoots,
  deadline: &Deadline,
  remove_worktree: WorktreeRemovalFn,
  mut stopped: Option<String>,
  ledger: &mut Ledger,
) -> Result<(Vec<SweepRow>, Vec<PathOutcome>, UnreadableProcesses, Option<String>)> {
  let mut outcomes = Vec::new();
  let mut unreadable = UnreadableProcesses::new();
  for index in 0..rows.len() {
    if rows[index].action == SweepAction::Skip {
      let reason = rows[index].reason.clone();
      outcomes.push(row_outcome(&rows[index], PathResult::Kept(reason)));
      continue;
    }
    if stopped.is_none() && deadline.expired() {
      stopped = Some(deadline.stop_reason());
    }
    if stopped.is_some() {
      outcomes.push(row_outcome(&rows[index], PathResult::NotRun));
      continue;
    }
    let path = rows[index].path.clone();
    let proc_root = roots.proc_root.clone();
    let checked = on_blocking(move || {
      let (used_paths, unreadable) =
        process::in_use_paths(std::slice::from_ref(&path), &proc_root, &RealpathMemo::default())?;
      Ok((used_paths.contains(&path), unreadable))
    })
    .await;
    let (used, unreadable_now) = match checked {
      Ok(checked) => checked,
      Err(error) => {
        stopped = Some(format!("{error:#}"));
        outcomes.push(row_outcome(&rows[index], PathResult::NotRun));
        continue;
      }
    };
    unreadable.extend(unreadable_now);
    if used {
      rows[index].mark_skipped("in-use");
      outcomes.push(row_outcome(&rows[index], PathResult::Kept("in-use".to_string())));
      continue;
    }
    let row = rows[index].clone();
    let prepare_roots = roots.clone();
    let (prepared, unreadable_now) =
      on_blocking(move || Ok(row.prepare_apply(&prepare_roots))).await?;
    unreadable.extend(unreadable_now);
    match prepared {
      Ok(PreparedApply::Skip(row)) => {
        let reason = row.reason.clone();
        finish_row(&mut rows, index, &mut outcomes, row, PathResult::Kept(reason));
      }
      Ok(PreparedApply::RemoveWorktree(mut row, tree)) => {
        match apply_worktree_removal(&row, roots, remove_worktree).await {
          Ok(()) => {
            row.freed_bytes = ledger.remove(&tree);
            finish_row(&mut rows, index, &mut outcomes, row, PathResult::Deleted)
          }
          Err(error) => finish_failed_row(&mut rows, index, &mut outcomes, row, error.to_string()),
        }
      }
      Err(error) => {
        let row = rows[index].clone();
        finish_failed_row(&mut rows, index, &mut outcomes, row, error.to_string());
      }
    }
  }
  Ok((rows, outcomes, unreadable, stopped))
}

/// Stores the row after its apply step and records its outcome.
fn finish_row(
  rows: &mut [SweepRow],
  index: usize,
  outcomes: &mut Vec<PathOutcome>,
  row: SweepRow,
  result: PathResult,
) {
  outcomes.push(row_outcome(&row, result));
  rows[index] = row;
}

/// Stores a row whose apply step failed: the row is marked skipped with `apply-failed`, and its outcome is the failure.
fn finish_failed_row(
  rows: &mut [SweepRow],
  index: usize,
  outcomes: &mut Vec<PathOutcome>,
  mut row: SweepRow,
  reason: String,
) {
  row.mark_skipped("apply-failed");
  finish_row(rows, index, outcomes, row, PathResult::Failed(reason));
}

/// The outcome of a row. Only a deleted row frees its bytes; every other result frees none.
fn row_outcome(row: &SweepRow, result: PathResult) -> PathOutcome {
  let freed = if result == PathResult::Deleted { row.freed_bytes } else { 0 };
  PathOutcome {
    class: ClassName::TaskWorktrees,
    bytes: row.listed_bytes,
    freed,
    path: row.path.clone(),
    result,
  }
}

/// The outcomes of standing candidates a stopped run never removed.
fn not_run_standing(selections: &[ClassSelection]) -> Vec<PathOutcome> {
  selections
    .iter()
    .flat_map(|selection| {
      selection.candidates.iter().map(move |candidate| PathOutcome {
        class: selection.class,
        bytes: candidate.bytes,
        freed: 0,
        path: candidate.path.clone(),
        result: PathResult::NotRun,
      })
    })
    .collect()
}

enum PreparedApply {
  Skip(SweepRow),
  RemoveWorktree(SweepRow, TreeInodes),
}

async fn apply_worktree_removal(
  row: &SweepRow,
  roots: &SweepRoots,
  remove_worktree: WorktreeRemovalFn,
) -> Result<()> {
  let run = row.owner()?;
  let branch_name = run.branch_name.as_deref().context("worktree owner run has no branch name")?;
  let worktree_path = paths::display(&row.path);
  let worktree_dir = row.path.clone();
  let run_id = run.id.clone();
  let owner_session_id = run.session_id.clone();
  let worktree_root = roots.worktree_root.clone();
  let run_dir = layout::run_dir(&roots.sessions_root.join(&run.session_id), &run.id);
  let branch_name = branch_name.to_string();
  let handle = Handle::current();
  let log_fields = Map::from_iter([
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
        run_dir: &run_dir,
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

async fn on_blocking<T, F>(operation: F) -> Result<T>
where
  T: Send + 'static,
  F: FnOnce() -> Result<T> + Send + 'static,
{
  tokio::task::spawn_blocking(operation).await.context("disk sweep blocking task panicked")?
}

fn absolute(path: &Path) -> Result<PathBuf> {
  let path =
    if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir()?.join(path) };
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
