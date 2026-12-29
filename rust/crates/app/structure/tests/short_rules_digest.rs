//! The drift check of the shorter worker rules (`charliebot-tasks`, `prompts/short_rules.rs`). While both texts are in
//! use, a rule that changes in a full file is carried into its short file. This check runs before a landing writes main.

use charliebot_core::text_repr::sha256_hex;

/// Each full rule file, its short file, its text, and the digest of the text that the short file was last compared with.
const COMPARED_FULL_FILES: [(&str, &str, &str, &str); 2] = [
  (
    "prompts/worker.md",
    "prompts/worker_short.md",
    include_str!("../../../../../prompts/worker.md"),
    "97aaf167b7f02c47059499c6329ae182e21cc0726f7303b062b5b15d53bd484b",
  ),
  (
    "prompts/task_base.md",
    "prompts/task_base_short.md",
    include_str!("../../../../../prompts/task_base.md"),
    "9e5ddbd9c184e48915a68e92fb424b0713758a71cfc0c73e7d4fd548d5e22e65",
  ),
];

#[test]
fn a_changed_full_rule_file_was_compared_with_its_short_file() {
  for (full, short, text, compared) in COMPARED_FULL_FILES {
    let actual = sha256_hex(text);
    assert_eq!(
      actual, compared,
      "{full} changed: carry each changed limit into {short}, then set the digest of {full} in \
       COMPARED_FULL_FILES (rust/crates/app/structure/tests/short_rules_digest.rs) to {actual}"
    );
  }
}
