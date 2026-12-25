use serde_json::json;
use tempfile::TempDir;

use super::*;

fn empty_dir() -> TempDir {
  tempfile::tempdir().expect("the test directory is created")
}

fn valid_row(domain: &str, event_id: &str, decided_at: &str) -> Value {
  json!({
    "type": "row",
    "decided_at": decided_at,
    "domain": domain,
    "kind": "choice",
    "situation": "a plan fork: change the code or write it as a known limitation",
    "options": ["change the code", "write it as a known limitation"],
    "recommended": "change the code",
    "chosen": "write it as a known limitation",
    "reason": "未说明",
    "source": {"session_id": "sess-1", "url": "/?session=sess-1", "event_id": event_id},
    "supersedes": null
  })
}

#[test]
fn add_validates_every_field_and_names_the_bad_one() {
  let dir = empty_dir();
  let mut missing = valid_row("work/code-review", "evt-1", "2026-10-16T12:00:00+00:00");
  missing.as_object_mut().unwrap().remove("chosen");
  let error = add_row(dir.path(), &missing).expect_err("a row without chosen is refused");
  assert!(error.to_string().contains("chosen"), "{error}");

  let mut two_references = valid_row("work/code-review", "evt-2", "2026-10-16T12:00:00+00:00");
  two_references["source"]["plan_version"] = json!("1/v2");
  let error =
    add_row(dir.path(), &two_references).expect_err("a source with two references is refused");
  assert!(error.to_string().contains("source.event_id"), "{error}");

  let mut bad_kind = valid_row("work/code-review", "evt-3", "2026-10-16T12:00:00+00:00");
  bad_kind["kind"] = json!("preference");
  let error = add_row(dir.path(), &bad_kind).expect_err("an unknown kind is refused");
  assert!(error.to_string().contains("kind"), "{error}");

  let mut no_type = valid_row("work/code-review", "evt-4", "2026-10-16T12:00:00+00:00");
  no_type.as_object_mut().unwrap().remove("type");
  assert_eq!(add_row(dir.path(), &no_type).expect("a row file may omit type"), "T1");
}

#[test]
fn a_stored_row_and_mark_with_fields_a_newer_release_wrote_still_load() {
  let dir = empty_dir();
  let mut row = valid_row("work/code-review", "evt-1", "2026-10-16T12:00:00+00:00");
  row["id"] = json!("T1");
  row["future_field"] = json!(3);
  row["source"]["future_source_field"] = json!("x");
  let mark = json!({
    "type": "mark",
    "row": "T1",
    "status": "retracted",
    "reason": "misread",
    "future_field": 3
  });
  std::fs::write(dir.path().join(ROWS_FILENAME), format!("{row}\n{mark}\n")).unwrap();
  let store = load_store(dir.path()).expect("a store a newer release wrote loads");
  assert_eq!(store.records.len(), 2);
  let Record::Row(stored) = &store.records[0] else { panic!("the first record is the row") };
  assert_eq!(stored.id, "T1");
  assert_eq!(stored.chosen, "write it as a known limitation");
  assert_eq!(
    store.records[1],
    Record::Mark(Mark {
      row: "T1".to_string(),
      status: MarkStatus::Retracted("misread".to_string()),
    })
  );

  // The known fields round-trip through the writer's values and a second load; the unknown fields are not written
  // back.
  let reread_dir = empty_dir();
  for record in &store.records {
    let value = match record {
      Record::Row(row) => row_value(row),
      Record::Mark(mark) => mark_value(mark),
    };
    append_record(reread_dir.path(), &value).unwrap();
  }
  let written = fs::read_to_string(reread_dir.path().join(ROWS_FILENAME)).unwrap();
  assert!(!written.contains("future_field"), "{written}");
  assert!(!written.contains("future_source_field"), "{written}");
  assert_eq!(load_store(reread_dir.path()).unwrap(), store);
}

#[test]
fn add_still_refuses_an_unknown_source_field() {
  let dir = empty_dir();
  let mut row = valid_row("work/code-review", "evt-1", "2026-10-16T12:00:00+00:00");
  row["source"]["future_source_field"] = json!("x");
  let error =
    add_row(dir.path(), &row).expect_err("the input boundary refuses an unknown source key");
  assert!(error.to_string().contains("source.future_source_field"), "{error}");
}

#[test]
fn add_refuses_a_repeated_source_and_chosen_and_names_the_existing_row() {
  let dir = empty_dir();
  let row = valid_row("work/code-review", "evt-1", "2026-10-16T12:00:00+00:00");
  assert_eq!(add_row(dir.path(), &row).unwrap(), "T1");
  let error = add_row(dir.path(), &row).expect_err("the same source and chosen is refused");
  let message = error.to_string();
  assert!(message.contains("duplicate of T1"), "{message}");
}

#[test]
fn a_corrected_row_lands_after_the_misread_row_is_retracted() {
  let dir = empty_dir();
  let row = valid_row("work/code-review", "evt-1", "2026-10-16T12:00:00+00:00");
  assert_eq!(add_row(dir.path(), &row).unwrap(), "T1");
  add_mark(dir.path(), "T1", MarkStatus::Retracted("misread source".into())).unwrap();

  let mut corrected = row.clone();
  corrected["reason"] = json!("the source named the other fork");
  assert_eq!(
    add_row(dir.path(), &corrected).unwrap(),
    "T2",
    "a retracted row does not block the correction of its decision"
  );

  let error = add_row(dir.path(), &corrected).expect_err("the corrected row is the live precedent");
  assert!(error.to_string().contains("duplicate of T2"), "{error}");

  let store = load_store(dir.path()).unwrap();
  let active: Vec<&str> = store.active_rows().iter().map(|row| row.id.as_str()).collect();
  assert_eq!(active, ["T2"], "{active:?}");
  assert!(matches!(store.status("T1"), Some(RowStatus::Retracted(_))));
}

#[test]
fn a_repeat_of_a_covered_or_superseded_row_is_still_refused() {
  let dir = empty_dir();
  let covered = valid_row("work/code-review", "evt-1", "2026-10-16T12:00:00+00:00");
  assert_eq!(add_row(dir.path(), &covered).unwrap(), "T1");
  add_mark(dir.path(), "T1", MarkStatus::Covered("memory:work/code-review/known-limits".into()))
    .unwrap();
  let error = add_row(dir.path(), &covered).expect_err("a covered row still blocks a repeat");
  assert!(error.to_string().contains("duplicate of T1"), "{error}");

  let superseded = valid_row("work/code-review", "evt-2", "2026-10-17T12:00:00+00:00");
  assert_eq!(add_row(dir.path(), &superseded).unwrap(), "T2");
  let mut replacement = valid_row("work/code-review", "evt-3", "2026-10-18T12:00:00+00:00");
  replacement["chosen"] = json!("change the code");
  replacement["supersedes"] = json!("T2");
  assert_eq!(add_row(dir.path(), &replacement).unwrap(), "T3");
  let error = add_row(dir.path(), &superseded).expect_err("a superseded row still blocks a repeat");
  assert!(error.to_string().contains("duplicate of T2"), "{error}");
}

#[test]
fn two_comment_items_of_one_event_both_land_and_a_rerun_of_one_is_refused() {
  let dir = empty_dir();
  let mut first = valid_row("work/code-review", "evt-1", "2026-10-16T12:00:00+00:00");
  first["source"]["comment_item"] = json!(3);
  let mut second = first.clone();
  second["source"]["comment_item"] = json!(5);
  assert_eq!(add_row(dir.path(), &first).unwrap(), "T1");
  assert_eq!(
    add_row(dir.path(), &second).unwrap(),
    "T2",
    "a different comment item is another decision"
  );
  let error = add_row(dir.path(), &first).expect_err("the same event and item is refused");
  assert!(error.to_string().contains("duplicate of T1"), "{error}");

  let store = load_store(dir.path()).unwrap();
  let items: Vec<Option<u64>> = store.rows().map(|row| row.source.comment_item).collect();
  assert_eq!(items, [Some(3), Some(5)]);
}

#[test]
fn a_row_with_a_comment_item_lands_beside_an_older_row_of_the_same_event_without_one() {
  let dir = empty_dir();
  add_row(dir.path(), &valid_row("work/code-review", "evt-1", "2026-10-16T12:00:00+00:00"))
    .unwrap();
  let mut numbered = valid_row("work/code-review", "evt-1", "2026-10-16T12:00:00+00:00");
  numbered["situation"] = json!("another item of the same batch");
  numbered["source"]["comment_item"] = json!(5);
  assert_eq!(add_row(dir.path(), &numbered).unwrap(), "T2");
}

#[test]
fn a_non_numeric_comment_item_is_refused() {
  let dir = empty_dir();
  let mut row = valid_row("work/code-review", "evt-1", "2026-10-16T12:00:00+00:00");
  row["source"]["comment_item"] = json!("3");
  let error = add_row(dir.path(), &row).expect_err("a comment item is a number");
  assert!(error.to_string().contains("source.comment_item"), "{error}");
}

#[test]
fn a_superseding_row_and_a_mark_take_the_old_row_out_of_the_view() {
  let dir = empty_dir();
  add_row(dir.path(), &valid_row("work/code-review", "evt-1", "2026-10-16T12:00:00+00:00"))
    .unwrap();
  let mut reversal = valid_row("work/code-review", "evt-2", "2026-10-20T12:00:00+00:00");
  reversal["chosen"] = json!("change the code");
  reversal["supersedes"] = json!("T1");
  add_row(dir.path(), &reversal).unwrap();
  add_mark(dir.path(), "T2", MarkStatus::Covered("memory:work/code-review/known-limits".into()))
    .unwrap();

  let store = load_store(dir.path()).unwrap();
  let active: Vec<&str> = store.active_rows().iter().map(|row| row.id.as_str()).collect();
  assert!(active.is_empty(), "{active:?}");
  let (active, covered) =
    store.query_domain("work/code-review").expect("the covered row keeps the domain known");
  assert!(active.is_empty(), "{active:?}");
  assert_eq!(covered.len(), 1, "{covered:?}");
  assert!(store.index_text().is_empty());
}

#[test]
fn a_mark_requires_an_active_row() {
  let dir = empty_dir();
  add_row(dir.path(), &valid_row("work/code-review", "evt-1", "2026-10-16T12:00:00+00:00"))
    .unwrap();
  add_mark(dir.path(), "T1", MarkStatus::Retracted("misread source".into())).unwrap();
  let error = add_mark(dir.path(), "T1", MarkStatus::Retracted("misread source".into()))
    .expect_err("a second mark finds no active row");
  assert!(error.to_string().contains("not active"), "{error}");
}

#[test]
fn query_of_an_unknown_domain_lists_the_known_domains() {
  let dir = empty_dir();
  add_row(dir.path(), &valid_row("work/code-review", "evt-1", "2026-10-16T12:00:00+00:00"))
    .unwrap();
  let store = load_store(dir.path()).unwrap();
  let error = store.query_domain("life/food").expect_err("an unknown domain fails");
  assert!(error.contains("unknown domain: life/food"), "{error}");
  assert!(error.contains("work/code-review"), "{error}");
}

#[test]
fn index_bytes_depend_only_on_the_set_of_domains() {
  let dir = empty_dir();
  add_row(dir.path(), &valid_row("work/code-review", "evt-1", "2026-10-16T12:00:00+00:00"))
    .unwrap();
  let first = load_store(dir.path()).unwrap().index_text();
  assert!(first.starts_with(INDEX_HEADER));
  assert!(first.ends_with("\nwork/code-review"));
  add_row(dir.path(), &valid_row("work/code-review", "evt-2", "2026-10-17T12:00:00+00:00"))
    .unwrap();
  assert_eq!(load_store(dir.path()).unwrap().index_text(), first);
  add_row(dir.path(), &valid_row("life/food", "evt-3", "2026-10-18T12:00:00+00:00")).unwrap();
  let second = load_store(dir.path()).unwrap().index_text();
  assert_eq!(second, format!("{INDEX_HEADER}\nlife/food\nwork/code-review"));
}

#[test]
fn the_as_of_view_keeps_a_row_that_a_later_row_superseded() {
  let dir = empty_dir();
  add_row(dir.path(), &valid_row("work/code-review", "evt-1", "2026-01-01T12:00:00+00:00"))
    .unwrap();
  let mut reversal = valid_row("work/code-review", "evt-2", "2026-02-01T12:00:00+00:00");
  reversal["chosen"] = json!("change the code");
  reversal["supersedes"] = json!("T1");
  add_row(dir.path(), &reversal).unwrap();
  let store = load_store(dir.path()).unwrap();

  let moment = OffsetDateTime::parse("2026-01-15T12:00:00+00:00", &Rfc3339).unwrap();
  let then: Vec<&str> =
    store.rows_as_of("work/code-review", moment).iter().map(|row| row.id.as_str()).collect();
  assert_eq!(then, ["T1"], "the superseding row had not happened yet");

  let later = OffsetDateTime::parse("2026-03-01T12:00:00+00:00", &Rfc3339).unwrap();
  let now: Vec<&str> =
    store.rows_as_of("work/code-review", later).iter().map(|row| row.id.as_str()).collect();
  assert_eq!(now, ["T2"]);

  add_mark(dir.path(), "T2", MarkStatus::Retracted("misread source".into())).unwrap();
  let retracted = load_store(dir.path()).unwrap();
  assert!(
    retracted.rows_as_of("work/code-review", later).is_empty(),
    "a retracted row is no precedent"
  );
}
