# charliebot-backends: charlie_code driver

The `charlie-code` backend type: the CharlieCode CLI against an OpenAI-compatible endpoint. CLC's usage lives only
in CharlieBot's own run logs, so its usage source has no log reader.

`flags` holds the CLI option names that the backend and the preflight check share, and [options.rs](options.rs) holds the
option keys and their bounds.
