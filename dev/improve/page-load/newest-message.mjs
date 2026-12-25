import { median } from './statistics.mjs';

// Installed before the app. Mutation callbacks run before rendering, so Chrome can report the first text paint
// even when the driver is still waiting for the status poll. Keep the first timestamp for each row.
function observeNewestMessage() {
  const paints = new Map();
  const key = (row) => row?.dataset.messageId || row;
  const selector = '#messages [data-message-role]:not([data-message-role="separator"])';
  let newest;
  const update = (changes) => {
    const chat = document.getElementById('messages');
    if (!chat || (newest?.isConnected && !changes.some(({ target }) => chat.contains(target)))) return;
    const rows = chat.querySelectorAll(selector);
    newest = rows[rows.length - 1];
    if (!newest) return;
    const body = newest.querySelector('.user-msg-clamp, .prose-msg') ?? newest;
    const text = document.createTreeWalker(body, NodeFilter.SHOW_TEXT);
    while (text.nextNode()) {
      const node = text.currentNode;
      if (!node.data.trim() || node.parentElement.closest('button, .bubble-time-row, .bubble-time, [aria-busy]')) continue;
      if (!node.parentElement.hasAttribute('elementtiming')) {
        node.parentElement.setAttribute('elementtiming', 'newest-message');
      }
    }
  };
  const mutations = new MutationObserver(update);
  mutations.observe(document, { childList: true, characterData: true, subtree: true });
  const observer = new PerformanceObserver((list) => {
    for (const entry of list.getEntries()) {
      const row = entry.element?.closest(selector);
      if (entry.identifier !== 'newest-message' || !row || paints.has(key(row))) continue;
      if (entry.renderTime > 0 && entry.intersectionRect.width && entry.intersectionRect.height) {
        paints.set(key(row), performance.timeOrigin + entry.renderTime);
      }
    }
  });
  observer.observe({ type: 'element' });
  globalThis.__readNewestMessage = async () => {
    const deadline = performance.now() + 10000;
    while (!paints.has(key(newest))) {
      if (!newest && document.querySelector('#messages .for-you-empty')) return null;
      if (performance.now() >= deadline) {
        const rect = newest?.getBoundingClientRect();
        throw new Error('Newest message paint timed out ' + JSON.stringify({
          role: newest?.dataset.messageRole, top: rect?.top, bottom: rect?.bottom,
          targets: newest?.querySelectorAll('[elementtiming]').length, paints: paints.size,
        }));
      }
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
    return paints.get(key(newest));
  };
}

export const NEWEST_MESSAGE_SOURCE = '(' + observeNewestMessage.toString() + ')()';

// The Document event pairs the page's epoch clock with DevTools monotonic time. A cached navigation without
// a NetLog request uses the corrected Document start, just as the interval reader does.
export function paintInterval(trace, clock) {
  if (trace.paintEpochMs === null) return '无';
  const document = trace.requests.find((r) => r.type === 'Document' && r.loaderId === trace.loaderId);
  const event = trace.events.find((e) => e.method === 'Network.requestWillBeSent' && e.request_id === document.requestId);
  const start = clock.lost ? document.startMs + clock.offsetMs : clock.netlogRequest.begin;
  const elapsed = trace.paintEpochMs - event.wall_time * 1000 + event.timestamp * 1000 + clock.offsetMs - start;
  if (!Number.isFinite(elapsed) || elapsed <= 0) throw new Error('Invalid newest message paint time');
  return elapsed;
}

export function paintRows(runs) {
  const rows = {};
  for (const { kind, traces, loads } of runs) {
    for (const load of loads) (rows[kind] ??= []).push(traces[load].paintMs);
  }
  return Object.fromEntries(Object.entries(rows).map(([kind, samples]) => {
    const times = samples.filter(Number.isFinite);
    if (times.length && times.length !== samples.length) throw new Error('Inconsistent empty chat loads');
    return [kind, { samples, median: times.length ? median(times) : '无' }];
  }));
}
