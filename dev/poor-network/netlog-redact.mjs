// Redacts the access key from a Chrome network log. The key travels in URLs as the `token` query parameter, and
// Chrome's log records each URL in full, so each `token` query value in the log's strings is replaced by REDACTED. The
// parameter name, the path and every other part of a string stay as they are. tabs.mjs applies the same parameter to a
// single URL (redactTokenQuery). A log string can also hold a request line, so the value here ends at whitespace too.

import fs from 'node:fs';
import path from 'node:path';

// A `token` query value: from `?token=` or `&token=` to the next `&`, `#`, whitespace or the end of the string.
const TOKEN_QUERY = /([?&]token=)[^&#\s]*/g;

// Returns `value` with the token values of every string in it replaced. Objects and arrays are walked in place.
function redactValue(value) {
  if (typeof value === 'string') {
    return value.replace(TOKEN_QUERY, '$1REDACTED');
  }
  if (value !== null && typeof value === 'object') {
    for (const key of Object.keys(value)) {
      value[key] = redactValue(value[key]);
    }
  }
  return value;
}

// Redacts the network log at `netLogPath`. The redacted text is written to a temporary file in the same directory, with
// mode 0600, and renamed over the log, so the log is never left half written. Throws when the file is missing or is not
// JSON, and the file keeps its text then.
export function redactNetLog(netLogPath) {
  const netlog = JSON.parse(fs.readFileSync(netLogPath, 'utf8'));
  const temporary = path.join(path.dirname(netLogPath), `.${path.basename(netLogPath)}.${process.pid}.redact`);
  fs.writeFileSync(temporary, JSON.stringify(redactValue(netlog)), { flag: 'wx', mode: 0o600 });
  fs.renameSync(temporary, netLogPath);
}
