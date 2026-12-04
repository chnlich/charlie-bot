//! The session listener: a chat place (a Slack, Discord or Feishu channel or thread) that one session listens to. The
//! listener file of a place names the session and holds each thread's read point (`place`, `arrival`, `backfill`).
//! Messages reach the session through the arrival store, and a connect catches each listened thread up from its read
//! point.

pub mod api;
pub mod arrival;
pub mod attach;
pub mod backfill;
pub mod convert;
pub mod place;
pub mod turn;
