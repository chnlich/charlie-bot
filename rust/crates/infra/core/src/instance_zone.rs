//! The instance's time zone: the zone the usage ledger, the failure triage, the weekly recycle, the scheduled tasks'
//! default and the thread dates read calendar days in. `timezone:` in config.yaml names it. The default `local` names
//! the zone the host's `/etc/localtime` link points at. A config load resolves the name. The server installs it on each
//! load, so an edit that changes the zone reaches the next reload. Each CLI verb that reads calendar days installs it
//! after its own load.

use std::fmt::{Display, Formatter};
use std::path::Path;
use std::sync::RwLock;

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;

/// The `config.yaml` key that names the instance's time zone.
pub const TIMEZONE_KEY: &str = "timezone";

/// The configured value that names the zone the host's `/etc/localtime` link points at. It is the default.
pub const LOCAL_ZONE: &str = "local";

/// The link whose target names the host's zone.
pub const LOCALTIME_LINK: &str = "/etc/localtime";

/// The IANA name a config load resolved, which the server installed.
static INSTALLED: RwLock<Option<String>> = RwLock::new(None);

/// A zone that does not resolve, or a stamp that names no instant (`ZoneError`).
#[derive(Debug)]
pub struct ZoneError(String);

impl Display for ZoneError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    formatter.write_str(&self.0)
  }
}

impl std::error::Error for ZoneError {}

/// The IANA name of a configured zone. `local` names the zone the host's `/etc/localtime` link points at; any other
/// value must be an IANA zone that the time-zone database loads.
pub fn resolve(configured: &str) -> Result<String, ZoneError> {
  if configured == LOCAL_ZONE {
    return zone_of_localtime(Path::new(LOCALTIME_LINK));
  }
  load_iana(configured)?;
  Ok(configured.to_string())
}

/// The IANA name a `/etc/localtime`-style link points at: the text after its `/zoneinfo/` segment. A link that names
/// no IANA zone is an error, so `local` never resolves to a zone the host did not name.
pub fn zone_of_localtime(localtime: &Path) -> Result<String, ZoneError> {
  let target = std::fs::canonicalize(localtime)
    .map_err(|error| ZoneError(format!("{}: {error}", localtime.display())))?;
  let text = target.display().to_string();
  let name = text
    .rsplit_once("/zoneinfo/")
    .map(|(_, name)| name)
    .ok_or_else(|| ZoneError(format!("no '/zoneinfo/' segment in {text:?}")))?;
  load_iana(name)?;
  Ok(name.to_string())
}

fn load_iana(name: &str) -> Result<TimeZone, ZoneError> {
  TimeZone::get(name)
    .map_err(|error| ZoneError(format!("{name:?} is not an IANA time zone: {error}")))
}

/// Install `name`, an IANA name that `resolve` returned, as the instance zone.
pub fn install(name: &str) {
  *INSTALLED.write().expect("the instance zone lock is not poisoned") = Some(name.to_string());
}

/// The instance zone's IANA name: the installed one. A process that has loaded no config names no zone, so the host's
/// zone (`local`) applies.
pub fn current() -> String {
  let installed = INSTALLED.read().expect("the instance zone lock is not poisoned").clone();
  installed.unwrap_or_else(|| {
    resolve(LOCAL_ZONE).expect("the host's /etc/localtime link names an IANA zone")
  })
}

/// The instance zone (`zone`).
pub fn zone() -> Result<TimeZone, ZoneError> {
  load_iana(&current())
}

/// The `%Y-%m-%d %H:%M %Z` text of the instant `unix_seconds` names, in the instance zone.
pub fn stamp_text(unix_seconds: i64) -> Result<String, ZoneError> {
  let moment = Timestamp::from_second(unix_seconds)
    .map_err(|error| ZoneError(format!("{unix_seconds} is not an instant: {error}")))?;
  stamp(moment)
}

/// The instant in the instance zone, to the minute, with the zone abbreviation.
pub fn stamp(moment: Timestamp) -> Result<String, ZoneError> {
  Ok(moment.to_zoned(zone()?).strftime("%Y-%m-%d %H:%M %Z").to_string())
}

/// The calendar day of the instance zone that an instant falls in (`day_of`).
pub fn day_of(moment: Timestamp) -> Result<Date, ZoneError> {
  Ok(moment.to_zoned(zone()?).date())
}

/// The calendar day of the instance zone that a stored stamp holds (`day_of_stamp`). The server and the CLI write
/// stamps as UTC ISO forms with an offset or a `Z` suffix and an optional fraction. A stamp outside those forms names
/// no day.
pub fn day_of_stamp(text: &str) -> Result<Date, ZoneError> {
  let moment: Timestamp = text
    .parse()
    .map_err(|error| ZoneError(format!("stored stamp {text:?} is not an instant: {error}")))?;
  day_of(moment)
}

/// The `YYYY-MM-DD` text of the instance-zone day a stored stamp holds: `day_of_stamp` through `date_text`.
pub fn day_text_of_stamp(text: &str) -> Result<String, ZoneError> {
  day_of_stamp(text).map(date_text)
}

/// The `YYYY-MM-DD` text of a day, the form the day API's `date` query and the standing policies' `expires` dates
/// use. ISO dates compare as text the way they compare as dates.
pub fn date_text(date: Date) -> String {
  date.to_string()
}

#[cfg(test)]
mod tests {
  use super::*;

  fn install_los_angeles() {
    install("America/Los_Angeles");
  }

  #[test]
  fn a_utc_stamp_names_its_day_in_the_instance_zone() {
    install_los_angeles();
    // 06:59Z on 10-26 is still 10-25 in Los Angeles; 07:00Z is 10-26 (PDT, UTC-7).
    assert_eq!(day_of_stamp("2026-10-26T06:59:59.123456+00:00").unwrap().to_string(), "2026-10-25");
    assert_eq!(day_of_stamp("2026-10-26T07:00:00Z").unwrap().to_string(), "2026-10-26");
    // A PST winter stamp: 08:00Z is midnight in Los Angeles (UTC-8).
    assert_eq!(day_of_stamp("2026-11-05T08:00:00+00:00").unwrap().to_string(), "2026-11-05");
    assert_eq!(day_of_stamp("2026-11-05T07:59:59Z").unwrap().to_string(), "2026-11-04");
  }

  #[test]
  fn a_non_instant_stamp_names_no_day() {
    install_los_angeles();
    assert!(day_of_stamp("2026-10-26").is_err());
    assert!(day_of_stamp("not a stamp").is_err());
  }

  #[test]
  fn an_explicit_zone_resolves_to_itself_and_an_unknown_one_is_refused() {
    assert_eq!(resolve("America/Los_Angeles").unwrap(), "America/Los_Angeles");
    let unknown = resolve("Mars/Olympus").unwrap_err().to_string();
    assert!(unknown.contains("Mars/Olympus"), "{unknown}");
  }

  #[test]
  fn the_local_zone_resolves_to_the_zone_its_localtime_link_names() {
    let dir = tempfile::tempdir().unwrap();
    let link_to = |target: &str| {
      let zone = dir.path().join(target);
      std::fs::create_dir_all(zone.parent().unwrap()).unwrap();
      std::fs::write(&zone, b"TZif").unwrap();
      let link = dir.path().join(format!("localtime-{}", target.replace('/', "-")));
      std::os::unix::fs::symlink(&zone, &link).unwrap();
      link
    };

    assert_eq!(
      zone_of_localtime(&link_to("zoneinfo/America/Los_Angeles")).unwrap(),
      "America/Los_Angeles"
    );
    let unknown = zone_of_localtime(&link_to("zoneinfo/Mars/Olympus")).unwrap_err().to_string();
    assert!(unknown.contains("Mars/Olympus"), "{unknown}");
    let plain = dir.path().join("plain-file");
    std::fs::write(&plain, b"not a zone").unwrap();
    let outside = dir.path().join("localtime-outside");
    std::os::unix::fs::symlink(&plain, &outside).unwrap();
    assert!(
      zone_of_localtime(&outside).unwrap_err().to_string().contains("no '/zoneinfo/' segment")
    );
    let absent = zone_of_localtime(&dir.path().join("absent")).unwrap_err().to_string();
    assert!(absent.contains("absent"), "{absent}");
  }

  #[test]
  fn iso_dates_compare_as_text_the_way_they_compare_as_dates() {
    assert!(date_text("2026-11-15".parse().unwrap()).as_str() > "2026-11-14");
    assert!(date_text("2026-11-15".parse().unwrap()).as_str() <= "2026-11-15");
    assert!(date_text("2027-01-01".parse().unwrap()).as_str() > "2026-12-31");
  }
}
