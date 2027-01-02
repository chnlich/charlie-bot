// The comment box's "Ask now": the server's read-only agent looks up what the answer needs, and the box shows its
// present step and the newest text it has written, then the answer and what it read. A question outlives its box and its page load: the tab keeps it
// beside the comment drafts, the server keeps each answer for every tab and device and tells them the questions that still
// have none, and a passage whose box is closed
// carries a mark that opens it again. An answer that this page load saw coming goes to artifact-comments-notice.js when it arrives.
if (!framed || _hasPanelReviewMarker(window.location.hash)) {
  (function() {
    const {GLOBAL_PREFIX, UI_CLASS, artifactPath, quoteOf, cleanText, hangMark, contextFor, setPopoverError, ENTRY_KIND,
      serializeDraft, rowForDraft, rowsHolding, collectCommentableBlocks} = window.__cbcArtifactParts;
    var PAGE_ASK_PATH = '/api/artifacts/page-ask';
    var STORE_KEY = 'cbc-ask:' + artifactPath;
    var POLL_MS = 1000;
    // A read with no reply by then counts as a server out of reach: a lost network can leave a request open for minutes.
    var READ_TIMEOUT_MS = 8000;
    // How long past the run's own 5 minutes the page keeps trying to reach the server.
    var GIVE_UP_MS = 6 * 60 * 1000;

    // Read while this script runs: the nonce that lets it add scripts under the page's policy, and the asset version.
    var ownScript = document.currentScript;
    // The chat's markdown renderer and what it needs, in load order. It escapes every tag of its input.
    var RENDERER_FILES = ['vendor/marked-15.0.12.min.js', 'vendor/highlight-11.9.0.min.js', 'js/math-scanner.js',
      'js/cjk-emphasis.js', 'js/highlight-lazy.js', 'js/markdown-renderer.js'];
    var renderer = null;
    // What a question still running has as its answer in the `earlier` exchanges of a later one.
    var NO_ANSWER_YET = '(No answer yet: this question is still being looked up.)';
    var EMPTY_QUESTION = 'Type a question, then Ask now.';
    var PICTURE_NOT_ADDED = 'Only text can be sent here. The picture was not added.';
    var FILE_NOT_ADDED = 'Only text can be sent here. The file was not added.';
    // A turn is one question of a passage and its end. Its `answered_at` is the time of the server's record of the
    // answer, and tells a turn apart from another. Its `so_far` is the text of a working question. The tab does not keep
    // it: a read of the question brings it.
    // One entry per passage with a question or a draft: {where, block, context, quote, draft, turns}. The turns stand in
    // the order asked, and several can run at once. A turn with an `id` was asked in this tab; one without it is a copy
    // of the server's record, and one with `listed` came from the server's list of questions without an answer. `away` marks
    // a working turn whose server is out of reach. A turn stands by `place`, else `asked`: a retry's `asked` is the start
    // of its own run, and its `place` is that of the failed turn it replaced. A turn with `from` is the answer on that
    // older version of the page. An entry whose passage the page does not hold has no `block`:
    // artifact-comments-changed.js shows its turns.
    var asks = [];
    // The open box, while it shows one passage.
    var box = null;
    // The questions whose run this page load saw going. Only their answers give a notice.
    var watched = new WeakSet();
    // The answers that came during this page load and that no box has shown.
    var unseen = new WeakSet();
    // Set by the first read of the server: what that read brings was kept from an earlier visit.
    var serverRead = false;

    function loadScript(file) {
      return new Promise(function(resolve, reject) {
        var script = document.createElement('script');
        script.nonce = ownScript.nonce;
        script.async = false;
        script.src = new URL(ownScript.src).pathname.replace(/features\/artifacts\/[^/]*$/, file) +
          new URL(ownScript.src).search;
        script.onload = resolve;
        script.onerror = function() { reject(new Error(file + ' did not load')); };
        document.head.appendChild(script);
      });
    }

    // A failed load stays failed until the page is reloaded: a second run of the files that did load leaves a `marked`
    // that no longer escapes tags.
    function loadRenderer() {
      if (!renderer) renderer = Promise.all(RENDERER_FILES.map(loadScript)).then(linkSourceWords);
      return renderer;
    }

    // Markdown ends a link's address at a space, and a source link to an HTML page can carry words with spaces: such a
    // link is read whole, with any pairs of parentheses in its words.
    function linkSourceWords() {
      var link = /^\[((?:\\.|[^\[\]\\\n])*)\]\((\/absolute_filepath\/[^\s()#]*\.x?html?#:~:text=(?:[^()\n]|\([^()\n]*\))*)\)/i;
      marked.use({extensions: [{name: 'sourceWords', level: 'inline', tokenizer: function(src) {
        var found = link.exec(src);
        if (!found) return undefined;
        return {type: 'link', raw: found[0], href: found[2], text: found[1], tokens: this.lexer.inlineTokens(found[1])};
      }}]});
    }

    // Fetches the renderer while a question is out, so a slow link does not add its download after the answer.
    // showInBox waits on the same load and reports its failure.
    function preloadRenderer() {
      loadRenderer().catch(function() {});
    }

    function element(tag, className, text) {
      var node = document.createElement(tag);
      node.className = className;
      if (text !== undefined) node.textContent = text;
      return node;
    }

    // The tab keeps an entry with its newest turn's fields on it and the older turns in `history`.
    function save() {
      var kept = asks.filter(ask => ask.turns.length || ask.draft).map(function(ask) {
        var {where, quote, context, draft, turns} = ask;
        var history = turns.map(function(turn) {
          var copy = Object.assign({}, turn);
          delete copy.so_far;
          delete copy.away;
          return copy;
        });
        return Object.assign({where, quote, context, draft}, history.pop(), {history});
      });
      try {
        sessionStorage.setItem(STORE_KEY, JSON.stringify(kept));
      } catch (e) {
        // sessionStorage unavailable or full: the question still runs while the page is open.
      }
    }

    function askOf(block) {
      return asks.find(function(ask) { return ask.block === block; });
    }

    var marks = new WeakMap();

    var order = (a, b) => (a.place || a.asked) - (b.place || b.asked);

    // The passages with questions that the page no longer holds, one for each text, each with its turns oldest first.
    function gonePassages() {
      var byQuote = new Map();
      asks.forEach(function(ask) {
        if (ask.block || !ask.turns.length) return;
        if (!byQuote.has(ask.quote)) byQuote.set(ask.quote, []);
        byQuote.get(ask.quote).push(...ask.turns);
      });
      var passages = Array.from(byQuote, ([quote, turns]) => ({quote, turns: turns.sort(order)}));
      return passages.sort((a, b) => order(a.turns[0], b.turns[0]));
    }

    function showGone() {
      window.__cbcArtifactParts.showChanged(gonePassages());
    }

    // Names the passages, in page order, whose closed box holds text that was neither added nor asked.
    function showUnadded() {
      var blocks = asks.filter(ask => ask.block?.isConnected && ask.draft?.trim() && ask.block !== box?.block)
        .map(ask => ask.block);
      blocks.sort((a, b) => a.compareDocumentPosition(b) & Node.DOCUMENT_POSITION_FOLLOWING ? -1 : 1);
      window.__cbcArtifactParts.showNotAdded(blocks);
    }

    // A passage's text changed, or its box opened or closed: Send and the line of text not added follow.
    function draftsChanged() {
      window.__cbcArtifactParts.syncOpenText();
      showUnadded();
    }

    // The row of a passage among `held`, the rows with its text: the one that its `before` and `occurrence` name, else
    // the first. A passage whose text no row has is on no row.
    function rowOfPassage(where, held) {
      return held.length ? rowForDraft(where, held) || held[0] : null;
    }

    function showMark(ask) {
      if (!ask.block || !ask.turns.length) return;
      var mark = marks.get(ask.block);
      if (box && box.block === ask.block) {
        if (mark) mark.remove();
        marks.delete(ask.block);
        window.__cbcArtifactParts.scheduleMarks();
        return;
      }
      if (!mark) {
        mark = element('button', UI_CLASS + ' ' + GLOBAL_PREFIX + '-ask-mark');
        mark.type = 'button';
        mark.appendChild(element('span', ''));
        mark.addEventListener('click', function(event) {
          event.stopPropagation();
          window.__cbcArtifactParts.openPopover(ask.block);
        });
        marks.set(ask.block, mark);
      }
      // The label is drawn by the style sheet, so it adds no text to the passage that comments quote.
      var state = ['working', 'done', 'failed'].find(wanted => ask.turns.some(turn => turn.state === wanted));
      var label = {working: 'Looking it up', done: 'Answer ready', failed: 'No answer'}[state];
      var count = ask.turns.length;
      var name = label + ' · ' + (count === 1 ? '1 question: ' : count + ' questions, latest: ') +
        ask.turns.at(-1).question;
      mark.setAttribute('data-label', label);
      mark.firstChild.setAttribute('data-label', label);
      var {setIcon} = window.__cbcArtifactParts;
      if (state === 'working') setIcon(mark.firstChild, 'more', 12);
      else setIcon(mark.firstChild, state === 'done' ? 'done' : 'waiting-on-you', 12);
      mark.setAttribute('aria-label', name);
      mark.title = name;
      hangMark(ask.block, mark);
      window.__cbcArtifactParts.scheduleMarks();
    }

    // The words of a text fragment, as the answer wrote them plain or encoded, with every character encoded that the
    // fragment reads as syntax or an address cannot hold. A `%` that starts no encoded character stands for itself.
    function fragmentWords(written) {
      var words = written.replace(/(%[0-9a-f]{2})+/gi, function(run) {
        try {
          return decodeURIComponent(run);
        } catch (error) {
          return run;
        }
      });
      return encodeURIComponent(words).replace(/-/g, '%2D');
    }

    // Where a source link of an answer leads. An HTML page opens at the link's words, or at its top for a line number.
    // Any other file of this server opens as its numbered lines, at the first line of the link's range.
    function sourceHref(href) {
      if (!URL.canParse(href, window.location.href)) return href;
      var url = new URL(href, window.location.href);
      if (url.origin !== window.location.origin || !url.pathname.startsWith('/absolute_filepath/')) return href;
      var line = /^#L(\d+)/.exec(url.hash);
      if (/\.x?html?$/i.test(url.pathname)) {
        var words = /^#:~:text=(.+)/.exec(url.hash);
        if (words) url.hash = ':~:text=' + fragmentWords(words[1]);
        else if (line) url.hash = '';
        else return href;
      } else {
        url.searchParams.set('view', 'lines');
        if (line) url.hash = 'L' + line[1];
      }
      return url.pathname + url.search + url.hash;
    }

    function keepHyphenNamesWhole(cell) {
      var walker = document.createTreeWalker(cell, NodeFilter.SHOW_TEXT);
      var texts = [];
      while (walker.nextNode()) texts.push(walker.currentNode);
      texts.forEach(function(text) {
        // The split keeps each name at an odd index.
        var parts = text.data.split(/([\w./:]+(?:-[\w./:]+)+)/);
        if (parts.length === 1) return;
        text.replaceWith(...parts.map(function(part, i) {
          if (i % 2 === 0) return part;
          var name = element('span', '', part);
          name.style.whiteSpace = 'nowrap';
          return name;
        }));
      });
    }

    // The answer's markdown as nodes, each image as a link: an image would fetch its address as soon as it shows. A
    // template's content fetches nothing.
    function answerNodes(markdown) {
      var holder = document.createElement('template');
      holder.innerHTML = marked.parse(fixNestedFences(markdown));
      holder.content.querySelectorAll('img').forEach(function(image) {
        var link = element('a', '', image.alt || image.getAttribute('src'));
        link.href = image.getAttribute('src');
        link.target = '_blank';
        link.rel = 'noopener noreferrer';
        image.replaceWith(link);
      });
      holder.content.querySelectorAll('a[href]').forEach(function(link) {
        link.setAttribute('href', sourceHref(link.getAttribute('href')));
      });
      // A browser breaks a line after a hyphen, which would cut a name in a narrow table cell.
      holder.content.querySelectorAll('th, td').forEach(keepHyphenNamesWhole);
      // The renderer's header calls the chat page's inline handlers: the layer puts its own button in it.
      holder.content.querySelectorAll('.code-block > .code-header').forEach(function(header) {
        var copy = element('button', GLOBAL_PREFIX + '-copy', 'Copy');
        copy.type = 'button';
        copy.addEventListener('click', function() { copyCode(copy); });
        header.replaceChildren(copy);
      });
      // A list's numbers hang in its left padding, which grows with the digits of the longest.
      holder.content.querySelectorAll('ol').forEach(function(list) {
        var digits = String(list.start + list.children.length - 1).length;
        list.style.paddingLeft = 'max(18px, ' + (digits + 2) + 'ch)';
      });
      return holder.content;
    }

    // The note under an answer: the seconds, what the run read, and for an answer the server kept, its day.
    function answeredNote(ask) {
      var note = element('div', GLOBAL_PREFIX + '-answer-note');
      var count = ask.lookups.length;
      var label = ask.seconds + ' s · ' + count + (count === 1 ? ' lookup' : ' lookups');
      var day = ask.answered_at ? ' · ' + new Date(ask.answered_at).toLocaleDateString('en-US',
        {year: 'numeric', month: 'short', day: 'numeric'}) : '';
      if (ask.from !== undefined) day += ' · from v' + ask.from;
      if (!count) {
        note.textContent = label + day;
        return note;
      }
      var toggle = element('button', GLOBAL_PREFIX + '-more', label);
      toggle.type = 'button';
      var {makeIconSlot, setIcon} = window.__cbcArtifactParts;
      var icon = makeIconSlot();
      toggle.appendChild(icon);
      function drawIcon(open) {
        if (!icon.parentNode) return;
        try {
          setIcon(icon, open ? 'disclosure-open' : 'disclosure', 12);
        } catch (error) {
          console.error(error);
          icon.remove();
        }
      }
      drawIcon(false);
      var list = element('div', '');
      list.style.display = 'none';
      toggle.setAttribute('aria-expanded', 'false');
      toggle.onclick = function() {
        var open = list.style.display === 'none';
        list.style.display = open ? 'block' : 'none';
        toggle.setAttribute('aria-expanded', String(open));
        drawIcon(open);
      };
      ask.lookups.forEach(function(lookup) {
        var row = element('div', '');
        var item = element(lookup.href ? 'a' : 'span', '', lookup.text);
        if (lookup.href) {
          item.href = sourceHref(lookup.href);
          item.target = '_blank';
          item.rel = 'noopener noreferrer';
        }
        row.appendChild(item);
        list.appendChild(row);
      });
      note.append(toggle, day, list);
      return note;
    }

    // Holds the answer at the line the reader reached while the box is placed again or changes size. The place is the
    // first character still in sight and its height in the thread; a line that left the box is dropped. A box that grows
    // past the answer's end takes blank room below it, so the line stays.
    function holdPlace(thread) {
      var place = null;
      var range;
      function keep() {
        range = range || document.createRange();
        var top = thread.getBoundingClientRect().top;
        var walker = document.createTreeWalker(thread, NodeFilter.SHOW_TEXT);
        var below = function(node, end) {
          range.setStart(node, 0);
          range.setEnd(node, end);
          return range.getBoundingClientRect().bottom > top + 1;
        };
        place = null;
        for (var node = walker.nextNode(); node; node = walker.nextNode()) {
          if (!node.length || !below(node, node.length)) continue;
          var low = 1, high = node.length;
          while (low < high) {
            var middle = (low + high) >> 1;
            if (below(node, middle)) high = middle;
            else low = middle + 1;
          }
          range.setStart(node, low - 1);
          range.setEnd(node, low);
          place = {node, offset: low - 1, gap: range.getBoundingClientRect().top - top,
            width: thread.clientWidth, height: thread.clientHeight};
          return;
        }
      }
      function hold() {
        if (!place || !thread.contains(place.node) || place.offset >= place.node.length) return keep();
        range.setStart(place.node, place.offset);
        range.setEnd(place.node, place.offset + 1);
        thread.style.paddingBottom = '';
        var wanted = thread.scrollTop + range.getBoundingClientRect().top - thread.getBoundingClientRect().top - place.gap;
        thread.scrollTop = wanted;
        if (wanted - thread.scrollTop >= 1) {
          thread.style.paddingBottom = (wanted - thread.scrollTop) + 'px';
          thread.scrollTop = wanted;
        }
        place.width = thread.clientWidth;
        place.height = thread.clientHeight;
      }
      // A scroll that a change of size forces is not the reader's; the size observer then puts the line back.
      thread.addEventListener('scroll', function() {
        if (!place || (place.width === thread.clientWidth && place.height === thread.clientHeight)) keep();
      });
      new ResizeObserver(hold).observe(thread);
      thread.cbcKeepPlace = keep;
      thread.cbcHoldPlace = hold;
    }

    function progress(turn) {
      if (turn.away) return 'Cannot reach the server. Trying again.';
      return (turn.so_far ? 'So far, still checking, ' : 'Looking it up, ') + turn.seconds + ' s' +
        (turn.step ? ' · ' + turn.step : '');
    }

    function drawAnswer(slot, markdown, change, turn) {
      var answer = element('div', GLOBAL_PREFIX + '-answer', markdown);
      answer.style.whiteSpace = 'pre-wrap';
      change(function() {
        slot.replaceChildren(answer);
        if (turn) {
          try {
            slot.appendChild(answeredNote(turn));
          } catch (error) {
            console.error(error);
          }
        }
      });
      loadRenderer().then(function() {
        if (!answer.isConnected) return;
        var nodes = answerNodes(markdown);
        change(function() {
          answer.replaceChildren(nodes);
          answer.style.whiteSpace = '';
        });
      }).catch(function(error) {
        console.error(error);
        if (!answer.isConnected) return;
        change(function() {
          answer.after(element('div', GLOBAL_PREFIX + '-answer-note ' + GLOBAL_PREFIX + '-plain-note',
            'Shown as plain text: the formatter did not load.'));
        });
      });
    }

    function scrollToQuestion(thread, question) {
      thread.style.paddingBottom = '';
      thread.scrollTop = question.offsetTop;
      thread.cbcKeepPlace();
    }

    // Changes the thread and keeps the reader's place. With `follow`, a thread that shows the newest question where the
    // box put it stays there. Else the line at the top stays; a line that the change replaced leaves the scroll position,
    // over blank room when the thread became shorter.
    function changeThread(thread, follow, change) {
      var top = thread.scrollTop;
      var newest = () => thread.lastChild.firstChild;
      var put = thread.lastChild && Math.min(newest().offsetTop, thread.scrollHeight - thread.clientHeight);
      thread.cbcKeepPlace();
      change();
      // The rail's size observer places the box a frame later: until then a box that changed height stands elsewhere.
      if (thread.closest('.' + GLOBAL_PREFIX + '-popover')) window.__cbcArtifactParts.placePopover();
      if (follow && Math.abs(top - put) <= 1) return scrollToQuestion(thread, newest());
      thread.style.paddingBottom = '';
      thread.scrollTop = top;
      if (top - thread.scrollTop >= 1) {
        thread.style.paddingBottom = (top - thread.scrollTop) + 'px';
        thread.scrollTop = top;
      }
      thread.cbcHoldPlace();
    }

    // Draws a finished turn in `slot`; `drawn` changes the thread with it.
    function drawEnd(here, slot, turn, drawn) {
      if (turn.state === 'failed') {
        var failure = element('div', GLOBAL_PREFIX + '-failure', 'No answer: ' + turn.error + ' ');
        if (!here.readOnly) {
          var retry = element('button', GLOBAL_PREFIX + '-more', 'Retry');
          retry.type = 'button';
          retry.onclick = function() { start(here.block, turn.question, turn); };
          failure.appendChild(retry);
        }
        drawn(function() { slot.replaceChildren(failure); });
        return;
      }
      unseen.delete(turn);
      drawAnswer(slot, turn.answer, drawn, turn);
    }

    // The nodes of one turn. `fresh` marks a turn that had something to show when the thread took it: drawing that
    // follows the newest question, as for the newest turn's changes.
    function makeRow(turn) {
      var node = element('div', GLOBAL_PREFIX + '-turn');
      var slot = element('div', '');
      var line = element('div', GLOBAL_PREFIX + '-answer-note ' + GLOBAL_PREFIX + '-progress');
      node.append(element('div', GLOBAL_PREFIX + '-question', turn.question), slot);
      if (turn.state === 'working') node.appendChild(line);
      return {node, slot, line, text: undefined, ended: false, fresh: turn.state !== 'working' || !!turn.so_far};
    }

    // Brings a turn that the thread shows up to date: its line, a new text, or its end.
    function showRow(here, turn, row) {
      if (row.ended) return;
      var change = function(apply) {
        // The read-only box holds several passages: it keeps the reader's place and follows no question.
        changeThread(here.thread, !here.readOnly && (row.fresh || row.node === here.thread.lastChild), apply);
      };
      if (turn.state !== 'working') {
        row.ended = true;
        drawEnd(here, row.slot, turn, function(apply) {
          change(function() {
            apply();
            row.line.remove();
          });
        });
        return;
      }
      change(function() { row.line.textContent = progress(turn); });
      var text = turn.so_far;
      if (text === row.text) return;
      row.text = text;
      if (!text) {
        change(function() { row.slot.replaceChildren(); });
        return;
      }
      drawAnswer(row.slot, text, change);
      row.fresh = false;
    }

    function showInBox(ask) {
      var here = box;
      var thread = here.thread;
      if (!thread.parentNode) here.node.insertBefore(thread, here.textarea);
      here.node.classList.add(GLOBAL_PREFIX + '-conversation');
      here.cancel.textContent = 'Close';
      here.textarea.placeholder = window.__cbcArtifactParts.deviceHovers()
        ? 'Ask a follow-up (Ctrl+Enter) or add a comment' : 'Ask a follow-up or add a comment';
      here.rows.forEach(function(row, turn) {
        if (ask.turns.includes(turn)) return;
        changeThread(thread, false, function() { row.node.remove(); });
        here.rows.delete(turn);
      });
      var added = !here.rows.has(ask.turns.at(-1));
      var next = null;
      ask.turns.slice().reverse().forEach(function(turn) {
        var row = here.rows.get(turn);
        if (!row) {
          row = makeRow(turn);
          here.rows.set(turn, row);
          var insert = function() { thread.insertBefore(row.node, next); };
          if (added) insert();
          else changeThread(thread, false, insert);
        }
        next = row.node;
      });
      if (added) scrollToQuestion(thread, thread.lastChild.firstChild);
      ask.turns.forEach(function(turn) { showRow(here, turn, here.rows.get(turn)); });
    }

    function show(ask) {
      if (!ask.block) return showGone();
      if (box && box.block === ask.block) showInBox(ask);
      showMark(ask);
    }

    // A turn has just ended.
    function arrived(ask, turn) {
      if (!watched.has(turn) || !ask.block) return;
      var boxOpen = !!box && box.block === ask.block;
      window.__cbcArtifactParts.noticeAnswer(ask.block, turn.state === 'failed', boxOpen);
    }

    function watch(turn) {
      watched.add(turn);
      unseen.add(turn);
      window.__cbcArtifactParts.expectAnswer();
    }

    function end(ask, turn, fields) {
      delete turn.so_far;
      delete turn.away;
      Object.assign(turn, fields);
      if (ask.deferred) adopt(ask, ask.deferred);
      save();
      show(ask);
      arrived(ask, turn);
    }

    // The server's JSON answer, or a thrown error that carries the status.
    function call(url, options) {
      return fetch(url, Object.assign({credentials: 'same-origin'}, options)).then(function(response) {
        return response.json().then(function(body) {
          if (response.ok) return body;
          var error = new Error(body && typeof body.detail === 'string' ? body.detail
            : 'the server answered ' + response.status);
          error.status = response.status;
          throw error;
        });
      });
    }

    // The page's kept answers, in the order they were written, and its questions with no answer.
    function fetchPage() {
      return call(PAGE_ASK_PATH + '?page=' + encodeURIComponent(artifactPath));
    }

    // The n of a page `<slug>_v<n>.html`, or null.
    function versionOf(path) {
      var found = /_v(\d+)\.html$/.exec(path || '');
      return found && Number(found[1]);
    }

    // The version of a record of an older page, or null for a record of this one. The server returns no newer one.
    function olderVersion(record) {
      var own = versionOf(artifactPath);
      var its = versionOf(record.page);
      return own !== null && its !== null && its < own ? its : null;
    }

    function keptTurn(record) {
      var {question, answer, seconds, lookups, answered_at} = record;
      var turn = {question, answer, seconds, lookups, answered_at, state: 'done',
        asked: Date.parse(answered_at) - seconds * 1000};
      var from = olderVersion(record);
      if (from !== null) turn.from = from;
      return turn;
    }

    // Puts kept turns into an entry's conversation in the order asked, each once.
    function adopt(ask, kept) {
      var times = new Set(ask.turns.map(turn => turn.answered_at));
      // A page record can arrive before its poll. Wait for the poll's timestamp to tell a copy from a separate
      // question with the same wording. Only confirmed turns enter the thread and the tab's history.
      ask.deferred = [];
      for (var record of kept) {
        if (times.has(record.answered_at)) continue;
        if (ask.turns.some(turn => turn.state === 'working' && turn.question === record.question &&
            Date.parse(record.answered_at) >= turn.asked - 60000)) {
          ask.deferred.push(record);
        } else {
          if (serverRead) unseen.add(record);
          ask.turns.push(record);
        }
      }
      ask.turns.sort(order);
    }

    function samePassage(one, other) {
      return one.quote === other.quote && one.before === other.before && one.occurrence === other.occurrence;
    }

    // The kept answer to the working `turn`, when the server wrote it before it forgot the question. Another question of
    // this tab does not have it. The minute covers a browser clock that runs ahead of the server's.
    function keptAnswerOf(ask, turn, records, earlier) {
      return records.find(function(record) {
        return olderVersion(record) === null && samePassage(record, ask.where) && record.question === turn.question &&
          !earlier.has(record.answered_at) && Date.parse(record.answered_at) >= turn.asked - 60000 &&
          !ask.turns.some(other => other.id && other.answered_at === record.answered_at);
      });
    }

    function listedTurn(entry) {
      var {id, question, asked_ago, seconds, state, step, so_far, error} = entry;
      return {id, question, seconds, state, step, so_far, error, asked: Date.now() - asked_ago * 1000, listed: true};
    }

    // A failed question that was asked again on its passage leaves the conversation.
    function dropAskedAgain(ask) {
      ask.turns = ask.turns.filter(turn => turn.state !== 'failed' ||
        !ask.turns.some(other => other.question === turn.question && other.asked > turn.asked));
    }

    // The marks and conversations of what the server holds for the page: the questions with no answer, then the kept
    // answers, so an answer to a running question waits for its read. Those of a passage that the page no
    // longer holds go to the read-only box.
    function showServer({open, records}) {
      if (!open.length && !records.length) return;
      var rows = collectCommentableBlocks();
      // A page can hold many rows and many records: each row's text is read once, and each passage is placed once.
      var byQuote = new Map();
      rows.forEach(function(row) {
        // A record kept before quotes held a formula once has the row's whole text.
        new Set([quoteOf(row), cleanText(row, 400)]).forEach(function(quote) {
          if (!byQuote.has(quote)) byQuote.set(quote, []);
          byQuote.get(quote).push(row);
        });
      });
      var placed = new Map();
      // The entries of each row, and of each text that no row holds.
      var byPlace = new Map();
      var gather = function(entry, kind) {
        var key = JSON.stringify([entry.quote, entry.before, entry.occurrence]);
        if (!placed.has(key)) placed.set(key, rowOfPassage(entry, byQuote.get(entry.quote) || []));
        var place = placed.get(key) || entry.quote;
        if (!byPlace.has(place)) byPlace.set(place, {open: [], records: []});
        byPlace.get(place)[kind].push(entry);
      };
      open.forEach(entry => gather(entry, 'open'));
      records.forEach(record => gather(record, 'records'));
      byPlace.forEach(function(own, place) {
        var block = typeof place === 'string' ? null : place;
        var ask = block ? askOf(block) : asks.find(other => !other.block && other.quote === place);
        if (!ask) {
          var {quote, context, before, occurrence} = own.open[0] || own.records[0];
          ask = {where: {quote, context, before, occurrence}, block, quote, context, turns: []};
          asks.push(ask);
        }
        var held = new Set(asks.flatMap(other => other.turns.map(turn => turn.id)));
        var added = own.open.filter(entry => !held.has(entry.id)).map(listedTurn);
        ask.turns.push(...added);
        adopt(ask, own.records.map(keptTurn));
        dropAskedAgain(ask);
        show(ask);
        added.forEach(function(turn) {
          if (turn.state !== 'working') return;
          watch(turn);
          poll(ask, turn);
        });
      });
      preloadRenderer();
    }

    // A page's own scripts can write its text after this script has run: a passage gets a second look once the page
    // has loaded.
    function placeGone() {
      var rows = collectCommentableBlocks();
      asks.forEach(function(ask) {
        if (ask.block) return;
        var block = rowOfPassage(ask.where, rowsHolding(ask.quote, rows));
        if (!block || askOf(block)) return;
        ask.block = block;
        showMark(ask);
      });
      showGone();
      showUnadded();
    }

    function readServer() {
      fetchPage().then(function(body) {
        showServer(body);
        serverRead = true;
      }).catch(function(error) {
        console.error('Ask now could not show the page\'s questions:', error);
      });
    }

    // The server does not know the id of `turn`: it restarted. Its kept answer stands, else the run that another tab
    // started for the same question, else the question is asked once more.
    function recover(ask, turn, earlier) {
      fetchPage().catch(function(failure) {
        console.error('Ask now could not read the kept answers:', failure);
        return {open: [], records: []};
      }).then(function({open, records}) {
        var record = keptAnswerOf(ask, turn, records, earlier);
        delete turn.so_far;
        if (record) {
          delete turn.step;
          Object.assign(turn, keptTurn(record), {asked: turn.asked});
          if (ask.deferred) adopt(ask, ask.deferred);
        } else if (turn.resent) {
          end(ask, turn, {state: 'failed', error: 'the server restarted before this was answered'});
          return;
        } else {
          var running = open.find(function(entry) {
            return entry.state === 'working' && entry.question === turn.question && samePassage(entry, ask.where) &&
              !ask.turns.some(other => !other.listed && other.id === entry.id);
          });
          turn.id = running ? running.id : null;
          turn.resent = true;
          if (running) ask.turns = ask.turns.filter(other => other === turn || other.id !== running.id);
          watch(turn);
          poll(ask, turn);
        }
        save();
        show(ask);
        if (turn.state !== 'working') arrived(ask, turn);
      });
    }

    // One step of a working question: start it when the server holds none, else read it. A server that no longer
    // knows the id (a release switch) is handled by `recover`.
    // Capture earlier answers before the page load can merge the pending answer into the turns.
    function poll(ask, turn, earlier = new Set(ask.turns.map(other => other.answered_at))) {
      // A turn that another one replaced stops here.
      if (turn.state !== 'working' || !ask.turns.includes(turn)) return;
      var again = function() { window.setTimeout(function() { poll(ask, turn, earlier); }, POLL_MS); };
      var step = turn.id
        ? call(PAGE_ASK_PATH + '/' + encodeURIComponent(turn.id), {signal: AbortSignal.timeout(READ_TIMEOUT_MS)})
          .then(function(body) {
            if (!ask.turns.includes(turn)) return;
            // A reply with no `so_far` takes the text away.
            delete turn.so_far;
            delete turn.away;
            Object.assign(turn, body);
            if (turn.state === 'working') {
              watch(turn);
              again();
            } else {
              // The page's records may have brought this answer in as a turn of its own.
              if (turn.answered_at) {
                ask.turns = ask.turns.filter(other => other.id || other === turn || other.answered_at !== turn.answered_at);
              }
              if (ask.deferred) adopt(ask, ask.deferred);
            }
            save();
            show(ask);
            if (turn.state !== 'working') arrived(ask, turn);
          })
        : call(PAGE_ASK_PATH, {
          method: 'POST',
          headers: {'Content-Type': 'application/json'},
          body: JSON.stringify({page: artifactPath, quote: ask.quote, context: ask.context, question: turn.question,
            before: ask.where.before, occurrence: ask.where.occurrence,
            earlier: ask.turns.slice(0, ask.turns.indexOf(turn)).filter(other => other.state !== 'failed').slice(-32)
              .map(other => ({question: other.question,
                answer: other.state === 'done' ? other.answer : NO_ANSWER_YET}))}),
        }).then(function(body) {
          turn.id = body.id;
          delete turn.away;
          // A read of the page's list may have brought this question in before the reply gave its id.
          ask.turns = ask.turns.filter(other => other === turn || other.id !== body.id);
          save();
          show(ask);
          poll(ask, turn, earlier);
        });
      step.catch(function(error) {
        if (!ask.turns.includes(turn)) return;
        if (error.status === 404 && turn.id) return recover(ask, turn, earlier);
        // No status, or a gateway's: the server is restarting or unreachable.
        var away = !error.status || error.status === 502 || error.status === 503 || error.status === 504;
        if (away && Date.now() - turn.asked < GIVE_UP_MS) {
          turn.away = true;
          show(ask);
          again();
          return;
        }
        console.error('Ask now failed:', error);
        end(ask, turn, {state: 'failed', error: away ? 'the server could not be reached' : error.message});
      });
    }

    function entryFor(block) {
      var existing = askOf(block);
      if (existing) return existing;
      var context = contextFor(block);
      var quote = quoteOf(block);
      var where = serializeDraft([{kind: ENTRY_KIND.BLOCK, el: block, quote: quote, context: context, comment: ''}])[0];
      var entry = {where, block, quote, context, turns: []};
      asks.push(entry);
      return entry;
    }

    // The box's error line goes back to the message the box opened with.
    function restoreStanding(here) {
      here.errorLine.textContent = here.standing.text;
      here.errorLine.style.display = here.standing.display;
    }

    // Asks `question` as a new turn. With `failed`, the turn takes that one's place in the conversation.
    function start(block, question, failed) {
      var ask = entryFor(block);
      var turn = {question, id: null, state: 'working', seconds: 0, step: null, asked: Date.now()};
      if (failed) {
        var at = ask.turns.indexOf(failed);
        // A second press that reaches the button of a turn already replaced.
        if (at < 0) return;
        turn.place = failed.place || failed.asked;
        ask.turns[at] = turn;
        var row = makeRow(turn);
        changeThread(box.thread, false, function() { box.rows.get(failed).node.replaceWith(row.node); });
        box.rows.delete(failed);
        box.rows.set(turn, row);
      } else {
        ask.turns.push(turn);
      }
      restoreStanding(box);
      // A device with no hover has a screen keyboard, which would cover the answer: the box takes the focus, and its
      // Escape listener still hears the key.
      if (window.__cbcArtifactParts.deviceHovers()) box.textarea.focus();
      else box.node.focus({preventScroll: true});
      watch(turn);
      save();
      show(ask);
      preloadRenderer();
      poll(ask, turn);
    }

    // The `answered_at` of the answer that a comment on `block` takes along, or null. First the newest one that the
    // block's own box shows (`rows`). Else, inside an open question of the page, the newest one of its other passages
    // that the reader has seen or that an earlier visit kept.
    function answeredAtFor(block, rows) {
      var ask = askOf(block);
      var own = ask && ask.turns.findLast(turn => turn.state === 'done' &&
        rows.get(turn)?.slot.querySelector('.' + GLOBAL_PREFIX + '-answer'));
      if (own) return own.answered_at || null;
      var record = window.__cbcArtifactParts.pageForkRecords().find(other => other.fork.contains(block));
      if (!record) return null;
      var times = asks.filter(other => other.block && other.block !== block && record.fork.contains(other.block))
        .flatMap(other => other.turns)
        .filter(turn => turn.state === 'done' && turn.answered_at && !unseen.has(turn))
        .map(turn => turn.answered_at);
      return times.sort((a, b) => Date.parse(a) - Date.parse(b)).pop() || null;
    }

    // The question and answer of the turn answered at `answeredAt`, with the passage it was asked on, or null when the
    // tab no longer holds it.
    function exchangeAnsweredAt(answeredAt) {
      for (var ask of asks) {
        var turn = ask.turns.find(other => other.answered_at === answeredAt);
        if (turn) return {question: turn.question, answer: turn.answer, block: ask.block, quote: ask.quote};
      }
      return null;
    }

    // The button of one comment box. It sends the box's question with the passage of `block`.
    function makeAskButton(node, block, textarea, errorLine, cancel) {
      var button = element('button', GLOBAL_PREFIX + '-add', 'Ask now');
      button.type = 'button';
      var thread = element('div', GLOBAL_PREFIX + '-thread');
      holdPlace(thread);
      var here = {node, block, textarea, cancel, thread, errorLine, rows: new Map()};
      function saveText() {
        entryFor(block).draft = textarea.value;
        save();
        draftsChanged();
      }
      textarea.addEventListener('input', function() {
        if ([EMPTY_QUESTION, PICTURE_NOT_ADDED, FILE_NOT_ADDED].includes(errorLine.textContent)) restoreStanding(here);
        saveText();
      });
      textarea.addEventListener('paste', function(event) {
        var data = event.clipboardData;
        if (!data || !data.files.length || data.getData('text/plain')) return;
        var picture = Array.from(data.files).every(file => file.type.startsWith('image/'));
        setPopoverError(node, picture ? PICTURE_NOT_ADDED : FILE_NOT_ADDED);
      });
      node.clearText = function() {
        textarea.value = '';
        saveText();
      };
      function addQuote(words) {
        var quoted = '“' + words + '”';
        if (textarea.value.includes(quoted)) return;
        textarea.value += (textarea.value ? '\n' : '') + quoted + ' ';
      }
      // Words that the reader selected in an answer of this box.
      node.cbcQuote = function(words) {
        addQuote(words);
        saveText();
        textarea.focus();
        textarea.setSelectionRange(textarea.value.length, textarea.value.length);
      };
      // The box calls this once its parts are in place: its error line then holds the box's own message.
      node.cbcShowAsk = function(words) {
        here.standing = {text: errorLine.textContent, display: errorLine.style.display};
        box = here;
        window.__cbcArtifactParts.forgetNotice(block);
        var ask = askOf(block);
        textarea.value = ask && ask.draft || '';
        // Words that the box brings by itself are no text of the reader: nothing is kept until they type.
        if (words) addQuote(words);
        if (ask && ask.turns.length) show(ask);
        draftsChanged();
      };
      node.cbcAnsweredAt = function() {
        return answeredAtFor(block, here.rows);
      };
      node.cbcOnClose = function() {
        box = null;
        var ask = askOf(block);
        if (ask) showMark(ask);
        draftsChanged();
      };
      button.addEventListener('click', function() {
        var question = textarea.value.trim();
        if (!question) {
          setPopoverError(node, EMPTY_QUESTION);
          textarea.focus();
          return;
        }
        node.clearText();
        start(block, question);
      });
      return button;
    }

    function restoreLookup(lookup) {
      if (lookup.href) return {...lookup, text: 'reading ' + lookup.text};
      var text = lookup.text;
      if (/^linear [A-Z0-9]+-\d+(, [A-Z0-9]+-\d+)*$/.test(text)) return lookup;
      if (/^session dialog /.test(text)) return {text: 'reading the session’s messages'};
      if (/^(search|list|git grep) /.test(text)) return {text: 'searching the code'};
      var file = text.match(/^git (?:log|blame|show|diff) ([\w.-]+)$/);
      return {text: file ? 'reading the history of ' + file[1] : 'checking a source'};
    }

    // The page's questions: those this tab kept, then, once the page is on screen and each time its tab is visible again,
    // what the server holds. A failed read of either leaves the page with the other.
    function restoreAsks(onceShown) {
      restoreTabAsks();
      if (document.readyState !== 'complete') window.addEventListener('load', placeGone, {once: true});
      onceShown(function() {
        readServer();
        document.addEventListener('visibilitychange', function() {
          if (document.visibilityState === 'visible') readServer();
        });
      });
    }

    // The questions that this tab kept for the page: their marks, and the polls of those still working.
    function restoreTabAsks() {
      var kept;
      try {
        kept = JSON.parse(sessionStorage.getItem(STORE_KEY) || '[]');
      } catch (e) {
        return;
      }
      var rows = collectCommentableBlocks();
      var restored = new Set();
      kept.forEach(function(stored) {
        var block = rowOfPassage(stored.where, rowsHolding(stored.where.quote, rows));
        var {where, quote, context, draft, history, ...newest} = stored;
        var turns = history || [];
        // A draft on a passage with no question yet has no turn.
        if (newest.state) {
          // A tab of an older page kept one turn with no `history`, and each lookup's command.
          if (!history) {
            newest.step = null;
            if (newest.lookups) newest.lookups = newest.lookups.map(restoreLookup);
          }
          turns.push(newest);
        }
        // Two entries can now stand on one row, which holds one.
        var ask = block && askOf(block);
        if (ask) {
          ask.turns.push(...turns);
          ask.turns.sort(order);
          ask.draft = [ask.draft, draft].filter(Boolean).join('\n');
        } else {
          ask = {where, block, quote, context, draft, turns};
          asks.push(ask);
        }
        restored.add(ask);
      });
      restored.forEach(function(ask) {
        if (!ask.turns.length) return;
        show(ask);
        if (ask.turns.some(turn => turn.state !== 'failed')) preloadRenderer();
        ask.turns.forEach(function(turn) { poll(ask, turn); });
      });
      showUnadded();
    }

    window.__cbcArtifactParts.makeAskButton = makeAskButton;
    window.__cbcArtifactParts.exchangeAnsweredAt = exchangeAnsweredAt;
    window.__cbcArtifactParts.restoreAsks = restoreAsks;
    window.__cbcArtifactParts.askRows = {holdPlace, makeRow, showRow, changeThread};
  })();
}
