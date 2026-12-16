//! The request extractors: the 422 bytes a refused request answers, the extra-key policy of a model, query parsing,
//! and a multipart upload's reads.

use std::collections::HashMap;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::DefaultBodyLimit;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use charliebot_compat::extract::{self, QueryParam, ValidatedJson};
use charliebot_compat::json::starlette_bytes;
use charliebot_compat::responses;
use serde::Deserialize;
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Strict {
  name: String,
  count: i64,
}

#[derive(Deserialize)]
struct Lax {
  name: String,
}

async fn strict(ValidatedJson(body): ValidatedJson<Strict>) -> String {
  format!("{}:{}", body.name, body.count)
}

async fn lax(ValidatedJson(body): ValidatedJson<Lax>) -> String {
  body.name
}

async fn upload(request: axum::extract::Request) -> Response {
  let form = match extract::read_form(request).await {
    Ok(form) => form,
    Err(response) => return *response,
  };
  let audio = match form.required_file("audio") {
    Ok(audio) => audio,
    Err(response) => return *response,
  };
  let run_id = match form.required_text("run_id") {
    Ok(run_id) => run_id.to_string(),
    Err(response) => return *response,
  };
  let bytes = std::fs::read(audio.file.path()).expect("the upload is on disk");
  responses::json(
    StatusCode::OK,
    &json!({"filename": audio.filename, "run_id": run_id, "bytes": bytes.len()}),
  )
}

fn app() -> Router {
  Router::new()
    .route("/strict", post(strict))
    .route("/lax", post(lax))
    .route("/upload", post(upload).layer(DefaultBodyLimit::disable()))
}

/// Sends one JSON request to `path` and answers the status and the body bytes.
async fn send(path: &str, body: &str) -> (StatusCode, Vec<u8>) {
  let request = Request::post(path)
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(body.to_string()));
  let response =
    app().oneshot(request.expect("the request builds")).await.expect("the router answers");
  let status = response.status();
  (status, to_bytes(response.into_body(), usize::MAX).await.expect("the body reads").to_vec())
}

fn detail_of(bytes: &[u8]) -> Value {
  serde_json::from_slice(bytes).expect("the 422 body is JSON")
}

#[tokio::test]
async fn a_missing_field_answers_the_detail_bytes() {
  let (status, bytes) = send("/strict", r#"{"name": "a"}"#).await;

  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
  let expected =
    json!({"detail": [{"type": "missing", "loc": ["body", "count"], "msg": "Field required"}]});
  assert_eq!(bytes, starlette_bytes(&expected));
}

#[tokio::test]
async fn a_wrong_type_is_a_value_error_at_its_path() {
  let (status, bytes) = send("/strict", r#"{"name": "a", "count": "x"}"#).await;

  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
  let entry = &detail_of(&bytes)["detail"][0];
  assert_eq!(entry["type"], "value_error");
  assert_eq!(entry["loc"], json!(["body", "count"]));
}

#[tokio::test]
async fn invalid_json_answers_json_invalid_at_the_body() {
  let (status, bytes) = send("/strict", "{not json").await;

  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
  let entry = &detail_of(&bytes)["detail"][0];
  assert_eq!(entry["type"], "json_invalid");
  assert_eq!(entry["loc"], json!(["body"]));
}

#[tokio::test]
async fn an_unknown_key_is_refused_on_a_forbidding_model_and_ignored_elsewhere() {
  let (status, bytes) = send("/strict", r#"{"name": "a", "count": 1, "extra": 1}"#).await;
  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
  let entry = &detail_of(&bytes)["detail"][0];
  assert_eq!(
    (&entry["type"], &entry["loc"]),
    (&json!("extra_forbidden"), &json!(["body", "extra"]))
  );

  let (status, bytes) = send("/lax", r#"{"name": "a", "extra": 1}"#).await;
  assert_eq!((status, bytes.as_slice()), (StatusCode::OK, b"a".as_slice()));
}

#[test]
fn a_query_parameter_is_required_and_parsed_at_its_name() {
  let params: HashMap<String, String> = HashMap::from([("upto".to_string(), "x".to_string())]);

  let missing = extract::QueryParam::<i64>::required(&HashMap::new(), "upto")
    .err()
    .expect("an absent name refuses");
  assert_eq!(missing.status(), StatusCode::UNPROCESSABLE_ENTITY);
  let bad = QueryParam::<i64>::required(&params, "upto").err().expect("a non-integer refuses");
  assert_eq!(bad.status(), StatusCode::UNPROCESSABLE_ENTITY);
  assert!(extract::query_int(&params, "upto", Some(0), None).is_err());
}

#[tokio::test]
async fn a_multipart_upload_reads_its_file_and_its_fields() {
  let boundary = "synthetic-boundary";
  let form = format!(
    "--{boundary}\r\nContent-Disposition: form-data; name=\"run_id\"\r\n\r\nabcd1234\r\n\
     --{boundary}\r\nContent-Disposition: form-data; name=\"audio\"; filename=\"a.wav\"\r\n\
     Content-Type: audio/wav\r\n\r\nWAVDATA\r\n--{boundary}--\r\n"
  );
  let request = Request::post("/upload")
    .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
    .body(Body::from(form))
    .expect("the request builds");

  let response = app().oneshot(request).await.expect("the router answers");

  assert_eq!(response.status(), StatusCode::OK);
  let reply: Value =
    serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
  assert_eq!(reply, json!({"filename": "a.wav", "run_id": "abcd1234", "bytes": 7}));
}
