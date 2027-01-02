if (!framed || _hasPanelReviewMarker(window.location.hash)) {
  (function() {
    const {
      resolveTargetSessionId, sessionNameCache, sessionNameRequests, fetchSessionName, commentState,
      serverSessionId, fallbackSessionLabel, GLOBAL_PREFIX, cancelHide, scheduleHide, injectRoot, TRIGGER_STRIP,
      TRIGGER_SIZE, clamp, clearHover, UI_CLASS, SHORTCUTS, NO_SESSION_MESSAGE, saveDraft, artifactPath,
      closePopover, setPopoverError, ENTRY_KIND, quoteOf, RAIL_PADDING, selectedWordsIn,
      contextFor, targetSessionSuffix, trayStatusOf,
      railIsSide, placeRail, setRailHeight, setGutterBottom, GUTTER_GAP, GUTTER_MIN_BAND, measureCards,
      readCardGeometry, layoutColumn, unmarkBlockIfUnused, clearDraft, batchOrder, buildBatchMessage, dropSent, endWithPeriod,
      pickEntryOf, pickEntryWith, notAQuestionAnswerOf, pickEntry, optionIndexOf, answerIsNotAQuestion, deviceHovers,
      keepLinkedSection, fitRail, exchangeOf, openBoxText
    } = window.__cbcArtifactParts;
    // The questions with neither a pending pick nor an answer that landed.
    function unpickedRecords() {
      return commentState.picks.filter(function(record) { return record.answered === null && !pickEntryOf(record); });
    }

    function unpickedCount() {
      return unpickedRecords().length;
    }

    function unpickedRecommendedCount() {
      return unpickedRecords().filter(function(record) { return record.rec !== -1; }).length;
    }
    // The entries that a press of Send posts: the pending ones and the open box's text.
    function sendCount() {
      return commentState.pending.length + (openBoxText() ? 1 : 0);
    }
    // A pick that landed refreshes the Status view of the chat page this artifact sits in. The chat
    // page's refresh does nothing when no Status view is open.
    function refreshStatusViewAfterPick() {
      if (!framed) return;
      var refresh = window.parent.refreshSessionStatusPanel;
      if (typeof refresh === 'function') refresh();
    }

    // An icon slot holds one cbIcon drawing. setIcon fills it; an empty slot draws nothing.
    function makeIconSlot() {
      var slot = document.createElement('span');
      slot.className = GLOBAL_PREFIX + '-icon';
      return slot;
    }

    // The layer's reset (`all: revert`) drops every author declaration, and an SVG's presentation attributes are author
    // declarations too: the size, the outline and the paint of an icon are such attributes, so the reset would blank
    // the icon. pinIcons copies them to each element's inline style, which the reset does not drop and no page rule
    // that is not !important outranks. Lengths get px, the user unit inside an icon's viewBox; d takes path().
    const ICON_ATTRIBUTES = {
      'width': 'px', 'height': 'px', 'x': 'px', 'y': 'px', 'cx': 'px', 'cy': 'px', 'r': 'px', 'rx': 'px', 'ry': 'px',
      'stroke-width': 'px', 'd': 'path', 'fill': '', 'stroke': '', 'stroke-linecap': '', 'stroke-linejoin': '',
    };
    function pinIcons(slot) {
      slot.querySelectorAll('svg, svg *').forEach(function(el) {
        Object.keys(ICON_ATTRIBUTES).forEach(function(name) {
          const value = el.getAttribute(name);
          if (value === null) return;
          const unit = ICON_ATTRIBUTES[name];
          el.style.setProperty(name, unit === 'path' ? 'path("' + value + '")' : value + unit);
        });
      });
    }

    // cbIcon is the icon module's function. It throws on a meaning the table lacks, so no control draws without one.
    function setIcon(slot, meaning, size) {
      slot.innerHTML = meaning ? window.cbIcon(meaning, size) : '';
      pinIcons(slot);
    }
    // The tray's shape and its two text lines, which depend on the window's width and the tray's own state. A resize
    // re-runs this without rebuilding the pick buttons or the list.
    function syncTrayMode() {
      if (!commentState.tray) return;
      // Every paint that names the target asks for its name, so a label left empty is one with a request under way.
      if (commentState.pending.length > 0 || commentState.picks.length > 0) ensureTargetSessionName();
      var targetSuffix = targetSessionSuffix();
      var idle = commentState.trayStage === 'editing';
      var status = trayStatusOf();
      var bottom = !railIsSide();
      var open = unpickedCount();
      var expanded = bottom && commentState.pending.length > 0 && commentState.trayListExpanded;
      // The bottom sheet folds to one line: the pending count, the questions without a pick, the target, Send and the
      // Show list control. With nothing to send it is the open-question line, a send notice, or (with neither) hidden.
      var idleStatus = Boolean(status) && status.text.indexOf('Nothing to send') === 0;
      var mode = '';
      if (bottom) {
        if (sendCount() > 0) mode = expanded ? 'expanded' : 'collapsed';
        else if (open > 0 || (status && !idleStatus)) mode = 'empty';
        else mode = 'hidden';
      }
      // A page with no open question and nothing to send has a tray only for the result of the last send, which
      // stands alone, on the side rail too.
      if (commentState.picks.length === 0 && sendCount() === 0) mode = 'empty';
      commentState.tray.setAttribute('data-cbc-mode', mode);
      commentState.tray.setAttribute('data-cbc-open', String(open));
      var notPicked = mode === 'collapsed' && open > 0 ? ' \u00B7 ' + open + ' not picked' : '';
      commentState.trayHeader.textContent = 'Pending (' + commentState.pending.length + ')' + notPicked + targetSuffix;
      // The side rail cuts a long name short; the tooltip holds it whole.
      commentState.trayHeader.title = commentState.trayHeader.textContent;
      commentState.traySendBtn.textContent = idle ? 'Send ' + sendCount() + (bottom ? '' : targetSuffix) : 'Sending';
      // With no entry there is no list to show.
      commentState.trayExpandButton.style.display = commentState.pending.length > 0 ? '' : 'none';
      commentState.trayExpandText.textContent = expanded ? 'Hide list' : 'Show list';
      setIcon(commentState.trayExpandIcon, expanded ? 'expand-up' : 'expand-down', 12);
      commentState.trayExpandButton.setAttribute('aria-expanded', String(expanded));
      commentState.trayStatus.textContent = status ? status.text : '';
      // The empty bottom sheet's one line is the open-question line; the idle "Nothing to send" would repeat it.
      commentState.trayStatus.style.display = status && !(bottom && mode === 'empty' && idleStatus) ? 'block' : 'none';
      commentState.trayStatus.classList.toggle(GLOBAL_PREFIX + '-tray-status-error', Boolean(status && status.error));
    }

    function syncSendButton() {
      commentState.traySendBtn.disabled = commentState.trayStage !== 'editing' || !resolveTargetSessionId() ||
        sendCount() === 0;
    }
    // The open box's text changed, or the box opened or closed.
    function syncOpenText() {
      if (!commentState.tray) return;
      syncSendButton();
      syncTrayMode();
    }

    function scheduleTrayMode() {
      if (commentState.trayModeScheduled) return;
      commentState.trayModeScheduled = true;
      window.requestAnimationFrame(function() {
        commentState.trayModeScheduled = false;
        syncTrayMode();
      });
    }
    // Each option button shows its question's pick: the pending entry's option, or the sent answer. The
    // not-a-question button shows a pick whose answer carries its prefix. The buttons are off outside the editing
    // stage. A row with a sent answer and no pending pick is dimmed; a pending pick that differs from the sent answer
    // marks the control that holds the sent one.
    function renderPicks() {
      var idle = commentState.trayStage === 'editing';
      for (var i = 0; i < commentState.picks.length; i++) {
        var record = commentState.picks[i];
        var entry = pickEntryOf(record);
        var answer = entry ? entry.comment : record.answered;
        var picked = optionIndexOf(record, answer);
        var naqPicked = answerIsNotAQuestion(answer);
        var changed = Boolean(entry) && record.answered !== null && entry.comment !== record.answered;
        var sentNaq = changed && answerIsNotAQuestion(record.answered);
        var sent = changed && !sentNaq ? optionIndexOf(record, record.answered) : -1;
        record.row.classList.toggle(GLOBAL_PREFIX + '-picks-sent', !entry && record.answered !== null);
        for (var j = 0; j < record.options.length; j++) {
          renderPick(record.options[j], idle, !naqPicked && picked === j, sent === j);
        }
        if (record.naq) renderPick(record.naq, idle, naqPicked, sentNaq);
      }
    }
    function renderPick(control, idle, pressed, sent) {
      control.button.disabled = !idle;
      control.button.setAttribute('aria-pressed', pressed ? 'true' : 'false');
      control.button.classList.toggle(GLOBAL_PREFIX + '-pick-was-sent', sent);
      if (sent && !control.note) {
        control.note = document.createElement('span');
        control.note.className = GLOBAL_PREFIX + '-pick-sent-note';
        control.note.textContent = 'sent before';
        control.button.appendChild(control.note);
      } else if (!sent && control.note) {
        control.note.remove();
        control.note = null;
      }
      setIcon(control.mark, pressed ? 'done' : null, 12);
    }
    function ensureTargetSessionName() {
      var targetId = resolveTargetSessionId();
      if (!targetId || sessionNameCache[targetId] || sessionNameRequests[targetId]) return;
      var requestedId = targetId;
      fetchSessionName(requestedId).then(function() {
        if (resolveTargetSessionId() === requestedId) refreshTray();
      }).catch(function(err) {
        // A send result can still name this session, so the failure is recorded before any fallback.
        sessionNameCache[requestedId] = fallbackSessionLabel(requestedId);
        // The 404-driven fallback reassignment (sessionId = serverSessionId) is
        // the base case for standalone mode and when the live accessor is
        // unavailable. When framed and the parent supplies a truthy live
        // session, requestedId is that live id, not the artifact-URL hash
        // session. The `requestedId === hashSessionId` guard below then keeps
        // this branch from clobbering the live session.
        if (err.status === 404 && commentState.hashSessionId && requestedId === commentState.hashSessionId && serverSessionId && serverSessionId !== requestedId) {
          console.warn('Artifact comment target session not found; falling back to server session:', requestedId);
          commentState.sessionId = serverSessionId;
          commentState.hashSessionId = null;
          ensureTargetSessionName();
          refreshTray();
          return;
        }
        console.error('Artifact comment session name fetch failed:', err);
        if (resolveTargetSessionId() === requestedId) refreshTray();
      });
    }
    function ensureTrigger() {
      if (commentState.trigger) return commentState.trigger;
      commentState.trigger = document.createElement('button');
      commentState.trigger.type = 'button';
      commentState.trigger.className = GLOBAL_PREFIX + '-trigger';
      setIcon(commentState.trigger, 'comment', 16);
      commentState.trigger.title = 'Comment on this block';
      commentState.trigger.setAttribute('aria-label', 'Comment on this block');
      commentState.trigger.addEventListener('mousedown', function(event) {
        event.preventDefault();
        event.stopPropagation();
      });
      commentState.trigger.addEventListener('click', function(event) {
        event.preventDefault();
        event.stopPropagation();
        var block = commentState.hovered;
        if (block) openPopover(block, selectedWordsIn(block));
      });
      commentState.trigger.addEventListener('mouseenter', cancelHide);
      commentState.trigger.addEventListener('mouseleave', function() {
        if (!commentState.popover) scheduleHide();
      });
      injectRoot(commentState.trigger);
      return commentState.trigger;
    }

    // The trigger is centred in the strip the body leaves for it, level with the top of its block. In the side
    // layout the strip is the margin beside the body; in the bottom layout it is the rightmost TRIGGER_STRIP of
    // the body's scroll area, which the body's right padding keeps clear of text and of the scroll bar.
    function positionTrigger(block) {
      // A device that does not hover has no strip for the trigger, so it shows none there.
      if (!deviceHovers()) return;
      // The button beside selected words is the one comment button while it stands (artifact-comments-selection.js).
      if (window.__cbcArtifactParts.selectionButtonShown()) {
        if (commentState.trigger) commentState.trigger.style.display = 'none';
        return;
      }
      var btn = ensureTrigger();
      var rect = block.getBoundingClientRect();
      var page = document.body.getBoundingClientRect();
      var stripLeft;
      if (railIsSide()) {
        stripLeft = page.right - commentState.bodyStretch;
      } else {
        var body = document.body;
        stripLeft = page.left + body.clientLeft + body.clientWidth - TRIGGER_STRIP;
      }
      var left = stripLeft + (TRIGGER_STRIP - TRIGGER_SIZE) / 2;
      var top = clamp(rect.top + 4, page.top + 8, page.bottom - TRIGGER_SIZE - 8);
      btn.style.left = left + 'px';
      btn.style.top = top + 'px';
      btn.style.display = 'flex';
    }
    // The rail: its root, the stack that holds the controls, and the gutter of anchored cards. The stack is
    // observed, so a change in its size re-measures the rail: the body's height, the cards and the trigger follow.
    function ensureDock() {
      if (commentState.dock) return commentState.dockStack;
      commentState.dock = document.createElement('div');
      commentState.dock.className = GLOBAL_PREFIX + '-dock';
      injectRoot(commentState.dock);
      commentState.dockStack = document.createElement('div');
      commentState.dockStack.className = GLOBAL_PREFIX + '-stack';
      commentState.dock.appendChild(commentState.dockStack);
      commentState.gutter = document.createElement('div');
      commentState.gutter.className = GLOBAL_PREFIX + '-gutter';
      commentState.gutter.style.display = 'none';
      injectRoot(commentState.gutter);
      // The popover margin changes the observed stack itself. Apply it outside the observer delivery.
      new ResizeObserver(function() {
        window.requestAnimationFrame(railSizeChanged);
      }).observe(commentState.dockStack);
      return commentState.dockStack;
    }

    // Every control of the layer goes into the rail's stack, marked as the layer's own.
    function injectInDock(node) {
      node.classList.add(UI_CLASS);
      ensureDock().appendChild(node);
      return node;
    }
    // In the side rail the box stands level with its passage: a bottom margin lifts it off the controls below it. The
    // passage's place is read once, so an answer that grows keeps the box's top, and the cards above keep their room.
    function liftPopover() {
      placePopover();
      // Placing lifts the answer's height cap for a moment, which loses its scroll.
      var thread = commentState.popover && commentState.popover.querySelector('.' + GLOBAL_PREFIX + '-thread');
      if (thread) thread.cbcHoldPlace();
    }
    function placePopover() {
      var node = commentState.popover;
      if (!node) return;
      node.style.marginBottom = '';
      var thread = node.querySelector('.' + GLOBAL_PREFIX + '-thread');
      if (thread) thread.style.maxHeight = '';
      if (!railIsSide()) return;
      var cards = 0;
      commentState.anchoredCards.forEach(function(anchored) { cards += anchored.card.offsetHeight + GUTTER_GAP; });
      var ceiling = cards ? Math.max(cards, GUTTER_MIN_BAND + GUTTER_GAP) : RAIL_PADDING;
      // Let the answer scroll before the cards need to scroll, or a grown text field pushes the controls below the
      // window. Keep the tray fallback on short screens.
      if (thread) {
        var controls = commentState.dockStack.getBoundingClientRect().height - thread.getBoundingClientRect().height;
        var available = window.innerHeight - RAIL_PADDING - controls - ceiling;
        if (available >= GUTTER_MIN_BAND) thread.style.maxHeight = 'min(58vh, ' + available + 'px)';
      }
      var lift = node.getBoundingClientRect().top - Math.max(ceiling, node.cbcPassageTop);
      if (lift > 0) node.style.marginBottom = lift + 'px';
    }

    // A send that succeeded says so until the reader opens the next box. A line that reports an error stays.
    function dropSentLine() {
      var sent = commentState.trayNotice?.sent;
      if (!sent || sent.dispatchError) return;
      commentState.trayNotice = null;
      refreshTray();
    }

    function openPopover(block, words) {
      cancelHide();
      closePopover();
      dropSentLine();
      window.__cbcArtifactParts.dropSelectionButton();
      if (commentState.hovered && commentState.hovered !== block) clearHover();
      if (commentState.trigger) commentState.trigger.style.display = 'none';
      commentState.hovered = block;
      commentState.hovered.classList.add(GLOBAL_PREFIX + '-hover');

      var node = document.createElement('div');
      node.className = GLOBAL_PREFIX + '-popover';
      // A click that lands on no control leaves the focus on the box, so its Escape listener still hears the key.
      node.tabIndex = -1;
      var textarea = document.createElement('textarea');
      textarea.placeholder = window.__cbcArtifactParts.deviceHovers()
        ? 'Ask a question, or add a comment (Ctrl+Enter)' : 'Ask a question, or add a comment';
      var error = document.createElement('div');
      error.className = GLOBAL_PREFIX + '-error';
      var actions = document.createElement('div');
      actions.className = GLOBAL_PREFIX + '-actions';
      var addBtn = document.createElement('button');
      addBtn.type = 'button';
      addBtn.className = GLOBAL_PREFIX + '-add';
      addBtn.textContent = 'Add';
      var cancelBtn = document.createElement('button');
      cancelBtn.type = 'button';
      cancelBtn.textContent = 'Cancel';

      actions.appendChild(cancelBtn);
      actions.appendChild(addBtn);
      var askBtn = window.__cbcArtifactParts.makeAskButton(node, block, textarea, error, cancelBtn);
      actions.appendChild(askBtn);
      node.appendChild(textarea);
      node.appendChild(error);
      node.appendChild(actions);
      node.addEventListener('mousedown', function(event) { event.stopPropagation(); });
      node.addEventListener('mouseenter', cancelHide);
      // What Send reads from the box, and the press of Add that it makes (sendBatch).
      node.cbcText = function() { return textarea.value.trim(); };
      node.cbcAdd = function() { submitComment(block, textarea); };
      node.addEventListener('keydown', function(event) {
        if (event.key === 'Escape' && !event.isComposing && event.keyCode !== 229) {
          event.preventDefault();
          cancelBtn.click();
        }
      });
      textarea.addEventListener('keydown', function(event) {
        if (!(event.ctrlKey || event.metaKey) || event.key !== 'Enter') return;
        // An input method's composition still holds letters that are not text yet.
        if (event.isComposing || event.keyCode === 229) return;
        event.preventDefault();
        // In a box that shows a conversation the keys ask a follow-up.
        if (node.classList.contains(GLOBAL_PREFIX + '-conversation')) askBtn.click();
        else if (!addBtn.disabled) submitComment(block, textarea);
      });
      cancelBtn.addEventListener('click', function() {
        closePopover();
        clearHover();
      });

      if (!resolveTargetSessionId()) {
        addBtn.disabled = true;
        setPopoverError(node, NO_SESSION_MESSAGE);
      } else {
        addBtn.addEventListener('click', function() {
          submitComment(block, textarea);
        });
      }

      injectInDock(node);
      commentState.popover = node;
      node.cbcPassage = block;
      node.cbcPassageTop = block.getBoundingClientRect().top;
      node.cbcShowAsk(words);
      liftPopover();
      if (!railIsSide()) setRailHeight(false);
      // A conversation opens to be read: on a device with no hover the text field's focus would raise the screen
      // keyboard over it.
      if (!words && node.classList.contains(GLOBAL_PREFIX + '-conversation')
          && !window.__cbcArtifactParts.deviceHovers()) {
        node.focus({preventScroll: true});
      } else {
        textarea.focus();
      }
      if (words) textarea.setSelectionRange(textarea.value.length, textarea.value.length);
    }

    function submitComment(block, textarea) {
      var comment = textarea.value.trim();
      if (!comment) {
        textarea.focus();
        return;
      }
      var entry = {
        kind: ENTRY_KIND.BLOCK,
        el: block,
        quote: quoteOf(block),
        context: contextFor(block),
        comment: comment,
      };
      // The answer on screen at this press; one that arrives later does not change the comment.
      var answeredAt = commentState.popover.cbcAnsweredAt();
      if (answeredAt) entry.answered_at = answeredAt;
      commentState.pending.push(entry);
      commentState.popover.clearText();
      block.classList.add(GLOBAL_PREFIX + '-marked');
      closePopover();
      clearHover();
      saveDraft(commentState.pending, artifactPath);
      refreshTray();
    }
    function buildTrayItem(idx, entry) {
      var item = document.createElement('div');
      item.className = GLOBAL_PREFIX + '-tray-item';

      var main = document.createElement('div');
      main.className = GLOBAL_PREFIX + '-tray-item-main';

      var body = document.createElement('div');
      body.className = GLOBAL_PREFIX + '-tray-item-body';

      var controls = document.createElement('div');
      controls.className = GLOBAL_PREFIX + '-tray-item-controls';

      var quote = document.createElement('div');
      quote.className = GLOBAL_PREFIX + '-tray-item-quote';
      quote.textContent = entry.quote === '' ? entry.context : '\u201C' + entry.quote + '\u201D';

      var draft = document.createElement('div');
      draft.className = GLOBAL_PREFIX + '-tray-item-comment';
      draft.textContent = entry.comment;
      draft.title = 'Comment text';

      var editBtn = document.createElement('button');
      editBtn.type = 'button';
      editBtn.className = GLOBAL_PREFIX + '-tray-edit-btn';
      editBtn.textContent = 'Edit';
      editBtn.title = 'Edit comment';
      editBtn.setAttribute('aria-label', 'Edit comment for this entry');
      editBtn.addEventListener('click', function() {
        editTrayEntry(idx, item);
      });

      var remove = document.createElement('button');
      remove.type = 'button';
      remove.className = GLOBAL_PREFIX + '-tray-remove';
      setIcon(remove, 'close', 12);
      remove.title = 'Remove this entry';
      remove.setAttribute('aria-label', 'Remove this entry');
      remove.addEventListener('click', function() {
        removeEntry(idx);
      });
      // A send in flight holds the list still; an option pick's text is the option, so it has no edit.
      var locked = commentState.trayStage !== 'editing';
      remove.disabled = locked;
      editBtn.disabled = locked;

      body.appendChild(quote);
      body.appendChild(draft);
      var exchange = exchangeOf(entry);
      if (exchange) body.appendChild(buildTie(entry, exchange, locked));
      controls.appendChild(remove);
      if (entry.kind !== ENTRY_KIND.PICK) controls.appendChild(editBtn);
      main.appendChild(body);
      main.appendChild(controls);
      item.appendChild(main);
      item.addEventListener('mouseenter', function() {
        if (entry.el) entry.el.classList.add(GLOBAL_PREFIX + '-card-hover');
      });
      item.addEventListener('mouseleave', function() {
        if (entry.el) entry.el.classList.remove(GLOBAL_PREFIX + '-card-hover');
      });
      item.addEventListener('click', function(e) {
        if (e.target && e.target.closest && e.target.closest('.' + GLOBAL_PREFIX + '-tray-remove,.' + GLOBAL_PREFIX + '-tray-untie,.' +
          GLOBAL_PREFIX + '-tray-edit-btn')) return;
        if (entry.el && entry.el.scrollIntoView) entry.el.scrollIntoView({block: 'center'});
        e.stopPropagation();
        e.preventDefault();
      });
      return item;
    }

    // The name of another passage in that line: the option's for an option line, else the start of its text. It stands
    // before the question, since the rail cuts the line's end.
    function passageName(passage) {
      var option = window.__cbcArtifactParts.pageForkRecords().flatMap(record => record.options)
        .find(other => other.line === passage.block);
      if (option) return option.name;
      var letters = Array.from(passage.quote);
      return letters.length > 16 ? letters.slice(0, 16).join('') + '...' : passage.quote;
    }

    // The line that names the question whose answer goes with a comment; its × sends the comment without it.
    function buildTie(entry, exchange, locked) {
      var line = document.createElement('div');
      line.className = GLOBAL_PREFIX + '-tray-tie';
      var text = document.createElement('span');
      text.className = GLOBAL_PREFIX + '-tray-tie-text';
      var on = exchange.elsewhere ? 'on \u300C' + passageName(exchange.elsewhere) + '\u300D ' : '';
      text.textContent = 'With the answer ' + on + 'to \u201C' + exchange.question + '\u201D';
      var untie = document.createElement('button');
      untie.type = 'button';
      untie.className = GLOBAL_PREFIX + '-tray-untie';
      setIcon(untie, 'close', 12);
      untie.title = 'Send without this answer';
      untie.setAttribute('aria-label', 'Send without this answer');
      untie.disabled = locked;
      untie.addEventListener('click', function() {
        delete entry.answered_at;
        saveDraft(commentState.pending, artifactPath);
        refreshTray();
      });
      line.append(text, untie);
      return line;
    }

    function editTrayEntry(idx, itemNode) {
      var entry = commentState.pending[idx];
      var draftNode = itemNode.querySelector('.' + GLOBAL_PREFIX + '-tray-item-comment');
      if (!draftNode) return;
      var textarea = document.createElement('textarea');
      textarea.className = GLOBAL_PREFIX + '-tray-edit';
      textarea.value = entry.comment;
      textarea.setAttribute('aria-label', 'Edit comment');
      swapInInlineEditor(
          textarea, draftNode,
          function(value) {
            commentState.pending[idx].comment = value.trim();
            saveDraft(commentState.pending, artifactPath);
          },
          refreshTray);
      // The editor has made the card taller than the column measured. Read the geometry again and place the column, so
      // the cards below move down past the editor rather than lie under it. A hidden column has no anchored cards.
      readCardGeometry();
      layoutColumn();
    }
    function refreshTray() {
      if (!commentState.tray) return;
      var idle = commentState.trayStage === 'editing';
      var open = unpickedCount();
      commentState.tray.style.display = commentState.pending.length > 0 || commentState.picks.length > 0 ||
        commentState.trayNotice?.sent ? 'flex' : 'none';
      commentState.trayPickRow.style.display = commentState.picks.length > 0 && open > 0 ? 'flex' : 'none';
      var forkCounts = window.CbcForkCounts.countForks(document);
      commentState.trayPickLabel.textContent = 'No pick on ' + open + ' of ' + commentState.picks.length + ' open questions · ' +
        forkCounts.resolved + ' resolved';
      commentState.trayRestButton.disabled = !idle || unpickedRecommendedCount() === 0;
      commentState.trayClearBtn.disabled = !idle;
      syncSendButton();
      syncTrayMode();
      renderPicks();
      scheduleReflow();
    }
    function scheduleReflow() {
      if (commentState.reflowScheduled) return;
      commentState.reflowScheduled = true;
      window.requestAnimationFrame(reflowGutter);
    }

    function reflowGutter() {
      commentState.reflowScheduled = false;
      var side = placeRail();
      if (side) presentGutter();
      else {
        presentList();
        liftPopover();
      }
      setRailHeight(side);
      window.__cbcArtifactParts.scheduleMarks();
      keepLinkedSection();
      // The trigger keeps its block's place once the rail has moved the page's edge.
      if (commentState.hovered && !commentState.popover) positionTrigger(commentState.hovered);
    }

    // The rail's size changes without a content change: the composer opens, a toast shows, the pick count relabels,
    // a textarea is dragged taller. Only the geometry follows here, so the controls and any open edit stay as they are.
    function railSizeChanged() {
      var side = railIsSide();
      fitRail();
      liftPopover();
      setRailHeight(side);
      if (side) {
        setGutterBottom();
        layoutGutter();
      }
      window.__cbcArtifactParts.scheduleMarks();
      keepLinkedSection();
      if (commentState.hovered && !commentState.popover) positionTrigger(commentState.hovered);
    }
    // The bottom strip holds every pending entry in the tray's own list: it has no column for anchored cards.
    function presentList() {
      commentState.gutter.style.display = 'none';
      commentState.gutter.innerHTML = '';
      commentState.anchoredCards = [];
      commentState.docTops = null;
      commentState.trayList.innerHTML = '';
      for (var i = 0; i < commentState.pending.length; i++) {
        commentState.trayList.appendChild(buildTrayItem(i, commentState.pending[i]));
      }
    }

    function presentGutter() {
      commentState.gutter.style.display = '';
      commentState.gutter.innerHTML = '';
      commentState.trayList.innerHTML = '';
      commentState.anchoredCards = [];
      for (var i = 0; i < commentState.pending.length; i++) {
        var entry = commentState.pending[i];
        var card = buildTrayItem(i, entry);
        if (entry.el) {
          commentState.gutter.appendChild(card);
          commentState.anchoredCards.push({card: card, el: entry.el});
        } else {
          commentState.trayList.appendChild(card);
        }
      }
      liftPopover();
      // Only now is the column's bottom final: unanchored comments (every shortcut button makes one) live in the
      // stack's own list.
      setGutterBottom();
      layoutGutter();
    }
    // The band the column has left above the controls, and the cards when it is tall enough. A stack that fills the
    // rail leaves no band, and a card in it would be clipped to a sliver, so every entry stays in the tray list,
    // which the rail's own scroll reaches. The mode flips only at that edge: a resize or a control that grows
    // without crossing it re-measures the column instead of rebuilding the list under the user.
    function layoutGutter() {
      if (commentState.dockStack.getBoundingClientRect().top - GUTTER_GAP < GUTTER_MIN_BAND) {
        if (commentState.gutter.style.display !== 'none') presentList();
        return;
      }
      if (commentState.gutter.style.display === 'none') {
        presentGutter();
        return;
      }
      measureCards();
      layoutColumn();
    }
    function removeEntry(idx) {
      if (idx < 0 || idx >= commentState.pending.length) return;
      var removed = commentState.pending.splice(idx, 1)[0];
      if (removed.kind === ENTRY_KIND.BLOCK && removed.el) unmarkBlockIfUnused(removed.el);
      saveDraft(commentState.pending, artifactPath);
      refreshTray();
    }
    function setHovered(block) {
      cancelHide();
      if (commentState.hovered === block) {
        positionTrigger(block);
        return;
      }
      clearHover();
      commentState.hovered = block;
      commentState.hovered.classList.add(GLOBAL_PREFIX + '-hover');
      positionTrigger(block);
    }
    function addShortcutComment(shortcut) {
      for (var i = 0; i < commentState.pending.length; i++) {
        if (commentState.pending[i].kind === shortcut.kind) return;
      }
      commentState.pending.push({
        kind: shortcut.kind,
        el: null,
        quote: '',
        context: shortcut.label,
        comment: shortcut.page,
        occurrence: 0,
      });
      saveDraft(commentState.pending, artifactPath);
      refreshTray();
    }
    // The two rows of page buttons, top row first. The shortcut table owns each button's label and sentence; this
    // lists only where each button goes.
    var SHORTCUT_ROWS = [['rewrite', 'consolidate', 'explain'], ['improve', 'shorten', 'verify']];
    function shortcutOf(kind) {
      for (var i = 0; i < SHORTCUTS.length; i++) {
        if (SHORTCUTS[i].kind === kind) return SHORTCUTS[i];
      }
      throw new Error('the shortcut table has no page button of kind ' + kind);
    }
    function shortcutButton(shortcut) {
      var button = document.createElement('button');
      button.type = 'button';
      button.className = GLOBAL_PREFIX + '-shortcut';
      button.textContent = shortcut.label;
      button.title = shortcut.page;
      button.setAttribute('aria-label', shortcut.page);
      if (!resolveTargetSessionId()) {
        button.disabled = true;
      } else {
        button.addEventListener('click', function() {
          addShortcutComment(shortcut);
        });
      }
      return button;
    }
    function installShortcuts() {
      var container = document.createElement('div');
      container.className = GLOBAL_PREFIX + '-shortcuts';

      for (var i = 0; i < SHORTCUT_ROWS.length; i++) {
        var row = document.createElement('div');
        row.className = GLOBAL_PREFIX + '-shortcut-row';
        for (var j = 0; j < SHORTCUT_ROWS[i].length; j++) {
          row.appendChild(shortcutButton(shortcutOf(SHORTCUT_ROWS[i][j])));
        }
        container.appendChild(row);
      }

      if (!resolveTargetSessionId()) {
        var reason = document.createElement('div');
        reason.className = GLOBAL_PREFIX + '-shortcut-reason';
        reason.textContent = NO_SESSION_MESSAGE;
        container.appendChild(reason);
      }

      injectInDock(container);
    }
    // The clear and send paths must leave the same final state: block markers
    // off, queue empty, draft gone, tray repainted.
    function resetPending() {
      for (var i = 0; i < commentState.pending.length; i++) {
        if (commentState.pending[i].kind === ENTRY_KIND.BLOCK && commentState.pending[i].el) {
          commentState.pending[i].el.classList.remove(GLOBAL_PREFIX + '-marked');
        }
      }
      commentState.pending = [];
      commentState.trayNotice = null;
      clearDraft(artifactPath);
      refreshTray();
    }
    function startSend(target, batch, message, count) {
      commentState.sendTarget = target;
      commentState.trayNotice = null;
      commentState.trayStage = 'sending';
      refreshTray();
      postCommentMessage(target, message).then(function(result) {
        commentState.trayStage = 'editing';
        dropSent(batch);
        commentState.trayNotice = {sent: {count: count, target: target, dispatchError: result.dispatch_error || null}};
        if (batch.some(function(entry) { return entry.kind === ENTRY_KIND.PICK; })) refreshStatusViewAfterPick();
        refreshTray();
      }, function(err) {
        commentState.trayStage = 'editing';
        console.error('Batch send failed:', err);
        commentState.trayNotice = {
          text: 'Not sent: ' + endWithPeriod(err.message) + ' The entries are still pending; press Send to try again.',
          error: true,
        };
        refreshTray();
      });
    }
    // The one send of the tray: the open box's text is added first, then every pending entry, picks and comments, goes as one message to the comment target at
    // once. The target is the one the click names, archived or not: the server admits the message to that session and
    // reopens it, as it does for a typed message. While the post is in flight Send stays disabled; entries that land
    // leave the list. Every outcome sets the tray's status line.
    function sendBatch() {
      var target = resolveTargetSessionId();
      if (!target || sendCount() === 0 || commentState.trayStage !== 'editing') return;
      if (openBoxText()) commentState.popover.cbcAdd();
      var batch = batchOrder(commentState.pending);
      startSend(target, batch, buildBatchMessage(batch), batch.length);
    }
    // Clicking an option or the not-a-question button picks it; one question holds at most one pick,
    // so a pick replaces the pick there, and clicking the picked control again takes the pick back.
    // On an answered question, clicking the sent answer takes the change back and adds no pick.
    function togglePickComment(record, comment) {
      var entry = pickEntryOf(record);
      if (!entry) {
        if (comment === record.answered) return;
        commentState.pending.push(pickEntryWith(record, comment));
      } else if (entry.comment === comment || comment === record.answered) {
        commentState.pending.splice(commentState.pending.indexOf(entry), 1);
      } else {
        entry.comment = comment;
      }
      saveDraft(commentState.pending, artifactPath);
      refreshTray();
    }

    function togglePick(record, index) {
      togglePickComment(record, record.options[index].text);
    }

    function toggleNotAQuestion(record) {
      togglePickComment(record, notAQuestionAnswerOf(record));
    }

    // Each question that has no pick yet takes its recommended option.
    function restPicksAsRecommended() {
      var rested = unpickedRecords();
      for (var i = 0; i < rested.length; i++) {
        if (rested[i].rec !== -1) commentState.pending.push(pickEntry(rested[i], rested[i].options[rested[i].rec]));
      }
      saveDraft(commentState.pending, artifactPath);
      refreshTray();
    }

    Object.assign(window.__cbcArtifactParts, {
      buildTrayItem, installShortcuts, setHovered, openPopover, positionTrigger, scheduleReflow,
      scheduleTrayMode, makeIconSlot, setIcon, refreshTray, restPicksAsRecommended, resetPending, sendBatch,
      injectInDock, togglePick, toggleNotAQuestion, syncOpenText, placePopover, dropSentLine
    });
})();
}
