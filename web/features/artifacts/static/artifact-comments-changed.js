// The rail's two lines above the shortcut buttons, each a button, and what a press opens. One counts the answers of Ask
// now questions whose passage the page no longer holds: it opens a read-only box with each old passage, its questions
// and their answers. The other counts the passages with text that is not added: it goes to the first. The passages of
// both come from artifact-comments-ask.js, which also draws each question.
if (!framed || _hasPanelReviewMarker(window.location.hash)) {
  (function() {
    const {commentState, GLOBAL_PREFIX, UI_CLASS, askRows, clearHover, closePopover, injectInDock, railIsSide,
      setRailHeight} = window.__cbcArtifactParts;
    var CLASS = GLOBAL_PREFIX + '-changed';
    var LINE = GLOBAL_PREFIX + '-rail-line';
    var passages = [];
    var button = null;
    // The passages with text that is not added, in page order, and their line.
    var unadded = [];
    var unaddedLine = null;
    // The open box: its thread, and the nodes of each passage and question in it.
    var here = null;
    var styled = false;

    function element(tag, className, text) {
      var node = document.createElement(tag);
      node.className = className;
      if (text !== undefined) node.textContent = text;
      return node;
    }

    function installStyle() {
      if (styled) return;
      styled = true;
      // The rule outranks the one that gives each control of a widened side rail its width.
      var own = '.' + GLOBAL_PREFIX + '-dock .' + GLOBAL_PREFIX + '-stack>.' + UI_CLASS + '.' + LINE;
      var style = document.createElement('style');
      style.textContent =
        own + '{width:auto;align-self:flex-end;border:1px solid #2d3340;border-radius:8px;padding:7px 12px;' +
          'background:#161b22;color:#e6edf3;cursor:pointer;box-shadow:0 4px 12px rgba(0,0,0,.35);' +
          'font:12px/18px -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif}' +
        '@media (hover:none){' + own + '{min-height:40px;font-size:14px}}' +
        '.' + CLASS + '-passage+.' + CLASS + '-passage{border-top:1px solid #2d3340;padding-top:8px}' +
        '.' + CLASS + '-was{color:#8b949e;font-size:12px}' +
        '.' + CLASS + '-quote{border-left:3px solid #58a6ff;padding-left:8px;margin:4px 0 8px;color:#c9d1d9}';
      document.head.appendChild(style);
    }

    // Brings the button and an open box up to `named`, the passages as ask.js lists them. A question with an answer,
    // or one still running, counts.
    function showChanged(named) {
      passages = named;
      var count = 0;
      passages.forEach(function(passage) {
        count += passage.turns.filter(turn => turn.state !== 'failed').length;
      });
      button = setLine(button, CLASS,
        count ? count + (count === 1 ? ' answer' : ' answers') + ' on text that changed' : '', openBox);
      if (here) sync();
    }

    function showNotAdded(blocks) {
      unadded = blocks;
      var count = unadded.length;
      unaddedLine = setLine(unaddedLine, GLOBAL_PREFIX + '-unadded',
        count ? 'Text on ' + count + (count === 1 ? ' passage' : ' passages') + ' is not added' : '',
        function() { window.__cbcArtifactParts.goToPassage(unadded[0]); });
    }

    // A line stands while it has a label. Returns the line, or null.
    function setLine(line, className, label, onPress) {
      if (!label) {
        if (line) line.remove();
        return null;
      }
      installStyle();
      if (!line) {
        line = element('button', LINE + ' ' + className);
        line.type = 'button';
        line.addEventListener('click', onPress);
        injectInDock(line);
        // The stack runs bottom to top, so the next node stands above.
        commentState.dockStack.querySelector(':scope > .' + GLOBAL_PREFIX + '-shortcuts').after(line);
      }
      if (line.textContent !== label) line.textContent = label;
      return line;
    }

    function openBox() {
      closePopover();
      clearHover();
      window.__cbcArtifactParts.dropSelectionButton();
      window.__cbcArtifactParts.dropSentLine();
      var node = element('div', GLOBAL_PREFIX + '-popover ' + GLOBAL_PREFIX + '-conversation');
      node.tabIndex = -1;
      var thread = element('div', GLOBAL_PREFIX + '-thread');
      askRows.holdPlace(thread);
      var actions = element('div', GLOBAL_PREFIX + '-actions');
      var close = element('button', '', 'Close');
      close.type = 'button';
      close.addEventListener('click', closePopover);
      actions.appendChild(close);
      node.append(thread, element('div', GLOBAL_PREFIX + '-error'), actions);
      node.addEventListener('mousedown', function(event) { event.stopPropagation(); });
      node.addEventListener('keydown', function(event) {
        if (event.key !== 'Escape') return;
        event.preventDefault();
        closePopover();
      });
      // The box stands level with no passage.
      node.cbcPassageTop = Infinity;
      node.cbcOnClose = function() { here = null; };
      injectInDock(node);
      commentState.popover = node;
      here = {node, thread, readOnly: true, groups: new Map(), rows: new Map()};
      sync();
      if (!railIsSide()) setRailHeight(false);
      node.focus({preventScroll: true});
    }

    function groupOf(quote) {
      var group = here.groups.get(quote);
      if (group) return group;
      group = element('div', CLASS + '-passage');
      group.append(element('div', CLASS + '-was', 'The text has changed since this question. It was:'),
        element('div', CLASS + '-quote', '“' + quote + '”'));
      here.groups.set(quote, group);
      askRows.changeThread(here.thread, false, function() { here.thread.appendChild(group); });
      return group;
    }

    function sync() {
      var thread = here.thread;
      var quotes = new Set(passages.map(passage => passage.quote));
      var turns = new Set(passages.flatMap(passage => passage.turns));
      here.rows.forEach(function(row, turn) {
        if (turns.has(turn)) return;
        askRows.changeThread(thread, false, function() { row.node.remove(); });
        here.rows.delete(turn);
      });
      here.groups.forEach(function(group, quote) {
        if (quotes.has(quote)) return;
        askRows.changeThread(thread, false, function() { group.remove(); });
        here.groups.delete(quote);
      });
      if (!passages.length) return closePopover();
      passages.forEach(function(passage) {
        var group = groupOf(passage.quote);
        var next = null;
        passage.turns.slice().reverse().forEach(function(turn) {
          var row = here.rows.get(turn);
          if (!row) {
            row = askRows.makeRow(turn);
            here.rows.set(turn, row);
            askRows.changeThread(thread, false, function() { group.insertBefore(row.node, next); });
          }
          next = row.node;
          askRows.showRow(here, turn, row);
        });
      });
    }

    Object.assign(window.__cbcArtifactParts, {showChanged, showNotAdded});
  })();
}
