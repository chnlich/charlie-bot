// The comment box's "Ask now": the server's read-only agent looks up what the answer needs, and the box shows its
// present step, then the answer and what it read. A question outlives its box and its page load: the tab keeps it
// beside the comment drafts, and a passage whose box is closed carries a mark that opens it again.
if (!framed || _hasPanelReviewMarker(window.location.hash)) {
  (function() {
    const {GLOBAL_PREFIX, UI_CLASS, artifactPath, cleanText, contextFor, setPopoverError, commentState, ENTRY_KIND,
      serializeDraft, rowForDraft, collectCommentableBlocks, closePopover} = window.__cbcArtifactParts;
    var PAGE_ASK_PATH = '/api/artifacts/page-ask';
    var STORE_KEY = 'cbc-ask:' + artifactPath;
    var POLL_MS = 1000;
    // How long past the run's own 5 minutes the page keeps trying to reach the server.
    var GIVE_UP_MS = 6 * 60 * 1000;
    var LOOKUPS_SHOWN = 3;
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
      var kept = asks.map(function(ask) {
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
      if (!ask.block) return;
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
      var add = function(text) { note.appendChild(document.createTextNode(text)); };
      if (ask.lookups.length === 0) {
        add(ask.seconds + ' s · answered from this page alone');
        return note;
      }
      add(ask.seconds + ' s · read this page');
      var rest = element('span', '');
      // Not `hidden`: the layer's `all:revert` rule drops it.
      rest.style.display = 'none';
      ask.lookups.forEach(function(lookup, index) {
        var into = index < LOOKUPS_SHOWN ? note : rest;
        into.appendChild(document.createTextNode(', '));
        if (!lookup.href) {
          into.appendChild(document.createTextNode(lookup.text));
          return;
        }
        var link = element('a', '', lookup.text);
        link.href = lookup.href;
        link.target = '_blank';
        link.rel = 'noopener noreferrer';
        into.appendChild(link);
      });
      if (ask.lookups.length > LOOKUPS_SHOWN) {
        var more = element('button', GLOBAL_PREFIX + '-more', '+' + (ask.lookups.length - LOOKUPS_SHOWN) + ' more');
        more.type = 'button';
        more.addEventListener('click', function() {
          rest.style.display = '';
          more.remove();
        });
        add(' ');
        note.appendChild(more);
        note.appendChild(rest);
      }
      return note;
    }

    function clearAnswer() {
      box.node.querySelectorAll('.' + GLOBAL_PREFIX + '-answer,.' + GLOBAL_PREFIX + '-answer-note')
        .forEach(function(node) { node.remove(); });
      box.textarea.classList.remove(GLOBAL_PREFIX + '-answered');
      box.errorLine.textContent = box.standing.text;
      box.errorLine.style.display = box.standing.display;
      box.button.disabled = false;
    }

    function showInBox(ask) {
      if (ask.state === 'working') {
        var working = box.node.querySelector('.' + GLOBAL_PREFIX + '-answer-note');
        if (!working || box.node.querySelector('.' + GLOBAL_PREFIX + '-answer')) {
          clearAnswer();
          working = element('div', GLOBAL_PREFIX + '-answer-note');
          box.node.insertBefore(working, box.textarea);
        }
        working.textContent = 'Looking it up, ' + ask.seconds + ' s' + (ask.step ? ' · ' + ask.step : '');
        box.button.disabled = true;
        return;
      }
      clearAnswer();
      if (ask.state === 'failed') {
        setPopoverError(box.node, 'No answer: ' + ask.error + '; Ask now again, or Add it for the session.');
        return;
      }
      var shown = box;
      loadRenderer().then(function() {
        if (box !== shown || askOf(shown.block) !== ask || ask.state !== 'done') return;
        var answer = element('div', GLOBAL_PREFIX + '-answer');
        answer.appendChild(answerNodes(ask.answer));
        shown.node.insertBefore(answer, shown.textarea);
        shown.node.insertBefore(answeredNote(ask), shown.textarea);
        shown.textarea.classList.add(GLOBAL_PREFIX + '-answered');
      }).catch(function(error) {
        console.error('Ask now could not show the answer:', error);
        if (box === shown) setPopoverError(shown.node, 'No answer: ' + error.message + '; reload the page.');
      });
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
          body: JSON.stringify({page: artifactPath, quote: ask.quote, context: ask.context, question: ask.question}),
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

    function start(block, question) {
      var previous = askOf(block);
      if (previous) asks.splice(asks.indexOf(previous), 1);
      var context = contextFor(block);
      var quote = cleanText(block, 400);
      var where = serializeDraft([{kind: ENTRY_KIND.BLOCK, el: block, quote: quote, context: context, comment: ''}])[0];
      var ask = {where: where, block: block, question: question, quote: quote, context: context, id: null,
        state: 'working', seconds: 0, step: null, asked: Date.now()};
      asks.push(ask);
      save();
      show(ask);
      preloadRenderer();
      poll(ask);
    }

    // The button of one comment box. It sends the box's question with the passage of `block`.
    function makeAskButton(node, block, textarea, errorLine) {
      var button = element('button', GLOBAL_PREFIX + '-add', 'Ask now');
      button.type = 'button';
      var here = {node: node, block: block, textarea: textarea, errorLine: errorLine, button: button, standing: null};
      // The box calls this once its parts are in place: its error line then holds the box's own message.
      node.cbcShowAsk = function() {
        here.standing = {text: errorLine.textContent, display: errorLine.style.display};
        box = here;
        var ask = askOf(block);
        if (!ask) return;
        textarea.value = ask.question;
        show(ask);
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
        start(block, question);
      });
      return button;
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
        asks.push(ask);
        showMark(ask);
        if (ask.state !== 'failed') preloadRenderer();
        poll(ask);
      });
    }

    window.__cbcArtifactParts.makeAskButton = makeAskButton;
    window.__cbcArtifactParts.restoreAsks = restoreAsks;
  })();
}
