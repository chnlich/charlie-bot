// The comment button beside selected words. A selection in one passage or more that has settled gets a button next to
// its end; a press opens the box of the first of these passages with those words, and for several passages with the
// words of the first and the last. While the button stands, the page shows no button at its edge.
if (!framed || _hasPanelReviewMarker(window.location.hash)) {
  (function() {
    const {
      GLOBAL_PREFIX, commentState, findBlock, isLayerNode, injectRoot, setIcon, openPopover, positionTrigger,
      deviceHovers, collapseText, clamp
    } = window.__cbcArtifactParts;
    // A selection has settled when it stays unchanged this long.
    var SETTLE_MS = 250;
    // A tap can clear the selection before its click arrives, so the button outlives its selection by this long.
    var CLEARED_MS = 300;
    // The distance from the words. A touch device draws its own handle under the selection and its menu over it.
    var MOUSE_GAP = 4;
    var HANDLE_GAP = 32;
    var MENU_GAP = 56;
    var EDGE = 8;
    // In a selection over several passages, a passage's words longer than twice this keep only this many characters of
    // each end: the thread shows about four and a half lines of a question, and what the reader typed must stay in sight.
    var END_CHARS = 20;
    var FORM_FIELDS = 'input,textarea,select,button,[contenteditable]:not([contenteditable="false"])';

    // {block, range, first, words} of the settled selection, or null. `range` is the last selected text.
    var held = null;
    var button = null;
    var timer = null;
    var mouseDown = false;

    // The selected part of each text node that holds selected characters, outside the comment layer.
    function selectedParts(range) {
      var root = range.commonAncestorContainer;
      var walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
      var parts = [];
      for (var node = root.nodeType === 3 ? root : walker.nextNode(); node; node = walker.nextNode()) {
        if (!range.intersectsNode(node) || isLayerNode(node.parentElement)) continue;
        var start = node === range.startContainer ? range.startOffset : 0;
        var end = node === range.endContainer ? range.endOffset : node.length;
        if (!node.data.slice(start, end).trim()) continue;
        var part = {node: node, start: start, end: end};
        // Text that the page does not show is not among the selected words.
        if (rangeOf(part).getClientRects().length) parts.push(part);
      }
      return parts;
    }

    function rangeOf(part) {
      var range = document.createRange();
      range.setStart(part.node, part.start);
      range.setEnd(part.node, part.end);
      return range;
    }

    // The closest element around a text node that starts a line or a cell of its own.
    function lineOf(node) {
      var el = node.parentElement;
      while (el.parentElement && /^(inline|contents)/.test(window.getComputedStyle(el).display)) el = el.parentElement;
      return el;
    }

    function lineBreakBetween(before, after) {
      if (lineOf(before) !== lineOf(after)) return true;
      var gap = document.createRange();
      gap.setStart(before, before.length);
      gap.setEnd(after, 0);
      return Boolean(gap.cloneContents().querySelector('br'));
    }

    // The selected words of one passage's parts, with a space where the page breaks between two of them.
    function wordsOf(parts) {
      return collapseText(parts.map(function(part, i) {
        var space = i && lineBreakBetween(parts[i - 1].node, part.node) ? ' ' : '';
        return space + part.node.data.slice(part.start, part.end);
      }).join(''));
    }

    function shortened(words) {
      var chars = Array.from(words);
      if (chars.length <= 2 * END_CHARS) return words;
      return chars.slice(0, END_CHARS).join('') + '…' + chars.slice(-END_CHARS).join('');
    }

    // The settled selection when it has words in a passage and touches no form field, else null.
    function readSelection() {
      var selection = window.getSelection();
      if (!selection || selection.rangeCount !== 1 || selection.isCollapsed) return null;
      if (document.activeElement && document.activeElement.matches(FORM_FIELDS)) return null;
      var parts = selectedParts(selection.getRangeAt(0));
      // The passages that hold selected words, in page order, each with its parts of them.
      var passages = new Map();
      var outside = false;
      for (var i = 0; i < parts.length; i++) {
        var parent = parts[i].node.parentElement;
        if (parent.closest(FORM_FIELDS)) return null;
        var own = findBlock(parent);
        if (!own) outside = true;
        else if (passages.has(own)) passages.get(own).push(parts[i]);
        else passages.set(own, [parts[i]]);
      }
      // Text of no passage stops the button only beside fewer than two passages.
      if (!passages.size || (outside && passages.size < 2)) return null;
      var block = passages.keys().next().value;
      var words;
      if (passages.size > 1) {
        var held = Array.from(passages.values(), function(own) { return shortened(wordsOf(own)); });
        // The box puts the outer quotation marks around these.
        words = held[0] + (held.length > 2 ? '” … “' : '” “') + held[held.length - 1];
      } else {
        words = collapseText(selection.toString());
        if (words === collapseText(block.textContent)) words = '';
      }
      return {block: block, first: rangeOf(parts[0]), range: rangeOf(parts[parts.length - 1]), words: words};
    }

    function ensureButton() {
      if (button) return button;
      button = document.createElement('button');
      button.type = 'button';
      button.className = GLOBAL_PREFIX + '-selection-trigger';
      setIcon(button, 'comment', 16);
      button.title = 'Comment on the selected words';
      button.setAttribute('aria-label', 'Comment on the selected words');
      // A mouse press would otherwise clear the selection.
      button.addEventListener('mousedown', function(event) { event.preventDefault(); });
      button.addEventListener('click', function() {
        if (held) openPopover(held.block, held.words);
      });
      injectRoot(button);
      return button;
    }

    // Below the last selected line at its end; above the first line when the page has no room below; hidden when the
    // end is scrolled out of view.
    function place() {
      if (!held) return;
      var rects = held.range.getClientRects();
      var firstRects = held.first.getClientRects();
      var body = document.body;
      var page = body.getBoundingClientRect();
      var viewTop = Math.max(page.top, 0);
      var viewBottom = Math.min(page.top + body.clientTop + body.clientHeight, window.innerHeight);
      var end = rects[rects.length - 1];
      if (!end || !firstRects.length || end.bottom <= viewTop || end.top >= viewBottom ||
          end.right <= 0 || end.right >= window.innerWidth) {
        hide();
        return;
      }
      var btn = ensureButton();
      btn.style.display = 'flex';
      var size = btn.offsetWidth;
      var hovers = deviceHovers();
      var top = end.bottom + (hovers ? MOUSE_GAP : HANDLE_GAP);
      if (top + size > viewBottom) top = firstRects[0].top - (hovers ? MOUSE_GAP : MENU_GAP) - size;
      if (top < viewTop || top + size > viewBottom) {
        hide();
        return;
      }
      var right = Math.min(page.left + body.clientLeft + body.clientWidth, window.innerWidth);
      btn.style.left = clamp(hovers ? end.right : end.right - size / 2, EDGE, right - size - EDGE) + 'px';
      btn.style.top = top + 'px';
      if (commentState.trigger) commentState.trigger.style.display = 'none';
    }

    function hide() {
      if (button) button.style.display = 'none';
    }

    function shown() {
      return Boolean(button) && button.style.display !== 'none';
    }

    function drop() {
      window.clearTimeout(timer);
      held = null;
      hide();
    }

    function settle() {
      var stood = shown();
      held = readSelection();
      if (held) place();
      else hide();
      // The button at the page's edge comes back for the passage under the pointer.
      if (stood && !shown() && commentState.hovered && !commentState.popover) positionTrigger(commentState.hovered);
    }

    function schedule(delay) {
      window.clearTimeout(timer);
      timer = window.setTimeout(settle, delay);
    }

    function selectionChanged() {
      var selection = window.getSelection();
      if (!selection || selection.isCollapsed) {
        if (held) schedule(CLEARED_MS);
        else window.clearTimeout(timer);
        return;
      }
      // The selection is still being made or adjusted.
      held = null;
      hide();
      window.clearTimeout(timer);
      if (!mouseDown) schedule(SETTLE_MS);
    }

    function released(event) {
      if (event.pointerType !== 'mouse') return;
      mouseDown = false;
      var selection = window.getSelection();
      if (!held && selection && !selection.isCollapsed) schedule(SETTLE_MS);
    }

    function installSelectionButton() {
      document.addEventListener('selectionchange', selectionChanged);
      document.addEventListener('pointerdown', function(event) {
        if (event.pointerType === 'mouse' && event.button === 0) mouseDown = true;
      }, true);
      document.addEventListener('pointerup', released, true);
      document.addEventListener('pointercancel', released, true);
      // Each returns at once without a selection.
      window.addEventListener('scroll', place, true);
      window.addEventListener('resize', place);
      document.addEventListener('toggle', place, true);
    }

    Object.assign(window.__cbcArtifactParts, {
      installSelectionButton: installSelectionButton, dropSelectionButton: drop, selectionButtonShown: shown
    });
  })();
}
