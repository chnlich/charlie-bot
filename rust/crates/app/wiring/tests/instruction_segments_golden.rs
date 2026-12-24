use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;

use charliebot_core::RepoRoot;
use charliebot_core::test_support::synthetic_config;
use charliebot_services::turn::RuleSegment;
use charliebot_services::{HookError, Late, RuntimeHooks};
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde_json::{Map, Value, json};

/// One package's registration, over no late cells: the instruction segments read the config and the registry only.
type PackageRegister = fn(&mut RuntimeHooks) -> Result<(), HookError>;

const PACKAGES: [(&str, &str, PackageRegister); 3] = [
  ("web_reply", "features.web_reply", charliebot_web_reply::register),
  ("slack", "features.slack", |hooks| {
    charliebot_chat_threads::platforms::slack::register(hooks, &Late::default())
  }),
  ("discord", "features.discord", |hooks| {
    charliebot_chat_threads::platforms::discord::register(hooks, &Late::default())
  }),
];

macro_rules! checkout_case_group {
  ($name:ident, $checkout_name:literal, $group:literal) => {
    mod $name {
      #[test]
      fn web_reply() {
        super::assert_checkout_contributions_match_recorded_cases($checkout_name, $group, 0);
      }

      #[test]
      fn slack() {
        super::assert_checkout_contributions_match_recorded_cases($checkout_name, $group, 1);
      }

      #[test]
      fn discord() {
        super::assert_checkout_contributions_match_recorded_cases($checkout_name, $group, 2);
      }
    }
  };
}

checkout_case_group!(real_checkout_group_1, "real", 0);
checkout_case_group!(real_checkout_group_2, "real", 1);
checkout_case_group!(real_checkout_group_3, "real", 2);
checkout_case_group!(real_checkout_group_4, "real", 3);
checkout_case_group!(real_checkout_group_5, "real", 4);
checkout_case_group!(real_checkout_group_6, "real", 5);
checkout_case_group!(real_checkout_group_7, "real", 6);
checkout_case_group!(padded_checkout_group_1, "padded", 0);
checkout_case_group!(padded_checkout_group_2, "padded", 1);
checkout_case_group!(padded_checkout_group_3, "padded", 2);
checkout_case_group!(padded_checkout_group_4, "padded", 3);
checkout_case_group!(padded_checkout_group_5, "padded", 4);
checkout_case_group!(padded_checkout_group_6, "padded", 5);
checkout_case_group!(padded_checkout_group_7, "padded", 6);
checkout_case_group!(missing_web_reply_checkout_group_1, "without-web_reply.md", 0);
checkout_case_group!(missing_web_reply_checkout_group_2, "without-web_reply.md", 1);
checkout_case_group!(missing_web_reply_checkout_group_3, "without-web_reply.md", 2);
checkout_case_group!(missing_web_reply_checkout_group_4, "without-web_reply.md", 3);
checkout_case_group!(missing_web_reply_checkout_group_5, "without-web_reply.md", 4);
checkout_case_group!(missing_web_reply_checkout_group_6, "without-web_reply.md", 5);
checkout_case_group!(missing_web_reply_checkout_group_7, "without-web_reply.md", 6);
checkout_case_group!(missing_slack_scope_checkout_group_1, "without-slack_reply_scope.md", 0);
checkout_case_group!(missing_slack_scope_checkout_group_2, "without-slack_reply_scope.md", 1);
checkout_case_group!(missing_slack_scope_checkout_group_3, "without-slack_reply_scope.md", 2);
checkout_case_group!(missing_slack_scope_checkout_group_4, "without-slack_reply_scope.md", 3);
checkout_case_group!(missing_slack_scope_checkout_group_5, "without-slack_reply_scope.md", 4);
checkout_case_group!(missing_slack_scope_checkout_group_6, "without-slack_reply_scope.md", 5);
checkout_case_group!(missing_slack_scope_checkout_group_7, "without-slack_reply_scope.md", 6);
checkout_case_group!(missing_discord_scope_checkout_group_1, "without-discord_reply_scope.md", 0);
checkout_case_group!(missing_discord_scope_checkout_group_2, "without-discord_reply_scope.md", 1);
checkout_case_group!(missing_discord_scope_checkout_group_3, "without-discord_reply_scope.md", 2);
checkout_case_group!(missing_discord_scope_checkout_group_4, "without-discord_reply_scope.md", 3);
checkout_case_group!(missing_discord_scope_checkout_group_5, "without-discord_reply_scope.md", 4);
checkout_case_group!(missing_discord_scope_checkout_group_6, "without-discord_reply_scope.md", 5);
checkout_case_group!(missing_discord_scope_checkout_group_7, "without-discord_reply_scope.md", 6);
checkout_case_group!(missing_thread_redline_checkout_group_1, "without-thread_reply_redline.md", 0);
checkout_case_group!(missing_thread_redline_checkout_group_2, "without-thread_reply_redline.md", 1);
checkout_case_group!(missing_thread_redline_checkout_group_3, "without-thread_reply_redline.md", 2);
checkout_case_group!(missing_thread_redline_checkout_group_4, "without-thread_reply_redline.md", 3);
checkout_case_group!(missing_thread_redline_checkout_group_5, "without-thread_reply_redline.md", 4);
checkout_case_group!(missing_thread_redline_checkout_group_6, "without-thread_reply_redline.md", 5);
checkout_case_group!(missing_thread_redline_checkout_group_7, "without-thread_reply_redline.md", 6);
checkout_case_group!(missing_thread_format_checkout_group_1, "without-thread_reply_format.md", 0);
checkout_case_group!(missing_thread_format_checkout_group_2, "without-thread_reply_format.md", 1);
checkout_case_group!(missing_thread_format_checkout_group_3, "without-thread_reply_format.md", 2);
checkout_case_group!(missing_thread_format_checkout_group_4, "without-thread_reply_format.md", 3);
checkout_case_group!(missing_thread_format_checkout_group_5, "without-thread_reply_format.md", 4);
checkout_case_group!(missing_thread_format_checkout_group_6, "without-thread_reply_format.md", 5);
checkout_case_group!(missing_thread_format_checkout_group_7, "without-thread_reply_format.md", 6);

fn assert_checkout_contributions_match_recorded_cases(
  checkout_name: &str,
  group: usize,
  package_index: usize,
) {
  let mut decoder = GzDecoder::new(checkout_fixture(checkout_name));
  let mut fixture_text = String::new();
  decoder.read_to_string(&mut fixture_text).unwrap();
  let fixture: Value = serde_json::from_str(&fixture_text).unwrap();
  assert_eq!(fixture["base_commit"], "a38465e7d85ab9d91f4034022532a412e30ffff7");
  let cases = fixture["cases"].as_array().unwrap();
  assert_eq!(cases.len(), 21);
  let (key, package, register) = PACKAGES[package_index];
  let registry = registered_package(package, register);

  let root = tempfile::tempdir().unwrap();
  let checkouts = fixture["checkouts"].as_object().unwrap();
  assert_eq!(checkouts.len(), 1);
  let documents = checkouts.get(checkout_name).expect("the checkout is recorded");
  let prompts = root.path().join(checkout_name).join("prompts");
  fs::create_dir_all(&prompts).unwrap();
  for (document, text) in documents.as_object().unwrap() {
    fs::write(prompts.join(document), text.as_str().unwrap()).unwrap();
  }

  if checkout_name == "real" && group == 0 {
    let segment_answers = cases
      .iter()
      .filter(|case| {
        case["expected"][key]["segments"].as_array().is_some_and(|segments| !segments.is_empty())
      })
      .count();
    assert!(segment_answers > 0, "{key} records segment answers");
  }

  let cases_for_checkout = cases
    .iter()
    .filter(|case| case["checkout"].as_str() == Some(checkout_name))
    .collect::<Vec<_>>();
  assert_eq!(cases_for_checkout.len(), 21);
  let group_start = group * 3;
  let group_end = group_start + 3;
  let root_text = root.path().to_string_lossy();
  if checkout_name == "without-web_reply.md" && key == "web_reply" && group == 0 {
    let expected_failures = cases
      .iter()
      .filter(|case| {
        case["checkout"].as_str() == Some(checkout_name)
          && case["expected"]["web_reply"].get("error").is_some()
      })
      .count();
    assert_eq!(expected_failures, 5);
  }
  let group_cases = cases_for_checkout[group_start..group_end].iter().copied();
  for case in group_cases {
    let repo_path = root.path().join(checkout_name);
    let actual = rust_answer(case, &repo_path, &registry);
    let expected = &case["expected"][key];
    if checkout_name == "without-web_reply.md"
      && key == "web_reply"
      && expected.get("error").is_some()
    {
      assert!(
        actual.get("error").is_some(),
        "expected the missing prompt to fail on both sides: case={case:?} python={expected} rust={actual}"
      );
    } else if !matches_materialized_paths(expected, &actual, &root_text) {
      panic!(
        "recorded Python contribution differs: checkout={checkout_name} case={case:?} key={key} expected={expected} actual={actual}"
      );
    }
  }
}

fn checkout_fixture(checkout_name: &str) -> &'static [u8] {
  match checkout_name {
    "real" => include_bytes!("fixtures/instruction_segments_golden/real.json.gz").as_slice(),
    "padded" => include_bytes!("fixtures/instruction_segments_golden/padded.json.gz").as_slice(),
    "without-web_reply.md" => {
      include_bytes!("fixtures/instruction_segments_golden/without-web_reply.md.json.gz").as_slice()
    }
    "without-slack_reply_scope.md" => {
      include_bytes!("fixtures/instruction_segments_golden/without-slack_reply_scope.md.json.gz")
        .as_slice()
    }
    "without-discord_reply_scope.md" => {
      include_bytes!("fixtures/instruction_segments_golden/without-discord_reply_scope.md.json.gz")
        .as_slice()
    }
    "without-thread_reply_redline.md" => {
      include_bytes!("fixtures/instruction_segments_golden/without-thread_reply_redline.md.json.gz")
        .as_slice()
    }
    "without-thread_reply_format.md" => {
      include_bytes!("fixtures/instruction_segments_golden/without-thread_reply_format.md.json.gz")
        .as_slice()
    }
    _ => unreachable!(),
  }
}

fn registered_package(package: &'static str, register: PackageRegister) -> RuntimeHooks {
  for (platform, field) in
    [("slack", "slack_origin"), ("discord", "discord_origin"), ("feishu", "feishu_origin")]
  {
    charliebot_services::thread_origin::register_origin_field(platform, field);
  }
  let mut registry = RuntimeHooks::new();
  registry.install_package(package, register).unwrap();
  registry
}

fn rust_answer(case: &Value, repo_path: &Path, registry: &RuntimeHooks) -> Value {
  let session = &case["session"];
  let profile = match session["profile"].as_str().unwrap() {
    "manager" => TaskProfile::Manager,
    "worker" => TaskProfile::Worker,
    other => panic!("unknown recorded profile {other:?}"),
  };
  let id = session["id"].as_str().unwrap();
  let mut meta = SessionMetadata::new(id, id, profile);
  meta.parent_session_id = session["parent"].as_str().map(str::to_string);
  meta.extra.extend(session["extra"].as_object().unwrap().clone());
  let repo = RepoRoot::new(Some(OsString::from(repo_path))).unwrap();
  let kind = case["kind"].as_str().unwrap();
  let config = synthetic_config(format!("/synthetic/home/{id}"));
  match registry.instruction_segments(&meta, kind, &config, &repo) {
    Ok(segments) => json!({"segments": segments.iter().map(segment_json).collect::<Vec<_>>()}),
    Err(error) => json!({"error": format!("{error}")}),
  }
}

fn segment_json(segment: &RuleSegment) -> Value {
  json!({
    "text": segment.text,
    "sources": segment.sources.iter().map(|source| json!({
      "scope": source.scope,
      "source_ref": source.source_ref,
      "source_session_id": source.source_session_id,
    })).collect::<Vec<_>>(),
    "delivery": segment.delivery,
  })
}

/// The prompt documents that each checkout carries.
const DOCUMENTS: [&str; 5] = [
  "discord_reply_scope.md",
  "slack_reply_scope.md",
  "thread_reply_format.md",
  "thread_reply_redline.md",
  "web_reply.md",
];
/// The text that `padded` wraps around each document.
const PADDING_PREFIX: &str = "\x1c \u{3000}\n";
const PADDING_SUFFIX: &str = "\n\t\u{3000}\x1f";
/// Each fixture's checkout name and the document that checkout leaves out.
const CHECKOUTS: [(&str, Option<&str>); 7] = [
  ("real", None),
  ("padded", None),
  ("without-web_reply.md", Some("web_reply.md")),
  ("without-slack_reply_scope.md", Some("slack_reply_scope.md")),
  ("without-discord_reply_scope.md", Some("discord_reply_scope.md")),
  ("without-thread_reply_redline.md", Some("thread_reply_redline.md")),
  ("without-thread_reply_format.md", Some("thread_reply_format.md")),
];

// Rewrites each checkout fixture from the repo's prompts/ and the Rust registry's answers on them. Each case keeps its
// session, kind and checkout; its recorded answers are replaced, and temp paths read as $TMPROOT. Run it after a prompt
// edit: `cargo test -p charliebot-wiring --test instruction_segments_golden -- --ignored regenerate_fixtures`.
#[test]
#[ignore = "integration"]
fn regenerate_fixtures() {
  let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
  let fixtures_dir = crate_dir.join("tests/fixtures/instruction_segments_golden");
  let prompts_dir = crate_dir.join("../../../../prompts");
  let prompts: Vec<(&str, String)> = DOCUMENTS
    .iter()
    .map(|name| {
      (*name, fs::read_to_string(prompts_dir.join(name)).expect("the prompt document reads"))
    })
    .collect();
  let registries: Vec<RuntimeHooks> =
    PACKAGES.iter().map(|(_, package, register)| registered_package(package, *register)).collect();
  for (checkout_name, omitted) in CHECKOUTS {
    let documents: Vec<(&str, String)> = prompts
      .iter()
      .filter(|(name, _)| Some(*name) != omitted)
      .map(|(name, text)| match checkout_name {
        "padded" => (*name, format!("{PADDING_PREFIX}{text}{PADDING_SUFFIX}")),
        _ => (*name, text.clone()),
      })
      .collect();
    let mut previous = String::new();
    GzDecoder::new(checkout_fixture(checkout_name)).read_to_string(&mut previous).unwrap();
    let previous: Value = serde_json::from_str(&previous).unwrap();

    let root = tempfile::tempdir().unwrap();
    let root_text = root.path().to_string_lossy().into_owned();
    let repo_path = root.path().join(checkout_name);
    let prompts_path = repo_path.join("prompts");
    fs::create_dir_all(&prompts_path).unwrap();
    for (name, text) in &documents {
      fs::write(prompts_path.join(name), text).unwrap();
    }

    let mut cases = Vec::new();
    for case in previous["cases"].as_array().unwrap() {
      let mut expected = Map::new();
      let packages = PACKAGES.iter().zip(&registries);
      for ((key, _, _), registry) in packages {
        let answer = rust_answer(case, &repo_path, registry);
        expected.insert(key.to_string(), with_placeholder_root(answer, &root_text));
      }
      let mut case = case.clone();
      case["expected"] = Value::Object(expected);
      cases.push(case);
    }

    let docs: Map<String, Value> =
      documents.iter().map(|(name, text)| (name.to_string(), json!(text))).collect();
    let mut checkouts = Map::new();
    checkouts.insert(checkout_name.to_string(), Value::Object(docs));
    let fixture = json!({
      "base_commit": previous["base_commit"],
      "checkouts": checkouts,
      "cases": cases,
    });
    if fixture == previous {
      continue;
    }
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(serde_json::to_string_pretty(&fixture).unwrap().as_bytes()).unwrap();
    let path = fixtures_dir.join(format!("{checkout_name}.json.gz"));
    fs::write(&path, encoder.finish().unwrap()).unwrap();
  }
}

fn with_placeholder_root(value: Value, root: &str) -> Value {
  match value {
    Value::String(text) => Value::String(text.replace(root, "$TMPROOT")),
    Value::Array(items) => {
      Value::Array(items.into_iter().map(|item| with_placeholder_root(item, root)).collect())
    }
    Value::Object(map) => Value::Object(
      map.into_iter().map(|(key, item)| (key, with_placeholder_root(item, root))).collect(),
    ),
    other => other,
  }
}

fn matches_materialized_paths(expected: &Value, actual: &Value, root: &str) -> bool {
  match (expected, actual) {
    (Value::String(expected), Value::String(actual)) => {
      if expected.contains("$TMPROOT") {
        actual == &expected.replace("$TMPROOT", root)
      } else {
        actual == expected
      }
    }
    (Value::Array(expected), Value::Array(actual)) => {
      expected.len() == actual.len()
        && expected
          .iter()
          .zip(actual)
          .all(|(expected, actual)| matches_materialized_paths(expected, actual, root))
    }
    (Value::Object(expected), Value::Object(actual)) => {
      expected.len() == actual.len()
        && expected.iter().all(|(key, expected)| {
          actual.get(key).is_some_and(|actual| matches_materialized_paths(expected, actual, root))
        })
    }
    _ => expected == actual,
  }
}
