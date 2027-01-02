// Marker `cbpanel` is the single URL-fragment marker shared with plan-panel.js.
// When the plan panel loads an artifact in its same-origin iframe, it appends
// `&cbpanel=1` to the #cbsession= fragment. This guard activates the comment
// tray inside that iframe. Keep this literal in sync with plan-panel.js.
var CB_PLAN_PANEL_MARKER = 'cbpanel';
var framed;
try { framed = window.parent !== window.self; } catch (e) { framed = true; }

function _hasPanelReviewMarker(hash) {
  var text = String(hash || '');
  return text.indexOf(CB_PLAN_PANEL_MARKER + '=1') !== -1;
}

if (!framed || _hasPanelReviewMarker(window.location.hash)) {
  (function() {
    var GLOBAL_PREFIX = '__cbc';
    var UI_CLASS = GLOBAL_PREFIX + '-ui';
    var HIDE_DELAY_MS = 300;
    var TRIGGER_SIZE = 34;
    // The strip the body leaves at its right edge on a device that hovers, for the comment trigger, which sits in it
    // and appears only on hover. A touch device keeps the full width.
    var TRIGGER_STRIP = 40;
    // The rail: where every control of the layer sits. A window at least RAIL_SIDE_MIN_WIDTH wide gives it a
    // right-hand column of RAIL_WIDTH and leaves the text the 1000 px beside it that the threshold names; a
    // narrower one gives it the bottom strip.
    var RAIL_SIDE_MIN_WIDTH = 1360;
    var RAIL_WIDTH = 320;
    var RAIL_PADDING = 12;
    // The side rail's box with a conversation, where the page leaves room for it (fitRail).
    var CONVERSATION_WIDTH = 440;
    var GUTTER_GAP = 8;
    // The least band the anchored column can use: one card and a gap. A rail whose controls leave less than
    // that keeps every entry in the tray list, which the rail's own scroll reaches.
    var GUTTER_MIN_BAND = 80;
    var NO_SESSION_MESSAGE = 'Cannot send: this page\'s address names no session. ' +
      'Open the page from its session\'s chat.';
    var SECTION_SELECTOR = 'section';
    // Characters of a fork's question text that the locator shows after the fork's
    // number. The session reads them to tell which item a commented line belongs
    // to without opening the page.
    var QUESTION_HEAD_CHARS = 30;
    // Characters of the page text that precede a row's first character. A draft on a row whose
    // quote repeats on the page stores them, so a reload finds that row again.
    var BEFORE_CHARS = 32;
    // The kind of one pending entry, which doubles as its dedup key and as the
    // persisted draft discriminator. A manual block comment has the BLOCK kind;
    // each shortcut has its kind from the shortcut table (reply_shortcuts.js); an
    // option pick on a question has the PICK kind.
    var ENTRY_KIND = {
      BLOCK: 'block',
      PICK: 'pick',
    };
    // The shortcut buttons of the page's comment tray, in table order. The table owns their labels and sentences.
    var SHORTCUTS = replyShortcutsFor('page');
    // Session identity has exactly one owner: the server injects the resolved id into
    // the page, and the URL path is never consulted. Only the #cbsession= hash (a
    // deliberate cross-session viewing link) overrides it.
    var serverSessionId = (typeof window.__cbcServerSessionId === 'string' &&
      window.__cbcServerSessionId.trim()) || null;
    var sessionNameCache = {};
    var sessionNameRequests = {};
    // Picks on the questions of every registered artifact page genre: plan, understanding, waiting,
    // debug, explain and sitrep. A pick is an entry of `pending`, so the one tray holds picks and
    // comments and one Send sends both.
    var PICK_PAGE_PATTERN = /(^|\/)(plan|understanding|waiting|debug|explain|sitrep)_[^/]*$/;
    var QUOTE_CLOSERS = {'「': '」', '“': '”', '"': '"'};
    // The not-a-question option. The button's first line is the label; its second line states the
    // recommendation it goes with, and never promises what the session does with it. The sent answer
    // is the prefix plus the recommendation's full option line, so the text the session reads names
    // the recommendation and every step the recommendation line writes out.
    var NOT_A_QUESTION_LABEL = 'This should not be a question';
    var NOT_A_QUESTION_ANSWER_PREFIX = NOT_A_QUESTION_LABEL + ' ' + String.fromCharCode(0x2192) + ' ';
    var NOT_A_QUESTION_REC_LABEL = 'Recommended: ';
    function extractSessionIdFromHash(hash) {
      var text = String(hash || '');
      var prefix = '#cbsession=';
      if (text.indexOf(prefix) !== 0) return null;
      var rest = text.slice(prefix.length);
      var ampIdx = rest.indexOf('&');
      var value;
      try {
        value = decodeURIComponent(ampIdx === -1 ? rest : rest.slice(0, ampIdx)).trim();
      } catch (e) {
        console.warn('Invalid cbsession hash', hash, e);
        return null;
      }
      if (!value || value.indexOf('/') !== -1) return null;
      return value;
    }

    function resolveSessionId(hash) {
      return extractSessionIdFromHash(hash) || serverSessionId;
    }
  const commentState = {
    hashSessionId: extractSessionIdFromHash(window.location.hash),
    sessionId: resolveSessionId(window.location.hash),
    hovered: null,
    hideTimer: null,
    trigger: null,
    dock: null,
    popover: null,
    pending: [],
    tray: null,
    trayHeader: null,
    trayList: null,
    traySendBtn: null,
    trayClearBtn: null,
    trayStatus: null,
    dockStack: null,
    gutter: null,
    anchoredCards: [],
    docTops: null,
    bandHeight: 0,
    refEl: null,
    refDocTop: 0,
    cardHeights: null,
    reflowScheduled: false,
    fitScheduled: false,
    // The place placeBody gave the body, and how far its border box then reaches past its content's strip.
    bodyPlace: null,
    bodyStretch: 0,
    // The right edge of what the page draws (artifact-comments-blocks.js); null until measured after a change.
    contentRight: null,
    trayModeScheduled: false,
    // The tray stage names each step of a send. Editing changes the pending list. Checking confirms the target can
    // take a message before the post. In sending, the post retries on network errors and HTTP 502, 503 or 504. Entries
    // leave the list when the post lands.
    trayStage: 'editing',
    // The session the send in flight posts to, fixed at the click, and the outcome of the last send
    // ({text, error}), which the tray shows until the next Send click or Clear.
    sendTarget: null,
    trayNotice: null,
    // The read of the answers sent earlier has run long enough for the tray to say so.
    answersLookupDue: false,
    picks: [],
    trayPickRow: null,
    trayPickLabel: null,
    trayRestButton: null,
    trayExpandButton: null,
    trayExpandIcon: null,
    trayExpandText: null,
    // The bottom-sheet tray's list is open or folded into its one line. The state only matters while entries are
    // pending; the wide window's side column always shows the full tray.
    trayListExpanded: false,
  };
    function artifactPathFromPath(pathname) {
      return decodeURIComponent(String(pathname || '').replace(/%2F/gi, '/'));
    }
    var artifactPath = artifactPathFromPath(window.location.pathname);
    function draftKey(absPath) {
      return 'cbc-draft:' + String(absPath || '');
    }

    function isShortcutKind(kind) {
      for (var i = 0; i < SHORTCUTS.length; i++) {
        if (SHORTCUTS[i].kind === kind) return true;
      }
      return false;
    }

    function normalizeKind(kind) {
      return kind === ENTRY_KIND.PICK || isShortcutKind(kind) ? kind : ENTRY_KIND.BLOCK;
    }
    // The BEFORE_CHARS characters that precede the row's first character in the page text.
    // They come from the document's text nodes in source order, each whitespace run collapsed
    // to one space. Script content, style content and the comment layer are skipped. The walk
    // reads the source, not the layout, so a folded block gives the same value open or shut.
    function beforeOf(row) {
      var tail = '';
      var inSpace = false;
      var reached = false;
      function read(text, inRow) {
        for (var i = 0; i < text.length && !reached; i++) {
          var ch = text.charAt(i);
          if (/\s/.test(ch)) {
            if (!inSpace) {
              tail = (tail + ' ').slice(-BEFORE_CHARS);
              inSpace = true;
            }
          } else if (inRow) {
            reached = true;
          } else {
            tail = (tail + ch).slice(-BEFORE_CHARS);
            inSpace = false;
          }
        }
      }
      function walk(node, inRow) {
        if (reached) return;
        if (node.nodeType === 3) {
          read(node.textContent, inRow);
          return;
        }
        if (node.nodeType !== 1 || node.tagName === 'SCRIPT' || node.tagName === 'STYLE' ||
            node.classList.contains(UI_CLASS)) {
          return;
        }
        var within = inRow || node === row;
        for (var i = 0; i < node.childNodes.length && !reached; i++) {
          walk(node.childNodes[i], within);
        }
      }
      walk(document.body, false);
      if (!reached) throw new Error('the comment row is not in the page text');
      return tail;
    }
    function deserializeDraft(stored) {
      if (stored == null) return [];
      var list;
      try {
        list = JSON.parse(stored);
      } catch (e) {
        return [];
      }
      if (!list || typeof list.length !== 'number') return [];
      var out = [];
      for (var i = 0; i < list.length; i++) {
        var item = list[i];
        if (!item || typeof item !== 'object') continue;
        var entry = {
          kind: normalizeKind(item.kind),
          el: null,
          quote: String(item.quote == null ? '' : item.quote),
          context: String(item.context == null ? '' : item.context),
          comment: String(item.comment == null ? '' : item.comment),
          occurrence: item.occurrence == null ? 0 : item.occurrence,
        };
        // A draft stored before the before field existed has none, and restores by its quote alone.
        if (item.before != null) entry.before = String(item.before);
        if (item.answered_at != null) entry.answered_at = String(item.answered_at);
        out.push(entry);
      }
      return out;
    }
    function loadDraft(absPath) {
      try {
        return deserializeDraft(sessionStorage.getItem(draftKey(absPath)));
      } catch (e) {
        return [];
      }
    }

    function clearDraft(absPath) {
      try {
        sessionStorage.removeItem(draftKey(absPath));
      } catch (e) {
        // sessionStorage unavailable — degrade silently
      }
    }

    function fallbackSessionLabel(id) {
      return String(id || '').slice(0, 8);
    }

    // When embedded in the plan panel (framed), prefer the live active session
    // from the parent window. The tray then targets the session currently active
    // in the app, not the session baked into the artifact URL when the iframe was
    // built. Degrades silently to the artifact-URL-derived session id when not
    // framed, or when the parent accessor is unavailable or throws.
    function resolveTargetSessionId() {
      if (framed) {
        try {
          if (window.frameElement?.id === 'side-pane-frame') return commentState.sessionId;
          var live = window.parent && window.parent.planPanel &&
            window.parent.planPanel.currentSessionId();
          if (live) return live;
        } catch (e) {
          // Cross-window access unavailable — fall back below.
        }
      }
      return commentState.sessionId;
    }

    // Empty while the name is on its way. A failed request caches the short id, so the label then shows it.
    function sessionLabelOf(id) {
      return sessionNameCache[id] || '';
    }

    function targetSessionLabel() {
      var id = resolveTargetSessionId();
      if (!id) return '';
      return sessionLabelOf(id);
    }

    function targetSessionSuffix() {
      var label = targetSessionLabel();
      return label ? ' \u2192 ' + label : '';
    }

    function fetchSessionDetail(id) {
      return fetch('/api/sessions/' + encodeURIComponent(id), {
        credentials: 'same-origin',
      }).then(function(response) {
        if (response.status === 404) {
          var notFound = new Error('Session not found: ' + id);
          notFound.status = 404;
          throw notFound;
        }
        if (!response.ok) {
          throw new Error('Session detail fetch failed: HTTP ' + response.status);
        }
        return response.json();
      });
    }

    function fetchSessionName(id) {
      if (sessionNameCache[id]) return Promise.resolve(sessionNameCache[id]);
      if (sessionNameRequests[id]) return sessionNameRequests[id];

      var request = fetchSessionDetail(id).then(function(data) {
        var name = data && data.name ? String(data.name).trim() : '';
        sessionNameCache[id] = name || fallbackSessionLabel(id);
        delete sessionNameRequests[id];
        return sessionNameCache[id];
      }).catch(function(err) {
        delete sessionNameRequests[id];
        throw err;
      });

      sessionNameRequests[id] = request;
      return request;
    }
    function installStyles() {
      var passageOutline = '{outline:2px solid rgba(88,166,255,.95)!important;outline-offset:2px!important;' +
        'box-shadow:0 0 0 4px rgba(88,166,255,.16)!important}';
      var style = document.createElement('style');
      style.textContent =
        // The first rule: every layer node drops the page's author rules that are not the layer's own, so a rule on a
        // bare element name or on * does not size or place a layer node. The rules below come later in the sheet and
        // win for every property they set. The rule covers layer nodes only, so the page's own elements keep their
        // styles. box-sizing is pinned to the border-box the layer's sizes are written for.
        '.' + UI_CLASS + ',.' + UI_CLASS + ' *{all:revert;box-sizing:border-box}' +
        '.' + GLOBAL_PREFIX + '-hover' + passageOutline +
        '.' + GLOBAL_PREFIX + '-trigger,.' + GLOBAL_PREFIX + '-selection-trigger{position:fixed;z-index:2147483645;width:34px;height:34px;border-radius:999px;border:1px solid rgba(88,166,255,.75);background:#0d1117;color:#e6edf3;display:none;align-items:center;justify-content:center;font-size:16px;line-height:1;box-shadow:0 8px 24px rgba(0,0,0,.35);cursor:pointer;padding:0}' +
        '.' + GLOBAL_PREFIX + '-trigger:hover,.' + GLOBAL_PREFIX + '-selection-trigger:hover{background:#1c2230;border-color:#58a6ff}' +
        // Over the box too: the words can stand in an answer.
        '.' + GLOBAL_PREFIX + '-selection-trigger{z-index:2147483647}' +
        '.' + GLOBAL_PREFIX + '-popover{background:#161b22;color:#e6edf3;border:1px solid #2d3340;border-radius:8px;box-shadow:0 18px 50px rgba(0,0,0,.45);padding:10px;outline:none;font:13px/1.4 -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif}' +
        '.' + GLOBAL_PREFIX + '-popover textarea{width:100%;min-height:140px;resize:vertical;background:#0d1117;color:#e6edf3;border:1px solid #2d3340;border-radius:6px;padding:7px 8px;font:13px/1.4 -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif;outline:none}' +
        '.' + GLOBAL_PREFIX + '-popover textarea:focus{border-color:#58a6ff;box-shadow:0 0 0 2px rgba(88,166,255,.18)}' +
        '.' + GLOBAL_PREFIX + '-actions{display:flex;justify-content:flex-end;gap:7px;margin-top:8px}' +
        '.' + GLOBAL_PREFIX + '-actions button{border:1px solid #2d3340;border-radius:6px;padding:4px 9px;background:#1c2230;color:#e6edf3;font:12px -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif;cursor:pointer}' +
        '.' + GLOBAL_PREFIX + '-actions button:disabled{cursor:not-allowed;opacity:.58}' +
        '.' + GLOBAL_PREFIX + '-add{background:#238636!important;border-color:#2ea043!important;color:#fff!important}' +
        '.' + GLOBAL_PREFIX + '-error{display:none;margin-top:8px;color:#ffb4ab;font-size:12px}' +
        // Ask now's answer stands above the text field, which then shrinks to make room (artifact-comments-ask.js).
        '.' + GLOBAL_PREFIX + '-thread{position:relative;max-height:58vh;overflow:auto;' +
          'overflow-wrap:anywhere;color-scheme:dark;margin-bottom:8px}' +
        '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-thread{max-height:38vh}' +
        // A finger needs buttons of touch size with room between them, and Safari on a phone zooms the page when a
        // field under 16 px gets the focus. Under a screen keyboard the answer leaves the taller controls their room:
        // 180 px of the bottom strip's 60vh hold all of the strip but the answer.
        '@media (hover:none){' +
          '.' + GLOBAL_PREFIX + '-selection-trigger{width:40px;height:40px}' +
          '.' + GLOBAL_PREFIX + '-popover textarea{font-size:16px}' +
          '.' + GLOBAL_PREFIX + '-actions{gap:10px}' +
          '.' + GLOBAL_PREFIX + '-actions button{min-height:40px;padding:0 14px;font-size:14px}' +
          '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-thread{max-height:min(38vh,calc(60vh - 180px))}}' +
        // A conversation widens the side rail itself, which keeps its scroll; its other controls keep their width.
        '.' + GLOBAL_PREFIX + '-dock:has(.' + GLOBAL_PREFIX + '-conversation){max-height:100vh}' +
        '.' + GLOBAL_PREFIX + '-dock-side:has(.' + GLOBAL_PREFIX + '-conversation){width:' +
          (CONVERSATION_WIDTH + 2 * RAIL_PADDING) + 'px}' +
        '.' + GLOBAL_PREFIX + '-dock-side:has(.' + GLOBAL_PREFIX + '-conversation) .' + GLOBAL_PREFIX + '-stack>*{' +
          'width:' + (RAIL_WIDTH - 2 * RAIL_PADDING) + 'px;align-self:flex-end}' +
        '.' + GLOBAL_PREFIX + '-dock-side .' + GLOBAL_PREFIX + '-stack>.' + GLOBAL_PREFIX + '-conversation' +
          '.' + GLOBAL_PREFIX + '-popover{width:100%}' +
        '.' + GLOBAL_PREFIX + '-question{background:#21262d;padding:5px 8px;border-radius:6px;' +
          'font-weight:600;white-space:pre-wrap;margin-bottom:6px}' +
        '.' + GLOBAL_PREFIX + '-failure{color:#ffa198;margin-bottom:8px}' +
        '.' + GLOBAL_PREFIX + '-answer{overflow:auto;overflow-wrap:anywhere;margin-bottom:6px}' +
        '.' + GLOBAL_PREFIX + '-answer p,.' + GLOBAL_PREFIX + '-answer ul,.' + GLOBAL_PREFIX + '-answer ol,.' +
          GLOBAL_PREFIX + '-answer pre{margin:0 0 6px}' +
        '.' + GLOBAL_PREFIX + '-answer ul,.' + GLOBAL_PREFIX + '-answer ol{padding-left:18px}' +
        '.' + GLOBAL_PREFIX + '-answer a{color:#58a6ff}' +
        // A table wider than the answer scrolls inside itself, so its names and short headers stay whole.
        '.' + GLOBAL_PREFIX + '-answer table{display:block;overflow-x:auto;border-collapse:collapse}' +
        '.' + GLOBAL_PREFIX + '-answer th,.' + GLOBAL_PREFIX + '-answer td{overflow-wrap:normal;min-width:6.5em;' +
          'padding:3px 8px;border:1px solid #2d3340;text-align:left;vertical-align:top}' +
        '.' + GLOBAL_PREFIX + '-answer pre{white-space:pre-wrap}' +
        // The Copy button stands beside its code, so it covers none of it.
        '.' + GLOBAL_PREFIX + '-answer .code-block{display:flex;align-items:flex-start;gap:8px}' +
        '.' + GLOBAL_PREFIX + '-answer .code-block>pre{flex:1;min-width:0}' +
        '.' + GLOBAL_PREFIX + '-answer .code-header{order:1}' +
        '.' + GLOBAL_PREFIX + '-copy{border:1px solid #2d3340;border-radius:6px;padding:2px 9px;background:#1c2230;' +
          'color:#e6edf3;font:12px -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif;' +
          'cursor:pointer}' +
        // The margin keeps the button clear of the thread's scrollbar, which a phone draws over the content.
        '@media (hover:none){.' + GLOBAL_PREFIX + '-copy{' +
          'min-height:40px;margin-right:8px;padding:0 14px;font-size:14px}}' +
        '.' + GLOBAL_PREFIX + '-answer-note{color:#8b949e;font-size:12px;margin-bottom:8px}' +
        // A finding so far can be taller than the thread: the line that says its run goes on stays in sight, within its
        // turn, so the lines of several runs do not lie on each other.
        '.' + GLOBAL_PREFIX + '-turn>.' + GLOBAL_PREFIX + '-progress{position:sticky;bottom:0;' +
          'background:#161b22;margin:0;padding:4px 0 8px}' +
        '.' + GLOBAL_PREFIX + '-turn:last-child>.' + GLOBAL_PREFIX + '-progress{box-shadow:0 8px 0 #161b22}' +
        // The text field grows with its text, then scrolls. A browser without field-sizing shows the default two rows.
        '.' + GLOBAL_PREFIX + '-popover textarea{field-sizing:content;max-height:50vh}' +
        '.' + GLOBAL_PREFIX + '-popover.' + GLOBAL_PREFIX + '-conversation textarea{min-height:44px;max-height:30vh}' +
        '@media (hover:none){.' + GLOBAL_PREFIX + '-popover.' + GLOBAL_PREFIX + '-conversation textarea{' +
          'max-height:18vh}}' +
        // The bottom strip of a low window holds a new box's grown field with the buttons under it.
        '.' + GLOBAL_PREFIX + '-dock-bottom:has(.' + GLOBAL_PREFIX + '-popover:not(.' + GLOBAL_PREFIX +
          '-conversation)){max-height:max(60vh,calc(50vh + 130px))}' +
        // A long question scrolls, so the start of its answer stays in sight.
        '.' + GLOBAL_PREFIX + '-turn>.' + GLOBAL_PREFIX + '-question{max-height:calc(4.5lh + 10px);overflow:auto}' +
        // A low, wide window (a zoomed page): the thread stands beside the text field and its buttons, and the page's
        // shortcut buttons make room while a box is open.
        '@media (min-width:700px) and (max-height:700px){' +
          '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-popover textarea{min-height:64px}' +
          '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-conversation{display:grid;' +
            'grid-template-columns:minmax(0,1fr) 300px;grid-template-rows:1fr auto auto;column-gap:12px}' +
          '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-conversation>*{grid-column:2}' +
          // No control stands under the thread here, so a touch device needs no room taken from it.
          '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-conversation>.' + GLOBAL_PREFIX + '-thread{' +
            'grid-area:1/1/4/2;margin:0;max-height:38vh}' +
          // The box of answers on changed text has no text field: its button keeps its own height.
          '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-conversation>.' + GLOBAL_PREFIX + '-actions{' +
            'align-self:end}' +
          '.' + GLOBAL_PREFIX + '-dock-bottom:has(.' + GLOBAL_PREFIX + '-popover) .' + GLOBAL_PREFIX +
            '-shortcuts{display:none}}' +
        // A low, narrow window (the chat's panel on a phone, or under its keyboard): the answer keeps some lines,
        // at the cost of the shortcut buttons, a long question's height and the page above the strip.
        '@media (max-width:699px) and (max-height:520px){' +
          '.' + GLOBAL_PREFIX + '-dock-bottom:has(.' + GLOBAL_PREFIX + '-popover) .' + GLOBAL_PREFIX +
            '-shortcuts{display:none}' +
          '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-conversation>.' + GLOBAL_PREFIX + '-thread{' +
            'max-height:clamp(64px,calc(100vh - 210px),38vh)}' +
          '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-turn>.' + GLOBAL_PREFIX + '-question{' +
            'max-height:calc(1.5lh + 10px)}}' +
        '.' + GLOBAL_PREFIX + '-answer-note a{color:#58a6ff}' +
        '.' + GLOBAL_PREFIX + '-more{border:0;padding:0;background:none;color:#58a6ff;font:inherit;cursor:pointer}' +
        // The mark of a passage whose question's box is closed.
        '.' + GLOBAL_PREFIX + '-ask-mark{display:inline-block;margin-left:6px;border:0;border-radius:999px;padding:1px 9px;' +
          'background:#1f6feb;color:#fff;font:12px/1.6 -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,' +
          'sans-serif;vertical-align:baseline;cursor:pointer}' +
        '.' + GLOBAL_PREFIX + '-ask-mark>span::before{content:attr(data-label)}' +
        '.' + GLOBAL_PREFIX + '-ask-mark>span>svg{display:none}' +
        // Beside the side rail the mark takes no room in its line: its chip hangs from an empty box, where
        // artifact-comments-marks.js puts it.
        '@media (min-width:' + RAIL_SIDE_MIN_WIDTH + 'px){' +
          ':has(> .' + GLOBAL_PREFIX + '-ask-mark:not([data-object]):is(:hover,:focus)),' +
            ':has(+ .' + GLOBAL_PREFIX + '-ask-mark[data-object]:is(:hover,:focus))' + passageOutline +
          '.' + GLOBAL_PREFIX + '-ask-mark{position:relative;width:0;height:0;margin:0;padding:0;background:none}' +
          '.' + GLOBAL_PREFIX + '-ask-mark[data-object]{position:absolute}' +
          '.' + GLOBAL_PREFIX + '-ask-mark>span{position:absolute;z-index:2147483645;white-space:nowrap;' +
            'border-radius:999px;padding:1px 9px;line-height:16px;background:#1f6feb}' +
          '.' + GLOBAL_PREFIX + '-ask-mark:focus-visible>span{outline:2px solid #58a6ff;outline-offset:1px}}' +
        // In a narrower window the mark is a round icon, placed by the same script: it takes room only with data-flow. Its sign is
        // the icon that showMark draws for its state. The passage takes position:relative with no specificity, so a
        // passage that the page positions keeps that.
        '@media not all and (min-width:' + RAIL_SIDE_MIN_WIDTH + 'px){' +
          ':where(:has(> .' + GLOBAL_PREFIX + '-ask-mark:not([data-object]))){position:relative}' +
          '.' + GLOBAL_PREFIX + '-ask-mark{position:absolute;top:0;right:0;z-index:1;width:18px;height:18px;margin:0;' +
            'padding:0;border-radius:50%;font:700 12px/18px sans-serif;text-align:center}' +
          '.' + GLOBAL_PREFIX + '-ask-mark[data-flow]{position:static;display:inline-block;margin-left:4px;' +
            'vertical-align:middle}' +
          '.' + GLOBAL_PREFIX + '-ask-mark>span{display:flex;align-items:center;justify-content:center;' +
            'width:18px;height:18px}' +
          '.' + GLOBAL_PREFIX + '-ask-mark>span::before{content:none}' +
          '.' + GLOBAL_PREFIX + '-ask-mark>span>svg{display:block}' +
          '.' + GLOBAL_PREFIX + '-ask-mark[data-label="No answer"]{background:#cf222e}}' +
        // The page's own body scrolls, so the rail is never over the content: the body's height is the custom property
        // setRailHeight writes. Its horizontal margins and its right padding are the properties placeBody writes, and
        // they apply only while the root carries the place-body class, so the page's own box can be measured. The
        // padding holds the trigger's room inside the body when the bottom strip stands in for the side margin. The
        // rail is outside the body's box.
        ':root{--cbc-rail-w:0px;--cbc-rail-h:0px;--cbc-line-h:0px}' +
        '.' + UI_CLASS + '.' + GLOBAL_PREFIX + '-scripts-off{display:block;background:#fff8e1;border-bottom:1px solid #e3cf93;color:#4a3a05;font:14px/1.5 system-ui,sans-serif;padding:7px 20px}' +
        '.' + UI_CLASS + '.' + GLOBAL_PREFIX + '-scripts-off a{color:#1163c0;font-weight:600}' +
        'html{height:100%!important;overflow:hidden!important}' +
        'body{box-sizing:border-box!important;height:calc(100% - var(--cbc-rail-h) - var(--cbc-line-h))!important;' +
          'min-height:0!important;' +
          'overflow-y:auto!important}' +
        '.' + GLOBAL_PREFIX + '-place-body body{margin-left:var(--cbc-body-ml)!important;' +
          'margin-right:var(--cbc-body-mr)!important;padding-right:var(--cbc-body-pr)!important}' +
        // The dock, the stack and the shortcut row are transparent boxes over the page and the card column, so they
        // pass pointer input through: their empty areas and gaps reach whatever lies under them. Their panels and
        // buttons take the input back (the stack's children, and the shortcut row's children).
        // The stack takes the bottom with an auto top margin. Its overflow then runs down, where the rail scrolls
        // to it; a flex-end justification would push the overflow above the rail, out of reach.
        '.' + GLOBAL_PREFIX + '-dock{position:fixed;z-index:2147483646;display:flex;flex-direction:column;' +
          'overflow-y:auto;pointer-events:none}' +
        '.' + GLOBAL_PREFIX + '-dock-side{top:0;right:0;bottom:0;width:' + RAIL_WIDTH + 'px;padding:' + RAIL_PADDING + 'px}' +
        '.' + GLOBAL_PREFIX + '-dock-bottom{left:0;right:0;bottom:0;max-height:60vh;padding:8px}' +
        // The side dock scrolls, so it cuts off all that a box draws past RAIL_PADDING: a wider shadow ends in
        // a hard edge.
        ['tray', 'popover', 'shortcut', 'shortcut-reason'].map(function(part) {
          return '.' + GLOBAL_PREFIX + '-dock-side .' + GLOBAL_PREFIX + '-' + part;
        }).join(',') + '{box-shadow:0 4px ' + RAIL_PADDING + 'px rgba(0,0,0,.35)}' +
        '.' + GLOBAL_PREFIX + '-stack{display:flex;flex-direction:column-reverse;gap:8px;min-width:0;margin-top:auto;' +
          'pointer-events:none}' +
        '.' + GLOBAL_PREFIX + '-stack>*{width:100%;pointer-events:auto}' +
        // The two rows of shortcut buttons stack in a column, each row right-aligned and wrapping within itself.
        '.' + GLOBAL_PREFIX + '-shortcuts{display:flex;flex-direction:column;align-items:flex-end;gap:6px;' +
          'pointer-events:none;font:12px -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,' +
          'sans-serif}' +
        '.' + GLOBAL_PREFIX + '-shortcut-row{display:flex;flex-wrap:wrap;justify-content:flex-end;gap:6px;' +
          'pointer-events:none}' +
        '.' + GLOBAL_PREFIX + '-shortcut-row>*,.' + GLOBAL_PREFIX + '-shortcut-reason{pointer-events:auto}' +
        '.' + GLOBAL_PREFIX + '-shortcut{border:1px solid #2ea043;border-radius:7px;padding:7px 10px;background:#238636;color:#fff;font:12px -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif;box-shadow:0 10px 30px rgba(0,0,0,.35);cursor:pointer}' +
        '.' + GLOBAL_PREFIX + '-shortcut:hover:not(:disabled){background:#2ea043}' +
        '.' + GLOBAL_PREFIX + '-shortcut:disabled{cursor:not-allowed;opacity:.64;background:#30363d;border-color:#484f58;color:#c9d1d9}' +
        '.' + GLOBAL_PREFIX + '-shortcut-reason{align-self:flex-end;max-width:220px;background:#5f2120;color:#ffe2df;border:1px solid rgba(248,81,73,.7);border-radius:6px;padding:5px 7px;line-height:1.3;box-shadow:0 10px 30px rgba(0,0,0,.35)}' +
        '.' + GLOBAL_PREFIX + '-marked{outline:2px solid rgba(88,166,255,.45)!important;outline-offset:2px!important;box-shadow:0 0 0 4px rgba(88,166,255,.08)!important}' +
        '.' + GLOBAL_PREFIX + '-card-hover{outline:3px solid rgba(255,196,0,.9)!important;outline-offset:3px!important;box-shadow:0 0 0 5px rgba(255,196,0,.18)!important}' +
        '.' + GLOBAL_PREFIX + '-tray{background:#161b22;color:#e6edf3;border:1px solid #2d3340;border-radius:8px;box-shadow:0 18px 50px rgba(0,0,0,.45);padding:10px;font:13px/1.4 -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif;display:none;flex-direction:column;gap:8px}' +
        '.' + GLOBAL_PREFIX + '-tray-header{font-weight:600;font-size:12px;color:#8b949e}' +
        // The side rail's header and Send button stay one line, and Send grows leftward into free room: the name
        // that arrives after the first paint moves no control.
        '.' + GLOBAL_PREFIX + '-dock-side .' + GLOBAL_PREFIX + '-tray-header,.' + GLOBAL_PREFIX + '-dock-side .' +
          GLOBAL_PREFIX + '-tray-send{min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}' +
        '.' + GLOBAL_PREFIX + '-dock-side .' + GLOBAL_PREFIX + '-tray-header{flex:none}' +
        '.' + GLOBAL_PREFIX + '-dock-side .' + GLOBAL_PREFIX + '-tray-clear{margin-right:auto;flex:none}' +
        '.' + GLOBAL_PREFIX + '-tray-list{max-height:320px;overflow:auto;display:flex;flex-direction:column;gap:6px}' +
        '.' + GLOBAL_PREFIX + '-tray-item{background:#0d1117;border:1px solid #2d3340;border-radius:6px;padding:7px;min-height:0;flex-shrink:0}' +
        '.' + GLOBAL_PREFIX + '-tray-item-main{display:flex;align-items:flex-start;gap:7px;min-width:0}' +
        '.' + GLOBAL_PREFIX + '-tray-item-body{flex:1;min-width:0}' +
        '.' + GLOBAL_PREFIX + '-tray-item-controls{flex:0 0 auto;display:flex;flex-direction:column;align-items:flex-end;gap:5px}' +
        '.' + GLOBAL_PREFIX + '-tray-item-quote{color:#8b949e;font-size:11px;font-style:italic;overflow-wrap:anywhere}' +
        '.' + GLOBAL_PREFIX + '-tray-item-comment{color:#e6edf3;font-size:12px;margin-top:3px;white-space:pre-line;overflow-wrap:anywhere;cursor:default}' +
        '.' + GLOBAL_PREFIX + '-tray-tie{display:flex;align-items:center;gap:4px;margin-top:3px;color:#8b949e;font-size:11px}' +
        '.' + GLOBAL_PREFIX + '-tray-tie-text{min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}' +
        '.' + GLOBAL_PREFIX + '-tray-untie{flex:none;width:18px;height:18px;border:none;border-radius:4px;background:transparent;color:#8b949e;cursor:pointer;padding:0;display:flex;align-items:center;justify-content:center}' +
        '.' + GLOBAL_PREFIX + '-tray-untie:hover{background:#21262d;color:#e6edf3}' +
        '@media (hover:none){.' + GLOBAL_PREFIX + '-tray-untie{width:40px;height:40px}}' +
        '.' + GLOBAL_PREFIX + '-tray-edit{width:100%;min-height:130px;resize:vertical;margin-top:3px;background:#0d1117;color:#e6edf3;border:1px solid #2d3340;border-radius:6px;padding:6px 7px;font:12px/1.4 -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif;outline:none}' +
        '.' + GLOBAL_PREFIX + '-tray-edit:focus{border-color:#58a6ff;box-shadow:0 0 0 2px rgba(88,166,255,.18)}' +
        '.' + GLOBAL_PREFIX + '-tray-edit-btn{border:1px solid #2d3340;border-radius:4px;padding:2px 6px;background:#1c2230;color:#e6edf3;font:10px -apple-system,BlinkMacSystemFont,sans-serif;cursor:pointer}' +
        '.' + GLOBAL_PREFIX + '-tray-edit-btn:hover{background:#262d36}' +
        '.' + GLOBAL_PREFIX + '-tray-remove{width:18px;height:18px;border:none;border-radius:4px;background:transparent;color:#8b949e;font:14px/1 -apple-system,BlinkMacSystemFont,sans-serif;cursor:pointer;padding:0;display:flex;align-items:center;justify-content:center}' +
        '.' + GLOBAL_PREFIX + '-tray-remove:hover{background:#21262d;color:#e6edf3}' +
        '.' + GLOBAL_PREFIX + '-tray-status{color:#c9d1d9;font-size:11px;line-height:1.3}' +
        '.' + GLOBAL_PREFIX + '-tray-status-error{background:#5f2120;color:#ffe2df;border:1px solid rgba(248,81,73,.7);border-radius:6px;padding:5px 7px}' +
        '.' + GLOBAL_PREFIX + '-tray-actions{display:flex;justify-content:flex-end;gap:7px}' +
        '.' + GLOBAL_PREFIX + '-tray-send{border:1px solid #2ea043;border-radius:6px;padding:5px 10px;background:#238636;color:#fff;font:12px -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif;cursor:pointer}' +
        '.' + GLOBAL_PREFIX + '-tray-send:hover:not(:disabled){background:#2ea043}' +
        '.' + GLOBAL_PREFIX + '-tray-send:disabled{cursor:not-allowed;opacity:.64;background:#30363d;border-color:#484f58;color:#c9d1d9}' +
        '.' + GLOBAL_PREFIX + '-tray-action{border:1px solid #2d3340;border-radius:6px;padding:5px 10px;background:#1c2230;color:#e6edf3;font:12px -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif;cursor:pointer;white-space:nowrap}' +
        '.' + GLOBAL_PREFIX + '-tray-action:hover:not(:disabled){background:#262d36}' +
        '.' + GLOBAL_PREFIX + '-tray-action:disabled{cursor:not-allowed;opacity:.64}' +
        '.' + GLOBAL_PREFIX + '-tray-picks{display:flex;flex-wrap:wrap;align-items:center;justify-content:space-between;gap:6px 8px;color:#8b949e;font-size:12px}' +
        '.' + GLOBAL_PREFIX + '-tray-picks-label{white-space:nowrap}' +
        // The bottom sheet's compact tray: one line of pending count, target, Send and the Show list control, opened
        // on tap. The wide window's side column keeps the full tray.
        '.' + GLOBAL_PREFIX + '-tray-expand{display:none;flex:none;order:3;border:1px solid #2d3340;border-radius:6px;padding:5px 9px;background:#1c2230;color:#e6edf3;font:12px -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif;cursor:pointer;white-space:nowrap}' +
        '.' + GLOBAL_PREFIX + '-tray-expand:hover{background:#262d36}' +
        '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray{flex-direction:row;flex-wrap:wrap;align-items:center;gap:6px 8px;padding:8px 10px}' +
        '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray-header{flex:1 1 0;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}' +
        '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray-picks,.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray-list,.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray-status{flex:1 1 100%;min-width:0}' +
        // In the bottom strip the shortcut buttons share one row that wraps; the side rail keeps the two rows.
        '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-shortcuts{flex-direction:row;flex-wrap:wrap;' +
          'justify-content:flex-end}' +
        '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-shortcut-row{display:contents}' +
        // The bottom sheet is at most 60vh tall and holds the shortcut row under the tray. A long list yields
        // first: it scrolls within 30vh, so the row stays inside the sheet's visible part.
        '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray-list{max-height:min(320px,30vh)}' +
        '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray-actions{display:contents}' +
        '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray-send{flex:none;white-space:nowrap;order:2}' +
        '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray[data-cbc-mode="collapsed"] .' + GLOBAL_PREFIX + '-tray-picks,.' +
          GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray[data-cbc-mode="collapsed"] .' + GLOBAL_PREFIX + '-tray-list,.' +
          GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray[data-cbc-mode="collapsed"] .' + GLOBAL_PREFIX + '-tray-clear{display:none!important}' +
        '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray[data-cbc-mode="collapsed"] .' + GLOBAL_PREFIX + '-tray-status{order:4}' +
        '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray[data-cbc-mode="collapsed"] .' + GLOBAL_PREFIX + '-tray-expand{display:inline-block}' +
        '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray[data-cbc-mode="expanded"] .' + GLOBAL_PREFIX + '-tray-expand{display:inline-block;order:0}' +
        '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray[data-cbc-mode="expanded"] .' + GLOBAL_PREFIX + '-tray-actions{display:flex;flex:1 1 100%;justify-content:flex-end;gap:7px}' +
        '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray[data-cbc-mode="expanded"] .' + GLOBAL_PREFIX + '-tray-send{order:0}' +
        '.' + GLOBAL_PREFIX + '-tray[data-cbc-mode="empty"] .' + GLOBAL_PREFIX + '-tray-header,.' +
          GLOBAL_PREFIX + '-tray[data-cbc-mode="empty"] .' + GLOBAL_PREFIX + '-tray-list,.' +
          GLOBAL_PREFIX + '-tray[data-cbc-mode="empty"] .' + GLOBAL_PREFIX + '-tray-actions{display:none!important}' +
        '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray[data-cbc-mode="hidden"]{display:none!important}' +
        // No open question: neither the "No pick on 0 of N" line nor Rest as recommended shows, at every width.
        '.' + GLOBAL_PREFIX + '-tray[data-cbc-open="0"] .' + GLOBAL_PREFIX + '-tray-picks{display:none!important}' +
        // A phone (the app's 768px phone width): the bottom strip gives the page more of the screen. The six shortcut
        // buttons fit one row, and the open-question count wraps beside Rest as recommended.
        '@media (max-width:768px){' +
          '.' + GLOBAL_PREFIX + '-dock-bottom{padding:4px}' +
          '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-stack{gap:4px}' +
          '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-shortcuts{gap:3px}' +
          '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-shortcut{padding:6px 4px}' +
          '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray{padding:5px 8px}' +
          '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray-picks{flex-wrap:nowrap;font-size:11px}' +
          '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray-picks-label{white-space:normal;min-width:0;' +
            'line-height:14px}' +
          '.' + GLOBAL_PREFIX + '-dock-bottom .' + GLOBAL_PREFIX + '-tray-picks .' + GLOBAL_PREFIX +
            '-tray-action{font-size:11px;padding:5px 8px}' +
        '}' +
        '.' + GLOBAL_PREFIX + '-icon{display:inline-flex;vertical-align:middle;margin-right:5px}' +
        '.' + GLOBAL_PREFIX + '-icon:empty{display:none}' +
        '.' + GLOBAL_PREFIX + '-picks{display:flex;flex-wrap:wrap;gap:6px;margin:8px 0 4px}' +
        '.' + GLOBAL_PREFIX + '-pick{border:1px solid #d0d7de;border-radius:6px;padding:4px 9px;background:#f6f8fa;color:#1b2430;font:12px -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif;cursor:pointer}' +
        '.' + GLOBAL_PREFIX + '-pick[aria-pressed="true"]{background:#1163c0;border-color:#1163c0;color:#fff}' +
        '.' + GLOBAL_PREFIX + '-pick:disabled{cursor:not-allowed;opacity:.64}' +
        '.' + GLOBAL_PREFIX + '-picks-sent .' + GLOBAL_PREFIX + '-pick{opacity:.64}' +
        '.' + GLOBAL_PREFIX + '-pick.' + GLOBAL_PREFIX + '-pick-was-sent{border:1px dashed #1163c0}' +
        '.' + GLOBAL_PREFIX + '-pick-sent-note{margin-left:6px;color:#1163c0;font-weight:600}' +
        // The not-a-question button is an ordinary pick beside the option buttons. Its label and its recommendation
        // are flex items: when both do not fit one line, the recommendation starts the next line at the button's left
        // edge, and it breaks inside its words only when it is wider than the button.
        '.' + GLOBAL_PREFIX + '-pick-naq{display:flex;flex-wrap:wrap;align-items:baseline;column-gap:6px;'
          + 'row-gap:2px;text-align:left}' +
        '.' + GLOBAL_PREFIX + '-pick-naq-rec{opacity:.78;overflow-wrap:anywhere}' +
        '.' + GLOBAL_PREFIX + '-gutter{position:fixed;top:0;left:0;width:300px;overflow-x:hidden;'
          + 'overflow-y:hidden;z-index:2147483644}' +
        '.' + GLOBAL_PREFIX + '-gutter .' + GLOBAL_PREFIX + '-tray-item{position:absolute;left:0;right:0}';
      document.head.appendChild(style);
    }
    function textFor(el, cap) {
      return (el.innerText || el.textContent || '').trim().slice(0, cap);
    }

    function cleanText(el, cap) {
      return textFor(el, cap).replace(/\s+/g, ' ');
    }
    // The rows among `rows` whose text equals `quote`, in page order.
    function rowsHolding(quote, rows) {
      var held = [];
      for (var i = 0; i < rows.length; i++) {
        if (window.__cbcArtifactParts.holdsQuote(rows[i], quote)) held.push(rows[i]);
      }
      return held;
    }
    // The row a pending draft belongs to, or null when the page does not place it. A draft with a
    // stored `before` takes the one row whose quote and `before` both match. With several such rows,
    // it takes the row at its stored occurrence among the rows holding the quote, when that row is
    // one of them. A draft without a stored `before` takes the only row that holds its quote.
    function rowForDraft(entry, rows) {
      var held = rowsHolding(entry.quote, rows);
      if (typeof entry.before !== 'string') return held.length === 1 ? held[0] : null;
      var candidates = [];
      for (var i = 0; i < held.length; i++) {
        if (beforeOf(held[i]) === entry.before) candidates.push(held[i]);
      }
      if (candidates.length <= 1) return candidates.length === 1 ? candidates[0] : null;
      var own = held[entry.occurrence];
      return candidates.indexOf(own) === -1 ? null : own;
    }
    function isTextBearing(el) {
      return Boolean(el && textFor(el, 1));
    }

    function isLayerNode(el) {
      while (el) {
        if (el.classList && el.classList.contains(UI_CLASS)) {
          return true;
        }
        el = el.parentElement;
      }
      return false;
    }

    function isInteractiveElement(target) {
      return Boolean(target && target.closest && target.closest('a,button,input,textarea,select,label,summary'));
    }

    function hasActiveTextSelection() {
      var selection = window.getSelection && window.getSelection();
      return Boolean(selection && !selection.isCollapsed);
    }

    function isBlockLevel(el) {
      var display = window.getComputedStyle(el).display;
      return display !== 'none' && display !== 'contents' && display.indexOf('inline') !== 0;
    }

    function hasOwnText(el) {
      var nodes = el.childNodes;
      for (var i = 0; i < nodes.length; i++) {
        var node = nodes[i];
        if (node.nodeType === 3 && /\S/.test(node.textContent)) return true;
      }
      return false;
    }

    function isCommentableBlock(el) {
      if (el.nodeType !== 1 || !isBlockLevel(el) || window.__cbcArtifactParts.isHeadingNumber(el)) return false;
      if (hasOwnText(el)) return true;
      if (!isTextBearing(el)) return false;
      var tagName = el.tagName;
      return tagName === 'PRE' || tagName === 'TD' || tagName === 'TH';
    }

    // Unique path for the layer's root nodes. Marking happens here so anything
    // the layer inserts into document.body carries the ownership class, and any
    // root that forgets it must have bypassed this entry point.
    function injectRoot(node) {
      node.classList.add(UI_CLASS);
      document.body.appendChild(node);
      return node;
    }

    function findBlock(target) {
      if (isLayerNode(target)) return null;
      var el = window.__cbcArtifactParts.passageStart(target);
      if (window.__cbcArtifactParts.objectKind(el)) return el;
      while (el && el !== document.body) {
        if (isCommentableBlock(el)) return el;
        el = el.parentElement;
      }

      el = target && target.closest ? target.closest(SECTION_SELECTOR) : null;
      while (el && !isTextBearing(el)) {
        el = el.parentElement && el.parentElement.closest ? el.parentElement.closest(SECTION_SELECTOR) : null;
      }
      return el;
    }
    function clamp(value, min, max) {
      return Math.max(min, Math.min(value, max));
    }

    // Pure greedy placement for the anchored comment gutter (part 2 wires it
    // to the DOM). Sorts cards by anchor ascending, then places each at
    // max(anchor, prevBottom + gap). Returns tops in ascending-anchor order.
    // No DOM access, no module state.
    function stackCards(anchors, heights, gap) {
      var n = anchors.length;
      if (n === 0) return [];
      var order = [];
      for (var i = 0; i < n; i++) order.push(i);
      order.sort(function(a, b) { return anchors[a] - anchors[b]; });
      var tops = [];
      var prevBottom = -Infinity;
      for (var k = 0; k < n; k++) {
        var idx = order[k];
        var top = Math.max(anchors[idx], prevBottom + gap);
        tops.push(top);
        prevBottom = top + heights[idx];
      }
      return tops;
    }
    function cancelHide() {
      if (!commentState.hideTimer) return;
      window.clearTimeout(commentState.hideTimer);
      commentState.hideTimer = null;
    }

    function clearHover() {
      cancelHide();
      if (commentState.hovered) commentState.hovered.classList.remove(GLOBAL_PREFIX + '-hover');
      commentState.hovered = null;
      if (commentState.trigger) commentState.trigger.style.display = 'none';
    }
    function scheduleHide() {
      cancelHide();
      commentState.hideTimer = window.setTimeout(function() {
        commentState.hideTimer = null;
        clearHover();
      }, HIDE_DELAY_MS);
    }
    function previousHeading(block) {
      var headings = Array.prototype.slice.call(document.querySelectorAll('h1,h2,h3,h4,h5,h6'));
      var last = '';
      for (var i = 0; i < headings.length; i++) {
        var heading = headings[i];
        if (heading === block) break;
        if (heading.compareDocumentPosition(block) & Node.DOCUMENT_POSITION_FOLLOWING) {
          last = cleanText(heading, 200);
        }
      }
      return last;
    }

    window.__cbcArtifactParts = {
      resolveSessionId, findBlock, draftKey, deserializeDraft, loadDraft, clearDraft, stackCards, GUTTER_GAP,
      installStyles, normalizeKind, cleanText, rowsHolding, beforeOf, resolveTargetSessionId, sessionNameCache,
      sessionNameRequests, fetchSessionName, commentState, serverSessionId, fallbackSessionLabel, isLayerNode,
      cancelHide, scheduleHide, isInteractiveElement, hasActiveTextSelection, GLOBAL_PREFIX, injectRoot,
      TRIGGER_STRIP, TRIGGER_SIZE, clamp, clearHover, QUESTION_HEAD_CHARS, previousHeading, artifactPath,
      UI_CLASS, SHORTCUTS, NO_SESSION_MESSAGE, ENTRY_KIND, isCommentableBlock, rowForDraft, sessionLabelOf,
      targetSessionSuffix, RAIL_SIDE_MIN_WIDTH, RAIL_WIDTH, RAIL_PADDING, CONVERSATION_WIDTH, GUTTER_MIN_BAND, isShortcutKind,
      QUOTE_CLOSERS, NOT_A_QUESTION_ANSWER_PREFIX, NOT_A_QUESTION_LABEL, NOT_A_QUESTION_REC_LABEL,
      PICK_PAGE_PATTERN, hasOwnText
    };
})();
}
