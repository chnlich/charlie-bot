// The code-block transient of a page load, read only when the driver runs with --code-block-transient. For each code
// block (a <code> element inside a <pre>) that the page inserts after the observer starts, the record holds the time of
// its insertion and the first time it has a token child node: an element child that the highlighter wrote into it.
//
// The product's highlighter (the deferred flush in web/static/js/markdown-render.js) replaces the children of the block
// with the highlighted markup, and it leaves the block's class alone, so the metric reads the children and no class.
// The parse first writes the block as escaped plain text, so its first child is a text node. Only an element child
// counts as a token, so a highlight result with no element leaves its block without a token child node.
//
// The observer is added with Page.addScriptToEvaluateOnNewDocument, so it runs before the page's scripts and sees each
// insertion they make.
//
// Times are performance.now() values on the page's clock, not the NetLog clock, so only the deltas are comparable with
// the driver's other timings. Each time is read when the MutationObserver callback runs, not when the mutation happens.
// The insertion time is the callback that first sees the block, and the token time is the callback in which the block
// first has a token child node. A block that already has one at its first callback has a token time equal to its
// insertion time. A delta can therefore exceed the true gap by up to the time between two callbacks.
//
// The observer stops as soon as at least one block is recorded and every recorded block has a token child node. Failing
// that, it stops 15 seconds after the last block was recorded, or 15 seconds after it started when no block was
// recorded. Each block recorded restarts the 15 seconds, so a page that keeps inserting blocks can hold the observer
// past 15 seconds after it started. Either way it disconnects and resolves globalThis.__codeBlockTransient with
// { timed_out, blocks, error }. A block without a token child node when the observer stops has token_ms and delta_ms of
// null, and the missing block is not a number. The page sends nothing over the network, and no text of the page is
// recorded.
//
// After the navigation has settled, the driver reads three more values from the page's own performance entries, on the
// same performance.now() clock as the block times: `first_paint_ms`, the startTime of the first-paint entry;
// `dcl_ms`, the navigation entry's domContentLoadedEventEnd; and `first_paint_to_highlight_ms`, the largest token_ms of
// the blocks minus first_paint_ms, where a negative value is kept. A missing value is null, never 0: first_paint_ms
// when the page has no first-paint entry, dcl_ms when domContentLoadedEventEnd is 0, and first_paint_to_highlight_ms
// when no block was seen, when a block has no token_ms, or when first_paint_ms is null. The driver evaluates these
// entries after the observer's promise has resolved, so no script is added for them.

export const CODE_BLOCK_TIMEOUT_MS = 15000;

// The observer, serialised into the page as its first script. It names nothing outside its body except the page's own
// globals, so it runs the same in a page and in the vm the tests use. Its callback catches every error and records it,
// so no error reaches the page; the reader turns a recorded error into a thrown error in the driver.
function observeCodeBlocks(timeoutMs) {
  const entries = new Map();
  let observer = null;
  let timer = null;
  let error = null;
  let resolveDone = null;
  const done = new Promise((resolve) => {
    resolveDone = resolve;
  });

  function codeBlocksIn(node) {
    if (node.nodeType !== 1) return [];
    const found = Array.from(node.querySelectorAll('pre > code'));
    const isBlock = node.tagName === 'CODE' && node.parentElement !== null && node.parentElement.tagName === 'PRE';
    return isBlock ? [node, ...found] : found;
  }

  // Replaces the stop timer, so the observer stops timeoutMs after this call unless the timer is replaced again.
  function armTimer() {
    clearTimeout(timer);
    timer = setTimeout(() => finish(true), timeoutMs);
  }

  function record(mutations, now) {
    let inserted = false;
    for (const mutation of mutations) {
      if (mutation.type !== 'childList') continue;
      for (const node of mutation.addedNodes) {
        for (const code of codeBlocksIn(node)) {
          if (entries.has(code)) continue;
          entries.set(code, { inserted_ms: now, token_ms: null });
          inserted = true;
        }
      }
    }
    if (inserted) armTimer();
    for (const [code, entry] of entries) {
      if (entry.token_ms === null && code.firstElementChild !== null) entry.token_ms = now;
    }
  }

  function finish(timedOut) {
    observer.disconnect();
    clearTimeout(timer);
    const blocks = Array.from(entries.values(), (entry) => ({
      inserted_ms: entry.inserted_ms,
      token_ms: entry.token_ms,
      delta_ms: entry.token_ms === null ? null : entry.token_ms - entry.inserted_ms,
    }));
    resolveDone({ timed_out: timedOut, blocks, error });
  }

  function onMutations(mutations) {
    try {
      const now = performance.now();
      record(mutations, now);
      const allTokened = Array.from(entries.values()).every((entry) => entry.token_ms !== null);
      if (entries.size > 0 && allTokened) finish(false);
    } catch (caught) {
      error = String(caught);
      finish(false);
    }
  }

  observer = new MutationObserver(onMutations);
  observer.observe(document, { childList: true, subtree: true });
  armTimer();
  globalThis.__codeBlockTransient = done;
}

// The source the driver adds with Page.addScriptToEvaluateOnNewDocument when the switch is on.
export const CODE_BLOCK_TRANSIENT_SOURCE = `(${observeCodeBlocks})(${CODE_BLOCK_TIMEOUT_MS});`;

// The page's first paint and DOMContentLoaded times, read from its performance entries after the navigation has
// settled. A page always has its navigation entry, so a missing one fails the read.
function readPageTimings() {
  const paint = performance.getEntriesByType('paint').find((entry) => entry.name === 'first-paint');
  const navigation = performance.getEntriesByType('navigation')[0];
  return {
    first_paint_ms: paint === undefined ? null : paint.startTime,
    dcl_ms: navigation.domContentLoadedEventEnd === 0 ? null : navigation.domContentLoadedEventEnd,
  };
}

// The expression the driver evaluates in the page for those times. It adds no script before the page's scripts.
export const PAGE_TIMINGS_SOURCE = `(${readPageTimings})();`;

// The time from first paint to the last highlighted block, on the performance.now() clock: the largest token_ms of the
// blocks minus first_paint_ms, where a negative value is kept. It is null when no block was seen, when a block has no
// token_ms, or when there is no first paint.
function firstPaintToHighlightOf(blocks, firstPaintMs) {
  if (blocks.length === 0 || firstPaintMs === null) return null;
  if (blocks.some((block) => block.token_ms === null)) return null;
  return Math.max(...blocks.map((block) => block.token_ms)) - firstPaintMs;
}

// Reads the record of the navigation that has just settled. The observer's promise resolves at most 15 seconds after
// the last block was recorded, or after the observer started when no block was recorded, and the read waits for it;
// the page's timings are read after it resolves.
// `block_count` is the number of blocks the observer saw. A recorded error stops the driver, as a failed page script
// does.
export async function readCodeBlockTransient(page) {
  const { timed_out: timedOut, blocks, error } = await page.evaluate('globalThis.__codeBlockTransient');
  if (error !== null) throw new Error(`the code-block observer failed in the page: ${error}`);
  const { first_paint_ms: firstPaintMs, dcl_ms: dclMs } = await page.evaluate(PAGE_TIMINGS_SOURCE);
  return {
    timed_out: timedOut,
    block_count: blocks.length,
    blocks,
    first_paint_ms: firstPaintMs,
    dcl_ms: dclMs,
    first_paint_to_highlight_ms: firstPaintToHighlightOf(blocks, firstPaintMs),
  };
}

// The sample with the navigation's record added as `code_block_transient`. A trace carries the record only when the
// switch is on, so with the switch off the sample is returned unchanged.
export function withCodeBlockTransient(sample, trace) {
  if (trace.code_block_transient === undefined) return sample;
  return { ...sample, code_block_transient: trace.code_block_transient };
}

// Throws when a chat load under --code-block-transient shows no code block. The chat session is the run's code-block
// page, so a load with block_count 0 is an error that stops the run, not a sample with a null or zero block count.
export function assertChatBlocksShown(trace, where) {
  if (trace.code_block_transient.block_count === 0) {
    throw new Error(`the code-block chat load of ${where} shows no code block (block_count 0), so the run is refused`);
  }
}
