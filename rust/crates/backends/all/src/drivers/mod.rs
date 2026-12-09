//! One driver per backend type. Each driver module holds its option, factory, lifecycle, event translation and usage
//! source, and registers them through `register`.

pub mod anthropic_compatible;
pub mod antigravity;
pub mod charlie_code;
pub mod claude_code;
pub mod codex;
pub mod devin;
pub mod gemini;
pub mod openai_compatible;
pub mod opencode;
