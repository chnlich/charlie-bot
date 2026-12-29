//! The labels that open an input in a turn prompt. The crates that compose the prompt write them, and the usage waste
//! scan finds them in a run's launch text, so a label changes here for both sides at once. A run's stored launch text
//! keeps the labels it was written with.

/// The whole line above a user message of a manager session.
pub const USER_MESSAGE: &str = "[User message]";

/// What a scheduled trigger's input starts with, before the trigger's content.
pub const SCHEDULED_TRIGGER: &str = "[Scheduled trigger] ";

/// What the content of a fired wait trigger starts with. A `]` follows it, or ` | <reason>]` when the trigger watched
/// targets.
pub const TRIGGER_FIRED: &str = "[Scheduled trigger fired";
