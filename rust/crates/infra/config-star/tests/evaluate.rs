//! What the evaluation reaches and the rules that `config.proto` states.

use charliebot_config_star::{CONFIG_MESSAGE, Schema, evaluate};
use protox::Compiler;
use protox::file::{
  ChainFileResolver, File, FileResolver, GoogleFileResolver, IncludeFileResolver,
};

const PROTO: &str = include_str!("../proto/config.proto");

fn refusal(text: &str) -> String {
  evaluate("config.star", text.to_string()).expect_err(text)
}

#[test]
fn the_evaluation_reaches_nothing_outside_the_file() {
  for text in [
    "load(\"other.star\", \"x\")\n{}",
    "{\"timezone\": open(\"/etc/hostname\")}",
    "{\"timezone\": getenv(\"HOME\")}",
    "{\"timezone\": time.now()}",
  ] {
    let error = refusal(text);
    assert!(error.starts_with("config.star:"), "{error}");
  }
}

#[test]
fn a_file_without_a_mapping_as_its_last_expression_is_refused() {
  assert!(refusal("x = 1\n").contains("the config: expected a mapping, got None"));
}

/// The schema of `config.proto` with `from` replaced by `to`.
fn schema_with(from: &str, to: &str) -> Result<Schema, String> {
  assert!(PROTO.contains(from), "config.proto holds {from}");
  struct Edited(String);
  impl FileResolver for Edited {
    fn open_file(&self, name: &str) -> Result<File, protox::Error> {
      if name == "config.proto" {
        File::from_source(name, &self.0)
      } else {
        Err(protox::Error::file_not_found(name))
      }
    }
  }
  let mut resolver = ChainFileResolver::new();
  resolver.add(Edited(PROTO.replace(from, to)));
  resolver.add(IncludeFileResolver::new(concat!(env!("CARGO_MANIFEST_DIR"), "/proto").into()));
  resolver.add(GoogleFileResolver::new());
  let mut compiler = Compiler::with_file_resolver(resolver);
  compiler.include_imports(true);
  compiler.open_file("config.proto").map_err(|error| error.to_string())?;
  Schema::decode(&compiler.encode_file_descriptor_set())
}

#[test]
fn the_allowed_effort_values_come_from_the_proto() {
  let value = serde_json::json!({"backends": {"options": [
    {"id": "a", "label": "A", "model": "m", "type": "cc-claude", "effort": "max"}
  ]}});
  charliebot_config_star::schema().check(CONFIG_MESSAGE, &value).unwrap();
  let narrower = schema_with(
    r#"string effort = 9 [(buf.validate.field).string = {in: ["low", "medium", "high", "xhigh", "max"]}];"#,
    r#"string effort = 9 [(buf.validate.field).string = {in: ["low", "medium", "high"]}];"#,
  )
  .unwrap();
  let error = narrower.check(CONFIG_MESSAGE, &value).unwrap_err();
  assert_eq!(error, r#"backends.options[0].effort: "max" is not one of low, medium, high"#);
}

#[test]
fn a_rule_that_the_checker_does_not_apply_is_refused() {
  let error =
    schema_with("string host = 1;", "string host = 1 [(buf.validate.field).string.min_len = 1];")
      .err()
      .expect("min_len is not applied");
  assert!(
    error.contains("charliebot.Server.host: rule string.min_len is not supported"),
    "{error}"
  );
}

#[test]
fn a_browser_login_takes_a_boolean_on_demand_and_nothing_else() {
  let text = |value: &str| {
    format!(
      "{{\"host_auth\": {{\"browser_logins\": [{{\"name\": \"a\", \"label\": \"A\", \"login_command\": [\"a\"], \
       \"approval_url_pattern\": \"a\", \"readback_command\": [\"a\"], \"on_demand\": {value}}}]}}}}"
    )
  };
  evaluate("config.star", text("True")).unwrap();
  let error = refusal(&text("\"yes\""));
  assert!(error.contains("host_auth.browser_logins[0].on_demand"), "{error}");
}
