//! The Slack auto-reply: the reply pipeline that answers a message sent to the operator from sources colleagues can
//! open, and the backfill that records its decisions for past messages. Nothing here sends to Slack.

pub mod audience;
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
pub mod reader;
pub mod sources;
pub mod ts;

#[cfg(test)]
mod job_fake;
#[cfg(test)]
mod tests;
