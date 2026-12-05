//! The launcher's improve-evidence age filter, checked against the disk sweep's strict nanosecond boundary.

use std::fs;

use charliebot_shell_harness::{self as harness, Sandbox};

fn append_listing_record(records: &mut Vec<u8>, kind: &str, name: &str) {
  records.extend_from_slice(kind.as_bytes());
  records.push(0);
  records.extend_from_slice(b"1\0");
  records.extend_from_slice(name.as_bytes());
  records.push(0);
}

#[test]
#[ignore = "integration"]
fn the_age_filter_keeps_the_exact_cutoff_and_drops_a_tree_one_nanosecond_past_it() {
  const CUTOFF_SECONDS: &str = "1999395200";
  const CUTOFF_NANOSECONDS: &str = "500000000";

  let sandbox = Sandbox::new();
  let ages = sandbox.root().join("ages.list");
  let listing = sandbox.root().join("remote.list");
  let mut age_records = Vec::new();
  age_records.extend_from_slice(b"1999395200.499999998 expired/file\0");
  age_records.extend_from_slice(b"1999395200.499999999 expired\0");
  age_records.extend_from_slice(b"1999395200.400000000 exact/file\0");
  age_records.extend_from_slice(b"1999395200.500000000 exact\0");
  age_records.extend_from_slice(b"1999395200.500000001 recent/file\0");
  age_records.extend_from_slice(b"1999395200.100000000 root-note\0");
  age_records.extend_from_slice(b"1999395200.100000000 root-link\0");
  fs::write(&ages, age_records).expect("the whole-tree ages");

  let mut listing_records = Vec::new();
  for name in ["expired/file", "exact/file", "recent/file"] {
    append_listing_record(&mut listing_records, "f", name);
  }
  append_listing_record(&mut listing_records, "f", "root-note");
  append_listing_record(&mut listing_records, "l", "root-link");
  fs::write(&listing, listing_records).expect("the remote listing");

  let module = harness::repo_root().join("dev/improve/evidence-age.sh");
  let env = sandbox.env();
  let mut command = harness::command("bash", &env);
  command
    .arg("-c")
    .arg("source \"$1\"; filter_rounds_within_line \"$2\" \"$3\" \"$4\" \"$5\"")
    .arg("evidence-age-test")
    .arg(module)
    .arg(&ages)
    .arg(&listing)
    .arg(CUTOFF_SECONDS)
    .arg(CUTOFF_NANOSECONDS);
  let run = harness::run(&mut command);

  assert_eq!(run.code, 0, "{}", run.describe());
  let mut expected = Vec::new();
  append_listing_record(&mut expected, "f", "exact/file");
  append_listing_record(&mut expected, "f", "recent/file");
  append_listing_record(&mut expected, "f", "root-note");
  append_listing_record(&mut expected, "l", "root-link");
  assert_eq!(run.stdout.as_bytes(), expected.as_slice(), "{}", run.describe());
}
