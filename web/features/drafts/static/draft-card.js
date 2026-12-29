// ---------------------------------------------------------------------------
// The draft card: a message in the operator's name that the operator sends by
// clicking the card's button. One module draws it on an artifact page (light)
// and in the chat (dark). The text, the target and the state come from the
// draft read route, never from the page around the card. The card lives in a
// shadow root, so page stylesheets do not reach into it. Its size is set inside
// that root: the comment layer's reset of its own nodes beats a `:host` rule.
// Its markup carries no style attribute, which the policy of a card page refuses.
//
// On an artifact page each `a.draft-card` link to a draft gives way to its card
// once the draft is read; until then, and where this script does not run, the
// link stays a link.
// ---------------------------------------------------------------------------
(function() {
  // The layer class of the comment UI: a click in the card is not a click on a page block to comment on.
  const HOST_CLASS = '__cbc-ui';
  const PAGE_LINK = 'a.draft-card[href]';

  const STYLE = `
  :host{display:block !important;visibility:visible !important;opacity:1 !important;transform:none !important;
    filter:none !important;clip-path:none !important;position:relative !important;z-index:1 !important}
  .c{--bg:#fff;--bd:#cbd5e1;--tx:#1b2430;--mut:#5b6774;--msg:#f6f8fa;--men:#1163c0;--menbg:rgba(17,99,192,.10);
    --btn:#1163c0;--ok:#187f37;--okbg:#eef8f1;--bad:#b4232c;--badbg:#fdf0f0;--am:#7a5600;--ambg:#fbf5e3;
    background:var(--bg);border:1px solid var(--bd);border-radius:12px;color:var(--tx);overflow:hidden;
    font:14px/1.55 -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif;
    box-sizing:border-box;max-width:720px;text-align:left}
  .c.light{margin:10px 0}
  .c.dark{--bg:#1e293b;--bd:#475569;--tx:#f1f5f9;--mut:#94a3b8;--msg:#0f172a;--men:#93c5fd;
    --menbg:rgba(59,130,246,.22);--btn:#2563eb;--ok:#4ade80;--okbg:rgba(34,197,94,.14);--bad:#fca5a5;
    --badbg:rgba(239,68,68,.14);--am:#fcd34d;--ambg:rgba(234,179,8,.14)}
  .h{display:flex;flex-wrap:wrap;align-items:center;gap:4px 10px;padding:12px 16px 0}
  .to{font-size:15px;font-weight:650;overflow-wrap:anywhere}.by{color:var(--mut);font-size:13px}
  .chip{margin-left:auto;font-size:12px;font-weight:600;border:1px solid currentColor;border-radius:999px;
    padding:1px 9px;color:var(--mut)}
  .chip.sent{color:var(--ok);background:var(--okbg)}.chip.failed{color:var(--bad);background:var(--badbg)}
  .chip.unknown{color:var(--am);background:var(--ambg)}
  .t{margin:8px 16px 0;font-weight:600;overflow-wrap:anywhere}
  .m{margin:10px 16px 0;padding:12px 14px;background:var(--msg);border-radius:8px;font-size:15px;line-height:1.6;
    white-space:pre-wrap;overflow-wrap:anywhere}
  .replaced .m,.replaced .t,.withdrawn .m,.withdrawn .t{opacity:.6}
  .men{color:var(--men);background:var(--menbg);border-radius:4px;padding:0 3px;font-weight:550}
  .m.none{color:var(--mut);font-style:italic}
  a{color:var(--men)}
  .f{display:flex;flex-wrap:wrap;align-items:center;gap:8px 12px;padding:12px 16px 14px}
  button{font:600 14px/1 inherit;font-family:inherit;border-radius:8px;min-height:40px;padding:0 18px;cursor:pointer}
  .s{background:var(--btn);color:#fff;border:0}.s[disabled]{opacity:.6;cursor:default}
  .k{background:transparent;color:var(--tx);border:1px solid var(--bd);padding:0 14px}
  .o{font:600 14px/1 inherit;font-family:inherit;background:transparent;color:var(--men);
    border:1px solid var(--bd);border-radius:8px;min-height:40px;padding:0 14px;
    display:inline-flex;align-items:center;text-decoration:none}
  .l{font-size:13.5px;flex:1 1 220px;color:var(--mut);overflow-wrap:anywhere}.l a{font-weight:600;margin-left:6px}
  .l.sent{color:var(--ok)}.l.failed{color:var(--bad)}.l.unknown{color:var(--am)}
  .err{padding:10px 0;color:#94a3b8;font:13px sans-serif}
  `;

  const CHIPS = {sent: 'Sent', failed: 'Failed', unknown: 'May have been sent', replaced: 'Replaced', withdrawn: 'Withdrawn', sending: 'Sending...'};
  const BUTTONS = {sendable: 'Send as me', sending: 'Sending...', failed: 'Send again', unknown: 'Send again'};

  const cards = new Set();

  // Check the original navigation too. An artifact can change its path with history.replaceState.
  function sendOffered() {
    try {
      if (window.self === window.top) return true;
      if (window.parent !== window.top) return false;
      const owner = window.parent;
      const navigation = Performance.prototype.getEntriesByType.call(owner.performance, 'navigation')[0];
      return owner.location.pathname === '/' && new URL(navigation.name).pathname === '/'
        && Boolean(owner.Chat) && ['side-pane-frame', 'plan-viewer'].includes(window.frameElement.id);
    } catch {
      return false;
    }
  }

  function escapeHtml(value) {
    return String(value).replace(/[&<>"]/g, (c) => ({'&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;'})[c]);
  }

  function linkHtml(href, text) {
    if (!/^(https?|mailto):/i.test(href || '')) return escapeHtml(text);
    return '<a href="' + escapeHtml(href) + '" target="_blank" rel="noopener">' + escapeHtml(text) + '</a>';
  }

  function partHtml(part) {
    if (part.kind === 'mention') return '<span class="men">' + escapeHtml(part.text) + '</span>';
    if (part.kind === 'link') return linkHtml(part.href, part.text);
    return escapeHtml(part.text);
  }

  function sentTime(iso) {
    const at = new Date(iso);
    const time = at.toLocaleTimeString('en-US', {hour: 'numeric', minute: '2-digit'});
    if (at.toDateString() === new Date().toDateString()) return time;
    return at.toLocaleDateString('en-US', {month: 'short', day: 'numeric'}) + ', ' + time;
  }

  function stateLine(view, state) {
    switch (state) {
      case 'sent':
        return 'Sent ' + escapeHtml(sentTime(view.sent_at)) + ' ' + linkHtml(view.url, 'Open in ' + view.platform_name);
      case 'failed':
        // The server itself refuses a decision whose target has changed, so the line names no refuser.
        return escapeHtml(view.action ? 'Not sent: ' + view.detail + '. Nothing was posted.'
          : view.platform_name + ' refused it: ' + view.detail + '. Nothing was posted.');
      case 'unknown':
        return escapeHtml(view.platform_name + ' did not answer. Check ' + view.target + ' before you send again.')
          + (view.target_url ? ' ' + linkHtml(view.target_url, 'Open ' + view.target) : '');
      case 'replaced':
        return 'A newer version replaced this message. It is below.';
      case 'withdrawn':
        return 'Withdrawn. It will not be sent.';
      default:
        return '';
    }
  }

  async function copyText(text) {
    if (navigator.clipboard) return navigator.clipboard.writeText(text);
    // A page served over plain HTTP has no clipboard object.
    const area = document.createElement('textarea');
    area.value = text;
    document.body.appendChild(area);
    area.select();
    const copied = document.execCommand('copy');
    area.remove();
    if (!copied) throw new Error('the browser refused the copy');
  }

  class Card {
    constructor(host, {sessionId, draftId, theme, follow}) {
      this.host = host;
      this.sessionId = sessionId;
      this.draftId = draftId;
      this.theme = theme;
      this.follow = follow;
      this.view = null;
      this.sending = false;
      this.follower = null;
      host.classList.add(HOST_CLASS);
      this.root = host.attachShadow({mode: 'open'});
    }

    url() {
      return '/api/sessions/' + encodeURIComponent(this.sessionId) + '/drafts/' + encodeURIComponent(this.draftId);
    }

    async read(url) {
      const res = await fetch(url, {cache: 'no-store'});
      if (!res.ok) throw new Error('draft read failed: HTTP ' + res.status);
      return res.json();
    }

    async load() {
      const view = await this.read(this.url());
      // A send in flight owns the card until its own read answers.
      if (this.sending) return;
      this.view = view;
      this.render();
      await this.showReplacement();
    }

    // The newest draft of a replaced one, as its own card below this one.
    async showReplacement() {
      if (!this.follow || this.view.state !== 'replaced') return;
      let draftId = this.view.replaced_by;
      const base = this.url().slice(0, this.url().lastIndexOf('/') + 1);
      for (;;) {
        const next = await this.read(base + encodeURIComponent(draftId));
        if (next.state !== 'replaced') break;
        draftId = next.replaced_by;
      }
      if (this.follower && this.follower.draftId === draftId) return;
      const host = document.createElement('div');
      this.follower = create(host, {sessionId: this.sessionId, draftId, theme: this.theme, follow: true});
      this.render();
      await this.follower.load();
    }

    render() {
      const view = this.view;
      const state = this.sending ? 'sending' : view.state;
      const chip = CHIPS[state] ? '<span class="chip ' + state + '">' + CHIPS[state] + '</span>' : '';
      const line = stateLine(view, state);
      const offered = sendOffered();
      const label = view.action && state === 'sendable' ? view.action + ' as me' : BUTTONS[state];
      const button = offered && label
        ? '<button type="button" class="s"' + (this.sending ? ' disabled' : '') + '>' + escapeHtml(label) + '</button>'
        : '';
      const target = view.action ? escapeHtml(view.platform_name + ' · ') + linkHtml(view.target_url, view.target)
        : escapeHtml(view.platform_name + ' · ' + view.target);
      const text = view.body.trim() !== '';
      const openTab = !offered && BUTTONS[state]
        ? '<a class="o" href="' + escapeHtml(location.href) + '" target="_blank" rel="noopener">Open in tab</a>'
        : '';
      this.root.innerHTML = '<style>' + STYLE + '</style><div class="c ' + this.theme + ' ' + state + '">'
        + '<div class="h"><span class="to">' + target + '</span>'
        + (view.author ? '<span class="by">as ' + escapeHtml(view.author) + '</span>' : '') + chip + '</div>'
        + (view.title ? '<div class="t">' + escapeHtml(view.title) + '</div>' : '')
        + '<div class="m' + (text ? '' : ' none') + '">' + view.parts.map(partHtml).join('') + '</div>'
        + '<div class="f">' + (line ? '<span class="l ' + state + '">' + line + '</span>' : '') + button + openTab
        + (state === 'replaced' || !text ? '' : '<button type="button" class="k">Copy</button>') + '</div></div>';
      if (this.follower) this.root.appendChild(this.follower.host);
      const send = this.root.querySelector('.s');
      if (send) send.addEventListener('click', (event) => this.send(event));
      const copy = this.root.querySelector('.k');
      if (copy) {
        copy.addEventListener('click', () => copyText(view.body).then(
            () => { copy.textContent = 'Copied'; },
            (error) => { copy.textContent = 'Copy failed'; console.error(error); }));
      }
    }

    // The parent can change after the card renders.
    async send(event) {
      if (!event.isTrusted || this.sending) return;
      if (!sendOffered()) {
        this.render();
        return;
      }
      if (!this.host.checkVisibility({opacityProperty: true, visibilityProperty: true})) return;
      this.sending = true;
      this.render();
      let res = null;
      let body = {};
      try {
        res = await fetch(this.url() + '/send', {method: 'POST', headers: {'Content-Type': 'application/json'}});
        body = await res.json();
      } catch (error) {
        console.error('the send got no answer: ' + error);
      }
      let view = null;
      try {
        view = await this.read(this.url());
      } catch (error) {
        console.error(error);
      }
      this.sending = false;
      if (view) this.view = view;
      // The log holds no result for a send that the server refused before the platform, or whose answer was lost.
      if (this.view.state === 'sendable' || (!view && this.view.state !== 'sent')) {
        if (res && res.ok && body.url) {
          if (this.view.action) this.view.author = body.sender;
          this.view = {...this.view, state: 'sent', url: body.url, sent_at: new Date().toISOString()};
        } else if (!res || res.status >= 500) {
          this.view = {...this.view, state: 'unknown', detail: body.detail || 'no answer'};
        } else {
          this.view = {...this.view, state: 'failed', detail: body.detail || 'HTTP ' + res.status};
        }
      }
      this.render();
      await this.showReplacement();
    }
  }

  function create(host, options) {
    const card = new Card(host, options);
    cards.add(card);
    return card;
  }

  // Draws the card of one draft into `host`. The promise settles once the card is drawn or the read failed.
  function mount(host, options) {
    const card = create(host, options);
    return card.load().then(
        () => host.dispatchEvent(new CustomEvent('draft-card-ready', {bubbles: true, detail: options})),
        (error) => {
          console.error(error);
          card.root.innerHTML = '<style>' + STYLE + '</style><div class="err">The message could not be loaded.</div>';
        });
  }

  function reload(card) {
    card.load().catch((error) => console.error(error));
  }

  // Reads again every card on screen that draws `draftId`.
  function refresh(draftId) {
    for (const card of cards) if (card.draftId === draftId && card.host.isConnected) reload(card);
  }

  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState !== 'visible') return;
    for (const card of cards) if (card.host.isConnected) reload(card);
  });

  // The session and draft a page link names, or null.
  function parseLink(href) {
    const url = new URL(href, location.origin);
    const sessionId = url.searchParams.get('session');
    const draftId = url.hash.startsWith('#draft-') ? url.hash.slice('#draft-'.length) : '';
    return url.pathname === '/' && sessionId && draftId ? {sessionId, draftId} : null;
  }

  function mountPageLinks() {
    for (const anchor of document.querySelectorAll(PAGE_LINK)) {
      const link = parseLink(anchor.getAttribute('href'));
      if (!link) continue;
      const card = create(document.createElement('div'), {...link, theme: 'light', follow: true});
      card.load().then(() => anchor.replaceWith(card.host), (error) => console.error(error));
    }
  }

  globalThis.DraftCard = {mount, refresh};
  mountPageLinks();
})();
