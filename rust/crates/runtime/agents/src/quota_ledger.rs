//! The persisted quota ledger: the instant each quota bucket is out until, kept in `state/quota_ledger.json`.
//!
//! One file holds every bucket's cooldown, so a bucket that is out stays out across a restart, and the server and every
//! CLI command read the same entries. Each read-merge-write holds an exclusive `flock` on a sibling lock file, and the
//! file is replaced by a synced atomic rename, so concurrent processes never lose each other's entries. A reader reloads
//! the file when its identity changes: the rename gives the file a new inode and mtime.
//!
//! A file that is absent is an empty ledger. A file that cannot be read, parsed, or that names another version is an
//! error, so no caller treats a damaged ledger as an empty one.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use anyhow::{Context, bail};
use charliebot_core::event_types::{
  QUOTA_REASON_ACCESS_REFUSED, QUOTA_REASON_ITERATION_FAILURE, QUOTA_REASON_QUOTA_ERROR, QUOTA_REASON_TIMEOUT,
};
use charliebot_core::fsutil;
use charliebot_core::home;
use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::utc_datetime::UtcDateTime;
use serde::{Deserialize, Serialize};
use time::Duration;

/// The version of the ledger file. A file that names another version is refused.
pub const LEDGER_VERSION: u32 = 1;

/// The cooldown of an error that states no reset. Every such error holds its bucket out for this long.
pub const DEFAULT_COOLDOWN: Duration = Duration::minutes(30);

/// The suffix of the lock file that serializes the writers of the ledger file.
const LOCK_SUFFIX: &str = ".lock";

/// Why a bucket is out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CooldownReason {
  /// A quota or rate-limit error.
  QuotaError,
  /// The gateway refused the option's model for this caller.
  AccessRefused,
  /// The login's authentication was refused (401 or 403).
  AuthRefused,
  /// The call could not finish in time.
  Timeout,
  /// An iteration failed for a reason other than its quota.
  IterationFailure,
}

impl CooldownReason {
  /// The reason as the switch events and the pool errors name it. A login's refused authentication reads as a refused
  /// access, the words a pool member's line carries.
  pub fn event_reason(self) -> &'static str {
    match self {
      Self::QuotaError => QUOTA_REASON_QUOTA_ERROR,
      Self::AccessRefused | Self::AuthRefused => QUOTA_REASON_ACCESS_REFUSED,
      Self::Timeout => QUOTA_REASON_TIMEOUT,
      Self::IterationFailure => QUOTA_REASON_ITERATION_FAILURE,
    }
  }

  /// The cooldown reason an event's reason text names, for the reasons a bucket records. `None` for any other text.
  pub fn from_event_reason(reason: &str) -> Option<Self> {
    match reason {
      QUOTA_REASON_QUOTA_ERROR => Some(Self::QuotaError),
      QUOTA_REASON_ACCESS_REFUSED => Some(Self::AccessRefused),
      QUOTA_REASON_TIMEOUT => Some(Self::Timeout),
      QUOTA_REASON_ITERATION_FAILURE => Some(Self::IterationFailure),
      _ => None,
    }
  }
}

/// The reason a switch names when its slot failed for a token shortage. No ledger entry carries it: the slot stays
/// selectable for other rounds, and only the switch's own event names the reason.
pub const REASON_TOKEN_SHORT: &str = "token_short";

/// Whether `reason`, an event's reason text, is one the ledger records.
pub fn is_recorded_reason(reason: &str) -> bool {
  [QUOTA_REASON_QUOTA_ERROR, QUOTA_REASON_ACCESS_REFUSED, QUOTA_REASON_TIMEOUT, QUOTA_REASON_ITERATION_FAILURE]
    .contains(&reason)
}

/// Why the slot a switch left is out, as the switch note states it.
pub fn switch_cause(reason: &str) -> &'static str {
  match reason {
    QUOTA_REASON_QUOTA_ERROR => "the member's quota is spent",
    QUOTA_REASON_ACCESS_REFUSED => "the member refused access",
    QUOTA_REASON_TIMEOUT => "the member timed out",
    QUOTA_REASON_ITERATION_FAILURE => "the member's iteration failed",
    REASON_TOKEN_SHORT => "the member's login has too little token life for one round",
    _ => "the member is unavailable",
  }
}

/// When the slot a switch left recovers, as the switch note states it.
pub fn switch_recovery_label(reason: &str) -> &'static str {
  if reason == QUOTA_REASON_QUOTA_ERROR { "resets at" } else { "recovers at" }
}

/// Why a retry run's handoff note says its earlier backend left, in the form "after {from} …".
pub fn switch_after_reason(reason: &str) -> &'static str {
  match reason {
    QUOTA_REASON_QUOTA_ERROR => "spent its quota",
    QUOTA_REASON_ACCESS_REFUSED => "refused access",
    QUOTA_REASON_TIMEOUT => "timed out",
    QUOTA_REASON_ITERATION_FAILURE => "failed its iteration",
    _ => "became unavailable",
  }
}

/// One bucket's cooldown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerEntry {
  /// The bucket is out until this instant.
  pub out_until: UtcDateTime,
  /// The end of the authentication refusal's own cooldown, even when another failure keeps the bucket out longer.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  auth_refused_until: Option<UtcDateTime>,
  /// Why the bucket is out.
  pub reason: CooldownReason,
  /// The error text that the cooldown came from.
  pub detail: String,
  /// When the cooldown was recorded.
  pub recorded_at: UtcDateTime,
}

/// The ledger file's shape: a version and the buckets, keyed by their canonical text.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LedgerFile {
  version: u32,
  buckets: BTreeMap<QuotaBucketKey, LedgerEntry>,
}

/// The identity of the file as it was read. The atomic rename gives a rewritten file a new inode.
#[derive(PartialEq, Eq)]
struct FileIdentity {
  inode: u64,
  mtime: SystemTime,
}

struct Cached {
  identity: FileIdentity,
  buckets: BTreeMap<QuotaBucketKey, LedgerEntry>,
}

/// The quota ledger of one profile home.
pub struct QuotaLedger {
  path: PathBuf,
  /// The last parsed file, kept while the file's identity is unchanged.
  cache: Mutex<Option<Cached>>,
}

impl QuotaLedger {
  /// The ledger of `home`. Nothing is read until a method needs it.
  pub fn open(home: &Path) -> Self {
    Self { path: home::quota_ledger_path(home), cache: Mutex::new(None) }
  }

  /// The entry the bucket holds, whether or not its cooldown has passed. Selection reads [`Self::active`] instead.
  pub fn stored(&self, key: &QuotaBucketKey) -> anyhow::Result<Option<LedgerEntry>> {
    Ok(self.read()?.get(key).cloned())
  }

  /// The entry that holds the bucket out at `now`, or `None` when the bucket is selectable.
  pub fn active(&self, key: &QuotaBucketKey, now: UtcDateTime) -> anyhow::Result<Option<LedgerEntry>> {
    Ok(self.stored(key)?.filter(|entry| entry.out_until > now))
  }

  /// Whether the bucket carries an authentication refusal whose own cooldown is still active at `now`.
  pub fn has_active_auth_refusal(&self, key: &QuotaBucketKey, now: UtcDateTime) -> anyhow::Result<bool> {
    Ok(self.stored(key)?.is_some_and(|entry| auth_refusal_until(&entry, now).is_some()))
  }

  /// Hold `key` out after a failure at `now`, and return the entry the bucket holds afterwards.
  ///
  /// The cooldown ends at `resets_at` when the source states one. Otherwise it lasts [`DEFAULT_COOLDOWN`]. The bucket
  /// stays out until the later of its stored end and the new one; `held_entry` says which reason it keeps.
  pub fn record(
    &self,
    key: QuotaBucketKey,
    reason: CooldownReason,
    detail: &str,
    resets_at: Option<UtcDateTime>,
    now: UtcDateTime,
  ) -> anyhow::Result<LedgerEntry> {
    let out_until = resets_at.unwrap_or_else(|| UtcDateTime::from(now.into_inner() + DEFAULT_COOLDOWN));
    let _lock = self.lock()?;
    let mut buckets = self.read()?;
    let auth_refused_until = (reason == CooldownReason::AuthRefused).then_some(out_until);
    let incoming = LedgerEntry { out_until, auth_refused_until, reason, detail: detail.to_string(), recorded_at: now };
    let entry = held_entry(buckets.get(&key), incoming, now);
    if buckets.get(&key) == Some(&entry) {
      return Ok(entry);
    }
    buckets.insert(key, entry.clone());
    self.write(buckets)?;
    Ok(entry)
  }

  /// Remove the bucket's entry, so that the bucket is selectable at once. No production path calls this.
  pub fn clear(&self, key: &QuotaBucketKey) -> anyhow::Result<()> {
    let _lock = self.lock()?;
    let mut buckets = self.read()?;
    if buckets.remove(key).is_some() {
      self.write(buckets)?;
    }
    Ok(())
  }

  /// Take the exclusive lock that serializes every process's read-merge-write of the ledger file.
  fn lock(&self) -> anyhow::Result<fsutil::ExclusiveLock> {
    let file_name = self.path.file_name().expect("the ledger path names a file").to_string_lossy().into_owned();
    let lock_path = self.path.with_file_name(format!("{file_name}{LOCK_SUFFIX}"));
    fs::create_dir_all(self.path.parent().expect("the ledger path has a state directory"))?;
    fsutil::lock_exclusive(&lock_path).with_context(|| format!("locking {}", self.path.display()))
  }

  /// The file's buckets as they are now. A missing file is empty; the cache serves a file whose identity is unchanged.
  fn read(&self) -> anyhow::Result<BTreeMap<QuotaBucketKey, LedgerEntry>> {
    let mut cache = self.cache.lock().expect("the quota ledger cache is not poisoned");
    let metadata = match fs::metadata(&self.path) {
      Ok(metadata) => metadata,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
        *cache = None;
        return Ok(BTreeMap::new());
      }
      Err(error) => return Err(error).with_context(|| format!("reading {}", self.path.display())),
    };
    let identity = FileIdentity {
      inode: metadata.ino(),
      mtime: metadata.modified().with_context(|| format!("reading the mtime of {}", self.path.display()))?,
    };
    if let Some(cached) = cache.as_ref()
      && cached.identity == identity
    {
      return Ok(cached.buckets.clone());
    }
    let buckets = parse(&self.path)?;
    *cache = Some(Cached { identity, buckets: buckets.clone() });
    Ok(buckets)
  }

  /// Replace the file with `buckets`, synced and renamed into place. The caller holds the lock.
  fn write(&self, buckets: BTreeMap<QuotaBucketKey, LedgerEntry>) -> anyhow::Result<()> {
    let file = LedgerFile { version: LEDGER_VERSION, buckets };
    let text = serde_json::to_string_pretty(&file).context("serializing the quota ledger")?;
    fsutil::atomic_write_text_synced(&self.path, &text).with_context(|| format!("writing {}", self.path.display()))?;
    *self.cache.lock().expect("the quota ledger cache is not poisoned") = None;
    Ok(())
  }
}

/// The entry a record leaves on its bucket at `now`. The bucket stays out until the later of the stored end and the
/// incoming one.
///
/// A login refusal holds the bucket's reason while the bucket is out. The access refusal that the run which ended on
/// the refused login records does not replace it, and a login refusal replaces an access refusal. Any other pair keeps
/// the entry with the later end, and a tie goes to the incoming record.
fn held_entry(stored: Option<&LedgerEntry>, incoming: LedgerEntry, now: UtcDateTime) -> LedgerEntry {
  let Some(stored) = stored.filter(|stored| stored.out_until > now) else {
    return incoming;
  };
  let out_until = stored.out_until.max(incoming.out_until);
  let auth_refused_until = auth_refusal_until(stored, now).into_iter().chain(auth_refusal_until(&incoming, now)).max();
  let holder = match (stored.reason, incoming.reason) {
    (CooldownReason::AuthRefused, CooldownReason::AccessRefused) => stored.clone(),
    (CooldownReason::AccessRefused, CooldownReason::AuthRefused) => incoming,
    _ if stored.out_until > incoming.out_until => stored.clone(),
    _ => incoming,
  };
  LedgerEntry { out_until, auth_refused_until, ..holder }
}

/// The active authentication cooldown, deriving the original 30-minute end for entries written before it had its own end.
fn auth_refusal_until(entry: &LedgerEntry, now: UtcDateTime) -> Option<UtcDateTime> {
  let until = entry.auth_refused_until.or_else(|| {
    (entry.reason == CooldownReason::AuthRefused)
      .then(|| UtcDateTime::from(entry.recorded_at.into_inner() + DEFAULT_COOLDOWN))
  })?;
  (until > now).then_some(until)
}

/// Parse the ledger file. Corrupt JSON, an unknown version, or any read error is an error that names the file.
fn parse(path: &Path) -> anyhow::Result<BTreeMap<QuotaBucketKey, LedgerEntry>> {
  let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
  let file: LedgerFile = serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
  if file.version != LEDGER_VERSION {
    bail!("{} has ledger version {}; this server reads version {LEDGER_VERSION}", path.display(), file.version);
  }
  Ok(file.buckets)
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;
  use std::thread;

  use super::*;

  fn at(text: &str) -> UtcDateTime {
    UtcDateTime::parse(text).unwrap()
  }

  fn bucket(index: usize) -> QuotaBucketKey {
    QuotaBucketKey::Account { provider: "claude".into(), account: format!("t{index}"), scope: "*".into() }
  }

  fn ledger_path(home: &Path) -> PathBuf {
    home::quota_ledger_path(home)
  }

  #[test]
  fn an_absent_file_is_an_empty_ledger() {
    let home = tempfile::tempdir().unwrap();
    let ledger = QuotaLedger::open(home.path());
    assert_eq!(ledger.active(&bucket(0), at("2026-12-04T10:00:00Z")).unwrap(), None);
    assert!(!ledger_path(home.path()).exists(), "a read creates no file");
  }

  #[test]
  fn a_recorded_cooldown_lasts_until_the_stated_reset_and_then_expires() {
    let home = tempfile::tempdir().unwrap();
    let ledger = QuotaLedger::open(home.path());
    let now = at("2026-12-04T10:00:00Z");
    let entry = ledger
      .record(bucket(0), CooldownReason::QuotaError, "rate limit", Some(at("2026-12-04T19:00:00Z")), now)
      .unwrap();
    assert_eq!(entry.out_until, at("2026-12-04T19:00:00Z"));
    assert!(ledger.active(&bucket(0), at("2026-12-04T18:59:00Z")).unwrap().is_some());
    assert!(ledger.active(&bucket(0), at("2026-12-04T19:00:00Z")).unwrap().is_none(), "the reset ends the cooldown");
  }

  #[test]
  fn an_error_without_a_reset_is_held_for_the_default_cooldown() {
    let home = tempfile::tempdir().unwrap();
    let ledger = QuotaLedger::open(home.path());
    let now = at("2026-12-04T10:00:00Z");
    let quota = ledger.record(bucket(0), CooldownReason::QuotaError, "quota", None, now).unwrap();
    assert_eq!(quota.out_until, at("2026-12-04T10:30:00Z"));
    let auth = ledger.record(bucket(1), CooldownReason::AuthRefused, "401", None, now).unwrap();
    assert_eq!(auth.out_until, at("2026-12-04T10:30:00Z"));
    assert_eq!(auth.reason, CooldownReason::AuthRefused);
  }

  #[test]
  fn the_later_end_wins_for_a_bucket_that_is_already_out() {
    let home = tempfile::tempdir().unwrap();
    let ledger = QuotaLedger::open(home.path());
    let now = at("2026-12-04T10:00:00Z");
    ledger.record(bucket(0), CooldownReason::QuotaError, "first", Some(at("2026-12-04T19:00:00Z")), now).unwrap();
    let earlier =
      ledger.record(bucket(0), CooldownReason::QuotaError, "earlier", Some(at("2026-12-04T18:00:00Z")), now).unwrap();
    assert_eq!(earlier.out_until, at("2026-12-04T19:00:00Z"), "an earlier end does not shorten the cooldown");
    assert_eq!(earlier.detail, "first");

    let later =
      ledger.record(bucket(0), CooldownReason::AccessRefused, "later", Some(at("2026-12-04T20:00:00Z")), now).unwrap();
    assert_eq!(later.out_until, at("2026-12-04T20:00:00Z"));
    assert_eq!(later.reason, CooldownReason::AccessRefused);
  }

  #[test]
  fn an_auth_refusal_keeps_its_own_end_inside_a_longer_bucket_hold() {
    let home = tempfile::tempdir().unwrap();
    let ledger = QuotaLedger::open(home.path());
    let now = at("2026-12-04T10:00:00Z");
    let reset = at("2026-12-07T10:00:00Z");
    ledger.record(bucket(0), CooldownReason::QuotaError, "weekly quota", Some(reset), now).unwrap();
    let auth = ledger.record(bucket(0), CooldownReason::AuthRefused, "401", None, at("2026-12-04T10:01:00Z")).unwrap();
    assert_eq!(auth.reason, CooldownReason::QuotaError, "the later quota hold still owns selection");
    assert_eq!(auth.out_until, reset);

    let access = ledger
      .record(bucket(0), CooldownReason::AccessRefused, "refused access", Some(reset), at("2026-12-04T10:01:01Z"))
      .unwrap();
    assert_eq!(access.reason, CooldownReason::AccessRefused);
    assert!(ledger.has_active_auth_refusal(&bucket(0), at("2026-12-04T10:29:00Z")).unwrap());
    assert!(!ledger.has_active_auth_refusal(&bucket(0), at("2026-12-04T10:31:00Z")).unwrap());
    assert!(ledger.active(&bucket(0), at("2026-12-04T10:31:00Z")).unwrap().is_some());

    let restarted = QuotaLedger::open(home.path());
    assert!(!restarted.has_active_auth_refusal(&bucket(0), at("2026-12-04T10:31:00Z")).unwrap());
    assert!(restarted.active(&bucket(0), at("2026-12-04T10:31:00Z")).unwrap().is_some());
  }

  #[test]
  fn a_legacy_auth_refusal_uses_its_original_cooldown_end() {
    let legacy = LedgerEntry {
      out_until: at("2026-12-04T11:00:00Z"),
      auth_refused_until: None,
      reason: CooldownReason::AuthRefused,
      detail: "401".to_string(),
      recorded_at: at("2026-12-04T10:00:00Z"),
    };
    assert_eq!(auth_refusal_until(&legacy, at("2026-12-04T10:29:00Z")), Some(at("2026-12-04T10:30:00Z")));
    assert_eq!(auth_refusal_until(&legacy, at("2026-12-04T10:31:00Z")), None);
  }

  #[test]
  fn a_login_refusal_keeps_its_reason_against_the_access_refusal_its_run_records() {
    let home = tempfile::tempdir().unwrap();
    let ledger = QuotaLedger::open(home.path());
    let now = at("2026-12-04T10:00:00Z");
    let refused = ledger.record(bucket(0), CooldownReason::AuthRefused, "401", None, now).unwrap();
    // The run that ended on the refused login records its access refusal, ending when the refusal ends.
    let access = ledger
      .record(
        bucket(0),
        CooldownReason::AccessRefused,
        "refused access",
        Some(refused.out_until),
        at("2026-12-04T10:00:01Z"),
      )
      .unwrap();
    assert_eq!(access, refused, "a same-end access refusal leaves the login refusal as it was");

    let later = ledger
      .record(
        bucket(0),
        CooldownReason::AccessRefused,
        "refused access",
        Some(at("2026-12-04T11:00:00Z")),
        at("2026-12-04T10:00:02Z"),
      )
      .unwrap();
    assert_eq!(later.reason, CooldownReason::AuthRefused, "a later access refusal keeps the login refusal's reason");
    assert_eq!(later.out_until, at("2026-12-04T11:00:00Z"), "and the bucket stays out until the later end");
  }

  #[test]
  fn a_login_refusal_takes_over_an_access_refusal_and_an_expired_login_refusal_holds_nothing() {
    let home = tempfile::tempdir().unwrap();
    let ledger = QuotaLedger::open(home.path());
    let now = at("2026-12-04T10:00:00Z");
    ledger.record(bucket(0), CooldownReason::AccessRefused, "refused access", None, now).unwrap();
    let refused = ledger.record(bucket(0), CooldownReason::AuthRefused, "401", None, now).unwrap();
    assert_eq!(refused.reason, CooldownReason::AuthRefused);

    // The login refusal ended at 10:30, so a later access refusal is the bucket's reason.
    let access = ledger
      .record(
        bucket(0),
        CooldownReason::AccessRefused,
        "refused access",
        Some(at("2026-12-04T12:00:00Z")),
        at("2026-12-04T11:00:00Z"),
      )
      .unwrap();
    assert_eq!(access.reason, CooldownReason::AccessRefused, "an expired login refusal holds nothing");
  }

  #[test]
  fn an_explicit_clear_makes_the_bucket_selectable_again() {
    let home = tempfile::tempdir().unwrap();
    let ledger = QuotaLedger::open(home.path());
    let now = at("2026-12-04T10:00:00Z");
    ledger.record(bucket(0), CooldownReason::AuthRefused, "401", None, now).unwrap();
    ledger.clear(&bucket(0)).unwrap();
    assert_eq!(ledger.active(&bucket(0), now).unwrap(), None);
    ledger.clear(&bucket(7)).unwrap();
  }

  #[test]
  fn an_entry_survives_a_restart_and_a_second_handle_reloads_a_rewritten_file() {
    let home = tempfile::tempdir().unwrap();
    let now = at("2026-12-04T10:00:00Z");
    QuotaLedger::open(home.path())
      .record(bucket(0), CooldownReason::QuotaError, "quota", Some(at("2026-12-04T19:00:00Z")), now)
      .unwrap();
    let restarted = QuotaLedger::open(home.path());
    assert!(restarted.active(&bucket(0), now).unwrap().is_some());

    QuotaLedger::open(home.path()).clear(&bucket(0)).unwrap();
    assert_eq!(restarted.active(&bucket(0), now).unwrap(), None, "the cached copy reloads after the rewrite");
  }

  #[test]
  fn a_corrupt_file_an_unknown_version_and_an_unreadable_file_each_fail_fast() {
    let home = tempfile::tempdir().unwrap();
    let path = ledger_path(home.path());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let now = at("2026-12-04T10:00:00Z");
    let ledger = QuotaLedger::open(home.path());

    fs::write(&path, "{\"version\": 1, \"buckets\": ").unwrap();
    let error = ledger.active(&bucket(0), now).unwrap_err();
    assert!(format!("{error:#}").contains("parsing"), "{error:#}");

    fs::write(&path, "{\"version\": 2, \"buckets\": {}}").unwrap();
    let error = ledger.active(&bucket(0), now).unwrap_err();
    assert!(format!("{error:#}").contains("ledger version 2"), "{error:#}");

    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(ledger.active(&bucket(0), now).is_err(), "a read error is not an empty ledger");
    assert!(ledger.record(bucket(0), CooldownReason::QuotaError, "x", None, now).is_err());
  }

  #[test]
  fn writers_on_separate_handles_lose_no_entry() {
    let home = tempfile::tempdir().unwrap();
    let home_path = Arc::new(home.path().to_path_buf());
    let now = at("2026-12-04T10:00:00Z");
    let threads = (0..8)
      .map(|thread_index| {
        let home_path = Arc::clone(&home_path);
        thread::spawn(move || {
          let ledger = QuotaLedger::open(&home_path);
          // Five records per writer keep the test under the 0.1 s unit-test time budget: the fsync per record
          // dominates, and the strength of the test is the eight concurrent handles, not the per-handle count.
          for index in 0..5 {
            let key = bucket(thread_index * 100 + index);
            ledger.record(key, CooldownReason::QuotaError, "burst", None, now).unwrap();
          }
        })
      })
      .collect::<Vec<_>>();
    for handle in threads {
      handle.join().unwrap();
    }
    let ledger = QuotaLedger::open(home.path());
    let missing = (0..8)
      .flat_map(|thread_index| (0..5).map(move |index| thread_index * 100 + index))
      .filter(|index| ledger.active(&bucket(*index), now).unwrap().is_none())
      .count();
    assert_eq!(missing, 0, "every write from every handle is in the file");
  }

  /// The child of [`writers_in_separate_processes_lose_no_entry`]: it writes the buckets of its index when the
  /// parent names its home, and does nothing in a normal test run.
  #[test]
  fn multi_process_child() {
    let Ok(home) = std::env::var("QUOTA_LEDGER_CHILD_HOME") else { return };
    let index: usize = std::env::var("QUOTA_LEDGER_CHILD_INDEX").unwrap().parse().unwrap();
    let ledger = QuotaLedger::open(Path::new(&home));
    let now = at("2026-12-04T10:00:00Z");
    for entry in 0..20 {
      ledger.record(bucket(index * 100 + entry), CooldownReason::QuotaError, "child", None, now).unwrap();
    }
  }

  #[ignore = "integration"]
  #[test]
  fn writers_in_separate_processes_lose_no_entry() {
    let home = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    let children = (0..4)
      .map(|index| {
        std::process::Command::new(&exe)
          .args(["--exact", "quota_ledger::tests::multi_process_child", "--test-threads=1"])
          .env("QUOTA_LEDGER_CHILD_HOME", home.path())
          .env("QUOTA_LEDGER_CHILD_INDEX", index.to_string())
          .spawn()
          .unwrap()
      })
      .collect::<Vec<_>>();
    for mut child in children {
      assert!(child.wait().unwrap().success(), "a writer process failed");
    }
    let ledger = QuotaLedger::open(home.path());
    let now = at("2026-12-04T10:00:00Z");
    let missing = (0..4)
      .flat_map(|index| (0..20).map(move |entry| index * 100 + entry))
      .filter(|index| ledger.active(&bucket(*index), now).unwrap().is_none())
      .count();
    assert_eq!(missing, 0, "every write from every process is in the file");
  }
}
