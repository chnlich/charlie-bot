//! The two JSON renderings, byte for byte, on the float forms and string escapes the responses write: the shortest
//! digits in fixed notation or in exponent form at each style's own cut-offs, and the control characters escaped.

use charliebot_compat::json::{fast_json_bytes, starlette_bytes};
use serde_json::json;

fn text(bytes: Vec<u8>) -> String {
  String::from_utf8(bytes).expect("the renderings write UTF-8")
}

#[test]
fn floats_take_each_renderings_shortest_form() {
  let cases = [
    (json!(0.1), "0.1", "0.1"),
    (json!(0.00001), "0.00001", "1e-05"),
    (json!(1.5e-7), "1.5e-7", "1.5e-07"),
    (json!(1e15), "1000000000000000.0", "1000000000000000.0"),
    (json!(1e16), "1e+16", "1e+16"),
    (json!(1e21), "1e+21", "1e+21"),
  ];
  for (value, orjson, starlette) in cases {
    assert_eq!(text(fast_json_bytes(&value)), orjson, "orjson of {value}");
    assert_eq!(text(starlette_bytes(&value)), starlette, "Starlette JSON of {value}");
  }
}

#[test]
fn strings_escape_quotes_backslashes_and_controls_and_keep_other_text() {
  let quoted = json!("a\"b\\c/d");
  assert_eq!(text(starlette_bytes(&quoted)), r#""a\"b\\c/d""#);
  assert_eq!(text(fast_json_bytes(&quoted)), r#""a\"b\\c/d""#);

  let controls = json!("\u{0}\u{1f}\u{7f}");
  let escaped = "\"\\u0000\\u001f\u{7f}\"";
  assert_eq!(text(fast_json_bytes(&controls)), escaped);
  assert_eq!(text(starlette_bytes(&controls)), escaped);

  let mixed = json!("中文 tab\there\nnl\rcr");
  let expected = "\"中文 tab\\there\\nnl\\rcr\"";
  assert_eq!(text(fast_json_bytes(&mixed)), expected);
  assert_eq!(text(starlette_bytes(&mixed)), expected);
}

#[test]
fn containers_write_their_members_compactly() {
  let value = json!({"a": [null, true, false, {}, []], "b": 1});
  let compact = r#"{"a":[null,true,false,{},[]],"b":1}"#;
  assert_eq!(text(starlette_bytes(&value)), compact);
  assert_eq!(text(fast_json_bytes(&value)), compact);
}
