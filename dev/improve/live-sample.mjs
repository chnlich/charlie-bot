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
// One picture of a run is taken one screen down (ux-scroll.mjs) in place of its first screen: the first page and size
// that can scroll. The line that names its file says so; when no page can scroll, the run says that instead.
//
// The browser profile is PROFILE_DIR. It holds the access key in its local storage, so the run removes it before the
// browser starts and after the browser closes.
//
// A session page embeds its data in SESSION_BOOTSTRAP and requests /api/sessions/{id}/bootstrap only when that is
// empty. Its capture waits up to LOAD_WAIT_MS for a session content node. A page fails the sample, with the reason on
// stderr, when no content node appears, when the embedded data names another session, when a bootstrap request answers
// other than 2xx, or when the page is not the app (ux-shot.mjs refuses it). The key reaches the browser through the
// request headers and the page's storage only; nothing prints it.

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

// The session id of the data the page embeds, or null when it embeds none.
function embeddedSessionId(send) {
  return evaluate(send, "typeof SESSION_BOOTSTRAP === 'undefined' ? null : SESSION_BOOTSTRAP?.session.id ?? null");
}

// The answers the page has received to its session's bootstrap request.
function bootstrapAnswers(id, responses) {
  return responses.filter((response) => new URL(response.url).pathname === `/api/sessions/${id}/bootstrap`);
}

const is2xx = (status) => status >= 200 && status <= 299;

// Resolves once the page shows session content, once its bootstrap request has answered other than 2xx (no content
// follows that), or after LOAD_WAIT_MS; checkSessionLoad names what is wrong.
async function awaitSessionContent(page, id) {
  const deadline = Date.now() + LOAD_WAIT_MS;
  while (Date.now() < deadline) {
    if (bootstrapAnswers(id, page.responses()).some((answer) => !is2xx(answer.status))) return;
    if (await countMessages(page.send) > 0) return;
    await sleep(50);
  }
}

// Refuses a session page's load that embeds another session, has a bootstrap answer other than 2xx, or shows no
// session content.
function checkSessionLoad(id, load) {
  if (load.embeddedId !== null && load.embeddedId !== id) {
    throw new Error(`the session page of ${id} embeds the data of ${load.embeddedId}`);
  }
  const refused = bootstrapAnswers(id, load.responses).find((answer) => !is2xx(answer.status));
  if (refused) throw new Error(`the session page of ${id}: its bootstrap answered ${refused.status}, not 2xx`);
  if (load.messages === 0) throw new Error(`the session page of ${id} shows no session content`);
}

// Captures one page at each window size and checks its loads. Resolves to the captures and the requests refused across
// the loads. A load's counts are read as its capture closes it, so a request after the capture is not counted.
async function samplePage(browser, { id, url }, key, settleMs, scrollOne) {
  const kind = pageKind(url);
  const loads = [];
  const openPageFor = async () => {
    const page = await browser.openPage({ origin: url.origin, key });
    const load = { refused: 0, responses: [], messages: 0, embeddedId: null };
    loads.push(load);
    return {
      send: page.send,
      async navigate(target) {
        const status = await page.navigate(target);
        // Only a 2xx view runs the app, which draws the content.
        if (kind === 'session' && is2xx(status)) await awaitSessionContent(page, id);
        return status;
      },
      async close() {
        load.refused = page.refused();
        load.responses = page.responses();
        try {
          if (kind === 'session') {
            load.messages = await countMessages(page.send);
            load.embeddedId = await embeddedSessionId(page.send);
          }
        } finally {
          await page.close();
        }
      },
    };
  };
  const captures = await shootView(openPageFor, url.href, WINDOW_SIZES, settleMs, { scrollOne });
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
    let scrollWanted = true;
    for (const page of pages) {
      const kind = pageKind(page.url);
      const sampled = await samplePage(browser, page, key, settleMs, scrollWanted);
      const prefix = path.join(outDir, `${page.id.slice(0, 8)}-${kind}`);
      for (const written of writeCaptures(sampled.captures, prefix)) {
        const note = written.scrolled ? ' (scrolled one screen down)' : '';
        console.log(`live-sample: wrote ${written.file}${note}`);
        if (written.scrolled) scrollWanted = false;
      }
      rows.push(`${page.id}\t${page.url.pathname}${page.url.search}\t${sampled.refused}\tok`);
    }
    if (scrollWanted) console.log('live-sample: no page can scroll; every picture is a first screen');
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
