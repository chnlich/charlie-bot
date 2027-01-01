# `charliebot-store`

The single writer for session metadata and chat event logs. A caller reads and writes these files through this crate's
functions, so a format change lands in one place.

The crate also owns the shared run files: `run_records` the run event line and its strict decode, `run_event_scan` the
newest-first reader, `run_conclusion` a run's conclusion with its kept `conclusion.md`, and `trigger_files` the trigger
record and its file.

Two decodes of a run event line exist. The strict one (`run_records::decode_event_line`,
`run_records::read_event_values`) fails on a bad line. The skip one (`run_event_scan::parse_event_line` and the
newest-first walk) passes over a blank line and a line that is not JSON. Pick by whether a bad line must stop the caller.
