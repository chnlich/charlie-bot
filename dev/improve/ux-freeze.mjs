// The page-motion freeze that the kit's capture path applies before each capture. ux-shot.mjs calls freezePage(send)
// after the view's load and its app check. The freeze names no element of the app: it emulates reduced motion, adds one
// stylesheet to the loaded page and finishes the page's running animations and transitions, so the app's code and CSS
// stay as they are. ux-shot.mjs's header states the rule that this serves.
//
// This module imports nothing, so a caller's own variables and paths stay with the caller, as in ux-input-profile.mjs.

// Each CSS animation runs once with no delay and holds its final keyframe; each transition has no duration, so it takes
// its end value at once; the caret takes no color. A native audio control's parts change with the media's load state,
// and its overflow button is not reachable from page CSS, so the control's enclosure is hidden: visibility keeps its
// box and hides every part of it, so the control renders one state.
const FREEZE_CSS = `*, *::before, *::after {
  animation-duration: 0s !important;
  animation-delay: 0s !important;
  animation-iteration-count: 1 !important;
  animation-fill-mode: both !important;
  transition-duration: 0s !important;
  transition-delay: 0s !important;
  caret-color: transparent !important;
}
audio::-webkit-media-controls-enclosure {
  visibility: hidden !important;
}`;

// Runs in the page: adds the stylesheet, then finishes each animation and transition. The stylesheet makes every CSS
// animation finite, so finish() takes each one to its end. Resolves to the number of animations it finished.
const FREEZE_EXPRESSION = `(() => {
  const sheet = document.createElement('style');
  sheet.textContent = ${JSON.stringify(FREEZE_CSS)};
  document.documentElement.appendChild(sheet);
  const animations = document.getAnimations();
  for (const animation of animations) animation.finish();
  return animations.length;
})()`;

// Evaluates EXPRESSION on the page of `send` and returns its value. A page that throws fails the freeze with its text.
async function evaluateOnPage(send, expression) {
  const reply = await send('Runtime.evaluate', { expression, returnByValue: true });
  if (reply.exceptionDetails) {
    const thrown = reply.exceptionDetails.exception?.description ?? reply.exceptionDetails.text;
    throw new Error(`the page threw during the freeze: ${thrown}`);
  }
  return reply.result.value;
}

// Emulates reduced motion on the page of `send`, then freezes the page as FREEZE_CSS describes. Resolves to the number
// of animations and transitions that the freeze finished.
export async function freezePage(send) {
  await send('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-reduced-motion', value: 'reduce' }] });
  return evaluateOnPage(send, FREEZE_EXPRESSION);
}
