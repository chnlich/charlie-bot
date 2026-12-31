//! The hosts of the services that `charliebot google request` serves.

/// The hosts `request` sends an access token to: the services it serves. A wider `googleapis.com` match would admit
/// Cloud Storage, where anyone who owns a bucket can log the path and query of each request to it.
pub const HOSTS: [&str; 9] = [
  "www.googleapis.com",
  "gmail.googleapis.com",
  "docs.googleapis.com",
  "sheets.googleapis.com",
  "slides.googleapis.com",
  "drive.googleapis.com",
  "calendar.googleapis.com",
  "people.googleapis.com",
  "tasks.googleapis.com",
];
