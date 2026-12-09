# charliebot-backends: anthropic_compatible driver

The `cc-anthropic-compatible` backend type: Claude Code against a
configured Anthropic-compatible endpoint.

## Public API

| Rust item | What it provides |
| --- | --- |
| `charliebot_backends::drivers::anthropic_compatible::{TYPE_NAME, register}` | The backend type name and its registration. |
| `charliebot_backends::drivers::anthropic_compatible::{factory, options}` | The factory and option fields (`usage` stays private). |
