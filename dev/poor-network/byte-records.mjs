// The byte-attribution records of a bench rep: the builders behind the keys the analysis reads (receivedBytesByUrl,
// frameTexts, statusPoll.unchangedBodyTexts, showAllClicks). The records stay in the bench run directory on host3; they
// enter neither the repository nor a page.
//
// Each record site calls one builder from this module in one line. The builders read records the tab already holds and
// add no request, wait, timer or CDP call.

// The bytes each URL got in [from, to], keyed by origin and pathname, over `pages` (the visible tab and the hidden
// ones). A request counts when it finished in the window, the rule Tab.bytesOf uses. The query is left out of the key,
// so requests to one path with different queries share a key.
export function bytesByUrl(pages, from, to) {
  const bytes = {};
  for (const page of pages) {
    for (const request of page.requests.values()) {
      if (request.finishAt === null || request.finishAt < from || request.finishAt > to) {
        continue;
      }
      const { origin, pathname } = new URL(request.url);
      const key = `${origin}${pathname}`;
      bytes[key] = (bytes[key] ?? 0) + request.bytes;
    }
  }
  return bytes;
}

// The text record of each frame in a stream rep: its type, its bytes and its text, as the socket delivered them.
export function frameTextRecords(frames) {
  return frames.map(({ type, bytes, text }) => ({ type, bytes, text }));
}

// One Show all click, as the bench made it: the session whose sidebar row the click opened, and the time the bench read
// once the page's click had returned.
export function showAllClick(sessionId) {
  return { at: Date.now(), sessionId };
}
