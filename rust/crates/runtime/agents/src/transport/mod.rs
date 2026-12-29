//! Process creation, durable stream following, and recovery helpers.

pub mod cgroup;
pub mod cursor;
pub mod final_stdout;
pub mod follow;
mod hierarchy;
pub mod identity;
pub mod initial_stdin;
pub mod kill;
pub mod pipe_writer;
pub mod prompt_write;
pub mod recovery;
pub mod rotation;
pub mod run_gate;
pub mod silence;
pub mod spawn;
pub mod turn_weight;
pub mod unread_prompt;
