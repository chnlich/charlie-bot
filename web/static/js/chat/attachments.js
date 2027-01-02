
(function() {
  const Chat = globalThis.Chat;
  const escapeHtmlAttr = Chat.escapeHtmlAttr;

// A transcript time names the day and the clock time the reader acts on, in the
// reader's own zone. It is the label the sidebar's session rows print (utils.js
// formatTimeLabel), with the year on an instant outside the current year. A
// reader wondering when a message landed reads the minute. The seconds field and
// the zone name are needless precision on every bubble, so the events viewer
// carries the exact instant instead.
function formatBubbleTime(isoStr) {
  return formatTimeLabel(isoStr);
}

function getUploadedFileDisplayName(file) {
  if (file && file.filename) return file.filename;
  const path = file && file.path ? String(file.path) : '';
  const normalized = path.replaceAll('\\', '/').replace(/\/+$/, '');
  const parts = normalized.split('/');
  return parts[parts.length - 1] || path;
}

function normalizeUploadedFiles(uploadedFiles) {
  if (!Array.isArray(uploadedFiles) || !uploadedFiles.length) return [];
  return uploadedFiles.map((file) => {
    if (typeof file === 'string') {
      return {filename: getUploadedFileDisplayName({path: file}), path: file};
    }
    return {
      filename: getUploadedFileDisplayName(file),
      path: file.path || '',
      size: file.size,
    };
  });
}

function splitLegacyUploadedFiles(content) {
  const text = typeof content === 'string' ? content : '';
  const marker = '\n\n[Attached files]\n';
  const markerIndex = text.lastIndexOf(marker);
  if (markerIndex === -1) return {content: text, uploadedFiles: []};

  const attachmentBlock = text.slice(markerIndex + marker.length);
  const lines = attachmentBlock.split('\n').filter((line) => line.length > 0);
  if (!lines.length || lines.some((line) => !line.startsWith('- ') || !line.slice(2).trim())) {
    return {content: text, uploadedFiles: []};
  }

  return {
    content: text.slice(0, markerIndex),
    uploadedFiles: lines.map((line) => {
      const path = line.slice(2).trim();
      return {filename: getUploadedFileDisplayName({path}), path};
    }),
  };
}

function normalizeUserMessage(content, uploadedFiles) {
  const normalizedFiles = normalizeUploadedFiles(uploadedFiles);
  if (normalizedFiles.length) {
    return {content: typeof content === 'string' ? content : '', uploadedFiles: normalizedFiles};
  }
  return splitLegacyUploadedFiles(content);
}

function renderUserAttachments(uploadedFiles, withTopMargin) {
  const files = normalizeUploadedFiles(uploadedFiles);
  if (!files.length) return '';
  return `<div class="message-attachments${withTopMargin ? ' mt-2' : ''}">`
    + files.map((file) => {
      const title = file.path ? ` title="${escapeHtml(file.path)}"` : '';
      return `<div class="message-attachment"${title}>`
        + cbIcon('attachment', 14, 'flex-shrink-0')
        + `<span>${escapeHtml(file.filename)}</span></div>`;
    }).join('')
    + '</div>';
}

// The user bubble's input-mode badge: a package that sets an input mode
// registers the badge HTML for it when its script loads.
const inputModeBadges = new Map();

function registerInputMode(mode, badgeHtml) {
  if (!mode || !badgeHtml) throw new Error('Invalid input mode registration');
  if (inputModeBadges.has(mode)) throw new Error('Duplicate input mode: ' + mode);
  inputModeBadges.set(mode, badgeHtml);
}

// The header line of the message an artifact page's comment tray posts (comment_post.js). Its server path takes most
// of a folded bubble on a narrow screen, so the bubble names the page's file and keeps the path as the name's title.
const PAGE_ANSWER_HEADER = /^\[Artifact comments · (\/.*)\] \((\d+)\)$/gm;

function userTextBodyHtml(text) {
  // The split alternates plain text with each header's two captures: page path, then entry count.
  const parts = text.split(PAGE_ANSWER_HEADER);
  let html = escapeHtml(parts[0]);
  for (let i = 1; i < parts.length; i += 3) {
    const path = parts[i];
    html += '[Artifact comments · <span title="' + escapeHtmlAttr(path) + '">'
      + escapeHtml(path.slice(path.lastIndexOf('/') + 1)) + '</span>] (' + parts[i + 1] + ')' + escapeHtml(parts[i + 2]);
  }
  return html;
}

// The message a Status button posts (status-shortcuts.js, referenceFor and buildClickMessage): the header, a reference
// line that carries internal ids and a machine time, then the answer lines. Only the bubble rewrites the reference
// line; the stored text stays as sent. The blank line after the header is optional, as the server reads both forms.
const STATUS_CLICK = new RegExp('^(\\[Status · Waiting on you\\]\n\n?1\\. ▸ )'
  + '(?:Waiting on you · session [^\\s]+ · (?:item ([0-9a-f]{16}) · since [^\\s]+|(whole list))|Status · session [^\\s]+)'
  + '(\n   ↳ [^\n]*(?:\n   [^\n]*)*)$');
// The text of each Waiting on you item the Status read has shown this page, by item id. An id is derived from the
// item's content, so an entry stays right after the item leaves the list.
const statusItemTexts = new Map();
const STATUS_ITEM_UNNAMED = 'one item';

// The bubble's HTML for a Status click, or null for any other text.
function statusClickHtml(text) {
  const match = STATUS_CLICK.exec(text);
  if (!match) return null;
  const [, head, itemId, wholeList, answers] = match;
  let target = 'Status';
  if (itemId) {
    target = 'Waiting on you · <span data-status-item="' + itemId + '">'
      + escapeHtml(statusItemTexts.get(itemId) ?? STATUS_ITEM_UNNAMED) + '</span>';
  } else if (wholeList) {
    target = 'Waiting on you · whole list';
  }
  return escapeHtml(head) + target + escapeHtml(answers);
}

// The Status read lands after the transcript is drawn, so the bubbles already on the page take the name then.
document.addEventListener('charliebot:status-items', (event) => {
  for (const item of event.detail) {
    statusItemTexts.set(item.item_id, item.text);
    for (const node of document.querySelectorAll('[data-status-item="' + CSS.escape(item.item_id) + '"]')) {
      if (node.textContent !== item.text) node.textContent = item.text;
    }
  }
});

// A user text folds by its rendered height. The clamp (styles.css, .user-msg-clamp) shows its first ten lines while
// data-folded is "true", and the one control shows whenever the clamp hides some of the text. The control opens the
// clamp and folds it again, the way the child report's control does. Every text starts clamped and undecided, and
// the list's observer decides it when the text enters the list, before the frame that paints it.
function renderUserTextHtml(bodyHtml) {
  return '<div class="user-msg-fold" data-folded="true" data-overflows="false">'
    + `<div class="user-msg-clamp whitespace-pre-wrap">${bodyHtml}</div>`
    + `<button type="button" class="user-msg-more" aria-expanded="false"`
      + ` onclick="const fold=this.closest('.user-msg-fold');const open=fold.dataset.folded==='true';`
      + `fold.dataset.folded=String(!open);this.setAttribute('aria-expanded',String(open))">`
      + '<span class="user-msg-more-label">Show full text</span>'
      + '<span class="user-msg-less-label">Show less</span></button>'
    + '</div>';
}

// A clamp hides text exactly when its content is taller than its box. Only a folded clamp is decided, so opening a
// message keeps the verdict that showed its control. The resize that unclamping causes re-enters here with the fold
// open, and the verdict stays null there, so data-overflows is left alone. A clamp that left the page is dropped from
// the observer. Every verdict is read before the first write, so one layout serves the batch: a write before the next
// read would lay the page out again for each clamp.
function fitUserMessageClamps(clamps, sizes) {
  const attached = clamps.filter((clamp) => {
    if (clamp.isConnected) return true;
    sizes.unobserve(clamp);
    return false;
  });
  decideUserMessageClamps(attached);
}

// The verdicts of the given clamps, written where they change. The engine reaches this through
// decideUserTextFolds below, before it pins a projected list.
function decideUserMessageClamps(clamps) {
  const verdicts = clamps.map((clamp) => {
    if (clamp.parentElement.dataset.folded !== 'true') return null;
    return String(clamp.scrollHeight > clamp.clientHeight);
  });
  clamps.forEach((clamp, i) => {
    const fold = clamp.parentElement;
    // A verdict that repeats is not written: the first layout of every message decides the verdict its markup already
    // holds, and each write is a mutation of a message node that the catch-up of an open watches.
    if (verdicts[i] !== null && fold.dataset.overflows !== verdicts[i]) fold.dataset.overflows = verdicts[i];
  });
}

// Decides the verdicts of every user text under root now. A verdict adds its control's box to the list's height, so a
// pin that reads the list's scroll range must come after it. The list's observer decides the same clamps only once the
// calling script returns.
function decideUserTextFolds(root) {
  decideUserMessageClamps([...root.querySelectorAll('.user-msg-clamp')]);
}

// Rows are built detached and mount into the message list later (turn-engine.js, buildNode), so the list is watched.
// Each clamp that enters it is decided at once, in the same task that mounted it: the ResizeObserver's callback runs
// after the frame's layout, so a verdict left to it would reach the frame after the row's first paint. The observer
// decides it again at every size change, and a width change is the one that rewraps the text.
const userClampsIn = (node) => (node.matches('.user-msg-clamp') ? [node] : [])
  .concat([...node.querySelectorAll('.user-msg-clamp')]);

document.addEventListener('DOMContentLoaded', () => {
  const sizes = new ResizeObserver((entries) => {
    fitUserMessageClamps(entries.map((entry) => entry.target), sizes);
  });
  const enter = (clamps) => {
    for (const clamp of clamps) sizes.observe(clamp);
    fitUserMessageClamps(clamps, sizes);
  };
  const list = document.getElementById('messages');
  if (!list) return; // A page without a session carries no message list.
  enter(userClampsIn(list));
  new MutationObserver((records) => {
    const entered = [];
    for (const record of records) {
      for (const node of record.addedNodes) {
        if (node.nodeType === Node.ELEMENT_NODE) entered.push(...userClampsIn(node));
      }
    }
    enter(entered);
  }).observe(list, {childList: true, subtree: true});
});

// The bubble of the user's own message, typed on the page or received from a chat platform.
function userBubbleHtml(innerHtml) {
  return '<div class="user-msg-bubble max-w-[75%] bg-blue-600 rounded-2xl rounded-br-md px-4 py-2.5 text-sm">'
    + innerHtml + '</div>';
}

// On blue-600, slate-100 holds about 4.7:1 for the time, delivery and platform lines, quieter than
// the message text. The darker assistant bubble's translucent slate would read at about 1.5:1 here.
function userBubbleTimeHtml(timestamp, pickedUpAt) {
  const pickedUp = pickedUpAt ? ' · picked up ' + formatLaterTimeLabel(pickedUpAt, timestamp) : '';
  return timestamp ? '<div class="text-[10px] text-slate-100 mt-1">' + formatBubbleTime(timestamp) + pickedUp + '</div>' : '';
}

function renderUserMessageBubble(content, inputMode, timestamp, uploadedFiles, requestId, deliveryStatus, pickedUpAt) {
  const normalized = normalizeUserMessage(content, uploadedFiles);
  const timeHtml = userBubbleTimeHtml(timestamp, pickedUpAt);
  const deliveryHtml = requestId && deliveryStatus
    ? '<div class="text-[10px] mt-1"><span id="message-delivery-' + escapeHtmlAttr(requestId)
      + '" class="text-slate-100">' + escapeHtml(deliveryStatus) + '</span></div>'
    : '';
  const textHtml = normalized.content
    ? renderUserTextHtml(statusClickHtml(normalized.content) ?? userTextBodyHtml(normalized.content))
    : '';
  const attachmentsHtml = renderUserAttachments(normalized.uploadedFiles, Boolean(textHtml));
  return userBubbleHtml((inputModeBadges.has(inputMode)
      ? '<span class="text-xs text-blue-200 block mb-1">' + inputModeBadges.get(inputMode) + '</span>'
      : '')
    + textHtml
    + attachmentsHtml
    + timeHtml
    + deliveryHtml);
}

// The user's own message from a chat platform: `headerHtml` (badge, writer, kind) over the text, which folds as a typed
// message does. `bodyHtml` is the platform's own text, so no attachment list is split out of it.
function renderUserArrivalBubble(headerHtml, bodyHtml, timestamp) {
  return userBubbleHtml(headerHtml + renderUserTextHtml(bodyHtml) + userBubbleTimeHtml(timestamp));
}

Chat.wire({
  renderUserMessageBubble,
  renderUserArrivalBubble,
  formatBubbleTime,
}, {
  userTextBodyHtml,
  normalizeUserMessage,
  registerInputMode,
  fitUserMessageClamps,
  decideUserTextFolds,
});

})();
