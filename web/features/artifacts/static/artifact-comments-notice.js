// What says that an Ask now answer arrived unnoticed: a button for one whose passage is out of sight with its box
// closed, and a "✓ " before a hidden tab's title for any answer that arrives there. A click on the button goes to the
// passage and opens its box. Every listener and observer here exists only while the title is marked or the button waits.
//
// Beside the side rail the button is the rail's control above the shortcut buttons. In narrower windows it floats above
// the bottom strip, over the page's text, and goes higher when a control of the page is there.
if (!framed || _hasPanelReviewMarker(window.location.hash)) {
  (function() {
    const {commentState, GLOBAL_PREFIX, UI_CLASS, TRIGGER_STRIP, railIsSide, deviceHovers, setIcon,
      injectRoot} = window.__cbcArtifactParts;
    var TITLE_MARK = '✓ ';
    var CLASS = GLOBAL_PREFIX + '-notice';
    var CONTROLS = 'a[href],button,input,select,textarea,summary,label';
    var GAP = 8;
    // The answers not seen yet, in the order they arrived: {block, failed}.
    var waiting = [];
    var button = null;
    var icon = null;
    var label = null;
    // The live region that a screen reader hears. It stands in the page before its first text, or the text is missed.
    var spoken = null;
    var seen = null;
    var resized = null;
    var titleMarked = false;
    // An answer arrived while the tab was hidden, and the tab has not been visible since.
    var arrivedHidden = false;

    function expectAnswer() {
      if (spoken) return;
      var style = document.createElement('style');
      var own = '.' + UI_CLASS + '.' + CLASS;
      style.textContent =
        own + '{position:fixed;z-index:2147483646;display:flex;align-items:center;gap:6px;border:0;' +
          'border-radius:999px;padding:7px 14px;background:#1f6feb;color:#fff;cursor:pointer;pointer-events:auto;' +
          'box-shadow:0 4px 12px rgba(0,0,0,.35);font:600 13px/18px -apple-system,BlinkMacSystemFont,"Segoe UI",' +
          'Roboto,Helvetica,Arial,sans-serif;white-space:nowrap}' +
        own + '[data-failed]{background:#cf222e}' +
        '.' + GLOBAL_PREFIX + '-stack>' + own + '{position:static;width:auto;align-self:flex-end}' +
        '@media (hover:none){' + own + '{min-height:40px}}' +
        '.' + UI_CLASS + '.' + CLASS + '-spoken{position:fixed;width:1px;height:1px;overflow:hidden;' +
          'clip-path:inset(50%);white-space:nowrap}';
      document.head.appendChild(style);
      spoken = document.createElement('div');
      spoken.className = CLASS + '-spoken';
      spoken.setAttribute('role', 'status');
      injectRoot(spoken);
    }

    // Read from the layout, because a hidden tab runs no IntersectionObserver.
    function inSight(block) {
      var rect = block.getBoundingClientRect();
      var page = document.body.getBoundingClientRect();
      return rect.bottom > page.top && rect.top < page.bottom &&
        !window.__cbcArtifactParts.outOfSight(block);
    }

    function noticeAnswer(block, failed, boxOpen) {
      if (document.visibilityState === 'hidden') {
        arrivedHidden = true;
        markTitle();
      }
      if (boxOpen || inSight(block)) return;
      forgetNotice(block);
      if (!waiting.length) watch();
      waiting.push({block, failed});
      seen.observe(block);
      draw();
    }

    function forgetNotice(block) {
      var at = waiting.findIndex(function(entry) { return entry.block === block; });
      if (at === -1) return;
      waiting.splice(at, 1);
      seen.unobserve(block);
      draw();
      if (!waiting.length) unwatch();
    }

    function watch() {
      seen = new IntersectionObserver(function(entries) {
        entries.forEach(function(entry) {
          if (entry.isIntersecting) forgetNotice(entry.target);
        });
      });
      // The bottom strip's height moves the button's place.
      resized = new ResizeObserver(function() { window.requestAnimationFrame(draw); });
      resized.observe(commentState.dockStack);
      window.addEventListener('scroll', draw, true);
      window.addEventListener('resize', draw);
    }

    function unwatch() {
      seen.disconnect();
      resized.disconnect();
      window.removeEventListener('scroll', draw, true);
      window.removeEventListener('resize', draw);
    }

    function markTitle() {
      var hidden = document.visibilityState === 'hidden';
      if (!hidden) arrivedHidden = false;
      var wanted = hidden && (arrivedHidden || waiting.length > 0);
      if (wanted !== titleMarked) {
        titleMarked = wanted;
        if (wanted) document.title = TITLE_MARK + document.title;
        else if (document.title.startsWith(TITLE_MARK)) document.title = document.title.slice(TITLE_MARK.length);
      }
      // Adding a listener that is already there adds none.
      if (titleMarked || waiting.length) document.addEventListener('visibilitychange', markTitle);
      else document.removeEventListener('visibilitychange', markTitle);
    }

    function makeButton() {
      button = document.createElement('button');
      button.type = 'button';
      button.className = UI_CLASS + ' ' + CLASS;
      icon = document.createElement('span');
      icon.setAttribute('aria-hidden', 'true');
      label = document.createElement('span');
      button.append(icon, label);
      button.addEventListener('click', function(event) {
        event.stopPropagation();
        goTo(waiting[0].block);
      });
    }

    function goTo(block) {
      forgetNotice(block);
      for (var fold = block.closest('details'); fold; fold = fold.parentElement.closest('details')) fold.open = true;
      // The box takes its place from where the passage is, and then takes room from the page in a narrow window.
      block.scrollIntoView({block: 'center'});
      window.__cbcArtifactParts.openPopover(block);
      block.scrollIntoView({block: 'center'});
    }

    function draw() {
      if (!waiting.length) {
        if (button) button.remove();
        button = null;
        spoken.textContent = '';
        markTitle();
        return;
      }
      var appears = !button;
      if (appears) makeButton();
      var failed = waiting.every(function(entry) { return entry.failed; });
      var words = failed ? 'No answer' : waiting.length > 1 ? waiting.length + ' answers ready' : 'Answer ready';
      var above = waiting[0].block.getBoundingClientRect().top < document.body.getBoundingClientRect().top;
      setIcon(icon, above ? 'expand-up' : 'expand-down', 14);
      if (label.textContent !== words) label.textContent = words;
      button.toggleAttribute('data-failed', failed);
      if (appears) spoken.textContent = words;
      place();
      markTitle();
    }

    function place() {
      if (railIsSide()) {
        button.removeAttribute('style');
        var shortcuts = commentState.dockStack.querySelector(':scope > .' + GLOBAL_PREFIX + '-shortcuts');
        // The stack runs bottom to top, so the next node stands above.
        if (shortcuts.nextSibling !== button) shortcuts.after(button);
        return;
      }
      if (button.parentNode !== document.body) injectRoot(button);
      var body = document.body;
      var textRight = body.getBoundingClientRect().left + body.clientLeft + body.clientWidth;
      // A device that hovers keeps the comment trigger's strip at that edge.
      var right = window.innerWidth - textRight + (deviceHovers() ? TRIGGER_STRIP : GAP);
      var bottom = window.innerHeight - commentState.dockStack.getBoundingClientRect().top + GAP;
      button.style.right = right + 'px';
      button.style.bottom = bottom + 'px';
      clearControls(bottom);
    }

    // Raises the floating button until no control of the page is under it. With no such height it stays at `bottom`.
    function clearControls(bottom) {
      var own = button.getBoundingClientRect();
      var rects = Array.from(document.body.querySelectorAll(CONTROLS))
        .filter(function(node) { return node !== button && !commentState.dock.contains(node); })
        .map(function(node) { return node.getBoundingClientRect(); })
        .filter(function(rect) { return rect.width && rect.height && rect.left < own.right && rect.right > own.left; });
      var top = own.top;
      for (;;) {
        var under = rects.filter(function(rect) { return rect.top < top + own.height && rect.bottom > top; });
        if (!under.length) break;
        top = Math.min.apply(null, under.map(function(rect) { return rect.top; })) - own.height - GAP;
        if (top < 0) return;
      }
      button.style.bottom = (bottom + own.top - top) + 'px';
    }

    Object.assign(window.__cbcArtifactParts, {expectAnswer, noticeAnswer, forgetNotice, goToPassage: goTo});
  })();
}
