//! The history answer's compressed form is built with the history memo's lock released.

use charliebot_compat::compression::{ResponseEncoding, gzip_level_four};
use charliebot_store::metadata::UtcDateTime;
use std::sync::Arc;

use crate::concurrency::{HISTORY_MEMO, history_answer_with};
use crate::test_support;

#[test]
fn the_history_form_compresses_with_the_memo_unlocked_and_keeps_it() {
  // The fixture holds the sidebar gate, and every test that reaches HISTORY_MEMO holds it too, so no other test of this
  // binary holds the memo while this one runs.
  let (_home, handles) = test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let now = UtcDateTime::now();
  let first = history_answer_with(&features.store, "7d", now, ResponseEncoding::Gzip, |_, body| {
    assert!(
      HISTORY_MEMO.try_lock().is_ok(),
      "the history memo lock is free while the form compresses"
    );
    gzip_level_four(body)
  })
  .expect("the history answer builds");
  let form = first.compressed.expect("a gzip client gets the compressed form").bytes;
  assert_eq!(form.as_ref(), gzip_level_four(&first.body).as_slice());
  let repeat = history_answer_with(&features.store, "7d", now, ResponseEncoding::Gzip, |_, _| {
    panic!("the kept form answers the repeat without compressing")
  })
  .expect("the repeat answer builds");
  assert_eq!(repeat.compressed.expect("the repeat takes the kept form").bytes, form);
}
