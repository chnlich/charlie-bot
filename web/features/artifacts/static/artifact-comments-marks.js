// Where an Ask now mark's chip stands beside the side rail. The mark itself is an empty box at the end of its passage,
// so it takes no room and the page's text stays put. Its chip stands on that line when it covers nothing there, and
// else in the blank space right of the passage, level with it. A chip right of its passage is fixed to the window, so
// it makes no scroll area, and a scroll places it again.
if (!framed || _hasPanelReviewMarker(window.location.hash)) {
  (function() {
    const {commentState, GLOBAL_PREFIX, UI_CLASS, TRIGGER_STRIP, railIsSide, deviceHovers} = window.__cbcArtifactParts;
    var GAP = 6;
    var REPLACED = 'img,picture,video,audio,canvas,svg,math,iframe,embed,object,input,select,textarea,button,' +
      'progress,meter';
    // The page's boxes, down the page's scroll, so a scroll of the page does not read them again.
    var pageBoxes = null;
    var scheduled = false;

    function boxOf(rect, shift) {
      return {left: rect.left, right: rect.right, top: rect.top + shift, bottom: rect.bottom + shift};
    }

    // The left and right edges between which `el` can draw, inside `clip`: a box that scrolls or clips sideways hides
    // what is past its own edges.
    function clipSides(el, style, clip) {
      if (el === document.body || style.overflowX === 'visible') return clip;
      var frame = el.getBoundingClientRect();
      return {left: Math.max(clip.left, frame.left), right: Math.min(clip.right, frame.right)};
    }

    // What the page draws that a chip must leave clear: lines of text, pictures, controls and painted inline boxes. The
    // painted background of a block, and a table's borders, are no obstacle.
    function readPageBoxes() {
      var boxes = [];
      var range = document.createRange();
      var shift = document.body.scrollTop;
      function add(rects, clip) {
        for (var i = 0; i < rects.length; i++) {
          var box = boxOf(rects[i], shift);
          box.left = Math.max(box.left, clip.left);
          box.right = Math.min(box.right, clip.right);
          if (box.right > box.left && rects[i].height) boxes.push(box);
        }
      }
      function visit(el, clip) {
        var style = window.getComputedStyle(el);
        if (el.matches(REPLACED) || (style.display === 'inline' && (style.backgroundColor !== 'rgba(0, 0, 0, 0)' ||
            parseFloat(style.borderTopWidth) > 0))) {
          if (el.checkVisibility({visibilityProperty: true})) add(el.getClientRects(), clip);
        }
        if (el.matches('svg,select,textarea')) return;
        var inner = clipSides(el, style, clip);
        for (var node = el.firstChild; node; node = node.nextSibling) {
          if (node.nodeType === 1) {
            if (!node.classList.contains(UI_CLASS)) visit(node, inner);
          } else if (node.nodeType === 3 && style.visibility === 'visible' && node.textContent.trim()) {
            range.selectNodeContents(node);
            add(range.getClientRects(), inner);
          }
        }
      }
      visit(document.body, {left: -Infinity, right: Infinity});
      return boxes;
    }

    // The rail's controls and cards, and the strip of the comment trigger.
    function layerBoxes() {
      var shift = document.body.scrollTop;
      var nodes = [];
      if (commentState.dockStack) {
        nodes = Array.from(commentState.dockStack.querySelectorAll(':scope > :not(.' + GLOBAL_PREFIX + '-shortcuts),' +
          ':scope > .' + GLOBAL_PREFIX + '-shortcuts button, .' + GLOBAL_PREFIX + '-shortcut-reason'));
      }
      if (commentState.gutter) nodes = nodes.concat(Array.from(commentState.gutter.children));
      var boxes = nodes.map(function(node) { return node.getBoundingClientRect(); })
        .filter(function(rect) { return rect.width && rect.height; })
        .map(function(rect) { return boxOf(rect, shift); });
      if (deviceHovers()) {
        var left = document.body.getBoundingClientRect().right - commentState.bodyStretch;
        boxes.push({left: left, right: left + TRIGGER_STRIP, top: -1e7, bottom: 1e7});
      }
      return boxes;
    }

    function hits(box, boxes) {
      return boxes.filter(function(other) {
        return box.left < other.right - 0.5 && box.right > other.left + 0.5 &&
          box.top < other.bottom - 0.5 && box.bottom > other.top + 0.5;
      });
    }

    // The place for a chip of `width` by `height` nearest the height `top`: as far left from `left` as it can stand,
    // and no further right than `limit`. A height other than `top` is beside the edge of something in the way.
    function freeSpot(left, top, width, height, limit, boxes, shift) {
      var tops = [top];
      boxes.forEach(function(other) {
        if (other.right <= left || other.left >= limit) return;
        [other.bottom + 4, other.top - height - 4].forEach(function(at) {
          if (at >= shift && at + height <= shift + window.innerHeight) tops.push(at);
        });
      });
      tops.sort(function(a, b) { return Math.abs(a - top) - Math.abs(b - top); });
      for (var i = 0; i < tops.length; i++) {
        var x = left;
        while (x + width <= limit) {
          var inWay = hits({left: x, right: x + width, top: tops[i], bottom: tops[i] + height}, boxes);
          if (!inWay.length) return {left: x, top: tops[i]};
          x = Math.max.apply(null, inWay.map(function(other) { return other.right; })) + GAP;
        }
      }
      return {left: left, top: top};
    }

    // The chip on the line where its mark stands, or null when it would cover something or leave its passage.
    function inLine(block, mark, width, height, boxes, shift) {
      var anchor = mark.getBoundingClientRect();
      var bounds = block.getBoundingClientRect();
      var y = anchor.top + shift;
      // The text that ends where the mark stands gives the line's middle.
      var line = boxes.filter(function(box) {
        return box.top < y && box.bottom >= y - 1 && box.right <= anchor.left + 1 && box.left >= bounds.left - 1;
      }).sort(function(a, b) { return b.right - a.right; })[0];
      var middle = line ? (line.top + line.bottom) / 2 : y - 5;
      var box = {left: anchor.left + GAP, right: anchor.left + GAP + width, top: middle - height / 2,
        bottom: middle + height / 2};
      var inside = box.right <= bounds.right && box.left >= bounds.left && box.bottom <= bounds.bottom + shift;
      return inside && !hits(box, boxes).length ? {left: GAP, top: box.top - y} : null;
    }

    // The right edge of what shows of `el`.
    function shownRight(el) {
      var clip = {left: -Infinity, right: el.getBoundingClientRect().right};
      for (var node = el.parentElement; node && node !== document.body; node = node.parentElement) {
        clip = clipSides(node, window.getComputedStyle(node), clip);
      }
      return clip.right;
    }

    // Whether a box that scrolls or clips its content holds the passage out of sight.
    function outOfSight(block) {
      var rect = block.getBoundingClientRect();
      var middle = (rect.top + rect.bottom) / 2;
      for (var node = block.parentElement; node && node !== document.body; node = node.parentElement) {
        if (window.getComputedStyle(node).overflowY === 'visible') continue;
        var frame = node.getBoundingClientRect();
        if (middle < frame.top || middle > frame.bottom) return true;
      }
      return !block.checkVisibility({visibilityProperty: true});
    }

    function place(scrolled) {
      var marks = Array.from(document.body.querySelectorAll('.' + GLOBAL_PREFIX + '-ask-mark'));
      marks.forEach(function(mark) { mark.firstChild.removeAttribute('style'); });
      if (!marks.length || !railIsSide()) return;
      if (!scrolled || !pageBoxes) pageBoxes = readPageBoxes();
      var shift = document.body.scrollTop;
      var taken = pageBoxes.concat(layerBoxes());
      var limit = document.documentElement.clientWidth - 4 -
        (commentState.bodyStretch ? document.body.offsetWidth - document.body.clientWidth : 0);
      var outside = [];
      // Chips that stay on their line go first, so a chip from another passage goes round them.
      marks.forEach(function(mark) {
        var chip = mark.firstChild;
        var size = chip.getBoundingClientRect();
        var at = inLine(mark.parentElement, mark, size.width, size.height, taken, shift);
        if (!at) {
          outside.push({mark: mark, width: size.width, height: size.height});
          return;
        }
        chip.style.left = at.left + 'px';
        chip.style.top = at.top + 'px';
        taken.push(boxOf(chip.getBoundingClientRect(), shift));
      });
      outside.forEach(function(own) {
        var block = own.mark.parentElement;
        var chip = own.mark.firstChild;
        if (outOfSight(block)) {
          chip.style.visibility = 'hidden';
          return;
        }
        var rect = block.getBoundingClientRect();
        var right = shownRight(block.closest('table') || block);
        var top = (rect.top + rect.bottom - own.height) / 2 + shift;
        // A passage that reaches past the window keeps its chip in sight.
        var spot = {left: Math.min(right + GAP, limit - own.width), top: top};
        if (rect.bottom > 0 && rect.top < window.innerHeight) {
          spot = freeSpot(spot.left, top, own.width, own.height, limit, taken, shift);
        }
        taken.push({left: spot.left, right: spot.left + own.width, top: spot.top, bottom: spot.top + own.height});
        chip.style.position = 'fixed';
        chip.style.left = spot.left + 'px';
        chip.style.top = (spot.top - shift) + 'px';
        // A transformed ancestor makes the chip fixed to itself, not to the window.
        var got = chip.getBoundingClientRect();
        chip.style.left = (2 * spot.left - got.left) + 'px';
        chip.style.top = (2 * (spot.top - shift) - got.top) + 'px';
      });
    }

    // Places the chips once the frame's other layout is done.
    function scheduleMarks() {
      if (scheduled) return;
      scheduled = true;
      window.requestAnimationFrame(function() {
        scheduled = false;
        place(false);
      });
    }

    // A scroll of the page keeps the boxes read before; a scroll of a box inside it moves them.
    window.addEventListener('scroll', function(event) {
      if (commentState.dock) place(event.target === document.body || event.target === document);
    }, true);

    window.__cbcArtifactParts.scheduleMarks = scheduleMarks;
  })();
}
