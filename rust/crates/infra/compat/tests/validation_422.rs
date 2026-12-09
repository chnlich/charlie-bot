//! The HTTP 422 body the validation errors render to. The clients parse `detail`, and each entry carries `type`,
//! `loc`, `msg` and `input`, with `ctx` where the error has one, in these bytes.

use charliebot_compat::json::starlette_bytes;
use charliebot_compat::validation::{self, FieldError, Kind, Loc, Source};
use serde_json::json;

fn rendered(errors: &[FieldError]) -> String {
  String::from_utf8(starlette_bytes(&validation::detail(errors))).expect("the 422 body is UTF-8")
}

fn body_field(name: &str) -> Loc {
  Loc::Field(name.to_string())
}

#[test]
fn missing_fields_list_each_field_in_declaration_order() {
  let errors = [
    FieldError { loc: vec![body_field("body"), body_field("name")], input: json!({}), kind: Kind::Missing },
    FieldError { loc: vec![body_field("body"), body_field("count")], input: json!({}), kind: Kind::Missing },
  ];
  assert_eq!(
    rendered(&errors),
    concat!(
      r#"{"detail":[{"type":"missing","loc":["body","name"],"msg":"Field required","input":{}},"#,
      r#"{"type":"missing","loc":["body","count"],"msg":"Field required","input":{}}]}"#
    )
  );
}

#[test]
fn a_bound_error_carries_its_bound_in_ctx() {
  let errors = [FieldError {
    loc: vec![body_field("body"), body_field("name")],
    input: json!("a"),
    kind: Kind::StringTooShort { min_length: 2 },
  }];
  assert_eq!(
    rendered(&errors),
    concat!(
      r#"{"detail":[{"type":"string_too_short","loc":["body","name"],"#,
      r#""msg":"String should have at least 2 characters","input":"a","ctx":{"min_length":2}}]}"#
    )
  );
}

#[test]
fn an_extra_field_on_a_forbidding_model_is_refused_by_name() {
  let errors =
    [FieldError { loc: vec![body_field("body"), body_field("zzz")], input: json!(1), kind: Kind::ExtraForbidden }];
  assert_eq!(
    rendered(&errors),
    concat!(
      r#"{"detail":[{"type":"extra_forbidden","loc":["body","zzz"],"#,
      r#""msg":"Extra inputs are not permitted","input":1}]}"#
    )
  );
}

#[test]
fn a_malformed_json_body_locates_the_error_by_index_and_names_the_decoder_text() {
  let errors = [FieldError {
    loc: vec![body_field("body"), Loc::Index(1)],
    input: json!({}),
    kind: Kind::JsonInvalid { error: "Expecting property name enclosed in double quotes".to_string() },
  }];
  assert_eq!(
    rendered(&errors),
    concat!(
      r#"{"detail":[{"type":"json_invalid","loc":["body",1],"msg":"JSON decode error","input":{},"#,
      r#""ctx":{"error":"Expecting property name enclosed in double quotes"}}]}"#
    )
  );
}

#[test]
fn a_query_value_past_its_bound_or_unparsed_names_the_query_part() {
  let above = validation::parse_int(Source::Query, "v", "1_000", Some(1), Some(500));
  let Err(above) = above else { panic!("1_000 is above the bound 500") };
  assert_eq!(
    rendered(&[*above]),
    concat!(
      r#"{"detail":[{"type":"less_than_equal","loc":["query","v"],"#,
      r#""msg":"Input should be less than or equal to 500","input":"1_000","ctx":{"le":500}}]}"#
    )
  );

  let empty = validation::parse_int(Source::Query, "v", "", Some(1), Some(500));
  let Err(empty) = empty else { panic!("an empty string is not an integer") };
  assert_eq!(
    rendered(&[*empty]),
    concat!(
      r#"{"detail":[{"type":"int_parsing","loc":["query","v"],"#,
      r#""msg":"Input should be a valid integer, unable to parse string as an integer","input":""}]}"#
    )
  );
}
