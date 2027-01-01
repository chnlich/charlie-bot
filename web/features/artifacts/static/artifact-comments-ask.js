// The comment box's "Ask now": the server's read-only agent looks up what the answer needs, and the box shows its
// present step, then the answer and what it read. A question outlives its box and its page load: the tab keeps it
// beside the comment drafts, and a passage whose box is closed carries a mark that opens it again.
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
    // One entry per passage with a question: {where, block, question, context, quote, id, state, ...}.
    var asks = [];
    // The open box, while it shows one passage.
    var box = null;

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

    function showMark(ask) {
      if (!ask.block || !ask.state) return;
      var mark = ask.block.querySelector(':scope > .' + GLOBAL_PREFIX + '-ask-mark');
      if (box && box.block === ask.block) {
        if (mark) mark.remove();
        return;
      }
      if (!mark) {
        mark = element('button', UI_CLASS + ' ' + GLOBAL_PREFIX + '-ask-mark');
        mark.type = 'button';
        mark.addEventListener('click', function(event) {
          event.stopPropagation();
          window.__cbcArtifactParts.openPopover(ask.block);
        });
        ask.block.appendChild(mark);
      }
      // The label is drawn by the style sheet, so it adds no text to the passage that comments quote.
      var label = {working: 'Looking it up', done: 'Answer ready', failed: 'No answer'}[ask.state];
      mark.setAttribute('data-label', label);
      mark.setAttribute('aria-label', label);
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

    // The note under an answer: the seconds, then what the run read.
    function answeredNote(ask) {
      var note = element('div', GLOBAL_PREFIX + '-answer-note');
      var count = ask.lookups.length;
      var label = ask.seconds + ' s · ' + count + (count === 1 ? ' lookup' : ' lookups');
      if (!count) {
        note.textContent = label;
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
      note.append(toggle, list);
      return note;
    }

    function showInBox(ask) {
      var here = box;
      var thread = here.thread;
      if (!thread.parentNode) here.node.insertBefore(thread, here.textarea);
      var busy = ask.state === 'working';
      here.button.disabled = busy;
      if (here.current === ask && busy) {
        thread.lastChild.textContent = progress(ask);
        return;
      }
      here.current = ask;
      here.node.classList.add(GLOBAL_PREFIX + '-conversation');
      here.cancel.textContent = 'Close';
      here.textarea.placeholder = 'Ask a follow-up or add a comment';
      thread.replaceChildren();
      function progress(turn) {
        return 'Looking it up, ' + turn.seconds + ' s' + (turn.step ? ' · ' + turn.step : '');
      }
      var newest;
      (ask.history || []).concat(ask).forEach(function(turn) {
        newest = element('div', GLOBAL_PREFIX + '-question', turn.question);
        thread.appendChild(newest);
        if (turn.state === 'working') {
          thread.appendChild(element('div', GLOBAL_PREFIX + '-answer-note', progress(turn)));
        } else if (turn.state === 'failed') {
          var failure = element('div', GLOBAL_PREFIX + '-failure', 'No answer: ' + turn.error + ' ');
          var retry = element('button', GLOBAL_PREFIX + '-more', 'Retry');
          retry.type = 'button';
          retry.disabled = busy;
          retry.onclick = function() { start(here.block, turn.question); };
          failure.appendChild(retry);
          thread.appendChild(failure);
        } else {
          var slot = element('div', '');
          thread.appendChild(slot);
          loadRenderer().then(function() {
            if (!slot.isConnected) return;
            var answer = element('div', GLOBAL_PREFIX + '-answer');
            answer.appendChild(answerNodes(turn.answer));
            slot.append(answer, answeredNote(turn));
            scroll();
          }).catch(function(error) {
            if (slot.isConnected) setPopoverError(here.node, 'No answer: ' + error.message + '; reload the page.');
          });
        }
      });
      function scroll() {
        thread.scrollTop = newest.offsetTop;
      }
      scroll();
    }

    function show(ask) {
      if (box && box.block === ask.block) showInBox(ask);
      showMark(ask);
    }

    function end(ask, fields) {
      Object.assign(ask, fields);
      save();
      show(ask);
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

    // One step of a working question: start it when the server holds none, else read it. A server that no longer
    // knows the id (a release switch) gets the question once more.
    function poll(ask) {
      if (asks.indexOf(ask) === -1 || ask.state !== 'working') return;
      var again = function() { window.setTimeout(function() { poll(ask); }, POLL_MS); };
      var step = ask.id
        ? call(PAGE_ASK_PATH + '/' + encodeURIComponent(ask.id)).then(function(body) {
          Object.assign(ask, body);
          if (ask.state === 'working') again();
          save();
          show(ask);
        })
        : call(PAGE_ASK_PATH, {
          method: 'POST',
          headers: {'Content-Type': 'application/json'},
          body: JSON.stringify({page: artifactPath, quote: ask.quote, context: ask.context, question: ask.question,
            earlier: (ask.history || []).filter(turn => turn.state === 'done').slice(-32)
              .map(({question, answer}) => ({question, answer}))}),
        }).then(function(body) {
          ask.id = body.id;
          save();
          poll(ask);
        });
      step.catch(function(error) {
        if (asks.indexOf(ask) === -1) return;
        if (error.status === 404 && ask.id && !ask.resent) {
          ask.id = null;
          ask.resent = true;
          save();
          poll(ask);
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

    // The questions that this tab kept for the page: their marks, and the polls of those still working.
    function restoreAsks() {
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
