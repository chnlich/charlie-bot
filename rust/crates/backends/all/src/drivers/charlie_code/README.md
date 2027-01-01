# charliebot-backends: charlie_code driver

The `charlie-code` backend type: the CharlieCode CLI against an OpenAI-compatible endpoint. CLC's usage lives only
in CharlieBot's own run logs, so its usage source has no log reader.

## Public API

- `register`, `register_with_host` and `USAGE_SOURCE`
- `factory::CharlieCodeFactory`, which builds one backend per launch from the option entry
- `flags`, the CLI option names shared by the backend and the preflight check
- `options::{CharlieCodeOption, SCHEMA}`, the type-specific option fields and their bounds
- `API_KEY_ENV`, `BINARY_NAME` and `TASK_FILE_NAME`; `CharlieCodeBackend` and the event translator stay private to the crate
