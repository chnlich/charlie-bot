//! The `## ` headings of a task spec. A section opens at its heading and closes at the next one.

/// The section names that more than one module reads by name.
pub const SOURCE_FILES: &str = "Source Files";
pub const REQUIRED_BEHAVIOR: &str = "Required Behavior";
pub const ACCEPTANCE_TESTS: &str = "Acceptance Tests";
pub const REVIEWER_CHECKLIST: &str = "Reviewer Checklist";

/// Whether `line` opens the section named `heading`.
pub fn is_heading(line: &str, heading: &str) -> bool {
  line.strip_prefix("## ").is_some_and(|name| name.trim_end_matches([' ', '\t']) == heading)
}

/// Whether `line` opens a section of any name.
pub fn is_next_heading(line: &&str) -> bool {
  line.starts_with("## ") && line.len() > 3
}
