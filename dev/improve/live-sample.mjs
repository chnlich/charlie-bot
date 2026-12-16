// The live read-only sample of a ux round. For each page that live-sample-select.sh selected, it captures the page at each
// window size. Each page opens through ux-shot.mjs's browser, so its requests pass the read guard of live-read-guard.mjs:
// a GET in the read table goes through, and every other request is refused and counted.
//
//   LIVE_SAMPLE_ACCESS_KEY=<key> IMPROVE_BROWSER=<pinned Chrome> node dev/improve/live-sample.mjs <selection> <out dir>
//
// The selection is a TSV of `<session id><TAB><page URL>` rows. Each page's captures go to <out dir> as
// `<id, 8 characters>-<session or artifact>-<WIDTH>x<HEIGHT>.png`. <out dir>/live-sample.tsv gets one row per page: the
// session id, the page's path with its query, the requests the guard refused during the page's loads, and the result.
//
// The browser profile is PROFILE_DIR. It holds the access key in its local storage, so the run removes it before the
// browser starts and after the browser closes.
//
// A page fails the sample, with the reason on stderr, when the session page's bootstrap request does not answer 2xx,
// when the session page shows no session content, or when the page is not the app (ux-shot.mjs refuses it). The key
// reaches the browser through the request headers and the page's storage only; nothing prints it.

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { evaluate } from './live-page-facts.mjs';
import { WINDOW_SIZES } from './ux-input-profile.mjs';
import {
  LOAD_WAIT_MS,
  launchChromeOnProfile,
  pinnedBrowser,
  shootView,
  sleep,
  writeCaptures,
} from './ux-shot.mjs';

export const PROFILE_DIR = '/tmp/charliebot-live-sample/profile';
const SETTLE_MS = 1000;

// Reads the selection: one row per page, `<session id><TAB><page URL>`.
export function parseSelection(text) {
  return text
    .split('\n')
    .filter((line) => line.length > 0)
    .map((line) => {
      const fields = line.split('\t');
      if (fields.length !== 2) throw new Error(`a selection row is not two columns: ${line}`);
      return { id: fields[0], url: new URL(fields[1]) };
    });
}

// The kind of a page: an HTML artifact is served under /absolute_filepath, and a session page is the app at /.
function pageKind(url) {
  return url.pathname.startsWith('/absolute_filepath/') ? 'artifact' : 'session';
}

// The number of session content nodes on the page of `send`.
function countMessages(send) {
  return evaluate(send, "document.querySelectorAll('#messages [data-message-id]').length");
}

function bootstrapPath(id) {
  return `/api/sessions/${id}/bootstrap`;
}

// Resolves once the page has recorded an answer to its session's bootstrap request, or once LOAD_WAIT_MS has passed
// without one; checkSessionLoad then names a missing answer. The read guard records an answer only after it continues
// the request, so the answer can arrive after the capture has closed the page's view.
async function awaitBootstrapAnswer(page, id) {
  const deadline = Date.now() + LOAD_WAIT_MS;
  const answered = () => page.responses().some((response) => new URL(response.url).pathname === bootstrapPath(id));
  while (!answered() && Date.now() < deadline) await sleep(50);
}

// Refuses a session page's load whose bootstrap request did not answer 2xx, or whose page shows no session content.
function checkSessionLoad(id, load) {
  const answers = load.responses.filter((response) => new URL(response.url).pathname === bootstrapPath(id));
  const answer = answers.at(-1);
  if (!answer) throw new Error(`the session page of ${id} made no bootstrap request`);
  if (answer.status < 200 || answer.status > 299) {
    throw new Error(`the session page of ${id}: its bootstrap answered ${answer.status}, not 2xx`);
  }
  if (load.messages === 0) throw new Error(`the session page of ${id} shows no session content`);
}

// Captures one page at each window size and checks its loads. Resolves to the captures and the requests refused across
// the loads. A load's counts are read as its capture closes it, so a request after the capture is not counted.
async function samplePage(browser, { id, url }, key, settleMs) {
  const kind = pageKind(url);
  const loads = [];
  const openPageFor = async () => {
    const page = await browser.openPage({ origin: url.origin, key });
    const load = { refused: 0, responses: [], messages: 0, status: undefined };
    loads.push(load);
    return {
      send: page.send,
      async navigate(target) {
        load.status = await page.navigate(target);
        return load.status;
      },
      async close() {
        // A view that answered 2xx runs its app, which requests its bootstrap; any other answer runs no app.
        if (kind === 'session' && load.status >= 200 && load.status <= 299) await awaitBootstrapAnswer(page, id);
        load.refused = page.refused();
        load.responses = page.responses();
        try {
          if (kind === 'session') load.messages = await countMessages(page.send);
        } finally {
          await page.close();
        }
      },
    };
  };
  const captures = await shootView(openPageFor, url.href, WINDOW_SIZES, settleMs);
  let refused = 0;
  for (const load of loads) {
    refused += load.refused;
    if (kind === 'session') checkSessionLoad(id, load);
  }
  return { captures, refused };
}

// The command: samples each selected page, writes its captures and the TSV. Returns the exit status.
export async function main(
  argv,
  { profileDir = process.env.LIVE_SAMPLE_PROFILE_DIR || PROFILE_DIR, settleMs = SETTLE_MS } = {},
) {
  const [selectionFile, outDir, ...rest] = argv;
  if (!selectionFile || !outDir || rest.length > 0) {
    console.error('usage: live-sample.mjs <selection tsv> <out dir>');
    return 2;
  }
  let browser;
  try {
    const key = process.env.LIVE_SAMPLE_ACCESS_KEY;
    if (!key) throw new Error('LIVE_SAMPLE_ACCESS_KEY is not set');
    const pages = parseSelection(fs.readFileSync(selectionFile, 'utf8'));
    fs.rmSync(profileDir, { recursive: true, force: true });
    fs.mkdirSync(profileDir, { recursive: true, mode: 0o700 });
    browser = await launchChromeOnProfile(pinnedBrowser(), profileDir);
    const rows = [];
    for (const page of pages) {
      const kind = pageKind(page.url);
      const sampled = await samplePage(browser, page, key, settleMs);
      const prefix = path.join(outDir, `${page.id.slice(0, 8)}-${kind}`);
      for (const written of writeCaptures(sampled.captures, prefix)) console.log(`live-sample: wrote ${written.file}`);
      rows.push(`${page.id}\t${page.url.pathname}${page.url.search}\t${sampled.refused}\tok`);
    }
    fs.mkdirSync(outDir, { recursive: true });
    fs.writeFileSync(path.join(outDir, 'live-sample.tsv'), rows.map((row) => `${row}\n`).join(''));
    return 0;
  } catch (error) {
    console.error(`live-sample: ${error.message}`);
    return 1;
  } finally {
    await browser?.close();
    fs.rmSync(profileDir, { recursive: true, force: true });
  }
}

if (process.argv[1] && fileURLToPath(import.meta.url) === path.resolve(process.argv[1])) {
  process.exitCode = await main(process.argv.slice(2));
}
