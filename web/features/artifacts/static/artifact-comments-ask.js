// The comment box's "Ask now": the server's read-only agent looks up what the answer needs, and the box shows its
// present step and the newest text it has written, then the answer and what it read. A question outlives its box and its page load: the tab keeps it
// beside the comment drafts, the server keeps each answer for every tab and device, and a passage whose box is closed
// carries a mark that opens it again. An answer that arrives out of sight goes to artifact-comments-notice.js.
if (!framed || _hasPanelReviewMarker(window.location.hash)) {
  (function() {
    const {GLOBAL_PREFIX, UI_CLASS, artifactPath, cleanText, contextFor, setPopoverError, ENTRY_KIND,
      serializeDraft, rowForDraft, collectCommentableBlocks} = window.__cbcArtifactParts;
    var PAGE_ASK_PATH = '/api/artifacts/page-ask';
    var STORE_KEY = 'cbc-ask:' + artifactPath;
    var POLL_MS = 1000;
    // How long past the run's own 5 minutes the page keeps trying to reach the server.
    var GIVE_UP_MS = 6 * 60 * 1000;

    // Read while this script runs: the nonce that lets it add scripts under the page's policy, and the asset version.
    var ownScript = document.currentScript;
    // The chat's markdown renderer and what it needs, in load order. It escapes every tag of its input.
    var RENDERER_FILES = ['vendor/marked-15.0.12.min.js', 'vendor/highlight-11.9.0.min.js', 'js/math-scanner.js',
      'js/cjk-emphasis.js', 'js/highlight-lazy.js', 'js/markdown-renderer.js'];
    var renderer = null;
    // The fields of one question and its end. An entry holds its newest turn in them and the older ones in `history`.
    // `answered_at` is the time of the server's record of an answer, and tells a turn apart from another.
    // `so_far` is the text of a working question. The tab does not keep it: a read of the question brings it.
    var TURN_FIELDS = ['question', 'id', 'state', 'seconds', 'step', 'so_far', 'asked', 'answer', 'lookups', 'error',
      'answered_at', 'resent'];
    // One entry per passage with a question: {where, block, question, context, quote, id, state, ...}.
    var asks = [];
    // The open box, while it shows one passage.
    var box = null;
    // The questions whose run this page load saw going. Only their answers give a notice.
    var watched = new WeakSet();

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
      if (!renderer) renderer = Promise.all(RENDERER_FILES.map(loadScript));
      return renderer;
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

    function save() {
      var kept = asks.filter(ask => ask.state || ask.draft).map(function(ask) {
        var entry = Object.assign({}, ask);
        delete entry.block;
        delete entry.so_far;
        return entry;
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

    function showMark(ask) {
      if (!ask.block || !ask.state) return;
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
      var label = {working: 'Looking it up', done: 'Answer ready', failed: 'No answer'}[ask.state];
      mark.setAttribute('data-label', label);
      mark.firstChild.setAttribute('data-label', label);
      var {setIcon} = window.__cbcArtifactParts;
      if (ask.state === 'working') setIcon(mark.firstChild, 'more', 12);
      else setIcon(mark.firstChild, ask.state === 'done' ? 'done' : 'waiting-on-you', 12);
      mark.setAttribute('aria-label', label);
      if (mark.parentNode !== ask.block) ask.block.appendChild(mark);
      window.__cbcArtifactParts.scheduleMarks();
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
      return holder.content;
    }

    // The note under an answer: the seconds, what the run read, and for an answer the server kept, its day.
    function answeredNote(ask) {
      var note = element('div', GLOBAL_PREFIX + '-answer-note');
      var count = ask.lookups.length;
      var label = ask.seconds + ' s · ' + count + (count === 1 ? ' lookup' : ' lookups');
      var day = ask.answered_at ? ' · ' + new Date(ask.answered_at).toLocaleDateString('en-US',
        {year: 'numeric', month: 'short', day: 'numeric'}) : '';
      if (!count) {
        note.textContent = label + day;
        return note;
      }
      var toggle = element('button', GLOBAL_PREFIX + '-more', label);
      toggle.type = 'button';
      var {makeIconSlot, setIcon} = window.__cbcArtifactParts;
      var icon = makeIconSlot();
      toggle.appendChild(icon);
      setIcon(icon, 'disclosure', 12);
      var list = element('div', '');
      list.style.display = 'none';
      toggle.setAttribute('aria-expanded', 'false');
      toggle.onclick = function() {
        var open = list.style.display === 'none';
        list.style.display = open ? 'block' : 'none';
        toggle.setAttribute('aria-expanded', String(open));
        setIcon(icon, open ? 'disclosure-open' : 'disclosure', 12);
      };
      ask.lookups.forEach(function(lookup) {
        var row = element('div', '');
        var item = element(lookup.href ? 'a' : 'span', '', lookup.text);
        if (lookup.href) {
          item.href = lookup.href;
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
      return (turn.so_far ? 'So far, still checking, ' : 'Looking it up, ') + turn.seconds + ' s' +
        (turn.step ? ' · ' + turn.step : '');
    }

    function answerBlock(markdown) {
      var answer = element('div', GLOBAL_PREFIX + '-answer');
      answer.appendChild(answerNodes(markdown));
      return answer;
    }

    function scrollToQuestion(thread, question) {
      thread.style.paddingBottom = '';
      thread.scrollTop = question.offsetTop;
      thread.cbcKeepPlace();
    }

    // Changes the working turn under its question. A thread that shows the question where the box put it stays there; a
    // reader who scrolled keeps the scroll position, over blank room when the turn became shorter.
    function changeTurn(thread, question, change) {
      var top = thread.scrollTop;
      var put = Math.min(question.offsetTop, thread.scrollHeight - thread.clientHeight);
      change();
      if (Math.abs(top - put) <= 1) return scrollToQuestion(thread, question);
      thread.style.paddingBottom = '';
      thread.scrollTop = top;
      if (top - thread.scrollTop >= 1) {
        thread.style.paddingBottom = (top - thread.scrollTop) + 'px';
        thread.scrollTop = top;
      }
      thread.cbcKeepPlace();
    }

    // Draws a finished turn in `slot`; `drawn` changes the thread with it.
    function drawEnd(here, slot, turn, drawn) {
      if (turn.state === 'failed') {
        var failure = element('div', GLOBAL_PREFIX + '-failure', 'No answer: ' + turn.error + ' ');
        var retry = element('button', GLOBAL_PREFIX + '-more', 'Retry');
        retry.type = 'button';
        retry.disabled = here.button.disabled;
        retry.onclick = function() { start(here.block, turn.question); };
        failure.appendChild(retry);
        drawn(function() { slot.replaceChildren(failure); });
        return;
      }
      loadRenderer().then(function() {
        if (!slot.isConnected) return;
        drawn(function() { slot.replaceChildren(answerBlock(turn.answer), answeredNote(turn)); });
      }).catch(function(error) {
        if (slot.isConnected) setPopoverError(here.node, 'No answer: ' + error.message + '; reload the page.');
      });
    }

    // Brings the working turn that the thread shows up to `ask`: its line, a new text, or its end.
    function showLive(here, ask) {
      var live = here.live;
      var change = function(apply) { changeTurn(here.thread, live.question, apply); };
      if (ask.state !== 'working') {
        here.live = null;
        here.thread.querySelectorAll('.' + GLOBAL_PREFIX + '-failure button').forEach(function(retry) {
          retry.disabled = false;
        });
        drawEnd(here, live.slot, ask, function(apply) {
          change(function() {
            apply();
            live.line.remove();
          });
        });
        return;
      }
      live.line.textContent = progress(ask);
      var text = ask.so_far;
      if (text === live.text) return;
      live.text = text;
      if (!text) {
        change(function() { live.slot.replaceChildren(); });
        return;
      }
      // A renderer that did not load is reported with the answer.
      loadRenderer().then(function() {
        if (live.slot.isConnected && here.live === live && live.text === text) {
          change(function() { live.slot.replaceChildren(answerBlock(text)); });
        }
      }).catch(function() {});
    }

    function showInBox(ask) {
      var here = box;
      var thread = here.thread;
      if (!thread.parentNode) here.node.insertBefore(thread, here.textarea);
      var busy = ask.state === 'working';
      here.button.disabled = busy;
      var earlier = ask.history || [];
      if (here.live && here.live.ask === ask && here.live.earlier === earlier.length) {
        showLive(here, ask);
        return;
      }
      here.live = null;
      here.node.classList.add(GLOBAL_PREFIX + '-conversation');
      here.cancel.textContent = 'Close';
      here.textarea.placeholder = 'Ask a follow-up or add a comment';
      thread.replaceChildren();
      var newest;
      var scroll = function() { scrollToQuestion(thread, newest); };
      earlier.concat(ask).forEach(function(turn) {
        newest = element('div', GLOBAL_PREFIX + '-question', turn.question);
        var slot = element('div', '');
        thread.append(newest, slot);
        if (turn.state === 'working') {
          var line = element('div', GLOBAL_PREFIX + '-answer-note ' + GLOBAL_PREFIX + '-progress');
          thread.appendChild(line);
          here.live = {ask, earlier: earlier.length, question: newest, slot, line};
        } else {
          drawEnd(here, slot, turn, function(apply) {
            apply();
            scroll();
          });
        }
      });
      scroll();
      if (here.live) showLive(here, ask);
    }

    function show(ask) {
      if (box && box.block === ask.block) showInBox(ask);
      showMark(ask);
    }

    // `ask` has just ended. An open box on its passage shows the end itself.
    function arrived(ask) {
      if (!watched.has(ask) || (box && box.block === ask.block)) return;
      window.__cbcArtifactParts.noticeAnswer(ask.block, ask.state === 'failed');
    }

    function watch(ask) {
      watched.add(ask);
      window.__cbcArtifactParts.expectAnswer();
    }

    function end(ask, fields) {
      delete ask.so_far;
      Object.assign(ask, fields);
      save();
      show(ask);
      arrived(ask);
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

    // The page's kept answers, in the order they were written.
    function fetchRecords() {
      return call(PAGE_ASK_PATH + '?page=' + encodeURIComponent(artifactPath)).then(function(body) {
        return body.records;
      });
    }

    function keptTurn(record) {
      var {question, answer, seconds, lookups, answered_at} = record;
      return {question, answer, seconds, lookups, answered_at, state: 'done',
        asked: Date.parse(answered_at) - seconds * 1000};
    }

    // Puts kept turns into an entry's conversation, oldest first, each once. A working question stays the newest.
    function adopt(ask, kept) {
      var turns = (ask.history || []).slice();
      var working = ask.state === 'working';
      if (ask.state && !working) {
        turns.push(Object.fromEntries(TURN_FIELDS.filter(field => field in ask).map(field => [field, ask[field]])));
      }
      var times = new Set(kept.map(turn => turn.answered_at));
      turns = turns.filter(turn => !times.has(turn.answered_at)).concat(kept).sort((a, b) => a.asked - b.asked);
      if (!working) {
        TURN_FIELDS.forEach(function(field) { delete ask[field]; });
        Object.assign(ask, turns.pop());
      }
      ask.history = turns;
    }

    // The kept answer to the working question of `ask`, when the server wrote it before it forgot the question. The
    // minute covers a browser clock that runs ahead of the server's.
    function keptAnswerOf(ask, records, earlier) {
      return records.find(function(record) {
        return record.quote === ask.where.quote && record.before === ask.where.before &&
          record.occurrence === ask.where.occurrence && record.question === ask.question &&
          !earlier.has(record.answered_at) && Date.parse(record.answered_at) >= ask.asked - 60000;
      });
    }

    // The marks and conversations of the answers that the server keeps for the page. A passage that the page no longer
    // holds takes none.
    function showKept(records) {
      if (!records.length) return;
      var rows = collectCommentableBlocks();
      // A page can hold many rows and many records: each row's text is read once, and each passage is placed once.
      var byQuote = new Map();
      rows.forEach(function(row) {
        var quote = cleanText(row, 400);
        if (!byQuote.has(quote)) byQuote.set(quote, []);
        byQuote.get(quote).push(row);
      });
      var placed = new Map();
      var byBlock = new Map();
      records.forEach(function(record) {
        var key = JSON.stringify([record.quote, record.before, record.occurrence]);
        if (!placed.has(key)) placed.set(key, rowForDraft(record, byQuote.get(record.quote) || []));
        var block = placed.get(key);
        if (!block) return;
        if (!byBlock.has(block)) byBlock.set(block, []);
        byBlock.get(block).push(record);
      });
      byBlock.forEach(function(own, block) {
        var ask = askOf(block);
        if (!ask) {
          var {quote, context, before, occurrence} = own[0];
          ask = {where: {quote, context, before, occurrence}, block, quote, context, history: []};
          asks.push(ask);
        }
        adopt(ask, own.map(keptTurn));
        if (box && box.block === block) box.live = null;
        show(ask);
      });
      if (byBlock.size) preloadRenderer();
    }

    // One step of a working question: start it when the server holds none, else read it. A server that no longer
    // knows the id (a release switch) gets the question once more.
    // Capture earlier answers before the page load can merge the pending answer into history.
    function poll(ask, earlier = new Set(ask.history.map(turn => turn.answered_at))) {
      if (asks.indexOf(ask) === -1 || ask.state !== 'working') return;
      var again = function() { window.setTimeout(function() { poll(ask, earlier); }, POLL_MS); };
      var step = ask.id
        ? call(PAGE_ASK_PATH + '/' + encodeURIComponent(ask.id)).then(function(body) {
          // A reply with no `so_far` takes the text away.
          delete ask.so_far;
          Object.assign(ask, body);
          // The page's records may have brought this answer in first.
          if (ask.answered_at) ask.history = ask.history.filter(turn => turn.answered_at !== ask.answered_at);
          if (ask.state === 'working') {
            watch(ask);
            again();
          }
          save();
          show(ask);
          if (ask.state !== 'working') arrived(ask);
        })
        : call(PAGE_ASK_PATH, {
          method: 'POST',
          headers: {'Content-Type': 'application/json'},
          body: JSON.stringify({page: artifactPath, quote: ask.quote, context: ask.context, question: ask.question,
            before: ask.where.before, occurrence: ask.where.occurrence,
            earlier: (ask.history || []).filter(turn => turn.state === 'done').slice(-32)
              .map(({question, answer}) => ({question, answer}))}),
        }).then(function(body) {
          ask.id = body.id;
          save();
          poll(ask, earlier);
        });
      step.catch(function(error) {
        if (asks.indexOf(ask) === -1) return;
        if (error.status === 404 && ask.id && !ask.resent) {
          fetchRecords().catch(function(failure) {
            console.error('Ask now could not read the kept answers:', failure);
            return [];
          }).then(function(records) {
            var record = keptAnswerOf(ask, records, earlier);
            if (record) {
              TURN_FIELDS.forEach(function(field) { delete ask[field]; });
              adopt(ask, [keptTurn(record)]);
            } else {
              delete ask.so_far;
              ask.id = null;
              ask.resent = true;
              watch(ask);
              poll(ask);
            }
            save();
            show(ask);
            if (ask.state !== 'working') arrived(ask);
          });
          return;
        }
        // No status, or a gateway's: the server is restarting or unreachable.
        var away = !error.status || error.status === 502 || error.status === 503 || error.status === 504;
        if (away && Date.now() - ask.asked < GIVE_UP_MS) {
          again();
          return;
        }
        console.error('Ask now failed:', error);
        end(ask, {state: 'failed', error: away ? 'the server could not be reached' : error.message});
      });
    }

    function entryFor(block) {
      var existing = askOf(block);
      if (existing) return existing;
      var context = contextFor(block);
      var quote = cleanText(block, 400);
      var where = serializeDraft([{kind: ENTRY_KIND.BLOCK, el: block, quote: quote, context: context, comment: ''}])[0];
      var entry = {where, block, quote, context, history: []};
      asks.push(entry);
      return entry;
    }

    function start(block, question) {
      var previous = entryFor(block);
      if (previous.state === 'working') return;
      var {where, quote, context, draft, history = [], ...turn} = previous;
      delete turn.block;
      if (turn.state) history.push(turn);
      var ask = {where, block, quote, context, draft, history, question, id: null,
        state: 'working', seconds: 0, step: null, asked: Date.now()};
      asks[asks.indexOf(previous)] = ask;
      box.errorLine.textContent = box.standing.text;
      box.errorLine.style.display = box.standing.display;
      box.textarea.focus();
      watch(ask);
      save();
      show(ask);
      preloadRenderer();
      poll(ask);
    }

    // The button of one comment box. It sends the box's question with the passage of `block`.
    function makeAskButton(node, block, textarea, errorLine, cancel) {
      var button = element('button', GLOBAL_PREFIX + '-add', 'Ask now');
      button.type = 'button';
      var thread = element('div', GLOBAL_PREFIX + '-thread');
      holdPlace(thread);
      var here = {node, block, textarea, button, cancel, thread, errorLine};
      function saveText() {
        entryFor(block).draft = textarea.value;
        save();
      }
      textarea.addEventListener('input', saveText);
      node.clearText = function() {
        textarea.value = '';
        saveText();
      };
      // The box calls this once its parts are in place: its error line then holds the box's own message.
      node.cbcShowAsk = function(words) {
        here.standing = {text: errorLine.textContent, display: errorLine.style.display};
        box = here;
        window.__cbcArtifactParts.forgetNotice(block);
        var ask = askOf(block);
        textarea.value = ask && ask.draft || '';
        var quoted = '“' + words + '”';
        if (words && !textarea.value.includes(quoted)) {
          textarea.value += (textarea.value ? '\n' : '') + quoted + ' ';
          saveText();
        }
        if (ask && ask.state) show(ask);
      };
      node.cbcOnClose = function() {
        box = null;
        var ask = askOf(block);
        if (ask) showMark(ask);
      };
      button.addEventListener('click', function() {
        var question = textarea.value.trim();
        if (!question) {
          setPopoverError(node, 'Type a question, then Ask now.');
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

    // The page's questions: those this tab kept, then, once the page is on screen, the answers the server keeps. A
    // failed read of either leaves the page with the other.
    function restoreAsks(onceShown) {
      restoreTabAsks();
      onceShown(function() {
        fetchRecords().then(showKept).catch(function(error) {
          console.error('Ask now could not show the kept answers:', error);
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
      kept.forEach(function(ask) {
        ask.block = rowForDraft(ask.where, rows);
        if (!ask.block) return;
        // A draft on a passage with no question yet: nothing to mark or poll.
        if (!ask.state) {
          asks.push(ask);
          return;
        }
        if (!ask.history) {
          ask.history = [];
          ask.step = null;
          if (ask.lookups) ask.lookups = ask.lookups.map(restoreLookup);
        }
        asks.push(ask);
        showMark(ask);
        if (ask.state && ask.state !== 'failed') preloadRenderer();
        poll(ask);
      });
    }

    window.__cbcArtifactParts.makeAskButton = makeAskButton;
    window.__cbcArtifactParts.restoreAsks = restoreAsks;
  })();
}
