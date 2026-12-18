# `charliebot-store`

The single writer for session metadata and chat event logs. `run_records` owns the run event line and its strict decode.
`run_event_scan` owns the newest-first reader and the skip-contract line decode. `run_conclusion` owns a run's conclusion
and its kept `conclusion.md`. `trigger_files` owns the trigger record and its file.

## Public API

- `run_records::event_line`
- `run_event_scan::parse_event_line` and `run_records::read_event_lines_lossy`
- `run_records::decode_event_line`, `run_records::read_event_values` and `run_records::EventReadError`. The strict decode fails a bad line.
- `run_event_scan::visit_events_from_end`, `run_event_scan::NewestFirstEvents` and `run_event_scan::EventScanStats`
- `run_conclusion::read_run_conclusion`, `run_conclusion::write_run_conclusion` and `run_conclusion::CONCLUSION_FILE_NAME`
- `trigger_files::TriggerStatus`
- `trigger_files::WatchTarget`
- `trigger_files::PendingTrigger`
- `trigger_files::fresh_uuid`
- `trigger_files::trigger_path`
- `trigger_files::read_trigger`, and `metadata::read_metadata_value` for a raw document, trigger files included
- `trigger_files::write_trigger`
