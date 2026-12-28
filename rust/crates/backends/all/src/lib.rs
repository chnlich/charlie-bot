//! The model backends: one driver per backend type, each running a model CLI or an HTTP endpoint for a session turn.

#[macro_use(println)]
extern crate charliebot_core;

pub mod drivers;
pub mod shared;
