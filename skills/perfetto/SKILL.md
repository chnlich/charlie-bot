---
name: perfetto
description: Use when the user wants to view, inspect, or share Perfetto/Chrome trace files -- triggered by words like "trace", "perf", "perfetto", "profiling", "trace viewer", or when dealing with trace JSON files from training runs.
version: 1.0.0
---

# Perfetto Trace Viewer

Generate links to the CharlieBot built-in Perfetto trace viewer, which can merge **cross-rank** traces of the same time
window into a single view.

`<base_url>` is the **CharlieBot URL** entry of host memory.

- `<base_url>/perfetto?dir=<absolute-path>` merges every `*.json` trace in the directory, labeled by rank;
  `&pattern=<glob>` narrows the files and `&title=<text>` names the page. It assumes one trace per rank of the **same**
  time window: give each window its own link.
- `<base_url>/perfetto?trace=/absolute_filepath/<path>` (repeatable) shows the named files, paths written as the
  `file-server` skill writes a file link.
- Only JSON traces merge; a protobuf trace shows only the first file.
