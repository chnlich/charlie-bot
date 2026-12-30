//! `web/features/web_reply`: the internal routes behind `charliebot web reply`, `charliebot web dialog` and
//! `charliebot web status`, the turn contribution that carries the reply rules into a web session's manager runs,
//! owns the web turn-end checks and their notice delivery, renders the reply chat lines, and the web-reply
//! status field of each session. It also answers the sessions' news: every open item and the recent replies.

#[macro_use(print, println, eprintln)]
extern crate charliebot_core;

mod api;
mod ask_rounds;
pub mod audit;
pub mod cli;
mod cli_requests;
mod cold_read_record;
mod decision_link;
mod draft_card_read;
mod draft_rounds;
mod entry;
mod goal_check;
mod handoff;
mod history_relevance;
mod how_line;
pub mod login_marks;
mod login_wait;
pub mod metadata;
mod now_claim;
mod now_read;
mod now_rounds;
mod opening_gate;
mod opening_rounds;
pub mod pending_wake;
mod pending_wake_timing;
mod plan_close_rounds;
mod plan_links;
mod post_timing;
pub mod project_wake;
mod reach;
mod read_timing;
pub mod remaining_reminder;
mod remaining_rounds;
mod reply;
mod reply_bound;
mod reply_history;
mod reply_holds;
mod reply_locked;
mod reply_post;
mod reply_rounds;
mod reply_shared;
mod reply_verb;
pub mod route_paths;
mod session_news;
mod shorthand_gloss;
mod sidebar;
pub mod status;
pub mod status_age;
mod status_holds;
mod status_patch;
mod status_record;
mod status_set_readback;
mod task_conditions_rounds;
mod taste_delivery;
mod turn_contribution;
mod waiting_id;
mod waiting_kind;

pub use entry::register;
pub use reply::visible_reply_chars;
pub use status_record::status_holds;

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod tests {
  use charliebot_core::event_types;
  use charliebot_services::RuntimeHooks;
  use charliebot_store::SESSION_NOT_FOUND_DETAIL;
  use http::{Method, StatusCode};
  use serde_json::{Map, json};

  use super::*;
  use crate::status_record::validate_session_fields;
  use crate::test_support::Home;
  use crate::test_support::session_api_get;

  #[test]
  fn registers_one_router_that_claims_the_web_reply_paths_only() {
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("features.web_reply", register)
      .expect("the web reply package registers");

    let routers = registry.routers();
    assert_eq!(routers.len(), 1);
    assert!(routers[0].claims("/api/internal/web/reply"));
    assert!(routers[0].claims("/api/internal/web/reply/unread"));
    assert!(routers[0].claims("/api/internal/web/cold-read-check"));
    assert!(routers[0].claims("/api/internal/web/dialog"));
    assert!(routers[0].claims("/api/internal/web/status"));
    assert!(routers[0].claims("/api/internal/web/status/confirm"));
    assert!(routers[0].claims("/api/internal/web/status/unread"));
    assert!(!routers[0].claims("/api/internal/web/reply-check"));
    assert!(!routers[0].claims("/api/internal/web/ask-check"));
    assert!(!routers[0].claims("/api/internal/web"));
    assert!(!routers[0].claims("/api/internal/web/status/extra"));
  }

  #[tokio::test]
  async fn the_routes_answer_the_readback_the_refusals_and_the_missing_query_as_recorded() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let reply = "/api/internal/web/reply";

    let (status, body) =
      home.send(Method::POST, reply, Some(json!({"session_id": sid, "text": "the answer"}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"posted": true, "chars": 10, "over_budget": false}));

    let (status, body) =
      home.send(Method::POST, reply, Some(json!({"session_id": "no-such", "text": "x"}))).await;
    assert_eq!(
      (status, body),
      (StatusCode::NOT_FOUND, json!({"detail": SESSION_NOT_FOUND_DETAIL}))
    );

    let (status, body) =
      home.send(Method::POST, reply, Some(json!({"session_id": sid, "text": " "}))).await;
    assert_eq!(
      (status, body),
      (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": "Reply text is empty"}))
    );

    let (status, body) =
      home.send(Method::POST, reply, Some(json!({"session_id": 5, "text": "x"}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], json!("value_error"));
    assert_eq!(body["detail"][0]["loc"], json!(["body", "session_id"]));

    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/status",
        Some(json!({"session_id": sid, "text": r#"{"now": "Running"}"#})),
      )
      .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["now"], json!("Running"));

    let (status, body) = home.send(Method::GET, "/api/internal/web/dialog", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["loc"], json!(["query", "session_id"]));

    let (status, body) =
      home.send(Method::GET, &format!("/api/internal/web/dialog?session_id={sid}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
      body,
      json!({"session_id": sid, "entries": [{"role": "web_reply", "content": "the answer"}]})
    );
  }

  #[tokio::test]
  async fn the_cold_read_routes_validate_record_and_gate_a_status_item() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let item = json!({
      "text": "Approve the deploy",
      "context": "The release is ready. Options are deploy or wait; deploy is recommended.",
      "link": home.decision_link(),
      "kind": "takeoff",
    });
    let status_text = json!({"waiting": [item.clone()]}).to_string();
    let unread_body = json!({"session_id": sid, "text": status_text});

    let (status, body) =
      home.send(Method::POST, "/api/internal/web/status/unread", Some(unread_body.clone())).await;
    assert_eq!((status, body), (StatusCode::OK, json!({"unread": [item]})));

    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/cold-read-check",
        Some(json!({
          "session_id": sid,
          "name": "ask",
          "item": item.clone(),
          "backend": "haiku",
          "answer": "Deploy.\nKIND: takeoff\nCODES: none",
        })),
      )
      .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["item_sha256"].as_str().unwrap().len(), 64);

    let (status, body) =
      home.send(Method::POST, "/api/internal/web/status/unread", Some(unread_body)).await;
    assert_eq!((status, body), (StatusCode::OK, json!({"unread": []})));

    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/status",
        Some(json!({"session_id": sid, "text": status_text})),
      )
      .await;
    assert_eq!(status, StatusCode::OK);
    let stored_item = &body["waiting"][0];
    assert_eq!(stored_item["text"], item["text"]);
    assert_eq!(stored_item["context"], item["context"]);
    assert_eq!(stored_item["link"], item["link"]);
    assert!(stored_item.get("since").is_some(), "a stored item carries its start time");
    assert_eq!(stored_item["since_exact"], json!(true));
    assert_eq!(body["now_chars"], json!(0));
    assert_eq!(body["now_over_budget"], json!(false));

    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/cold-read-check",
        Some(json!({"session_id": sid, "name": "ask", "item": 5, "backend": "haiku", "answer": "Deploy."})),
      )
      .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], "value_error");
    assert_eq!(body["detail"][0]["loc"], json!(["body", "item"]));

    let ask_checks = home
      .events(&sid)
      .into_iter()
      .filter(|event| event["type"] == "cold_read_check")
      .collect::<Vec<_>>();
    assert_eq!(ask_checks.len(), 1);
    assert_eq!(ask_checks[0]["name"], "ask");
    assert_eq!(ask_checks[0]["backend"], "haiku");
    assert_eq!(ask_checks[0]["answer"], "Deploy.\nKIND: takeoff\nCODES: none");
  }

  #[tokio::test]
  async fn the_cold_read_route_records_an_opening_check_with_its_findings() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let item = json!({
      "text": "Decide",
      "context": "Options: go or stop.",
      "link": home.decision_link(),
      "kind": "takeoff",
    });
    let path = "/api/internal/web/cold-read-check";

    let (status, body) = home
      .send(
        Method::POST,
        path,
        Some(json!({
          "session_id": sid, "name": "opening", "item": item.clone(), "backend": "haiku",
        })),
      )
      .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["loc"], json!(["body", "findings"]));

    let (status, body) = home
      .send(
        Method::POST,
        path,
        Some(json!({
          "session_id": sid,
          "name": "opening",
          "item": item.clone(),
          "backend": "haiku",
          "findings": ["FROBNICATOR is not explained"],
          "answer": "judge reply",
        })),
      )
      .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["item_sha256"].as_str().unwrap().len(), 64);

    let check = home
      .events(&sid)
      .into_iter()
      .find(|event| event["type"] == "cold_read_check" && event["name"] == "opening")
      .expect("the opening check is recorded");
    assert_eq!(check["content"], "Cold read of a Waiting on you item's opening");
    assert_eq!(check["findings"], json!(["FROBNICATOR is not explained"]));
    assert_eq!(check["link"], item["link"]);
    assert_eq!(check["answer"], "judge reply");
  }

  #[tokio::test]
  async fn the_cold_read_route_records_a_remaining_check_without_a_waiting_item() {
    let home = Home::new();
    let sid = home.manager("session", None).await;

    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/cold-read-check",
        Some(json!({
          "session_id": sid,
          "name": "remaining",
          "text": "{\"remaining\": [\"Land the list\"]}",
          "backend": "haiku",
          "answer": "Yes.\nOWNERSHIP: none",
        })),
      )
      .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["remaining_sha256"].as_str().unwrap().len(), 64);

    let checks = home
      .events(&sid)
      .into_iter()
      .filter(|event| event["type"] == "cold_read_check")
      .collect::<Vec<_>>();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0]["name"], "remaining");
    assert_eq!(checks[0]["content"], "Cold read of the Remaining list");
    assert_eq!(checks[0]["backend"], "haiku");
    assert_eq!(checks[0]["answer"], "Yes.\nOWNERSHIP: none");

    // A remaining check reads the Remaining lists, so the waiting item and the findings stay out of its body.
    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/cold-read-check",
        Some(json!({
          "session_id": sid,
          "name": "remaining",
          "text": "t",
          "backend": "haiku",
          "answer": "Yes.",
          "item": {"text": "Decide", "context": "c"},
        })),
      )
      .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], "extra_forbidden");
    assert_eq!(body["detail"][0]["loc"], json!(["body", "item"]));

    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/cold-read-check",
        Some(json!({"session_id": sid, "name": "remaining", "text": "t", "backend": "haiku"})),
      )
      .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], "missing");
    assert_eq!(body["detail"][0]["loc"], json!(["body", "answer"]));
  }

  #[tokio::test]
  async fn the_reply_routes_count_wording_holds() {
    let home = Home::new();
    let sid = home.manager("session", None).await;

    // 1. Plain reply posts at first submission
    let plain_text = "已确认修复完成，测试全部通过。";
    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/reply/unread",
        Some(json!({"session_id": sid, "text": plain_text})),
      )
      .await;
    assert_eq!((status, body["unread"].clone()), (StatusCode::OK, json!(true)));
    assert_eq!(body["code_findings"], json!([]));
    assert!(body.get("turn_text").is_none());

    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/reply",
        Some(json!({"session_id": sid, "text": plain_text})),
      )
      .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["posted"], json!(true));

    // 2. Reply with bare commit hash is refused by the code check, which records the refused submission
    let bare_hash_text = "已合并 a6799847a 修复状态折叠。";
    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/reply/unread",
        Some(json!({"session_id": sid, "text": bare_hash_text})),
      )
      .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["unread"], json!(true));
    let code_findings = body["code_findings"].as_array().unwrap();
    assert_eq!(code_findings.len(), 1);
    assert!(code_findings[0].as_str().unwrap().contains("a6799847a"));

    let (status, _) = home
      .send(
        Method::POST,
        "/api/internal/web/reply",
        Some(json!({"session_id": sid, "text": bare_hash_text})),
      )
      .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/cold-read-check",
        Some(json!({
          "session_id": sid,
          "name": "reply",
          "text": bare_hash_text,
          "backend": "code",
          "findings": code_findings,
        })),
      )
      .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["reply_sha256"].as_str().unwrap().len(), 64);

    // The recorded code finding is listed: the reply has its submissions, so unread returns unread: false
    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/reply/unread",
        Some(json!({"session_id": sid, "text": bare_hash_text})),
      )
      .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["unread"], json!(false));
    assert_eq!(body["remaining_findings"].as_array().map(Vec::len), Some(1));

    // Third submission posts and records the code finding on the web_reply event
    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/reply",
        Some(json!({"session_id": sid, "text": bare_hash_text})),
      )
      .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["posted"], json!(true));

    let events = home.events(&sid);
    let last_reply = events.iter().rfind(|e| e["type"] == "web_reply").unwrap();
    assert_eq!(last_reply["content"], json!(bare_hash_text));
    let reply_findings = last_reply["web_reply"]["findings"].as_array().unwrap();
    assert_eq!(reply_findings.len(), 1);
    assert!(reply_findings[0].as_str().unwrap().contains("a6799847a"));

    // 3. Reply with rule-defined term such as 读回 is flagged
    let rule_term_text = "把提交和读回要求交给测试。";
    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/web/reply/unread",
        Some(json!({"session_id": sid, "text": rule_term_text})),
      )
      .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["unread"], json!(true));
    let code_findings = body["code_findings"].as_array().unwrap();
    assert_eq!(code_findings.len(), 1);
    assert!(code_findings[0].as_str().unwrap().contains("读回"));
  }

  /// The status poll answers each row's `has_waiting_items`: the session stores a Waiting on you item that no click
  /// answered. A status set that stores an item raises the flag on the next delta poll, which answers that row alone.
  /// Clearing the items lowers it the same way. The Workspace listing's row carries the same flag, as a boolean.
  #[tokio::test]
  async fn the_status_poll_carries_the_waiting_flag_of_each_row() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let item = json!({
      "text": "Approve the deploy",
      "context": "The release is ready. Options are deploy or wait; deploy is recommended.",
      "link": home.decision_link(),
      "kind": "takeoff",
    });
    let status_text = json!({"waiting": [item.clone()]}).to_string();

    let full = session_api_get(&home, &format!("/api/sessions/status?ids={sid}")).await;
    assert_eq!(full["rows"][&sid]["has_waiting_items"], json!(false));
    let token = full["token"].as_str().expect("a poll names its state").to_string();

    let (status, _) = home
      .send(
        Method::POST,
        "/api/internal/web/status/unread",
        Some(json!({"session_id": sid, "text": status_text})),
      )
      .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = home
      .send(
        Method::POST,
        "/api/internal/web/cold-read-check",
        Some(json!({
          "session_id": sid,
          "name": "ask",
          "item": item.clone(),
          "backend": "haiku",
          "answer": "Deploy.\nKIND: takeoff\nCODES: none",
        })),
      )
      .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = home
      .send(
        Method::POST,
        "/api/internal/web/status",
        Some(json!({"session_id": sid, "text": status_text})),
      )
      .await;
    assert_eq!(status, StatusCode::OK);

    let raised =
      session_api_get(&home, &format!("/api/sessions/status?ids={sid}&since={token}")).await;
    assert_eq!(
      raised["rows"].as_object().expect("rows are an object").keys().collect::<Vec<_>>(),
      vec![&sid]
    );
    assert_eq!(raised["rows"][&sid]["has_waiting_items"], json!(true));

    home
      .features
      .store
      .archive_session(&sid)
      .await
      .expect("the session archives")
      .expect("the session exists");
    let archived = session_api_get(&home, &format!("/api/sessions/status?ids={sid}")).await;
    assert_eq!(archived["rows"][&sid]["has_waiting_items"], json!(true));
    home
      .features
      .store
      .unarchive_session(&sid)
      .await
      .expect("the session unarchives")
      .expect("the session exists");
    let token = archived["token"].as_str().expect("a full poll names its state").to_string();

    let (status, _) = home
      .send(
        Method::POST,
        "/api/internal/web/status",
        Some(json!({"session_id": sid, "text": json!({"waiting": []}).to_string()})),
      )
      .await;
    assert_eq!(status, StatusCode::OK);
    let cleared =
      session_api_get(&home, &format!("/api/sessions/status?ids={sid}&since={token}")).await;
    assert_eq!(cleared["rows"][&sid]["has_waiting_items"], json!(false));

    let listing = session_api_get(&home, "/api/sessions/").await;
    let row = listing
      .as_array()
      .expect("the Workspace listing is a row array")
      .iter()
      .find(|row| row["id"] == json!(sid));
    assert_eq!(row.expect("the manager is listed")["has_waiting_items"], json!(false));
  }

  /// `keep_improving` reaches the status poll and every listing shape while the status stores true, and leaves them when
  /// it stores false. It moves beside the waiting flag, not with it.
  #[tokio::test]
  async fn the_status_poll_and_every_listing_shape_carry_the_improvement_mark() {
    let home = Home::new();
    let sid = home.manager("zqx-improving", None).await;
    let archived = home.manager("zqx-archived", None).await;
    let store = &home.features.store;
    store.star_session(&sid).await.expect("the session stars");

    let token =
      session_api_get(&home, &format!("/api/sessions/status?ids={sid}")).await["token"].clone();
    let mut token = token.as_str().expect("a poll names its state").to_string();
    for marked in [true, false] {
      for id in [&sid, &archived] {
        let (status, body) = home
          .send(
            Method::POST,
            "/api/internal/web/status",
            Some(json!({"session_id": id, "text": json!({"keep_improving": marked}).to_string()})),
          )
          .await;
        assert_eq!(status, StatusCode::OK, "{body}");
      }
      if marked {
        store.archive_session(&archived).await.expect("the session archives");
      }
      let expected = json!(marked);
      let read =
        |row: &serde_json::Value| row.get("keep_improving").cloned().unwrap_or(json!(false));

      let poll =
        session_api_get(&home, &format!("/api/sessions/status?ids={sid}&since={token}")).await;
      assert_eq!(read(&poll["rows"][&sid]), expected, "delta poll");
      assert_eq!(poll["rows"][&sid]["has_waiting_items"], json!(false));
      token = poll["token"].as_str().expect("a poll names its state").to_string();

      for uri in [
        "/api/sessions/".to_string(),
        format!("/api/sessions/?ids={sid}"),
        "/api/sessions/?compact=1".to_string(),
        "/api/sessions/?compact=move".to_string(),
        "/api/sessions/starred".to_string(),
        format!("/api/sessions/starred?ids={sid}"),
        "/api/sessions/archived".to_string(),
        "/api/sessions/search?q=zqx".to_string(),
      ] {
        let body = session_api_get(&home, &uri).await;
        let rows = body.get("sessions").unwrap_or(&body);
        // A row array names each row's fields; a column object holds one array for each field, or none.
        let cells: Vec<serde_json::Value> = match rows.as_array() {
          Some(rows) => rows.iter().map(&read).collect(),
          None => match rows.get("keep_improving").and_then(serde_json::Value::as_array) {
            Some(column) => column.iter().map(|cell| json!(cell.as_bool() == Some(true))).collect(),
            None => vec![json!(false)],
          },
        };
        assert!(!cells.is_empty(), "{uri} answers a row");
        assert_eq!(cells.contains(&json!(true)), marked, "{uri}: {body}");
      }
    }
  }

  #[test]
  fn a_session_field_write_keeps_remaining_and_refuses_the_trial_form() {
    let stored = json!({
      "goal": "Ship",
      "now": null,
      "remaining": ["Build", "Read back"],
      "waiting": [],
      "updated_at": "2026-11-19T00:00:00Z",
    });
    let mut values = Map::from_iter([(event_types::WEB_STATUS.to_string(), stored)]);
    assert_eq!(validate_session_fields(&mut values), None);
    assert_eq!(values[event_types::WEB_STATUS]["remaining"], json!(["Build", "Read back"]));

    let trial_form = json!({"goal": "Ship", "remaining": [{"text": "Build", "done": true}]});
    let mut values = Map::from_iter([(event_types::WEB_STATUS.to_string(), trial_form)]);
    assert_eq!(
      validate_session_fields(&mut values),
      Some("web_status must be a WebStatus or null".to_string()),
      "the old {{text, done}} list is refused, not kept"
    );
  }

  #[test]
  fn a_status_checks_write_takes_only_a_boolean() {
    for value in [json!(false), json!(true)] {
      let mut values = Map::from_iter([(event_types::STATUS_CHECKS.to_string(), value)]);
      assert_eq!(validate_session_fields(&mut values), None);
    }
    let mut values = Map::from_iter([(event_types::STATUS_CHECKS.to_string(), json!("off"))]);
    assert_eq!(
      validate_session_fields(&mut values),
      Some("status_checks must be true or false".to_string())
    );
  }
}
