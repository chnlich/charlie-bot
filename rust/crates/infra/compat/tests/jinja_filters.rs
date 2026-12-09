//! The shared template environment's `tojson`, `urlencode` and `format` through the public API, as the pages call
//! them: `tojson` prints the text `tojson_text` renders, and `format` prints the fixed-point `%.1f`.

use charliebot_compat::jinja;
use minijinja::Value;
use serde_json::json;

#[test]
fn tojson_prints_the_text_tojson_text_renders() {
  let value = json!({"b": "<&'>", "a": [null, true]});
  let environment = jinja::environment(|_| Ok(None));
  let rendered = environment
    .render_str("{{ value|tojson }}", Value::from_serialize(json!({"value": value})))
    .expect("the tojson filter renders");
  assert_eq!(rendered, r#"{"a": [null, true], "b": "\u003c\u0026\u0027\u003e"}"#);
  assert_eq!(rendered, jinja::tojson_text(&value));
}

#[test]
fn format_prints_one_decimal_as_the_pages_do() {
  let environment = jinja::environment(|_| Ok(None));
  let rendered = environment
    .render_str(r#"{{ "%.1f"|format(share) }}%"#, Value::from_serialize(json!({"share": 12.25})))
    .expect("the format filter renders");
  assert_eq!(rendered, "12.2%");
}

#[test]
fn urlencode_quotes_a_scalar_and_keeps_its_slashes() {
  let environment = jinja::environment(|_| Ok(None));
  let rendered = environment
    .render_str("{{ v|urlencode }}", Value::from_serialize(json!({"v": "a b/c"})))
    .expect("the urlencode filter renders");
  assert_eq!(rendered, "a%20b/c");
}
