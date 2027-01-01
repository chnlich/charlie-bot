// Where an Ask now mark stands. It takes no room in its passage, so the page's text stays put.
// Beside the side rail the mark is an empty box at the end of its passage. Its chip stands on that line when it covers
// nothing there, and else in the blank space right of the passage, level with it. A chip right of its passage is fixed to
// the window, so it makes no scroll area, and a scroll places it again.
// In narrower windows the mark is a round icon positioned inside its passage, so it scrolls with it. On a table cell it
// takes the top right corner, or the nearest blank spot. On another passage it stands right of the first line, or else
// just after the text of the last line. An icon with neither place takes its own room at the end of its passage
// (data-flow), so it never covers text.
if (!framed || _hasPanelReviewMarker(window.location.hash)) {
  (function() {
    const {commentState, GLOBAL_PREFIX, UI_CLASS, TRIGGER_STRIP, railIsSide, deviceHovers,
      blockOfMark} = window.__cbcArtifactParts;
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

    // Moves a positioned element to a place in the window, whatever box it is positioned against.
    function moveTo(node, left, top) {
      node.style.left = left + 'px';
      node.style.top = top + 'px';
      var got = node.getBoundingClientRect();
      node.style.left = (2 * left - got.left) + 'px';
      node.style.top = (2 * top - got.top) + 'px';
    }

    // The boxes that scroll or clip around the icon of `block`, the block included: each cuts off an icon positioned
    // inside the passage that reaches past it.
    function clippingFrames(block, shift) {
      var frames = [];
      for (var node = block; node && node !== document.body; node = node.parentElement) {
        if (window.getComputedStyle(node).overflowX === 'visible') continue;
        var frame = node.getBoundingClientRect();
        var x = frame.left + node.clientLeft;
        var y = frame.top + node.clientTop + shift;
        frames.push({left: x, right: x + node.clientWidth, top: y, bottom: y + node.clientHeight});
      }
      return frames;
    }

    // Where the icon of a passage at `rect` can stand: inside the page's own box, and at most half over the side of a
    // frame that shows the passage. A passage scrolled sideways out of a frame keeps its icon inside its own edges, so
    // the icon adds nothing to scroll to.
    function iconBounds(rect, size, frames) {
      var body = document.body;
      var page = body.getBoundingClientRect();
      var left = page.left + body.clientLeft;
      // A page in quirks mode gives the window's width as the body's clientWidth.
      var bounds = {left: left, right: Math.min(left + body.clientWidth, page.right - body.clientLeft), top: page.top,
        bottom: Infinity};
      if (rect.left >= bounds.right) bounds.right = rect.right;
      frames.forEach(function(frame) {
        var across = rect.left < frame.right && rect.right > frame.left;
        bounds.left = Math.max(bounds.left, across ? frame.left - size / 2 : rect.left);
        bounds.right = Math.min(bounds.right, across ? frame.right + size / 2 : rect.right);
      });
      return bounds;
    }

    // The place for an icon of `size` nearest `at` that crosses nothing in `boxes`, inside `bounds` and level with
    // `rect`, or null. A sideways step costs half as much as a vertical one.
    function blankSpot(at, size, rect, bounds, boxes) {
      var near = boxes.filter(function(box) {
        return box.bottom > rect.top - 3 * size && box.top < rect.bottom + 3 * size &&
          box.right > bounds.left && box.left < bounds.right;
      });
      var lefts = [at.left];
      var tops = [at.top];
      near.forEach(function(box) {
        lefts.push(box.right + 1, box.left - size - 1);
        tops.push(box.bottom + 1, box.top - size - 1);
      });
      var best = null;
      var cost = Infinity;
      tops.forEach(function(top) {
        top = within(top, bounds.top, bounds.bottom - size);
        if (top + size / 2 < rect.top - size || top + size / 2 > rect.bottom + size) return;
        lefts.forEach(function(left) {
          left = within(left, bounds.left, bounds.right - size);
          var own = 2 * Math.abs(top - at.top) + Math.abs(left - at.left);
          if (own < cost && !hits({left: left, right: left + size, top: top, bottom: top + size}, near).length) {
            best = {left: left, top: top};
            cost = own;
          }
        });
      });
      return best;
    }

    function within(value, low, high) { return Math.max(low, Math.min(value, high)); }

    function blank(spot, size, boxes) {
      return !hits({left: spot.left, right: spot.left + size, top: spot.top, bottom: spot.top + size}, boxes).length;
    }

    // The place for the icon of a passage that is no table cell: right of its first line, or else just after the text of
    // its last line, or null.
    function lineSpot(size, rect, bounds, boxes) {
      var own = pageBoxes.filter(function(box) {
        return box.left >= rect.left - 1 && box.right <= rect.right + 1 && box.top >= rect.top - 1 &&
          box.bottom <= rect.bottom + 1;
      });
      var first = own.slice().sort(function(a, b) { return a.top - b.top; })[0];
      var spot = {left: within(rect.right + 2, bounds.left, bounds.right - size),
        top: within(first ? (first.top + first.bottom - size) / 2 : rect.top, bounds.top, bounds.bottom - size)};
      if (blank(spot, size, boxes)) return spot;
      if (!first) return null;
      var last = own.slice().sort(function(a, b) { return b.bottom - a.bottom; })[0];
      var middle = (last.top + last.bottom) / 2;
      var end = Math.max.apply(null, own.filter(function(box) { return box.top < middle && box.bottom > middle; })
        .map(function(box) { return box.right; }));
      spot = {left: end + 4, top: middle - size / 2};
      return spot.left + size <= bounds.right && blank(spot, size, boxes) ? spot : null;
    }

    function placeIcons(marks, shift) {
      var taken = pageBoxes.concat(marks.filter(inFlow).map(function(mark) {
        return boxOf(mark.getBoundingClientRect(), shift);
      }));
      var noRoom = [];
      marks.forEach(function(mark) {
        mark.removeAttribute('style');
        var block = blockOfMark(mark);
        var size = mark.getBoundingClientRect().width;
        if (!size || inFlow(mark)) return;
        var rect = boxOf(block.getBoundingClientRect(), shift);
        if (block !== mark.parentElement) return placeCornerIcon(mark, block, rect, size, taken, shift);
        var frames = clippingFrames(block, shift);
        var bounds = iconBounds(rect, size, frames);
        var at = {left: rect.right - size / 2, top: rect.top - size / 2};
        var spot = block.matches('td,th') ? blankSpot(at, size, rect, bounds, taken) :
          lineSpot(size, rect, bounds, taken);
        if (!spot) {
          // A passage scrolled sideways out of its frame shows no icon, and its room stays as it is.
          var away = frames.some(function(frame) { return rect.left >= frame.right || rect.right <= frame.left; });
          if (!away) {
            noRoom.push(mark);
            return;
          }
          spot = {left: within(at.left, bounds.left, bounds.right - size), top: rect.top};
        }
        var box = {left: spot.left, right: spot.left + size, top: spot.top, bottom: spot.top + size};
        taken.push(box);
        // An icon that a frame would cut off is fixed to the window instead, and a scroll places it again.
        var cut = frames.some(function(frame) {
          return rect.left < frame.right && rect.right > frame.left && (box.left < frame.left ||
            box.right > frame.right || box.top < frame.top || box.bottom > frame.bottom);
        });
        if (cut) {
          mark.style.position = 'fixed';
          var page = document.body.getBoundingClientRect();
          if (outOfSight(block) || box.top - shift < page.top - size || box.bottom - shift > page.bottom) {
            mark.style.visibility = 'hidden';
          }
        }
        mark.style.right = 'auto';
        moveTo(mark, spot.left, spot.top - shift);
      });
      if (!noRoom.length) return;
      // Their room changes the layout, so the other icons are placed again.
      noRoom.forEach(function(mark) { mark.setAttribute('data-flow', ''); });
      pageBoxes = readPageBoxes();
      placeIcons(marks, shift);
    }

    // The icon of a picture or formula stands at its top right corner, or the nearest blank spot. It is fixed to the
    // window, so it takes no room beside its passage, and a scroll places it again.
    function placeCornerIcon(mark, block, rect, size, taken, shift) {
      var bounds = iconBounds(rect, size, clippingFrames(block.parentElement, shift));
      var at = {left: within(rect.right - size / 2, bounds.left, bounds.right - size), top: rect.top - size / 2};
      var spot = blankSpot(at, size, rect, bounds, taken) || at;
      taken.push({left: spot.left, right: spot.left + size, top: spot.top, bottom: spot.top + size});
      var page = document.body.getBoundingClientRect();
      if (outOfSight(block) || spot.top - shift < page.top - size || spot.top - shift + size > page.bottom) {
        mark.style.visibility = 'hidden';
      }
      mark.style.position = 'fixed';
      mark.style.right = 'auto';
      moveTo(mark, spot.left, spot.top - shift);
    }

    function inFlow(mark) { return mark.hasAttribute('data-flow'); }

    function place(scrolled) {
      var marks = Array.from(document.body.querySelectorAll('.' + GLOBAL_PREFIX + '-ask-mark'));
      marks.forEach(function(mark) {
        mark.removeAttribute('style');
        mark.firstChild.removeAttribute('style');
        // A scroll of the page changes no layout, so a mark keeps the room it took.
        if (!scrolled) mark.removeAttribute('data-flow');
      });
      if (!marks.length) return;
      if (!scrolled || !pageBoxes) pageBoxes = readPageBoxes();
      var shift = document.body.scrollTop;
      if (!railIsSide()) return placeIcons(marks, shift);
      var taken = pageBoxes.concat(layerBoxes());
      var limit = document.documentElement.clientWidth - 4 -
        (commentState.bodyStretch ? document.body.offsetWidth - document.body.clientWidth : 0);
      var outside = [];
      // Chips that stay on their line go first, so a chip from another passage goes round them.
      marks.forEach(function(mark) {
        var chip = mark.firstChild;
        var size = chip.getBoundingClientRect();
        // The chip of a picture or formula stands beside it, never on a line of its own.
        var at = blockOfMark(mark) === mark.parentElement &&
          inLine(mark.parentElement, mark, size.width, size.height, taken, shift);
        if (!at) {
          outside.push({mark: mark, width: size.width, height: size.height});
          return;
        }
        chip.style.left = at.left + 'px';
        chip.style.top = at.top + 'px';
        taken.push(boxOf(chip.getBoundingClientRect(), shift));
      });
      outside.forEach(function(own) {
        var block = blockOfMark(own.mark);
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
        // A transformed ancestor makes the chip fixed to itself, not to the window.
        moveTo(chip, spot.left, spot.top - shift);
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

    Object.assign(window.__cbcArtifactParts, {scheduleMarks, outOfSight});
  })();
}
