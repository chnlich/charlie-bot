// The one-screen scroll that a capture can take before its picture, so a run also shows what lies below the first
// screen. It only scrolls: it clicks nothing and sends no input to the page's controls.
//
// The scrolled pane is the document, or else the body or an element in it with its own vertical scroll that covers at
// least half the window each way. An HTML artifact page scrolls its body: the server's comment layer hides the root's
// overflow. A pane scrolls when at least MIN_SCROLL_PX of it lies below what it shows; a session page's message list
// opens at its end, so it has none. The document itself is not scrolled when its root or body hides vertical overflow,
// since a user cannot scroll it either.
//
// This module imports nothing, as ux-freeze.mjs does.

const MIN_SCROLL_PX = 40;

// Runs in the page: scrolls the first pane that can scroll down by its own height, or to its end when less is left.
// Returns whether a pane moved.
const SCROLL_EXPRESSION = `(() => {
  const root = document.scrollingElement;
  const hidden = (el) => el && ['hidden', 'clip'].includes(getComputedStyle(el).overflowY);
  const panes = [...document.querySelectorAll('body, body *')].filter((el) =>
    ['auto', 'scroll'].includes(getComputedStyle(el).overflowY)
    && el.clientWidth >= innerWidth / 2 && el.clientHeight >= innerHeight / 2
    && el.checkVisibility({ visibilityProperty: true, opacityProperty: true }));
  if (!hidden(document.documentElement) && !hidden(document.body)) panes.unshift(root);
  const pane = panes.find((el) => el.scrollHeight - el.clientHeight - el.scrollTop >= ${MIN_SCROLL_PX});
  if (!pane) return false;
  const before = pane.scrollTop;
  pane.scrollBy({ top: pane.clientHeight, behavior: 'instant' });
  return pane.scrollTop > before;
})()`;

// Scrolls the page of `send` down one screen. Resolves to false when no pane of the page can scroll.
export async function scrollOneScreen(send) {
  const reply = await send('Runtime.evaluate', { expression: SCROLL_EXPRESSION, returnByValue: true });
  if (reply.exceptionDetails) {
    const thrown = reply.exceptionDetails.exception?.description ?? reply.exceptionDetails.text;
    throw new Error(`the page threw during the scroll: ${thrown}`);
  }
  return reply.result.value;
}
