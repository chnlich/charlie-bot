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
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use anyhow::{Context, bail};
use charliebot_core::event_types::{
  QUOTA_REASON_ACCESS_REFUSED, QUOTA_REASON_ITERATION_FAILURE, QUOTA_REASON_QUOTA_ERROR,
  QUOTA_REASON_TIMEOUT,
};
use charliebot_core::fsutil;
use charliebot_core::fsutil::ExclusiveLock;
use charliebot_core::home;
use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::utc_datetime::UtcDateTime;
use serde::{Deserialize, Serialize};
use time::Duration;

use crate::provider_refusal::is_budget_refusal;

/// The version of the ledger file. A file that names another version is refused.
pub const LEDGER_VERSION: u32 = 1;

/// The cooldown of an error that states no reset, other than a spent budget.
pub const DEFAULT_COOLDOWN: Duration = Duration::minutes(30);

/// The cooldown of a spent gateway budget, whose refusal states no reset. The budget comes back only by a hand reset or
/// at the start of a month, and each try of a spent key costs a turn minutes of the CLI's own retries, so the hold is
/// long enough to keep those tries few.
pub const BUDGET_COOLDOWN: Duration = Duration::hours(2);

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
  /// Why the bucket is out.
  pub reason: CooldownReason,
  /// The error text that the cooldown came from.
  pub detail: String,
  /// When the cooldown was recorded.
  pub recorded_at: UtcDateTime,
}

/// The ledger file's shape: a version and the buckets, keyed by their canonical text.
#[derive(Serialize, Deserialize)]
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
  /// The holds this process recorded on overage, each with the instant it ends. The file does not carry this mark,
  /// so a process that starts after the hold was recorded reads the hold as a plain quota error.
  overage: Mutex<BTreeMap<QuotaBucketKey, UtcDateTime>>,
}

impl QuotaLedger {
  /// The ledger of `home`. Nothing is read until a method needs it.
  pub fn open(home: &Path) -> Self {
    Self {
      path: home::quota_ledger_path(home),
      cache: Mutex::new(None),
      overage: Mutex::new(BTreeMap::new()),
    }
  }

  /// The bucket's entry when it is still out at `now`, or `None` when the bucket is selectable.
  /// The entry the bucket holds, whether or not its cooldown has passed. Selection reads [`Self::active`] instead.
  pub fn stored(&self, key: &QuotaBucketKey) -> anyhow::Result<Option<LedgerEntry>> {
    Ok(self.read()?.get(key).cloned())
  }

  /// The entry that holds the bucket out at `now`, if any.
  pub fn active(
    &self,
    key: &QuotaBucketKey,
    now: UtcDateTime,
  ) -> anyhow::Result<Option<LedgerEntry>> {
    Ok(self.stored(key)?.filter(|entry| entry.out_until > now))
  }

  /// The active account buckets of one login of `provider` at `now`, each with its entry, in key order. Option and
  /// endpoint buckets are not account buckets and are left out.
  pub fn active_for_account(
    &self,
    provider: &str,
    label: &str,
    now: UtcDateTime,
  ) -> anyhow::Result<Vec<(QuotaBucketKey, LedgerEntry)>> {
    Ok(
      self
        .read()?
        .into_iter()
        .filter(|(key, entry)| {
          entry.out_until > now
            && matches!(key, QuotaBucketKey::Account { provider: bucket_provider, account, .. }
              if bucket_provider == provider && account == label)
        })
        .collect(),
    )
  }

  /// Hold `key` out after a failure at `now`, and return the entry the bucket holds afterwards.
  ///
  /// The cooldown ends at `resets_at` when the source states one. Otherwise it lasts [`BUDGET_COOLDOWN`] for a quota
  /// error whose `detail` is a spent budget, and [`DEFAULT_COOLDOWN`] for every other error. A bucket that
  /// is already out until a later instant keeps that entry: the later end wins. The kept entry takes `now` as its
  /// `recorded_at`, so a usage reading sampled before this failure does not lift it. Entries whose cooldown has passed are
  /// pruned on each write, so the file holds only the cooldowns still in force.
  pub fn record(
    &self,
    key: QuotaBucketKey,
    reason: CooldownReason,
    detail: &str,
    resets_at: Option<UtcDateTime>,
    now: UtcDateTime,
  ) -> anyhow::Result<LedgerEntry> {
    self.hold(key, reason, detail, resets_at, now, false)
  }

  /// Hold `key` out after a quota rejection that the login's run keeps on its overage. The file records the hold as
  /// a quota error, as [`Self::record`] does; this process also marks it, so [`Self::is_overage`] reports the login
  /// as drawing pay-as-you-go until the hold ends.
  pub fn record_overage(
    &self,
    key: QuotaBucketKey,
    detail: &str,
    resets_at: Option<UtcDateTime>,
    now: UtcDateTime,
  ) -> anyhow::Result<LedgerEntry> {
    self.hold(key, CooldownReason::QuotaError, detail, resets_at, now, true)
  }

  /// Whether `entry`, the hold that bucket `key` holds, is an overage hold this process recorded.
  pub fn is_overage(&self, key: &QuotaBucketKey, entry: &LedgerEntry) -> bool {
    self
      .overage
      .lock()
      .expect("the quota ledger overage marks are not poisoned")
      .get(key)
      .is_some_and(|out_until| *out_until == entry.out_until)
  }

  fn hold(
    &self,
    key: QuotaBucketKey,
    reason: CooldownReason,
    detail: &str,
    resets_at: Option<UtcDateTime>,
    now: UtcDateTime,
    overage: bool,
  ) -> anyhow::Result<LedgerEntry> {
    let out_until = resets_at.unwrap_or_else(|| {
      let cooldown = if reason == CooldownReason::QuotaError && is_budget_refusal(detail) {
        BUDGET_COOLDOWN
      } else {
        DEFAULT_COOLDOWN
      };
      UtcDateTime::from(now.into_inner() + cooldown)
    });
    let _lock = self.lock()?;
    let mut buckets = self.read()?;
    let before = buckets.len();
    buckets.retain(|_, entry| entry.out_until > now);
    let pruned = buckets.len() != before;
    if let Some(stored) = buckets.get_mut(&key)
      && stored.out_until > out_until
    {
      let refreshed = stored.recorded_at < now;
      stored.recorded_at = stored.recorded_at.max(now);
      let kept = stored.clone();
      if pruned || refreshed {
        self.write(buckets)?;
      }
      return Ok(kept);
    }
    let entry = LedgerEntry { out_until, reason, detail: detail.to_string(), recorded_at: now };
    buckets.insert(key.clone(), entry.clone());
    self.write(buckets)?;
    let mut overage_marks =
      self.overage.lock().expect("the quota ledger overage marks are not poisoned");
    overage_marks.remove(&key);
    if overage {
      overage_marks.insert(key, out_until);
    }
    Ok(entry)
  }

  /// Remove the bucket's entry, so that the bucket is selectable at once. A re-login's recovery calls this.
  pub fn clear(&self, key: &QuotaBucketKey) -> anyhow::Result<()> {
    let _lock = self.lock()?;
    let mut buckets = self.read()?;
    if buckets.remove(key).is_some() {
      self.write(buckets)?;
    }
    Ok(())
  }

  /// Take the exclusive lock that serializes every process's read-merge-write of the ledger file.
  fn lock(&self) -> anyhow::Result<ExclusiveLock> {
    let file_name =
      self.path.file_name().expect("the ledger path names a file").to_string_lossy().into_owned();
    let lock_path = self.path.with_file_name(format!("{file_name}{LOCK_SUFFIX}"));
    fs::create_dir_all(self.path.parent().expect("the ledger path has a state directory"))?;
    fsutil::lock_exclusive(&lock_path).with_context(|| format!("locking {}", self.path.display()))
  }

  /// The file's buckets as they are now. A missing file is empty; the cache serves a file whose identity is unchanged.
  fn read(&self) -> anyhow::Result<BTreeMap<QuotaBucketKey, LedgerEntry>> {
    let mut cache = self.cache.lock().expect("the quota ledger cache is not poisoned");
    let metadata = match fs::metadata(&self.path) {
      Ok(metadata) => metadata,
      Err(error) if error.kind() == ErrorKind::NotFound => {
        *cache = None;
        return Ok(BTreeMap::new());
      }
      Err(error) => return Err(error).with_context(|| format!("reading {}", self.path.display())),
    };
    let identity = FileIdentity {
      inode: metadata.ino(),
      mtime: metadata
        .modified()
        .with_context(|| format!("reading the mtime of {}", self.path.display()))?,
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
    fsutil::atomic_write_text_synced(&self.path, &text)
      .with_context(|| format!("writing {}", self.path.display()))?;
    *self.cache.lock().expect("the quota ledger cache is not poisoned") = None;
    Ok(())
  }
}

/// Parse the ledger file. Corrupt JSON, an unknown version, or any read error is an error that names the file.
fn parse(path: &Path) -> anyhow::Result<BTreeMap<QuotaBucketKey, LedgerEntry>> {
  let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
  let file: LedgerFile =
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
  if file.version != LEDGER_VERSION {
    bail!(
      "{} has ledger version {}; this server reads version {LEDGER_VERSION}",
      path.display(),
      file.version
    );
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
    QuotaBucketKey::Account {
      provider: "claude".into(),
      account: format!("t{index}"),
      scope: "*".into(),
    }
  }

  fn ledger_path(home: &Path) -> PathBuf {
    home::quota_ledger_path(home)
  }

  #[test]
  fn a_ledger_file_with_fields_a_newer_release_wrote_still_reads() {
    let home = tempfile::tempdir().unwrap();
    let path = ledger_path(home.path());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
      &path,
      r#"{"version":1,"future_field":{"nested":true},"buckets":{"account:claude:t0:*":{
          "out_until":"2026-12-04T19:00:00Z","reason":"quota_error","detail":"rate limit",
          "recorded_at":"2026-12-04T10:00:00Z","future_nested":1}}}"#,
    )
    .unwrap();
    let buckets = parse(&path).unwrap();
    let entry = buckets.get(&bucket(0)).expect("the written bucket reads");
    assert_eq!(entry.out_until, at("2026-12-04T19:00:00Z"));
    assert_eq!(entry.reason, CooldownReason::QuotaError);

    // The known fields round-trip through a write and a second read; the unknown fields are not written back.
    QuotaLedger::open(home.path()).write(buckets.clone()).unwrap();
    let written: serde_json::Value =
      serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert!(written.get("future_field").is_none(), "{written}");
    assert!(written["buckets"]["account:claude:t0:*"].get("future_nested").is_none(), "{written}");
    assert_eq!(parse(&path).unwrap(), buckets);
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
      .record(
        bucket(0),
        CooldownReason::QuotaError,
        "rate limit",
        Some(at("2026-12-04T19:00:00Z")),
        now,
      )
      .unwrap();
    assert_eq!(entry.out_until, at("2026-12-04T19:00:00Z"));
    assert!(ledger.active(&bucket(0), at("2026-12-04T18:59:00Z")).unwrap().is_some());
    assert!(
      ledger.active(&bucket(0), at("2026-12-04T19:00:00Z")).unwrap().is_none(),
      "the reset ends the cooldown"
    );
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
  fn a_spent_budget_without_a_reset_is_held_longer_than_a_rate_limit() {
    let home = tempfile::tempdir().unwrap();
    let ledger = QuotaLedger::open(home.path());
    let now = at("2026-12-04T10:00:00Z");
    for (index, detail, until) in [
      (0, "429 ExceededBudget: User=synthetic over budget.", "2026-12-04T12:00:00Z"),
      (1, "Budget has been exceeded! Current cost: 2, Max budget: 1", "2026-12-04T12:00:00Z"),
      (2, "API Error: 429 rate limit reached", "2026-12-04T10:30:00Z"),
    ] {
      let entry =
        ledger.record(bucket(index), CooldownReason::QuotaError, detail, None, now).unwrap();
      assert_eq!(entry.out_until, at(until), "{detail}");
    }
  }

  #[test]
  fn an_overage_mark_belongs_to_its_own_hold_and_a_later_plain_hold_replaces_it() {
    let home = tempfile::tempdir().unwrap();
    let ledger = QuotaLedger::open(home.path());
    let now = at("2026-12-04T10:00:00Z");
    let overage = ledger
      .record_overage(bucket(0), "rate limit", Some(at("2026-12-04T14:00:00Z")), now)
      .unwrap();
    assert!(ledger.is_overage(&bucket(0), &overage));
    let plain = ledger
      .record(bucket(0), CooldownReason::QuotaError, "quota", Some(at("2026-12-04T15:00:00Z")), now)
      .unwrap();
    assert!(!ledger.is_overage(&bucket(0), &plain), "a plain hold that ends later drops the mark");
    let kept = ledger
      .record_overage(bucket(0), "rate limit", Some(at("2026-12-04T14:30:00Z")), now)
      .unwrap();
    assert_eq!(kept, plain, "the later plain hold is kept, so the overage does not take it over");
    assert!(!ledger.is_overage(&bucket(0), &kept));
  }

  #[test]
  fn the_later_end_wins_for_a_bucket_that_is_already_out() {
    let home = tempfile::tempdir().unwrap();
    let ledger = QuotaLedger::open(home.path());
    let now = at("2026-12-04T10:00:00Z");
    ledger
      .record(bucket(0), CooldownReason::QuotaError, "first", Some(at("2026-12-04T19:00:00Z")), now)
      .unwrap();
    let earlier = ledger
      .record(
        bucket(0),
        CooldownReason::QuotaError,
        "earlier",
        Some(at("2026-12-04T18:00:00Z")),
        now,
      )
      .unwrap();
    assert_eq!(
      earlier.out_until,
      at("2026-12-04T19:00:00Z"),
      "an earlier end does not shorten the cooldown"
    );
    assert_eq!(earlier.detail, "first");
    let again = ledger
      .record(
        bucket(0),
        CooldownReason::QuotaError,
        "again",
        Some(at("2026-12-04T18:00:00Z")),
        at("2026-12-04T11:00:00Z"),
      )
      .unwrap();
    assert_eq!(
      (again.out_until, again.recorded_at),
      (at("2026-12-04T19:00:00Z"), at("2026-12-04T11:00:00Z")),
      "a later refusal is newer than a reading sampled before it"
    );

    let later = ledger
      .record(
        bucket(0),
        CooldownReason::AccessRefused,
        "later",
        Some(at("2026-12-04T20:00:00Z")),
        now,
      )
      .unwrap();
    assert_eq!(later.out_until, at("2026-12-04T20:00:00Z"));
    assert_eq!(later.reason, CooldownReason::AccessRefused);
  }

  #[test]
  fn a_write_prunes_the_cooldowns_that_have_passed() {
    let home = tempfile::tempdir().unwrap();
    let ledger = QuotaLedger::open(home.path());
    let now = at("2026-12-04T10:00:00Z");
    ledger
      .record(
        bucket(0),
        CooldownReason::QuotaError,
        "expired",
        Some(at("2026-12-04T09:00:00Z")),
        now,
      )
      .unwrap();
    ledger
      .record(
        bucket(1),
        CooldownReason::QuotaError,
        "active",
        Some(at("2026-12-04T19:00:00Z")),
        now,
      )
      .unwrap();
    assert!(
      ledger.stored(&bucket(0)).unwrap().is_none(),
      "the record of the next write removes the passed cooldown"
    );
    assert!(ledger.stored(&bucket(1)).unwrap().is_some());
  }

  #[test]
  fn active_for_account_lists_only_the_live_account_buckets_of_that_login() {
    let home = tempfile::tempdir().unwrap();
    let ledger = QuotaLedger::open(home.path());
    let now = at("2026-12-04T10:00:00Z");
    let login = |scope: &str| QuotaBucketKey::Account {
      provider: "claude".into(),
      account: "ext-3".into(),
      scope: scope.into(),
    };
    ledger
      .record(login("*"), CooldownReason::QuotaError, "all", Some(at("2026-12-04T11:00:00Z")), now)
      .unwrap();
    ledger
      .record(
        login("opus"),
        CooldownReason::QuotaError,
        "opus",
        Some(at("2026-12-04T12:00:00Z")),
        now,
      )
      .unwrap();
    ledger
      .record(
        login("sonnet"),
        CooldownReason::QuotaError,
        "passed",
        Some(at("2026-12-04T09:30:00Z")),
        now,
      )
      .unwrap();
    ledger
      .record(
        bucket(0),
        CooldownReason::QuotaError,
        "other login",
        Some(at("2026-12-04T11:00:00Z")),
        now,
      )
      .unwrap();
    ledger
      .record(
        QuotaBucketKey::Endpoint { provider: "claude".into(), endpoint: "oauth_refresh".into() },
        CooldownReason::QuotaError,
        "refresh",
        Some(at("2026-12-04T11:00:00Z")),
        now,
      )
      .unwrap();

    let active = ledger.active_for_account("claude", "ext-3", now).unwrap();
    let scopes = active
      .iter()
      .map(|(key, entry)| match key {
        QuotaBucketKey::Account { scope, .. } => (scope.as_str(), entry.reason),
        other => panic!("only account buckets are listed, got {other:?}"),
      })
      .collect::<Vec<_>>();
    assert_eq!(scopes, [("*", CooldownReason::QuotaError), ("opus", CooldownReason::QuotaError)]);
    assert!(
      ledger.active_for_account("claude", "ext-3", at("2026-12-04T11:00:00Z")).unwrap().len() == 1
    );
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
    assert_eq!(
      restarted.active(&bucket(0), now).unwrap(),
      None,
      "the cached copy reloads after the rewrite"
    );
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
          // Five records per writer keep the test under the 0.15 s unit-test time budget: the fsync
          // per record dominates, and the strength of the test is the eight concurrent handles, not
          // the per-handle count.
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
      ledger
        .record(bucket(index * 100 + entry), CooldownReason::QuotaError, "child", None, now)
        .unwrap();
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
