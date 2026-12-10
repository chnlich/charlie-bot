// ---------------------------------------------------------------------------
// Hit testing for the browser suites. A control must receive pointer input where a user presses it.
//
// hitTestControls checks every visible control under the roots: the topmost element at its centre
// (document.elementFromPoint) must be the control itself or one of its descendants. A box that lies over a control
// (a transparent panel, a column, a bar) fails the check, and the failure names that box as the covering element.
//
// A control is an interactive element, or a painted surface: a box with a background or a border, such as a tray or a
// card. An interactive element is a native or ARIA control (INTERACTIVE_SELECTOR), or an element with its own click,
// mousedown or pointerdown listener, so a card that scrolls its page on click is checked too. Listeners are read with
// the DevTools Command Line API's getEventListeners, which Runtime.evaluate exposes only with includeCommandLineAPI
// set. A transparent box with no border is not a control: it is layout, and it must pass input through.
//
// Skipped, because a user reaches them by scrolling: an element that CSS hides, an element whose centre lies outside
// the viewport, and an element whose centre a clipping ancestor (overflow other than visible) cuts off.
//
// The expanded bottom sheet. While the comment UI's bottom sheet is expanded (EXPANDED_SHEET), it covers the page under
// it by design. A page element that the sheet covers is reported in `underSheet`, with the sheet named, and does not
// fail. Page content is an element outside every comment layer: the layers are the roots the comment UI attaches to
// the body (COMMENT_LAYER: the dock, the gutter, the trigger; the composer sits in the dock). The option pick row
// carries the comment UI's marker but sits inside the page, so its buttons are page content. The rule is keyed on the
// covering element: a control of a comment layer (its cards, tray, dock buttons, gutter, trigger, composer) fails when
// any element covers it, the sheet included.
//
// The result lists every element it checked and every page element the sheet covers, so a suite can assert that the
// controls it expects were in the set.
//
// pointerClick presses an element with real pointer input (Input.dispatchMouseEvent, or a touch tap for a touch
// window). Before it presses, it runs the same test at the element's centre, and a cover fails the press with the
// covering element named, as Playwright's actionability check does. pointerClickEl presses the element that a JS
// expression names, for a control that no selector singles out. A page view may carry frameOrigin, the top-left corner
// of the iframe that holds its document; a press then lands at that corner plus the element's place in the frame.
// ---------------------------------------------------------------------------

// The native and ARIA controls, and anything made focusable.
const INTERACTIVE_SELECTOR = 'a[href],button,input,select,textarea,summary,label,[contenteditable="true"],' +
  '[role="button"],[role="link"],[tabindex]:not([tabindex="-1"])';
// The listeners that make an element a control of its own, beside the native ones.
const POINTER_LISTENER_TYPES = ['click', 'mousedown', 'pointerdown'];
// The comment UI's layers: each root it attaches to the body. Everything inside one is the comment UI's own chrome.
const COMMENT_LAYER = 'body > .__cbc-ui';
// The comment UI's bottom sheet while its list is open. The sheet is the tray in the bottom dock.
const EXPANDED_SHEET = '.__cbc-dock-bottom .__cbc-tray[data-cbc-mode="expanded"]';

// Names an element by its tag and classes, as a failure reports it: div.__cbc-dock.__cbc-ui.
function describeEl(el) {
  if (!el) return 'nothing';
  return el.tagName.toLowerCase() + Array.from(el.classList).map((name) => '.' + name).join('');
}

// Runs in the page. `describe` is describeEl. Returns the names of the controls it checked, and each covered one with
// its centre and the element on top of that centre.
function hitTestInPage(args, describe) {
  const hasPointerListener = (el) => {
    const listeners = getEventListeners(el);
    return args.listenerTypes.some((type) => (listeners[type] || []).length > 0);
  };
  // The boxes that can clip an element are those in its containing-block chain. A fixed box is laid out against the
  // viewport, so the chain stops at it: the page's body, which holds every fixed layer, clips none of them.
  const clippedAt = (el, x, y) => {
    if (getComputedStyle(el).position === 'fixed') return false;
    for (let box = el.parentElement; box; box = box.parentElement) {
      const style = getComputedStyle(box);
      if (style.overflowX !== 'visible' || style.overflowY !== 'visible') {
        const rect = box.getBoundingClientRect();
        if (x < rect.left || x >= rect.right || y < rect.top || y >= rect.bottom) return true;
      }
      if (style.position === 'fixed') break;
    }
    return false;
  };
  const isPainted = (el) => {
    const style = getComputedStyle(el);
    if (style.backgroundColor !== 'rgba(0, 0, 0, 0)') return true;
    return ['Top', 'Right', 'Bottom', 'Left'].some((side) =>
      parseFloat(style['border' + side + 'Width']) > 0 && style['border' + side + 'Style'] !== 'none');
  };
  const labelOf = (el) => {
    const text = el.textContent.trim();
    return text !== '' && text.length <= 24 ? ' "' + text + '"' : '';
  };
  const seen = new Set();
  const checked = [];
  const covered = [];
  const underSheet = [];
  for (const root of document.querySelectorAll(args.roots)) {
    for (const el of [root, ...root.querySelectorAll('*')]) {
      if (seen.has(el)) continue;
      seen.add(el);
      if (!el.matches(args.interactive) && !hasPointerListener(el) && !isPainted(el)) continue;
      if (getComputedStyle(el).visibility !== 'visible' || el.getClientRects().length === 0) continue;
      const rect = el.getBoundingClientRect();
      if (rect.width === 0 || rect.height === 0) continue;
      const x = rect.left + rect.width / 2;
      const y = rect.top + rect.height / 2;
      if (x < 0 || y < 0 || x >= innerWidth || y >= innerHeight) continue;
      if (clippedAt(el, x, y)) continue;
      const name = describe(el) + labelOf(el);
      const top = document.elementFromPoint(x, y);
      const at = [Math.round(x), Math.round(y)];
      if (top && el.contains(top)) checked.push(name);
      else if (!el.closest(args.commentLayer) && top && top.closest(args.expandedSheet)) {
        underSheet.push({name, at, by: describe(top)});
      } else covered.push({name, at, by: describe(top)});
    }
  }
  return {checked, covered, underSheet};
}

// Runs the hit test over the roots (a CSS selector for each root element; every element under them is a candidate).
async function hitTestControls(page, {roots, interactive = INTERACTIVE_SELECTOR}) {
  const args = {
    roots,
    interactive,
    listenerTypes: POINTER_LISTENER_TYPES,
    commentLayer: COMMENT_LAYER,
    expandedSheet: EXPANDED_SHEET,
  };
  const response = await page.send('Runtime.evaluate', {
    expression: `(${hitTestInPage})(${JSON.stringify(args)}, (${describeEl}))`,
    includeCommandLineAPI: true,
    returnByValue: true,
  });
  if (response.exceptionDetails) {
    const reason = response.exceptionDetails.exception?.description ?? response.exceptionDetails.text;
    throw new Error(`hit-test script failed: ${reason}`);
  }
  return response.result.value;
}

// Asserts that every checked control receives pointer input at its centre. It fails when a control is covered, naming
// each covered control and its covering element, and when it checks no control at all: a check with nothing in its set
// would pass without testing anything. `label` names the state in the message. It returns the names it checked and the
// page elements the expanded sheet covers (underSheet, each with the sheet's element named as `by`).
async function assertControlsReceivePointer(page, label, options) {
  const {checked, covered, underSheet} = await hitTestControls(page, options);
  if (checked.length === 0) throw new Error(`hit test checked no control in ${label}`);
  if (covered.length > 0) {
    const lines = covered.map((c) => `${c.name} at (${c.at[0]}, ${c.at[1]}) is covered by ${c.by}`);
    throw new Error(`hit test failed in ${label}: ${lines.join('; ')}`);
  }
  return {checked, underSheet};
}

// Runs in the page. Scrolls the first element that `selector` names into view when it is not fully visible, then
// returns its centre, or the element that covers that centre.
function locateInPage(selector, describe) {
  const el = document.querySelector(selector);
  if (!el) return {error: 'no element matches ' + selector};
  let rect = el.getBoundingClientRect();
  if (rect.width === 0 || rect.height === 0) return {error: selector + ' has no box to press'};
  const fullyVisible = rect.top >= 0 && rect.left >= 0 && rect.bottom <= innerHeight && rect.right <= innerWidth;
  if (!fullyVisible) {
    el.scrollIntoView({block: 'center', inline: 'center'});
    rect = el.getBoundingClientRect();
  }
  const x = rect.left + rect.width / 2;
  const y = rect.top + rect.height / 2;
  const top = document.elementFromPoint(x, y);
  if (!top || !el.contains(top)) return {covered: describe(top), x, y};
  return {x, y};
}

// The comment UI rebuilds its tray and its trigger on animation frames, and a hover can show the trigger, so the page
// settles before each measurement. A press measures the element once before the hover and once after it, and the
// second measurement is the one it presses.
const SETTLE_MS = 60;
const settle = () => new Promise((resolve) => setTimeout(resolve, SETTLE_MS));

// Measures the first element that `selector` names, scrolling it into view when needed. It returns the centre in the
// top page's coordinates. The measurement is refused, and the covering element named, when the element at that centre
// is not the element or its descendant.
async function measureCentre(page, selector) {
  const spot = await page.evaluate(`(${locateInPage})(${JSON.stringify(selector)}, (${describeEl}))`);
  if (spot.error) throw new Error(`pointerClick ${selector}: ${spot.error}`);
  if (spot.covered) {
    throw new Error(`pointerClick ${selector}: the element at its centre (${Math.round(spot.x)}, ` +
      `${Math.round(spot.y)}) is covered by ${spot.covered}`);
  }
  const origin = page.frameOrigin ? await page.frameOrigin() : {x: 0, y: 0};
  return {x: origin.x + spot.x, y: origin.y + spot.y};
}

// Presses the first element that `selector` names, with real pointer input at its centre. A mouse press first moves
// the pointer onto the element, as a user's does, and the press lands where the element is after that move.
async function pointerClick(page, selector, {touch = false} = {}) {
  await settle();
  let {x, y} = await measureCentre(page, selector);
  if (touch) {
    await page.send('Input.dispatchTouchEvent', {type: 'touchStart', touchPoints: [{x, y}]});
    await page.send('Input.dispatchTouchEvent', {type: 'touchEnd', touchPoints: []});
    return;
  }
  await page.send('Input.dispatchMouseEvent', {type: 'mouseMoved', x, y});
  await settle();
  ({x, y} = await measureCentre(page, selector));
  await page.send('Input.dispatchMouseEvent', {type: 'mousePressed', x, y, button: 'left', buttons: 1, clickCount: 1});
  await page.send('Input.dispatchMouseEvent', {type: 'mouseReleased', x, y, button: 'left', buttons: 0, clickCount: 1});
}

// Presses the element that `expression` evaluates to, with pointerClick. The expression is one JavaScript expression
// that yields the element. The element takes a test attribute and the attribute leaves the element it held before, so
// the selector names one element at a time.
async function pointerClickEl(page, expression, options) {
  const marked = await page.evaluate(`(() => {
    const el = (${expression});
    if (!el) return false;
    document.querySelectorAll('[data-test-press]').forEach((node) => node.removeAttribute('data-test-press'));
    el.setAttribute('data-test-press', '');
    return true;
  })()`);
  if (!marked) throw new Error(`pointerClickEl: ${expression} names no element`);
  await pointerClick(page, '[data-test-press]', options);
}

module.exports = {
  INTERACTIVE_SELECTOR,
  COMMENT_LAYER,
  EXPANDED_SHEET,
  describeEl,
  hitTestControls,
  assertControlsReceivePointer,
  pointerClick,
  pointerClickEl,
};
