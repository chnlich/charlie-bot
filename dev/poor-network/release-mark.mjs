// The release mark: the comment a published release leaves in the trial tree's served stylesheet. The file counts
// in the server's static asset digest and the chat page inlines it into every response, so the mark moves the
// version the server answers and the bytes of the page it serves. A `.js` name of the same tree sits in the build's
// minified inline-script table, whose sha256 a changed source fails at render; a stylesheet carries no such guard.

import fs from 'node:fs';
import path from 'node:path';

// The served file a release mark appends to, relative to the trial tree's root: the stylesheet the chat page's
// template includes.
export const RELEASE_MARK_PATH = 'web/static/css/styles.css';

// Appends `text` to the trial tree's served stylesheet as one CSS comment.
export function appendReleaseMark(root, text) {
  fs.appendFileSync(path.join(root, RELEASE_MARK_PATH), `\n/* ${text} */\n`);
}
