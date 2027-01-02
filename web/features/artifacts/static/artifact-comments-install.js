if (!framed || _hasPanelReviewMarker(window.location.hash)) {
  (function() {
    const {
      resolveSessionId, buildBatchMessage, resolveEntryDraft, buildTrayItem, findBlock, draftKey,
      serializeDraft, deserializeDraft, saveDraft, loadDraft, clearDraft, stackCards, fitColumn, GUTTER_GAP,
      reanchorPending, installStyles, installShortcuts, isLayerNode, cancelHide, commentState, setHovered,
      scheduleHide, isInteractiveElement, hasActiveTextSelection, openPopover, positionTrigger, scheduleReflow,
      scheduleTrayMode, artifactPath, GLOBAL_PREFIX, makeIconSlot, refreshTray, restPicksAsRecommended,
      resetPending, sendBatch, injectInDock, UI_CLASS, togglePick, NOT_A_QUESTION_LABEL, pageChanged,
      NOT_A_QUESTION_REC_LABEL, toggleNotAQuestion, PICK_PAGE_PATTERN, pageForkRecords, layoutColumn,
      applyStoredAnswers, restoreAsks, whenSized
    } = window.__cbcArtifactParts;
    // A button with an optional leading icon slot. The label sits in its own span, so the button's text is the label.
    function makeButton(label, onClick, className, leading) {
      var button = document.createElement('button');
      button.type = 'button';
      button.className = className;
      if (leading) button.appendChild(leading);
      var text = document.createElement('span');
      text.textContent = label;
      button.appendChild(text);
      button.addEventListener('click', onClick);
      return button;
    }
    function installBatchTray() {
      commentState.pending = loadDraft(artifactPath);
      whenSized(function() {
        reanchorPending();
        refreshTray();
      });
      var container = document.createElement('div');
      container.className = GLOBAL_PREFIX + '-tray';

      var header = document.createElement('div');
      header.className = GLOBAL_PREFIX + '-tray-header';
      container.appendChild(header);

      // The bottom sheet's Show list / Hide list control: the folded tray shows one line, and this opens the list.
      var expandBtn = document.createElement('button');
      expandBtn.type = 'button';
      expandBtn.className = GLOBAL_PREFIX + '-tray-expand';
      expandBtn.title = 'Show or hide the pending list';
      var expandIcon = makeIconSlot();
      var expandText = document.createElement('span');
      expandBtn.appendChild(expandIcon);
      expandBtn.appendChild(expandText);
      expandBtn.addEventListener('click', function() {
        commentState.trayListExpanded = !commentState.trayListExpanded;
        refreshTray();
      });
      container.appendChild(expandBtn);

      // The question count of a page with questions: how many still have no pick, and the action that picks
      // each of them as recommended.
      var pickRow = document.createElement('div');
      pickRow.className = GLOBAL_PREFIX + '-tray-picks';
      var pickLabelNode = document.createElement('span');
      pickLabelNode.className = GLOBAL_PREFIX + '-tray-picks-label';
      var restBtn = makeButton('Rest as recommended', restPicksAsRecommended, GLOBAL_PREFIX + '-tray-action', null);
      pickRow.appendChild(pickLabelNode);
      pickRow.appendChild(restBtn);
      container.appendChild(pickRow);

      var list = document.createElement('div');
      list.className = GLOBAL_PREFIX + '-tray-list';
      container.appendChild(list);

      var status = document.createElement('div');
      status.className = GLOBAL_PREFIX + '-tray-status';
      status.style.display = 'none';
      container.appendChild(status);

      var actions = document.createElement('div');
      actions.className = GLOBAL_PREFIX + '-tray-actions';
      var clearBtn = document.createElement('button');
      clearBtn.type = 'button';
      clearBtn.textContent = 'Clear';
      clearBtn.className = GLOBAL_PREFIX + '-tray-action ' + GLOBAL_PREFIX + '-tray-clear';
      clearBtn.addEventListener('click', resetPending);
      var sendBtn = document.createElement('button');
      sendBtn.type = 'button';
      sendBtn.textContent = 'Send';
      sendBtn.className = GLOBAL_PREFIX + '-tray-send';
      sendBtn.addEventListener('click', sendBatch);
      actions.appendChild(clearBtn);
      actions.appendChild(sendBtn);
      container.appendChild(actions);

      injectInDock(container);
      commentState.tray = container;
      commentState.trayHeader = header;
      commentState.trayPickRow = pickRow;
      commentState.trayPickLabel = pickLabelNode;
      commentState.trayRestButton = restBtn;
      commentState.trayExpandButton = expandBtn;
      commentState.trayExpandIcon = expandIcon;
      commentState.trayExpandText = expandText;
      commentState.trayList = list;
      commentState.traySendBtn = sendBtn;
      commentState.trayClearBtn = clearBtn;
      commentState.trayStatus = status;

      refreshTray();
      // The page's own scripts can rewrite its text after this script has run. The drafts
      // still unattached get a second look once the page has finished loading.
      window.addEventListener('load', function() {
        reanchorPending();
        refreshTray();
      });
    }
    // The not-a-question button, last in the row: its label, then the recommended option's button
    // label. The recommendation exists on every pickable question — the page checker refuses a fork
    // whose p.rec quotes no option name — so a question without one never reaches this button.
    function installNotAQuestionButton(record, row) {
      var mark = makeIconSlot();
      var button = document.createElement('button');
      button.type = 'button';
      button.className = GLOBAL_PREFIX + '-pick ' + GLOBAL_PREFIX + '-pick-naq';
      var label = document.createElement('span');
      label.textContent = NOT_A_QUESTION_LABEL;
      var rec = document.createElement('span');
      rec.className = GLOBAL_PREFIX + '-pick-naq-rec';
      rec.textContent = NOT_A_QUESTION_REC_LABEL + record.options[record.rec].name;
      button.appendChild(mark);
      button.appendChild(label);
      button.appendChild(rec);
      button.addEventListener('click', function() { toggleNotAQuestion(record); });
      record.naq = {button: button, mark: mark};
      row.appendChild(button);
    }
    // One row of buttons under the question's option lines. The row carries the layer marker, so the
    // comment layer neither quotes it nor anchors a comment to it.
    function installPickRow(record) {
      var row = document.createElement('div');
      row.className = GLOBAL_PREFIX + '-picks';
      row.classList.add(UI_CLASS);
      record.options.forEach(function(option, index) {
        option.mark = makeIconSlot();
        var button = makeButton(option.name, function() { togglePick(record, index); }, GLOBAL_PREFIX + '-pick',
          option.mark);
        option.button = button;
        row.appendChild(button);
      });
      if (record.rec !== -1) installNotAQuestionButton(record, row);
      var last = record.options[record.options.length - 1].line;
      var anchor = last.parentElement === record.fork ? last : last.parentElement;
      anchor.parentNode.insertBefore(row, anchor.nextSibling);
      record.row = row;
    }
    function installPicks() {
      if (!PICK_PAGE_PATTERN.test(artifactPath)) return;
      commentState.picks = pageForkRecords();
      commentState.picks.forEach(installPickRow);
      if (commentState.picks.length > 0) onceShown(loadStoredAnswers);
    }
    // Runs `load` when the page first comes on screen. The Plans panel loads a plan page while its tab is hidden, so a
    // page reads what the server holds for it only then. An observer's first report says whether the root is on screen
    // now, so only an intersecting one counts. A page that comes on screen offline stays as loaded and reads once
    // online.
    function onceShown(load) {
      var observer = new IntersectionObserver(function(entries) {
        if (!entries.some(function(entry) { return entry.isIntersecting; })) return;
        observer.disconnect();
        if (navigator.onLine) load();
        else window.addEventListener('online', load, {once: true});
      });
      observer.observe(document.documentElement);
    }
    // The server serves the page without the answers it holds, so their read of the chat logs never delays the page.
    function loadStoredAnswers() {
      // A read answered within this wait shows no line, so a quick read does not flicker (the Status view's wait).
      var lineTimer = setTimeout(function() {
        commentState.answersLookupDue = true;
        refreshTray();
      }, 400);
      function endLookup() {
        clearTimeout(lineTimer);
        commentState.answersLookupDue = false;
      }
      fetch('/api/artifacts/page-answers?page=' + encodeURIComponent(artifactPath)).then(function(response) {
        if (!response.ok) throw new Error('the server answered ' + response.status);
        return response.json();
      }).then(function(body) {
        endLookup();
        applyStoredAnswers(body.answers);
        refreshTray();
      }).catch(function(error) {
        console.error('Stored page answers not loaded:', error);
        endLookup();
        commentState.trayNotice = {text: 'Answers sent earlier are not shown: ' + error.message + '.', error: true};
        refreshTray();
      });
    }
    // The strip at the top of a page whose own scripts the server's policy stops: it links the isolated view, which
    // runs them with no comments. It stands outside body, the box the layer scrolls, so comments neither quote it nor
    // anchor to it, and its height comes off the body's.
    function installScriptsOffLine() {
      var line = document.createElement('div');
      line.className = UI_CLASS + ' ' + GLOBAL_PREFIX + '-scripts-off';
      line.appendChild(document.createTextNode('This page has buttons or charts that do not work in this view. '));
      var url = new URL(window.location.href);
      url.searchParams.set('scripts', 'isolated');
      url.hash = '';
      var link = document.createElement('a');
      link.href = url.href;
      link.target = '_blank';
      link.rel = 'noopener';
      link.textContent = 'Open the working copy';
      line.appendChild(link);
      line.appendChild(document.createTextNode(' (you cannot comment there)'));
      document.documentElement.insertBefore(line, document.body);
      var measure = function() {
        document.documentElement.style.setProperty('--cbc-line-h', line.offsetHeight + 'px');
      };
      measure();
      window.addEventListener('resize', measure);
    }
    function reposition() {
      layoutColumn();
      if (commentState.hovered && !commentState.popover) positionTrigger(commentState.hovered);
    }
    function installListeners() {
      document.addEventListener('mouseover', function(event) {
        if (isLayerNode(event.target)) {
          cancelHide();
          return;
        }
        if (commentState.popover) return;
        var block = findBlock(event.target);
        if (block) {
          cancelHide();
          setHovered(block);
        }
      });
      document.addEventListener('mouseout', function(event) {
        if (commentState.popover) return;
        var related = event.relatedTarget;
        if (isLayerNode(related)) {
          cancelHide();
          return;
        }
        if (commentState.hovered && (!related || !commentState.hovered.contains(related))) scheduleHide();
      });
      document.addEventListener('click', function(event) {
        if (isLayerNode(event.target) || isInteractiveElement(event.target) || hasActiveTextSelection()) return;
        var block = findBlock(event.target);
        if (block) openPopover(block);
      });
      document.addEventListener('mousemove', function() {
        if (commentState.hovered && !commentState.popover) positionTrigger(commentState.hovered);
      });
      window.addEventListener('scroll', reposition, true);
      document.body.addEventListener('scroll', window.__cbcArtifactParts.notePassageSeen);
      window.addEventListener('resize', reposition);
      window.addEventListener('resize', scheduleReflow);
      window.addEventListener('resize', scheduleTrayMode);
      document.addEventListener('toggle', scheduleReflow, true);
      document.addEventListener('load', scheduleReflow, true);
      // What else moves the page's content under an open conversation.
      var pageEvent = function(event) {
        if (!isLayerNode(event.target)) pageChanged();
      };
      new MutationObserver(function(records) {
        if (records.some(function(record) { return !isLayerNode(record.target); })) pageChanged();
      }).observe(document.body, {subtree: true, childList: true, attributes: true, characterData: true});
      ['change', 'transitionend', 'animationend'].forEach(function(type) {
        document.addEventListener(type, pageEvent, true);
      });
      if (document.fonts) document.fonts.addEventListener('loadingdone', pageChanged);
    }
    window.__cbcResolveSessionId = resolveSessionId;
    window.__cbcBuildBatchMessage = buildBatchMessage;
    window.__cbcResolveEntryDraft = resolveEntryDraft;
    window.__cbcBuildTrayItem = buildTrayItem;
    window.__cbcFindBlock = findBlock;
    window.__cbcDraftKey = draftKey;
    window.__cbcSerializeDraft = serializeDraft;
    window.__cbcDeserializeDraft = deserializeDraft;
    window.__cbcSaveDraft = saveDraft;
    window.__cbcLoadDraft = loadDraft;
    window.__cbcClearDraft = clearDraft;
    window.__cbcStackCards = stackCards;
    window.__cbcFitColumn = fitColumn;
    window.__cbcGutterGap = GUTTER_GAP;
    window.__cbcReanchor = reanchorPending;

    installStyles();
    // A phone's screen keyboard covers what is fixed to the window's bottom, the comment box included, unless the
    // page asks the browser to shrink its layout with the keyboard.
    var viewport = document.querySelector('meta[name="viewport"]');
    if (viewport && !/interactive-widget/i.test(viewport.content)) {
      viewport.content += ', interactive-widget=resizes-content';
    }
    if (window.__cbcScriptsOff === true) installScriptsOffLine();
    installListeners();
    window.__cbcArtifactParts.installSelectionButton();
    installShortcuts();
    installPicks();
    installBatchTray();
    whenSized(function() { restoreAsks(onceShown); });
    // The page's pickable forks in the shape its fixture holds: the number, the named options as
    // the page writes them, and the recommended name.
    window.__cbcPageForks = function() {
      return pageForkRecords().map(function(record) {
        return {
          n: record.n,
          options: record.options.map(function(option) { return {name: option.name, text: option.text}; }),
          rec: record.rec === -1 ? null : record.options[record.rec].name,
        };
      });
    };
})();
}
