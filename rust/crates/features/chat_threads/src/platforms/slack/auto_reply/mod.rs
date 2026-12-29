//! The Slack auto-reply: the reply pipeline that decides a message sent to the operator from sources colleagues can
//! open, the backfill that records those decisions for past messages, and the cron handler that records the decisions
//! of new messages and sends their drafts through the one send path. The pipeline and the backfill never send to Slack.

pub mod audience;
mod author;
pub mod backfill;
pub mod burst;
pub mod burst_read;
pub mod calls;
pub mod citations;
pub mod cli;
pub mod decision;
pub mod fixed_text;
pub mod found_files;
pub mod github;
pub mod handler;
pub mod job_access;
pub mod job_ids;
pub mod job_parse;
pub mod job_remote;
pub mod job_source;
pub mod material;
pub mod message;
pub mod operator_answer;
pub mod passages;
pub mod pipeline;
pub mod rate_limit;
pub(crate) mod read_counts;
pub mod reader;
pub mod sources;
pub mod ts;

#[cfg(test)]
mod answer_check_tests;
#[cfg(test)]
mod job_fake;
#[cfg(test)]
mod tests;
