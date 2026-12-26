//! The plan-close cold read of `charliebot plan close --as completed`: one judge-class read that compares the
//! approved plan version and its understanding pages with the delivery report, recorded as a `plan_close`
//! cold-read check. The recorded submissions hold the close: findings exit 3 on the first two, a read with no
//! answer exits 1, and the third submission closes the plan whatever its read gave.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_compat::file_urls;
use charliebot_core::artifact_genre::Genre;
use charliebot_core::paths;
use charliebot_core::posix_path;
use charliebot_core::text_repr;
use charliebot_html::dom::{descendants, element_text, find, parse_dom};
use charliebot_store::layout::ARTIFACTS_DIR_NAME;
use charliebot_tasks::cold_read;
use charliebot_tasks::page_read::COLD_READ_CHECK_PATH;
use charliebot_tasks::plan_close_check;
use charliebot_tasks::plan_close_gate;
use charliebot_tasks::reply_rounds::{UNANSWERED_READ_BACKEND, unanswered_finding};
use serde_json::{Value, json};

use crate::plan_paths;

/// What the gated close decided once its read is recorded.
pub enum Gate {
  /// The close may post. `findings` is a third submission's findings, printed after the close lands; empty on a
  /// clean read.
  Proceed { findings: Vec<String> },
  /// The read's findings hold this submission: print each and exit 3.
  Held { findings: Vec<String> },
  /// The read gave no answer on a submission that is not the third: exit 1.
  Unanswered { reason: String },
}

/// Runs the plan-close read of a covered plan's `completed` close and records it. `plan` is the registry entry the
/// listing returned; `report` is the `--report` argument, a file inside the session directory.
pub fn gate(
  lazy_host: &LazyHost,
  session_id: &str,
  plan: &Value,
  report: Option<&str>,
) -> Result<Gate, CliExit> {
  let plan_id = plan.get("id").cloned().unwrap_or(Value::Null);
  let Some(report) = report else {
    return Err(CliExit::usage(format!(
      "closing plan {} as completed needs --report <file>: the delivery page or a text file with the \
       delivery text",
      text_repr::value_str(&plan_id)
    )));
  };
  let host = lazy_host.get().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let session_dir = host.cfg.sessions_dir().join(session_id);
  let report_file = session_file(&session_dir, report, "report")?;
  let digest = text_repr::sha256_bytes_hex(&report_file.bytes);
  let report_text = file_text(&report_file.path, &report_file.bytes)?;
  let plan_file = approved_version_file(plan)?;
  let plan_bytes = session_file(&session_dir, &plan_file, "plan version")?.bytes;
  let plan_source = String::from_utf8_lossy(&plan_bytes).into_owned();
  let plan_text = plan_close_check::html_text(&plan_source).map_err(anyhow_exit)?;
  let plan_dir = Path::new(&plan_file).parent().unwrap_or_else(|| Path::new(""));
  let understanding_texts =
    understanding_texts(&host.cfg.sessions_dir(), &session_dir, plan_dir, &plan_source)
      .map_err(anyhow_exit)?;
  let target = plan_close_gate::close_target(plan);
  match plan_close_check::read_close(host, &plan_text, &understanding_texts, &report_text) {
    Ok(reading) => {
      let submissions = record(
        session_id,
        &target,
        &digest,
        &reading.backend,
        Some(&reading.answer),
        &reading.findings,
      )?;
      if reading.findings.is_empty() || submissions >= 3 {
        Ok(Gate::Proceed { findings: reading.findings })
      } else {
        Ok(Gate::Held { findings: reading.findings })
      }
    }
    Err(reason) => {
      let finding = unanswered_finding(&reason);
      let submissions = record(
        session_id,
        &target,
        &digest,
        UNANSWERED_READ_BACKEND,
        None,
        std::slice::from_ref(&finding),
      )?;
      if submissions >= 3 {
        Ok(Gate::Proceed { findings: vec![finding] })
      } else {
        Ok(Gate::Unanswered { reason })
      }
    }
  }
}

/// A session file's bytes: `rel` must resolve inside the session directory, exist and be non-empty.
struct SessionFile {
  path: PathBuf,
  bytes: Vec<u8>,
}

fn session_file(session_dir: &Path, rel: &str, what: &str) -> Result<SessionFile, CliExit> {
  let (candidate, relative) =
    plan_paths::resolve_plan_file(session_dir, &posix_path::normpath(rel));
  if relative.is_none() {
    return Err(CliExit::error(format!("{what} {rel} resolves outside the session directory")));
  }
  let bytes = match fs::read(&candidate) {
    Ok(bytes) => bytes,
    Err(error) if error.kind() == ErrorKind::NotFound => {
      return Err(CliExit::error(format!("{what} {rel} not found inside the session directory")));
    }
    Err(error) => return Err(CliExit::error(format!("read {rel}: {error}"))),
  };
  if bytes.is_empty() {
    return Err(CliExit::error(format!("{what} {rel} is empty")));
  }
  Ok(SessionFile { path: candidate, bytes })
}

/// The text the close read sees of a session file: an HTML page reduced to its visible text, any other file as its
/// UTF-8 text.
fn file_text(path: &Path, bytes: &[u8]) -> Result<String, CliExit> {
  let source = String::from_utf8_lossy(bytes).into_owned();
  let is_html = path.extension().is_some_and(|extension| {
    extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
  });
  if is_html { plan_close_check::html_text(&source).map_err(anyhow_exit) } else { Ok(source) }
}

/// The registry path of the plan version its takeoff approved.
fn approved_version_file(plan: &Value) -> Result<String, CliExit> {
  let plan_id = plan.get("id").cloned().unwrap_or(Value::Null);
  let v = plan_close_gate::approved_version(plan).as_i64();
  let versions = plan.get("versions").and_then(Value::as_array);
  let file = v
    .zip(versions)
    .and_then(|(v, versions)| {
      versions.iter().find(|version| version.get("v").and_then(Value::as_i64) == Some(v))
    })
    .and_then(|version| version.get("file").and_then(Value::as_str))
    .map(str::to_owned);
  file.ok_or_else(|| {
    CliExit::error(format!(
      "plan {} has no version file for its approved version {}",
      text_repr::value_str(&plan_id),
      v.map_or_else(|| "?".to_string(), |v| v.to_string())
    ))
  })
}

/// The text of each understanding page that the plan's header chips name and a lookup finds. A page that no lookup
/// finds is named on stderr and left out, so a missing page never keeps the close from its read.
fn understanding_texts(
  sessions_dir: &Path,
  session_dir: &Path,
  plan_dir: &Path,
  plan_source: &str,
) -> anyhow::Result<Vec<String>> {
  let links = chip_links(plan_source)?;
  let mut texts = Vec::new();
  for name in understanding_pages(plan_source)? {
    match understanding_file(sessions_dir, session_dir, plan_dir, &links, &name) {
      Some(bytes) => {
        texts.push(plan_close_check::html_text(&String::from_utf8_lossy(&bytes))?);
      }
      None => eprintln!("understanding page {name} not found: its choices are not compared"),
    }
  }
  Ok(texts)
}

/// The bytes of the understanding page `name`: the first non-empty file of the one beside the plan's version file,
/// the one at the session root, and the ones that a chip link of that file name leads to.
fn understanding_file(
  sessions_dir: &Path,
  session_dir: &Path,
  plan_dir: &Path,
  links: &[PathBuf],
  name: &str,
) -> Option<Vec<u8>> {
  [plan_dir.join(name), PathBuf::from(name)]
    .iter()
    .find_map(|candidate| {
      session_file(session_dir, &candidate.to_string_lossy(), "understanding page").ok()
    })
    .map(|file| file.bytes)
    .or_else(|| {
      links
        .iter()
        .filter(|link| link.file_name().is_some_and(|file_name| file_name == name))
        .find_map(|link| artifact_bytes(sessions_dir, link))
    })
}

/// The bytes of `path` when it is a non-empty file inside the `artifacts` directory of a session under
/// `sessions_dir`. A chip link is plan text, so this check bounds what it can send to the model: symlinks resolve
/// before the containment check.
fn artifact_bytes(sessions_dir: &Path, path: &Path) -> Option<Vec<u8>> {
  let file = fs::canonicalize(path).ok()?;
  let below_sessions = file.strip_prefix(paths::realpath(sessions_dir)).ok()?;
  let mut parts = below_sessions.components().skip(1);
  if parts.next()?.as_os_str() != ARTIFACTS_DIR_NAME || !file.is_file() {
    return None;
  }
  fs::read(&file).ok().filter(|bytes| !bytes.is_empty())
}

/// The host files that the file-server links of a page's header meta chips name, in order.
fn chip_links(source: &str) -> anyhow::Result<Vec<PathBuf>> {
  let nodes = parse_dom(source)?;
  Ok(
    find(&nodes, 0, "span", &["mtag"])
      .into_iter()
      .flat_map(|chip| std::iter::once(chip).chain(descendants(&nodes, chip)))
      .filter_map(|index| nodes[index].attrs.get("href").and_then(Option::as_deref))
      .filter_map(file_urls::file_server_link_path)
      .collect(),
  )
}

/// Records one `plan_close` check and answers its submission count: the records of this plan and approved version
/// in the session, this one included.
fn record(
  session_id: &str,
  target: &str,
  report_sha256: &str,
  backend: &str,
  answer: Option<&str>,
  findings: &[String],
) -> Result<u64, CliExit> {
  let mut check = json!({
    "session_id": session_id,
    "name": cold_read::PLAN_CLOSE,
    "target": target,
    "backend": backend,
    "findings": findings,
    (cold_read::REPORT_SHA256_FIELD): report_sha256,
  });
  if let Some(answer) = answer {
    check["answer"] = json!(answer);
  }
  let response: Value = client::post_typed(COLD_READ_CHECK_PATH, &check, None, &[])?;
  response
    .get("submissions")
    .and_then(Value::as_u64)
    .ok_or_else(|| CliExit::error("the cold-read record answered no submission count"))
}

/// The `understanding_*.html` names a page's header meta chips carry, in order, each once: the chip text and the
/// attribute values of the chip and its descendants.
fn understanding_pages(source: &str) -> anyhow::Result<Vec<String>> {
  let nodes = parse_dom(source)?;
  let mut names: Vec<String> = Vec::new();
  for chip in find(&nodes, 0, "span", &["mtag"]) {
    let mut haystacks = vec![element_text(&nodes, chip)];
    for index in std::iter::once(chip).chain(descendants(&nodes, chip)) {
      haystacks.extend(nodes[index].attrs.values().flatten().cloned());
    }
    for name in haystacks.iter().flat_map(|text| scan_names(text)) {
      if !names.contains(&name) {
        names.push(name);
      }
    }
  }
  Ok(names)
}

/// The `understanding_*.html` file names inside `text`, in order.
fn scan_names(text: &str) -> Vec<String> {
  let prefix = Genre::Understanding.file_prefix();
  const SUFFIX: &str = ".html";
  let mut names = Vec::new();
  let mut rest = text;
  while let Some(at) = rest.find(prefix) {
    let after = &rest[at + prefix.len()..];
    let stem_len = after
      .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
      .unwrap_or(after.len());
    let stem = &after[..stem_len];
    let ends_name = |c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !stem.is_empty()
      && after[stem_len..]
        .strip_prefix(SUFFIX)
        .is_some_and(|tail| tail.chars().next().is_none_or(ends_name))
    {
      names.push(format!("{prefix}{stem}{SUFFIX}"));
    }
    rest = &rest[at + prefix.len()..];
  }
  names
}

fn anyhow_exit(error: anyhow::Error) -> CliExit {
  CliExit::error(format!("{error:#}"))
}

#[cfg(test)]
mod tests {
  use std::os::unix::fs::symlink;

  use super::*;

  #[test]
  fn the_chips_name_each_understanding_page_once() {
    let page = r#"<html><body><header>
      <span class="mtag">理解页 · <a href="https://h/x/artifacts/understanding_a_v1.html">understanding_a_v1.html</a></span>
      <span class="mtag">基线 · origin/main</span>
      <span class="mtag">again <a href="/y/understanding_a_v1.html">understanding_a_v1.html</a> and understanding_b_v2.html</span>
      </header><p>understanding_not_a_chip.html</p></body></html>"#;
    assert_eq!(
      understanding_pages(page).unwrap(),
      ["understanding_a_v1.html", "understanding_b_v2.html"]
    );
  }

  #[test]
  fn text_that_only_starts_like_a_page_name_names_none() {
    for text in [
      "understanding_page",
      "understanding_x 已答",
      "understanding_a.md",
      "understanding_a.htm中文",
    ] {
      assert!(scan_names(text).is_empty(), "{text:?}");
    }
  }

  #[test]
  fn a_page_without_chips_names_none() {
    assert!(understanding_pages("<html><body><p>no chips</p></body></html>").unwrap().is_empty());
  }

  #[test]
  fn a_chip_link_reads_only_from_a_sessions_artifacts() {
    let home = tempfile::tempdir().unwrap();
    let sessions = home.path().join("sessions");
    let own = sessions.join("own");
    let other = sessions.join("other/artifacts");
    fs::create_dir_all(&own).unwrap();
    fs::create_dir_all(&other).unwrap();
    let page = |path: &Path, body: &str| fs::write(path, format!("<p>{body}</p>")).unwrap();
    page(&other.join("understanding_valve_v1.html"), "Use the brass valve.");
    page(&home.path().join("understanding_outside_v1.html"), "outside");
    page(&sessions.join("other/understanding_data_v1.html"), "not an artifact");
    symlink(
      home.path().join("understanding_outside_v1.html"),
      other.join("understanding_link_v1.html"),
    )
    .unwrap();
    let chip = |path: PathBuf| {
      let name = path.file_name().unwrap().to_string_lossy().into_owned();
      let url = file_urls::mount_url(&path);
      format!(r#"<span class="mtag"><a href="https://h.example{url}">{name}</a></span>"#)
    };
    let plan = [
      chip(other.join("understanding_valve_v1.html")),
      chip(home.path().join("understanding_outside_v1.html")),
      chip(other.join("understanding_link_v1.html")),
      chip(sessions.join("other/understanding_data_v1.html")),
      chip(other.join("understanding_absent_v1.html")),
    ]
    .concat();

    let texts = understanding_texts(&sessions, &own, Path::new("artifacts"), &plan).unwrap();

    assert_eq!(texts, ["Use the brass valve."]);
  }

  #[test]
  fn the_approved_version_file_is_the_takeoffs_not_the_newest() {
    let plan = json!({
      "id": 2,
      "takeoff": {"v": 1, "at": "2026-12-26T00:00:00Z"},
      "versions": [
        {"v": 1, "file": "artifacts/plan_01.html"},
        {"v": 2, "file": "artifacts/plan_02.html"},
      ],
    });
    assert_eq!(approved_version_file(&plan).unwrap(), "artifacts/plan_01.html");
  }
}
