// Redacts the access key from a Chrome network log. The key travels in URLs as the `token` query parameter, and Chrome
// writes each URL in full into the log, so each `token` query value in the file's text is replaced by REDACTED. The
// pass works on the text, not on parsed JSON, so a log that Chrome left incomplete is redacted too. The parameter name,
// the path and every other byte of the file stay as they are. A token value is URL-safe text, so JSON escaping does not
// split it. The value ends at `&`, `#`, whitespace, `"` (the end of a JSON string) or `\` (the start of a JSON escape,
// such as the `\r\n` that ends a request line). This module owns the rule; tabs.mjs applies it to the URLs a tab
// stores.

import fs from 'node:fs';
import path from 'node:path';

// A `token` query value: from `?token=` or `&token=` to the first character that ends it.
const TOKEN_VALUE = /([?&]token=)[^&#\s"\\]*/g;

// Returns `text` with each token value replaced. An undefined text stays undefined.
export function redactTokenText(text) {
  return text?.replace(TOKEN_VALUE, '$1REDACTED');
}

// Redacts the network log at `netLogPath`. The redacted text is written to a temporary file in the same directory, with
// mode 0600, and renamed over the log, so the log is never left half written. Throws when the file is missing; nothing
// is caught.
export function redactNetLog(netLogPath) {
  const text = fs.readFileSync(netLogPath, 'utf8');
  const temporary = path.join(path.dirname(netLogPath), `.${path.basename(netLogPath)}.${process.pid}.redact`);
  fs.writeFileSync(temporary, redactTokenText(text), { flag: 'wx', mode: 0o600 });
  fs.renameSync(temporary, netLogPath);
}
