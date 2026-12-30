// The comment box's "Ask now": a small model reads the page and its answer stands in the box. No session takes part.
if (!framed || _hasPanelReviewMarker(window.location.hash)) {
  (function() {
    const {GLOBAL_PREFIX, artifactPath, cleanText, contextFor, setPopoverError} = window.__cbcArtifactParts;
    var PAGE_ASK_PATH = '/api/artifacts/page-ask';
    var ASK_TIMEOUT_MS = 60000;
    // Read while this script runs: the nonce that lets it add scripts under the page's policy, and the asset version.
    var ownScript = document.currentScript;
    // The chat's markdown renderer and what it needs, in load order. It escapes every tag of its input.
    var RENDERER_FILES = ['vendor/marked-15.0.12.min.js', 'vendor/highlight-11.9.0.min.js', 'js/math-scanner.js',
      'js/cjk-emphasis.js', 'js/highlight-lazy.js', 'js/markdown-renderer.js'];
    var renderer = null;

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

    function loadRenderer() {
      if (!renderer) {
        renderer = Promise.all(RENDERER_FILES.map(loadScript)).catch(function(error) {
          renderer = null;
          throw error;
        });
      }
      return renderer;
    }

    // The button of one comment box. It sends the box's question with the passage of `block`.
    function makeAskButton(node, block, textarea, errorLine) {
      var button = document.createElement('button');
      button.type = 'button';
      button.className = GLOBAL_PREFIX + '-add';
      button.textContent = 'Ask now';
      var answer = document.createElement('div');
      answer.className = GLOBAL_PREFIX + '-answer';
      var note = document.createElement('div');
      note.className = GLOBAL_PREFIX + '-answer-note';
      // The box's error line holds its own message when the box opens; a new question restores it.
      var standing = null;
      button.addEventListener('click', function() {
        var question = textarea.value.trim();
        if (!question) {
          textarea.focus();
          return;
        }
        if (standing === null) standing = {text: errorLine.textContent, display: errorLine.style.display};
        errorLine.textContent = standing.text;
        errorLine.style.display = standing.display;
        button.disabled = true;
        note.textContent = 'Reading the page...';
        node.insertBefore(note, textarea);
        var controller = new AbortController();
        var timedOut = false;
        var timer = window.setTimeout(function() {
          timedOut = true;
          controller.abort();
        }, ASK_TIMEOUT_MS);
        var abort = function() { controller.abort(); };
        window.addEventListener('pagehide', abort);
        node.cbcEndAsk = abort;
        var rendered = loadRenderer();
        var asked = fetch(PAGE_ASK_PATH, {
          method: 'POST',
          credentials: 'same-origin',
          headers: {'Content-Type': 'application/json'},
          signal: controller.signal,
          body: JSON.stringify({page: artifactPath, quote: cleanText(block, 400), context: contextFor(block),
            question: question}),
        }).then(function(response) {
          if (!response.ok) throw new Error('the server answered ' + response.status);
          return response.json();
        });
        Promise.all([asked, rendered]).then(function(results) {
          answer.innerHTML = marked.parse(fixNestedFences(results[0].answer));
          answer.scrollTop = 0;
          note.textContent = 'Answered from this page only';
          node.insertBefore(answer, note);
          textarea.classList.add(GLOBAL_PREFIX + '-answered');
        }).catch(function(error) {
          if (controller.signal.aborted && !timedOut) return;
          console.error('Ask now failed:', error);
          if (answer.parentNode) note.textContent = 'Answered from this page only';
          else note.remove();
          setPopoverError(node, (timedOut ? 'No answer within 60 seconds' : 'No answer: ' + error.message) +
            '; Ask now again, or Add it for the session.');
        }).finally(function() {
          window.clearTimeout(timer);
          window.removeEventListener('pagehide', abort);
          button.disabled = false;
        });
      });
      return button;
    }

    window.__cbcArtifactParts.makeAskButton = makeAskButton;
  })();
}
