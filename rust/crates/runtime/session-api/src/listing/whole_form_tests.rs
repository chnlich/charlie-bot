//! The whole sidebar listing's response for each coding: its headers and the bytes of its kept form.

use axum::http::header;
use base64::Engine;
use charliebot_store::metadata::{TaskProfile, UtcDateTime};

use super::*;

/// Asks the whole listing for one coding and returns the response's headers and body bytes.
async fn whole_listing_answer(
  features: &charliebot_services::FeatureContext,
  rows: &[Arc<SessionMetadata>],
  derived: &Arc<DerivedSidebarMap>,
  sequence_fields: &HashMap<String, Map<String, Value>>,
  memos: &SessionsListMemos,
  accept: Option<&str>,
) -> (axum::http::HeaderMap, Bytes) {
  let mut request = Request::builder().uri("/api/sessions/");
  if let Some(accept) = accept {
    request = request.header(axum::http::header::ACCEPT_ENCODING, accept);
  }
  let request = request.body(Body::empty()).unwrap();
  let response =
    sessions_list_response(&request, &features.store, rows, None, derived, sequence_fields, memos);
  let headers = response.headers().clone();
  (headers, axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap())
}

/// The whole listing answers each coding with the form it keeps and the headers that name it. The identity text and
/// the two forms are the bytes the listing served before the kept-form owner, for one fixed row.
#[tokio::test]
async fn the_whole_listing_answers_each_coding_with_its_kept_form() {
  const PLAIN: &str = r#"[{"id":"kept-listing","name":"Kept listing","status":"active","has_unread":false,"has_running_tasks":false,"has_pending_trigger":false,"has_pending_plan_approval":false,"starred":false,"created_at":"2026-03-19T23:54:31Z","updated_at":"2026-03-19T23:54:31Z","backend":"","has_waiting_items":false,"pending_trigger_count":0,"archive_offset":0,"schema_version":2,"profile":"manager","round_ratings":{}}]"#;
  const GZIP: &str = "H4sIAAAAAAAC/4WQwU7EMAxEfwXl3ErdFpDoL3DlBEKRSdw2autEdlIOq/13XBZRgZC4Po89M345m+BNb2ZMuV6C5ECjqQzBikofld4cVDLkIsrB5bChkgnEFmIEvTHAInhFXIh0xWaQWX5MEpL/nHAYR+Q/Z2kBspASxw2Wb4WaM+Ph49Q1o7eQNVDbtPd109Wnh6e26+9u++70rPFK8v9q3sDNaqyCrz7vEPa+NmRcj/C/glsXC+nVpjLAbtJv2DgMglckbsIV7IYsIZLpW93nOIRlf+oKBHv1yrDe8JZht1On8+Xy+gHPzE7GkAEAAA==";
  const ZSTD: &str = "KLUv/QBgBQcA8s8uIGBp0wa6pltso5aGKpGa0G6KKeJj4CJV5/u3UAIqCG4FCY0Gw85Ks29RUqfZH19Up8fcjksqza4fiF2b5MUHHYOKhJEVpUH4pCLZ+3GwtzpNghjsREqz8xZuT4qL5BTScn78AJGwAAFLIAYECEPiYBhADsjtfShhH26Cu9e83NPsWof0lrWoVG5SXLzga6Q0VZ1FXk6xp8NVB/Epfhyf7ORuZ6evGaAXFtyOzOmPK83mXAy9cHF7yjMQAgwA2AzD+26BttPUZOhHx1sDLIrS/s8voCV6nj+b4y23+QQ=";
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let mut meta = SessionMetadata::new("kept-listing", "Kept listing", TaskProfile::Manager);
  let at = UtcDateTime::parse("2026-03-19T23:54:31Z").unwrap();
  meta.created_at = at;
  meta.updated_at = at;
  let rows = vec![Arc::new(meta)];
  let derived: Arc<DerivedSidebarMap> = Arc::default();
  let sequence_fields = HashMap::new();
  let memos = SessionsListMemos::default();

  let (headers, plain) =
    whole_listing_answer(&features, &rows, &derived, &sequence_fields, &memos, None).await;
  assert!(headers.get(header::CONTENT_ENCODING).is_none(), "the identity answer names no coding");
  assert_eq!(String::from_utf8_lossy(&plain), PLAIN, "the identity text");

  let (headers, gzip) =
    whole_listing_answer(&features, &rows, &derived, &sequence_fields, &memos, Some("gzip")).await;
  assert_eq!(headers[header::CONTENT_ENCODING], "gzip");
  assert_eq!(headers[header::VARY], "Accept-Encoding");
  assert_eq!(headers.get(header::CONTENT_LENGTH).unwrap(), &gzip.len().to_string());
  assert_eq!(base64::engine::general_purpose::STANDARD.encode(&gzip), GZIP, "the gzip form");

  let (_, repeat) =
    whole_listing_answer(&features, &rows, &derived, &sequence_fields, &memos, Some("gzip")).await;
  assert_eq!(repeat, gzip, "a repeat gzip request reads the kept form");

  let (headers, zstd) =
    whole_listing_answer(&features, &rows, &derived, &sequence_fields, &memos, Some("zstd, gzip"))
      .await;
  assert_eq!(headers[header::CONTENT_ENCODING], "zstd");
  assert_eq!(base64::engine::general_purpose::STANDARD.encode(&zstd), ZSTD, "the zstd form");

  let (_, switched) =
    whole_listing_answer(&features, &rows, &derived, &sequence_fields, &memos, Some("gzip")).await;
  assert_eq!(switched, gzip, "a switch back to gzip serves the same form");
}
